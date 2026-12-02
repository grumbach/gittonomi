//! The real Autonomi store against the running local devnet.
//! Run with `scripts/testnet-start.sh` first, then
//! `cargo test -p forge-autonomi --test devnet_store -- --ignored --test-threads=1`.
//! These tests never skip silently: a missing devnet is a failure.

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use forge_archive::scratch::{fresh_dir, workspace_root};
use forge_autonomi::network::{load_manifest, local_evm, manifest_path, probe};
use forge_autonomi::store::{pointer_address_for, AutonomiStore, SpendGuard};
use forge_core::archive_id::archive_id;
use forge_core::digest::Digest;
use forge_core::private::SealedBlob;
use forge_core::private::{seal_private, PrivateKey};
use forge_core::store::{ImmutableStore, Paid, StoreError};

#[allow(clippy::panic)]
fn fail(msg: &str) -> ! {
    panic!("{msg}")
}

fn state_dir() -> PathBuf {
    std::env::var_os("POC_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root().join(".poc").join("state"))
}

async fn store(deadline: Duration) -> AutonomiStore {
    let manifest = load_manifest(&manifest_path(&state_dir())).unwrap_or_else(|e| {
        fail(&format!(
            "devnet not running? start scripts/testnet-start.sh: {e}"
        ))
    });
    AutonomiStore::connect(&manifest, deadline)
        .await
        .unwrap_or_else(|e| fail(&format!("connect: {e}")))
}

fn unique_bytes(len: usize, tag: &str) -> Vec<u8> {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let mut v = format!("{tag}-{nonce}-").into_bytes();
    let mut x: u32 = 0x9E37_79B9;
    while v.len() < len {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.truncate(len);
    v
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the local devnet (scripts/testnet-start.sh)"]
async fn a_public_round_trip_dedup_and_counters() {
    let s = store(Duration::from_secs(60)).await;
    let bytes = unique_bytes(300_000, "public");
    let addr = s
        .put_public(bytes.clone())
        .await
        .unwrap_or_else(|e| fail(&format!("put: {e}")));
    let before = s.counters().snapshot();
    let back = s
        .get_public(addr)
        .await
        .unwrap_or_else(|e| fail(&format!("get: {e}")));
    assert_eq!(Digest::of(&back), Digest::of(&bytes));
    assert_eq!(
        s.counters().snapshot().autonomi_gets,
        before.autonomi_gets + 1,
        "a real network read"
    );
    let again = s
        .put_public(bytes)
        .await
        .unwrap_or_else(|e| fail(&format!("put2: {e}")));
    assert_eq!(
        again, addr,
        "convergent: identical content, identical address"
    );
}

/// A conditional public write (`put_public_paid_if`, how public zips are
/// stored) whose last check says no, or cannot answer, sends nothing, costs
/// nothing (measured), and halts nothing; once it says yes, it is stored.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the local devnet (scripts/testnet-start.sh)"]
async fn a_conditional_public_write_stopped_at_its_last_check_costs_nothing() {
    let dir = fresh_dir("a-conditional-write");
    let raw = store(Duration::from_secs(60)).await;
    let guard = SpendGuard {
        min_tokens_atto: 0,
        min_gas_wei: 0,
        halt_file: dir.join("spending-halted"),
        max_tokens_atto: None,
        max_gas_wei: None,
        lease: None,
    };
    let guarded = raw.clone().with_spend_guard(guard.clone());
    let wallet = || async {
        raw.balances()
            .await
            .unwrap_or_else(|e| fail(&format!("balances: {e}")))
    };
    let start = wallet().await;
    let puts = guarded.counters().snapshot().autonomi_puts;
    for (label, answer) in [
        (
            "withdrawn",
            StoreError::Withdrawn("no longer public".to_string()),
        ),
        (
            "unavailable",
            StoreError::Unavailable("the forge is down".to_string()),
        ),
    ] {
        let ready = async { Err::<(), StoreError>(answer) };
        match guarded
            .put_public_paid_if(unique_bytes(4096, label), ready)
            .await
        {
            Ok(_) => fail(&format!("{label}: written anyway")),
            Err(e) => {
                assert_eq!(e.paid, Paid::default(), "{label}: measured, nothing paid");
                assert!(
                    matches!(
                        (&e.error, label),
                        (StoreError::Withdrawn(_), "withdrawn")
                            | (StoreError::Unavailable(_), "unavailable")
                    ),
                    "{label}: {}",
                    e.error
                );
            }
        }
        assert!(!guard.halt_file.exists(), "{label}: no spending halt");
    }
    assert_eq!(
        guarded.counters().snapshot().autonomi_puts,
        puts,
        "nothing sent"
    );
    assert_eq!(wallet().await, start, "nothing left the wallet");
    // Yes: stored, paid and measured.
    let bytes = unique_bytes(4096, "conditional-yes");
    let (addr, paid) = guarded
        .put_public_paid_if(bytes.clone(), async { Ok(()) })
        .await
        .unwrap_or_else(|e| fail(&format!("write: {}", e.error)));
    // Paid, waiting for its record: the marker is a healthy write's crash
    // guard, not a halt (health stays ok).
    assert_eq!(guarded.spending_halt(), None, "a write awaiting its record");
    guarded.payments_recorded();
    assert!(paid.storage_atto > 0 && !paid.unmeasured, "{paid:?}");
    let back = guarded
        .get_public(addr)
        .await
        .unwrap_or_else(|e| fail(&format!("get: {e}")));
    assert_eq!(back, bytes);
    assert!(!guard.halt_file.exists());
    assert_eq!(guarded.spending_halt(), None);
    // A marker left on disk with nothing under way (an earlier run's): a halt.
    std::fs::write(&guard.halt_file, "an earlier run stopped mid-payment")
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(guarded.spending_halt().is_some(), "reported as a halt");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the local devnet (scripts/testnet-start.sh)"]
async fn a_private_uploads_must_be_sealed_and_do_not_converge_with_public() {
    let s = store(Duration::from_secs(60)).await;
    // Plaintext cannot even be passed: put_private takes a SealedBlob, which only
    // seal_private produces (compile-time guarantee, see forge-core private.rs).
    let plain = unique_bytes(200_000, "private");
    let key = PrivateKey::generate();
    let aid = archive_id("devnet-test", 1);
    let sha = Digest::of(&plain);
    let sealed = seal_private(&key, &aid, &sha, &plain).unwrap_or_else(|e| fail(&format!("{e}")));
    let map = s
        .put_private(sealed.clone())
        .await
        .unwrap_or_else(|e| fail(&format!("put: {e}")));
    let back = s
        .get_private(map)
        .await
        .unwrap_or_else(|e| fail(&format!("get: {e}")));
    assert_eq!(back, sealed.as_bytes());
    assert!(
        !back.windows(32).any(|w| plain.get(40..72) == Some(w)),
        "no plaintext run on Autonomi"
    );
    // Same plaintext sealed again: different stored bytes, so different chunks and
    // a different private datamap (no convergent dedup across or within domains).
    let map1 = s
        .put_private(sealed)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let resealed = seal_private(&key, &aid, &sha, &plain).unwrap_or_else(|e| fail(&format!("{e}")));
    let map2 = s
        .put_private(resealed)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_ne!(
        map1, map2,
        "two sealings of one plaintext must not share a datamap"
    );
    // The same plaintext uploaded publicly shares no chunk with the sealed copies.
    let public_addr = s
        .put_public(plain.clone())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let public_chunks = s
        .debug_public_chunks(public_addr)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let private_chunks =
        AutonomiStore::debug_private_chunks(&map1).unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(!public_chunks.is_empty() && !private_chunks.is_empty());
    assert!(
        public_chunks.iter().all(|c| !private_chunks.contains(c)),
        "no convergent chunk across visibility domains"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the local devnet (scripts/testnet-start.sh)"]
async fn a_pointer_publish_update_and_read() {
    let s = store(Duration::from_secs(60)).await;
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&Digest::of(&unique_bytes(64, "seed")).0);
    let t1 = s
        .put_public(unique_bytes(5000, "t1"))
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let t2 = s
        .put_public(unique_bytes(5000, "t2"))
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let p = s
        .pointer_publish(seed, t1)
        .await
        .unwrap_or_else(|e| fail(&format!("create: {e}")));
    assert_eq!(p, pointer_address_for(seed));
    assert_eq!(s.pointer_get(p).await.ok().flatten(), Some(t1));
    s.pointer_publish(seed, t2)
        .await
        .unwrap_or_else(|e| fail(&format!("update: {e}")));
    assert_eq!(s.pointer_get(p).await.ok().flatten(), Some(t2));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the local devnet (scripts/testnet-start.sh)"]
async fn a_frozen_devnet_is_reported_unavailable_then_recovers() {
    let s = store(Duration::from_secs(8)).await;
    let ctl = workspace_root().join("scripts").join("testnet-ctl.sh");
    let run = |arg: &str| {
        let ok = Command::new("bash")
            .arg(&ctl)
            .arg(arg)
            .status()
            .map(|st| st.success())
            .unwrap_or(false);
        assert!(ok, "testnet-ctl {arg} failed");
    };
    run("freeze");
    let res = s.put_public(unique_bytes(10_000, "frozen")).await;
    run("thaw");
    assert!(matches!(res, Err(StoreError::Unavailable(_))), "{res:?}");
    // Recovery = a retry succeeds once the client has healed (it rebuilds itself
    // on Unavailable/NotFound, at most once every 10 s), as the archiver's job
    // retries do. The first write right after thaw may still find an empty
    // routing table.
    let started = std::time::Instant::now();
    let mut attempts = 0u32;
    let mut last = None;
    while started.elapsed() < Duration::from_secs(90) {
        attempts += 1;
        let tag = format!("thawed-{attempts}");
        match s.put_public(unique_bytes(10_000, &tag)).await {
            Ok(addr) => {
                eprintln!(
                    "recovered after thaw: attempt {attempts}, {:?}",
                    started.elapsed()
                );
                let back = s.get_public(addr).await;
                assert!(back.is_ok(), "read back after recovery: {back:?}");
                return;
            }
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    fail(&format!(
        "not recovered 90 s after thaw ({attempts} attempts): {last:?}"
    ));
}

/// Send one JSON-RPC call to the devnet's chain.
async fn chain(method: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
    let manifest = load_manifest(&manifest_path(&state_dir())).map_err(|e| e.to_string())?;
    let url = local_evm(&manifest)
        .map_err(|e| e.to_string())?
        .rpc_url()
        .as_str()
        .to_string();
    let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    reqwest::Client::new()
        .post(url)
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json::<serde_json::Value>()
        .await
        .map_err(|e| e.to_string())
}

/// A-pay-late: a write whose payment is mined only after the upload timed
/// out (automine off on the devnet's chain) is measured once it is mined, not
/// recorded as free: the adapter waits for the wallet to have nothing pending
/// before it reads the balance again.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the local devnet (scripts/testnet-start.sh)"]
async fn a_payment_mined_late_is_measured_not_lost() {
    let deadline = Duration::from_secs(20);
    let s = store(deadline).await;
    let outcome = async {
        chain("evm_setAutomine", serde_json::json!([false])).await?;
        let bytes = unique_bytes(64 * 1024, "late");
        // Mine once the upload has given up (its deadline), while the
        // adapter waits for the payment.
        let mine = async {
            tokio::time::sleep(deadline + Duration::from_secs(2)).await;
            chain("evm_mine", serde_json::json!([])).await
        };
        let (written, mined) = tokio::join!(s.put_public_paid(bytes), mine);
        mined?;
        Ok::<_, String>(written)
    }
    .await;
    let restored = chain("evm_setAutomine", serde_json::json!([true])).await;
    assert!(restored.is_ok(), "automine back on: {restored:?}");
    let paid = match outcome.unwrap_or_else(|e| fail(&e)) {
        Ok((_, paid)) => paid,
        Err(e) => e.paid,
    };
    assert!(!paid.unmeasured, "measured once mined: {paid:?}");
    assert!(
        paid.storage_atto > 0,
        "the late payment is counted: {paid:?}"
    );
}

/// A-pay-probe: the devnet health probe pays with a wallet of its own
/// (funded when the devnet starts), never the archiver's: running it leaves
/// the archiver's wallet balances as they were (no funds held for accepted
/// pushes are spent), and it does test a write.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the local devnet (scripts/testnet-start.sh)"]
async fn a_health_probe_never_spends_the_archivers_wallet() {
    use forge_core::store::ImmutableStore as _;
    let s = store(Duration::from_secs(60)).await;
    let manifest =
        load_manifest(&manifest_path(&state_dir())).unwrap_or_else(|e| fail(&format!("{e}")));
    let before = s.balances().await.unwrap_or_else(|e| fail(&format!("{e}")));
    let report = probe(&manifest, Duration::from_secs(60))
        .await
        .unwrap_or_else(|e| fail(&format!("probe: {e}")));
    let after = s.balances().await.unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(report.ok, "the probe round-tripped");
    assert!(
        report.write_tested,
        "a devnet started with a funded probe wallet"
    );
    assert_eq!(before, after, "the archiver's wallet untouched");
}

/// A-pay-exact: what a paid write reports is exactly what left the paying
/// wallet (the archiver's own): its token and gas balances before and after
/// one write differ by the reported cost, both non-zero.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the local devnet (scripts/testnet-start.sh)"]
async fn a_paid_write_reports_exactly_what_the_wallet_spent() {
    let s = store(Duration::from_secs(60)).await;
    let before = s.balances().await.unwrap_or_else(|e| fail(&format!("{e}")));
    let (_, paid) = s
        .put_public_paid(unique_bytes(64 * 1024, "exact"))
        .await
        .unwrap_or_else(|e| fail(&format!("paid write: {}", e.error)));
    let after = s.balances().await.unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(!paid.unmeasured, "measured: {paid:?}");
    assert!(
        paid.storage_atto > 0 && paid.gas_wei > 0,
        "a new write pays tokens and gas: {paid:?}"
    );
    assert_eq!(
        before.tokens_atto.checked_sub(after.tokens_atto),
        Some(paid.storage_atto),
        "tokens: {before:?} -> {after:?}, reported {paid:?}"
    );
    assert_eq!(
        before.gas_wei.checked_sub(after.gas_wei),
        Some(paid.gas_wei),
        "gas: {before:?} -> {after:?}, reported {paid:?}"
    );
}

/// A-pay-guard: the spend guard on the real store and the real chain. A
/// write above the floor pays; the next one, at or below it, is refused and
/// pays nothing; a halt file refuses every write and pays nothing; admission
/// sees only what is left above the floor.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the local devnet (scripts/testnet-start.sh)"]
async fn a_pay_guard_stops_at_its_floor_and_on_a_halt_file() {
    let dir = fresh_dir("a-pay-guard");
    let raw = store(Duration::from_secs(60)).await;
    let read = |what: &'static str| {
        let raw = raw.clone();
        async move {
            raw.balances()
                .await
                .unwrap_or_else(|e| fail(&format!("{what}: {e}")))
        }
    };
    let start = read("balances at start").await;
    assert!(start.tokens_atto > 1 && start.gas_wei > 1, "{start:?}");
    // One atto below the wallet's tokens: the first write may pay, and it
    // takes the wallet below the floor.
    let guard = SpendGuard {
        min_tokens_atto: start.tokens_atto.saturating_sub(1),
        min_gas_wei: 0,
        halt_file: dir.join("spending-halted"),
        max_tokens_atto: None,
        max_gas_wei: None,
        lease: None,
    };
    let guarded = raw.clone().with_spend_guard(guard.clone());
    let spendable = guarded
        .balances()
        .await
        .unwrap_or_else(|e| fail(&format!("spendable: {e}")));
    assert_eq!(
        spendable.tokens_atto, 1,
        "admission sees what is left above the floor"
    );
    let (_, first) = guarded
        .put_public_paid(unique_bytes(4096, "guard-first"))
        .await
        .unwrap_or_else(|e| fail(&format!("first write: {}", e.error)));
    assert!(first.storage_atto > 0 && !first.unmeasured, "{first:?}");
    // Paid and measured: the marker stays until the caller has recorded
    // what the write stored.
    assert!(
        guard.halt_file.exists(),
        "a paid write's marker waits for its record"
    );
    guarded.payments_recorded();
    assert!(
        !guard.halt_file.exists(),
        "a recorded payment leaves no marker"
    );
    let before = read("before the refused write").await;
    match guarded
        .put_public_paid(unique_bytes(4096, "guard-second"))
        .await
    {
        Ok(_) => fail("a write at or below the floor was let through"),
        Err(e) => {
            assert!(
                matches!(&e.error, StoreError::Refused(m) if m.contains("spend limit reached")),
                "{}",
                e.error
            );
            assert_eq!(e.paid, Paid::default(), "a refused write must pay nothing");
        }
    }
    assert_eq!(
        read("after the refused write").await,
        before,
        "nothing left the wallet"
    );
    assert!(
        !guard.halt_file.exists(),
        "a refusal that paid nothing does not halt"
    );
    let spent = guarded
        .balances()
        .await
        .unwrap_or_else(|e| fail(&format!("spendable after: {e}")));
    assert_eq!(spent.tokens_atto, 0);
    // A halt file: every write is refused, whatever the floor, and pays nothing.
    std::fs::write(&guard.halt_file, "unix time 1: test halt\n")
        .unwrap_or_else(|e| fail(&format!("halt file: {e}")));
    let halted = raw.clone().with_spend_guard(SpendGuard {
        min_tokens_atto: 0,
        min_gas_wei: 0,
        halt_file: guard.halt_file.clone(),
        max_tokens_atto: None,
        max_gas_wei: None,
        lease: None,
    });
    let before = read("before the halted write").await;
    match halted.put_private_paid(sealed_bytes("guard-halted")).await {
        Ok(_) => fail("a write was let through while spending is halted"),
        Err(e) => {
            assert!(
                matches!(&e.error, StoreError::Refused(m) if m.contains("spending is halted")),
                "{}",
                e.error
            );
            assert_eq!(e.paid, Paid::default());
        }
    }
    match halted
        .pointer_publish_paid([7u8; 32], Digest([1u8; 32]))
        .await
    {
        Ok(_) => fail("a Pointer write was let through while spending is halted"),
        Err(e) => assert_eq!(e.paid, Paid::default()),
    }
    assert_eq!(
        read("after the halted writes").await,
        before,
        "nothing left the wallet"
    );
    let none = halted
        .balances()
        .await
        .unwrap_or_else(|e| fail(&format!("halted balances: {e}")));
    assert_eq!(
        none.tokens_atto, 0,
        "admission sees nothing to spend while halted"
    );
    // A paid write whose result the caller could not record: spending halts.
    std::fs::remove_file(&guard.halt_file).unwrap_or_else(|e| fail(&format!("unhalt: {e}")));
    let unrecorded = raw.clone().with_spend_guard(SpendGuard {
        min_tokens_atto: 0,
        min_gas_wei: 0,
        halt_file: guard.halt_file.clone(),
        max_tokens_atto: None,
        max_gas_wei: None,
        lease: None,
    });
    unrecorded
        .put_public_paid(unique_bytes(4096, "guard-unrecorded"))
        .await
        .unwrap_or_else(|e| fail(&format!("unrecorded write: {}", e.error)));
    unrecorded.payments_unrecorded("test: the database refused");
    let why = std::fs::read_to_string(&guard.halt_file)
        .unwrap_or_else(|e| fail(&format!("marker after an unrecorded payment: {e}")));
    assert!(why.contains("could not record"), "{why}");
    unrecorded.payments_recorded();
    assert!(
        guard.halt_file.exists(),
        "a halt is never lifted by a later record"
    );
    let before = read("before the write after an unrecorded payment").await;
    match unrecorded
        .put_public_paid(unique_bytes(4096, "guard-after-unrecorded"))
        .await
    {
        Ok(_) => fail("a write was let through after an unrecorded payment"),
        Err(e) => assert_eq!(e.paid, Paid::default()),
    }
    assert_eq!(
        read("after the write after an unrecorded payment").await,
        before,
        "nothing left the wallet"
    );
}

fn sealed_bytes(tag: &str) -> SealedBlob {
    let key = PrivateKey::generate();
    let aid = archive_id("guard", 1);
    let plain = unique_bytes(2048, tag);
    let sha = Digest::of(&plain);
    seal_private(&key, &aid, &sha, &plain).unwrap_or_else(|e| fail(&format!("seal: {e}")))
}
