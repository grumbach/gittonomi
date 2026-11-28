//! M-guard: the pieces that keep a mainnet archiver from spending what it
//! must not, checked without any network: the wallet key file (owner-only,
//! one key, never quoted) and the spend guard's decisions and halt file.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

use forge_archive::scratch::fresh_dir;
use forge_autonomi::network::{looks_like_key, NetworkError, WalletKey};
use forge_autonomi::store::{Lease, SpendGuard};
use forge_core::store::Balances;

/// Anvil's public test account 0 (a well-known, local-only key).
const TEST_KEY: &str = "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const TEST_ADDRESS: &str = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266";

#[allow(clippy::panic)]
fn fail(msg: &str) -> ! {
    panic!("{msg}")
}

fn write_key(path: &Path, text: &str, mode: u32) {
    std::fs::write(path, text).unwrap_or_else(|e| fail(&format!("write: {e}")));
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .unwrap_or_else(|e| fail(&format!("chmod: {e}")));
}

fn refusal(path: &Path) -> String {
    match WalletKey::read(path) {
        Ok(_) => fail(&format!("{} was accepted", path.display())),
        Err(e @ NetworkError::WalletKey { .. }) => e.to_string(),
        Err(other) => fail(&format!("unexpected error kind: {other}")),
    }
}

#[test]
fn m_guard_a_key_file_others_can_read_is_refused_without_quoting_it() {
    let dir = fresh_dir("m-guard-key");
    let path = dir.join("wallet.key");
    write_key(&path, &format!("0x{TEST_KEY}\n"), 0o644);
    let why = refusal(&path);
    assert!(why.contains("chmod 600"), "{why}");
    assert!(!why.contains(TEST_KEY), "the key was quoted: {why}");
    write_key(&path, TEST_KEY, 0o640);
    assert!(refusal(&path).contains("chmod 600"));
}

#[test]
fn m_guard_a_key_file_must_hold_one_key_and_nothing_else() {
    let dir = fresh_dir("m-guard-key");
    let path = dir.join("wallet.key");
    let half = TEST_KEY.get(..32).unwrap_or_default();
    for bad in [
        String::new(),
        half.to_string(),
        format!("{TEST_KEY}{TEST_KEY}"),
        format!("{TEST_KEY} extra"),
        format!("key={TEST_KEY}"),
        "zz".repeat(32),
        "0".repeat(64),
    ] {
        write_key(&path, &bad, 0o600);
        let why = refusal(&path);
        assert!(!why.contains(TEST_KEY), "the key was quoted: {why}");
        assert!(
            why.contains("one 32-byte private key") || why.contains("not a valid private key"),
            "{why}"
        );
    }
    let missing = dir.join("absent.key");
    assert!(refusal(&missing).contains("absent.key"));
}

#[test]
fn m_guard_a_good_key_file_gives_its_public_address() {
    let dir = fresh_dir("m-guard-key");
    let path = dir.join("wallet.key");
    for text in [
        TEST_KEY.to_string(),
        format!("0x{TEST_KEY}\n"),
        format!("  {TEST_KEY}  \n"),
    ] {
        write_key(&path, &text, 0o600);
        let key = WalletKey::read(&path).unwrap_or_else(|e| fail(&format!("refused: {e}")));
        let address = key
            .address()
            .unwrap_or_else(|e| fail(&format!("address: {e}")));
        assert_eq!(address.to_ascii_lowercase(), TEST_ADDRESS);
    }
}

fn guard(dir: &Path) -> SpendGuard {
    SpendGuard {
        min_tokens_atto: 1_000,
        min_gas_wei: 50,
        halt_file: dir.join("spending-halted"),
        max_tokens_atto: None,
        max_gas_wei: None,
        lease: None,
    }
}

