//! Public zips: asked for, stored once per archived version as a public file
//! holding exactly `git archive`'s zip of that version's default branch,
//! paid like a push; only for a version archived while the repository was
//! public, and only while it still is, up to the upload itself.
//! Unit layer (fakes).

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use common::{fail, FakeForge, FakeStore, HeadHook, Rig};
use forge_archive::fixtures::{build_demo, DemoStage};
use forge_archive::git::Git;
use forge_archive::scratch::fresh_dir;
use forge_archiver::db::Db;
use forge_archiver::forge_api::{ForgeError, RepoInfo};
use forge_archiver::public_zip::{
    reader_error, try_link, zip_name, ZipRequest, PUBLIC_ZIP, PUBLIC_ZIP_AUTO_OUTBOX,
};
use forge_archiver::{Archiver, Hooks};
use forge_core::archive_id::archive_id;
use forge_core::digest::Digest;
use forge_core::store::Balances;

fn demo(label: &str) -> PathBuf {
    let dir = fresh_dir(label).join("src");
    build_demo(&dir, DemoStage::One).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Git::new(dir)
        .run_bytes(args, None)
        .unwrap_or_else(|e| fail(&format!("git {args:?}: {e}")));
    String::from_utf8_lossy(&out).trim().to_string()
}

/// A repository of its own: `files` committed on `main`.
fn repo_with(label: &str, files: &[(&str, Vec<u8>)]) -> PathBuf {
    let dir = fresh_dir(label).join("src");
    fs::create_dir_all(&dir).unwrap_or_else(|e| fail(&format!("{e}")));
    git(&dir, &["init", "-q", "-b", "main"]);
    for (name, bytes) in files {
        fs::write(dir.join(name), bytes).unwrap_or_else(|e| fail(&format!("{e}")));
    }
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "files"]);
    dir
}

fn commit_empty(src: &Path, message: &str) {
    git(src, &["commit", "-q", "--allow-empty", "-m", message]);
}

async fn archive(rig: &Rig, repo_id: u64) {
    let aid = rig
        .archiver
        .notify_push(repo_id)
        .unwrap_or_else(|e| fail(&format!("notify: {e}")));
    rig.archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("archive: {e}")));
}

/// What `git archive` makes of `commit` (default: HEAD) in `src`, under `name/`.
fn expected_zip(src: &Path, name: &str, commit: Option<&str>) -> Vec<u8> {
    let head = commit.map_or_else(|| git(src, &["rev-parse", "HEAD"]), str::to_string);
    Git::new(src)
        .run_bytes(
            &[
                "archive",
                "--format=zip",
                &format!("--prefix={name}/"),
                &head,
            ],
            None,
        )
        .unwrap_or_else(|e| fail(&format!("{e}")))
}

/// Both workers: the outbox (Pointers, statuses), then public zips.
async fn drain(rig: &Rig) {
    let report = rig
        .archiver
        .process_outbox()
        .await
        .unwrap_or_else(|e| fail(&format!("outbox: {e}")));
    assert_eq!(report.failed, 0, "{report:?}");
    let zips = rig
        .archiver
        .process_public_zips()
        .await
        .unwrap_or_else(|e| fail(&format!("zips: {e}")));
    assert_eq!(zips.failed, 0, "{zips:?}");
}

fn versions(rig: &Rig, aid: &Digest) -> Vec<u64> {
    rig.archiver
        .public_zips(aid)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .iter()
        .map(|z| z.version)
        .collect()
}

fn stored(rig: &Rig, address: &str) -> Vec<u8> {
    let address = Digest::parse(address).unwrap_or_else(|e| fail(&e));
    rig.store
        .with(|s| s.public.get(&address).cloned())
        .unwrap_or_else(|| fail("the zip is not a public file of the store"))
}

fn ask(rig: &Rig, aid: &Digest, version: u64) -> bool {
    rig.archiver
        .request_public_zip(aid, version)
        .unwrap_or_else(|e| fail(&format!("{e}")))
}

fn set_auto(rig: &Rig, aid: &Digest, on: bool) -> bool {
    rig.archiver
        .set_public_zip_auto(aid, on, "alice")
        .unwrap_or_else(|e| fail(&format!("{e}")))
}

fn auto(rig: &Rig, aid: &Digest) -> bool {
    rig.archiver
        .public_zip_auto(aid)
        .unwrap_or_else(|e| fail(&format!("{e}")))
}

