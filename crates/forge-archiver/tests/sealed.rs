//! Sealed archives (every archive, with `seal_all`): stored only encrypted,
//! following any visibility change, and recoverable from the store alone with
//! the recovery card and the operator's recovery root.

mod common;

use common::{fail, Rig};
use forge_archive::fixtures::{build_demo, DemoStage};
use forge_archive::git::Git;
use forge_archive::scratch::fresh_dir;
use forge_archiver::forge_api::ReleaseAsset;
use std::collections::HashSet;

use forge_archiver::recovery::{
    recover_repository, recover_sealed, recover_sealed_picked, RecoverError,
};
use forge_archiver::{ArchiverConfig, Hooks, JobError, ARTIFACTS_PER_PASS, MAX_ARTIFACT_BYTES};
use forge_core::archive_id::archive_id;
use forge_core::digest::Digest;
use forge_core::private::RecoveryRoot;

fn demo(label: &str) -> std::path::PathBuf {
    let dir = fresh_dir(label).join("src");
    build_demo(&dir, DemoStage::One).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    dir
}

fn sealed_rig(label: &str, root: &RecoveryRoot) -> Rig {
    let mut cfg = ArchiverConfig::new(fresh_dir(label).join("state"));
    cfg.recovery_root = Some(root.clone());
    Rig::with_config(
        cfg,
        common::FakeStore::default(),
        common::FakeForge::default(),
    )
}

async fn archive(rig: &Rig, repo_id: u64) -> Result<Vec<u64>, JobError> {
    let aid = rig
        .archiver
        .notify_push(repo_id)
        .unwrap_or_else(|e| fail(&format!("notify: {e}")));
    let v = rig
        .archiver
        .run_until_clean(&aid, &Hooks::default())
        .await?;
    rig.archiver
        .process_outbox()
        .await
        .unwrap_or_else(|e| fail(&format!("outbox: {e}")));
    Ok(v)
}

fn refs(dir: &std::path::Path) -> Vec<(String, String)> {
    Git::new(dir)
        .refs()
        .unwrap_or_default()
        .into_iter()
        // The archive also keeps history the source rewound (retained tips).
        .filter(|(n, _)| !n.starts_with("refs/archive/") && !n.starts_with("refs/retained/"))
        .collect()
}

/// A public repository's archive is sealed (nothing in clear),
/// keeps archiving across public -> private -> public, and the card plus the
/// root rebuild it from the store alone; another root, or the public path
/// without a root, cannot.
#[tokio::test]
async fn a_public_repository_is_stored_sealed_and_recovers_with_the_root() {
    let root = RecoveryRoot::generate();
    let rig = sealed_rig("sealed1", &root);
    let src = demo("sealed1");
    rig.forge.add(41, "alice/demo", false, &src);
    let v = archive(&rig, 41)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(v, vec![1]);
    assert_eq!(
        rig.store.with(|s| s.public_puts),
        1,
        "only the sealed record goes public"
    );
    // Visibility flips never freeze a sealed archive.
    for (private, stage) in [(true, DemoStage::Two), (false, DemoStage::One)] {
        rig.forge.with(|f| {
            if let Some((info, _)) = f.repos.get_mut(&41) {
                info.private = private;
            }
        });
        build_demo(&src, stage).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
        archive(&rig, 41)
            .await
            .unwrap_or_else(|e| fail(&format!("after flip to private={private}: {e}")));
    }
    let aid = archive_id("test-forge", 41);
    let head = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .head_version;
    assert!(head >= 2, "archived after both flips (v{head})");
    let card = rig
        .archiver
        .recovery_card(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("no recovery card"));
    assert!(card.sealed);
    // No archiver state at all: the store, the card and the root.
    let dest = fresh_dir("sealed1-recovered").join("repo.git");
    let report = recover_sealed(&rig.store, &card, &root, Some(&dest), Some(head), None)
        .await
        .unwrap_or_else(|e| fail(&format!("recover: {e}")));
    assert_eq!(report.version, head);
    assert_eq!(refs(&dest), refs(&src));
    let wrong = recover_sealed(
        &rig.store,
        &card,
        &RecoveryRoot::generate(),
        Some(&fresh_dir("sealed1-wrong").join("r.git")),
        None,
        None,
    )
    .await;
    assert!(matches!(wrong, Err(RecoverError::Verify(_))), "{wrong:?}");
    let public_path = recover_repository(
        &rig.store,
        &card,
        &fresh_dir("sealed1-public").join("r.git"),
        None,
    )
    .await;
    assert!(public_path.is_err(), "a sealed record is not a manifest");
}

