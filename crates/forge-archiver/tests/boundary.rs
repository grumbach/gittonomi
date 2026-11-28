//! Storage boundary (unit layer, fakes): repository history lives on the store
//! (Autonomi in acceptance); SQLite keeps only metadata; local copies are
//! disposable caches with no fallback role.

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use common::{fail, Rig};
use forge_archive::fixtures::{build_demo, build_secret, DemoStage};
use forge_archive::git::Git;
use forge_archive::scratch::fresh_dir;
use forge_archiver::{ArchiverError, Hooks, JobError};
use forge_core::archive_id::archive_id;
use forge_core::digest::Digest;
use rusqlite::Connection;

const DISPOSABLE: [&str; 6] = [
    "manifest-cache",
    "cache",
    "views",
    "mirrors",
    "evicted",
    "quarantine",
];

async fn archive(rig: &Rig, repo_id: u64) -> Vec<u64> {
    let aid = rig
        .archiver
        .notify_push(repo_id)
        .unwrap_or_else(|e| fail(&format!("notify: {e}")));
    rig.archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("archive: {e}")))
}

/// Stop the archiver, move every disposable local copy out of its state
/// directory (nothing is deleted) and start it again on the same DB and store.
fn restart_without_local_copies(rig: Rig, label: &str) -> Rig {
    let Rig {
        state_dir,
        store,
        forge,
        archiver,
        plaintext,
        ..
    } = rig;
    drop(archiver);
    let aside = fresh_dir(label).join("moved-aside");
    std::fs::create_dir_all(&aside).unwrap_or_else(|e| fail(&format!("{e}")));
    for d in DISPOSABLE {
        let p = state_dir.join(d);
        if p.exists() {
            std::fs::rename(&p, aside.join(d)).unwrap_or_else(|e| fail(&format!("{e}")));
        }
    }
    Rig::at_mode(state_dir, store, forge, plaintext)
}

/// Every text/blob cell of every table in archive.db.
fn db_cells(state_dir: &Path) -> Vec<(String, String, Vec<u8>)> {
    let conn = Connection::open(state_dir.join("archive.db"))
        .unwrap_or_else(|e| fail(&format!("open db: {e}")));
    let mut out = Vec::new();
    let tables: Vec<String> = {
        let mut st = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .unwrap_or_else(|e| fail(&format!("{e}")));
        let rows = st
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap_or_else(|e| fail(&format!("{e}")));
        rows.flatten().collect()
    };
    for t in tables {
        let mut st = conn
            .prepare(&format!("SELECT * FROM \"{t}\""))
            .unwrap_or_else(|e| fail(&format!("{e}")));
        let cols: Vec<String> = st.column_names().map(str::to_string).collect();
        let mut rows = st.query([]).unwrap_or_else(|e| fail(&format!("{e}")));
        while let Ok(Some(row)) = rows.next() {
            for (i, c) in cols.iter().enumerate() {
                let bytes = match row.get_ref(i) {
                    Ok(rusqlite::types::ValueRef::Text(b) | rusqlite::types::ValueRef::Blob(b)) => {
                        b.to_vec()
                    }
                    _ => continue,
                };
                out.push((t.clone(), c.clone(), bytes));
            }
        }
    }
    out
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn demo(label: &str, stage: DemoStage) -> PathBuf {
    let dir = fresh_dir(label).join("src");
    build_demo(&dir, stage).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    dir
}

#[tokio::test]
async fn sqlite_holds_metadata_only_and_reads_come_from_the_store() {
    let rig = Rig::new("sb1");
    let src = demo("sb1", DemoStage::One);
    rig.forge.add(31, "alice/demo", false, &src);
    assert_eq!(archive(&rig, 31).await, vec![1]);
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(archive(&rig, 31).await, vec![2]);
    let aid = archive_id("test-forge", 31);

    // SQLite: no manifest envelope, no bundle or pack bytes, no in-flight job.
    let cells = db_cells(&rig.state_dir);
    assert!(!cells.is_empty());
    for (t, c, b) in &cells {
        assert!(
            !contains(b, b"payload_b64"),
            "{t}.{c} holds a manifest envelope"
        );
        assert!(
            !contains(b, b"# v2 git bundle"),
            "{t}.{c} holds bundle bytes"
        );
        assert!(!b.starts_with(b"PACK"), "{t}.{c} holds pack bytes");
    }
    let jobs = cells.iter().filter(|(t, _, _)| t == "jobs").count();
    assert_eq!(jobs, 0, "no job in flight after a clean archive");
    // Byte by byte too (database and WAL): the job's write-ahead envelope did
    // not survive its commit in free pages or WAL frames.
    for f in ["archive.db", "archive.db-wal"] {
        let raw = std::fs::read(rig.state_dir.join(f)).unwrap_or_default();
        assert!(
            !contains(&raw, b"payload_b64"),
            "{f} still holds envelope bytes"
        );
        assert!(
            !contains(&raw, b"# v2 git bundle"),
            "{f} holds bundle bytes"
        );
    }
    let want = rig
        .archiver
        .head(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("no head"));

    // Restart with every disposable local copy gone: the head and the whole
    // history come back from the store, and the counters say so.
    let gets_before = rig.store.with(|s| s.gets);
    let rig = restart_without_local_copies(rig, "sb1");
    let head = rig
        .archiver
        .head(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("no head"));
    assert_eq!(head.payload_sha256, want.payload_sha256);
    assert_eq!(head.manifest.version, 2);
    let (view, _) = rig
        .archiver
        .view_repo(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("view: {e}")));
    // The view holds every object the refs need (under synthetic tip refs).
    let view_git = forge_archive::git::Git::new(&view);
    for (name, oid) in forge_archive::git::Git::new(&src)
        .refs()
        .unwrap_or_default()
    {
        let has = view_git
            .run_raw(&["cat-file", "-e", oid.as_str()], None)
            .map(|o| o.code == Some(0))
            .unwrap_or(false);
        assert!(
            has,
            "{name} ({oid}) missing from the view rebuilt from the store"
        );
    }
    let c = rig.archiver.source_counts();
    // Fetched once from the store, then answered by the cache it warmed.
    assert_eq!(c.manifests_from_autonomi, 1, "{c:?}");
    assert_eq!(
        c.segments_from_autonomi,
        head.manifest.segments.len() as u64,
        "{c:?}"
    );
    assert_eq!(c.segments_from_cache, 0, "{c:?}");
    assert!(rig.store.with(|s| s.gets) > gets_before);
    // Warm now: the next read is a hot-cache hit.
    let _ = rig.archiver.head(&aid).await;
    assert!(rig.archiver.source_counts().manifests_from_cache >= 1);
}