fn problem(rig: &Rig, aid: &Digest) -> Option<(u64, String)> {
    rig.archiver
        .public_zip_problem(aid)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .map(|p| (p.version, p.reason))
}

#[tokio::test]
async fn a_public_repository_s_zip_is_its_archived_files_stored_once_per_version() {
    let rig = Rig::new("pz1");
    let src = demo("pz1");
    rig.forge.add(7, "alice/demo", false, &src);
    archive(&rig, 7).await;
    let aid = archive_id("test-forge", 7);
    assert!(
        versions(&rig, &aid).is_empty(),
        "nothing is published unasked"
    );
    drain(&rig).await;
    assert!(versions(&rig, &aid).is_empty(), "not on a push either");

    assert!(ask(&rig, &aid, 1));
    assert!(!ask(&rig, &aid, 1), "asked once while it waits");
    let waiting = |rig: &Rig| {
        rig.archiver
            .public_zip_request(&aid)
            .unwrap_or_else(|e| fail(&format!("{e}")))
    };
    assert_eq!(
        waiting(&rig),
        Some(ZipRequest {
            version: Some(1),
            last_error: None
        })
    );
    drain(&rig).await;
    assert_eq!(waiting(&rig), None);
    let listed = rig
        .archiver
        .public_zips(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let [z] = listed.as_slice() else {
        fail(&format!("one zip expected: {listed:?}"))
    };
    assert_eq!((z.version, z.name.as_str()), (1, "demo"));
    let bytes = stored(&rig, &z.address);
    assert!(bytes.starts_with(b"PK\x03\x04"), "a zip");
    assert_eq!(
        bytes,
        expected_zip(&src, "demo", None),
        "the archived files"
    );
    assert_eq!(z.bytes, bytes.len() as u64);
    assert_eq!(z.sha256, Digest::of(&bytes).to_hex());
    let staged = fs::read_dir(rig.state_dir.join("pending"))
        .map(|d| {
            d.flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".public-zip"))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(staged, 0, "the zip built on disk is gone once stored");
    assert_eq!(
        try_link(&z.address),
        format!("https://try.autonomi.com/#{}", z.address)
    );
    assert_eq!(problem(&rig, &aid), None);

    // Paid like a push, charged to the owner.
    let view = rig
        .archiver
        .account_view("alice", 50)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        view.payments
            .iter()
            .filter(|p| p.what == PUBLIC_ZIP && p.version == Some(1))
            .count(),
        1,
        "{:?}",
        view.payments
    );

    // The same version again: nothing new is stored or paid.
    let puts = rig.store.with(|s| s.public_puts);
    assert!(ask(&rig, &aid, 1));
    drain(&rig).await;
    assert_eq!(versions(&rig, &aid), vec![1]);
    assert_eq!(rig.store.with(|s| s.public_puts), puts);
}

#[tokio::test]
async fn a_zip_holds_only_what_the_forge_shows_anyone_as_its_default_branch_at_upload() {
    let rig = Rig::new("pz-exact");
    let src = demo("pz-exact");
    rig.forge.add(11, "alice/demo", false, &src);
    archive(&rig, 11).await;
    drain(&rig).await;
    let aid = archive_id("test-forge", 11);
    let puts = rig.store.with(|s| s.public_puts);
    // v1 asked for; the default branch then moves on (v2 pushed) before the
    // worker uploads: v1 is no longer what anyone reads, so it is withdrawn.
    assert!(ask(&rig, &aid, 1));
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    drain(&rig).await;
    assert!(versions(&rig, &aid).is_empty());
    assert_eq!(rig.store.with(|s| s.public_puts), puts, "nothing uploaded");
    let (v, why) = problem(&rig, &aid).unwrap_or_else(|| fail("no reason kept"));
    assert_eq!(v, 1);
    assert!(why.contains("no longer this version's commit"), "{why}");
    assert_eq!(
        rig.store.unrecorded_halts.load(Ordering::SeqCst),
        0,
        "no halt"
    );
    let view = rig
        .archiver
        .account_view("alice", 50)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    // Settled before any funds were reserved: no payment at all.
    assert!(
        !view.payments.iter().any(|p| p.what == PUBLIC_ZIP),
        "{:?}",
        view.payments
    );
    // Archived, v2 is the default branch's commit: published.
    archive(&rig, 11).await;
    assert!(ask(&rig, &aid, 2));
    drain(&rig).await;
    assert_eq!(versions(&rig, &aid), vec![2]);
}

