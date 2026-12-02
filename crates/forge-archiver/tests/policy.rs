//! The complete history, whatever its cut: every push archived, with every
//! branch, tag and retained commit, and the internal segment target (which
//! only decides checkpoints and compaction). Unit layer (fakes).
//!
//! The fixture source runs a retention hook (`common::retention`), so
//! every rewind, deletion and moved tag in it leaves `refs/retained/<oid>` as
//! Gitea's `reference-transaction` hook does on a push.
//!
//! Each history is restored from the store at a chosen version, which only an
//! archive kept in clear allows: these rigs keep public archives in clear.

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use common::retention::install_hooks;
use common::{fail, Rig};
use forge_archive::fixtures::{build_demo_with, pseudo_random_bytes, DemoStage};
use forge_archive::git::Git;
use forge_archive::inventory::{all_objects, history_objects};
use forge_archive::mirror::RETAINED_REFS;
use forge_archive::scratch::fresh_dir;
use forge_archiver::policy::{ArchivePolicy, MAX_SEGMENTS};
use forge_archiver::recovery::recover_version;
use forge_archiver::{Hooks, Phase};
use forge_core::digest::Digest;
use forge_core::envelope::open_manifest;
use forge_core::manifest::Manifest;

/// The forge's working copy stand-in: a demo repository whose every ref
/// update runs the forge's retention hooks.
struct Src {
    dir: PathBuf,
    hooks: PathBuf,
}

impl Src {
    /// Stage one of the demo history.
    fn new(label: &str) -> Self {
        let root = fresh_dir(label);
        let hooks = root.join("hooks");
        install_hooks(&hooks).unwrap_or_else(|e| fail(&format!("hooks: {e}")));
        let src = Self {
            dir: root.join("src"),
            hooks,
        };
        src.stage(DemoStage::One);
        src
    }

    fn stage(&self, stage: DemoStage) {
        build_demo_with(&self.dir, stage, Some(&self.hooks))
            .unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    }

    fn git(&self, args: &[&str]) -> String {
        Git::new(&self.dir)
            .with_hooks_path(&self.hooks)
            .with_env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .with_env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .run_text(args)
            .unwrap_or_else(|e| fail(&format!("git {args:?}: {e}")))
    }

    fn commit(&self, file: &str, bytes: &[u8], msg: &str) -> String {
        let path = self.dir.join(file);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap_or_else(|e| fail(&format!("mkdir: {e}")));
        }
        std::fs::write(&path, bytes).unwrap_or_else(|e| fail(&format!("write: {e}")));
        self.git(&["add", file]);
        self.git(&["commit", "-q", "-m", msg]);
        self.git(&["rev-parse", "HEAD"])
    }
}

/// A segment target.
fn policy(max_segments: u32) -> ArchivePolicy {
    ArchivePolicy { max_segments }
}

async fn run(rig: &Rig, aid: &Digest) -> Vec<u64> {
    rig.archiver
        .run_until_clean(aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("archive: {e}")))
}

async fn push(rig: &Rig, id: u64, aid: &Digest) -> Vec<u64> {
    rig.archiver
        .notify_push(id)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    run(rig, aid).await
}

async fn manifest(rig: &Rig, aid: &Digest, version: u64) -> Manifest {
    let env = rig
        .archiver
        .manifest_envelope(aid, version)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| fail(&format!("v{version} missing")));
    open_manifest(&env, &rig.key.public(), aid)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .manifest
}

/// Restore version `m.version` from the store alone, as a fresh recovery
/// does: the recovery card's Pointer, the signed manifest chain read from
/// the store (not the archiver's caches) and verified down to v1, then that
/// version's segments, by their stored addresses.
async fn restore_from_store(rig: &Rig, m: &Manifest, dest: &Path) {
    // The Pointer is published by the outbox.
    let _ = rig.archiver.process_outbox().await;
    let card = rig
        .archiver
        .recovery_card(&m.archive_id)
        .ok()
        .flatten()
        .unwrap_or_else(|| fail("a recovery card"));
    recover_version(&rig.store, &card, dest, Some(m.version), Some(m.version))
        .await
        .unwrap_or_else(|e| fail(&format!("recover v{}: {e}", m.version)));
}

fn heads_and_tags(dir: &Path) -> Vec<(String, String)> {
    Git::new(dir)
        .refs()
        .unwrap_or_default()
        .into_iter()
        .filter(|(n, _)| n.starts_with("refs/heads/") || n.starts_with("refs/tags/"))
        .collect()
}

/// Every version from `first` to `last`, each restored from the store alone
/// (its manifest and segments, nothing else), holds every object the one
/// before it held: no version, interim or not, gives up history.
async fn each_version_keeps_the_previous(
    rig: &Rig,
    aid: &Digest,
    first: u64,
    last: u64,
    label: &str,
) {
    let mut previous: Option<(u64, BTreeSet<String>)> = None;
    for v in first..=last {
        let m = manifest(rig, aid, v).await;
        let dir = fresh_dir(&format!("{label}-v{v}")).join("restored.git");
        restore_from_store(rig, &m, &dir).await;
        let objects = all_objects(&Git::new(&dir)).unwrap_or_else(|e| fail(&format!("{e}")));
        if let Some((p, before)) = &previous {
            let lost: Vec<&String> = before.difference(&objects).collect();
            assert!(lost.is_empty(), "v{v} lost {} objects of v{p}", lost.len());
        }
        previous = Some((v, objects));
    }
}