#[tokio::test]
async fn no_local_fallback_when_the_store_is_unavailable() {
    let rig = Rig::new("sb2");
    let src = demo("sb2", DemoStage::One);
    rig.forge.add(32, "alice/demo", false, &src);
    assert_eq!(archive(&rig, 32).await, vec![1]);
    let aid = archive_id("test-forge", 32);
    let rig = restart_without_local_copies(rig, "sb2");
    rig.store.unavailable.store(1, Ordering::Relaxed);
    match rig.archiver.head(&aid).await {
        Err(ArchiverError::Store(_)) => {}
        other => fail(&format!(
            "head must fail with the store down: {:?}",
            other.map(|o| o.map(|h| h.manifest.version))
        )),
    }
    assert!(rig.archiver.manifest_envelope(&aid, 1).await.is_err());
    assert!(rig.archiver.view_repo(&aid).await.is_err());
    rig.store.unavailable.store(0, Ordering::Relaxed);
    let head = rig
        .archiver
        .head(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("no head"));
    assert_eq!(head.manifest.version, 1);
    assert!(rig.archiver.view_repo(&aid).await.is_ok());
}

#[tokio::test]
async fn private_manifests_are_sealed_on_the_store() {
    let rig = Rig::new("sb3");
    let src = fresh_dir("sb3").join("src");
    build_secret(&src).unwrap_or_else(|e| fail(&format!("{e}")));
    rig.forge.add(33, "alice/secret", true, &src);
    assert_eq!(archive(&rig, 33).await, vec![1]);
    let aid = archive_id("test-forge", 33);
    // One sealed segment and one sealed manifest; nothing public, nothing in clear.
    let (public, private, blobs) = rig.store.with(|s| {
        (
            s.public_puts,
            s.private_puts,
            s.private.values().cloned().collect::<Vec<_>>(),
        )
    });
    assert_eq!((public, private), (0, 2));
    for b in &blobs {
        assert!(b.starts_with(b"AFP1"));
        assert!(!contains(b, b"payload_b64"));
        assert!(!contains(b, b"# v2 git bundle"));
    }
    let rig = restart_without_local_copies(rig, "sb3");
    let head = rig
        .archiver
        .head(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("no head"));
    assert_eq!(head.manifest.version, 1);
    assert_eq!(rig.archiver.source_counts().manifests_from_autonomi, 1);
}

