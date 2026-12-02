//! The archiver job runner on the REAL local devnet, sealing as the product
//! does, then a read-only DB-loss recovery from the recovery card and the
//! recovery root alone, in a fresh client, which also downloads the
//! repository's public zip by its address.
//! The forge side is a minimal local-fixture adapter; storage is never faked
//! here.
//! Run: scripts/testnet-start.sh, then
//! `cargo test -p forge-autonomi --test devnet_archive -- --ignored --test-threads=1`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use forge_archive::fixtures::{build_demo, DemoStage};
use forge_archive::git::Git;
use forge_archive::inventory::{all_objects, reachable_objects};
use forge_archive::mirror::RemoteSource;
use forge_archive::scratch::{fresh_dir, workspace_root};
use forge_archiver::forge_api::{ForgeApi, ForgeError, Permission, PublicHead, RepoInfo};
use forge_archiver::recovery::recover_sealed;
use forge_archiver::{Archiver, ArchiverConfig, Hooks};
use forge_autonomi::guard::parse_local_peers;
use forge_autonomi::network::{load_manifest, manifest_path};
use forge_autonomi::store::AutonomiStore;
use forge_core::digest::Digest;
use forge_core::keys::ArchiveKey;
use forge_core::private::RecoveryRoot;
use forge_core::store::ImmutableStore;

#[allow(clippy::panic)]
fn fail(msg: &str) -> ! {
    panic!("{msg}")
}

#[derive(Clone)]
struct LocalForge {
    source: PathBuf,
}

impl ForgeApi for LocalForge {
    fn instance_id(&self) -> String {
        "devnet-acceptance-forge".to_string()
    }
    async fn repo_by_id(&self, id: u64) -> Result<RepoInfo, ForgeError> {
        Ok(RepoInfo {
            id,
            full_name: "alice/demo".to_string(),
            private: false,
            default_branch: "main".to_string(),
        })
    }
    async fn public_head(&self, info: &RepoInfo) -> Result<Option<PublicHead>, ForgeError> {
        let tip = Git::new(&self.source)
            .run_text(&["rev-parse", "--verify", "-q", "refs/heads/main"])
            .ok();
        Ok(Some(PublicHead {
            id: info.id,
            full_name: info.full_name.clone(),
            branch: "main".to_string(),
            tip,
        }))
    }
    fn git_source(&self, _info: &RepoInfo) -> Result<RemoteSource, ForgeError> {
        Ok(RemoteSource::local_fixture(&self.source))
    }
    async fn permission(&self, _t: &str, _n: &str) -> Result<Permission, ForgeError> {
        Ok(Permission::Read)
    }
    async fn post_status(&self, _n: &str, _s: &str, _st: &str, _d: &str) -> Result<(), ForgeError> {
        Ok(())
    }
}

fn state_dir() -> PathBuf {
    std::env::var_os("POC_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root().join(".poc").join("state"))
}

async fn connect() -> AutonomiStore {
    let manifest = load_manifest(&manifest_path(&state_dir())).unwrap_or_else(|e| {
        fail(&format!(
            "devnet not running? start scripts/testnet-start.sh: {e}"
        ))
    });
    AutonomiStore::connect(&manifest, Duration::from_secs(90))
        .await
        .unwrap_or_else(|e| fail(&format!("connect: {e}")))
}

/// Refs, reachable objects, all objects, HEAD.
type Inventory = (
    Vec<(String, String)>,
    BTreeSet<String>,
    BTreeSet<String>,
    Option<String>,
);

fn inv(dir: &Path) -> Inventory {
    let g = Git::new(dir);
    (
        // Branches and tags: a restore also recreates refs/retained/* for
        // archived history no branch or tag reaches (checked below).
        g.refs()
            .unwrap_or_default()
            .into_iter()
            .filter(|(n, _)| !n.starts_with("refs/retained/"))
            .collect(),
        reachable_objects(&g).unwrap_or_default(),
        all_objects(&g).unwrap_or_default(),
        g.head_symref().ok().flatten(),
    )
}

/// The stack of every thread that polls the archiver here: its futures are
/// large in a debug build (2 MiB overflows), as the server binary allows.
const STACK_BYTES: usize = 8 * 1024 * 1024;

#[test]
#[ignore = "needs the local devnet (scripts/testnet-start.sh)"]
fn archive_on_devnet_then_recover_from_the_card_and_root() {
    // Named, so the directories it makes go when it passes (forge_archive::scratch).
    let run = std::thread::Builder::new()
        .name("archive_on_devnet_then_recover_from_the_card_and_root".to_string())
        .stack_size(STACK_BYTES)
        .spawn(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(STACK_BYTES)
                .build()
                .unwrap_or_else(|e| fail(&format!("runtime: {e}")));
            rt.block_on(archive_then_recover());
        })
        .unwrap_or_else(|e| fail(&format!("test thread: {e}")));
    if run.join().is_err() {
        fail("a1 failed (its panic is printed above)");
    }
}

