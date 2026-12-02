//! Who pays for archiving, and push admission. Unit layer (fakes: a fixed
//! price per byte, the sponsor's fake wallet).

mod common;

use common::{fail, FakeForge, FakeStore, Rig, SPONSOR};
use forge_archive::fixtures::{build_demo, DemoStage};
use forge_archive::scratch::fresh_dir;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use forge_archiver::payments::{
    Decision, PaidBy, PushNeeds, MAX_OBJECT_BYTES, MAX_REFS, NO_BUDGET_LIMIT, UNIT,
};
use forge_archiver::{AdmissionAsk, Archiver, ArchiverConfig, Hooks};
use forge_core::store::Balances;

const SMALL: PushNeeds = PushNeeds {
    new_bytes: 4096,
    max_object: 4096,
    max_commit: 4096,
    objects: 3,
    refs_after: 1,
    refs_before: 0,
    ref_updates: 1,
    commits: 1,
    boundary: 1,
    new_ref_bytes: 0,
    tags: 0,
    // The commit stands on its archived parent (the boundary).
    parents: 1,
    walk_bytes: 0,
};

/// Admission of a change to repository `repo_id` (`<owner>/demo`), pushed by
/// its owner.
async fn ask(rig: &Rig, repo_id: u64, owner: &str, private: bool, needs: PushNeeds) -> Decision {
    let full = format!("{owner}/demo");
    rig.archiver
        .admit(AdmissionAsk {
            repo_id,
            full_name: &full,
            owner,
            pusher: owner,
            private,
            needs,
        })
        .await
}

/// A rig whose writes cost 1000 atto per byte and sponsored budget `budget`;
/// repository 70 is `alice/demo`.
fn rig(label: &str, budget: u128) -> Rig {
    rig_in(
        common::config(fresh_dir(label).join("state")),
        label,
        budget,
    )
}

/// [`rig`] keeping public archives in clear: the prices these tests check
/// come from public writes.
fn plain_rig(label: &str, budget: u128) -> Rig {
    rig_in(
        common::plaintext_config(fresh_dir(label).join("state")),
        label,
        budget,
    )
}

fn rig_in(mut cfg: ArchiverConfig, label: &str, budget: u128) -> Rig {
    cfg.sponsor_budget_atto = budget;
    // A refusal for a budget held by unsettled pushes waits at most this.
    cfg.held_budget_wait = Duration::from_secs(5);
    let rig = Rig::with_config(cfg, FakeStore::default(), FakeForge::default());
    rig.store.with(|s| s.price_per_byte = 1000);
    let src = fresh_dir(label).join("src");
    build_demo(&src, DemoStage::One).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    rig.forge.add(70, "alice/demo", false, &src);
    rig
}

async fn archive(rig: &Rig) {
    let aid = rig
        .archiver
        .notify_push(70)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    rig.archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("archive: {e}")));
}

/// Every write (segment, manifest, Pointer) is charged to the
/// repository's owner with its measured cost; the sponsor paid, within the
/// owner's budget.
#[tokio::test]
async fn every_write_is_recorded_against_the_owner() {
    let rig = plain_rig("pp1", 100 * UNIT);
    archive(&rig).await;
    let _ = rig.archiver.process_outbox().await;
    let v = rig
        .archiver
        .account_view("alice", 50)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let whats: Vec<&str> = v.payments.iter().map(|p| p.what.as_str()).collect();
    for w in ["segment", "manifest", "pointer"] {
        assert!(whats.contains(&w), "{w} recorded: {whats:?}");
    }
    assert!(v
        .payments
        .iter()
        .all(|p| p.paid_by == PaidBy::Sponsor && p.wallet.as_deref() == Some(SPONSOR)));
    let segment = v
        .payments
        .iter()
        .find(|p| p.what == "segment")
        .unwrap_or_else(|| fail("segment"));
    assert_eq!(
        segment.storage_atto,
        1000 * u128::from(segment.bytes),
        "the measured cost"
    );
    assert_eq!(
        v.sponsored.storage_atto,
        v.payments.iter().map(|p| p.storage_atto).sum::<u128>()
    );
    assert_eq!(v.per_archive.len(), 1);
    assert_eq!(
        v.per_archive.first().and_then(|(_, n, _)| n.clone()),
        Some("alice/demo".to_string())
    );
    assert!(v.budget_is_default);
}

/// Admission follows the sponsored budget: accepted while what is left
/// covers the estimate (price observed so far), refused with a reason after.
#[tokio::test]
async fn admission_refuses_when_the_budget_is_used_up() {
    let rig = rig("pp2", 100 * UNIT);
    archive(&rig).await;
    let ok = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(ok.ok, "{}", ok.reason);
    assert!(ok.estimate_atto.is_some(), "a price has been observed");
    let spent = rig
        .archiver
        .account_view("alice", 1)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .sponsored
        .storage_atto;
    rig.archiver
        .set_budget("alice", Some(spent))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let no = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(!no.ok);
    assert!(
        no.reason.contains("sponsored archiving budget"),
        "{}",
        no.reason
    );
    assert!(
        no.reason.contains("ask an admin to raise it"),
        "{}",
        no.reason
    );
    // An admin raises it again.
    rig.archiver
        .set_budget("alice", Some(spent + 100 * UNIT))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(ask(&rig, 70, "alice", false, SMALL).await.ok);
}