#[tokio::test]
async fn a_corrupt_manifest_cache_file_is_set_aside_and_refetched() {
    let rig = Rig::new("sb4");
    let src = demo("sb4", DemoStage::One);
    rig.forge.add(34, "alice/demo", false, &src);
    assert_eq!(archive(&rig, 34).await, vec![1]);
    let aid = archive_id("test-forge", 34);
    let cache = rig.state_dir.join("manifest-cache");
    let files: Vec<PathBuf> = std::fs::read_dir(&cache)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .flatten()
        .map(|e| e.path())
        .collect();
    let [file] = files.as_slice() else {
        fail(&format!("expected one cached manifest, got {files:?}"));
    };
    std::fs::write(file, b"{\"payload_b64\":\"forged\"}").unwrap_or_else(|e| fail(&format!("{e}")));
    let head = rig
        .archiver
        .head(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("no head"));
    assert_eq!(head.manifest.version, 1);
    assert_eq!(rig.archiver.source_counts().manifests_from_autonomi, 1);
    let quarantined = std::fs::read_dir(rig.state_dir.join("quarantine"))
        .map(|d| d.flatten().count())
        .unwrap_or_default();
    assert_eq!(quarantined, 1);
    // The refetched bytes replaced the cache file and hash to the committed value.
    let bytes = std::fs::read(file).unwrap_or_else(|e| fail(&format!("{e}")));
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    assert!(name.contains(&Digest::of(&bytes).to_hex()));
}

#[tokio::test]
async fn a_missing_forge_working_copy_is_never_archived() {
    let rig = Rig::new("sb5");
    let src = demo("sb5", DemoStage::One);
    rig.forge.add(35, "alice/demo", false, &src);
    assert_eq!(archive(&rig, 35).await, vec![1]);
    let aid = archive_id("test-forge", 35);
    let rig = restart_without_local_copies(rig, "sb5");
    // The forge's repository directory disappears (the demo's destructive step).
    let gone = src.with_extension("gone");
    std::fs::rename(&src, &gone).unwrap_or_else(|e| fail(&format!("{e}")));
    let gets = rig.store.with(|s| s.gets);
    let aid2 = rig
        .archiver
        .notify_push(35)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(aid2, aid);
    let r = rig.archiver.run_until_clean(&aid, &Hooks::default()).await;
    assert!(r.is_err(), "a job against a missing repository must fail");
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(st.head_version, 1, "nothing archived from the missing copy");
    assert!(st.change_gen > st.clean_gen, "the change stays pending");
    // The forge check comes before any rehydration from the store.
    assert_eq!(rig.store.with(|s| s.gets), gets);
    // Back in place: the next job finds nothing new (same refs) and is clean.
    std::fs::rename(&gone, &src).unwrap_or_else(|e| fail(&format!("{e}")));
    let v = rig
        .archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(v.is_empty());
    let st = rig
        .archiver
        .archive_state(&aid)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!((st.head_version, st.change_gen), (1, st.clean_gen));
}