/// One archive's record never opens another's (the record is
/// bound to its archive id), even under the same root.
#[tokio::test]
async fn records_are_bound_to_their_archive() {
    let root = RecoveryRoot::generate();
    let rig = sealed_rig("sealed2", &root);
    for (id, name) in [(51, "alice/one"), (52, "alice/two")] {
        rig.forge
            .add(id, name, true, &demo(&format!("sealed2-{id}")));
        archive(&rig, id)
            .await
            .unwrap_or_else(|e| fail(&format!("{e}")));
    }
    let card = |id| {
        rig.archiver
            .recovery_card(&archive_id("test-forge", id))
            .ok()
            .flatten()
            .unwrap_or_else(|| fail("no card"))
    };
    let (one, two) = (card(51), card(52));
    // Card of one, Pointer of the other: the record does not open.
    let mut swapped = one.clone();
    swapped.pointer_address = two.pointer_address;
    let r = recover_sealed(
        &rig.store,
        &swapped,
        &root,
        Some(&fresh_dir("sealed2-swap").join("r.git")),
        None,
        None,
    )
    .await;
    assert!(matches!(r, Err(RecoverError::Verify(_))), "{r:?}");
    let ok = recover_sealed(
        &rig.store,
        &two,
        &root,
        Some(&fresh_dir("sealed2-ok").join("r.git")),
        None,
        None,
    )
    .await;
    assert!(ok.is_ok(), "{ok:?}");
}

/// Without a recovery root a sealed archive publishes no Pointer
/// (nothing would open it), and a legacy plaintext archive still freezes when
/// its repository turns private.
#[tokio::test]
async fn without_a_root_no_pointer_and_plaintext_archives_still_freeze() {
    let cfg = ArchiverConfig::new(fresh_dir("sealed3").join("state"));
    let rig = Rig::with_config(
        cfg,
        common::FakeStore::default(),
        common::FakeForge::default(),
    );
    rig.forge.add(61, "alice/demo", false, &demo("sealed3"));
    archive(&rig, 61)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(rig.store.with(|s| s.pointer_writes.is_empty()));
    let plain = Rig::plaintext("sealed3-plain");
    let src = demo("sealed3-plain");
    plain.forge.add(62, "alice/demo", false, &src);
    archive(&plain, 62)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    plain.forge.with(|f| {
        if let Some((info, _)) = f.repos.get_mut(&62) {
            info.private = true;
        }
    });
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    let r = archive(&plain, 62).await;
    assert!(matches!(r, Err(JobError::Frozen(_))), "{r:?}");
}

fn asset(uuid: &str, name: &str, size: usize) -> ReleaseAsset {
    ReleaseAsset {
        release_id: 1,
        tag: "v1.0".to_string(),
        release_name: "First".to_string(),
        asset_id: 1,
        uuid: uuid.to_string(),
        name: name.to_string(),
        size: size as u64,
        draft: false,
    }
}

