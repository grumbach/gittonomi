//! Unit-layer fakes for the archiver: an in-memory store and a fake forge whose
//! repositories are local fixture directories. The Gitea suites
//! (`tests/e2e/gitea`) use the real Autonomi devnet and Gitea instead.
#![allow(dead_code, clippy::panic)]

pub mod retention;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use forge_archive::git::Git;
use forge_archive::mirror::RemoteSource;
use forge_archive::scratch::fresh_dir;
use forge_archiver::forge_api::{
    ForgeApi, ForgeError, Permission, PublicHead, ReleaseAsset, RepoInfo,
};
use forge_archiver::{Archiver, ArchiverConfig};
use forge_core::digest::Digest;
use forge_core::keys::ArchiveKey;
use forge_core::private::{RecoveryRoot, SealedBlob};
use forge_core::store::{Balances, ImmutableStore, Paid, PaidError, StoreError};

pub fn fail(msg: &str) -> ! {
    panic!("{msg}")
}

#[derive(Default)]
pub struct FakeStoreInner {
    pub public: HashMap<Digest, Vec<u8>>,
    pub private: HashMap<Vec<u8>, Vec<u8>>,
    pub pointers: HashMap<Digest, Digest>,
    pub public_puts: usize,
    pub private_puts: usize,
    pub gets: usize,
    pub pointer_writes: Vec<Digest>,
    /// Storage price of paid writes (atto per byte; 0: free).
    pub price_per_byte: u128,
    /// The sponsor's balances, when a test limits them (else unlimited).
    pub sponsor: Option<Balances>,
    /// The sponsor wallet's address, when a test switches it (else
    /// [`SPONSOR`]): the operator funding the archiver from another key.
    pub payer: Option<String>,
}

/// The fake sponsor wallet's address.
pub const SPONSOR: &str = "0xsponsor";

#[derive(Clone, Default)]
pub struct FakeStore {
    pub inner: Arc<Mutex<FakeStoreInner>>,
    pub unavailable: Arc<AtomicUsize>,
    /// Report writes as unmeasured (the balance reading after them failed).
    pub unmeasured: Arc<std::sync::atomic::AtomicBool>,
    /// Milliseconds each public get takes (to make concurrent gets overlap).
    pub get_delay_ms: Arc<AtomicUsize>,
    /// Public gets in flight now, and the most seen at once.
    pub in_flight: Arc<AtomicUsize>,
    pub max_in_flight: Arc<AtomicUsize>,
    /// Pointer publications to fail before the next one succeeds.
    pub fail_pointers: Arc<AtomicUsize>,
    /// Private puts whose answer is lost after storing and charging (as if
    /// the archiver stopped before recording it).
    pub lose_private_answers: Arc<AtomicUsize>,
    /// Pointer writes whose answer is lost after they landed and were paid
    /// (as if the archiver stopped before saving them).
    pub lose_pointer_answers: Arc<AtomicUsize>,
    /// Paid writes since the archiver last said it recorded what they
    /// stored, the most seen at once, and how often it said it could not.
    pub unrecorded: Arc<AtomicUsize>,
    pub most_unrecorded: Arc<AtomicUsize>,
    pub unrecorded_halts: Arc<AtomicUsize>,
    /// A paid write of the store's own is under way (its balances read as
    /// nothing to spend meanwhile).
    pub paying: Arc<AtomicBool>,
}

impl FakeStore {
    pub fn with<T>(&self, f: impl FnOnce(&mut FakeStoreInner) -> T) -> T {
        match self.inner.lock() {
            Ok(mut g) => f(&mut g),
            Err(_) => fail("store lock poisoned"),
        }
    }
    /// Charge `bytes` at the fake price (the sponsor's balances, when a test
    /// limits them, are what admission reads; writes do not move them).
    fn charge(&self, bytes: usize) -> Result<Paid, StoreError> {
        let n = self.unrecorded.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_unrecorded.fetch_max(n, Ordering::SeqCst);
        let price = self.with(|s| s.price_per_byte);
        let cost = price.saturating_mul(bytes as u128);
        let paid = Paid {
            storage_atto: cost,
            gas_wei: u128::from(cost > 0),
            unmeasured: false,
        };
        // Like the real store when the second balance reading fails: paid,
        // but nothing measured.
        Ok(if self.unmeasured.load(Ordering::SeqCst) {
            Paid {
                unmeasured: true,
                ..Paid::default()
            }
        } else {
            paid
        })
    }
    fn down(&self) -> Result<(), StoreError> {
        if self.unavailable.load(Ordering::Relaxed) > 0 {
            Err(StoreError::Unavailable("fake outage".to_string()))
        } else {
            Ok(())
        }
    }
}