/// A key file is read only as itself: not through a link, not under a second
/// name, and a key given in place of its path is never echoed.
#[test]
fn m_guard_a_key_file_is_read_only_as_a_single_plain_file() {
    let dir = fresh_dir("m-guard-key");
    let path = dir.join("wallet.key");
    write_key(&path, TEST_KEY, 0o600);
    let link = dir.join("link.key");
    std::os::unix::fs::symlink(&path, &link).unwrap_or_else(|e| fail(&format!("symlink: {e}")));
    assert!(refusal(&link).contains("symbolic link"));
    let second = dir.join("second.key");
    std::fs::hard_link(&path, &second).unwrap_or_else(|e| fail(&format!("link: {e}")));
    assert!(refusal(&path).contains("hard links"));
    std::fs::remove_file(&second).unwrap_or_else(|e| fail(&format!("unlink: {e}")));
    assert!(WalletKey::read(&path).is_ok());
    for given in [TEST_KEY.to_string(), format!("0x{TEST_KEY}")] {
        let why = refusal(Path::new(&given));
        assert!(why.contains("not printed"), "{why}");
        assert!(!why.contains(TEST_KEY), "the key was echoed: {why}");
    }
    assert!(looks_like_key(&format!("--wallet-key-file={TEST_KEY}")));
    assert!(!looks_like_key("5a64d91d8868a89ca0055518f451f5dcc04fbdea"));
}

/// A run's cap is a ceiling too: a wallet that holds more (funds added during
/// the run) is not paid from.
#[test]
fn m_guard_pays_nothing_from_a_wallet_holding_more_than_the_cap() {
    let dir = fresh_dir("m-guard-cap");
    let g = SpendGuard {
        max_tokens_atto: Some(5_000),
        max_gas_wei: Some(500),
        ..guard(&dir)
    };
    let at = |tokens_atto, gas_wei| Balances {
        tokens_atto,
        gas_wei,
    };
    assert_eq!(g.refusal(at(5_000, 500)), None);
    for (tokens, gas) in [(5_001, 500), (5_000, 501)] {
        let why = g.refusal(at(tokens, gas)).unwrap_or_default();
        assert!(
            why.contains("spend limit reached") && why.contains("more than the run's cap"),
            "{why}"
        );
        // Admission sees nothing to spend either.
        assert_eq!(g.spendable(at(tokens, gas)), Balances::default());
    }
    assert_eq!(g.spendable(at(5_000, 500)), at(4_000, 450));
}

/// A run's lease: renewed, the store may pay; lapsed, missing or dated ahead
/// of the clock, it pays nothing, and once lapsed it stays lapsed (no later
/// renewal, no clock set back, revives it).
#[test]
fn m_guard_pays_nothing_once_the_run_stops_renewing_its_lease() {
    let dir = fresh_dir("m-guard-lease");
    let file = dir.join("spend-lease");
    let with_lease = || SpendGuard {
        lease: Some(Lease::new(file.clone(), Duration::from_secs(60))),
        ..guard(&dir)
    };
    let plenty = Balances {
        tokens_atto: 10_000,
        gas_wei: 1_000,
    };
    let set_mtime = |at: SystemTime| {
        std::fs::File::options()
            .write(true)
            .open(&file)
            .and_then(|f| f.set_modified(at))
            .unwrap_or_else(|e| fail(&format!("set mtime: {e}")));
    };
    // Missing: refused, and still refused once the file appears.
    let g = with_lease();
    let missing = g.refusal(plenty).unwrap_or_default();
    assert!(
        missing.contains("lease") && missing.contains("nothing was paid"),
        "{missing}"
    );
    std::fs::write(&file, "").unwrap_or_else(|e| fail(&format!("write: {e}")));
    assert!(g
        .refusal(plenty)
        .unwrap_or_default()
        .contains("lapsed earlier"));
    // Renewed: it may pay; two minutes old: lapsed, and a renewal after that
    // changes nothing.
    let g = with_lease();
    assert_eq!(g.refusal(plenty), None);
    set_mtime(
        SystemTime::now()
            .checked_sub(Duration::from_secs(120))
            .unwrap_or(SystemTime::UNIX_EPOCH),
    );
    let lapsed = g.refusal(plenty).unwrap_or_default();
    assert!(
        lapsed.contains("stopped renewing its lease") && lapsed.contains("spend limit reached"),
        "{lapsed}"
    );
    assert_eq!(g.spendable(plenty), Balances::default());
    set_mtime(SystemTime::now());
    assert!(g
        .refusal(plenty)
        .unwrap_or_default()
        .contains("lapsed earlier"));
    // Dated ahead of this clock (the clock went back): lapsed too.
    let g = with_lease();
    set_mtime(
        SystemTime::now()
            .checked_add(Duration::from_secs(600))
            .unwrap_or(SystemTime::UNIX_EPOCH),
    );
    let back = g.refusal(plenty).unwrap_or_default();
    assert!(back.contains("ahead of this clock"), "{back}");
}