async fn archive_then_recover() {
    let src = fresh_dir("a1-src").join("src");
    build_demo(&src, DemoStage::One).unwrap_or_else(|e| fail(&format!("{e}")));
    let stage1_reachable = inv(&src).1;
    let store = connect().await;
    let counters = store.counters();
    let state = fresh_dir("a1-archiver").join("state");
    // The operator's recovery root: with the card, all recovery needs.
    let root = || RecoveryRoot::from_bytes([7; 32]);
    let mut config = ArchiverConfig::new(state.clone());
    config.recovery_root = Some(root());
    let archiver = Archiver::open(
        config,
        ArchiveKey::generate(),
        store.clone(),
        LocalForge {
            source: src.clone(),
        },
    )
    .unwrap_or_else(|e| fail(&format!("{e}")));
    let aid = archiver
        .notify_push(1)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let v = archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("v1: {e}")));
    assert_eq!(v, vec![1]);
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("{e}")));
    archiver.notify_push(1).ok();
    let v = archiver
        .run_until_clean(&aid, &Hooks::default())
        .await
        .unwrap_or_else(|e| fail(&format!("v2: {e}")));
    assert_eq!(v, vec![2]);
    let report = archiver
        .process_outbox()
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(report.failed, 0);
    let after = counters.snapshot();
    assert!(
        after.autonomi_puts >= 4,
        "2 segments + 2 manifests uploaded for real: {after:?}"
    );
    assert!(after.autonomi_pointer_puts >= 1);
    let card = archiver
        .recovery_card(&aid)
        .ok()
        .flatten()
        .unwrap_or_else(|| fail("no recovery card"));
    // The repository is public: its files, asked for as a public zip, become
    // a public file anyone can download by its address.
    assert!(archiver.request_public_zip(&aid, 2).unwrap_or(false));
    let report = archiver
        .process_public_zips()
        .await
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(report.failed, 0, "{report:?}");
    let zip = archiver
        .public_zips(&aid)
        .unwrap_or_default()
        .into_iter()
        .next()
        .unwrap_or_else(|| fail("no public zip"));
    assert_eq!((zip.version, zip.name.as_str()), (2, "demo"));
    drop(archiver);

    // DB loss: move the whole archiver state (DB, mirrors, caches, pending) and the
    // source repository aside; only the card and the root survive. Read-only client: bootstrap
    // peers only, no wallet, no EVM RPC.
    std::fs::rename(&state, state.with_extension("lost")).unwrap_or_else(|e| fail(&format!("{e}")));
    std::fs::rename(&src, src.with_extension("lost")).unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(!state.exists() && !src.exists());
    let json = std::fs::read_to_string(manifest_path(&state_dir())).unwrap_or_default();
    let peers = parse_local_peers(&json).unwrap_or_else(|e| fail(&format!("{e}")));
    let fresh_store = AutonomiStore::connect_read_only(&peers, Duration::from_secs(60))
        .await
        .unwrap_or_else(|e| fail(&format!("read-only connect: {e}")));
    let dest = fresh_dir("a1-recovered").join("repo.git");
    let rec = recover_sealed(&fresh_store, &card, &root(), Some(&dest), Some(2), None)
        .await
        .unwrap_or_else(|e| fail(&format!("recover: {e}")));
    // Sealed recovery checks the newest signed manifest the sealed recovery
    // record names (one), then applies both segments.
    assert_eq!((rec.version, rec.chain_verified, rec.segments), (2, 1, 2));
    assert!(
        fresh_store.counters().snapshot().autonomi_gets >= 4,
        "manifests + segments came from the devnet"
    );

    // Compare with an independently rebuilt fixture (same deterministic recipe).
    let independent = fresh_dir("a1-independent").join("src");
    build_demo(&independent, DemoStage::Two).unwrap_or_else(|e| fail(&format!("{e}")));
    let (want_refs, want_reach, _, want_head) = inv(&independent);
    let (got_refs, got_reach, got_all, got_head) = inv(&dest);
    assert_eq!(got_refs, want_refs, "refs");
    assert_eq!(got_head, want_head, "HEAD");
    assert_eq!(got_reach, want_reach, "reachable objects");
    let union: BTreeSet<String> = stage1_reachable.union(&want_reach).cloned().collect();
    assert_eq!(
        got_all, union,
        "retained history = union of observed snapshots"
    );
    // History no branch or tag reaches (stage one's `rewrite`, force-pushed
    // away) keeps a ref in the restored repository.
    let retained: Vec<String> = Git::new(&dest)
        .refs()
        .unwrap_or_default()
        .into_iter()
        .filter(|(n, _)| n.starts_with("refs/retained/"))
        .map(|(_, oid)| oid)
        .collect();
    assert_eq!(
        retained,
        vec!["d8507f438b567f18bd22981ffce831bff82cd468".to_string()]
    );
    assert_eq!(rec.retained_refs, 1);

    // The public zip, read back by its address alone by a client that never
    // saw the archiver: exactly what `git archive` makes of the default branch.
    let address = Digest::parse(&zip.address).unwrap_or_else(|e| fail(&e));
    let downloaded = fresh_store
        .get_public(address)
        .await
        .unwrap_or_else(|e| fail(&format!("public zip: {e}")));
    let head = Git::new(&independent)
        .run_text(&["rev-parse", "HEAD"])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let expected = Git::new(&independent)
        .run_bytes(&["archive", "--format=zip", "--prefix=demo/", &head], None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(
        downloaded == expected,
        "the public zip is the archived files"
    );

    // A stricter freshness requirement than the Pointer provides is refused.
    let dest2 = fresh_dir("a1-stale").join("repo.git");
    let stale = recover_sealed(&fresh_store, &card, &root(), Some(&dest2), Some(3), None).await;
    assert!(stale.is_err(), "min-version 3 must be refused");
}
