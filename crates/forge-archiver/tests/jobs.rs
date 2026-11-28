//! Archiver job runner: persisted phases, generations, outbox, Pointer, lifecycle.
//! Unit layer (fakes).

mod common;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use common::{fail, Rig};
use forge_archive::fixtures::{build_demo, build_secret, DemoStage};
use forge_archive::git::Git;
use forge_archive::scratch::fresh_dir;
use forge_archiver::budget::ByteBudget;
use forge_archiver::payments::PushNeeds;
use forge_archiver::{AdmissionAsk, ArchiveState, Hooks, JobError, Phase};
use forge_core::archive_id::archive_id;
use forge_core::digest::Digest;
use forge_core::envelope::open_manifest;

fn demo(label: &str) -> std::path::PathBuf {
    let dir = fresh_dir(label).join("src");
    build_demo(&dir, DemoStage::One).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    dir
}

fn refs(dir: &std::path::Path) -> Vec<(String, String)> {
    Git::new(dir).refs().unwrap_or_default()
}

async fn archive(rig: &Rig, repo_id: u64, hooks: &Hooks) -> Result<Vec<u64>, JobError> {
    let aid = rig
        .archiver
        .notify_push(repo_id)
        .unwrap_or_else(|e| fail(&format!("notify: {e}")));
    rig.archiver.run_until_clean(&aid, hooks).await
}

/// Whether the next push to `alice/demo` (repository `repo_id`) is refused
/// because changes accepted earlier could not be archived (the archive is
/// stranded). A refused push reserves nothing.
async fn refused_as_stranded(rig: &Rig, repo_id: u64) -> bool {
    let d = rig
        .archiver
        .admit(AdmissionAsk {
            repo_id,
            full_name: "alice/demo",
            owner: "alice",
            pusher: "alice",
            private: false,
            needs: PushNeeds::default(),
        })
        .await;
    !d.ok && d.reason.contains("could not be archived")
}