#[test]
fn m_guard_pays_only_above_both_floors() {
    let dir = fresh_dir("m-guard-floor");
    let g = guard(&dir);
    let above = Balances {
        tokens_atto: 1_001,
        gas_wei: 51,
    };
    assert_eq!(g.refusal(above), None);
    let at_tokens = Balances {
        tokens_atto: 1_000,
        gas_wei: 1_000_000,
    };
    let why = g.refusal(at_tokens).unwrap_or_default();
    assert!(
        why.contains("spend limit reached") && why.contains("nothing was paid"),
        "{why}"
    );
    let at_gas = Balances {
        tokens_atto: 1_000_000,
        gas_wei: 50,
    };
    assert!(g.refusal(at_gas).unwrap_or_default().contains("wei of gas"));
    assert!(g.refusal(Balances::default()).is_some());
    // Admission sees only what may still be spent.
    assert_eq!(
        g.spendable(Balances {
            tokens_atto: 1_500,
            gas_wei: 70
        }),
        Balances {
            tokens_atto: 500,
            gas_wei: 20
        }
    );
    assert_eq!(g.spendable(at_tokens).tokens_atto, 0);
    assert_eq!(g.spendable(Balances::default()), Balances::default());
}

/// The marker around every payment: created (owner-only) before it, removed
/// only after a clean one, kept with its reason otherwise; while it exists,
/// no payment may begin.
#[test]
fn m_guard_marks_every_payment_and_keeps_the_mark_unless_it_finished_cleanly() {
    let dir = fresh_dir("m-guard-marker");
    let g = guard(&dir);
    // A clean payment: marked while it runs, unmarked after.
    if let Err(e) = g.begin("a sealed write") {
        fail(&format!("begin: {e}"));
    }
    let mode = std::fs::metadata(&g.halt_file)
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or_else(|e| fail(&format!("marker: {e}")));
    assert_eq!(mode, 0o600, "the marker is its owner's only");
    let during = g.halted().unwrap_or_default();
    assert!(
        during.contains("a sealed write") && during.contains("has not finished cleanly"),
        "{during}"
    );
    // Nothing else may begin while one is in flight (or was interrupted).
    let second = g.begin("a Pointer write").err().unwrap_or_default();
    assert!(second.contains("spending is halted"), "{second}");
    g.finish();
    assert!(!g.halt_file.exists(), "a clean payment removes its marker");
    assert_eq!(g.halted(), None);
    // A payment that did not finish cleanly: the marker stays, with why.
    if let Err(e) = g.begin("a public write") {
        fail(&format!("begin again: {e}"));
    }
    g.fail("a paid write failed after it may have paid (unknown amount): timed out");
    let why = g.halted().unwrap_or_default();
    assert!(
        why.contains("timed out") && why.contains("remove that file"),
        "{why}"
    );
    let refused = g.begin("a sealed write").err().unwrap_or_default();
    assert!(refused.contains("timed out"), "{refused}");
    // A marker that cannot be written: nothing may be paid.
    let nowhere = SpendGuard {
        halt_file: dir.join("no-such-dir").join("spending-halted"),
        ..g.clone()
    };
    let cannot = nowhere.begin("a sealed write").err().unwrap_or_default();
    assert!(
        cannot.contains("cannot record the payment") && cannot.contains("nothing was paid"),
        "{cannot}"
    );
}

#[test]
fn m_guard_a_paid_step_keeps_its_mark_until_it_is_recorded() {
    let dir = fresh_dir("m-guard-awaiting");
    let g = guard(&dir);
    if let Err(e) = g.begin("a public write") {
        fail(&format!("begin: {e}"));
    }
    // Paid and measured, not yet recorded: still marked, saying so (a crash
    // now would pay again on retry, so a restart pays nothing).
    g.awaiting("10 atto of tokens and 5 wei of gas measured");
    let waiting = g.halted().unwrap_or_default();
    assert!(
        waiting.contains("had not recorded") && waiting.contains("10 atto"),
        "{waiting}"
    );
    let other = g.begin("a sealed write").err().unwrap_or_default();
    assert!(other.contains("spending is halted"), "{other}");
    // The same step's next payment keeps the marker (in flight again).
    if let Err(e) = g.begin_next("a Pointer write") {
        fail(&format!("begin_next: {e}"));
    }
    let next = g.halted().unwrap_or_default();
    assert!(
        next.contains("a Pointer write") && next.contains("has not finished cleanly"),
        "{next}"
    );
    let mode = std::fs::metadata(&g.halt_file)
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or_else(|e| fail(&format!("marker: {e}")));
    assert_eq!(mode, 0o600, "a rewritten marker stays its owner's only");
    g.awaiting("1 atto of tokens and 1 wei of gas measured");
    g.finish();
    assert!(!g.halt_file.exists(), "a recorded step removes its marker");
    assert_eq!(g.halted(), None);
}