/// What one segment-target run produced.
struct Outcome {
    objects: BTreeSet<String>,
    head_segments: usize,
    stored_bytes: u64,
    checkpoints: u64,
    versions: u64,
}

/// The same history, pushed the same way, under `p`: two stages, rewinds and
/// deletions the archiver never observes, then many small pushes. Restored
/// from the store, it must equal the source's complete history exactly.
async fn archive_everything(label: &str, p: &ArchivePolicy) -> Outcome {
    let rig = Rig::plaintext(label);
    let src = Src::new(label);
    rig.forge.add(51, "alice/demo", false, &src.dir);
    let aid = rig
        .archiver
        .set_policy(51, p)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(run(&rig, &aid).await, vec![1]);
    // Stage two: merge, a force-pushed branch, a new tag, a deleted tag.
    src.stage(DemoStage::Two);
    assert_eq!(push(&rig, 51, &aid).await, vec![2]);
    // The source's complete history now, taken independently of the archive:
    // v2 must restore to exactly this.
    let history_at_v2 =
        history_objects(&Git::new(&src.dir)).unwrap_or_else(|e| fail(&format!("{e}")));
    // Between two observations: a commit, rewound away (never observed by the
    // archiver), a deleted branch and a moved annotated tag.
    let lost_commit = src.commit("draft.txt", b"pushed, then force-pushed away\n", "draft");
    src.git(&["reset", "-q", "--hard", "HEAD~1"]);
    src.git(&["branch", "-D", "feature"]);
    src.git(&["tag", "-f", "-a", "-m", "retagged", "v2.0"]);
    let retained = src.git(&["for-each-ref", "--format=%(objectname)", RETAINED_REFS]);
    assert!(
        retained.contains(&lost_commit),
        "the forge hook kept the rewound commit"
    );
    assert_eq!(push(&rig, 51, &aid).await, vec![3]);
    // Many small pushes, each with new objects: one segment per version.
    for n in 0..18u32 {
        let blob = pseudo_random_bytes(16 * 1024, 7 + n);
        src.commit(&format!("data/{n}.bin"), &blob, &format!("data {n}"));
        assert_eq!(push(&rig, 51, &aid).await.len(), 1, "push {n}: one version");
    }
    // Pushing nothing new makes no version (retained history already covered).
    assert!(push(&rig, 51, &aid).await.is_empty());
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let head = manifest(&rig, &aid, st.head_version).await;
    assert!(head.segments.len() <= usize::try_from(p.max_segments).unwrap_or(usize::MAX));
    // Restore the head from the store alone.
    let dest = fresh_dir(&format!("{label}-restored")).join("repo.git");
    restore_from_store(&rig, &head, &dest).await;
    let restored = all_objects(&Git::new(&dest)).unwrap_or_else(|e| fail(&format!("{e}")));
    let history = history_objects(&Git::new(&src.dir)).unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        restored, history,
        "{label}: the complete history, nothing more or less"
    );
    assert!(
        restored.contains(&lost_commit),
        "{label}: the force-pushed-away commit"
    );
    assert_eq!(
        heads_and_tags(&dest),
        heads_and_tags(&src.dir),
        "{label}: refs"
    );
    assert_eq!(
        Git::new(&dest).head_symref().ok().flatten(),
        Git::new(&src.dir).head_symref().ok().flatten()
    );
    // The restored copy keeps unreachable history reachable, as the forge does.
    assert_eq!(
        history_objects(&Git::new(&dest)).unwrap_or_else(|e| fail(&format!("{e}"))),
        history
    );
    // Every earlier version is still a complete restore point.
    let v2 = manifest(&rig, &aid, 2).await;
    let dest2 = fresh_dir(&format!("{label}-v2")).join("repo.git");
    restore_from_store(&rig, &v2, &dest2).await;
    let want: Vec<(String, String)> = v2
        .refs
        .iter()
        .map(|r| (r.name.clone(), r.oid.to_string()))
        .collect();
    assert_eq!(
        heads_and_tags(&dest2),
        want,
        "{label}: v2 restores as archived"
    );
    assert_eq!(
        all_objects(&Git::new(&dest2)).unwrap_or_else(|e| fail(&format!("{e}"))),
        history_at_v2,
        "{label}: v2 holds exactly the history the source had then"
    );
    let g = rig
        .archiver
        .counters(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    Outcome {
        objects: restored,
        head_segments: head.segments.len(),
        stored_bytes: g.stored_bytes.unwrap_or_default(),
        checkpoints: g.checkpoints.unwrap_or_default(),
        versions: st.head_version,
    }
}

/// Minimum, typical and maximum segments per version archive the
/// same complete history (object for object, rewound and deleted history
/// included); only the cut differs, and the storage cost shows it.
#[tokio::test]
async fn complete_history_is_identical_at_minimum_typical_and_maximum() {
    let min = archive_everything("pg1-min", &policy(1)).await;
    let typical = archive_everything("pg1-typ", &policy(16)).await;
    let max = archive_everything("pg1-max", &policy(MAX_SEGMENTS)).await;
    assert_eq!(min.objects, max.objects, "min and max: same history");
    assert_eq!(
        typical.objects, max.objects,
        "typical and max: same history"
    );
    assert_eq!((min.versions, typical.versions, max.versions), (21, 21, 21));
    // Minimum: every version with new objects is one checkpoint segment.
    assert_eq!(min.head_segments, 1);
    assert_eq!(min.checkpoints, 20);
    // Typical: at most 16 listed, so at least one checkpoint after 21 segments.
    assert!(typical.head_segments <= 16 && typical.checkpoints >= 1);
    // Maximum: never a checkpoint here; one segment per version.
    assert_eq!((max.head_segments, max.checkpoints), (21, 0));
    // The trade-off is real: checkpoints store the history again.
    assert!(min.stored_bytes > typical.stored_bytes);
    assert!(typical.stored_bytes > max.stored_bytes);
}