/// Release attachments are stored sealed (once), listed in the
/// recovery record, kept after the forge deletes them, and recovered byte for
/// byte; a non-canonical UUID is never fetched.
#[tokio::test]
async fn release_attachments_are_stored_sealed_and_recovered() {
    let root = RecoveryRoot::generate();
    let rig = sealed_rig("sealed4", &root);
    rig.forge.add(71, "alice/rel", false, &demo("sealed4"));
    archive(&rig, 71)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let aid = archive_id("test-forge", 71);
    let bytes: Vec<u8> = (0..5000u32).map(|i| (i * 7 % 251) as u8).collect();
    let good = "0f8fad5b-d9cb-469f-a165-70867728950e";
    rig.forge.with(|f| {
        f.assets.insert(
            71,
            vec![
                (asset(good, "tool.tar.gz", bytes.len()), bytes.clone()),
                (asset("../../etc/passwd", "evil", 3), b"bad".to_vec()),
            ],
        );
    });
    let stored = rig
        .archiver
        .sync_artifacts(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("sync: {e}")));
    assert_eq!(stored, 1);
    assert_eq!(
        rig.forge.with(|f| f.downloads),
        1,
        "the bad uuid is never fetched"
    );
    // Nothing in clear: the plaintext appears in no stored blob.
    let leaked = rig.store.with(|s| {
        s.private
            .values()
            .chain(s.public.values())
            .any(|b| b.windows(64).any(|w| Some(w) == bytes.get(..64)))
    });
    assert!(!leaked, "attachment bytes stored in clear");
    // Immutable: a second pass fetches nothing; deleting it keeps it.
    rig.forge.with(|f| f.assets.clear());
    assert_eq!(
        rig.archiver
            .sync_artifacts(&aid)
            .await
            .unwrap_or_else(|e| fail(&format!("{e}"))),
        0
    );
    assert_eq!(rig.forge.with(|f| f.downloads), 1);
    let card = rig
        .archiver
        .recovery_card(&aid)
        .ok()
        .flatten()
        .unwrap_or_else(|| fail("no card"));
    let dir = fresh_dir("sealed4-out");
    let report = recover_sealed(
        &rig.store,
        &card,
        &root,
        Some(&dir.join("r.git")),
        None,
        Some(&dir.join("artifacts")),
    )
    .await
    .unwrap_or_else(|e| fail(&format!("recover: {e}")));
    assert_eq!(report.artifacts, 1);
    let back =
        std::fs::read(dir.join("artifacts").join(good)).unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(Digest::of(&back), Digest::of(&bytes));
}

/// An attachment stored while its recovery record could not be
/// published (the Pointer write failed) is listed by the next record: the
/// reconciler republishes records that lag their stored attachments.
/// Whether an attachment's release is a draft is kept with it
/// and follows the forge: stored as a draft, published later (no longer a
/// draft), made a draft again; one the forge no longer lists keeps what was
/// last known. The archive's listing hides drafts from readers who cannot
/// write (archiver_http `storage`).
#[tokio::test]
async fn an_attachments_draft_status_follows_the_forge() {
    let root = RecoveryRoot::generate();
    let rig = sealed_rig("sealed4b", &root);
    rig.forge.add(72, "alice/drafts", false, &demo("sealed4b"));
    archive(&rig, 72)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let aid = archive_id("test-forge", 72);
    let uuid = "1b4e28ba-2fa1-11d2-883f-0016d3cca427";
    let set = |draft: bool| {
        rig.forge.with(|f| {
            f.assets.insert(
                72,
                vec![(
                    ReleaseAsset {
                        draft,
                        ..asset(uuid, "embargoed-fix.patch", 4)
                    },
                    b"diff".to_vec(),
                )],
            );
        });
    };
    let drafts = || {
        rig.archiver
            .artifacts(&aid)
            .unwrap_or_else(|e| fail(&format!("{e}")))
            .iter()
            .map(|a| a.draft)
            .collect::<Vec<_>>()
    };
    let sync = || async {
        rig.archiver
            .sync_artifacts(&aid)
            .await
            .unwrap_or_else(|e| fail(&format!("sync: {e}")))
    };
    set(true);
    assert_eq!(sync().await, 1);
    assert_eq!(drafts(), vec![true], "stored as a draft");
    set(false);
    assert_eq!(sync().await, 0, "published: nothing stored again");
    assert_eq!(drafts(), vec![false], "published: no longer a draft");
    set(true);
    sync().await;
    assert_eq!(drafts(), vec![true], "a draft again");
    rig.forge.with(|f| f.assets.clear());
    sync().await;
    assert_eq!(drafts(), vec![true], "deleted: the last known status stays");
    assert_eq!(rig.forge.with(|f| f.downloads), 1, "downloaded once");
}