#[tokio::test]
async fn a_reader_holding_the_wal_delays_cleanup_and_it_is_reported_then_done() {
    let rig = Rig::new("sb6");
    let src = demo("sb6", DemoStage::One);
    rig.forge.add(36, "alice/demo", false, &src);
    assert_eq!(archive(&rig, 36).await, vec![1]);
    assert!(rig.archiver.wal_clean());
    // An outside reader keeps a snapshot open across the next commit.
    let reader = Connection::open(rig.state_dir.join("archive.db"))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    reader
        .execute_batch("BEGIN; SELECT count(*) FROM manifests;")
        .unwrap_or_else(|e| fail(&format!("{e}")));
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(archive(&rig, 36).await, vec![2]);
    assert!(
        !rig.archiver.wal_clean(),
        "a checkpoint blocked by a reader is reported, not taken for success"
    );
    reader
        .execute_batch("COMMIT;")
        .unwrap_or_else(|e| fail(&format!("{e}")));
    drop(reader);
    // The next commit (here: a ref-only change) empties the WAL.
    Git::new(&src)
        .run_bytes(&["tag", "-d", "v1.0"], None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(archive(&rig, 36).await, vec![3]);
    assert!(rig.archiver.wal_clean());
    for f in ["archive.db", "archive.db-wal"] {
        let raw = std::fs::read(rig.state_dir.join(f)).unwrap_or_default();
        assert!(
            !contains(&raw, b"payload_b64"),
            "{f} still holds envelope bytes"
        );
    }
}

#[tokio::test]
async fn cold_manifest_reads_obey_the_download_limit() {
    let rig = Rig::plaintext("sb7");
    let src = demo("sb7", DemoStage::One);
    rig.forge.add(37, "alice/demo", false, &src);
    assert_eq!(archive(&rig, 37).await, vec![1]);
    for tag in ["t1", "t2", "t3"] {
        Git::new(&src)
            .run_bytes(&["tag", tag], None)
            .unwrap_or_else(|e| fail(&format!("{e}")));
        let _ = archive(&rig, 37).await;
    }
    let aid = archive_id("test-forge", 37);
    let rig = restart_without_local_copies(rig, "sb7");
    rig.store.get_delay_ms.store(100, Ordering::SeqCst);
    rig.store.max_in_flight.store(0, Ordering::SeqCst);
    // Spawn all four first (collected), then await: the reads really overlap.
    let reads: Vec<_> = (1..=4u64)
        .map(|v| {
            let a = rig.archiver.clone();
            tokio::spawn(async move { a.manifest_envelope(&aid, v).await.ok().flatten().is_some() })
        })
        .collect();
    let mut ok = 0;
    for r in reads {
        if r.await.unwrap_or(false) {
            ok += 1;
        }
    }
    assert_eq!(ok, 4, "every version read from the store");
    let most = rig.store.max_in_flight.load(Ordering::SeqCst);
    assert_eq!(
        most, 2,
        "two cold downloads overlap, never more (saw {most})"
    );
}

#[tokio::test]
async fn unborn_is_not_archived_but_lost_content_is_unavailable() {
    let rig = Rig::new("sb8");
    let aid = archive_id("test-forge", 38);
    assert!(matches!(
        rig.archiver.view_repo(&aid).await,
        Err(JobError::NotArchived)
    ));
    let src = demo("sb8", DemoStage::One);
    rig.forge.add(38, "alice/demo", false, &src);
    assert_eq!(archive(&rig, 38).await, vec![1]);
    let rig = restart_without_local_copies(rig, "sb8");
    // The store "loses" everything: an archived repository is then a store
    // failure (HTTP 503 for agents), never "not archived yet" (404).
    if let Ok(mut inner) = rig.store.inner.lock() {
        inner.public.clear();
        inner.private.clear();
    }
    match rig.archiver.view_repo(&aid).await {
        Err(JobError::NotArchived) => fail("an archived repository reported as not archived"),
        Err(_) => {}
        Ok(_) => fail("served without the store"),
    }
}

#[tokio::test]
async fn an_eviction_during_a_view_rebuild_never_publishes_a_missing_view() {
    let rig = Rig::new("sb9");
    let src = demo("sb9", DemoStage::One);
    rig.forge.add(39, "alice/demo", false, &src);
    assert_eq!(archive(&rig, 39).await, vec![1]);
    let aid = archive_id("test-forge", 39);
    let rig = restart_without_local_copies(rig, "sb9");
    // Pause the rebuild after hydration, before publication, and evict then.
    let (hydrated_tx, hydrated_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let go_rx = std::sync::Mutex::new(go_rx);
    let hydrated_tx = std::sync::Mutex::new(hydrated_tx);
    rig.archiver
        .set_view_hook(Some(std::sync::Arc::new(move || {
            if let Ok(tx) = hydrated_tx.lock() {
                let _ = tx.send(());
            }
            if let Ok(rx) = go_rx.lock() {
                let _ = rx.recv_timeout(std::time::Duration::from_secs(30));
            }
        })));
    let a = rig.archiver.clone();
    let first = tokio::spawn(async move { a.view_repo(&aid).await });
    let waited = tokio::task::spawn_blocking(move || {
        hydrated_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .is_ok()
    })
    .await
    .unwrap_or(false);
    assert!(waited, "the rebuild reached its publication point");
    let evicted = rig.archiver.evict_local_caches();
    assert!(evicted.is_ok(), "evicted: {evicted:?}");
    let _ = go_tx.send(());
    rig.archiver.set_view_hook(None);
    match first.await {
        Ok(Ok((path, _))) => assert!(path.join("HEAD").exists(), "a published view must exist"),
        Ok(Err(_)) => {}
        Err(e) => fail(&format!("join: {e}")),
    }
    // The next read rebuilds (from the store) and the view exists.
    match rig.archiver.view_repo(&aid).await {
        Ok((path, _)) => assert!(path.join("HEAD").exists(), "the rebuilt view exists"),
        Err(e) => fail(&format!("rebuild after eviction: {e}")),
    }
}

#[tokio::test]
async fn a_view_left_by_an_earlier_run_is_rebuilt_not_trusted() {
    let rig = Rig::new("sb10");
    let src = demo("sb10", DemoStage::One);
    rig.forge.add(40, "alice/demo", false, &src);
    assert_eq!(archive(&rig, 40).await, vec![1]);
    let aid = archive_id("test-forge", 40);
    let (path, _) = rig
        .archiver
        .view_repo(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("view: {e}")));
    // Something changes the view on disk while no archiver runs.
    let planted = path.join("planted-by-someone-else");
    std::fs::write(&planted, "x").unwrap_or_else(|e| fail(&format!("{e}")));
    // Restart with every local copy kept: the old view is not trusted.
    let Rig {
        state_dir,
        store,
        forge,
        archiver,
        ..
    } = rig;
    drop(archiver);
    let rig = Rig::at(state_dir, store, forge);
    let (path2, _) = rig
        .archiver
        .view_repo(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("view after restart: {e}")));
    assert_eq!(path2, path);
    assert!(path2.join("HEAD").exists(), "rebuilt");
    assert!(
        !planted.exists(),
        "the earlier run's view was set aside, not served"
    );
    // Built by this run now: the next read uses it as is.
    let again = rig.archiver.view_repo(&aid).await;
    assert!(again.is_ok());
}