/// Switching the segment target on a live archive (max -> min -> typical)
/// keeps every version complete; the switch itself archives nothing.
#[tokio::test]
async fn switching_settings_keeps_the_history_complete() {
    let rig = Rig::plaintext("pg2");
    let src = Src::new("pg2");
    rig.forge.add(52, "alice/demo", false, &src.dir);
    let aid = rig
        .archiver
        .set_policy(52, &policy(MAX_SEGMENTS))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(run(&rig, &aid).await, vec![1]);
    src.stage(DemoStage::Two);
    assert_eq!(push(&rig, 52, &aid).await, vec![2]);
    assert_eq!(manifest(&rig, &aid, 2).await.segments.len(), 2);
    for (p, want_segments) in [(policy(1), 1), (policy(16), 2)] {
        rig.archiver
            .set_policy(52, &p)
            .unwrap_or_else(|e| fail(&format!("{e}")));
        assert!(
            run(&rig, &aid).await.is_empty(),
            "a settings change alone archives nothing"
        );
        src.commit("switch.txt", format!("{p:?}").as_bytes(), "switch");
        let v = push(&rig, 52, &aid).await;
        assert_eq!(v.len(), 1);
        let version = v.first().copied().unwrap_or_default();
        let m = manifest(&rig, &aid, version).await;
        assert_eq!(m.segments.len(), want_segments, "{p:?}");
        let dest = fresh_dir(&format!("pg2-{version}")).join("repo.git");
        restore_from_store(&rig, &m, &dest).await;
        assert_eq!(
            all_objects(&Git::new(&dest)).unwrap_or_else(|e| fail(&format!("{e}"))),
            history_objects(&Git::new(&src.dir)).unwrap_or_else(|e| fail(&format!("{e}"))),
            "v{version}: complete history"
        );
    }
}