#[tokio::test]
async fn every_paid_step_is_recorded_before_the_next_one_pays() {
    let root = RecoveryRoot::generate();
    let rig = sealed_rig("sealed-recorded", &root);
    rig.forge
        .add(82, "alice/rec", true, &demo("sealed-recorded"));
    archive(&rig, 82)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let aid = archive_id("test-forge", 82);
    let bytes = b"release bytes".to_vec();
    rig.forge.with(|f| {
        f.assets.insert(
            82,
            vec![(
                asset("2c5e28ba-2fa1-11d2-883f-0016d3cca427", "a.bin", bytes.len()),
                bytes.clone(),
            )],
        );
    });
    assert_eq!(
        rig.archiver
            .sync_artifacts(&aid)
            .await
            .unwrap_or_else(|e| fail(&format!("sync: {e}"))),
        1
    );
    let count = |c: &std::sync::atomic::AtomicUsize| c.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        rig.store.with(|s| s.private_puts + s.public_puts) >= 4,
        "segment, manifest, record, attachment"
    );
    assert_eq!(count(&rig.store.unrecorded), 0, "every paid write recorded");
    assert_eq!(count(&rig.store.unrecorded_halts), 0);
    assert_eq!(
        count(&rig.store.most_unrecorded),
        2,
        "at most a recovery record and its Pointer wait for one record"
    );
    // The Pointer fails after its recovery record was paid: the step ends
    // unrecorded, and the store is told (a guarded one stops paying).
    rig.store
        .fail_pointers
        .store(1, std::sync::atomic::Ordering::SeqCst);
    rig.forge.with(|f| {
        f.assets.insert(
            82,
            vec![
                (
                    asset("2c5e28ba-2fa1-11d2-883f-0016d3cca427", "a.bin", bytes.len()),
                    bytes.clone(),
                ),
                (
                    asset("3d6e28ba-2fa1-11d2-883f-0016d3cca427", "b.bin", bytes.len()),
                    bytes.clone(),
                ),
            ],
        );
    });
    assert!(rig.archiver.sync_artifacts(&aid).await.is_err());
    assert_eq!(count(&rig.store.unrecorded_halts), 1, "the store was told");
}

#[tokio::test]
async fn a_pointer_that_landed_unsaved_is_not_paid_for_again() {
    let root = RecoveryRoot::generate();
    let rig = sealed_rig("sealed-landed", &root);
    rig.forge
        .add(83, "alice/landed", true, &demo("sealed-landed"));
    // The Pointer lands (paid), its answer is lost: the archiver has no
    // address for it.
    rig.store
        .lose_pointer_answers
        .store(1, std::sync::atomic::Ordering::SeqCst);
    archive(&rig, 83)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(rig.store.with(|s| s.pointer_writes.len()), 1, "it landed");
    let aid = archive_id("test-forge", 83);
    assert!(
        rig.archiver.recovery_card(&aid).ok().flatten().is_none(),
        "not saved"
    );
    // The retry finds it at this version, saves it, and pays for nothing.
    let paid_before = rig.store.with(|s| s.public_puts + s.private_puts);
    rig.archiver.redrive_outbox().ok();
    rig.archiver
        .process_outbox()
        .await
        .unwrap_or_else(|e| fail(&format!("outbox: {e}")));
    assert_eq!(
        rig.store.with(|s| s.pointer_writes.len()),
        1,
        "the Pointer was not written again"
    );
    assert_eq!(
        rig.store.with(|s| s.public_puts + s.private_puts),
        paid_before,
        "no record was stored again"
    );
    assert!(
        rig.archiver.recovery_card(&aid).ok().flatten().is_some(),
        "saved now"
    );
}