/// A push estimated over its owner's upload limits is refused
/// before it is accepted, telling the owner where to raise them (a
/// collaborator whom to ask); raised or reset, it is accepted. An account
/// with no budget limit is paid by the wallet, within those limits.
#[tokio::test]
async fn a_push_over_the_upload_limits_is_refused() {
    let rig = rig("pp-limits", 100 * UNIT);
    archive(&rig).await;
    let ok = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(ok.ok, "{}", ok.reason);
    let est = estimate_of(&ok);
    rig.archiver
        .set_push_limits("alice", Some(est - 1), None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let no = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(!no.ok, "over the limit");
    assert!(
        no.reason.contains("over your upload limit of"),
        "{}",
        no.reason
    );
    assert!(
        no.reason.contains("the archive's account page"),
        "{}",
        no.reason
    );
    let full = "alice/demo".to_string();
    let other = rig
        .archiver
        .admit(AdmissionAsk {
            repo_id: 70,
            full_name: &full,
            owner: "alice",
            pusher: "bob",
            private: false,
            needs: SMALL,
        })
        .await;
    assert!(!other.ok);
    assert!(
        other.reason.contains("for alice's repositories")
            && other.reason.contains("they can raise the limit"),
        "{}",
        other.reason
    );
    let (limits, defaults) = rig
        .archiver
        .push_limits("alice")
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!((limits.max_atto, defaults), (est - 1, (false, true)));
    // Raised: accepted.
    rig.archiver
        .set_push_limits("alice", Some(est), None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(ask(&rig, 70, "alice", false, SMALL).await.ok);
    // Reset to the defaults, with no budget limit: the wallet pays.
    rig.archiver
        .set_push_limits("alice", None, None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    rig.archiver
        .set_budget("alice", Some(NO_BUDGET_LIMIT))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let free = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(free.ok, "{}", free.reason);
    assert!(
        free.reason
            .starts_with("paid from the archiver's wallet for alice"),
        "{}",
        free.reason
    );
}

/// A budget held only by an accepted push still settling: the
/// next push waits for it instead of being refused, and is accepted once the
/// first is archived; spent for good, a push is refused at once, as spent.
#[tokio::test]
async fn a_budget_held_by_pushes_in_flight_waits_for_them() {
    let rig = rig("pp2b", 100 * UNIT);
    archive(&rig).await;
    let spent = rig
        .archiver
        .account_view("alice", 1)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .sponsored
        .storage_atto;
    let first = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(first.ok, "{}", first.reason);
    let need: u128 = first
        .estimate_atto
        .as_deref()
        .and_then(|e| e.parse().ok())
        .unwrap_or_else(|| fail("no estimate"));
    let id = first
        .admission_id
        .unwrap_or_else(|| fail("no admission id"));
    // Room for one push and a half: the first, not settled yet, holds it.
    rig.archiver
        .set_budget("alice", Some(spent + need + need / 2))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let settle_first = async {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        rig.archiver
            .settle(70, &[id])
            .unwrap_or_else(|e| fail(&format!("{e}")));
        archive(&rig).await;
        let _ = rig.archiver.process_outbox().await;
    };
    let waited = Instant::now();
    let (second, ()) = tokio::join!(ask(&rig, 70, "alice", false, SMALL), settle_first);
    assert!(second.ok, "{}", second.reason);
    assert!(waited.elapsed() >= Duration::from_millis(1500));
    // Spent for good: refused at once, as spent.
    let now_spent = rig
        .archiver
        .account_view("alice", 1)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .sponsored
        .storage_atto;
    rig.archiver
        .set_budget("alice", Some(now_spent))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let refused_at = Instant::now();
    let spent_up = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(!spent_up.ok);
    assert!(
        spent_up.reason.contains("left, not enough"),
        "{}",
        spent_up.reason
    );
    assert!(refused_at.elapsed() < Duration::from_secs(5));
}

/// Whatever the means, a push bringing an object over the limit is refused.
#[tokio::test]
async fn an_object_over_the_limit_is_refused() {
    let rig = rig("pp4", u128::MAX);
    let big = PushNeeds {
        new_bytes: MAX_OBJECT_BYTES + 1,
        max_object: MAX_OBJECT_BYTES + 1,
        ..SMALL
    };
    let d = ask(&rig, 70, "alice", false, big).await;
    assert!(!d.ok);
    assert!(d.reason.contains("MiB"), "{}", d.reason);
    let refs = PushNeeds {
        refs_after: MAX_REFS + 1,
        ..SMALL
    };
    assert!(
        !ask(&rig, 70, "alice", false, refs).await.ok,
        "too many refs"
    );
}

fn sql(rig: &Rig, stmt: &str) {
    let conn = rusqlite::Connection::open(rig.state_dir.join("archive.db"))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    conn.execute(stmt, [])
        .unwrap_or_else(|e| fail(&format!("{stmt}: {e}")));
}

/// An accepted push reserves its estimate until it is archived, so
/// back-to-back pushes cannot together overshoot the budget; the reservation
/// is released once the archive is clean at a newer generation.
#[tokio::test]
async fn reservations_stop_bursts_overshooting() {
    let rig = rig("pp6", 100 * UNIT);
    archive(&rig).await;
    let first = ask(&rig, 70, "alice", false, SMALL).await;
    let est: u128 = first
        .estimate_atto
        .as_deref()
        .and_then(|e| e.parse().ok())
        .unwrap_or_else(|| fail("estimate"));
    let spent = rig
        .archiver
        .account_view("alice", 1)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .sponsored
        .storage_atto;
    // Room for exactly two pushes: one is reserved already (first), and a
    // second is accepted; a third, before either is archived, is refused.
    rig.archiver
        .set_budget("alice", Some(spent + 2 * est))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(ask(&rig, 70, "alice", false, SMALL).await.ok, "second");
    let third = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(!third.ok, "the burst would overshoot: {}", third.reason);
    // The reservations are kept while anything of the archive is left to pay
    // for (its Pointer update in the outbox), then released once a newer
    // generation is archived and the grace passed (back-dated to skip it).
    archive(&rig).await;
    sql(&rig, "UPDATE reservations SET at = at - 3600");
    let pending = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(
        !pending.ok,
        "the Pointer update is still to be paid: {}",
        pending.reason
    );
    let _ = rig.archiver.process_outbox().await;
    let after = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(after.ok, "released after archiving: {}", after.reason);
}

/// Stopped archives refuse pushes (nothing accepted would stay
/// unarchived); an unreadable payer refuses too.
#[tokio::test]
async fn stopped_archives_refuse_pushes() {
    let rig = rig("pp7", 100 * UNIT);
    archive(&rig).await;
    sql(
        &rig,
        "UPDATE archives SET state = 'frozen', last_error = 'visibility_changed'",
    );
    let d = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(!d.ok);
    assert!(d.reason.contains("stopped"), "{}", d.reason);
    sql(
        &rig,
        "UPDATE archives SET state = 'active', last_error = NULL",
    );
    assert!(ask(&rig, 70, "alice", false, SMALL).await.ok);
}

/// A write that fails after paying is journaled with what it paid
/// (`failed`); a write under way when the archiver stops is `interrupted`.
#[tokio::test]
async fn failed_writes_keep_what_they_paid() {
    let rig = rig("pp9", 100 * UNIT);
    let aid = rig
        .archiver
        .notify_push(70)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    rig.store.unavailable.store(1, Ordering::Relaxed);
    let res = rig.archiver.run_until_clean(&aid, &Hooks::default()).await;
    assert!(res.is_err(), "the outage fails the job");
    rig.store.unavailable.store(0, Ordering::Relaxed);
    let v = rig
        .archiver
        .account_view("alice", 50)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let failed = v
        .payments
        .iter()
        .find(|p| p.status == "failed")
        .unwrap_or_else(|| fail(&format!("a failed write: {:?}", v.payments)));
    assert!(failed.storage_atto > 0, "what it paid is kept");
    assert_eq!(v.sponsored.storage_atto, failed.storage_atto, "and counted");
}

fn estimate_of(d: &Decision) -> u128 {
    d.estimate_atto
        .as_deref()
        .and_then(|e| e.parse().ok())
        .unwrap_or_else(|| fail(&format!("no estimate: {}", d.reason)))
}

async fn sponsored_spent(rig: &Rig, login: &str) -> u128 {
    rig.archiver
        .account_view(login, 1)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .sponsored
        .storage_atto
}

/// Admissions are decided one at a time: two at once, with funds
/// for one, accept exactly one.
#[tokio::test]
async fn concurrent_admissions_cannot_share_funds() {
    let rig = rig("pp11", 100 * UNIT);
    archive(&rig).await;
    let probe = ask(&rig, 70, "alice", false, SMALL).await;
    let est = estimate_of(&probe);
    let spent = sponsored_spent(&rig, "alice").await;
    // Room for the probe's reservation and exactly one more push.
    rig.archiver
        .set_budget("alice", Some(spent + 2 * est))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let (a, b) = tokio::join!(
        ask(&rig, 70, "alice", false, SMALL),
        ask(&rig, 70, "alice", false, SMALL)
    );
    assert_eq!(
        u8::from(a.ok) + u8::from(b.ok),
        1,
        "{} / {}",
        a.reason,
        b.reason
    );
}

/// The sponsor's wallet is reserved across accounts (alice's
/// accepted pushes leave bob nothing), and it needs gas too.
#[tokio::test]
async fn the_sponsors_wallet_is_shared_and_needs_gas() {
    let rig = rig("pp12", 100 * UNIT);
    archive(&rig).await;
    let probe = ask(&rig, 70, "alice", false, SMALL).await;
    let est = estimate_of(&probe);
    rig.store.with(|s| {
        s.sponsor = Some(Balances {
            tokens_atto: 2 * est,
            gas_wei: UNIT,
        });
    });
    assert!(ask(&rig, 70, "alice", false, SMALL).await.ok);
    let bob = ask(&rig, 71, "bob", false, SMALL).await;
    assert!(!bob.ok, "alice's reservations hold the whole wallet");
    assert!(
        bob.reason.contains("the forge's wallet cannot pay"),
        "{}",
        bob.reason
    );
    rig.store.with(|s| {
        s.sponsor = Some(Balances {
            tokens_atto: 1000 * UNIT,
            gas_wei: 0,
        });
    });
    let no_gas = ask(&rig, 71, "bob", false, SMALL).await;
    assert!(!no_gas.ok, "a sponsor without gas cannot pay");
}

/// A wallet that reads as empty because the store is paying for another
/// write is not one to fund: the refusal says to push again. An empty wallet
/// still says to fund it.
#[tokio::test]
async fn a_wallet_busy_paying_is_not_called_empty() {
    let rig = rig("pp40", 100 * UNIT);
    archive(&rig).await;
    rig.store.with(|s| s.sponsor = Some(Balances::default()));
    let empty = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(!empty.ok, "an empty wallet pays nothing");
    assert!(
        empty.reason.contains("the forge's wallet cannot pay"),
        "{}",
        empty.reason
    );
    rig.store.paying.store(true, Ordering::SeqCst);
    let busy = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(
        !busy.ok,
        "nothing is admitted while the wallet cannot be read"
    );
    assert!(
        busy.reason.contains("push again in a minute"),
        "{}",
        busy.reason
    );
    assert!(!busy.reason.contains("fund"), "{}", busy.reason);
    rig.store.paying.store(false, Ordering::SeqCst);
}

/// A write whose cost could not be measured (the balances could
/// not be read after it) is recorded at its estimate, marked unmeasured, and
/// counted: never as free.
#[tokio::test]
async fn unmeasured_writes_count_their_estimate() {
    let rig = rig("pp15", 100 * UNIT);
    rig.store.unmeasured.store(true, Ordering::SeqCst);
    archive(&rig).await;
    let v = rig
        .archiver
        .account_view("alice", 50)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(!v.payments.is_empty());
    for p in &v.payments {
        assert!(!p.measured, "{p:?}");
        assert!(p.storage_atto > 0, "an estimate, not zero: {p:?}");
        // Gas too: before any gas was seen, the minimum the payer needs.
        assert!(p.gas_wei > 0, "an estimate of gas, not zero: {p:?}");
    }
    assert_eq!(
        v.sponsored.storage_atto,
        v.payments.iter().map(|p| p.storage_atto).sum::<u128>()
    );
}

/// A repository whose visibility no longer matches its archive's
/// is refused (the archive would be frozen and the push left unarchived).
#[tokio::test]
async fn a_visibility_change_refuses_pushes() {
    let rig = plain_rig("pp16", 100 * UNIT);
    archive(&rig).await;
    let d = ask(&rig, 70, "alice", true, SMALL).await;
    assert!(!d.ok);
    assert!(d.reason.contains("now private"), "{}", d.reason);
    assert!(ask(&rig, 70, "alice", false, SMALL).await.ok);
}

/// The archiver's mirror must have room for what the push may
/// bring: the whole history stays under half the mirror (128 MiB), so one
/// fetch into an empty mirror (a new network, a fork) always takes it.
#[tokio::test]
async fn the_mirror_must_have_room() {
    let rig = rig("pp17", u128::MAX / 4);
    archive(&rig).await;
    let big = PushNeeds {
        new_bytes: 200 * 1024 * 1024,
        max_object: 1024 * 1024,
        max_commit: 1024 * 1024,
        objects: 300,
        ..SMALL
    };
    let d = ask(&rig, 70, "alice", false, big).await;
    assert!(!d.ok);
    assert!(d.reason.contains("room for"), "{}", d.reason);
    // About 128 MiB of room: 70 MiB fits once, not twice.
    let fits = PushNeeds {
        new_bytes: 70 * 1024 * 1024,
        ..big
    };
    let ok = ask(&rig, 70, "alice", false, fits).await;
    assert!(ok.ok, "{}", ok.reason);
    // That accepted push holds its share of the mirror until archived.
    let second = ask(&rig, 70, "alice", false, fits).await;
    assert!(!second.ok, "{}", second.reason);
}

/// Price marks lost (a database from before they were kept) are
/// rebuilt from the recorded payments when the archiver opens.
#[tokio::test]
async fn price_marks_are_rebuilt_from_payments() {
    let rig = plain_rig("pp18", 100 * UNIT);
    archive(&rig).await;
    let before = estimate_of(&ask(&rig, 70, "alice", false, SMALL).await);
    sql(&rig, "DELETE FROM price_marks");
    let rig = rig.restart();
    let after = estimate_of(&ask(&rig, 70, "alice", false, SMALL).await);
    assert_eq!(before, after, "the observed prices, not the bootstrap ones");
}

/// A reservation is released only once the forge settled it (the
/// change published or abandoned) and the observation started then is
/// archived; settling also starts that observation.
#[tokio::test]
async fn reservations_wait_for_settlement() {
    let rig = rig("pp19", 100 * UNIT);
    archive(&rig).await;
    let _ = rig.archiver.process_outbox().await;
    let d = ask(&rig, 70, "alice", false, SMALL).await;
    let id = d.admission_id.unwrap_or_else(|| fail("an admission id"));
    let est = estimate_of(&d);
    let spent = sponsored_spent(&rig, "alice").await;
    rig.archiver
        .set_budget("alice", Some(spent + est))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    // Archived (a reconciliation, say) before the push is settled: still held.
    archive(&rig).await;
    let _ = rig.archiver.process_outbox().await;
    assert!(
        !ask(&rig, 70, "alice", false, SMALL).await.ok,
        "held until settled"
    );
    // Settled: a new generation; once it is archived the reservation goes.
    assert_eq!(rig.archiver.settle(70, &[id]).ok(), Some(1));
    let aid = rig
        .archiver
        .notify_push(70)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    rig.archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let _ = rig.archiver.process_outbox().await;
    let after = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(
        after.ok,
        "released after the settled observation: {}",
        after.reason
    );
}

/// With its mirror evicted (after an admission cached the head's
/// history bound), admission still checks the mirror first, rehydrates it from
/// the store (as a job would), then measures and accepts; the mirror is warm
/// again afterwards.
#[tokio::test]
async fn a_cold_mirror_is_rehydrated_before_admitting() {
    let rig = rig("pp20", 100 * UNIT);
    archive(&rig).await;
    let _ = rig.archiver.process_outbox().await;
    // An admission first: the history bound of this head is now cached.
    assert!(ask(&rig, 70, "alice", false, SMALL).await.ok);
    rig.archiver
        .evict_local_caches()
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let mirrors = rig.state_dir.join("mirrors");
    let empty = std::fs::read_dir(&mirrors).map_or(true, |mut d| d.next().is_none());
    assert!(empty, "the mirror was evicted");
    let d = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(d.ok, "{}", d.reason);
    let warm = std::fs::read_dir(&mirrors).is_ok_and(|mut d| d.next().is_some());
    assert!(warm, "rehydrated by the admission");
}

/// An `owner/name` a manifest cannot carry is refused, and a
/// collaborator's push learns why without the owner's figures.
#[tokio::test]
async fn names_and_collaborators() {
    let rig = rig("pp21", 100 * UNIT);
    let long = format!("alice/{}", "n".repeat(195));
    let d = rig
        .archiver
        .admit(AdmissionAsk {
            repo_id: 70,
            full_name: &long,
            owner: "alice",
            pusher: "alice",
            private: false,
            needs: SMALL,
        })
        .await;
    assert!(!d.ok);
    assert!(d.reason.contains("does not fit"), "{}", d.reason);
    rig.archiver
        .set_budget("alice", Some(0))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let by_bob = rig
        .archiver
        .admit(AdmissionAsk {
            repo_id: 70,
            full_name: "alice/demo",
            owner: "alice",
            pusher: "bob",
            private: false,
            needs: SMALL,
        })
        .await;
    assert!(!by_bob.ok);
    assert!(
        !by_bob.reason.contains("ANT"),
        "no amounts for bob: {}",
        by_bob.reason
    );
    let by_alice = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(
        by_alice.reason.contains("0 ANT left"),
        "{}",
        by_alice.reason
    );
}

/// A change no admission reserved for (made in the forge's pages
/// and seen by the reconciler) is paid by the sponsor only from free funds:
/// never with funds reserved for another accepted push.
#[tokio::test]
async fn unreserved_changes_never_take_funds_reserved_for_others() {
    let rig = rig("pp22", 100 * UNIT);
    archive(&rig).await;
    let _ = rig.archiver.process_outbox().await;
    let src = fresh_dir("pp22").join("src2");
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    rig.forge.add(70, "alice/demo", false, &src);
    // The sponsor's whole wallet is promised to bob's accepted push.
    rig.store.with(|s| {
        s.sponsor = Some(Balances {
            tokens_atto: 1000 * UNIT,
            gas_wei: UNIT,
        });
    });
    let bob = ask(
        &rig,
        71,
        "bob",
        false,
        PushNeeds {
            new_bytes: 1,
            ..SMALL
        },
    )
    .await;
    assert!(bob.ok, "{}", bob.reason);
    rig.store.with(|s| {
        s.sponsor = Some(Balances {
            tokens_atto: estimate_of(&bob),
            gas_wei: UNIT,
        });
    });
    let aid = rig
        .archiver
        .notify_push(70)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let waiting = rig.archiver.run_until_clean(&aid, &Hooks::default()).await;
    let why = waiting.err().map(|e| e.to_string()).unwrap_or_default();
    assert!(why.contains("promised to other pushes"), "{why}");
    assert!(why.contains("an admin raises the budget"), "{why}");
    // With free funds, the sponsor takes the writes.
    rig.store.with(|s| s.sponsor = None);
    rig.archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let v = rig
        .archiver
        .account_view("alice", 50)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let newest = v
        .payments
        .iter()
        .find(|p| p.what == "segment")
        .unwrap_or_else(|| fail("a segment"));
    assert_eq!(newest.paid_by, PaidBy::Sponsor);
}

/// A change no admission reserved for (made in the forge's pages
/// and seen by the reconciler) is paid by the sponsor only within the owner's
/// budget: with the budget spent, its archiving waits ("no room") and the
/// sponsor pays nothing more.
#[tokio::test]
async fn unreserved_changes_stay_within_the_budget() {
    let rig = rig("pp35", 100 * UNIT);
    archive(&rig).await;
    let _ = rig.archiver.process_outbox().await;
    let spent = sponsored_spent(&rig, "alice").await;
    assert!(spent > 0, "the first archiving was paid");
    rig.archiver
        .set_budget("alice", Some(spent))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let src = fresh_dir("pp35").join("src2");
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    rig.forge.add(70, "alice/demo", false, &src);
    let aid = rig
        .archiver
        .notify_push(70)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let waiting = rig.archiver.run_until_clean(&aid, &Hooks::default()).await;
    let why = waiting.err().map(|e| e.to_string()).unwrap_or_default();
    assert!(why.contains("sponsored budget has no room"), "{why}");
    assert_eq!(
        sponsored_spent(&rig, "alice").await,
        spent,
        "the sponsor paid nothing more"
    );
}

/// The operator moves the archiver to another wallet while an
/// accepted push waits: its reservation, held on the earlier wallet, moves to
/// the new one only with funds there that no other accepted push holds (here
/// bob's, accepted on the new wallet, holds them all: alice's archiving
/// waits); then the new wallet pays alice's writes.
#[tokio::test]
async fn reservations_on_an_earlier_wallet_move_with_free_funds() {
    const NEW_WALLET: &str = "0xnewwallet";
    let rig = rig("pp36", 100 * UNIT);
    archive(&rig).await;
    let _ = rig.archiver.process_outbox().await;
    let alice = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(alice.ok, "{}", alice.reason);
    let src = fresh_dir("pp36").join("src2");
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    rig.forge.add(70, "alice/demo", false, &src);
    rig.store.with(|s| s.payer = Some(NEW_WALLET.to_string()));
    let bob = ask(
        &rig,
        71,
        "bob",
        false,
        PushNeeds {
            new_bytes: 1,
            ..SMALL
        },
    )
    .await;
    assert!(bob.ok, "{}", bob.reason);
    rig.store.with(|s| {
        s.sponsor = Some(Balances {
            tokens_atto: estimate_of(&bob),
            gas_wei: UNIT,
        });
    });
    let aid = rig
        .archiver
        .notify_push(70)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let waiting = rig.archiver.run_until_clean(&aid, &Hooks::default()).await;
    let why = waiting.err().map(|e| e.to_string()).unwrap_or_default();
    assert!(why.contains("promised to other pushes"), "{why}");
    rig.store.with(|s| s.sponsor = None);
    rig.archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let v = rig
        .archiver
        .account_view("alice", 50)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let newest = v
        .payments
        .iter()
        .find(|p| p.what == "segment")
        .unwrap_or_else(|| fail("a segment"));
    assert_eq!(newest.wallet.as_deref(), Some(NEW_WALLET), "{newest:?}");
    assert_eq!(newest.paid_by, PaidBy::Sponsor);
}

/// A wallet switch moves the archive's reservations: what other
/// changes hold leaves them out, and after the move they count on the new
/// wallet (on the owner's budget throughout).
#[test]
fn reservations_follow_a_wallet_switch() {
    let db = forge_archiver::db::Db::open(&fresh_dir("pp24").join("db.sqlite"))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let r =
        |archive: &str, by: PaidBy, wallet: &str, atto: u128| forge_archiver::db::PushReservation {
            login: "alice".to_string(),
            archive_id: archive.to_string(),
            paid_by: by,
            wallet: wallet.to_string(),
            atto,
            gas_wei: 1,
            bytes: 10,
            manifest_bytes: 1,
            segments: 1,
            walk_bytes: 0,
            refs: 0,
        };
    let ok =
        |x: Result<i64, forge_archiver::db::DbError>| x.unwrap_or_else(|e| fail(&format!("{e}")));
    ok(db.reserve(&r("a1", PaidBy::Sponsor, "0xold", 5), 1));
    ok(db.reserve(&r("a2", PaidBy::Sponsor, "0xsponsor", 7), 1));
    let held = |w: &str, a: &str, others: bool| {
        if others {
            db.reserved_by_others("alice", w, a)
        } else {
            db.reserved("alice", w, a)
        }
        .unwrap_or_else(|e| fail(&format!("{e}")))
    };
    assert_eq!(held("0xsponsor", "a1", false).wallet_atto, 7);
    assert_eq!(
        held("0xsponsor", "a3", false).budget_atto,
        12,
        "the budget holds both"
    );
    assert_eq!(
        held("0xsponsor", "a2", true).wallet_atto,
        0,
        "its own left out"
    );
    assert_eq!(
        held("0xsponsor", "a2", true).mirror_bytes,
        10,
        "but not its room"
    );
    db.move_reservations("a1", PaidBy::Sponsor, "0xsponsor")
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let all = held("0xsponsor", "a3", false);
    assert_eq!(
        (all.wallet_atto, all.budget_atto),
        (12, 12),
        "both on the new wallet now"
    );
    assert_eq!(
        held("0xold", "a3", false).wallet_atto,
        0,
        "none left on the old wallet"
    );
    let holds = db
        .reservations_of("a1")
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        holds.payers,
        vec![("sponsor".to_string(), "0xsponsor".to_string())]
    );
    assert_eq!(holds.atto, 5);
}

/// Errors stored where every reader of a repository sees them
/// (the archive's `last_error`, the outbox) never carry a wallet's amounts.
#[test]
fn public_errors_carry_no_amounts() {
    use forge_archiver::db::public_error;
    let wallet = "store refused: Insufficient tokens to pay for quotes. Have: 80000000000000000 atto, need: 93000000000000000 atto";
    let chain =
        "insufficient funds for gas * price + value: have 120000000000000 want 990000000000000";
    for e in [wallet, chain] {
        let p = public_error(e);
        assert!(
            !p.contains("80000000000000000") && !p.contains("120000000000000"),
            "{p}"
        );
        assert!(p.contains("holds too little"), "{p}");
        assert!(
            p.contains("archiver's own wallet") && p.contains("operator"),
            "it names the operator's wallet, the only one that pays: {p}"
        );
    }
    let other = public_error("pointer update failed after 12345678901234 attempts at 0xabc");
    assert!(!other.contains("12345678901234"), "{other}");
    assert!(other.contains("0xabc"), "{other}");
    assert_eq!(
        public_error("store unavailable: timed out after 30s"),
        "store unavailable: timed out after 30s"
    );
    // A network outage stays as it is.
    let peers = "store unavailable: Insufficient peers: 0/1 quorum-recognised peers";
    assert_eq!(public_error(peers), peers);
}

/// A write that fails after paying at a higher price (measured)
/// raises the prices admission estimates with, as a successful one would.
#[tokio::test]
async fn a_measured_failed_write_raises_the_prices_seen() {
    let rig = rig("pp26", 100 * UNIT);
    archive(&rig).await;
    let _ = rig.archiver.process_outbox().await;
    let before = estimate_of(&ask(&rig, 71, "bob", false, SMALL).await);
    // The next writes cost ten thousand times as much per byte (more per
    // chunk than the first archive's 2 MB segment), and fail after paying.
    let src = fresh_dir("pp26").join("src2");
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    rig.forge.add(70, "alice/demo", false, &src);
    rig.store.with(|s| s.price_per_byte = 10_000_000);
    rig.store.unavailable.store(1, Ordering::Relaxed);
    let aid = rig
        .archiver
        .notify_push(70)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let res = rig.archiver.run_until_clean(&aid, &Hooks::default()).await;
    assert!(res.is_err(), "the write fails");
    rig.store.unavailable.store(0, Ordering::Relaxed);
    let v = rig
        .archiver
        .account_view("alice", 50)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(
        v.payments
            .iter()
            .any(|p| p.status == "failed" && p.measured),
        "{:?}",
        v.payments
    );
    let after = estimate_of(&ask(&rig, 72, "carol", false, SMALL).await);
    let rows: Vec<String> = v
        .payments
        .iter()
        .map(|p| {
            format!(
                "{} {} {} {} {}",
                p.what, p.status, p.measured, p.bytes, p.storage_atto
            )
        })
        .collect();
    assert!(after > before, "{after} > {before}: {rows:?}");
}

/// The splitter walks an archive's accepted changes not archived
/// yet together, within `WALK_OUTPUT_CAP`: a push whose walk would take them
/// over it is refused (pushes observed together never exceed the walk).
#[tokio::test]
async fn accepted_walks_stay_within_the_splitters_cap() {
    use forge_archive::pipeline::WALK_OUTPUT_CAP;
    let rig = rig("pp27", 100 * UNIT);
    archive(&rig).await;
    let _ = rig.archiver.process_outbox().await;
    let half = WALK_OUTPUT_CAP as u64 / 2;
    let walk = |w: u64| PushNeeds {
        walk_bytes: w,
        ..SMALL
    };
    let first = ask(&rig, 70, "alice", false, walk(half)).await;
    assert!(first.ok, "{}", first.reason);
    let second = ask(&rig, 70, "alice", false, walk(half)).await;
    assert!(second.ok, "exactly the cap: {}", second.reason);
    let third = ask(&rig, 70, "alice", false, walk(1)).await;
    assert!(!third.ok, "over the cap");
    assert!(third.reason.contains("to go through"), "{}", third.reason);
    // Another archive's walk is its own.
    let other = ask(&rig, 71, "bob", false, walk(half)).await;
    assert!(other.ok, "{}", other.reason);
}

/// An archiver upgraded from one that kept marks from successful
/// writes only raises them from the measured failed writes in its journal
/// when it starts (marks only rise).
#[tokio::test]
async fn marks_catch_up_with_past_failed_writes() {
    let rig = plain_rig("pp28", 100 * UNIT);
    archive(&rig).await;
    let _ = rig.archiver.process_outbox().await;
    let src = fresh_dir("pp28").join("src2");
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    rig.forge.add(70, "alice/demo", false, &src);
    rig.store.with(|s| s.price_per_byte = 10_000_000);
    rig.store.unavailable.store(1, Ordering::Relaxed);
    let aid = rig
        .archiver
        .notify_push(70)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let res = rig.archiver.run_until_clean(&aid, &Hooks::default()).await;
    assert!(res.is_err(), "the write fails");
    rig.store.unavailable.store(0, Ordering::Relaxed);
    let raised = estimate_of(&ask(&rig, 71, "bob", false, SMALL).await);
    let Rig {
        state_dir,
        store,
        forge,
        key,
        archiver,
        ..
    } = rig;
    drop(archiver);
    // As an older archiver left it: marks from the successful writes only.
    let db = state_dir.join("archive.db");
    {
        let c = rusqlite::Connection::open(&db).unwrap_or_else(|e| fail(&format!("{e}")));
        c.execute_batch(
            "DELETE FROM price_marks;
             INSERT INTO price_marks (kind, atto)
               SELECT 'chunk', '1' UNION SELECT 'pointer', '1' UNION SELECT 'gas_write', '1';",
        )
        .unwrap_or_else(|e| fail(&format!("{e}")));
    }
    let mut cfg = common::plaintext_config(state_dir.clone());
    cfg.sponsor_budget_atto = 100 * UNIT;
    let archiver = Archiver::open(cfg, key.clone(), store.clone(), forge.clone())
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let rig = Rig {
        state_dir,
        store,
        forge,
        key,
        archiver,
        plaintext: true,
    };
    let after = estimate_of(&ask(&rig, 72, "carol", false, SMALL).await);
    assert!(
        after >= raised,
        "{after} >= {raised}: the failed write's price is back"
    );
}

/// A price learned too low (here the fake store's tiny prices, as
/// a write paying for only some of its chunks would teach) never takes an
/// estimate below the configured floor (the devnet's measured prices); with
/// no floor, the same history estimates lower.
#[tokio::test]
async fn estimates_never_drop_below_the_floor() {
    use forge_archiver::payments::{Observed, DEVNET_PRICE_FLOOR};
    let estimate_with = |floor: Observed, label: &'static str| async move {
        let mut cfg = common::config(fresh_dir(label).join("state"));
        cfg.sponsor_budget_atto = 1_000 * UNIT;
        cfg.price_floor = floor;
        let rig = Rig::with_config(cfg, FakeStore::default(), FakeForge::default());
        rig.store.with(|s| s.price_per_byte = 1000);
        let src = fresh_dir(label).join("src");
        build_demo(&src, DemoStage::One).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
        rig.forge.add(70, "alice/demo", false, &src);
        archive(&rig).await;
        let _ = rig.archiver.process_outbox().await;
        estimate_of(&ask(&rig, 71, "bob", false, SMALL).await)
    };
    let floored = estimate_with(DEVNET_PRICE_FLOOR, "pp29-floor").await;
    let bare = estimate_with(Observed::default(), "pp29-bare").await;
    // A segment, a manifest (three chunks each, at least) and a Pointer update.
    let least = 6 * DEVNET_PRICE_FLOOR.chunk_atto + DEVNET_PRICE_FLOOR.pointer_atto;
    assert!(floored >= least, "{floored} >= {least}");
    assert!(bare < floored, "{bare} < {floored}");
}

/// A private upload stored and paid whose answer is lost (as if the
/// archiver stopped before recording it) is retried with the same sealed
/// bytes: one ciphertext of the segment in the store, not two (on Autonomi,
/// its chunks are then already stored, and not paid again).
#[tokio::test]
async fn a_retried_private_upload_sends_the_same_bytes() {
    let rig = rig("pp31", 100 * UNIT);
    let src = fresh_dir("pp31").join("src");
    build_demo(&src, DemoStage::One).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    rig.forge.add(70, "alice/demo", true, &src);
    rig.store.lose_private_answers.store(1, Ordering::SeqCst);
    let aid = rig
        .archiver
        .notify_push(70)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let first = rig.archiver.run_until_clean(&aid, &Hooks::default()).await;
    assert!(first.is_err(), "the lost answer fails the job");
    let stored_after_first = rig.store.with(|s| s.private.len());
    rig.archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    // The segment's ciphertext once; then the manifest.
    let stored = rig.store.with(|s| s.private.len());
    assert_eq!(
        stored_after_first, 1,
        "the segment, stored before the answer was lost"
    );
    assert_eq!(
        stored, 2,
        "the same segment bytes again (not a second copy), and the manifest"
    );
}

/// An account with a large ledger (100,000 payments over 1,000
/// archives) opens in one pass: the 100 archives with the newest payments
/// listed, every one counted, each one's totals exact.
#[tokio::test]
async fn a_large_ledger_opens_in_one_pass() {
    let rig = rig("pp34", 100 * UNIT);
    sql(
        &rig,
        "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 99999)
         INSERT INTO payments (at, login, archive_id, version, what, bytes, storage_atto, gas_wei, paid_by, wallet)
         SELECT 1, 'alice', printf('%064x', i % 1000), 1, 'segment', 10, '7', '3', 'sponsor', NULL FROM n",
    );
    let started = std::time::Instant::now();
    let v = rig
        .archiver
        .account_view("alice", 50)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let took = started.elapsed();
    assert!(took.as_secs() < 5, "{took:?}");
    assert_eq!(v.archives_total, 1_000);
    assert_eq!(v.per_archive.len(), forge_archiver::ACCOUNT_MAX_ARCHIVES);
    // The newest payment is of archive 99,999 % 1,000 = 999: listed first.
    let first = v.per_archive.first().unwrap_or_else(|| fail("an archive"));
    assert_eq!(first.0, format!("{:064x}", 999));
    // 100 payments each: 1,000 bytes, 700 atto, 300 wei.
    assert_eq!(
        (
            first.2.writes,
            first.2.bytes,
            first.2.storage_atto,
            first.2.gas_wei
        ),
        (100, 1_000, 700, 300)
    );
    assert_eq!(v.sponsored.storage_atto, 700_000);
}

/// An archive account belongs to the forge account holding the
/// name (its permanent id). When the name changes hands, the newcomer starts
/// with a fresh account: the previous holder's budget and history are set
/// aside, never inherited.
#[tokio::test]
async fn a_reused_name_does_not_inherit_the_previous_holders_account() {
    let rig = rig("pp-account", 100 * UNIT);
    rig.forge.with(|f| f.ids.insert("alice".to_string(), 1));
    rig.archiver
        .set_budget("alice", Some(7 * UNIT))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(ask(&rig, 70, "alice", false, SMALL).await.ok);
    archive(&rig).await;
    rig.archiver
        .ensure_account("alice")
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let before = rig
        .archiver
        .account_view("alice", 10)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(before.budget_atto, 7 * UNIT);
    assert!(!before.payments.is_empty(), "alice paid for her archive");
    // Alice renames herself; someone else registers "alice" (id 2).
    rig.forge.with(|f| f.ids.insert("alice".to_string(), 2));
    rig.archiver
        .ensure_account("alice")
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let after = rig
        .archiver
        .account_view("alice", 10)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(
        after.budget_is_default,
        "a fresh account, not the previous holder's budget"
    );
    assert!(after.payments.is_empty(), "no inherited payment history");
    // The previous holder (id 1) shows up under a new name: her account
    // (budget, history) follows her, and renaming never resets a budget.
    rig.forge.with(|f| f.ids.insert("alicia".to_string(), 1));
    rig.archiver
        .ensure_account("alicia")
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let moved = rig
        .archiver
        .account_view("alicia", 10)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        moved.budget_atto,
        7 * UNIT,
        "the budget followed the rename"
    );
    assert_eq!(
        moved.payments.len(),
        before.payments.len(),
        "so did the history"
    );
}