#[tokio::test]
async fn a_corrupt_cache_file_that_cannot_be_quarantined_fails_closed() {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new("sb11");
    let src = demo("sb11", DemoStage::One);
    rig.forge.add(41, "alice/demo", false, &src);
    assert_eq!(archive(&rig, 41).await, vec![1]);
    let aid = archive_id("test-forge", 41);
    let cache = rig.state_dir.join("manifest-cache");
    let files: Vec<PathBuf> = std::fs::read_dir(&cache)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .flatten()
        .map(|e| e.path())
        .collect();
    let [file] = files.as_slice() else {
        fail(&format!("expected one cached manifest, got {files:?}"));
    };
    let forged = b"{\"payload_b64\":\"forged\"}";
    std::fs::write(file, forged).unwrap_or_else(|e| fail(&format!("{e}")));
    // The quarantine cannot take it (read-only directory).
    let q = rig.state_dir.join("quarantine");
    std::fs::create_dir_all(&q).unwrap_or_else(|e| fail(&format!("{e}")));
    std::fs::set_permissions(&q, std::fs::Permissions::from_mode(0o555))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let head = rig.archiver.head(&aid).await;
    std::fs::set_permissions(&q, std::fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(
        head.is_err(),
        "fails closed instead of replacing the evidence"
    );
    let kept = std::fs::read(file).unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(kept, forged, "the corrupt bytes are still there");
    // Once the quarantine works again, the file is set aside and the store answers.
    assert!(rig.archiver.head(&aid).await.is_ok());
}

/// A piece is served from its place in the cache, checked against its own
/// signed SHA-256 (not its whole segment); a piece the cache holds wrong is
/// never served: the segment is set aside and read again from the store.
#[tokio::test]
async fn a_piece_is_read_alone_and_a_wrong_one_is_refetched() {
    let rig = Rig::new("sb-piece");
    let src = demo("sb-piece", DemoStage::One);
    rig.forge.add(35, "alice/demo", false, &src);
    assert_eq!(archive(&rig, 35).await, vec![1]);
    let aid = archive_id("test-forge", 35);
    let head = rig
        .archiver
        .head(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("no head"));
    let desc = head
        .manifest
        .segments
        .first()
        .cloned()
        .unwrap_or_else(|| fail("no segment"));
    let whole = rig
        .archiver
        .segment_plaintext(&aid, &desc)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .bytes()
        .to_vec();
    let size = usize::try_from(desc.piece_size).unwrap_or(usize::MAX);
    let first = whole
        .get(..size.min(whole.len()))
        .unwrap_or_default()
        .to_vec();
    let piece = rig
        .archiver
        .segment_piece(&aid, &desc, 0)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(piece, first);
    let pieces = u64::try_from(desc.pieces.len()).unwrap_or(u64::MAX);
    assert!(rig
        .archiver
        .segment_piece(&aid, &desc, pieces)
        .await
        .is_err());
    // A byte of piece 0 flipped in the cache: the right bytes, from the store.
    let file = rig
        .state_dir
        .join("cache")
        .join(format!("{}.bundle", desc.sha256));
    let mut cached = std::fs::read(&file).unwrap_or_else(|e| fail(&format!("{e}")));
    if let Some(b) = cached.get_mut(10) {
        *b ^= 0x01;
    }
    std::fs::write(&file, &cached).unwrap_or_else(|e| fail(&format!("{e}")));
    let before = rig.archiver.source_counts().segments_from_autonomi;
    let again = rig
        .archiver
        .segment_piece(&aid, &desc, 0)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(again, first);
    assert_eq!(
        rig.archiver.source_counts().segments_from_autonomi,
        before + 1
    );
    let quarantined = std::fs::read_dir(rig.state_dir.join("quarantine"))
        .map(|d| d.flatten().count())
        .unwrap_or_default();
    assert_eq!(quarantined, 1);
}

/// Bytes no compression shrinks (a segment holding them spans several pieces).
fn noise(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes().first().copied().unwrap_or_default()
        })
        .collect()
}