/// A policy stored by an earlier version (which used to select refs)
/// is read as the default; the next version catches up on every ref it left out.
#[tokio::test]
async fn a_legacy_ref_selecting_policy_migrates_and_archives_every_ref() {
    let rig = Rig::plaintext("pg3");
    let src = Src::new("pg3");
    rig.forge.add(53, "alice/demo", false, &src.dir);
    let aid = rig
        .archiver
        .notify_push(53)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let legacy = r#"{"branches":{"mode":"none"},"tags":{"mode":"only","patterns":["v*"]}}"#;
    let conn = rusqlite::Connection::open(rig.state_dir.join("archive.db"))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    conn.execute(
        "UPDATE archives SET policy = ?1 WHERE archive_id = ?2",
        rusqlite::params![legacy, aid.to_hex()],
    )
    .unwrap_or_else(|e| fail(&format!("{e}")));
    let p = rig
        .archiver
        .policy(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(p.max_segments, MAX_SEGMENTS);
    assert_eq!(run(&rig, &aid).await, vec![1]);
    assert_eq!(
        manifest(&rig, &aid, 1).await.refs.len(),
        heads_and_tags(&src.dir).len(),
        "every branch and tag, not only v* tags"
    );
    // The archive is populated, the legacy policy still stored: the next push
    // (a merge, a force-pushed branch, new and deleted tags) is archived in
    // full too, and the complete history restores from the store alone.
    src.stage(DemoStage::Two);
    assert_eq!(push(&rig, 53, &aid).await, vec![2]);
    assert_eq!(
        manifest(&rig, &aid, 2).await.refs.len(),
        heads_and_tags(&src.dir).len()
    );
    assert_complete(&rig, &aid, &src, "pg3").await;
}

/// An out-of-bounds segment target is refused before it is stored.
#[test]
fn out_of_bounds_settings_are_refused() {
    let rig = Rig::plaintext("pg6");
    assert!(rig.archiver.set_policy(56, &policy(0)).is_err());
    assert!(rig
        .archiver
        .set_policy(56, &policy(MAX_SEGMENTS + 1))
        .is_err());
    assert!(rig.archiver.set_policy(56, &policy(1)).is_ok());
}

/// A rig whose segment cap is 4 MiB (a quarter of a 16 MiB budget).
const SMALL_BUDGET: u64 = 16 * 1024 * 1024;

fn blob_commit(src: &Src, name: &str, mib: usize, seed: u32) -> String {
    let blob = pseudo_random_bytes(mib * 1024 * 1024, seed);
    src.commit(&format!("data/{name}.bin"), &blob, name)
}

async fn assert_complete(rig: &Rig, aid: &Digest, src: &Src, label: &str) -> Manifest {
    let st = rig
        .archiver
        .archive_state(aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let head = manifest(rig, aid, st.head_version).await;
    let dest = fresh_dir(label).join("repo.git");
    restore_from_store(rig, &head, &dest).await;
    assert_eq!(
        all_objects(&Git::new(&dest)).unwrap_or_else(|e| fail(&format!("{e}"))),
        history_objects(&Git::new(&src.dir)).unwrap_or_else(|e| fail(&format!("{e}"))),
        "{label}: complete history"
    );
    assert_eq!(
        heads_and_tags(&dest),
        heads_and_tags(&src.dir),
        "{label}: refs"
    );
    head
}

/// A change larger than one segment (here 6 MiB of new objects in one
/// observation, with a 4 MiB cap, as pushes between two observations can gather) is archived in
/// bounded parts, one interim version each that keeps the previous refs, then
/// the change itself; nothing is given up.
#[tokio::test]
async fn a_change_larger_than_one_segment_is_archived_in_parts() {
    let rig = Rig::plaintext_with_budget("pg7", SMALL_BUDGET);
    let src = Src::new("pg7");
    rig.forge.add(57, "alice/demo", false, &src.dir);
    let aid = rig
        .archiver
        .set_policy(57, &policy(MAX_SEGMENTS))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(run(&rig, &aid).await, vec![1]);
    for n in 0..6u32 {
        blob_commit(&src, &format!("big{n}"), 1, 100 + n);
    }
    let versions = push(&rig, 57, &aid).await;
    assert!(versions.len() >= 2, "parts, then the change: {versions:?}");
    let v1 = manifest(&rig, &aid, 1).await;
    for v in versions.iter().take(versions.len() - 1) {
        let m = manifest(&rig, &aid, *v).await;
        assert_eq!(m.refs, v1.refs, "interim v{v} keeps the previous refs");
        assert!(m.segments.iter().all(|s| s.size <= 4 * 1024 * 1024));
    }
    // Each interim version restores on its own, with everything before it.
    let last = versions.last().copied().unwrap_or(1);
    each_version_keeps_the_previous(&rig, &aid, 1, last, "pg7").await;
    let head = assert_complete(&rig, &aid, &src, "pg7").await;
    assert!(head.segments.len() >= 3);
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(st.last_error.is_none(), "{:?}", st.last_error);
}

/// With automatic public zips on, a change archived in parts gives no zip
/// of an interim version (it keeps the previous head), and the switch stays
/// on: only the change itself is a candidate.
#[tokio::test]
async fn interim_versions_get_no_public_zip() {
    let rig = Rig::plaintext_with_budget("pg7z", SMALL_BUDGET);
    let src = Src::new("pg7z");
    rig.forge.add(58, "alice/demo", false, &src.dir);
    let aid = rig
        .archiver
        .set_policy(58, &policy(MAX_SEGMENTS))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(run(&rig, &aid).await, vec![1]);
    let drain = || async {
        rig.archiver
            .process_outbox()
            .await
            .unwrap_or_else(|e| fail(&format!("{e}")));
        rig.archiver
            .process_public_zips()
            .await
            .unwrap_or_else(|e| fail(&format!("{e}")));
    };
    rig.archiver
        .set_public_zip_auto(&aid, true, "alice")
        .unwrap_or_else(|e| fail(&format!("{e}")));
    drain().await;
    for n in 0..6u32 {
        blob_commit(&src, &format!("big{n}"), 1, 100 + n);
    }
    let versions = push(&rig, 58, &aid).await;
    assert!(versions.len() >= 2, "parts, then the change: {versions:?}");
    drain().await;
    let zipped: Vec<u64> = rig
        .archiver
        .public_zips(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .iter()
        .map(|z| z.version)
        .collect();
    let last = versions.last().copied().unwrap_or(0);
    for v in versions.iter().take(versions.len() - 1) {
        assert!(!zipped.contains(v), "interim v{v} has no zip: {zipped:?}");
        assert!(!rig
            .archiver
            .version_public(&aid, *v)
            .unwrap_or_else(|e| fail(&format!("{e}"))));
    }
    assert!(rig
        .archiver
        .public_zip_auto(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}"))));
    // The change itself was the candidate: a zip, or (its files are over
    // the size limit here) the reason it has none.
    let problem = rig
        .archiver
        .public_zip_problem(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(
        zipped.contains(&last) || problem.is_some_and(|p| p.version == last),
        "v{last}: zips {zipped:?}"
    );
}

/// At the segment target, a checkpoint over the cap becomes a
/// compaction of the leading segments that fit (an interim version), so the
/// target holds while the complete history fits in that many segments.
#[tokio::test]
async fn a_checkpoint_over_the_cap_compacts_adjacent_segments() {
    let rig = Rig::plaintext_with_budget("pg8", SMALL_BUDGET);
    let src = Src::new("pg8");
    rig.forge.add(58, "alice/demo", false, &src.dir);
    let aid = rig
        .archiver
        .set_policy(58, &policy(3))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(run(&rig, &aid).await, vec![1]);
    for n in 0..4u32 {
        blob_commit(&src, &format!("mid{n}"), 1, 200 + n);
        push(&rig, 58, &aid).await;
        let st = rig
            .archiver
            .archive_state(&aid)
            .unwrap_or_else(|e| fail(&format!("{e}")));
        let m = manifest(&rig, &aid, st.head_version).await;
        assert!(
            m.segments.len() <= 3,
            "push {n}: {} segments",
            m.segments.len()
        );
        assert!(st.last_error.is_none(), "{:?}", st.last_error);
    }
    let g = rig
        .archiver
        .counters(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(
        g.checkpoints.unwrap_or_default() >= 1,
        "a compaction happened"
    );
    // Every version, the compactions' interim ones included, restores on its
    // own with everything before it.
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    each_version_keeps_the_previous(&rig, &aid, 1, st.head_version, "pg8").await;
    assert_complete(&rig, &aid, &src, "pg8").await;
}

/// A retained-only change (push B, rewind to A) frozen in a job, then
/// a crash and the loss of the disposable mirror: the resumed job finds the
/// retained object missing, drops the observation, and the next one archives B.
#[tokio::test]
async fn retained_history_survives_a_crash_and_a_lost_mirror() {
    let rig = Rig::plaintext("pg9");
    let src = Src::new("pg9");
    rig.forge.add(59, "alice/demo", false, &src.dir);
    let aid = rig
        .archiver
        .notify_push(59)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(run(&rig, &aid).await, vec![1]);
    let b = src.commit("b.txt", b"pushed then rewound\n", "b");
    src.git(&["reset", "-q", "--hard", "HEAD~1"]);
    rig.archiver
        .notify_push(59)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let crash = Hooks {
        crash_after: Some(Phase::Snapshotted),
        ..Hooks::default()
    };
    assert!(rig.archiver.run_until_clean(&aid, &crash).await.is_err());
    let mirrors = rig.state_dir.join("mirrors");
    let aside = fresh_dir("pg9-lost-mirror");
    std::fs::rename(mirrors.join(format!("{aid}.git")), aside.join("mirror.git"))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let rig = rig.restart();
    // The frozen observation cannot be rebuilt: dropped, never archived wrong.
    let first = rig.archiver.run_until_clean(&aid, &Hooks::default()).await;
    if let Err(e) = &first {
        assert!(e.to_string().contains("missing"), "{e}");
    }
    let _ = rig.archiver.notify_push(59);
    run(&rig, &aid).await;
    let head = assert_complete(&rig, &aid, &src, "pg9").await;
    assert!(
        head.archived_tips().iter().any(|t| t.as_str() == b),
        "B is a segment tip"
    );
}

/// A private archive at the minimum (every version one sealed
/// checkpoint) restores the complete history through the archiver's view,
/// rebuilt from the sealed segment read back from the store (every local
/// cache evicted first: no plaintext copy can serve it).
#[tokio::test]
async fn private_checkpoints_restore_the_complete_history() {
    let rig = Rig::plaintext("pg10");
    let src = Src::new("pg10");
    rig.forge.add(60, "alice/secret", true, &src.dir);
    let aid = rig
        .archiver
        .set_policy(60, &policy(1))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(run(&rig, &aid).await, vec![1]);
    src.stage(DemoStage::Two);
    assert_eq!(push(&rig, 60, &aid).await, vec![2]);
    let m = manifest(&rig, &aid, 2).await;
    assert_eq!(m.segments.len(), 1);
    assert!(m.segments.iter().all(|s| s.autonomi.is_none()), "sealed");
    rig.archiver
        .evict_local_caches()
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let gets_before = rig.store.with(|s| s.gets);
    let (view, _) = rig
        .archiver
        .view_repo(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        all_objects(&Git::new(&view)).unwrap_or_else(|e| fail(&format!("{e}"))),
        history_objects(&Git::new(&src.dir)).unwrap_or_else(|e| fail(&format!("{e}")))
    );
    assert!(
        rig.store.with(|s| s.gets) > gets_before,
        "the sealed segment came from the store"
    );
}

/// New objects that are not commits (annotated tags of an archived
/// commit, with large messages) gathered past the cap are split by tips.
#[tokio::test]
async fn a_batch_of_large_tags_is_archived_in_parts() {
    let rig = Rig::plaintext_with_budget("pg11", SMALL_BUDGET);
    let src = Src::new("pg11");
    rig.forge.add(61, "alice/demo", false, &src.dir);
    let aid = rig
        .archiver
        .set_policy(61, &policy(MAX_SEGMENTS))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(run(&rig, &aid).await, vec![1]);
    for n in 0..4u32 {
        let text = hex::encode(pseudo_random_bytes(1536 * 1024, 300 + n));
        let msg = src.dir.join(format!("msg-{n}.txt"));
        std::fs::write(&msg, text).unwrap_or_else(|e| fail(&format!("{e}")));
        src.git(&[
            "tag",
            "-a",
            &format!("big-{n}"),
            "-F",
            &msg.display().to_string(),
        ]);
    }
    let versions = push(&rig, 61, &aid).await;
    assert!(
        versions.len() >= 2,
        "tag parts, then the refs: {versions:?}"
    );
    assert_complete(&rig, &aid, &src, "pg11").await;
}

/// A built segment lost before it reached the disk (a host crash
/// after the phase was saved) is rebuilt, never retried forever.
#[tokio::test]
async fn a_lost_pending_segment_is_rebuilt() {
    let rig = Rig::plaintext("pg12");
    let src = Src::new("pg12");
    rig.forge.add(62, "alice/demo", false, &src.dir);
    let aid = rig
        .archiver
        .notify_push(62)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let crash = Hooks {
        crash_after: Some(Phase::Built),
        ..Hooks::default()
    };
    assert!(rig.archiver.run_until_clean(&aid, &crash).await.is_err());
    let pending = rig.state_dir.join("pending");
    let aside = fresh_dir("pg12-lost");
    for entry in std::fs::read_dir(&pending)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .flatten()
    {
        let name = entry.file_name();
        std::fs::rename(entry.path(), aside.join(&name)).unwrap_or_else(|e| fail(&format!("{e}")));
    }
    let rig = rig.restart();
    let first = rig.archiver.run_until_clean(&aid, &Hooks::default()).await;
    if let Err(e) = &first {
        assert!(e.to_string().contains("rebuilding"), "{e}");
    }
    run(&rig, &aid).await;
    assert_complete(&rig, &aid, &src, "pg12").await;
}

/// A compaction that is not the leading run, with a segment after
/// it that depends on it. Target 6, cap 4 MiB: the first archive (about
/// 2 MiB), a 3.9 MiB commit, three 0.3 MiB commits, another 3.9 MiB commit
/// make six segments; the seventh push's checkpoint is over the cap, and the
/// only run that fits is the three small segments in the middle (the large
/// ones fit nothing next to them). They are compacted in place; the segments
/// around them are kept as they were; every version restores on its own with
/// everything before it. (The default target is the hard limit of 256: the
/// same code; the manifest's refusal of a 257th segment is unit-tested.)
#[tokio::test]
async fn a_compaction_in_the_middle_keeps_what_follows() {
    let rig = Rig::plaintext_with_budget("pg11", SMALL_BUDGET);
    let src = Src::new("pg11");
    rig.forge.add(61, "alice/demo", false, &src.dir);
    let aid = rig
        .archiver
        .set_policy(61, &policy(6))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(run(&rig, &aid).await, vec![1]);
    let kib = |k: usize, seed: u32, name: &str| {
        src.commit(
            &format!("data/{name}.bin"),
            &pseudo_random_bytes(k * 1024, seed),
            name,
        );
    };
    kib(3_994, 400, "big0");
    push(&rig, 61, &aid).await;
    for (i, name) in ["s1", "s2", "s3"].iter().enumerate() {
        kib(300, 401 + i as u32, name);
        push(&rig, 61, &aid).await;
    }
    kib(3_994, 404, "big1");
    push(&rig, 61, &aid).await;
    let before_v = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .head_version;
    let before = manifest(&rig, &aid, before_v).await;
    assert_eq!(before.segments.len(), 6, "at the target");
    kib(300, 405, "s4");
    let versions = push(&rig, 61, &aid).await;
    assert!(
        versions.len() >= 2,
        "a compaction, then the change: {versions:?}"
    );
    let first = versions.first().copied().unwrap_or(before_v);
    let compacted = manifest(&rig, &aid, first).await;
    let shas = |m: &Manifest| m.segments.iter().map(|s| s.sha256).collect::<Vec<_>>();
    let (b, c) = (shas(&before), shas(&compacted));
    assert_eq!(
        c.len(),
        4,
        "three segments became one: {} -> {}",
        b.len(),
        c.len()
    );
    assert_eq!(c.get(..2), b.get(..2), "the two leading segments kept");
    assert_eq!(c.get(3), b.get(5), "the large segment after the run kept");
    assert!(
        !b.contains(c.get(2).unwrap_or(&Digest([0; 32]))),
        "a new segment in the middle"
    );
    // The stored segments' packs concatenated: never larger than what it replaces.
    let replaced: u64 = before.segments.iter().skip(2).take(3).map(|s| s.size).sum();
    let merged = compacted.segments.get(2).map_or(u64::MAX, |s| s.size);
    assert!(merged <= replaced, "{merged} <= {replaced}");
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(st.last_error.is_none(), "{:?}", st.last_error);
    each_version_keeps_the_previous(&rig, &aid, before_v, st.head_version, "pg11").await;
    assert_complete(&rig, &aid, &src, "pg11").await;
}

/// A crash right after each persisted phase of a split change's
/// first interim version (built, segment stored, manifest signed, manifest
/// stored): the archiver restarted finishes it, nothing is archived twice or
/// lost, and every version restores alone with everything before it.
#[tokio::test]
async fn a_crash_around_an_interim_version_loses_nothing() {
    let mut rig = Rig::plaintext_with_budget("pg14", SMALL_BUDGET);
    let src = Src::new("pg14");
    rig.forge.add(64, "alice/demo", false, &src.dir);
    let aid = rig
        .archiver
        .set_policy(64, &policy(MAX_SEGMENTS))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(run(&rig, &aid).await, vec![1]);
    let phases = [
        Phase::Built,
        Phase::SegmentStored,
        Phase::ManifestSigned,
        Phase::ManifestStored,
    ];
    for (k, phase) in phases.into_iter().enumerate() {
        // 6 MiB over a 4 MiB cap: split, the first part an interim version.
        for n in 0..6u32 {
            blob_commit(&src, &format!("p{k}-{n}"), 1, 600 + 10 * k as u32 + n);
        }
        rig.archiver
            .notify_push(64)
            .unwrap_or_else(|e| fail(&format!("{e}")));
        let crash = Hooks {
            crash_after: Some(phase),
            ..Hooks::default()
        };
        assert!(
            rig.archiver.run_until_clean(&aid, &crash).await.is_err(),
            "crash {k}"
        );
        rig = rig.restart();
        run(&rig, &aid).await;
        let st = rig
            .archiver
            .archive_state(&aid)
            .unwrap_or_else(|e| fail(&format!("{e}")));
        assert!(
            st.last_error.is_none(),
            "after crash {k}: {:?}",
            st.last_error
        );
    }
    let head_version = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .head_version;
    each_version_keeps_the_previous(&rig, &aid, 1, head_version, "pg14").await;
    assert_complete(&rig, &aid, &src, "pg14").await;
}

/// The hard limit itself at the default target, with a history over the cap
/// (two incompressible 3 MiB pushes, 4 MiB cap): the push that would list a
/// 257th segment compacts instead, and every version around it restores alone
/// with everything before it. Long (257 archive runs): run with `--ignored`.
#[tokio::test]
#[ignore = "long: about 257 archive runs"]
async fn the_257th_segment_compacts_instead() {
    let rig = Rig::plaintext_with_budget("pg15", SMALL_BUDGET);
    let src = Src::new("pg15");
    rig.forge.add(65, "alice/demo", false, &src.dir);
    let aid = rig
        .archiver
        .set_policy(65, &policy(MAX_SEGMENTS))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(run(&rig, &aid).await, vec![1]);
    blob_commit(&src, "big0", 3, 700);
    push(&rig, 65, &aid).await;
    blob_commit(&src, "big1", 3, 701);
    push(&rig, 65, &aid).await;
    let mut n = 0u32;
    loop {
        let st = rig
            .archiver
            .archive_state(&aid)
            .unwrap_or_else(|e| fail(&format!("{e}")));
        let m = manifest(&rig, &aid, st.head_version).await;
        if m.segments.len() >= MAX_SEGMENTS as usize {
            break;
        }
        assert!(n < 400, "it reaches the limit");
        src.commit(
            &format!("small/{n}.txt"),
            format!("{n}\n").as_bytes(),
            &format!("s{n}"),
        );
        push(&rig, 65, &aid).await;
        n += 1;
    }
    let before = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .head_version;
    src.commit("small/last.txt", b"last\n", "last");
    let versions = push(&rig, 65, &aid).await;
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(st.last_error.is_none(), "{:?}", st.last_error);
    let head = manifest(&rig, &aid, st.head_version).await;
    assert!(
        head.segments.len() <= MAX_SEGMENTS as usize,
        "{}",
        head.segments.len()
    );
    assert!(
        versions.len() >= 2,
        "a compaction, then the change: {versions:?}"
    );
    each_version_keeps_the_previous(&rig, &aid, before, st.head_version, "pg15").await;
    assert_complete(&rig, &aid, &src, "pg15").await;
}

/// A checkpoint never repacks: at target 1 (every version one
/// checkpoint), each checkpoint holds the previous one's entries as stored
/// and the change's own, so a push of 512 KiB that does not compress grows it
/// by about that, and a push renaming every file (which a repack could make
/// larger, by separating similar objects) grows it by its new trees only.
#[tokio::test]
async fn checkpoints_grow_only_by_the_change() {
    let rig = Rig::plaintext("pg16");
    let src = Src::new("pg16");
    rig.forge.add(66, "alice/demo", false, &src.dir);
    let aid = rig
        .archiver
        .set_policy(66, &policy(1))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(run(&rig, &aid).await, vec![1]);
    let size = |m: &Manifest| m.segments.iter().map(|s| s.size).sum::<u64>();
    let v1 = manifest(&rig, &aid, 1).await;
    src.commit(
        "data/noise.bin",
        &pseudo_random_bytes(512 * 1024, 800),
        "noise",
    );
    assert_eq!(push(&rig, 66, &aid).await, vec![2]);
    let v2 = manifest(&rig, &aid, 2).await;
    assert_eq!(v2.segments.len(), 1, "one checkpoint");
    assert!(size(&v2) >= size(&v1), "it keeps v1's entries");
    assert!(
        size(&v2) <= size(&v1) + 512 * 1024 + 64 * 1024,
        "{} <= {} + the change",
        size(&v2),
        size(&v1)
    );
    // Every file renamed: new trees, no new blob.
    src.git(&["mv", "data", "renamed-data"]);
    src.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "commit",
        "-q",
        "-m",
        "rename",
    ]);
    assert_eq!(push(&rig, 66, &aid).await, vec![3]);
    let v3 = manifest(&rig, &aid, 3).await;
    assert!(
        size(&v3) <= size(&v2) + 64 * 1024,
        "{} <= {} + new trees",
        size(&v3),
        size(&v2)
    );
    // The previous checkpoint's pack entries, byte for byte, in the next one
    // (a repack, whatever its order, would not keep them).
    for (older, newer) in [(&v1, &v2), (&v2, &v3)] {
        let before = entries(&stored_segment(&rig, older).await);
        let after = stored_segment(&rig, newer).await;
        assert!(
            contains(&after, &before),
            "v{}'s entries kept in v{}",
            older.version,
            newer.version
        );
    }
    each_version_keeps_the_previous(&rig, &aid, 1, 3, "pg16").await;
    assert_complete(&rig, &aid, &src, "pg16").await;
}

/// The bytes of `m`'s only segment, read from the store.
async fn stored_segment(rig: &Rig, m: &Manifest) -> Vec<u8> {
    use forge_core::store::ImmutableStore as _;
    let addr = m
        .segments
        .first()
        .and_then(|s| s.autonomi)
        .unwrap_or_else(|| fail("a stored public segment"));
    rig.store
        .get_public(addr)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
}

/// The pack entries of a bundle (after its header, without the pack's own
/// header and checksum).
fn entries(bundle: &[u8]) -> Vec<u8> {
    let start = bundle
        .windows(2)
        .position(|w| w == b"\n\n")
        .map_or(0, |p| p + 2);
    let pack = bundle.get(start..).unwrap_or_default();
    pack.get(12..pack.len().saturating_sub(20))
        .unwrap_or_default()
        .to_vec()
}

/// Whether `hay` holds `needle` as a contiguous run.
fn contains(hay: &[u8], needle: &[u8]) -> bool {
    let Some(head) = needle.get(..needle.len().min(64)) else {
        return needle.is_empty();
    };
    hay.windows(head.len())
        .enumerate()
        .filter(|(_, w)| *w == head)
        .any(|(i, _)| hay.get(i..i + needle.len()) == Some(needle))
}

/// An archive populated selectively (as an earlier version, which
/// archived only some refs, left it: here v1 holds `main` only, made while
/// the forge's copy showed nothing else), under the legacy policy still
/// stored: the next version catches up on every branch and tag left out,
/// with their history, and the complete history restores from the store.
#[tokio::test]
async fn a_selective_archive_catches_up_on_what_it_left_out() {
    let rig = Rig::plaintext("pg3b");
    let src = Src::new("pg3b");
    // The selective predecessor: only `main`.
    let only_main = fresh_dir("pg3b-main").join("only-main.git");
    let parent = only_main
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    Git::new(&parent)
        .run_text(&["init", "-q", "--bare", "only-main.git"])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let src_arg = src.dir.display().to_string();
    Git::new(&only_main)
        .run_text(&[
            "fetch",
            "-q",
            "--no-tags",
            &src_arg,
            "+refs/heads/main:refs/heads/main",
        ])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    Git::new(&only_main)
        .run_text(&["symbolic-ref", "HEAD", "refs/heads/main"])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    rig.forge.add(63, "alice/demo", false, &only_main);
    let aid = rig
        .archiver
        .notify_push(63)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let legacy = r#"{"branches":{"mode":"only","patterns":["main"]},"tags":{"mode":"none"}}"#;
    let conn = rusqlite::Connection::open(rig.state_dir.join("archive.db"))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    conn.execute(
        "UPDATE archives SET policy = ?1 WHERE archive_id = ?2",
        rusqlite::params![legacy, aid.to_hex()],
    )
    .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(run(&rig, &aid).await, vec![1]);
    assert_eq!(manifest(&rig, &aid, 1).await.refs.len(), 1, "main only");
    assert!(heads_and_tags(&src.dir).len() > 1, "the forge has more");
    // The forge's copy as it really is: every branch and tag.
    rig.forge.add(63, "alice/demo", false, &src.dir);
    assert_eq!(push(&rig, 63, &aid).await, vec![2]);
    assert_eq!(
        manifest(&rig, &aid, 2).await.refs.len(),
        heads_and_tags(&src.dir).len(),
        "every ref the selective version left out"
    );
    assert_complete(&rig, &aid, &src, "pg3b").await;
}

/// A change admitted (its reservation held until it is archived)
/// and split, its first part an interim version (the archiver restarted right
/// after storing it), then a compaction for the rest at the segment target:
/// the compaction is not refused for room the reservation still counts though
/// its first part is archived (a concatenation never grows the list). Small
/// scale: a 40 MiB mirror (history kept under half of it), a 4 MiB segment
/// cap, target 6.
#[tokio::test]
async fn a_split_change_still_compacts_at_the_target() {
    let mut cfg = common::plaintext_config(fresh_dir("pg17").join("state"));
    cfg.budget_bytes = SMALL_BUDGET;
    cfg.mirror_max_bytes = 40 * 1024 * 1024;
    cfg.sponsor_budget_atto = 1_000 * forge_archiver::payments::UNIT;
    let rig = Rig::with_config(
        cfg.clone(),
        common::FakeStore::default(),
        common::FakeForge::default(),
    );
    let src = Src::new("pg17");
    rig.forge.add(67, "alice/demo", false, &src.dir);
    let aid = rig
        .archiver
        .set_policy(67, &policy(6))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(run(&rig, &aid).await, vec![1]);
    let kib = |k: usize, seed: u32, name: &str| {
        src.commit(
            &format!("data/{name}.bin"),
            &pseudo_random_bytes(k * 1024, seed),
            name,
        );
    };
    kib(3_994, 900, "big0");
    push(&rig, 67, &aid).await;
    for (i, name) in ["s1", "s2", "s3"].iter().enumerate() {
        kib(300, 901 + i as u32, name);
        push(&rig, 67, &aid).await;
    }
    // The next change, admitted as the forge would (its reservation held
    // until it is archived): six 1 MiB files, over one segment.
    let needs = forge_archiver::payments::PushNeeds {
        new_bytes: 6 * 1024 * 1024 + 64 * 1024,
        max_object: 1024 * 1024,
        max_commit: 1100 * 1024,
        objects: 30,
        refs_after: 8,
        refs_before: 0,
        ref_updates: 1,
        commits: 6,
        boundary: 1,
        new_ref_bytes: 0,
        tags: 0,
        parents: 6,
        walk_bytes: 4096,
    };
    let admitted = rig
        .archiver
        .admit(forge_archiver::AdmissionAsk {
            repo_id: 67,
            full_name: "alice/demo",
            owner: "alice",
            pusher: "alice",
            private: false,
            needs,
        })
        .await;
    assert!(admitted.ok, "{}", admitted.reason);
    let before = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .head_version;
    for n in 0..6u32 {
        kib(1024, 910 + n, &format!("six{n}"));
    }
    rig.archiver
        .notify_push(67)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let crash = Hooks {
        crash_after: Some(Phase::ManifestStored),
        ..Hooks::default()
    };
    assert!(rig.archiver.run_until_clean(&aid, &crash).await.is_err());
    let rig = rig.restart_with(cfg);
    run(&rig, &aid).await;
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(st.last_error.is_none(), "{:?}", st.last_error);
    assert!(
        st.head_version >= before + 3,
        "a part, a compaction, the rest: v{before} to v{}",
        st.head_version
    );
    let head = manifest(&rig, &aid, st.head_version).await;
    assert!(
        head.segments.len() <= 6,
        "{} segments: compacted, not over the target",
        head.segments.len()
    );
    each_version_keeps_the_previous(&rig, &aid, before, st.head_version, "pg17").await;
    assert_complete(&rig, &aid, &src, "pg17").await;
}