/// The hard ref limit holds across concurrent pushes: each push
/// alone fits, but the refs an accepted push (not archived yet) may add count
/// against the next one's.
#[tokio::test]
async fn concurrent_pushes_cannot_cross_the_ref_limit_together() {
    let rig = rig("pp-refs", 100 * UNIT);
    archive(&rig).await;
    let near = PushNeeds {
        refs_after: forge_archiver::payments::MAX_REFS,
        ref_updates: 1,
        ..SMALL
    };
    let first = ask(&rig, 70, "alice", false, near).await;
    assert!(first.ok, "{}", first.reason);
    let second = ask(&rig, 70, "alice", false, near).await;
    assert!(
        !second.ok,
        "a second push reaching the limit while the first is pending"
    );
    assert!(second.reason.contains("at most"), "{}", second.reason);
}

/// A name that changed hands is checked by the next job
/// itself, before its first payment: a repository of the name's new holder,
/// archived in the background (no push admission, no account request), never
/// pays from the previous holder's account.
#[tokio::test]
async fn a_background_job_after_a_name_changed_hands_pays_from_the_new_holders_account() {
    let rig = rig("pp-account-job", 100 * UNIT);
    rig.forge.with(|f| f.ids.insert("alice".to_string(), 1));
    rig.archiver
        .set_budget("alice", Some(7 * UNIT))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    // Paid for by alice (id 1): her binding was checked moments ago.
    archive(&rig).await;
    // Alice renames herself; someone else (id 2) registers "alice" and owns
    // a repository the reconciler finds.
    rig.forge.with(|f| {
        f.ids.insert("alice".to_string(), 2);
        f.ids.insert("alicia".to_string(), 1);
    });
    let src = fresh_dir("pp-account-job").join("other");
    build_demo(&src, DemoStage::One).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    rig.forge.add(71, "alice/other", false, &src);
    let aid = rig
        .archiver
        .notify_push(71)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    rig.archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("archive: {e}")));
    let newcomer = rig
        .archiver
        .account_view("alice", 10)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(
        newcomer.budget_is_default,
        "the newcomer's account, not the previous holder's budget"
    );
    assert_eq!(newcomer.archives_total, 1, "only the newcomer's repository");
    assert!(
        newcomer
            .per_archive
            .iter()
            .all(|(_, name, _)| name.as_deref() != Some("alice/demo")),
        "{:?}",
        newcomer.per_archive
    );
    rig.archiver
        .ensure_account("alicia")
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let former = rig
        .archiver
        .account_view("alicia", 10)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        former.budget_atto,
        7 * UNIT,
        "the budget followed its holder"
    );
    assert_eq!(former.archives_total, 1, "with her one archive's payments");
}