#[test]
fn m_guard_an_existing_halt_file_refuses_with_its_reason() {
    let dir = fresh_dir("m-guard-halt");
    let g = guard(&dir);
    assert_eq!(g.halted(), None);
    std::fs::write(&g.halt_file, "unix time 1: a paid write failed\n")
        .unwrap_or_else(|e| fail(&format!("write: {e}")));
    let why = g.halted().unwrap_or_default();
    assert!(why.contains("spending is halted"), "{why}");
    assert!(why.contains("a paid write failed"), "{why}");
    assert!(why.contains("remove that file"), "{why}");
}

/// A key file of mode 400, or under a folder others can write to, is refused
/// by the reader itself, whatever launched it.
#[test]
fn m_guard_the_reader_wants_mode_600_and_safe_folders() {
    let dir = fresh_dir("m-guard-key");
    let path = dir.join("wallet.key");
    write_key(&path, TEST_KEY, 0o400);
    assert!(refusal(&path).contains("mode 600"));
    let open_dir = dir.join("open");
    std::fs::create_dir_all(&open_dir).unwrap_or_else(|e| fail(&format!("mkdir: {e}")));
    std::fs::set_permissions(&open_dir, std::fs::Permissions::from_mode(0o777))
        .unwrap_or_else(|e| fail(&format!("chmod: {e}")));
    let inner = open_dir.join("inner");
    std::fs::create_dir_all(&inner).unwrap_or_else(|e| fail(&format!("mkdir: {e}")));
    let under = inner.join("wallet.key");
    write_key(&under, TEST_KEY, 0o600);
    let why = refusal(&under);
    assert!(why.contains("can be written by others"), "{why}");
    std::fs::set_permissions(&open_dir, std::fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|e| fail(&format!("chmod: {e}")));
    assert!(WalletKey::read(&under).is_ok());
}

/// Long hex runs (a signed transaction, its 64-digit signature parts) never
/// reach a log or a record; addresses stay readable.
#[test]
fn m_guard_long_hex_is_elided_from_library_errors() {
    let raw_tx = format!("0x02f8{}", "ab".repeat(120));
    let text = format!(
        "rpc error: tx {raw_tx} rejected by 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266 (r 0x{}, s {})",
        "1".repeat(64),
        "2".repeat(64)
    );
    let shown = forge_autonomi::network::redact_hex(&text);
    assert!(!shown.contains("abababab"), "{shown}");
    assert!(shown.contains("[long hex elided]"), "{shown}");
    assert!(
        shown.contains("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266"),
        "{shown}"
    );
    assert!(
        !shown.contains(&"1".repeat(64)) && !shown.contains(&"2".repeat(64)),
        "{shown}"
    );
    assert_eq!(
        forge_autonomi::network::redact_hex("plain words"),
        "plain words"
    );
}

/// A renewal that stays the latest for longer than the lease's age has
/// lapsed by the archiver's own monotonic clock, even while the wall clock
/// says it is fresh (the clock set back while no renewal came).
#[test]
fn m_guard_a_lease_unrenewed_by_the_monotonic_clock_lapses() {
    let dir = fresh_dir("m-guard-lease-mono");
    let file = dir.join("spend-lease");
    std::fs::write(&file, "").unwrap_or_else(|e| fail(&format!("write: {e}")));
    // Stamped a little ahead (allowed): the wall clock alone keeps it fresh.
    let stamp = SystemTime::now()
        .checked_add(Duration::from_secs(3))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    std::fs::File::options()
        .write(true)
        .open(&file)
        .and_then(|f| f.set_modified(stamp))
        .unwrap_or_else(|e| fail(&format!("set mtime: {e}")));
    let g = SpendGuard {
        lease: Some(Lease::new(file.clone(), Duration::from_secs(1))),
        ..guard(&dir)
    };
    let plenty = Balances {
        tokens_atto: 10_000,
        gas_wei: 1_000,
    };
    assert_eq!(g.refusal(plenty), None);
    std::thread::sleep(Duration::from_millis(1300));
    let why = g.refusal(plenty).unwrap_or_default();
    assert!(why.contains("by this process's own clock"), "{why}");
}