#[tokio::test]
async fn a_record_that_failed_to_publish_is_published_again() {
    let root = RecoveryRoot::generate();
    let rig = sealed_rig("sealed5", &root);
    rig.forge.add(81, "alice/rel", true, &demo("sealed5"));
    archive(&rig, 81)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let aid = archive_id("test-forge", 81);
    let bytes = b"release bytes".to_vec();
    let uuid = "1b4e28ba-2fa1-11d2-883f-0016d3cca427";
    rig.forge.with(|f| {
        f.assets
            .insert(81, vec![(asset(uuid, "a.bin", bytes.len()), bytes.clone())]);
    });
    rig.store
        .fail_pointers
        .store(1, std::sync::atomic::Ordering::SeqCst);
    assert!(
        rig.archiver.sync_artifacts(&aid).await.is_err(),
        "the Pointer write failed"
    );
    assert_eq!(
        rig.archiver
            .artifacts(&aid)
            .map(|a| a.len())
            .unwrap_or_default(),
        1,
        "stored anyway"
    );
    // The repository is deleted meanwhile: the record is still republished.
    rig.forge.with(|f| f.repos.remove(&81));
    assert_eq!(rig.archiver.refresh_records().await, 1);
    assert_eq!(
        rig.archiver.refresh_records().await,
        0,
        "nothing left to publish"
    );
    let card = rig
        .archiver
        .recovery_card(&aid)
        .ok()
        .flatten()
        .unwrap_or_else(|| fail("no card"));
    let dir = fresh_dir("sealed5-out");
    let report = recover_sealed(&rig.store, &card, &root, None, None, Some(&dir.join("a")))
        .await
        .unwrap_or_else(|e| fail(&format!("recover: {e}")));
    assert_eq!(report.artifacts, 1);
    // The index alone (none picked): every attachment listed, none fetched,
    // so a restore downloads only what it is missing.
    let none = HashSet::new();
    let index_only = dir.join("index-only");
    let picked = recover_sealed_picked(
        &rig.store,
        &card,
        &root,
        None,
        None,
        Some(&index_only),
        Some(&none),
    )
    .await
    .unwrap_or_else(|e| fail(&format!("recover: {e}")));
    assert_eq!(picked.artifacts, 0, "nothing downloaded");
    let index = std::fs::read_to_string(index_only.join("index.json"))
        .unwrap_or_else(|e| fail(&format!("index: {e}")));
    let listed: Vec<serde_json::Value> =
        serde_json::from_str(&index).unwrap_or_else(|e| fail(&format!("index: {e}")));
    assert_eq!(listed.len(), 1, "the index lists the attachment");
    let uuid = listed
        .first()
        .and_then(|a| a.get("uuid"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| fail("no uuid"))
        .to_string();
    assert!(!index_only.join(&uuid).exists());
    let one: HashSet<String> = [uuid.clone()].into_iter().collect();
    let only_one = dir.join("one");
    let picked = recover_sealed_picked(
        &rig.store,
        &card,
        &root,
        None,
        None,
        Some(&only_one),
        Some(&one),
    )
    .await
    .unwrap_or_else(|e| fail(&format!("recover: {e}")));
    assert_eq!(picked.artifacts, 1);
    assert!(only_one.join(&uuid).exists());
}

/// A release attachment, which no push admission reserved for,
/// is paid only from what is free: with the owner's sponsored budget used up
/// it waits (nothing is stored or charged), and it is stored once there is
/// room again.
#[tokio::test]
async fn an_attachment_waits_when_the_budget_has_no_room() {
    let root = RecoveryRoot::generate();
    let rig = sealed_rig("sealed6", &root);
    rig.store.with(|s| s.price_per_byte = 1000);
    rig.forge.add(91, "alice/rel", false, &demo("sealed6"));
    archive(&rig, 91)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let aid = archive_id("test-forge", 91);
    let spent = rig
        .archiver
        .account_view("alice", 10)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .sponsored
        .storage_atto;
    assert!(spent > 0);
    rig.archiver
        .set_budget("alice", Some(spent))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let bytes = vec![7u8; 4096];
    rig.forge.with(|f| {
        f.assets.insert(
            91,
            vec![(
                asset(
                    "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
                    "big.bin",
                    bytes.len(),
                ),
                bytes.clone(),
            )],
        );
    });
    let r = rig.archiver.sync_artifacts(&aid).await;
    assert!(
        r.is_err_and(|e| e.to_string().contains("budget")),
        "waits for room"
    );
    assert_eq!(
        rig.archiver
            .artifacts(&aid)
            .map(|a| a.len())
            .unwrap_or_default(),
        0
    );
    rig.archiver
        .set_budget("alice", None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        rig.archiver
            .sync_artifacts(&aid)
            .await
            .unwrap_or_else(|e| fail(&format!("{e}"))),
        1
    );
}

/// Attachments over the size limit are never stored, never keep
/// newer ones waiting (they used to fill every pass's slots), and are
/// reported until nothing stands in the way; an error is reported too.
#[tokio::test]
async fn attachments_that_cannot_be_stored_are_reported_and_skip_no_others() {
    let root = RecoveryRoot::generate();
    let rig = sealed_rig("sealed7", &root);
    rig.forge.add(92, "alice/big", false, &demo("sealed7"));
    archive(&rig, 92)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let aid = archive_id("test-forge", 92);
    let huge = usize::try_from(MAX_ARTIFACT_BYTES + 1).unwrap_or(usize::MAX);
    let small = vec![3u8; 1000];
    rig.forge.with(|f| {
        let mut list: Vec<(ReleaseAsset, Vec<u8>)> = (0..ARTIFACTS_PER_PASS)
            .map(|k| {
                (
                    asset(
                        &format!("6ba7b810-9dad-11d1-80b4-00c04fd430{k:02}"),
                        "huge.bin",
                        huge,
                    ),
                    Vec::new(),
                )
            })
            .collect();
        list.push((
            asset(
                "6ba7b810-9dad-11d1-80b4-00c04fd43099",
                "small.bin",
                small.len(),
            ),
            small.clone(),
        ));
        f.assets.insert(92, list);
    });
    let stored = rig
        .archiver
        .sync_artifacts(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(stored, 1, "the small one is stored past the huge ones");
    let problems = rig.archiver.attachment_problems();
    assert!(
        problems
            .iter()
            .any(|(a, _, why)| *a == aid.to_hex() && why.contains("over")),
        "{problems:?}"
    );
    // Once the huge ones are gone from the forge, nothing stands in the way.
    rig.forge.with(|f| {
        if let Some(list) = f.assets.get_mut(&92) {
            list.retain(|(a, _)| a.name != "huge.bin");
        }
    });
    rig.archiver
        .sync_artifacts(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(rig.archiver.attachment_problems().is_empty());
    // A download that fails is skipped and reported; the one after it is
    // stored all the same.
    rig.forge.with(|f| {
        if let Some(list) = f.assets.get_mut(&92) {
            list.push((
                asset("6ba7b810-9dad-11d1-80b4-00c04fd43098", "short.bin", 50),
                vec![1u8; 10],
            ));
            list.push((
                asset("6ba7b810-9dad-11d1-80b4-00c04fd43097", "after.bin", 20),
                vec![2u8; 20],
            ));
        }
    });
    let stored = rig
        .archiver
        .sync_artifacts(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(stored, 1, "the one after the failing one");
    let problems = rig.archiver.attachment_problems();
    assert!(
        problems
            .iter()
            .any(|(_, _, why)| why.contains("could not be downloaded")),
        "{problems:?}"
    );
    // The failing one waits an hour: the next pass downloads nothing, and
    // still reports it.
    let downloads = rig.forge.with(|f| f.downloads);
    rig.archiver
        .sync_artifacts(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        rig.forge.with(|f| f.downloads),
        downloads,
        "not tried again"
    );
    assert_eq!(rig.archiver.attachment_problems().len(), 1);
}