/// A piece is read alone from its place in the cache: with another piece of
/// the same segment wrong there, it is still served from the cache (no read
/// of the store, nothing set aside), as reading the whole segment could not;
/// the wrong piece itself is refetched (the segment set aside, read again).
#[tokio::test]
async fn a_good_piece_is_served_beside_a_wrong_one() {
    let rig = Rig::new("sb-pieces");
    let src = demo("sb-pieces", DemoStage::One);
    std::fs::write(src.join("noise.bin"), noise(200 * 1024))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let g = Git::new(&src);
    g.run_bytes(&["add", "noise.bin"], None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    g.run_bytes(
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "-m",
            "noise",
        ],
        None,
    )
    .unwrap_or_else(|e| fail(&format!("{e}")));
    rig.forge.add(38, "alice/noise", false, &src);
    assert_eq!(archive(&rig, 38).await, vec![1]);
    let aid = archive_id("test-forge", 38);
    let head = rig
        .archiver
        .head(&aid)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("no head"));
    let desc = head
        .manifest
        .segments
        .iter()
        .max_by_key(|s| s.pieces.len())
        .cloned()
        .unwrap_or_else(|| fail("no segment"));
    assert!(desc.pieces.len() >= 3, "{} pieces", desc.pieces.len());
    let whole = rig
        .archiver
        .segment_plaintext(&aid, &desc)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .bytes()
        .to_vec();
    let size = usize::try_from(desc.piece_size).unwrap_or(usize::MAX);
    let piece = |i: usize| -> Vec<u8> {
        whole
            .get(i * size..((i + 1) * size).min(whole.len()))
            .unwrap_or_default()
            .to_vec()
    };
    // One byte of piece 1 flipped in the cache.
    let file = rig
        .state_dir
        .join("cache")
        .join(format!("{}.bundle", desc.sha256));
    let mut cached = std::fs::read(&file).unwrap_or_else(|e| fail(&format!("{e}")));
    if let Some(b) = cached.get_mut(size + 10) {
        *b ^= 0x01;
    }
    std::fs::write(&file, &cached).unwrap_or_else(|e| fail(&format!("{e}")));
    let quarantined = || {
        std::fs::read_dir(rig.state_dir.join("quarantine"))
            .map(|d| d.flatten().count())
            .unwrap_or_default()
    };
    let from_store = || rig.archiver.source_counts().segments_from_autonomi;
    let before = from_store();
    for i in [0u64, 2] {
        let got = rig
            .archiver
            .segment_piece(&aid, &desc, i)
            .await
            .unwrap_or_else(|e| fail(&format!("{e}")));
        assert_eq!(got, piece(usize::try_from(i).unwrap_or(usize::MAX)));
    }
    assert_eq!(
        from_store(),
        before,
        "good pieces come from the cache alone"
    );
    assert_eq!(quarantined(), 0, "nothing set aside for them");
    let got = rig
        .archiver
        .segment_piece(&aid, &desc, 1)
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(got, piece(1), "the wrong piece is never served");
    assert_eq!(from_store(), before + 1, "it is read again from the store");
    assert_eq!(quarantined(), 1, "the cached segment is set aside");
}
