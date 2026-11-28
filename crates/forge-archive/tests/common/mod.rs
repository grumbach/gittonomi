//! Test harness: drives the sync archive steps against an in-memory store fake.
//! (Acceptance tests use the real Autonomi store; this fake only exists here.)
//! Private archives are sealed with the real AEAD before reaching the fake, as the
//! archiver must do before reaching Autonomi.
#![allow(dead_code, clippy::panic)]

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use forge_archive::git::Git;
use forge_archive::inventory::{all_objects, reachable_objects};
use forge_archive::mirror::{Mirror, RemoteSource};
use forge_archive::pipeline::{build_segment, next_manifest, prepare, ArchiveContext, Prepared};
use forge_archive::restore::{restore_into, RestoreError, RestoreReport};
use forge_archive::scratch::fresh_dir;
use forge_core::archive_id::archive_id;
use forge_core::digest::Digest;
use forge_core::envelope::{open_manifest, seal_manifest, Opened};
use forge_core::keys::ArchiveKey;
use forge_core::manifest::{ForgeInfo, Manifest, SegmentDesc, Visibility};
use forge_core::private::{open_private, seal_private, PrivateKey};

pub fn fail(msg: &str) -> ! {
    panic!("{msg}")
}

/// Content store fake keyed by segment sha256; values are the *stored* bytes
/// (ciphertext for private archives). Shared between harnesses to test dedup.
#[derive(Default)]
pub struct FakeStore {
    pub blobs: HashMap<Digest, Vec<u8>>,
    pub writes: usize,
}

pub type SharedStore = Rc<RefCell<FakeStore>>;

pub struct Harness {
    pub mirror_dir: PathBuf,
    pub key: ArchiveKey,
    pub private_key: PrivateKey,
    pub ctx: ArchiveContext,
    pub store: SharedStore,
    pub chain: Vec<Opened>,
}

pub enum Step {
    NoChange,
    Archived { new_segment: Option<SegmentDesc> },
}

impl Harness {
    pub fn new(label: &str, repo_id: u64) -> Self {
        Self::with_visibility(label, repo_id, Visibility::Public)
    }

    pub fn with_visibility(label: &str, repo_id: u64, visibility: Visibility) -> Self {
        Self::with_store(
            label,
            repo_id,
            visibility,
            Rc::new(RefCell::new(FakeStore::default())),
        )
    }

    pub fn with_store(
        label: &str,
        repo_id: u64,
        visibility: Visibility,
        store: SharedStore,
    ) -> Self {
        let mirror_dir = fresh_dir(label).join("mirror.git");
        Self {
            mirror_dir,
            key: ArchiveKey::from_seed([42; 32]),
            private_key: PrivateKey::from_bytes([24; 32]),
            ctx: ArchiveContext {
                archive_id: archive_id("test-forge", repo_id),
                forge: ForgeInfo {
                    instance: "test-forge".to_string(),
                    repo_id,
                    full_name: format!("alice/{label}"),
                    visibility,
                },
                epoch: 1,
            },
            store,
            chain: Vec::new(),
        }
    }

    pub fn writes(&self) -> usize {
        self.store.borrow().writes
    }

    pub fn current(&self) -> Option<&Opened> {
        self.chain.last()
    }

    pub fn manifest(&self) -> Manifest {
        self.current()
            .map(|o| o.manifest.clone())
            .unwrap_or_else(|| fail("nothing archived"))
    }

    pub fn mirror(&self) -> Mirror {
        Mirror::open_or_init(&self.mirror_dir).unwrap_or_else(|e| fail(&format!("mirror: {e}")))
    }

    fn private(&self) -> bool {
        self.ctx.forge.visibility == Visibility::Private
    }

    /// "Upload": private segments are sealed first, exactly as the archiver must.
    pub fn put(&mut self, desc: &SegmentDesc, plaintext: &[u8]) {
        let stored = if self.private() {
            seal_private(
                &self.private_key,
                &self.ctx.archive_id,
                &desc.sha256,
                plaintext,
            )
            .map(|b| b.into_bytes())
            .unwrap_or_else(|e| fail(&format!("seal: {e}")))
        } else {
            plaintext.to_vec()
        };
        let mut store = self.store.borrow_mut();
        if !store.blobs.contains_key(&desc.sha256) {
            store.writes += 1;
            store.blobs.insert(desc.sha256, stored);
        }
    }