/// History the forge holds that no archived version holds
/// and no accepted push reserved (a fork Gitea copied, an archive started
/// again on a new network) is never stood on by a push: the push waits until
/// the reconciler has archived it (paid by its owner), then is admitted. A
/// repository's first push, and pushes after an accepted one still being
/// archived, are admitted as before.
#[tokio::test]
async fn a_push_on_history_no_version_holds_waits_for_it() {
    let rig = rig("pp-unarchived", 100 * UNIT);
    let on_existing = PushNeeds {
        refs_before: 3,
        refs_after: 3,
        ..SMALL
    };
    let first = ask(&rig, 70, "alice", false, on_existing).await;
    assert!(!first.ok, "no head, nothing reserved, history in the forge");
    assert!(first.reason.contains("not stored yet"), "{}", first.reason);
    assert!(first.wake, "the reconciler is woken for it");
    // A repository's first content stands on nothing.
    let fresh = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(fresh.ok, "{}", fresh.reason);
    // While that push is accepted and not archived, the next stands on it.
    let next = ask(&rig, 70, "alice", false, on_existing).await;
    assert!(next.ok, "{}", next.reason);
    // Once archived, history has a head.
    archive(&rig).await;
    let after = ask(&rig, 70, "alice", false, on_existing).await;
    assert!(after.ok, "{}", after.reason);
}