impl ImmutableStore for FakeStore {
    async fn put_public(&self, bytes: Vec<u8>) -> Result<Digest, StoreError> {
        self.down()?;
        let addr = Digest::of_parts(&[b"pub", &bytes]);
        self.with(|s| {
            s.public_puts += 1;
            s.public.insert(addr, bytes);
        });
        Ok(addr)
    }
    async fn get_public(&self, address: Digest) -> Result<Vec<u8>, StoreError> {
        self.down()?;
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        let delay = self.get_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay as u64)).await;
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.with(|s| {
            s.gets += 1;
            s.public.get(&address).cloned()
        })
        .ok_or_else(|| StoreError::NotFound(address.to_hex()))
    }
    async fn put_private(&self, sealed: SealedBlob) -> Result<Vec<u8>, StoreError> {
        self.down()?;
        let sealed = sealed.into_bytes();
        let map = [b"dm:".as_slice(), &Digest::of(&sealed).0].concat();
        self.with(|s| {
            s.private_puts += 1;
            s.private.insert(map.clone(), sealed);
        });
        Ok(map)
    }
    async fn get_private(&self, datamap: Vec<u8>) -> Result<Vec<u8>, StoreError> {
        self.down()?;
        self.with(|s| {
            s.gets += 1;
            s.private.get(&datamap).cloned()
        })
        .ok_or_else(|| StoreError::NotFound("private".to_string()))
    }
    async fn pointer_publish(
        &self,
        owner_seed: [u8; 32],
        target: Digest,
    ) -> Result<Digest, StoreError> {
        self.down()?;
        if take_one(&self.fail_pointers) {
            return Err(StoreError::Unavailable("fake pointer failure".to_string()));
        }
        let addr = Digest::of_parts(&[b"ptr", &owner_seed]);
        self.with(|s| {
            s.pointers.insert(addr, target);
            s.pointer_writes.push(target);
        });
        if take_one(&self.lose_pointer_answers) {
            return Err(StoreError::Unavailable(
                "fake: the Pointer landed, its answer was lost".to_string(),
            ));
        }
        Ok(addr)
    }
    async fn pointer_get(&self, pointer: Digest) -> Result<Option<Digest>, StoreError> {
        self.down()?;
        Ok(self.with(|s| s.pointers.get(&pointer).copied()))
    }
    async fn put_public_paid(&self, bytes: Vec<u8>) -> Result<(Digest, Paid), PaidError> {
        let paid = self.charge(bytes.len())?;
        // Like Autonomi: paid first, then stored; a failure after paying
        // reports what was paid.
        match self.put_public(bytes).await {
            Ok(a) => Ok((a, paid)),
            Err(error) => Err(PaidError { error, paid }),
        }
    }
    async fn put_private_paid(&self, sealed: SealedBlob) -> Result<(Vec<u8>, Paid), PaidError> {
        let paid = self.charge(sealed.as_bytes().len())?;
        match self.put_private(sealed).await {
            Ok(_) if self.lose_private_answers.load(Ordering::SeqCst) > 0 => {
                self.lose_private_answers.fetch_sub(1, Ordering::SeqCst);
                Err(PaidError {
                    error: StoreError::Unavailable("answer lost after storing".to_string()),
                    paid,
                })
            }
            Ok(m) => Ok((m, paid)),
            Err(error) => Err(PaidError { error, paid }),
        }
    }
    async fn pointer_publish_paid(
        &self,
        owner_seed: [u8; 32],
        target: Digest,
    ) -> Result<(Digest, Paid), PaidError> {
        let paid = self.charge(64)?;
        match self.pointer_publish(owner_seed, target).await {
            Ok(a) => Ok((a, paid)),
            Err(error) => Err(PaidError { error, paid }),
        }
    }
    fn pointer_address(&self, owner_seed: [u8; 32]) -> Option<Digest> {
        Some(Digest::of_parts(&[b"ptr", &owner_seed]))
    }
    fn payer_address(&self) -> Option<String> {
        Some(
            self.with(|s| s.payer.clone())
                .unwrap_or_else(|| SPONSOR.to_string()),
        )
    }
    async fn balances(&self) -> Result<Balances, StoreError> {
        Ok(self.with(|s| s.sponsor).unwrap_or(Balances {
            tokens_atto: u128::MAX,
            gas_wei: u128::MAX,
        }))
    }
    fn payment_under_way(&self) -> bool {
        self.paying.load(Ordering::SeqCst)
    }
    fn payments_recorded(&self) {
        self.unrecorded.store(0, Ordering::SeqCst);
    }
    fn payments_unrecorded(&self, _why: &str) {
        if self.unrecorded.swap(0, Ordering::SeqCst) > 0 {
            self.unrecorded_halts.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[derive(Default)]
pub struct FakeForgeInner {
    pub repos: HashMap<u64, (RepoInfo, PathBuf)>,
    pub statuses: Vec<(String, String, String, String)>,
    /// Release attachments by repository id, with their bytes.
    pub assets: HashMap<u64, Vec<(ReleaseAsset, Vec<u8>)>>,
    /// Attachment downloads served.
    pub downloads: usize,
    /// Permanent account ids by current name (empty: the forge has none).
    pub ids: HashMap<String, u64>,
    /// Lookups by id (`repo_by_id`) answered, per repository.
    pub lookups: HashMap<u64, usize>,
    /// `(id, n)`: the repository turns private as its `n`th lookup (counted
    /// in `lookups`) is answered.
    pub private_at_lookup: Option<(u64, usize)>,
    /// Anonymous looks (`public_head`) answered.
    pub head_looks: usize,
    /// Called with the number of each anonymous look before it is answered:
    /// a test changes the world there (`Err`: the forge fails that look).
    pub on_head_look: Option<HeadHook>,
}

/// See [`FakeForgeInner::on_head_look`].
pub type HeadHook = Arc<dyn Fn(usize, &mut RepoInfo) -> Result<(), ForgeError> + Send + Sync>;

#[derive(Clone, Default)]
pub struct FakeForge {
    pub inner: Arc<Mutex<FakeForgeInner>>,
}

impl FakeForge {
    pub fn with<T>(&self, f: impl FnOnce(&mut FakeForgeInner) -> T) -> T {
        match self.inner.lock() {
            Ok(mut g) => f(&mut g),
            Err(_) => fail("forge lock poisoned"),
        }
    }
    pub fn add(&self, id: u64, full_name: &str, private: bool, source: &Path) {
        let info = RepoInfo {
            id,
            full_name: full_name.to_string(),
            private,
            default_branch: "main".to_string(),
        };
        self.with(|f| f.repos.insert(id, (info, source.to_path_buf())));
    }
}

impl ForgeApi for FakeForge {
    fn instance_id(&self) -> String {
        "test-forge".to_string()
    }
    async fn account_id(&self, login: &str) -> Result<Option<u64>, ForgeError> {
        Ok(self.with(|f| f.ids.get(login).copied()))
    }
    async fn release_assets(&self, info: &RepoInfo) -> Result<Vec<ReleaseAsset>, ForgeError> {
        Ok(self.with(|f| {
            f.assets
                .get(&info.id)
                .map(|v| v.iter().map(|(a, _)| a.clone()).collect())
                .unwrap_or_default()
        }))
    }
    async fn download_asset(
        &self,
        info: &RepoInfo,
        asset: &ReleaseAsset,
        max_bytes: u64,
    ) -> Result<Vec<u8>, ForgeError> {
        self.with(|f| {
            f.downloads += 1;
            f.assets
                .get(&info.id)
                .and_then(|v| v.iter().find(|(a, _)| a.uuid == asset.uuid))
                .map(|(_, b)| b.clone())
                .filter(|b| b.len() as u64 <= max_bytes)
        })
        .ok_or(ForgeError::NotFound)
    }
    async fn repo_by_id(&self, id: u64) -> Result<RepoInfo, ForgeError> {
        self.with(|f| {
            let n = f.lookups.entry(id).or_default();
            *n += 1;
            let n = *n;
            if f.private_at_lookup == Some((id, n)) {
                if let Some((info, _)) = f.repos.get_mut(&id) {
                    info.private = true;
                }
            }
            f.repos.get(&id).map(|(i, _)| i.clone())
        })
        .ok_or(ForgeError::NotFound)
    }
    async fn public_head(&self, info: &RepoInfo) -> Result<Option<PublicHead>, ForgeError> {
        let looked = self.with(|f| {
            f.head_looks += 1;
            let n = f.head_looks;
            let hook = f.on_head_look.clone();
            match (hook, f.repos.get_mut(&info.id)) {
                (Some(h), Some((repo, _))) => h(n, repo),
                _ => Ok(()),
            }
        });
        looked?;
        let Some((current, path)) = self.with(|f| f.repos.get(&info.id).cloned()) else {
            return Ok(None);
        };
        if current.private {
            return Ok(None);
        }
        let branch = current.default_branch.clone();
        let tip = Git::new(&path)
            .run_text(&[
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/heads/{branch}"),
            ])
            .ok();
        Ok(Some(PublicHead {
            id: current.id,
            full_name: current.full_name,
            branch,
            tip,
        }))
    }
    fn git_source(&self, info: &RepoInfo) -> Result<RemoteSource, ForgeError> {
        self.with(|f| {
            f.repos
                .get(&info.id)
                .map(|(_, p)| RemoteSource::local_fixture(p))
        })
        .ok_or(ForgeError::NotFound)
    }
    async fn permission(
        &self,
        _caller_token: &str,
        _full_name: &str,
    ) -> Result<Permission, ForgeError> {
        Ok(Permission::Read)
    }
    async fn post_status(
        &self,
        full_name: &str,
        sha: &str,
        state: &str,
        description: &str,
    ) -> Result<(), ForgeError> {
        self.with(|f| {
            f.statuses.push((
                full_name.to_string(),
                sha.to_string(),
                state.to_string(),
                description.to_string(),
            ))
        });
        Ok(())
    }
}

pub struct Rig {
    pub state_dir: PathBuf,
    pub store: FakeStore,
    pub forge: FakeForge,
    pub key: ArchiveKey,
    pub archiver: Archiver<FakeStore, FakeForge>,
    /// Public archives kept in clear (see [`plaintext_config`]): kept across
    /// restarts.
    pub plaintext: bool,
}

/// The recovery root every test rig uses (the product loads the operator's).
pub fn test_root() -> RecoveryRoot {
    RecoveryRoot::from_bytes([9; 32])
}

/// The archiver's configuration as the product runs it: every archive
/// sealed, with a recovery root.
pub fn config(state_dir: PathBuf) -> ArchiverConfig {
    let mut cfg = ArchiverConfig::new(state_dir);
    cfg.recovery_root = Some(test_root());
    cfg
}

/// A configuration that keeps public archives in clear, as archives made
/// before sealing became the rule are. Tests that read a public archive's
/// datamaps or restore one of its older versions from the store use it.
pub fn plaintext_config(state_dir: PathBuf) -> ArchiverConfig {
    let mut cfg = ArchiverConfig::new(state_dir);
    cfg.seal_all = false;
    cfg
}

impl Rig {
    pub fn new(label: &str) -> Self {
        Self::make(label, None, false)
    }

    /// A rig whose public archives are kept in clear (older archives).
    pub fn plaintext(label: &str) -> Self {
        Self::make(label, None, true)
    }

    /// A rig whose byte budget is `budget` (the segment cap is a quarter of it).
    pub fn with_budget(label: &str, budget: u64) -> Self {
        Self::make(label, Some(budget), false)
    }

    /// [`Rig::with_budget`] keeping public archives in clear.
    pub fn plaintext_with_budget(label: &str, budget: u64) -> Self {
        Self::make(label, Some(budget), true)
    }

    fn make(label: &str, budget: Option<u64>, plaintext: bool) -> Self {
        let state_dir = fresh_dir(label).join("state");
        let mut cfg = if plaintext {
            plaintext_config(state_dir)
        } else {
            config(state_dir)
        };
        if let Some(b) = budget {
            cfg.budget_bytes = b;
        }
        Self::with_config(cfg, FakeStore::default(), FakeForge::default())
    }

    /// A sealed rig on an existing state dir, store and forge.
    pub fn at(state_dir: PathBuf, store: FakeStore, forge: FakeForge) -> Self {
        Self::with_config(config(state_dir), store, forge)
    }

    /// [`Rig::at`] in the given mode (`plaintext`: public archives in clear).
    pub fn at_mode(
        state_dir: PathBuf,
        store: FakeStore,
        forge: FakeForge,
        plaintext: bool,
    ) -> Self {
        let cfg = if plaintext {
            plaintext_config(state_dir)
        } else {
            config(state_dir)
        };
        Self::with_config(cfg, store, forge)
    }

    pub fn with_config(cfg: ArchiverConfig, store: FakeStore, forge: FakeForge) -> Self {
        let state_dir = cfg.state_dir.clone();
        let plaintext = !cfg.seal_all;
        let key = ArchiveKey::from_seed([5; 32]);
        let archiver = Archiver::open(cfg, key.clone(), store.clone(), forge.clone())
            .unwrap_or_else(|e| fail(&format!("open archiver: {e}")));
        Self {
            state_dir,
            store,
            forge,
            key,
            archiver,
            plaintext,
        }
    }

    /// Simulate an archiver restart (same state dir, store, forge and mode).
    pub fn restart(self) -> Self {
        // Drop the old archiver first: it holds the exclusive state-dir lock.
        let Rig {
            state_dir,
            store,
            forge,
            archiver,
            plaintext,
            ..
        } = self;
        drop(archiver);
        Self::at_mode(state_dir, store, forge, plaintext)
    }

    /// An archiver restart that keeps the rig's own configuration.
    pub fn restart_with(self, cfg: ArchiverConfig) -> Self {
        let Rig {
            store,
            forge,
            archiver,
            ..
        } = self;
        drop(archiver);
        Self::with_config(cfg, store, forge)
    }
}

/// Take one from `counter` when it is above zero (whether one was taken).
fn take_one(counter: &AtomicUsize) -> bool {
    let mut n = counter.load(Ordering::SeqCst);
    while n > 0 {
        match counter.compare_exchange(n, n.saturating_sub(1), Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(current) => n = current,
        }
    }
    false
}