    /// "Download" one segment and return plaintext.
    pub fn get(&self, desc: &SegmentDesc) -> Result<Vec<u8>, String> {
        let stored = self
            .store
            .borrow()
            .blobs
            .get(&desc.sha256)
            .cloned()
            .ok_or_else(|| "not in store".to_string())?;
        if self.private() {
            open_private(
                &self.private_key,
                &self.ctx.archive_id,
                &desc.sha256,
                &stored,
            )
            .map_err(|e| e.to_string())
        } else {
            Ok(stored)
        }
    }

    pub fn default_head(source: &Path) -> String {
        Git::new(source)
            .head_symref()
            .ok()
            .flatten()
            .unwrap_or_else(|| "refs/heads/main".to_string())
    }

    /// One archive job against the local fixture `source`.
    pub fn archive(&mut self, source: &Path) -> Step {
        let mirror = self.mirror();
        if let Some(cur) = self.current().map(|o| o.manifest.clone()) {
            mirror
                .rehydrate(&cur, &mut |_, d| self.get(d))
                .unwrap_or_else(|e| fail(&format!("rehydrate: {e}")));
        }
        let remote = RemoteSource::local_fixture(source);
        let snapshot = mirror
            .snapshot(&remote, &Self::default_head(source))
            .unwrap_or_else(|e| fail(&format!("snapshot: {e}")));
        let current = self.current().map(|o| o.manifest.clone());
        let prepared = prepare(&mirror, &snapshot, current.as_ref(), &self.ctx.forge)
            .unwrap_or_else(|e| fail(&format!("prepare: {e}")));
        let plan = match prepared {
            Prepared::NoChange => return Step::NoChange,
            Prepared::Changes { plan } => plan,
        };
        let new_segment = match plan {
            Some(plan) => {
                let built =
                    build_segment(&mirror, &plan).unwrap_or_else(|e| fail(&format!("build: {e}")));
                let mut desc = built.desc;
                self.put(&desc, &built.bytes);
                if !self.private() {
                    desc.autonomi = Some(Digest::of_parts(&[b"fake-datamap", &desc.sha256.0]));
                }
                mirror
                    .mark_archived(&desc.tips)
                    .unwrap_or_else(|e| fail(&format!("mark: {e}")));
                Some(desc)
            }
            None => None,
        };
        let prev = self
            .current()
            .map(|o| (o.manifest.clone(), o.payload_sha256));
        let manifest = next_manifest(
            &self.ctx,
            prev.as_ref().map(|(m, h)| (m, *h, None)),
            &snapshot,
            new_segment.clone(),
            1_700_000_000,
        );
        let sealed =
            seal_manifest(&self.key, &manifest).unwrap_or_else(|e| fail(&format!("seal: {e}")));
        let opened = open_manifest(&sealed, &self.key.public(), &self.ctx.archive_id)
            .unwrap_or_else(|e| fail(&format!("open: {e}")));
        self.chain.push(opened);
        Step::Archived { new_segment }
    }

    pub fn restore(&self, label: &str) -> (PathBuf, Result<RestoreReport, RestoreError>) {
        let dest = fresh_dir(label).join("restored.git");
        let manifest = self.manifest();
        let res = restore_into(&dest, &manifest, &mut |_, d| self.get(d));
        (dest, res)
    }
}

/// The repository's refs: branches and tags (not `refs/retained/*`, which a
/// restore recreates for archived history no branch or tag reaches).
pub fn refs(dir: &Path) -> Vec<(String, String)> {
    Git::new(dir)
        .refs()
        .unwrap_or_else(|e| fail(&format!("refs: {e}")))
        .into_iter()
        .filter(|(n, _)| !n.starts_with("refs/retained/"))
        .collect()
}

/// Objects `refs/retained/*` point at (sorted).
pub fn retained(dir: &Path) -> Vec<String> {
    Git::new(dir)
        .refs()
        .unwrap_or_else(|e| fail(&format!("refs: {e}")))
        .into_iter()
        .filter(|(n, _)| n.starts_with("refs/retained/"))
        .map(|(_, oid)| oid)
        .collect()
}

pub fn reachable(dir: &Path) -> BTreeSet<String> {
    reachable_objects(&Git::new(dir)).unwrap_or_else(|e| fail(&format!("reachable: {e}")))
}

pub fn every_object(dir: &Path) -> BTreeSet<String> {
    all_objects(&Git::new(dir)).unwrap_or_else(|e| fail(&format!("all objects: {e}")))
}

pub fn head(dir: &Path) -> Option<String> {
    Git::new(dir)
        .head_symref()
        .unwrap_or_else(|e| fail(&format!("head: {e}")))
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    Git::new(dir)
        .run_text(args)
        .unwrap_or_else(|e| fail(&format!("git {args:?}: {e}")))
}