/// A push accepted for a repository then deleted (its
/// archive tombstoned, its generation never cleaned) does not keep its
/// reservation: the next admission releases it, so the owner's budget and
/// the sponsor's free funds are not reduced for good.
#[tokio::test]
async fn a_deleted_repositorys_reservation_is_released() {
    let rig = rig("pp-tomb", 100 * UNIT);
    archive(&rig).await;
    let accepted = ask(&rig, 70, "alice", false, SMALL).await;
    assert!(accepted.ok, "{}", accepted.reason);
    let aid70 = rig.archiver.archive_id_for(70).to_hex();
    let count = || -> i64 {
        let conn = rusqlite::Connection::open(rig.state_dir.join("archive.db"))
            .unwrap_or_else(|e| fail(&format!("{e}")));
        conn.query_row(
            "SELECT COUNT(*) FROM reservations WHERE archive_id = ?1",
            [&aid70],
            |r| r.get(0),
        )
        .unwrap_or_else(|e| fail(&format!("{e}")))
    };
    assert_eq!(count(), 1, "held for the accepted push");
    // The repository is deleted before it is archived again.
    rig.forge.with(|f| f.repos.remove(&70));
    let aid = rig
        .archiver
        .notify_push(70)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let _ = rig.archiver.run_until_clean(&aid, &Hooks::default()).await;
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(st.state, forge_archiver::ArchiveState::Tombstoned);
    // (What the worker publishes meanwhile: the outbox drained.)
    let _ = rig.archiver.process_outbox().await;
    // Any later admission releases it.
    let _ = ask(&rig, 71, "alice", false, SMALL).await;
    assert_eq!(count(), 0, "released");
}