/// Everything accepted for archive `aid` is stored: no generation waits, no
/// error is kept, no job is in flight and the Pointer is not behind.
fn settled(rig: &Rig, aid: &Digest) -> bool {
    let st = rig
        .archiver
        .archive_state(aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    st.change_gen == st.clean_gen
        && st.last_error.is_none()
        && st.pointer_pending_since.is_none()
        && !rig.archiver.has_pending_job(aid).unwrap_or(true)
}

#[tokio::test]
async fn first_push_commits_v1_outbox_pointer_status_and_recovery_card() {
    let rig = Rig::plaintext("j1");
    let src = demo("j1");
    rig.forge.add(7, "alice/demo", false, &src);
    let versions = archive(&rig, 7, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(versions, vec![1]);
    let aid = archive_id("test-forge", 7);
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        (st.head_version, st.state, st.change_gen, st.clean_gen),
        (1, ArchiveState::Active, 1, 1)
    );
    let report = rig
        .archiver
        .process_outbox()
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(report.failed, 0);
    // Pointer now targets the committed manifest envelope on the store.
    let card = rig
        .archiver
        .recovery_card(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let card = card.unwrap_or_else(|| fail("no recovery card"));
    let target = rig
        .store
        .with(|s| s.pointers.get(&card.pointer_address).copied());
    let envelope = target
        .and_then(|t| rig.store.with(|s| s.public.get(&t).cloned()))
        .unwrap_or_default();
    let opened =
        open_manifest(&envelope, &rig.key.public(), &aid).unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(opened.manifest.version, 1);
    // Status names the archived version, only for archived branch tips.
    let main_tip = refs(&src)
        .into_iter()
        .find(|(n, _)| n == "refs/heads/main")
        .map(|(_, o)| o)
        .unwrap_or_default();
    let statuses = rig.forge.with(|f| f.statuses.clone());
    assert!(
        statuses.iter().any(|(r, sha, state, d)| r == "alice/demo"
            && *sha == main_tip
            && state == "success"
            && d.contains("v1")),
        "{statuses:?}"
    );
    assert!(st.push_seen_at.is_some() && st.archived_at.is_some());
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(st.discoverable_at.is_some(), "three lags recorded");
}

#[tokio::test]
async fn unchanged_push_is_a_no_op() {
    let rig = Rig::new("j2");
    let src = demo("j2");
    rig.forge.add(8, "alice/demo", false, &src);
    archive(&rig, 8, &Hooks::default()).await.ok();
    let puts = rig.store.with(|s| s.public_puts);
    let versions = archive(&rig, 8, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(versions.is_empty());
    assert_eq!(rig.store.with(|s| s.public_puts), puts, "no store writes");
}

/// Pull-request heads alone (Gitea writes one whenever anyone who can read
/// the repository opens a pull request; the owner pays for every version)
/// wait for the next push or the batch time; an operator's flush takes them
/// at once.
#[tokio::test]
async fn pull_request_heads_alone_wait_for_a_push_or_the_batch_time() {
    let rig = Rig::new("j2b");
    let src = demo("j2b");
    rig.forge.add(9, "alice/demo", false, &src);
    let first = archive(&rig, 9, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(first, vec![1]);
    let git = Git::new(&src);
    let set = |name: &str| {
        let tip = git
            .run_text(&["rev-parse", "refs/heads/main"])
            .unwrap_or_else(|e| fail(&format!("{e}")));
        git.run_text(&["update-ref", name, tip.trim()])
            .unwrap_or_else(|e| fail(&format!("{e}")));
    };
    let listed = |name: &'static str| {
        let archiver = rig.archiver.clone();
        async move {
            let opened = archiver
                .head(&archive_id("test-forge", 9))
                .await
                .unwrap_or_else(|e| fail(&format!("{e}")));
            opened.is_some_and(|o| o.manifest.refs.iter().any(|r| r.name == name))
        }
    };
    let puts = rig.store.with(|s| s.public_puts);
    set("refs/pull/1/head");
    let waited = archive(&rig, 9, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(waited.is_empty(), "a pull-request head alone waits");
    assert_eq!(rig.store.with(|s| s.public_puts), puts, "no store writes");
    // A push (here a new branch) takes it with it.
    set("refs/heads/feature");
    let pushed = archive(&rig, 9, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(pushed, vec![2]);
    assert!(listed("refs/pull/1/head").await, "archived with the push");
    set("refs/pull/2/head");
    let waited = archive(&rig, 9, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(waited.is_empty(), "the next one waits again");
    rig.archiver.flush_batched();
    let flushed = archive(&rig, 9, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(flushed, vec![3], "an operator's flush takes it at once");
    assert!(listed("refs/pull/2/head").await);
}

#[tokio::test]
async fn crash_after_every_phase_resumes_without_equivocation() {
    for phase in [
        Phase::Snapshotted,
        Phase::Built,
        Phase::SegmentStored,
        Phase::ManifestSigned,
        Phase::ManifestStored,
    ] {
        let rig = Rig::new(&format!("p12-{phase:?}"));
        let src = demo(&format!("p12-{phase:?}"));
        rig.forge.add(9, "alice/demo", false, &src);
        archive(&rig, 9, &Hooks::default())
            .await
            .unwrap_or_else(|e| fail(&format!("v1: {e}")));
        build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("{e}")));
        let hooks = Hooks {
            crash_after: Some(phase),
            ..Hooks::default()
        };
        let res = archive(&rig, 9, &hooks).await;
        assert!(
            matches!(res, Err(JobError::Crashed(p)) if p == phase),
            "{phase:?}: {res:?}"
        );
        let aid = archive_id("test-forge", 9);
        let signed_before = rig
            .archiver
            .pending_envelope(&aid)
            .unwrap_or_else(|e| fail(&format!("{e}")));
        // Restart the archiver process (same state dir) and resume.
        let rig = rig.restart();
        let versions = rig
            .archiver
            .run_until_clean(&aid, &Hooks::default())
            .await
            .unwrap_or_else(|e| fail(&format!("{phase:?} resume: {e}")));
        assert_eq!(versions, vec![2], "{phase:?}");
        let committed = rig
            .archiver
            .manifest_envelope(&aid, 2)
            .await
            .unwrap_or_else(|e| fail(&format!("{e}")));
        if let Some(before) = signed_before {
            assert_eq!(
                Some(before),
                committed,
                "{phase:?}: resumed with the exact signed bytes"
            );
        }
        assert_eq!(
            rig.archiver.manifest_count(&aid).unwrap_or_default(),
            2,
            "{phase:?}: one manifest per version"
        );
        let head = rig
            .archiver
            .head(&aid)
            .await
            .unwrap_or_else(|e| fail(&format!("{e}")))
            .unwrap_or_else(|| fail("no head"));
        let want: Vec<(String, String)> = refs(&src);
        let got: Vec<(String, String)> = head
            .manifest
            .refs
            .iter()
            .map(|r| (r.name.clone(), r.oid.to_string()))
            .collect();
        assert_eq!(got, want, "{phase:?}");
    }
}

#[tokio::test]
async fn push_after_snapshot_before_commit_is_not_lost() {
    let rig = Rig::new("p13");
    let src = demo("p13");
    rig.forge.add(10, "alice/demo", false, &src);
    let aid = archive_id("test-forge", 10);
    let archiver = Arc::new(rig.archiver);
    let a2 = Arc::clone(&archiver);
    let src2 = src.clone();
    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fired2 = Arc::clone(&fired);
    let hooks = Hooks {
        after_snapshot: Some(Arc::new(move || {
            if !fired2.swap(true, Ordering::SeqCst) {
                // A second push lands while the first job is in flight.
                build_demo(&src2, DemoStage::Two).ok();
                a2.notify_push(10).ok();
            }
        })),
        ..Hooks::default()
    };
    archiver.notify_push(10).ok();
    let versions = archiver
        .run_until_clean(&aid, &hooks)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        versions,
        vec![1, 2],
        "the in-flight push forced a second pass"
    );
    let head = archiver
        .head(&aid)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| fail("no head"));
    let got: Vec<(String, String)> = head
        .manifest
        .refs
        .iter()
        .map(|r| (r.name.clone(), r.oid.to_string()))
        .collect();
    assert_eq!(got, refs(&src), "final archive has the second push");
    let st = archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(st.change_gen, st.clean_gen);
}

#[tokio::test]
async fn r_pointer_never_moves_to_an_older_manifest() {
    let rig = Rig::plaintext("rptr");
    let src = demo("rptr");
    rig.forge.add(11, "alice/demo", false, &src);
    archive(&rig, 11, &Hooks::default()).await.ok();
    build_demo(&src, DemoStage::Two).ok();
    archive(&rig, 11, &Hooks::default()).await.ok();
    // Both pointer outbox rows (v1, v2) are pending; process them in reverse
    // order and repeatedly: the pointer must end at v2 and never point back at v1.
    rig.archiver.reverse_outbox_order_for_test().ok();
    rig.archiver.process_outbox().await.ok();
    rig.archiver.process_outbox().await.ok();
    let aid = archive_id("test-forge", 11);
    let v1 = rig.archiver.manifest_address(&aid, 1).ok().flatten();
    let v2 = rig.archiver.manifest_address(&aid, 2).ok().flatten();
    let writes = rig.store.with(|s| s.pointer_writes.clone());
    assert!(!writes.is_empty());
    assert_eq!(writes.last().copied(), v2);
    assert!(
        !writes.iter().any(|w| Some(*w) == v1
            && writes
                .iter()
                .position(|x| Some(*x) == v2)
                .is_some_and(|i| writes.iter().rposition(|y| y == w).is_some_and(|j| j > i))),
        "moved back to v1: {writes:?}"
    );
}

#[tokio::test]
async fn private_archive_seals_everything_and_publishes_nothing() {
    let rig = Rig::plaintext("priv");
    let src = fresh_dir("priv").join("src");
    build_secret(&src).unwrap_or_else(|e| fail(&format!("{e}")));
    rig.forge.add(12, "alice/secret", true, &src);
    archive(&rig, 12, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    rig.archiver.process_outbox().await.ok();
    assert_eq!(
        rig.store.with(|s| s.public_puts),
        0,
        "nothing public: no segment, no manifest"
    );
    assert!(rig.store.with(|s| s.private_puts) >= 1);
    assert!(rig
        .store
        .with(|s| s.private.values().all(|b| b.starts_with(b"AFP1"))));
    assert!(
        rig.store.with(|s| s.pointers.is_empty()),
        "no Pointer for private archives"
    );
    let aid = archive_id("test-forge", 12);
    assert!(rig.archiver.recovery_card(&aid).ok().flatten().is_none());
}

#[tokio::test]
async fn lifecycle_rename_visibility_freeze_and_tombstone() {
    let rig = Rig::plaintext("life");
    let src = demo("life");
    rig.forge.add(13, "alice/demo", false, &src);
    archive(&rig, 13, &Hooks::default()).await.ok();
    let aid = archive_id("test-forge", 13);
    rig.forge.with(|f| {
        if let Some((info, _)) = f.repos.get_mut(&13) {
            info.full_name = "alice/renamed".to_string();
        }
    });
    let v = archive(&rig, 13, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(v, vec![2], "rename alone produces a manifest");
    rig.forge.with(|f| {
        if let Some((info, _)) = f.repos.get_mut(&13) {
            info.private = true;
        }
    });
    let res = archive(&rig, 13, &Hooks::default()).await;
    assert!(matches!(res, Err(JobError::Frozen(_))), "{res:?}");
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(st.state, ArchiveState::Frozen);
    rig.archiver.process_outbox().await.ok();
    assert!(rig.forge.with(|f| f
        .statuses
        .iter()
        .any(|(_, _, state, d)| state == "error" && d.contains("visibility"))));
    rig.forge.with(|f| f.repos.remove(&13));
    let res = archive(&rig, 13, &Hooks::default()).await;
    assert!(matches!(res, Err(JobError::Tombstoned)), "{res:?}");
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(st.state, ArchiveState::Tombstoned);
}

#[tokio::test]
async fn name_reuse_gets_a_new_archive_identity() {
    let rig = Rig::new("reuse");
    let a = demo("reuse-a");
    rig.forge.add(20, "alice/demo", false, &a);
    archive(&rig, 20, &Hooks::default()).await.ok();
    rig.forge.with(|f| f.repos.remove(&20));
    let b = fresh_dir("reuse-b").join("src");
    build_secret(&b).ok();
    rig.forge.add(21, "alice/demo", false, &b);
    archive(&rig, 21, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let old = rig
        .archiver
        .head(&archive_id("test-forge", 20))
        .await
        .ok()
        .flatten();
    let new = rig
        .archiver
        .head(&archive_id("test-forge", 21))
        .await
        .ok()
        .flatten();
    assert_ne!(
        old.as_ref().map(|o| o.manifest.archive_id),
        new.as_ref().map(|o| o.manifest.archive_id)
    );
    assert_eq!(
        new.map(|o| o.manifest.version),
        Some(1),
        "new chain, not v2 of the old one"
    );
}

#[tokio::test]
async fn cold_cache_and_cold_mirror_rehydrate_from_the_store() {
    let rig = Rig::new("cold");
    let src = demo("cold");
    rig.forge.add(14, "alice/demo", false, &src);
    archive(&rig, 14, &Hooks::default()).await.ok();
    rig.archiver
        .evict_local_caches()
        .map(|_| ())
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let gets = rig.store.with(|s| s.gets);
    build_demo(&src, DemoStage::Two).ok();
    let v = archive(&rig, 14, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(v, vec![2]);
    assert!(
        rig.store.with(|s| s.gets) > gets,
        "segments were re-downloaded from the store"
    );
}

#[tokio::test]
async fn store_outage_leaves_a_retryable_job_and_recovers() {
    let rig = Rig::new("outage");
    let src = demo("outage");
    rig.forge.add(15, "alice/demo", false, &src);
    rig.store.unavailable.store(1, Ordering::Relaxed);
    let res = archive(&rig, 15, &Hooks::default()).await;
    assert!(matches!(res, Err(JobError::Store(_))), "{res:?}");
    let aid = archive_id("test-forge", 15);
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(st.change_gen > st.clean_gen, "still dirty");
    assert!(st
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("unavailable")));
    rig.store.unavailable.store(0, Ordering::Relaxed);
    let v = rig
        .archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(v, vec![1]);
}

#[tokio::test]
async fn l_budget_reservations_over_the_limit_wait() {
    let budget = ByteBudget::new(10 * 1024 * 1024);
    let first = budget
        .reserve(8 * 1024 * 1024)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let b2 = budget.clone();
    let waiter = tokio::spawn(async move { b2.reserve(4 * 1024 * 1024).await.map(|_| ()) });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!waiter.is_finished(), "second reservation must wait");
    drop(first);
    let done = tokio::time::timeout(std::time::Duration::from_secs(2), waiter).await;
    assert!(
        matches!(done, Ok(Ok(Ok(())))),
        "released budget unblocks: {done:?}"
    );
    assert!(
        budget.reserve(11 * 1024 * 1024).await.is_err(),
        "larger than the whole budget is refused"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_runs_of_one_archive_never_equivocate() {
    let rig = Rig::plaintext("conc");
    let src = demo("conc");
    rig.forge.add(30, "alice/demo", false, &src);
    let aid = rig
        .archiver
        .notify_push(30)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let a = rig.archiver.clone();
    let b = rig.archiver.clone();
    let (ra, rb) = tokio::join!(
        async move { a.run_until_clean(&aid, &Hooks::default()).await },
        async move { b.run_until_clean(&aid, &Hooks::default()).await }
    );
    assert!(ra.is_ok() && rb.is_ok(), "{ra:?} {rb:?}");
    let mut all: Vec<u64> = ra.unwrap_or_default();
    all.extend(rb.unwrap_or_default());
    assert_eq!(all, vec![1], "exactly one run committed v1");
    assert_eq!(rig.archiver.manifest_count(&aid).unwrap_or_default(), 1);
    assert_eq!(
        rig.store.with(|s| s.public_puts),
        2,
        "one segment + one manifest, no duplicate envelope"
    );
}

#[tokio::test]
async fn a_second_archiver_on_the_same_state_dir_is_refused() {
    let rig = Rig::new("excl");
    let second = forge_archiver::Archiver::open(
        forge_archiver::ArchiverConfig::new(rig.state_dir.clone()),
        rig.key.clone(),
        rig.store.clone(),
        rig.forge.clone(),
    );
    assert!(second.is_err(), "state directory must be exclusive");
}

#[tokio::test]
async fn pending_segment_survives_cache_eviction_mid_job() {
    let rig = Rig::new("pend");
    let src = demo("pend");
    rig.forge.add(31, "alice/demo", false, &src);
    let res = archive(
        &rig,
        31,
        &Hooks {
            crash_after: Some(Phase::Built),
            ..Hooks::default()
        },
    )
    .await;
    assert!(matches!(res, Err(JobError::Crashed(Phase::Built))));
    rig.archiver
        .evict_local_caches()
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let rig = rig.restart();
    let aid = archive_id("test-forge", 31);
    let v = rig
        .archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(v, vec![1]);
}

#[tokio::test]
async fn visibility_flip_after_snapshot_uploads_nothing_public() {
    let rig = Rig::plaintext("flip");
    let src = demo("flip");
    rig.forge.add(32, "alice/demo", false, &src);
    archive(&rig, 32, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    build_demo(&src, DemoStage::Two).ok();
    let puts = rig.store.with(|s| s.public_puts);
    let forge = rig.forge.clone();
    let hooks = Hooks {
        after_snapshot: Some(Arc::new(move || {
            forge.with(|f| {
                if let Some((info, _)) = f.repos.get_mut(&32) {
                    info.private = true;
                }
            });
        })),
        ..Hooks::default()
    };
    let res = archive(&rig, 32, &hooks).await;
    assert!(matches!(res, Err(JobError::Frozen(_))), "{res:?}");
    assert_eq!(
        rig.store.with(|s| s.public_puts),
        puts,
        "no stage-2 bytes went public"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_pointer_publishers_stay_monotonic() {
    let rig = Rig::plaintext("ptr-conc");
    let src = demo("ptr-conc");
    rig.forge.add(33, "alice/demo", false, &src);
    archive(&rig, 33, &Hooks::default()).await.ok();
    build_demo(&src, DemoStage::Two).ok();
    archive(&rig, 33, &Hooks::default()).await.ok();
    let tasks: Vec<_> = (0..4)
        .map(|_| {
            let a = rig.archiver.clone();
            tokio::spawn(async move { a.process_outbox().await })
        })
        .collect();
    for t in tasks {
        let _ = t.await;
    }
    let aid = archive_id("test-forge", 33);
    let v1 = rig.archiver.manifest_address(&aid, 1).ok().flatten();
    let v2 = rig.archiver.manifest_address(&aid, 2).ok().flatten();
    let writes = rig.store.with(|s| s.pointer_writes.clone());
    assert_eq!(writes.last().copied(), v2, "{writes:?}");
    let first_v2 = writes.iter().position(|w| Some(*w) == v2);
    let v1_after_v2 = first_v2.is_some_and(|i| writes.iter().skip(i).any(|w| Some(*w) == v1));
    assert!(!v1_after_v2, "pointer went back to v1: {writes:?}");
}

#[tokio::test]
async fn recovery_card_is_reconciled_and_outbox_retries_after_outage() {
    let rig = Rig::new("card");
    let src = demo("card");
    rig.forge.add(34, "alice/demo", false, &src);
    archive(&rig, 34, &Hooks::default()).await.ok();
    rig.store.unavailable.store(1, Ordering::Relaxed);
    let r = rig
        .archiver
        .process_outbox()
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(
        r.failed >= 1,
        "pointer publication failed during the outage"
    );
    rig.store.unavailable.store(0, Ordering::Relaxed);
    let r = rig
        .archiver
        .process_outbox()
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(r.done, 0, "backoff: not yet due");
    rig.archiver.redrive_outbox().ok();
    let r = rig
        .archiver
        .process_outbox()
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(r.done >= 1 && r.failed == 0, "{r:?}");
    let aid = archive_id("test-forge", 34);
    let card = rig.state_dir.join("recovery").join(format!("{aid}.json"));
    std::fs::rename(&card, card.with_extension("lost")).unwrap_or_else(|e| fail(&format!("{e}")));
    rig.archiver.process_outbox().await.ok();
    assert!(
        rig.archiver.recovery_card(&aid).ok().flatten().is_some(),
        "card re-created"
    );
}

#[tokio::test]
async fn statuses_follow_renames_by_stable_id() {
    let rig = Rig::new("st-rename");
    let src = demo("st-rename");
    rig.forge.add(35, "alice/demo", false, &src);
    archive(&rig, 35, &Hooks::default()).await.ok();
    rig.forge.with(|f| {
        if let Some((info, _)) = f.repos.get_mut(&35) {
            info.full_name = "carol/moved".to_string();
        }
    });
    rig.archiver.process_outbox().await.ok();
    let statuses = rig.forge.with(|f| f.statuses.clone());
    assert!(!statuses.is_empty());
    assert!(
        statuses.iter().all(|(name, ..)| name == "carol/moved"),
        "{statuses:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn held_segment_buffers_keep_their_budget() {
    let state = fresh_dir("budget-int").join("state");
    let store = common::FakeStore::default();
    let forge = common::FakeForge::default();
    let src = demo("budget-int");
    forge.add(36, "alice/demo", false, &src);
    let mut cfg = common::config(state);
    // ~4.5 x the 2.1 MiB segment: an upload (4x) fits, two held reads (2x each)
    // fit, a third concurrent read must wait for a release.
    cfg.budget_bytes = 9_700_000;
    let archiver = forge_archiver::Archiver::open(
        cfg,
        forge_core::keys::ArchiveKey::from_seed([5; 32]),
        store,
        forge,
    )
    .unwrap_or_else(|e| fail(&format!("{e}")));
    let aid = archiver
        .notify_push(36)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let head = archiver
        .head(&aid)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| fail("no head"));
    let desc = head
        .manifest
        .segments
        .first()
        .cloned()
        .unwrap_or_else(|| fail("no segment"));
    let first = archiver
        .segment_plaintext(&aid, &desc)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let second = archiver
        .segment_plaintext(&aid, &desc)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let a2 = archiver.clone();
    let d2 = desc.clone();
    let waiter = tokio::spawn(async move {
        a2.segment_plaintext(&aid, &d2)
            .await
            .map(|h| h.bytes().len())
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!waiter.is_finished(), "budget held by the two live buffers");
    assert_eq!(
        (first.bytes().len() as u64, second.bytes().len() as u64),
        (desc.size, desc.size)
    );
    drop(first);
    let done = tokio::time::timeout(std::time::Duration::from_secs(5), waiter).await;
    assert!(
        matches!(done, Ok(Ok(Ok(n))) if n as u64 == desc.size),
        "{done:?}"
    );
    drop(second);
}

/// A generation that cannot be archived is closed in one transaction and
/// leaves the archive stranded (not drained) until a later version is stored.
#[tokio::test]
async fn unsupported_snapshot_closes_its_generation_and_a_later_push_proceeds() {
    let rig = Rig::new("unsup");
    let src = demo("unsup");
    let git = Git::new(&src);
    let blob = git
        .run_text(&["rev-parse", "HEAD:README.md"])
        .unwrap_or_default();
    git.run_bytes(&["tag", "blob-tag", &blob], None).ok();
    rig.forge.add(40, "alice/demo", false, &src);
    let res = archive(&rig, 40, &Hooks::default()).await;
    assert!(matches!(res, Err(JobError::Unsupported(_))), "{res:?}");
    let aid = archive_id("test-forge", 40);
    assert!(
        !rig.archiver.has_pending_job(&aid).unwrap_or(true),
        "no stuck job"
    );
    // The forge holds history Autonomi does not: pushes wait meanwhile.
    assert!(refused_as_stranded(&rig, 40).await, "stranded");
    git.run_bytes(&["tag", "-d", "blob-tag"], None).ok();
    let v = archive(&rig, 40, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(v, vec![1], "the corrected push archives");
    let _ = rig.archiver.process_outbox().await;
    assert!(settled(&rig, &aid), "a stored version clears it");
}

#[tokio::test]
async fn rename_during_fetch_discards_the_snapshot_and_retries() {
    let rig = Rig::new("rn-fetch");
    let src = demo("rn-fetch");
    rig.forge.add(41, "alice/demo", false, &src);
    let forge = rig.forge.clone();
    let hooks = Hooks {
        after_snapshot: Some(Arc::new(move || {
            forge.with(|f| {
                if let Some((info, _)) = f.repos.get_mut(&41) {
                    info.full_name = "alice/renamed".to_string();
                }
            });
        })),
        ..Hooks::default()
    };
    let res = archive(&rig, 41, &hooks).await;
    assert!(
        matches!(res, Err(JobError::Forge(ref m)) if m.contains("renamed during fetch")),
        "{res:?}"
    );
    let aid = archive_id("test-forge", 41);
    assert_eq!(
        rig.archiver.manifest_count(&aid).unwrap_or(99),
        0,
        "nothing archived from the ambiguous fetch"
    );
    let v = rig
        .archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(v, vec![1]);
    assert_eq!(
        rig.archiver
            .head(&aid)
            .await
            .ok()
            .flatten()
            .map(|o| o.manifest.forge.full_name),
        Some("alice/renamed".to_string())
    );
}

#[tokio::test]
async fn eviction_keeps_mirrors_of_in_flight_jobs() {
    let rig = Rig::new("evict-inflight");
    let src = demo("evict-inflight");
    rig.forge.add(42, "alice/demo", false, &src);
    let res = archive(
        &rig,
        42,
        &Hooks {
            crash_after: Some(Phase::Snapshotted),
            ..Hooks::default()
        },
    )
    .await;
    assert!(matches!(res, Err(JobError::Crashed(Phase::Snapshotted))));
    // The forge force-pushes the snapshot away before the job resumes.
    build_demo(&src, DemoStage::Two).ok();
    rig.archiver
        .evict_local_caches()
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let rig = rig.restart();
    let aid = archive_id("test-forge", 42);
    let v = rig
        .archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        v.first(),
        Some(&1),
        "frozen stage-1 snapshot archived first: {v:?}"
    );
    let v1 = rig.archiver.manifest_envelope(&aid, 1).await.ok().flatten();
    let opened = v1.and_then(|e| open_manifest(&e, &rig.key.public(), &aid).ok());
    assert_eq!(
        opened.map(|o| o.manifest.refs.len()),
        Some(5),
        "v1 = the observed stage-1 snapshot (5 refs)"
    );
}

#[tokio::test]
async fn manifest_limit_violation_is_refused_before_upload_and_does_not_strand() {
    let rig = Rig::new("reflimit");
    let src = demo("reflimit");
    let git = Git::new(&src);
    let head = git.run_text(&["rev-parse", "HEAD"]).unwrap_or_default();
    let create: String = (0..10_001)
        .map(|i| format!("create refs/tags/t{i:05} {head}\n"))
        .collect();
    git.run_bytes(&["update-ref", "--stdin"], Some(create.as_bytes()))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    rig.forge.add(43, "alice/demo", false, &src);
    let res = archive(&rig, 43, &Hooks::default()).await;
    assert!(
        matches!(res, Err(JobError::Unsupported(ref m)) if m.contains("refs")),
        "{res:?}"
    );
    assert_eq!(
        rig.store.with(|s| s.public_puts),
        0,
        "nothing uploaded for an unsignable snapshot"
    );
    let aid = archive_id("test-forge", 43);
    assert!(!rig.archiver.has_pending_job(&aid).unwrap_or(true));
    let delete: String = (0..10_001)
        .map(|i| format!("delete refs/tags/t{i:05}\n"))
        .collect();
    git.run_bytes(&["update-ref", "--stdin"], Some(delete.as_bytes()))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let v = archive(&rig, 43, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(v, vec![1]);
}

fn small_budget_rig(
    label: &str,
    budget: u64,
) -> (
    forge_archiver::Archiver<common::FakeStore, common::FakeForge>,
    common::FakeStore,
    common::FakeForge,
    std::path::PathBuf,
) {
    let state = fresh_dir(label).join("state");
    let store = common::FakeStore::default();
    let forge = common::FakeForge::default();
    let mut cfg = common::config(state.clone());
    cfg.budget_bytes = budget;
    let a = forge_archiver::Archiver::open(
        cfg,
        forge_core::keys::ArchiveKey::from_seed([5; 32]),
        store.clone(),
        forge.clone(),
    )
    .unwrap_or_else(|e| fail(&format!("{e}")));
    (a, store, forge, state)
}

#[tokio::test]
async fn a_segment_whose_upload_cannot_fit_the_budget_is_refused_at_build_time() {
    let (archiver, store, forge, _) = small_budget_rig("budget-cap", 16 * 1024 * 1024);
    let src = fresh_dir("budget-cap-src").join("src");
    std::fs::create_dir_all(&src).ok();
    let git = Git::new(&src);
    git.run_bytes(&["init", "-q", "-b", "main"], None).ok();
    std::fs::write(
        src.join("big.bin"),
        forge_archive::fixtures::pseudo_random_bytes(6 * 1024 * 1024, 7),
    )
    .ok();
    git.run_bytes(&["add", "big.bin"], None).ok();
    git.run_bytes(&["commit", "-q", "-m", "big"], None).ok();
    forge.add(44, "alice/big", false, &src);
    let aid = archiver
        .notify_push(44)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let res = archiver.run_until_clean(&aid, &Hooks::default()).await;
    assert!(matches!(res, Err(JobError::Unsupported(_))), "{res:?}");
    assert!(
        !archiver.has_pending_job(&aid).unwrap_or(true),
        "not stranded in Built"
    );
    assert_eq!(store.with(|s| s.public_puts), 0);
    // Replace the history with a small one: the next generation proceeds.
    git.run_bytes(&["checkout", "-q", "--orphan", "small"], None)
        .ok();
    git.run_bytes(&["rm", "-q", "-f", "--cached", "big.bin"], None)
        .ok();
    std::fs::write(src.join("small.txt"), "small").ok();
    git.run_bytes(&["add", "small.txt"], None).ok();
    git.run_bytes(&["commit", "-q", "-m", "small"], None).ok();
    git.run_bytes(&["branch", "-D", "main"], None).ok();
    git.run_bytes(&["branch", "-m", "main"], None).ok();
    archiver.notify_push(44).ok();
    let v = archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(v, vec![1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn resumed_job_rehydrates_under_a_small_budget_without_deadlock() {
    let (archiver, _store, forge, state) = small_budget_rig("budget-deadlock", 9_700_000);
    let src = demo("budget-deadlock");
    forge.add(45, "alice/demo", false, &src);
    let aid = archiver
        .notify_push(45)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("v1: {e}")));
    build_demo(&src, DemoStage::Two).ok();
    archiver.notify_push(45).ok();
    let crash = Hooks {
        crash_after: Some(Phase::Snapshotted),
        ..Hooks::default()
    };
    assert!(matches!(
        archiver.run_until_clean(&aid, &crash).await,
        Err(JobError::Crashed(_))
    ));
    // Lose the mirror (and its frozen snapshot objects) entirely.
    let mirror = state.join("mirrors").join(format!("{aid}.git"));
    std::fs::rename(&mirror, mirror.with_extension("lost"))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        let first = archiver.run_until_clean(&aid, &Hooks::default()).await;
        let second = archiver.run_until_clean(&aid, &Hooks::default()).await;
        (first, second)
    })
    .await;
    let Ok((first, second)) = outcome else {
        fail("deadlocked")
    };
    assert!(
        matches!(first, Err(JobError::Pipeline(ref m)) if m.contains("discarded")),
        "{first:?}"
    );
    assert_eq!(second.ok(), Some(vec![2]), "refetched and archived");
}

fn two_blob_repo(label: &str) -> std::path::PathBuf {
    let src = fresh_dir(label).join("src");
    std::fs::create_dir_all(&src).ok();
    let git = Git::new(&src);
    git.run_bytes(&["init", "-q", "-b", "main"], None).ok();
    std::fs::write(
        src.join("a.bin"),
        forge_archive::fixtures::pseudo_random_bytes(1_500_000, 21),
    )
    .ok();
    git.run_bytes(&["add", "a.bin"], None).ok();
    git.run_bytes(&["commit", "-q", "-m", "a"], None).ok();
    src
}

fn add_blob(src: &std::path::Path, name: &str, seed: u32) {
    let git = Git::new(src);
    std::fs::write(
        src.join(name),
        forge_archive::fixtures::pseudo_random_bytes(1_500_000, seed),
    )
    .ok();
    git.run_bytes(&["add", name], None).ok();
    git.run_bytes(&["commit", "-q", "-m", name], None).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_cold_recoveries_with_multi_segment_history_do_not_deadlock() {
    let (archiver, _store, forge, _) = small_budget_rig("conc-rehydrate", 7_000_000);
    let a = two_blob_repo("conc-rehydrate-a");
    let b = two_blob_repo("conc-rehydrate-b");
    forge.add(46, "alice/a", false, &a);
    forge.add(47, "alice/b", false, &b);
    let ia = archiver
        .notify_push(46)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let ib = archiver
        .notify_push(47)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    archiver
        .run_until_clean(&ia, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    archiver
        .run_until_clean(&ib, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    add_blob(&a, "a2.bin", 22);
    add_blob(&b, "b2.bin", 23);
    for id in [46, 47] {
        archiver.notify_push(id).ok();
    }
    archiver
        .run_until_clean(&ia, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    archiver
        .run_until_clean(&ib, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    // Two segments of ~1.5 MB per archive; now lose every local cache and push again.
    archiver
        .evict_local_caches()
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let git_a = Git::new(&a);
    let git_b = Git::new(&b);
    git_a
        .run_bytes(&["commit", "-q", "--allow-empty", "-m", "a3"], None)
        .ok();
    git_b
        .run_bytes(&["commit", "-q", "--allow-empty", "-m", "b3"], None)
        .ok();
    archiver.notify_push(46).ok();
    archiver.notify_push(47).ok();
    let (x, y) = (archiver.clone(), archiver.clone());
    let both = tokio::time::timeout(std::time::Duration::from_secs(90), async move {
        tokio::join!(
            async move { x.run_until_clean(&ia, &Hooks::default()).await },
            async move { y.run_until_clean(&ib, &Hooks::default()).await }
        )
    })
    .await;
    let Ok((ra, rb)) = both else {
        fail("concurrent rehydration deadlocked")
    };
    assert_eq!(ra.ok(), Some(vec![3]));
    assert_eq!(rb.ok(), Some(vec![3]));
}

/// Reconciliation discovers repositories before their first push: an unborn
/// repository is a clean no-op that pins nothing, so a later visibility change
/// does not freeze it and its first content is archived under the visibility it
/// has then.
#[tokio::test]
async fn unborn_repository_is_not_archived_and_does_not_pin_visibility() {
    let rig = Rig::new("unborn");
    let empty = fresh_dir("unborn-empty").join("src");
    std::fs::create_dir_all(&empty).unwrap_or_else(|e| fail(&format!("{e}")));
    Git::new(&empty)
        .run_bytes(&["init", "-q", "-b", "main"], None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    rig.forge.add(31, "alice/empty", false, &empty);
    let aid = archive_id("test-forge", 31);
    for _ in 0..2 {
        let v = archive(&rig, 31, &Hooks::default())
            .await
            .unwrap_or_else(|e| fail(&format!("{e}")));
        assert!(v.is_empty(), "nothing archived for an unborn repository");
    }
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        (st.head_version, st.visibility.clone(), st.state),
        (0, None, ArchiveState::Active)
    );
    assert_eq!(st.change_gen, st.clean_gen, "generation closed");
    assert_eq!(rig.store.with(|s| (s.public_puts, s.private_puts)), (0, 0));
    assert!(rig.archiver.recovery_card(&aid).ok().flatten().is_none());

    // It goes private, then receives its first push: archived as private v1.
    let full = demo("unborn-full");
    rig.forge.with(|f| {
        if let Some((info, path)) = f.repos.get_mut(&31) {
            info.private = true;
            *path = full.clone();
        }
    });
    let v = archive(&rig, 31, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(v, vec![1]);
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        (st.visibility.as_deref(), st.state),
        (Some("private"), ArchiveState::Active)
    );
    assert_eq!(
        rig.store.with(|s| s.public_puts),
        0,
        "nothing public for a private archive"
    );
}

/// Threat 15: bytes that come back from the store (Autonomi) not matching the
/// signed segment hash are refused loudly, never served or cached.
#[tokio::test]
async fn a_store_returning_wrong_segment_bytes_is_an_integrity_error() {
    let rig = Rig::plaintext("store-mismatch");
    let src = demo("store-mismatch");
    rig.forge.add(41, "alice/demo", false, &src);
    archive(&rig, 41, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let aid = archive_id("test-forge", 41);
    let head = rig
        .archiver
        .head(&aid)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| fail("no head"));
    let desc = head
        .manifest
        .segments
        .first()
        .cloned()
        .unwrap_or_else(|| fail("no segment"));
    let addr = desc
        .autonomi
        .unwrap_or_else(|| fail("public segment without address"));
    rig.archiver
        .evict_local_caches()
        .unwrap_or_else(|e| fail(&format!("{e}")));
    rig.store.with(|s| {
        if let Some(b) = s.public.get_mut(&addr).and_then(|v| v.get_mut(100)) {
            *b ^= 0x01;
        }
    });
    let res = rig.archiver.segment_plaintext(&aid, &desc).await;
    assert!(
        matches!(
            &res,
            Err(JobError::Store(forge_core::store::StoreError::Integrity(_)))
        ),
        "{:?}",
        res.as_ref().map(|_| "served bytes")
    );
    // Nothing bad was cached: a correct store copy is served afterwards.
    rig.store.with(|s| {
        if let Some(b) = s.public.get_mut(&addr).and_then(|v| v.get_mut(100)) {
            *b ^= 0x01;
        }
    });
    let ok = rig.archiver.segment_plaintext(&aid, &desc).await;
    assert!(ok.is_ok(), "{:?}", ok.as_ref().map(|_| ()));
}

/// A history larger than one fetch into an empty mirror can take (a 1 MiB
/// mirror here: half of it per fetch) strands its archive in words; it is not
/// fetched again until the forge's refs change, and then it is.
#[tokio::test]
async fn a_history_too_large_for_a_first_fetch_strands_and_is_not_fetched_again() {
    let mut cfg = common::config(fresh_dir("too-big").join("state"));
    cfg.mirror_max_bytes = 1024 * 1024;
    let rig = Rig::with_config(
        cfg,
        common::FakeStore::default(),
        common::FakeForge::default(),
    );
    let src = fresh_dir("too-big-src").join("src");
    std::fs::create_dir_all(&src).unwrap_or_else(|e| fail(&format!("{e}")));
    let g = Git::new(&src);
    let git = |args: &[&str]| {
        g.run_text(args)
            .unwrap_or_else(|e| fail(&format!("git {args:?}: {e}")))
    };
    git(&["init", "-q", "-b", "main"]);
    let mut x = 9u64;
    let big: Vec<u8> = (0..1536 * 1024)
        .map(|_| {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (x >> 33) as u8
        })
        .collect();
    std::fs::write(src.join("big.bin"), &big).unwrap_or_else(|e| fail(&format!("{e}")));
    let commit = |m: &str| {
        git(&["add", "-A"]);
        git(&[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "-m",
            m,
        ]);
    };
    commit("big");
    rig.forge.add(12, "alice/big", false, &src);
    let aid = archive_id("test-forge", 12);
    let abandoned = rig
        .state_dir
        .join("mirrors")
        .join(format!("{aid}.abandoned"));
    let first = archive(&rig, 12, &Hooks::default()).await;
    assert!(
        first
            .as_ref()
            .is_err_and(|e| e.to_string().contains("larger than the archiver can fetch")),
        "stranded in words: {first:?}"
    );
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(
        st.last_error
            .as_deref()
            .is_some_and(|e| e.contains("larger than")),
        "{:?}",
        st.last_error
    );
    // The reconciler's next pass: the forge's refs are unchanged, so nothing
    // is fetched (a fetch would first set the killed one's pack aside).
    let again = archive(&rig, 12, &Hooks::default()).await;
    assert!(again.is_err_and(|e| e.to_string().contains("unchanged")));
    assert!(!abandoned.exists(), "not fetched again");
    // The refs change: it is fetched again (and is still too large).
    std::fs::write(src.join("small.txt"), b"x").unwrap_or_else(|e| fail(&format!("{e}")));
    commit("small");
    let third = archive(&rig, 12, &Hooks::default()).await;
    assert!(third.is_err_and(|e| !e.to_string().contains("unchanged")));
    assert!(abandoned.exists(), "fetched again");
}

/// The mirror is consolidated once fetches have piled up more than 16 packs
/// (at the start of the next job, under its archive lock): after 20 archived
/// pushes it holds a handful of packs, and every version is still complete.
#[tokio::test]
async fn the_mirror_is_consolidated_once_packs_pile_up() {
    let rig = Rig::new("consolidate");
    let src = fresh_dir("consolidate-src").join("src");
    std::fs::create_dir_all(&src).unwrap_or_else(|e| fail(&format!("{e}")));
    let g = Git::new(&src);
    let git = |args: &[&str]| {
        g.run_text(args)
            .unwrap_or_else(|e| fail(&format!("git {args:?}: {e}")))
    };
    git(&["init", "-q", "-b", "main"]);
    rig.forge.add(13, "alice/many", false, &src);
    let aid = archive_id("test-forge", 13);
    let packs = || {
        std::fs::read_dir(
            rig.state_dir
                .join("mirrors")
                .join(format!("{aid}.git"))
                .join("objects")
                .join("pack"),
        )
        .map(|d| {
            d.flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".pack"))
                .count()
        })
        .unwrap_or(0)
    };
    let mut most = 0usize;
    for round in 0..20u32 {
        std::fs::write(src.join("f.txt"), format!("round {round}\n"))
            .unwrap_or_else(|e| fail(&format!("{e}")));
        git(&["add", "-A"]);
        git(&[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "-m",
            &format!("round {round}"),
        ]);
        let v = archive(&rig, 13, &Hooks::default())
            .await
            .unwrap_or_else(|e| fail(&format!("round {round}: {e}")));
        assert!(!v.is_empty(), "round {round} archived");
        most = most.max(packs());
    }
    assert!(most >= 17, "packs piled up first ({most})");
    assert!(packs() <= 5, "{} packs after consolidating", packs());
    let tip = git(&["rev-parse", "HEAD"]);
    let opened = rig
        .archiver
        .head(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("no head"));
    assert!(opened
        .manifest
        .refs
        .iter()
        .any(|r| r.name == "refs/heads/main" && r.oid.as_str() == tip.trim()));
}

/// The archiver's database holds every sealed archive's data key: it is the
/// owner's alone (0600), whatever the umask it was started with.
#[test]
fn the_database_is_private_to_its_owner() {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new("db-mode");
    let mode = std::fs::metadata(rig.state_dir.join("archive.db"))
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(mode, 0o600);
}

/// A change the archive cannot store (a ref name it refuses, as a branch
/// renamed in the forge's pages gives) strands the archive; undone, so that
/// the forge holds exactly what the archive's head does, it is no longer
/// stranded, with no new version needed (and the reason stays while it is).
#[tokio::test]
async fn an_undone_unarchivable_change_unstrands_the_archive() {
    let rig = Rig::new("unstrand");
    let src = demo("unstrand");
    rig.forge.add(43, "alice/demo", false, &src);
    let first = archive(&rig, 43, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(first, vec![1]);
    let git = Git::new(&src);
    let tip = git
        .run_text(&["rev-parse", "refs/heads/main"])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    git.run_bytes(&["update-ref", "refs/heads/t\u{f3}pico", tip.trim()], None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let res = archive(&rig, 43, &Hooks::default()).await;
    assert!(matches!(res, Err(JobError::Unsupported(_))), "{res:?}");
    let aid = archive_id("test-forge", 43);
    assert!(refused_as_stranded(&rig, 43).await, "stranded");
    // Another pass with the change still there keeps the reason.
    let again = archive(&rig, 43, &Hooks::default()).await;
    assert!(again.is_err());
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(st.last_error.is_some(), "the reason stays while stranded");
    // Undone: the forge holds exactly the archived head again.
    git.run_bytes(&["update-ref", "-d", "refs/heads/t\u{f3}pico"], None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let undone = archive(&rig, 43, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(undone.is_empty(), "nothing new to store");
    // (Settled also needs the Pointer published.)
    let _ = rig.archiver.process_outbox().await;
    assert!(settled(&rig, &aid), "no longer stranded");
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(st.last_error.is_none(), "{:?}", st.last_error);
}

/// Full jobs (snapshots) a `Hooks` counts.
fn counting() -> (Hooks, Arc<std::sync::atomic::AtomicUsize>) {
    let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let c = Arc::clone(&n);
    let hooks = Hooks {
        after_snapshot: Some(Arc::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
        })),
        ..Hooks::default()
    };
    (hooks, n)
}

/// A reconcile pass over an unchanged repository (the forge advertises
/// exactly the archived head) with a warm mirror does no work (no
/// snapshot: no rehydration, no fetch); a cold one (evicted, as after a
/// restore) is warmed by one full job, so a push then finds it ready.
#[tokio::test]
async fn an_unchanged_repository_is_neither_fetched_nor_rehydrated() {
    let rig = Rig::new("unchanged-skip");
    let src = demo("unchanged-skip");
    rig.forge.add(44, "alice/demo", false, &src);
    let first = archive(&rig, 44, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(first, vec![1]);
    let (hooks, snapshots) = counting();
    let again = archive(&rig, 44, &hooks)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(again.is_empty(), "nothing new");
    assert_eq!(snapshots.load(Ordering::SeqCst), 0, "no full job");
    rig.archiver
        .evict_local_caches()
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let warmed = archive(&rig, 44, &hooks)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(warmed.is_empty());
    assert_eq!(
        snapshots.load(Ordering::SeqCst),
        1,
        "a cold mirror is warmed once"
    );
    let aid = archive_id("test-forge", 44);
    let packs = std::fs::read_dir(
        rig.state_dir
            .join("mirrors")
            .join(format!("{aid}.git"))
            .join("objects")
            .join("pack"),
    )
    .map(|d| {
        d.flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".pack"))
            .count()
    })
    .unwrap_or(0);
    assert!(packs > 0, "the mirror is warm again");
    archive(&rig, 44, &hooks)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(snapshots.load(Ordering::SeqCst), 1, "then skipped again");
}

/// The skip also holds for the two states a repository commonly stays in
/// between pushes: a retained ref the archive already covers (a merged
/// branch deleted: its tip is reachable, not an archived tip; learned by one
/// full job), and pull-request heads waiting for their batch.
#[tokio::test]
async fn covered_retained_refs_and_waiting_pull_heads_skip_the_job() {
    let rig = Rig::new("skip-states");
    let src = demo("skip-states");
    rig.forge.add(45, "alice/demo", false, &src);
    assert_eq!(
        archive(&rig, 45, &Hooks::default())
            .await
            .unwrap_or_else(|e| fail(&format!("{e}"))),
        vec![1]
    );
    let git = Git::new(&src);
    let parent = git
        .run_text(&["rev-parse", "refs/heads/main~1"])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let parent = parent.trim();
    git.run_bytes(
        &["update-ref", &format!("refs/retained/{parent}"), parent],
        None,
    )
    .unwrap_or_else(|e| fail(&format!("{e}")));
    let tip = git
        .run_text(&["rev-parse", "refs/heads/main"])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    git.run_bytes(&["update-ref", "refs/pull/1/head", tip.trim()], None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    // One full job learns both (nothing new to store, the pull head waits).
    let learned = archive(&rig, 45, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(learned.is_empty());
    let (hooks, snapshots) = counting();
    let again = archive(&rig, 45, &hooks)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(again.is_empty());
    assert_eq!(snapshots.load(Ordering::SeqCst), 0, "no full job");
}

/// A commit only a new pull-request head and retained history hold (a
/// branch pushed to X, then forced back, while Gitea's pull head still
/// pointed at X) is archived at once: a change of pull-request heads waits
/// for its batch only when nothing retained depends on them, and then the
/// head moving back cannot leave X unarchived.
#[tokio::test]
async fn retained_history_only_a_new_pull_head_reaches_is_archived_at_once() {
    let rig = Rig::new("pull-race");
    let src = demo("pull-race");
    rig.forge.add(46, "alice/demo", false, &src);
    assert_eq!(
        archive(&rig, 46, &Hooks::default())
            .await
            .unwrap_or_else(|e| fail(&format!("{e}"))),
        vec![1]
    );
    let git = Git::new(&src);
    let a = git
        .run_text(&["rev-parse", "refs/heads/main"])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let a = a.trim().to_string();
    let tree = git
        .run_text(&["rev-parse", "refs/heads/main^{tree}"])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let x = git
        .run_text(&[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.invalid",
            "commit-tree",
            tree.trim(),
            "-p",
            &a,
            "-m",
            "x, forced away",
        ])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let x = x.trim().to_string();
    git.run_bytes(&["update-ref", "refs/pull/1/head", &x], None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    git.run_bytes(&["update-ref", &format!("refs/retained/{x}"), &x], None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let first = archive(&rig, 46, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(first, vec![2], "archived now, not waiting for the batch");
    // Gitea moves the pull head back: X stays archived.
    git.run_bytes(&["update-ref", "refs/pull/1/head", &a], None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let _ = archive(&rig, 46, &Hooks::default()).await;
    let head = rig
        .archiver
        .head(&archive_id("test-forge", 46))
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("no head"));
    assert!(
        head.manifest
            .archived_tips()
            .iter()
            .any(|t| t.as_str() == x),
        "X is in the archive"
    );
}

/// A default branch renamed in the forge to a name the archive cannot store
/// strands the archive in words (pushes wait), and undoing it resumes it; a
/// forge copy emptied under an archive that holds refs (its Git directory
/// lost or reinitialized) is never archived as "every ref deleted": the
/// archive stops, saying to restore it.
#[tokio::test]
async fn an_unstorable_default_branch_or_an_emptied_copy_stops_the_archive() {
    let rig = Rig::new("default-or-empty");
    let src = demo("default-or-empty");
    rig.forge.add(47, "alice/demo", false, &src);
    assert_eq!(
        archive(&rig, 47, &Hooks::default())
            .await
            .unwrap_or_else(|e| fail(&format!("{e}"))),
        vec![1]
    );
    let set_default = |name: &str| {
        rig.forge.with(|f| {
            if let Some((info, _)) = f.repos.get_mut(&47) {
                info.default_branch = name.to_string();
            }
        });
    };
    set_default("t\u{f3}pico");
    let renamed = archive(&rig, 47, &Hooks::default()).await;
    assert!(
        renamed
            .as_ref()
            .is_err_and(|e| e.to_string().contains("rename it in Gitea")),
        "{renamed:?}"
    );
    assert!(refused_as_stranded(&rig, 47).await, "stranded");
    set_default("main");
    let undone = archive(&rig, 47, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(undone.is_empty());
    let _ = rig.archiver.process_outbox().await;
    assert!(settled(&rig, &archive_id("test-forge", 47)), "resumed");
    // The forge's copy emptied: a new, empty repository at its place.
    let emptied = fresh_dir("default-or-empty-empty").join("src");
    std::fs::create_dir_all(&emptied).unwrap_or_else(|e| fail(&format!("{e}")));
    Git::new(&emptied)
        .run_text(&["init", "-q", "-b", "main"])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    rig.forge.with(|f| {
        if let Some((_, path)) = f.repos.get_mut(&47) {
            *path = emptied.clone();
        }
    });
    let empty = archive(&rig, 47, &Hooks::default()).await;
    assert!(
        empty
            .as_ref()
            .is_err_and(|e| e.to_string().contains("its Git directory was emptied")),
        "{empty:?}"
    );
    let head = rig
        .archiver
        .head(&archive_id("test-forge", 47))
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("no head"));
    assert_eq!(head.manifest.version, 1, "nothing archived from it");
}

/// An empty repository with a default branch the archive cannot store is
/// not stopped (nothing to lose, and nothing would clear the stop before its
/// first push); deleting every ref of a repository (its history retained) is
/// archived as such, never taken for an emptied copy.
#[tokio::test]
async fn an_empty_repository_and_a_real_deletion_of_every_ref_do_not_stop_the_archive() {
    let rig = Rig::new("empty-or-deleted");
    let empty = fresh_dir("empty-or-deleted-empty").join("src");
    std::fs::create_dir_all(&empty).unwrap_or_else(|e| fail(&format!("{e}")));
    Git::new(&empty)
        .run_text(&["init", "-q", "-b", "main"])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    rig.forge.add(49, "alice/empty", false, &empty);
    rig.forge.with(|f| {
        if let Some((info, _)) = f.repos.get_mut(&49) {
            info.default_branch = "t\u{f3}pico".to_string();
        }
    });
    let unborn = archive(&rig, 49, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(unborn.is_empty());
    let st = rig
        .archiver
        .archive_state(&archive_id("test-forge", 49))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(st.last_error.is_none(), "not stopped: {:?}", st.last_error);
    // Every ref deleted, history retained (as the hooks keep it).
    let src = demo("empty-or-deleted");
    rig.forge.add(50, "alice/gone", false, &src);
    assert_eq!(
        archive(&rig, 50, &Hooks::default())
            .await
            .unwrap_or_else(|e| fail(&format!("{e}"))),
        vec![1]
    );
    let git = Git::new(&src);
    let refs = git
        .run_text(&["for-each-ref", "--format=%(refname) %(objectname)"])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    for line in refs.lines() {
        let Some((name, oid)) = line.split_once(' ') else {
            continue;
        };
        git.run_bytes(&["update-ref", &format!("refs/retained/{oid}"), oid], None)
            .unwrap_or_else(|e| fail(&format!("{e}")));
        git.run_bytes(&["update-ref", "-d", name], None)
            .unwrap_or_else(|e| fail(&format!("{e}")));
    }
    let deleted = archive(&rig, 50, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("not taken for an emptied copy: {e}")));
    assert_eq!(deleted, vec![2], "archived as every ref deleted");
}

/// A stop in the middle of a job settles the archive: its saved job goes and
/// its generation counts as done, so the worker does not run it again. A
/// frozen archive asked again (each reconcile pass) does nothing while its
/// repository exists, and is tombstoned once the repository is deleted.
#[tokio::test]
async fn a_stopped_archive_keeps_no_job_and_is_tombstoned_once_deleted() {
    let rig = Rig::plaintext("stopped");
    let src = demo("stopped");
    rig.forge.add(33, "alice/stopped", false, &src);
    archive(&rig, 33, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    build_demo(&src, DemoStage::Two).ok();
    let forge = rig.forge.clone();
    let hooks = Hooks {
        after_snapshot: Some(Arc::new(move || {
            forge.with(|f| {
                if let Some((info, _)) = f.repos.get_mut(&33) {
                    info.private = true;
                }
            });
        })),
        ..Hooks::default()
    };
    let res = archive(&rig, 33, &hooks).await;
    assert!(matches!(res, Err(JobError::Frozen(_))), "{res:?}");
    let aid = archive_id("test-forge", 33);
    let settled = |want: ArchiveState| {
        let st = rig
            .archiver
            .archive_state(&aid)
            .unwrap_or_else(|e| fail(&format!("{e}")));
        assert_eq!(st.state, want);
        assert_eq!(st.clean_gen, st.change_gen, "generation settled");
        assert!(
            !rig.archiver
                .has_pending_job(&aid)
                .unwrap_or_else(|e| fail(&format!("{e}"))),
            "no saved job"
        );
    };
    settled(ArchiveState::Frozen);
    // Asked again (a reconcile pass): nothing to do while the repository exists.
    let again = archive(&rig, 33, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(again.is_empty());
    settled(ArchiveState::Frozen);
    // Deleted: the next pass tombstones it.
    rig.forge.with(|f| f.repos.remove(&33));
    let res = archive(&rig, 33, &Hooks::default()).await;
    assert!(matches!(res, Err(JobError::Tombstoned)), "{res:?}");
    settled(ArchiveState::Tombstoned);
}