#[tokio::test]
async fn a_private_repository_s_files_are_never_published() {
    let rig = Rig::new("pz2");
    let src = demo("pz2");
    rig.forge.add(8, "alice/secret", true, &src);
    archive(&rig, 8).await;
    let aid = archive_id("test-forge", 8);
    // The push's own Pointer and recovery record first.
    drain(&rig).await;
    let puts = rig.store.with(|s| s.public_puts);
    assert!(!rig
        .archiver
        .version_public(&aid, 1)
        .unwrap_or_else(|e| fail(&format!("{e}"))));
    assert!(ask(&rig, &aid, 1));
    drain(&rig).await;
    assert!(versions(&rig, &aid).is_empty());
    assert_eq!(
        rig.archiver
            .public_zip_request(&aid)
            .unwrap_or_else(|e| fail(&format!("{e}"))),
        None,
        "the request is settled, not retried"
    );
    let (v, why) = problem(&rig, &aid).unwrap_or_else(|| fail("no reason kept"));
    assert_eq!(v, 1);
    assert!(why.contains("not public"), "{why}");
    assert_eq!(rig.store.with(|s| s.public_puts), puts, "nothing stored");
    assert!(
        !set_auto(&rig, &aid, true),
        "a private version is not queued"
    );
}

#[tokio::test]
async fn with_automatic_zips_on_the_newest_version_gets_one_until_turned_off() {
    let rig = Rig::new("pz3");
    let src = demo("pz3");
    rig.forge.add(9, "alice/demo", false, &src);
    archive(&rig, 9).await;
    drain(&rig).await;
    let aid = archive_id("test-forge", 9);
    // Turned on: the archived head gets one at once.
    assert!(set_auto(&rig, &aid, true), "the head's zip is queued");
    assert!(auto(&rig, &aid));
    drain(&rig).await;
    assert_eq!(versions(&rig, &aid), vec![1]);
    assert!(!set_auto(&rig, &aid, true), "the head has one already");

    // A push: its version gets one, with no request.
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    archive(&rig, 9).await;
    drain(&rig).await;
    assert_eq!(versions(&rig, &aid), vec![2, 1]);
    let z = rig
        .archiver
        .public_zips(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .into_iter()
        .next()
        .unwrap_or_else(|| fail("no zip"));
    assert_eq!(
        stored(&rig, &z.address),
        expected_zip(&src, "demo", None),
        "the new version's files"
    );

    // Two pushes before the worker publishes: they share the newest one's.
    commit_empty(&src, "three");
    archive(&rig, 9).await;
    commit_empty(&src, "four");
    archive(&rig, 9).await;
    drain(&rig).await;
    assert_eq!(versions(&rig, &aid), vec![4, 2, 1]);

    // Turned off, with one waiting: neither it nor the next is published.
    commit_empty(&src, "five");
    archive(&rig, 9).await;
    assert!(!set_auto(&rig, &aid, false));
    drain(&rig).await;
    commit_empty(&src, "six");
    archive(&rig, 9).await;
    drain(&rig).await;
    assert_eq!(versions(&rig, &aid), vec![4, 2, 1]);
}

#[tokio::test]
async fn a_version_archived_while_private_is_never_published_and_stops_automatic_zips() {
    let rig = Rig::new("pz4");
    let src = demo("pz4");
    rig.forge.add(10, "alice/demo", false, &src);
    archive(&rig, 10).await;
    drain(&rig).await;
    let aid = archive_id("test-forge", 10);
    set_auto(&rig, &aid, true);
    drain(&rig).await;
    // Made private; a secret is pushed and archived.
    rig.forge.add(10, "alice/demo", true, &src);
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    archive(&rig, 10).await;
    drain(&rig).await;
    assert_eq!(
        versions(&rig, &aid),
        vec![1],
        "nothing of the private version"
    );
    assert!(!auto(&rig, &aid), "automatic zips are off");
    // Public again: that version is still not published, by any request.
    rig.forge.add(10, "alice/demo", false, &src);
    assert!(!set_auto(&rig, &aid, true), "v2 is not queued");
    assert!(ask(&rig, &aid, 2));
    drain(&rig).await;
    assert_eq!(versions(&rig, &aid), vec![1]);
    let (v, why) = problem(&rig, &aid).unwrap_or_else(|| fail("no reason kept"));
    assert_eq!(v, 2);
    assert!(why.contains("not public"), "{why}");
    // The next version, archived while public, is.
    commit_empty(&src, "three");
    archive(&rig, 10).await;
    drain(&rig).await;
    assert_eq!(versions(&rig, &aid), vec![3, 1]);
    assert_eq!(problem(&rig, &aid), None, "cleared once one is published");
}

#[tokio::test]
async fn a_repository_made_private_while_its_zip_is_prepared_is_not_published() {
    let rig = Rig::new("pz-race");
    let src = demo("pz-race");
    rig.forge.add(12, "alice/demo", false, &src);
    archive(&rig, 12).await;
    drain(&rig).await;
    let aid = archive_id("test-forge", 12);
    let puts = rig.store.with(|s| s.public_puts);
    // Public at the first check, private at the last one before the upload.
    rig.forge.with(|f| {
        f.lookups.clear();
        f.private_at_lookup = Some((12, 2));
    });
    assert!(ask(&rig, &aid, 1));
    drain(&rig).await;
    assert!(versions(&rig, &aid).is_empty());
    assert_eq!(rig.store.with(|s| s.public_puts), puts, "nothing uploaded");
    let (_, why) = problem(&rig, &aid).unwrap_or_else(|| fail("no reason kept"));
    assert!(why.contains("stopped being public"), "{why}");
    assert_eq!(
        rig.store.unrecorded_halts.load(Ordering::SeqCst),
        0,
        "no halt"
    );
}

#[tokio::test]
async fn a_zip_holds_the_committed_bytes_with_no_export_substitution() {
    let rig = Rig::new("pz-subst");
    let src = repo_with(
        "pz-subst",
        &[
            (
                ".gitattributes",
                b"v.txt export-subst\nhidden.txt export-ignore\n".to_vec(),
            ),
            ("v.txt", b"$Format:%H%n%B$\n".to_vec()),
            ("hidden.txt", b"left out\n".to_vec()),
        ],
    );
    rig.forge.add(13, "alice/subst", false, &src);
    archive(&rig, 13).await;
    drain(&rig).await;
    let aid = archive_id("test-forge", 13);
    assert!(ask(&rig, &aid, 1));
    drain(&rig).await;
    let z = rig
        .archiver
        .public_zips(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .into_iter()
        .next()
        .unwrap_or_else(|| fail("no zip"));
    let bytes = stored(&rig, &z.address);
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("$Format:%H%n%B$"), "not expanded");
    assert!(
        !text.contains("hidden.txt"),
        "export-ignore still leaves it out"
    );
}

#[tokio::test]
async fn a_zip_over_the_size_limit_is_not_published_and_says_why() {
    // One random 48 KiB blob under 24 names: a small push, a large zip.
    let mut blob = Vec::new();
    let mut d = Digest::of(b"seed");
    while blob.len() < 48 * 1024 {
        d = Digest::of(&d.0);
        blob.extend_from_slice(&d.0);
    }
    let names: Vec<String> = (0..24).map(|n| format!("copy-{n}.bin")).collect();
    let files: Vec<(&str, Vec<u8>)> = names.iter().map(|n| (n.as_str(), blob.clone())).collect();
    let src = repo_with("pz-big", &files);
    // A segment cap of 256 KiB: the history fits, the zip does not.
    let rig = Rig::with_budget("pz-big", 1024 * 1024);
    rig.forge.add(14, "alice/big", false, &src);
    archive(&rig, 14).await;
    drain(&rig).await;
    let aid = archive_id("test-forge", 14);
    assert!(ask(&rig, &aid, 1));
    drain(&rig).await;
    assert!(versions(&rig, &aid).is_empty());
    let p = rig
        .archiver
        .public_zip_problem(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("no reason kept"));
    assert!(p.reason.contains("over"), "{}", p.reason);
    assert!(p.permanent, "asking again cannot help");
    assert_eq!(
        rig.archiver
            .public_zip_request(&aid)
            .unwrap_or_else(|e| fail(&format!("{e}"))),
        None,
        "settled, not retried"
    );
}

#[tokio::test]
async fn making_a_repository_private_turns_automatic_zips_off_without_a_push() {
    let rig = Rig::new("pz-quiet");
    let src = demo("pz-quiet");
    rig.forge.add(16, "alice/demo", false, &src);
    archive(&rig, 16).await;
    drain(&rig).await;
    let aid = archive_id("test-forge", 16);
    set_auto(&rig, &aid, true);
    drain(&rig).await;
    assert_eq!(versions(&rig, &aid), vec![1]);
    // Made private, nothing pushed: the reconciler's next look is enough.
    rig.forge.add(16, "alice/demo", true, &src);
    archive(&rig, 16).await;
    assert!(!auto(&rig, &aid), "turned off");
    // Public again and pushed to: no zip without another opt-in.
    rig.forge.add(16, "alice/demo", false, &src);
    commit_empty(&src, "two");
    archive(&rig, 16).await;
    drain(&rig).await;
    assert_eq!(versions(&rig, &aid), vec![1]);
}

#[tokio::test]
async fn automatic_zips_turned_off_while_one_is_prepared_publish_nothing() {
    let rig = Rig::new("pz-off");
    let src = demo("pz-off");
    rig.forge.add(17, "alice/demo", false, &src);
    archive(&rig, 17).await;
    drain(&rig).await;
    let aid = archive_id("test-forge", 17);
    let puts = rig.store.with(|s| s.public_puts);
    // Turned off by an admin while the worker builds the view for the zip.
    let archiver = rig.archiver.clone();
    rig.archiver.set_view_hook(Some(Arc::new(move || {
        let _ = archiver.set_public_zip_auto(&aid, false, "alice");
    })));
    assert!(set_auto(&rig, &aid, true));
    drain(&rig).await;
    rig.archiver.set_view_hook(None);
    assert!(versions(&rig, &aid).is_empty(), "nothing published");
    assert_eq!(rig.store.with(|s| s.public_puts), puts, "nothing uploaded");
    assert!(!auto(&rig, &aid));
    assert_eq!(
        rig.archiver
            .public_zip_request(&aid)
            .unwrap_or_else(|e| fail(&format!("{e}"))),
        None
    );
    assert_eq!(
        rig.store.unrecorded_halts.load(Ordering::SeqCst),
        0,
        "no halt"
    );
}

#[tokio::test]
async fn a_repository_seen_private_while_its_snapshot_is_taken_is_never_published() {
    let rig = Rig::new("pz-flip");
    let src = demo("pz-flip");
    rig.forge.add(18, "alice/demo", false, &src);
    archive(&rig, 18).await;
    drain(&rig).await;
    let aid = archive_id("test-forge", 18);
    set_auto(&rig, &aid, true);
    drain(&rig).await;
    // A push's admission sees it private while the snapshot is taken (a
    // secret pushed, then removed, and the repository public again before
    // the job's last look): every look of the job says public.
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    let archiver = rig.archiver.clone();
    let hooks = Hooks {
        after_snapshot: Some(Arc::new(move || {
            let _ = archiver.note_private(&aid);
        })),
        ..Hooks::default()
    };
    rig.archiver
        .notify_push(18)
        .unwrap_or_else(|e| fail(&format!("notify: {e}")));
    rig.archiver
        .run_until_clean(&aid, &hooks)
        .await
        .unwrap_or_else(|e| fail(&format!("archive: {e}")));
    drain(&rig).await;
    assert_eq!(versions(&rig, &aid), vec![1], "v2 is not published");
    assert!(!auto(&rig, &aid), "automatic zips stopped");
    assert!(!rig
        .archiver
        .version_public(&aid, 2)
        .unwrap_or_else(|e| fail(&format!("{e}"))));
}

#[tokio::test]
async fn a_zip_waiting_when_the_default_branch_changes_is_withdrawn() {
    let rig = Rig::new("pz-default");
    let src = demo("pz-default");
    rig.forge.add(20, "alice/demo", false, &src);
    archive(&rig, 20).await;
    drain(&rig).await;
    let aid = archive_id("test-forge", 20);
    set_auto(&rig, &aid, true);
    // The default branch becomes another one (main kept as it is) before
    // the worker uploads v1's zip of main.
    git(&src, &["branch", "release"]);
    git(&src, &["checkout", "-q", "release"]);
    commit_empty(&src, "release only");
    rig.forge.with(|f| {
        if let Some((info, _)) = f.repos.get_mut(&20) {
            info.default_branch = "release".to_string();
        }
    });
    let puts = rig.store.with(|s| s.public_puts);
    drain(&rig).await;
    assert!(versions(&rig, &aid).is_empty());
    assert_eq!(rig.store.with(|s| s.public_puts), puts, "nothing uploaded");
    let (_, why) = problem(&rig, &aid).unwrap_or_else(|| fail("no reason kept"));
    assert!(why.contains("default branch is now"), "{why}");
    assert!(auto(&rig, &aid), "still public: automatic zips stay on");
}

#[tokio::test]
async fn an_obsolete_request_the_wallet_cannot_pay_for_is_settled_not_stuck() {
    let rig = Rig::new("pz-stuck");
    let src = demo("pz-stuck");
    rig.forge.add(21, "alice/demo", false, &src);
    archive(&rig, 21).await;
    drain(&rig).await;
    let aid = archive_id("test-forge", 21);
    // v1 asked for while the wallet can pay nothing, then the branch moves on.
    rig.store.with(|s| s.sponsor = Some(Balances::default()));
    assert!(ask(&rig, &aid, 1));
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    drain(&rig).await;
    assert_eq!(
        rig.archiver
            .public_zip_request(&aid)
            .unwrap_or_else(|e| fail(&format!("{e}"))),
        None,
        "settled before any funds were needed"
    );
    // Funded again, v2 archived and asked for: published.
    rig.store.with(|s| s.sponsor = None);
    archive(&rig, 21).await;
    assert!(ask(&rig, &aid, 2));
    drain(&rig).await;
    assert_eq!(versions(&rig, &aid), vec![2]);
}

#[tokio::test]
async fn a_failing_zip_is_still_reported_after_a_restart() {
    let rig = Rig::new("pz-restart");
    let src = demo("pz-restart");
    rig.forge.add(22, "alice/demo", false, &src);
    archive(&rig, 22).await;
    drain(&rig).await;
    let aid = archive_id("test-forge", 22);
    rig.store.with(|s| s.sponsor = Some(Balances::default()));
    assert!(ask(&rig, &aid, 1));
    let _ = rig.archiver.process_public_zips().await;
    assert_eq!(rig.archiver.public_zip_failures().len(), 1);
    let (state, store, forge) = (rig.state_dir.clone(), rig.store.clone(), rig.forge.clone());
    drop(rig);
    let again = Rig::at(state, store, forge);
    let failing = again.archiver.public_zip_failures();
    assert_eq!(failing.len(), 1, "kept across the restart: {failing:?}");
}

/// An archiver a hook reaches once the rig exists.
type ArchiverSlot = Arc<Mutex<Option<(Archiver<FakeStore, FakeForge>, Digest)>>>;

/// The zip payments recorded for `aid`'s owner: (status, storage paid).
async fn zip_payments(rig: &Rig) -> Vec<(String, u128)> {
    rig.archiver
        .account_view("alice", 50)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .payments
        .iter()
        .filter(|p| p.what == PUBLIC_ZIP)
        .map(|p| (p.status.clone(), p.storage_atto))
        .collect()
}

/// A rig with a public repository archived, auto on, and `hook` run at the
/// zip's anonymous looks (the first before any funds are reserved, the
/// second the last word inside the paid write).
async fn final_gate(label: &str, id: u64, hook: HeadHook) -> (Rig, Digest) {
    let rig = Rig::new(label);
    let src = demo(label);
    rig.forge.add(id, "alice/demo", false, &src);
    archive(&rig, id).await;
    drain(&rig).await;
    let aid = archive_id("test-forge", id);
    rig.forge.with(|f| {
        f.head_looks = 0;
        f.on_head_look = Some(hook);
    });
    set_auto(&rig, &aid, true);
    (rig, aid)
}

#[tokio::test]
async fn the_last_word_inside_the_paid_write_withdraws_a_repository_gone_private() {
    let (rig, aid) = final_gate(
        "pz-gate-private",
        23,
        Arc::new(|n, repo: &mut RepoInfo| {
            if n == 2 {
                repo.private = true;
            }
            Ok(())
        }),
    )
    .await;
    let puts = rig.store.with(|s| s.public_puts);
    drain(&rig).await;
    assert!(versions(&rig, &aid).is_empty());
    assert_eq!(rig.store.with(|s| s.public_puts), puts, "nothing uploaded");
    assert_eq!(zip_payments(&rig).await, vec![("withdrawn".to_string(), 0)]);
    assert_eq!(
        rig.store.unrecorded_halts.load(Ordering::SeqCst),
        0,
        "no halt"
    );
    assert!(!auto(&rig, &aid), "seen private: automatic zips stop");
}

#[tokio::test]
async fn the_last_word_inside_the_paid_write_withdraws_an_automatic_zip_turned_off() {
    let rig_cell: ArchiverSlot = Arc::new(Mutex::new(None));
    let cell = Arc::clone(&rig_cell);
    // Whether the zip still showed as under way once its row was settled.
    let shown = Arc::new(Mutex::new(false));
    let shown_c = Arc::clone(&shown);
    let (rig, aid) = final_gate(
        "pz-gate-off",
        24,
        Arc::new(move |n, _repo: &mut RepoInfo| {
            if n == 2 {
                if let Ok(g) = cell.lock() {
                    if let Some((archiver, aid)) = g.as_ref() {
                        let _ = archiver.set_public_zip_auto(aid, false, "alice");
                        let waiting = archiver.public_zip_request(aid).ok().flatten().is_some();
                        if let Ok(mut s) = shown_c.lock() {
                            *s = waiting;
                        }
                    }
                }
            }
            Ok(())
        }),
    )
    .await;
    if let Ok(mut g) = rig_cell.lock() {
        *g = Some((rig.archiver.clone(), aid));
    }
    let puts = rig.store.with(|s| s.public_puts);
    drain(&rig).await;
    assert!(versions(&rig, &aid).is_empty());
    assert_eq!(rig.store.with(|s| s.public_puts), puts, "nothing uploaded");
    assert_eq!(zip_payments(&rig).await, vec![("withdrawn".to_string(), 0)]);
    assert_eq!(
        rig.store.unrecorded_halts.load(Ordering::SeqCst),
        0,
        "no halt"
    );
    assert!(
        shown.lock().map(|s| *s).unwrap_or(false),
        "still shown as under way once its row was settled"
    );
    assert_eq!(
        rig.archiver
            .public_zip_request(&aid)
            .unwrap_or_else(|e| fail(&format!("{e}"))),
        None,
        "and no longer once it ended"
    );
}

#[tokio::test]
async fn a_forge_failing_at_the_last_word_costs_nothing_and_is_retried() {
    let (rig, aid) = final_gate(
        "pz-gate-error",
        25,
        Arc::new(|n, _repo: &mut RepoInfo| {
            if n == 2 {
                return Err(ForgeError::Other("down for a moment".to_string()));
            }
            Ok(())
        }),
    )
    .await;
    let puts = rig.store.with(|s| s.public_puts);
    let report = rig
        .archiver
        .process_public_zips()
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(report.failed, 1, "{report:?}");
    assert_eq!(rig.store.with(|s| s.public_puts), puts, "nothing uploaded");
    assert_eq!(zip_payments(&rig).await, vec![("failed".to_string(), 0)]);
    assert_eq!(
        rig.store.unrecorded_halts.load(Ordering::SeqCst),
        0,
        "no halt"
    );
    assert!(
        rig.archiver
            .public_zip_request(&aid)
            .unwrap_or_else(|e| fail(&format!("{e}")))
            .is_some(),
        "still waiting, to be tried again"
    );
    // The forge back: the retry publishes it.
    rig.forge.with(|f| f.on_head_look = None);
    rig.archiver
        .redrive_outbox()
        .unwrap_or_else(|e| fail(&format!("{e}")));
    drain(&rig).await;
    assert_eq!(versions(&rig, &aid), vec![1]);
}

#[tokio::test]
async fn a_failing_request_stays_reported_when_an_automatic_one_is_cancelled() {
    let rig = Rig::new("pz-two");
    let src = demo("pz-two");
    rig.forge.add(26, "alice/demo", false, &src);
    archive(&rig, 26).await;
    drain(&rig).await;
    let aid = archive_id("test-forge", 26);
    // A request asked for fails (the wallet can pay nothing) and waits.
    rig.store.with(|s| s.sponsor = Some(Balances::default()));
    assert!(ask(&rig, &aid, 1));
    // Failed a few times: its next try is many seconds away.
    for _ in 0..5 {
        rig.archiver
            .redrive_outbox()
            .unwrap_or_else(|e| fail(&format!("{e}")));
        let _ = rig.archiver.process_public_zips().await;
    }
    assert_eq!(rig.archiver.public_zip_failures().len(), 1);
    // An automatic one, turned off while it is checked (the request asked
    // for waits out its backoff meanwhile).
    let archiver = rig.archiver.clone();
    rig.forge.with(|f| {
        f.head_looks = 0;
        f.on_head_look = Some(Arc::new(move |_, _repo: &mut RepoInfo| {
            let _ = archiver.set_public_zip_auto(&aid, false, "alice");
            Ok(())
        }));
    });
    set_auto(&rig, &aid, true);
    let report = rig
        .archiver
        .process_public_zips()
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    rig.forge.with(|f| f.on_head_look = None);
    assert_eq!(
        (report.done, report.failed),
        (1, 0),
        "the automatic one, settled: {report:?}"
    );
    assert_eq!(
        rig.archiver.public_zip_failures().len(),
        1,
        "the request asked for still fails, and is still reported"
    );
}

#[tokio::test]
async fn an_automatic_zip_turned_off_then_failing_leaves_health_clear() {
    let rig = Rig::new("pz-health");
    let src = demo("pz-health");
    rig.forge.add(19, "alice/demo", false, &src);
    archive(&rig, 19).await;
    drain(&rig).await;
    let aid = archive_id("test-forge", 19);
    // Turned off while prepared, and then the wallet cannot pay.
    let archiver = rig.archiver.clone();
    rig.archiver.set_view_hook(Some(Arc::new(move || {
        let _ = archiver.set_public_zip_auto(&aid, false, "alice");
    })));
    rig.store.with(|s| s.sponsor = Some(Balances::default()));
    set_auto(&rig, &aid, true);
    let _ = rig.archiver.process_public_zips().await;
    rig.archiver.set_view_hook(None);
    rig.store.with(|s| s.sponsor = None);
    assert!(versions(&rig, &aid).is_empty());
    assert!(
        rig.archiver.public_zip_failures().is_empty(),
        "nothing waits: nothing to report"
    );
}

#[test]
fn a_row_given_a_newer_version_while_one_is_published_stays_waiting() {
    let dir = fresh_dir("pz-row").join("db");
    fs::create_dir_all(&dir).unwrap_or_else(|e| fail(&format!("{e}")));
    let db = Db::open(&dir.join("archive.db")).unwrap_or_else(|e| fail(&format!("{e}")));
    let aid = "ab".repeat(32);
    let v1 = r#"{"version":1}"#;
    db.enqueue_replacing(&aid, PUBLIC_ZIP_AUTO_OUTBOX, v1)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let rows = db
        .pending_outbox(false, u64::MAX)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let [row] = rows.as_slice() else {
        fail(&format!("one row: {rows:?}"))
    };
    // A push archives v2 while v1's zip is built: the waiting row now asks
    // for v2. v1's result must not settle it.
    db.enqueue_replacing(&aid, PUBLIC_ZIP_AUTO_OUTBOX, r#"{"version":2}"#)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    db.outbox_result(row.id, &row.payload, None, 1)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let left = db
        .pending_of(&aid, &[PUBLIC_ZIP_AUTO_OUTBOX])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(left.map(|(p, _)| p), Some(r#"{"version":2}"#.to_string()));
    // Turning the switch on queues the head it read: never in place of a
    // newer version queued meanwhile.
    db.enqueue_replacing(&aid, PUBLIC_ZIP_AUTO_OUTBOX, v1)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let left = db
        .pending_of(&aid, &[PUBLIC_ZIP_AUTO_OUTBOX])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(left.map(|(p, _)| p), Some(r#"{"version":2}"#.to_string()));
}

#[test]
fn a_zip_error_shown_to_readers_names_no_local_path() {
    for local in [
        "cannot write /Users/alice/forge/archiver/views/x.git/pending",
        "io error at /Users/Alice Smith/Company Secrets/forge/views: full",
        "see ~/logs/a.log",
        "(\"/var/tmp/y\") failed",
    ] {
        let shown = reader_error(local);
        assert!(
            shown.starts_with("preparing it failed"),
            "{local} -> {shown}"
        );
    }
    for kept in [
        "the forge could not say whether it is public: http://127.0.0.1:3300/api/v1 returned 502",
        "the archiver pays nothing now (spending is halted, or a spend limit is reached: ./run.sh status says why)",
        "alice's sponsored budget has no room for it: archiving waits until an admin raises the budget",
    ] {
        assert_eq!(reader_error(kept), kept);
    }
}

#[test]
fn a_zip_is_named_after_its_repository() {
    assert_eq!(zip_name("alice/demo"), "demo");
    assert_eq!(zip_name("alice/my-repo_2.0"), "my-repo_2.0");
    for odd in ["alice/.hidden", "alice/", "alice/a b", "alice/caf\u{e9}"] {
        assert_eq!(zip_name(odd), "repository", "{odd}");
    }
}
