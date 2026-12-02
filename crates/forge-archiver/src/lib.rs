//! Archiver sidecar core: durable change generations, persisted job
//! phases with frozen bytes, head compare-and-swap + outbox in one transaction,
//! a serialized Pointer worker that only ever publishes the current head, and
//! recovery cards.
//!
//! Concurrency: one archiver process per state directory (an exclusive lock
//! file), and within it one job/publication at a time per archive (an async
//! lock), at most 2 jobs and 2 cold downloads archiver-wide.

pub mod budget;
pub mod db;
pub mod forge_api;
pub mod payments;
pub mod policy;
pub mod public_zip;
pub mod recovery;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use forge_archive::git::GitError;
use forge_archive::mirror::{
    cold_bytes, tree_bytes, Advertisement, Mirror, RemoteSource, Snapshot, DEFAULT_MAX_MIRROR_BYTES,
};
use forge_archive::pipeline::{
    build_segment_capped, compaction, concatenated_run, fitting_part, next_manifest, prepare,
    replaced_run, segment_measure, uncovered_retained, ArchiveContext, BuiltSegment, PipelineError,
    Prepared, HEADER_LINE_BYTES, WALK_OUTPUT_CAP,
};
use forge_archive::restore::check_segment_bytes;
use forge_core::archive_id::archive_id;
use forge_core::digest::{Digest, Oid};
use forge_core::envelope::{canonical, open_manifest, seal_manifest, Opened, MAX_PAYLOAD_BYTES};
use forge_core::keys::ArchiveKey;
use forge_core::manifest::{
    valid_ref_name, ForgeInfo, Manifest, RefEntry, SegmentDesc, Visibility, MAX_FULL_NAME_BYTES,
    MAX_SEGMENTS,
};
use forge_core::pieces::{piece_len, verify_piece};
use forge_core::private::{
    derived_nonce, new_seal_nonce, open_private, open_record, seal_private_with_nonce, seal_record,
    PrivateKey, RecoveryRoot, SEAL_NONCE_LEN,
};
use forge_core::store::{Balances, ImmutableStore, Paid, PaidError, StoreError};
use forge_core::ticket::{TicketClaims, TicketError};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard, Semaphore};

use crate::budget::{ByteBudget, Reservation, DEFAULT_BUDGET_BYTES};
pub use crate::db::{ArchiveCounters, ArtifactRow, PublicZipRow, Totals};
use crate::db::{
    ArchiveHolds, ArchiveRowRaw, Commit, Db, DbError, JobRow, PushReservation, SegmentRow,
};
use crate::forge_api::{valid_uuid, ForgeApi, ForgeError, ReleaseAsset, RepoInfo};
use crate::payments::{
    archive_bound, archive_full, chunks_paid, decide, gas_estimate, history_capacity,
    interim_bound, manifest_growth, over_limits, over_push_limits, pack_bound, record_bytes,
    Decision, Means, Observed, PaidBy, PaymentRow, PushLimits, PushNeeds, Work,
    MANIFEST_MARGIN_BYTES, MAX_ARTIFACTS, MAX_SEGMENTS_LISTED, MIN_GAS_WEI, RECORD_NAME_BYTES,
};
use crate::policy::ArchivePolicy;
use crate::public_zip::{
    reader_error, zip_commit, zip_name, SnapshotSource, ZipProblem, ZipRequest, ZipTarget,
    PUBLIC_ZIP, PUBLIC_ZIP_AUTO_OUTBOX, PUBLIC_ZIP_OUTBOX, ZIP_DEADLINE,
};
pub use crate::recovery::{
    RecordArtifact, RecordManifest, RecordSegment, RecoveryCard, RecoveryRecord,
    RECOVERY_RECORD_SCHEMA,
};

/// Largest segment cache (plaintext bundles) kept on disk.
pub const MAX_CACHE_BYTES: u64 = 1024 * 1024 * 1024;
/// Largest quarantine kept on disk; beyond it the archiver fails closed.
pub const MAX_QUARANTINE_BYTES: u64 = 1024 * 1024 * 1024;
const POINTER_SEED_DOMAIN: &[u8] = b"autonomi-forge/pointer-seed/v1\0";
const PENDING_REFS: &str = "refs/archive/pending/";

/// Largest release attachment stored (the forge's attachment limit is 64 MiB).
pub const MAX_ARTIFACT_BYTES: u64 = 64 * 1024 * 1024;
/// How long an account name's check against the forge's ids is trusted.
const ACCOUNT_CHECK_SECS: u64 = 30;

/// Domain of a release attachment's derived sealing nonce.
const ARTIFACT_NONCE_DOMAIN: &[u8] = b"autonomi-forge/artifact-nonce/v1";

/// Most release attachments one [`Archiver::sync_artifacts`] call stores.
pub const ARTIFACTS_PER_PASS: usize = 4;

/// Where the archiver keeps its state.
#[derive(Debug, Clone)]
pub struct ArchiverConfig {
    /// State directory (DB, mirrors, pending, cache, quarantine, recovery cards).
    pub state_dir: PathBuf,
    /// In-process byte budget.
    pub budget_bytes: u64,
    /// Sponsored archiving budget of an account no admin set one for (atto).
    pub sponsor_budget_atto: u128,
    /// Upload limits of an account that set none of its own.
    pub push_limits: PushLimits,
    /// Where an account raises its upload limits (the archive's account
    /// page), named when a push is over them; empty: named in words only.
    pub account_page: String,
    /// How long an admission refused only for a budget that pushes still
    /// being archived hold waits for them to settle (default 60 s; the forge's
    /// hook waits up to 100 s for an answer).
    pub held_budget_wait: Duration,
    /// Prices a known price is never used below
    /// ([`payments::DEVNET_PRICE_FLOOR`] on the devnet; none by default).
    pub price_floor: Observed,
    /// The most bytes a repository's mirror may hold (256 MiB; tests set
    /// less to reach its limits with small fixtures).
    pub mirror_max_bytes: u64,
    /// Seal every new archive, public repositories' too (the default): a
    /// repository can then change visibility at any time without its history
    /// ever being stored in clear. `false` keeps public archives in clear
    /// (readable by anyone holding their address), as archives made before
    /// sealing became the rule are; a public archive whose repository turns
    /// private is then frozen.
    pub seal_all: bool,
    /// The operator's recovery root: with it, every sealed archive's Pointer
    /// leads to a recovery record (sealed under it) that rebuilds the archive
    /// from Autonomi without `archive.db`. `None`: sealed archives publish no
    /// Pointer and need `archive.db` to be read.
    pub recovery_root: Option<RecoveryRoot>,
    /// A change of pull-request heads alone waits this long after the
    /// archive's last version before it is archived (a push takes it with
    /// it at once). Gitea writes them for anyone who can read the
    /// repository and opens a pull request, and the owner pays for each
    /// version: they are archived at most this often.
    pub pull_batch_secs: u64,
}

/// Default sponsored budget per account: 10 tokens.
pub const DEFAULT_SPONSOR_BUDGET_ATTO: u128 = 10 * payments::UNIT;

/// How long an attachment whose download failed waits before it is tried
/// again.
const ARTIFACT_RETRY_SECS: u64 = 3600;

/// Packs a mirror may hold before it is consolidated into one.
const MAX_MIRROR_PACKS: usize = 16;

/// Default of [`ArchiverConfig::pull_batch_secs`]: an hour.
pub const DEFAULT_PULL_BATCH_SECS: u64 = 3600;

impl ArchiverConfig {
    /// Defaults for `state_dir`.
    #[must_use]
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            state_dir,
            budget_bytes: DEFAULT_BUDGET_BYTES,
            sponsor_budget_atto: DEFAULT_SPONSOR_BUDGET_ATTO,
            push_limits: PushLimits::default(),
            account_page: String::new(),
            held_budget_wait: HELD_BUDGET_WAIT,
            price_floor: Observed::default(),
            mirror_max_bytes: DEFAULT_MAX_MIRROR_BYTES,
            seal_all: true,
            recovery_root: None,
            pull_batch_secs: DEFAULT_PULL_BATCH_SECS,
        }
    }
}

/// Archives an account view lists spending for (the newest first; the rest
/// counted).
pub const ACCOUNT_MAX_ARCHIVES: usize = 100;

/// What an account sees about paying for archiving ([`Archiver::account_view`]).
#[derive(Debug, Clone)]
pub struct AccountView {
    /// Forge login.
    pub login: String,
    /// Sponsored budget (atto).
    pub budget_atto: u128,
    /// Whether it is the archiver's default (no admin set one).
    pub budget_is_default: bool,
    /// Its upload limits (its own, or the defaults).
    pub push_limits: PushLimits,
    /// Which of them are the defaults: tokens, gas.
    pub push_limits_default: (bool, bool),
    /// The default upload limits.
    pub default_push_limits: PushLimits,
    /// What the sponsor paid for this account.
    pub sponsored: Totals,
    /// Spending per archive: id, last known name, totals (the
    /// [`ACCOUNT_MAX_ARCHIVES`] archives with the newest payments).
    pub per_archive: Vec<(String, Option<String>, Totals)>,
    /// How many archives the account paid for in all.
    pub archives_total: usize,
    /// The newest payments.
    pub payments: Vec<PaymentRow>,
}

/// Who pays for one repository's archive, and what it cost so far.
#[derive(Debug, Clone)]
pub struct RepoPayment {
    /// The owner (the account charged).
    pub owner: String,
    /// Who pays the next writes (the archiver's wallet).
    pub paid_by: PaidBy,
    /// The owner's sponsored budget (atto).
    pub budget_atto: u128,
    /// What is left of it.
    pub remaining_atto: u128,
    /// What this archive's writes cost so far.
    pub repo: Totals,
}

/// Persisted job phases; a crash after any of them resumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Snapshot frozen (objects retained by pending refs), nothing built yet.
    Snapshotted,
    /// Segment built into durable pending storage.
    Built,
    /// Segment stored (address/datamap known).
    SegmentStored,
    /// Manifest envelope signed and persisted.
    ManifestSigned,
    /// Manifest stored (address known).
    ManifestStored,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Snapshotted => "snapshotted",
            Self::Built => "built",
            Self::SegmentStored => "segment_stored",
            Self::ManifestSigned => "manifest_signed",
            Self::ManifestStored => "manifest_stored",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        match name {
            "snapshotted" => Some(Self::Snapshotted),
            "built" => Some(Self::Built),
            "segment_stored" => Some(Self::SegmentStored),
            "manifest_signed" => Some(Self::ManifestSigned),
            "manifest_stored" => Some(Self::ManifestStored),
            _ => None,
        }
    }
}

/// Test/failure-injection hooks.
#[derive(Clone, Default)]
pub struct Hooks {
    /// Stop with [`JobError::Crashed`] right after persisting this phase.
    pub crash_after: Option<Phase>,
    /// Called once the snapshot is frozen (simulates a concurrent push).
    pub after_snapshot: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Lifecycle state of an archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ArchiveState {
    /// Archiving normally.
    Active,
    /// Stopped until an operator acts (visibility change).
    Frozen,
    /// Repository deleted in the forge.
    Tombstoned,
}

/// Public view of an archive row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchiveStatus {
    /// Archive id.
    pub archive_id: String,
    /// Forge repo id.
    pub forge_repo_id: u64,
    /// Last known name.
    pub full_name: Option<String>,
    /// `public` / `private`.
    pub visibility: Option<String>,
    /// Lifecycle.
    pub state: ArchiveState,
    /// Change generation.
    pub change_gen: u64,
    /// Clean generation.
    pub clean_gen: u64,
    /// Head version.
    pub head_version: u64,
    /// Pointer address, once published.
    pub pointer_address: Option<String>,
    /// Last error.
    pub last_error: Option<String>,
    /// Lag: push accepted (its hook call received).
    pub push_seen_at: Option<u64>,
    /// Lag: manifest committed.
    pub archived_at: Option<u64>,
    /// Lag: Pointer updated (recovery-discoverable).
    pub discoverable_at: Option<u64>,
    /// Version the Pointer targets (what DB-loss recovery would find).
    pub discoverable_version: Option<u64>,
    /// Since when changes have waited to be archived.
    pub backlog_since: Option<u64>,
    /// Since when the Pointer has been behind the head.
    pub pointer_pending_since: Option<u64>,
}

/// Archiver construction failures.
#[derive(Debug, thiserror::Error)]
pub enum ArchiverError {
    /// DB failure.
    #[error(transparent)]
    Db(#[from] DbError),
    /// Filesystem failure.
    #[error("io: {0}")]
    Io(String),
    /// Unknown archive.
    #[error("unknown archive {0}")]
    Unknown(String),
    /// Autonomi could not provide (or verify) committed bytes.
    #[error("store: {0}")]
    Store(#[from] StoreError),
}

/// Job failures.
#[derive(Debug, Clone, thiserror::Error)]
pub enum JobError {
    /// Failure injection fired.
    #[error("crashed after {0:?}")]
    Crashed(Phase),
    /// Store failure (retryable when `Unavailable`).
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Forge failure.
    #[error("forge: {0}")]
    Forge(String),
    /// Git/pipeline failure (retryable).
    #[error("pipeline: {0}")]
    Pipeline(String),
    /// The snapshot can never be archived (unsupported shape or over a limit);
    /// the generation is closed so a newer push can proceed.
    #[error("unsupported snapshot: {0}")]
    Unsupported(String),
    /// Archive frozen (visibility change).
    #[error("frozen: {0}")]
    Frozen(String),
    /// Repository deleted.
    #[error("tombstoned")]
    Tombstoned,
    /// DB failure.
    #[error(transparent)]
    Db(#[from] DbError),
    /// Head moved underneath the job.
    #[error("head compare-and-swap failed")]
    Conflict,
    /// Nothing archived for this repository yet (distinct from an archived
    /// manifest or segment that the store cannot provide just now).
    #[error("not archived yet")]
    NotArchived,
    /// Internal error.
    #[error("internal: {0}")]
    Internal(String),
}

/// Outbox run summary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct OutboxReport {
    /// Rows completed.
    pub done: usize,
    /// Rows that failed this time (they stay pending with backoff).
    pub failed: usize,
}

/// Plaintext segment bytes that keep their byte-budget reservation alive.
#[derive(Debug)]
pub struct Held {
    bytes: Vec<u8>,
    _reservation: Reservation,
}

impl Held {
    /// The bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Split into bytes and the reservation that still accounts for them.
    #[must_use]
    pub fn into_parts(self) -> (Vec<u8>, Reservation) {
        (self.bytes, self._reservation)
    }
}

/// Holds the reservation of the segment currently being applied during a
/// rehydration (replaced on each segment, after the previous bytes are dropped).
type ReservationSlot = Arc<Mutex<Option<Reservation>>>;

#[derive(Debug, Serialize, Deserialize)]
struct SnapshotJson {
    head: String,
    refs: Vec<RefEntry>,
    /// Retained history to archive (absent in jobs saved before retention).
    #[serde(default)]
    retained: Vec<Oid>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StatusPayload {
    forge_repo_id: u64,
    sha: String,
    state: String,
    description: String,
}

#[derive(Debug, Clone)]
struct Dirs {
    mirrors: PathBuf,
    pending: PathBuf,
    cache: PathBuf,
    quarantine: PathBuf,
    recovery: PathBuf,
    evicted: PathBuf,
    /// Read-only repositories rebuilt from verified segments (agent read API).
    views: PathBuf,
    /// Hot cache of committed manifest envelopes (disposable: Autonomi holds them).
    manifests: PathBuf,
}

/// Where the bytes this process served came from (since it started).
#[derive(Debug, Default)]
struct Sources {
    manifest_cache: AtomicU64,
    manifest_store: AtomicU64,
    segment_cache: AtomicU64,
    segment_store: AtomicU64,
}

/// Snapshot of the source counters: reads answered by the local hot cache versus
/// fetched from Autonomi since this archiver process started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SourceCounts {
    /// Manifest envelopes read from the hot manifest cache.
    pub manifests_from_cache: u64,
    /// Manifest envelopes fetched from Autonomi.
    pub manifests_from_autonomi: u64,
    /// Segments read from the hot segment cache.
    pub segments_from_cache: u64,
    /// Segments fetched from Autonomi.
    pub segments_from_autonomi: u64,
}

type LockMap = Mutex<HashMap<Digest, Arc<AsyncMutex<()>>>>;

enum BuildOutcome {
    Built(Option<SegmentDesc>),
    /// A segment for a version of its own that keeps the head's refs: part of
    /// a change too large for one segment, or a compaction of leading
    /// segments. The change itself follows in the next job.
    Interim(SegmentDesc),
    MissingObjects,
}

enum CacheSource<'a> {
    Bytes(&'a [u8]),
    Rename(&'a Path),
}

/// A public zip being built or uploaded, as a file of the archiver's own:
/// removed when the attempt ends, whatever happened (a stopped archiver's
/// are removed at its next start).
struct StagedZip(PathBuf);

impl Drop for StagedZip {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// `path` made absolute against the working directory.
fn absolute(path: &Path) -> Result<PathBuf, JobError> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    std::env::current_dir()
        .map(|d| d.join(path))
        .map_err(|e| JobError::Internal(format!("working directory: {e}")))
}

/// The key a public zip's reservation is held under (apart from the same
/// archive's release attachments, paid by another worker).
fn zip_slot(hex: &str) -> String {
    format!("{hex}/public-zip")
}

/// Test-only callback (see [`Archiver::set_view_hook`]).
pub type ViewHook = Arc<dyn Fn() + Send + Sync>;

/// Most bytes one segment build can hold (bundle buffer + pack output).
const BUILD_RESERVATION: u64 = 2 * forge_core::manifest::MAX_SEGMENT_BYTES;

/// Paid writes of one step whose results the archiver has not durably
/// recorded yet. Dropped without [`Unrecorded::recorded`] (an error, a
/// cancelled job), it tells the store, which stops paying when it guards its
/// spending: a retry would pay again for what was stored.
///
/// The store keeps one marker for "paid, not yet recorded": one step at a
/// time holds the archiver's pay turn, from its first payment to its record
/// (two workers pay: the archive's and the public zips').
struct Unrecorded<'a, S: ImmutableStore> {
    store: &'a S,
    done: bool,
    _turn: AsyncMutexGuard<'a, ()>,
}

impl<'a, S: ImmutableStore> Unrecorded<'a, S> {
    fn new(store: &'a S, turn: AsyncMutexGuard<'a, ()>) -> Self {
        Self {
            store,
            done: false,
            _turn: turn,
        }
    }

    /// What the step's paid writes stored is in the database.
    fn recorded(mut self) {
        self.done = true;
        self.store.payments_recorded();
    }
}

impl<S: ImmutableStore> Drop for Unrecorded<'_, S> {
    fn drop(&mut self) {
        if !self.done {
            self.store.payments_unrecorded(
                "an error or a stop came between its paid writes and their record",
            );
        }
    }
}

struct Inner<S, F> {
    db: Db,
    store: S,
    forge: F,
    key: ArchiveKey,
    dirs: Dirs,
    budget: ByteBudget,
    archive_locks: LockMap,
    download_locks: LockMap,
    view_locks: LockMap,
    /// Archive -> payload SHA-256 of the manifest its view repository holds.
    view_ready: Mutex<HashMap<Digest, Digest>>,
    /// Bumped (under the `view_ready` lock) each time the views are evicted: a
    /// rebuild that started before an eviction must not publish its view.
    view_epoch: AtomicU64,
    /// Test only: called after a view is hydrated, before it is published.
    view_hook: Mutex<Option<ViewHook>>,
    jobs: Semaphore,
    cold_downloads: Semaphore,
    /// Cold manifest downloads at once. Separate from `cold_downloads`: a
    /// segment download holding one of those permits may need a manifest, so
    /// sharing them could deadlock. It also bounds manifest memory (two
    /// envelopes and their decryption at a time).
    cold_manifests: Semaphore,
    disk: Mutex<(u64, u64)>,
    quarantine_seq: AtomicU64,
    outbox_newest_first: AtomicBool,
    sources: Sources,
    /// One push admission at a time (its reservation is written before the
    /// next one reads the reservations).
    admit_lock: AsyncMutex<()>,
    /// History bounds per archive, for its head version (see `history_bound`).
    history_bounds: Mutex<HashMap<Digest, (u64, u64, u64)>>,
    /// Evictions of local caches (a sequence lock: odd while one runs). An
    /// admission measuring a mirror retries when it changed meanwhile.
    evictions: AtomicU64,
    sponsor_budget_atto: u128,
    push_limits: PushLimits,
    account_page: String,
    held_budget_wait: Duration,
    price_floor: Observed,
    mirror_max_bytes: u64,
    seal_all: bool,
    recovery_root: Option<RecoveryRoot>,
    pull_batch_secs: u64,
    /// Archives whose history one first fetch cannot take, with the forge's
    /// refs when that was found (not fetched again until they change).
    too_big: Mutex<HashMap<Digest, Advertisement>>,
    /// When an operator last asked for every batched change at once
    /// ([`Archiver::flush_batched`]; Unix seconds, 0: never).
    flushed_at: AtomicU64,
    /// When each account name was last checked against the forge's ids.
    account_checks: Mutex<HashMap<String, Instant>>,
    /// One account check (and the rename or setting aside it may do) at a
    /// time: two at once could move one account twice.
    account_lock: AsyncMutex<()>,
    /// Reservations held for release-attachment writes, by archive.
    unadmitted: Mutex<HashMap<String, Vec<i64>>>,
    /// Archives whose release attachments are not being stored: since when
    /// (Unix seconds) and the latest reason (for health).
    artifact_problems: Mutex<HashMap<String, (u64, String)>>,
    /// One paid step at a time, from its payment to its record (see
    /// [`Unrecorded`]).
    pay_turn: AsyncMutex<()>,
    /// The public zip the zip worker is on (archive, version asked for):
    /// shown as waiting until it ends, even once its row is settled (an
    /// automatic one turned off while it uploads).
    zip_running: Mutex<Option<(String, Option<u64>)>>,
    /// Attachments (by UUID) whose download failed, and when: tried again
    /// after an hour, so they never keep the others waiting.
    artifact_failures: Mutex<HashMap<String, Instant>>,
    /// Per archive, a sequence that is odd while its mirror is consolidated
    /// (an admission measuring that mirror meanwhile retries).
    consolidations: Mutex<HashMap<Digest, u64>>,
    /// Per archive, the retained objects a completed job found the archive
    /// covers (reachable from its tips): a reconcile pass that sees only
    /// those skips the job (rebuilt after a restart by one full job).
    covered_retained: Mutex<HashMap<Digest, BTreeSet<Oid>>>,
    _state_lock: File,
}

/// The archiver. Cheap to clone (shared state).
pub struct Archiver<S, F> {
    inner: Arc<Inner<S, F>>,
}

impl<S, F> Clone for Archiver<S, F> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// Seconds after which a reservation the forge never settled (it stopped
/// between admission and publication) is dropped, once its archive is clean.
const RESERVATION_STALE_SECS: u64 = 900;
/// How long an admission waits by default for pushes still being archived
/// to release the budget they hold (the forge's hook waits up to 100 s).
const HELD_BUDGET_WAIT: Duration = Duration::from_secs(60);
/// How often it looks again meanwhile.
const HELD_BUDGET_POLL: Duration = Duration::from_secs(1);

/// A change the forge asks to admit (see [`Archiver::admit`]).
#[derive(Debug, Clone, Copy)]
pub struct AdmissionAsk<'a> {
    /// The forge's repository id.
    pub repo_id: u64,
    /// Its `owner/name` now (as a manifest will carry it).
    pub full_name: &'a str,
    /// Its owner (who pays).
    pub owner: &'a str,
    /// Who makes the change: amounts are shown only to the owner.
    pub pusher: &'a str,
    /// Whether it is private now.
    pub private: bool,
    /// What the change brings.
    pub needs: PushNeeds,
}

/// The account a repository's archiving is charged to: its owner.
/// `name` cut to at most [`RECORD_NAME_BYTES`] bytes (on a character
/// boundary), as a recovery record keeps it.
fn record_name(mut name: String) -> String {
    if name.len() > RECORD_NAME_BYTES {
        let mut end = RECORD_NAME_BYTES;
        while end > 0 && !name.is_char_boundary(end) {
            end = end.saturating_sub(1);
        }
        name.truncate(end);
    }
    name
}

/// The prefix of the pull-request heads Gitea writes.
const PULL_PREFIX: &str = "refs/pull/";

/// Whether `snapshot` differs from the archived `manifest` only in its
/// pull-request heads (same HEAD, name, other refs, and no history retained).
fn only_pull_heads_changed(manifest: &Manifest, snapshot: &Snapshot, forge: &ForgeInfo) -> bool {
    let others = |refs: &[RefEntry]| -> Vec<(String, Oid)> {
        refs.iter()
            .filter(|r| !r.name.starts_with(PULL_PREFIX))
            .map(|r| (r.name.clone(), r.oid.clone()))
            .collect()
    };
    manifest.head == snapshot.head
        && manifest.forge.full_name == forge.full_name
        && snapshot.retained.is_empty()
        && manifest.refs != snapshot.refs
        && others(&manifest.refs) == others(&snapshot.refs)
}

fn owner_of(full_name: &str) -> String {
    full_name.split('/').next().unwrap_or_default().to_string()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

fn io(e: impl std::fmt::Display) -> ArchiverError {
    ArchiverError::Io(e.to_string())
}

fn internal(e: impl std::fmt::Display) -> JobError {
    JobError::Internal(e.to_string())
}

/// A head read failed: store failures stay store failures (retryable, and
/// reported as "Autonomi unavailable"), everything else is internal.
fn head_err(e: ArchiverError) -> JobError {
    match e {
        ArchiverError::Store(s) => JobError::Store(s),
        ArchiverError::Db(d) => JobError::Db(d),
        other => internal(other),
    }
}

fn json<T: Serialize>(v: &T) -> Result<String, JobError> {
    serde_json::to_string(v).map_err(internal)
}

fn from_json<T: for<'de> Deserialize<'de>>(s: &str) -> Result<T, JobError> {
    serde_json::from_str(s).map_err(internal)
}

fn pipeline(e: PipelineError) -> JobError {
    match e {
        PipelineError::VisibilityChanged => JobError::Frozen("visibility_changed".to_string()),
        PipelineError::Unsupported(m) => JobError::Unsupported(m),
        PipelineError::Limit(m) => JobError::Unsupported(format!("limit: {m}")),
        other => JobError::Pipeline(other.to_string()),
    }
}

fn forge_err(e: ForgeError) -> JobError {
    JobError::Forge(e.to_string())
}

fn dir_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.metadata().ok().map(|m| m.len()))
        .sum()
}

/// Write `bytes` to `path` atomically (temp file + rename).
/// Write `bytes` to `path` atomically and durably: the file is synced before
/// the rename and the directory after it, so a job that records the file as
/// built never outlives the file through a host crash.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp-{}-{}", std::process::id(), now()));
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// `len` bytes of `path` from `start`, or None (no such file, or shorter).
async fn read_range(path: &Path, start: u64, len: u64) -> Option<Vec<u8>> {
    let mut file = tokio::fs::File::open(path).await.ok()?;
    file.seek(SeekFrom::Start(start)).await.ok()?;
    let mut buf = vec![0; usize::try_from(len).ok()?];
    file.read_exact(&mut buf).await.ok()?;
    Some(buf)
}

fn lock_for(map: &LockMap, key: Digest) -> Arc<AsyncMutex<()>> {
    match map.lock() {
        Ok(mut g) => Arc::clone(g.entry(key).or_default()),
        Err(_) => Arc::new(AsyncMutex::new(())),
    }
}

impl<S, F> Archiver<S, F>
where
    S: ImmutableStore + Clone + 'static,
    F: ForgeApi + 'static,
{
    /// Open the archiver over `state_dir` (exclusive per state directory).
    ///
    /// # Errors
    /// Filesystem or DB errors, or another archiver holding the state directory.
    pub fn open(
        config: ArchiverConfig,
        key: ArchiveKey,
        store: S,
        forge: F,
    ) -> Result<Self, ArchiverError> {
        let base = config.state_dir;
        let dirs = Dirs {
            mirrors: base.join("mirrors"),
            pending: base.join("pending"),
            cache: base.join("cache"),
            quarantine: base.join("quarantine"),
            recovery: base.join("recovery"),
            evicted: base.join("evicted"),
            views: base.join("views"),
            manifests: base.join("manifest-cache"),
        };
        for d in [
            &base,
            &dirs.mirrors,
            &dirs.pending,
            &dirs.cache,
            &dirs.quarantine,
            &dirs.recovery,
            &dirs.evicted,
            &dirs.views,
            &dirs.manifests,
        ] {
            std::fs::create_dir_all(d).map_err(io)?;
        }
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(base.join("archiver.lock"))
            .map_err(io)?;
        // Wait briefly: a previous archiver process may still be exiting, and a
        // concurrently forked child can hold the lock description until exec.
        let mut attempt = 0;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(e) if attempt >= 100 => {
                    return Err(ArchiverError::Io(format!(
                        "another archiver holds {}: {e}",
                        base.display()
                    )));
                }
                Err(_) => {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
        }
        // Public zips a stopped archiver was building or uploading: built
        // again when retried.
        if let Ok(entries) = std::fs::read_dir(&dirs.pending) {
            for e in entries.flatten() {
                if e.file_name().to_string_lossy().ends_with(".public-zip") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        let db = Db::open(&base.join("archive.db"))?;
        let disk = (dir_bytes(&dirs.cache), dir_bytes(&dirs.quarantine));
        Ok(Self {
            inner: Arc::new(Inner {
                db,
                store,
                forge,
                key,
                dirs,
                budget: ByteBudget::new(config.budget_bytes),
                archive_locks: Mutex::new(HashMap::new()),
                download_locks: Mutex::new(HashMap::new()),
                view_locks: Mutex::new(HashMap::new()),
                view_ready: Mutex::new(HashMap::new()),
                view_epoch: AtomicU64::new(0),
                view_hook: Mutex::new(None),
                jobs: Semaphore::new(2),
                cold_downloads: Semaphore::new(2),
                cold_manifests: Semaphore::new(2),
                disk: Mutex::new(disk),
                quarantine_seq: AtomicU64::new(0),
                outbox_newest_first: AtomicBool::new(false),
                sources: Sources::default(),
                admit_lock: AsyncMutex::new(()),
                history_bounds: Mutex::new(HashMap::new()),
                evictions: AtomicU64::new(0),
                sponsor_budget_atto: config.sponsor_budget_atto,
                push_limits: config.push_limits,
                account_page: config.account_page.clone(),
                held_budget_wait: config.held_budget_wait,
                price_floor: config.price_floor,
                mirror_max_bytes: config.mirror_max_bytes,
                seal_all: config.seal_all,
                recovery_root: config.recovery_root,
                pull_batch_secs: config.pull_batch_secs,
                flushed_at: AtomicU64::new(0),
                too_big: Mutex::new(HashMap::new()),
                account_checks: Mutex::new(HashMap::new()),
                account_lock: AsyncMutex::new(()),
                unadmitted: Mutex::new(HashMap::new()),
                artifact_problems: Mutex::new(HashMap::new()),
                pay_turn: AsyncMutex::new(()),
                zip_running: Mutex::new(None),
                artifact_failures: Mutex::new(HashMap::new()),
                consolidations: Mutex::new(HashMap::new()),
                covered_retained: Mutex::new(HashMap::new()),
                _state_lock: lock,
            }),
        })
    }

    /// The store (for counters / serving).
    #[must_use]
    pub fn store(&self) -> &S {
        &self.inner.store
    }

    /// The forge adapter.
    #[must_use]
    pub fn forge(&self) -> &F {
        &self.inner.forge
    }

    /// The archive signing key's public half.
    #[must_use]
    pub fn public_key(&self) -> forge_core::keys::ArchivePublicKey {
        self.inner.key.public()
    }

    /// The archive id for a forge repository id.
    #[must_use]
    pub fn archive_id_for(&self, repo_id: u64) -> Digest {
        archive_id(&self.inner.forge.instance_id(), repo_id)
    }

    /// Remember that the archive covers `retained` (called only when a job
    /// found none of them missing).
    fn note_covered_retained(&self, aid: &Digest, retained: Vec<Oid>) {
        if let Ok(mut m) = self.inner.covered_retained.lock() {
            if m.len() > 100_000 {
                m.clear();
            }
            m.insert(*aid, retained.into_iter().collect());
        }
    }

    fn consolidation_seq(&self, aid: &Digest) -> u64 {
        self.inner
            .consolidations
            .lock()
            .ok()
            .and_then(|m| m.get(aid).copied())
            .unwrap_or(0)
    }

    fn consolidation_step(&self, aid: &Digest) {
        if let Ok(mut m) = self.inner.consolidations.lock() {
            let n = m.entry(*aid).or_insert(0);
            *n = n.wrapping_add(1);
        }
    }

    /// Every archive's next version takes the changes waiting for a batch
    /// (pull-request heads), once: for an operator about to rely on the
    /// archive matching the forge exactly (the restore proof). Callers bump
    /// the archives ([`Self::notify_push`]) for it to happen now.
    pub fn flush_batched(&self) {
        self.inner.flushed_at.store(now(), Ordering::SeqCst);
    }

    /// A settled push, the reconciler or an operator: bump the change generation. A
    /// job runs at once (a cheap no-op when nothing changed).
    ///
    /// # Errors
    /// DB errors.
    pub fn notify_push(&self, repo_id: u64) -> Result<Digest, ArchiverError> {
        let aid = self.archive_id_for(repo_id);
        self.inner
            .db
            .bump_generation(&aid.to_hex(), repo_id, now())?;
        Ok(aid)
    }

    /// What `aid` stored on Autonomi, counted from v1 (zeros for an unknown archive).
    ///
    /// # Errors
    /// DB errors.
    pub fn counters(&self, aid: &Digest) -> Result<ArchiveCounters, ArchiverError> {
        Ok(self.inner.db.counters(&aid.to_hex())?.unwrap_or_default())
    }

    /// The segment target of archive `aid` (set by a repository admin; see
    /// [`policy`]).
    ///
    /// # Errors
    /// DB errors, or a stored policy that no longer parses.
    pub fn policy(&self, aid: &Digest) -> Result<ArchivePolicy, ArchiverError> {
        match self.inner.db.policy(&aid.to_hex())? {
            None => Ok(ArchivePolicy::default()),
            Some(text) => ArchivePolicy::from_stored(&text).map_err(io),
        }
    }

    /// The branches and tags `source` advertises now (one `ls-remote`), run in
    /// archive `aid`'s mirror directory. The caller chooses whose credentials
    /// `source` carries.
    ///
    /// # Errors
    /// Git errors.
    pub async fn advertise(
        &self,
        aid: &Digest,
        source: RemoteSource,
    ) -> Result<Advertisement, JobError> {
        let path = self.mirror_path(aid);
        tokio::task::spawn_blocking(move || -> Result<Advertisement, JobError> {
            Mirror::open_or_init(&path)
                .map_err(|e| JobError::Pipeline(e.to_string()))?
                .advertisement(&source)
                .map_err(|e| JobError::Forge(format!("cannot read the repository: {e}")))
        })
        .await
        .map_err(internal)?
    }

    /// Store a validated segment target for `repo_id` and queue a job
    /// (set by a repository admin in the archive UI, and by tests).
    ///
    /// # Errors
    /// An invalid policy, or DB errors.
    pub fn set_policy(
        &self,
        repo_id: u64,
        policy: &ArchivePolicy,
    ) -> Result<Digest, ArchiverError> {
        policy
            .validate()
            .map_err(|e| ArchiverError::Io(e.to_string()))?;
        let aid = self.archive_id_for(repo_id);
        let text = if policy.is_default() {
            None
        } else {
            Some(serde_json::to_string(policy).map_err(io)?)
        };
        self.inner
            .db
            .set_policy(&aid.to_hex(), repo_id, text.as_deref(), now())?;
        Ok(aid)
    }

    /// Known archive ids.
    ///
    /// # Errors
    /// DB errors.
    pub fn archive_ids(&self) -> Result<Vec<Digest>, ArchiverError> {
        Ok(self
            .inner
            .db
            .archive_ids()?
            .iter()
            .filter_map(|h| Digest::parse(h).ok())
            .collect())
    }

    fn row(&self, aid: &Digest) -> Result<ArchiveRowRaw, ArchiverError> {
        self.inner
            .db
            .archive(&aid.to_hex())?
            .ok_or_else(|| ArchiverError::Unknown(aid.to_hex()))
    }

    fn job_row(&self, aid: &Digest) -> Result<ArchiveRowRaw, JobError> {
        self.row(aid).map_err(internal)
    }

    /// Status of an archive.
    ///
    /// # Errors
    /// Unknown archive or DB errors.
    pub fn archive_state(&self, aid: &Digest) -> Result<ArchiveStatus, ArchiverError> {
        let r = self.row(aid)?;
        let state = match r.state.as_str() {
            "frozen" => ArchiveState::Frozen,
            "tombstoned" => ArchiveState::Tombstoned,
            _ => ArchiveState::Active,
        };
        Ok(ArchiveStatus {
            archive_id: r.archive_id,
            forge_repo_id: r.forge_repo_id,
            full_name: r.full_name,
            visibility: r.visibility,
            state,
            change_gen: r.change_gen,
            clean_gen: r.clean_gen,
            head_version: r.head_version,
            pointer_address: r.pointer_address,
            last_error: r.last_error,
            push_seen_at: r.push_seen_at,
            archived_at: r.archived_at,
            discoverable_at: r.discoverable_at,
            discoverable_version: r.pointer_version,
            backlog_since: r.backlog_since,
            pointer_pending_since: r.pointer_pending_since,
        })
    }

    /// Record a hook request's nonce until `expires` (Unix seconds): `false`
    /// when it was seen before, also before a restart (a replay).
    ///
    /// # Errors
    /// DB errors.
    pub fn use_hook_nonce(&self, nonce: &str, expires: u64) -> Result<bool, ArchiverError> {
        Ok(self.inner.db.use_hook_nonce(nonce, expires, now())?)
    }

    /// Whether sealed archives publish recovery Pointers (a recovery root is
    /// configured).
    #[must_use]
    pub fn publishes_sealed_pointers(&self) -> bool {
        self.inner.recovery_root.is_some()
    }

    /// Committed head manifest, verified against our own key.
    ///
    /// # Errors
    /// DB errors or an unverifiable stored envelope.
    pub async fn head(&self, aid: &Digest) -> Result<Option<Opened>, ArchiverError> {
        let r = self.row(aid)?;
        if r.head_version == 0 {
            return Ok(None);
        }
        let Some(env) = self.manifest_envelope(aid, r.head_version).await? else {
            return Ok(None);
        };
        open_manifest(&env, &self.inner.key.public(), aid)
            .map(Some)
            .map_err(|e| {
                ArchiverError::Io(format!("manifest v{} does not verify: {e}", r.head_version))
            })
    }

    /// Exact committed envelope of `version`.
    ///
    /// The DB holds only where it lives and the SHA-256 of its exact bytes. The
    /// bytes come from the hot manifest cache when it has them, else from
    /// Autonomi (public: by address; private: sealed, by datamap); either way
    /// they must hash to the committed value. A cache file that does not is set
    /// aside and the store is asked instead. Nothing else is consulted.
    ///
    /// # Errors
    /// DB errors, or the store cannot provide matching bytes.
    pub async fn manifest_envelope(
        &self,
        aid: &Digest,
        version: u64,
    ) -> Result<Option<Vec<u8>>, ArchiverError> {
        let Some(rec) = self.inner.db.manifest(&aid.to_hex(), version)? else {
            return Ok(None);
        };
        let want = Digest::parse(&rec.envelope_sha).map_err(io)?;
        let path = self.manifest_cache_path(aid, version, &want);
        if let Some(bytes) = self.cached_manifest(&path, &want).await? {
            return Ok(Some(bytes));
        }
        // One cold download per manifest at a time (concurrent readers wait, then
        // find it in the cache).
        let lock = lock_for(&self.inner.download_locks, want);
        let _single = lock.lock().await;
        if let Some(bytes) = self.cached_manifest(&path, &want).await? {
            return Ok(Some(bytes));
        }
        // At most two cold manifest downloads at once (their own limit: see
        // `cold_manifests`), which also bounds the memory they hold.
        let _cold = self
            .inner
            .cold_manifests
            .acquire()
            .await
            .map_err(|e| ArchiverError::Io(e.to_string()))?;
        // "From Autonomi" means from the network: the store client's in-memory
        // chunk cache is cleared before a cold read.
        self.inner.store.evict_memory();
        let bytes = if let Some(datamap) = rec.private_datamap {
            let row = self.row(aid)?;
            let key = self
                .private_key(&row)
                .ok_or_else(|| ArchiverError::Io("missing private key".to_string()))?;
            let stored = self.inner.store.get_private(datamap).await?;
            let aid_c = *aid;
            tokio::task::spawn_blocking(move || open_private(&key, &aid_c, &want, &stored))
                .await
                .map_err(io)?
                .map_err(|e| StoreError::Integrity(format!("sealed manifest v{version}: {e}")))?
        } else {
            let addr = rec
                .address
                .as_deref()
                .and_then(|a| Digest::parse(a).ok())
                .ok_or_else(|| StoreError::NotFound(format!("manifest v{version} address")))?;
            self.inner.store.get_public(addr).await?
        };
        if Digest::of(&bytes) != want {
            return Err(StoreError::Integrity(format!(
                "manifest v{version} from the store does not match its committed SHA-256"
            ))
            .into());
        }
        self.inner
            .sources
            .manifest_store
            .fetch_add(1, Ordering::Relaxed);
        let _ = write_atomic(&path, &bytes);
        Ok(Some(bytes))
    }

    /// The cached envelope at `path` if it hashes to `want`; a mismatching file
    /// is set aside.
    async fn cached_manifest(
        &self,
        path: &Path,
        want: &Digest,
    ) -> Result<Option<Vec<u8>>, ArchiverError> {
        let Ok(bytes) = tokio::fs::read(path).await else {
            return Ok(None);
        };
        if Digest::of(&bytes) == *want {
            self.inner
                .sources
                .manifest_cache
                .fetch_add(1, Ordering::Relaxed);
            return Ok(Some(bytes));
        }
        self.set_aside(path, want)?;
        Ok(None)
    }

    /// Whether archive.db's WAL was emptied by the last checkpoint (so no WAL
    /// frame can hold a committed job's write-ahead envelope).
    #[must_use]
    pub fn wal_clean(&self) -> bool {
        self.inner.db.wal_clean()
    }

    /// Where reads were answered from since this process started.
    #[must_use]
    pub fn source_counts(&self) -> SourceCounts {
        let s = &self.inner.sources;
        SourceCounts {
            manifests_from_cache: s.manifest_cache.load(Ordering::Relaxed),
            manifests_from_autonomi: s.manifest_store.load(Ordering::Relaxed),
            segments_from_cache: s.segment_cache.load(Ordering::Relaxed),
            segments_from_autonomi: s.segment_store.load(Ordering::Relaxed),
        }
    }

    /// Whether the hot caches currently hold manifest `version` and each of
    /// `segments` (no network, no verification: a display hint only).
    #[must_use]
    pub fn cached(&self, aid: &Digest, version: u64, segments: &[Digest]) -> (bool, Vec<bool>) {
        let manifest = self
            .inner
            .db
            .manifest(&aid.to_hex(), version)
            .ok()
            .flatten()
            .and_then(|r| Digest::parse(&r.envelope_sha).ok())
            .is_some_and(|sha| self.manifest_cache_path(aid, version, &sha).exists());
        let segs = segments
            .iter()
            .map(|sha| self.cache_path(sha).exists())
            .collect();
        (manifest, segs)
    }

    fn manifest_cache_path(&self, aid: &Digest, version: u64, envelope_sha: &Digest) -> PathBuf {
        self.inner
            .dirs
            .manifests
            .join(format!("{aid}-v{version}-{envelope_sha}.json"))
    }

    /// Move a mismatching manifest cache file into quarantine (never deleted).
    ///
    /// Fails closed when it cannot be moved (and is still there): a download
    /// would otherwise replace the bytes promised to be kept.
    fn set_aside(&self, path: &Path, sha: &Digest) -> Result<(), ArchiverError> {
        let seq = self.inner.quarantine_seq.fetch_add(1, Ordering::Relaxed);
        let dest = self.inner.dirs.quarantine.join(format!(
            "manifest-{sha}-{}-{}-{seq}.json",
            now(),
            std::process::id()
        ));
        match std::fs::rename(path, &dest) {
            Ok(()) => {
                tracing::warn!("quarantined corrupt manifest cache file {}", dest.display());
                Ok(())
            }
            Err(_) if !path.exists() => Ok(()), // moved by a concurrent reader
            Err(e) => Err(ArchiverError::Io(format!(
                "cannot quarantine the corrupt manifest cache file {}: {e}",
                path.display()
            ))),
        }
    }

    /// Store address of manifest `version` (public archives).
    ///
    /// # Errors
    /// DB errors.
    pub fn manifest_address(
        &self,
        aid: &Digest,
        version: u64,
    ) -> Result<Option<Digest>, ArchiverError> {
        Ok(self
            .inner
            .db
            .manifest(&aid.to_hex(), version)?
            .and_then(|r| r.address)
            .and_then(|a| Digest::parse(&a).ok()))
    }

    /// Number of committed manifests.
    ///
    /// # Errors
    /// DB errors.
    pub fn manifest_count(&self, aid: &Digest) -> Result<u64, ArchiverError> {
        Ok(self.inner.db.manifest_count(&aid.to_hex())?)
    }

    /// Envelope signed by an in-flight (uncommitted) job, if any.
    ///
    /// # Errors
    /// DB errors.
    pub fn pending_envelope(&self, aid: &Digest) -> Result<Option<Vec<u8>>, ArchiverError> {
        Ok(self.inner.db.job(&aid.to_hex())?.and_then(|j| j.envelope))
    }

    /// Whether a job row is in flight.
    ///
    /// # Errors
    /// DB errors.
    pub fn has_pending_job(&self, aid: &Digest) -> Result<bool, ArchiverError> {
        Ok(self.inner.db.job(&aid.to_hex())?.is_some())
    }

    fn card_path(&self, aid: &Digest) -> PathBuf {
        self.inner.dirs.recovery.join(format!("{aid}.json"))
    }

    /// Recovery card, once the Pointer was published.
    ///
    /// # Errors
    /// IO or parse errors.
    pub fn recovery_card(&self, aid: &Digest) -> Result<Option<RecoveryCard>, ArchiverError> {
        let path = self.card_path(aid);
        if !path.exists() {
            return Ok(None);
        }
        let text = std::fs::read_to_string(&path).map_err(io)?;
        serde_json::from_str(&text).map(Some).map_err(io)
    }

    /// Move mirrors, view repositories and the segment and manifest caches aside
    /// (operator "evict local caches"; also used by cold-cache tests), so the
    /// next read must come from Autonomi. Pending segments of in-flight jobs are
    /// durable and stay. Nothing is deleted.
    ///
    /// # Errors
    /// IO errors.
    pub fn evict_local_caches(&self) -> Result<PathBuf, ArchiverError> {
        // Odd while it runs, even again when it ends (whichever way).
        struct Evicting<'a>(&'a AtomicU64);
        impl Drop for Evicting<'_> {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        self.inner.evictions.fetch_add(1, Ordering::SeqCst);
        let _evicting = Evicting(&self.inner.evictions);
        if let Ok(mut cache) = self.inner.history_bounds.lock() {
            cache.clear();
        }
        let seq = self.inner.quarantine_seq.fetch_add(1, Ordering::Relaxed);
        let dest = self
            .inner
            .dirs
            .evicted
            .join(format!("{}-{}-{seq}", now(), std::process::id()));
        std::fs::create_dir_all(dest.join("mirrors")).map_err(io)?;
        // Mirrors of archives with an in-flight job hold its frozen snapshot objects: keep them.
        for entry in std::fs::read_dir(&self.inner.dirs.mirrors)
            .map_err(io)?
            .flatten()
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            let in_flight = name
                .strip_suffix(".git")
                .is_some_and(|hex| self.inner.db.job(hex).ok().flatten().is_some());
            if !in_flight {
                std::fs::rename(entry.path(), dest.join("mirrors").join(&name)).map_err(io)?;
            }
        }
        // View repositories are rebuilt from segments on the next read.
        if let Ok(mut ready) = self.inner.view_ready.lock() {
            self.inner.view_epoch.fetch_add(1, Ordering::SeqCst);
            ready.clear();
            std::fs::rename(&self.inner.dirs.views, dest.join("views")).map_err(io)?;
            std::fs::create_dir_all(&self.inner.dirs.views).map_err(io)?;
        }
        std::fs::rename(&self.inner.dirs.manifests, dest.join("manifest-cache")).map_err(io)?;
        std::fs::create_dir_all(&self.inner.dirs.manifests).map_err(io)?;
        // Cold means cold: the store client's in-memory chunk cache goes too.
        self.inner.store.evict_memory();
        // The cache moves under the quota mutex, so no writer can install an uncounted file.
        let mut d = self
            .inner
            .disk
            .lock()
            .map_err(|_| ArchiverError::Io("disk lock".to_string()))?;
        std::fs::rename(&self.inner.dirs.cache, dest.join("cache")).map_err(io)?;
        std::fs::create_dir_all(&self.inner.dirs.cache).map_err(io)?;
        d.0 = 0;
        Ok(dest)
    }

    /// Make every pending outbox row due now (operator "redrive").
    ///
    /// # Errors
    /// DB errors.
    pub fn redrive_outbox(&self) -> Result<usize, ArchiverError> {
        Ok(self.inner.db.redrive_outbox()?)
    }

    #[doc(hidden)]
    /// Test only: process the outbox newest-first (a test of Pointer ordering).
    ///
    /// # Errors
    /// Never.
    pub fn reverse_outbox_order_for_test(&self) -> Result<(), ArchiverError> {
        self.inner
            .outbox_newest_first
            .store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Sign a transfer ticket with the archive key.
    ///
    /// # Errors
    /// Invalid claims (TTL, holder key).
    pub fn issue_ticket(&self, claims: &TicketClaims) -> Result<Vec<u8>, TicketError> {
        forge_core::ticket::issue_ticket(&self.inner.key, claims)
    }

    /// A read-only Git repository holding exactly the archived history of
    /// `aid`, rebuilt from verified segment bytes (hot cache or Autonomi), and the
    /// signed head manifest it reflects. Nothing in it comes from the forge.
    /// Segments already applied are skipped, so this is cheap once warm.
    ///
    /// # Errors
    /// Not archived yet, store or integrity errors, git failures.
    pub async fn view_repo(&self, aid: &Digest) -> Result<(PathBuf, Opened), JobError> {
        let head = self
            .head(aid)
            .await
            .map_err(|e| match e {
                // No archive row: nothing was ever archived for it.
                ArchiverError::Unknown(_) => JobError::NotArchived,
                other => head_err(other),
            })?
            .ok_or(JobError::NotArchived)?;
        let path = self.inner.dirs.views.join(format!("{aid}.git"));
        let ready = |this: &Self| {
            this.inner
                .view_ready
                .lock()
                .ok()
                .and_then(|g| g.get(aid).copied())
                == Some(head.payload_sha256)
        };
        // Warm: this exact signed version is already in the view (and the view
        // is still on disk).
        let present = |p: &PathBuf| p.join("HEAD").exists();
        if ready(self) && present(&path) {
            return Ok((path, head));
        }
        // The lock is moved into the blocking task: a cancelled request cannot
        // let a second rebuild of the same view start while the first runs.
        let guard = lock_for(&self.inner.view_locks, *aid).lock_owned().await;
        if ready(self) && present(&path) {
            return Ok((path, head));
        }
        let epoch = self.inner.view_epoch.load(Ordering::SeqCst);
        // A view this process built (from verified segments) is extended in
        // place. One it did not build (left by an earlier run) is not trusted:
        // it is moved aside and rebuilt from verified segments, since serving
        // its objects would trust bytes nobody here checked.
        let built_here = self
            .inner
            .view_ready
            .lock()
            .ok()
            .is_some_and(|g| g.contains_key(aid));
        let aside = self.inner.dirs.evicted.join(format!(
            "view-{aid}-{}-{}",
            now(),
            self.inner.quarantine_seq.fetch_add(1, Ordering::Relaxed)
        ));
        let (this, aid_c, manifest, path_c, payload) = (
            self.clone(),
            *aid,
            head.manifest.clone(),
            path.clone(),
            head.payload_sha256,
        );
        let handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || -> Result<(), JobError> {
            let _guard = guard;
            if !built_here && path_c.exists() {
                std::fs::create_dir_all(&this.inner.dirs.evicted)
                    .and_then(|()| std::fs::rename(&path_c, &aside))
                    .map_err(|e| JobError::Pipeline(format!("set aside an untrusted view: {e}")))?;
            }
            let view =
                Mirror::open_or_init(&path_c).map_err(|e| JobError::Pipeline(e.to_string()))?;
            let slot: ReservationSlot = Arc::new(Mutex::new(None));
            view.rehydrate(&manifest, &mut |_, d| {
                if let Ok(mut s) = slot.lock() {
                    *s = None;
                }
                let (bytes, reservation) = handle
                    .block_on(this.segment_plaintext(&aid_c, d))
                    .map(Held::into_parts)
                    .map_err(|e| e.to_string())?;
                if let Ok(mut s) = slot.lock() {
                    *s = Some(reservation);
                }
                Ok(bytes)
            })
            .map_err(|e| JobError::Pipeline(e.to_string()))?;
            let hook = this.inner.view_hook.lock().ok().and_then(|h| h.clone());
            if let Some(hook) = hook {
                hook();
            }
            // Publish only if no eviction happened since the rebuild started (the
            // epoch changes under this same lock).
            let mut g = this
                .inner
                .view_ready
                .lock()
                .map_err(|_| JobError::Internal("view lock".to_string()))?;
            if this.inner.view_epoch.load(Ordering::SeqCst) != epoch {
                return Err(JobError::Pipeline(
                    "the view was evicted while it was rebuilt; retry".to_string(),
                ));
            }
            g.insert(aid_c, payload);
            Ok(())
        })
        .await
        .map_err(internal)??;
        Ok((path, head))
    }

    /// Test only: run `hook` after each view is hydrated, before it is published.
    #[doc(hidden)]
    pub fn set_view_hook(&self, hook: Option<ViewHook>) {
        if let Ok(mut h) = self.inner.view_hook.lock() {
            *h = hook;
        }
    }

    fn pointer_seed(&self, aid: &Digest) -> [u8; 32] {
        Digest::of_parts(&[POINTER_SEED_DOMAIN, &self.inner.key.seed_bytes(), &aid.0]).0
    }

    /// The archive's Pointer address: the one saved, else the one its seed
    /// gives (when the store can derive it without the network).
    fn known_pointer(&self, aid: &Digest, row: &ArchiveRowRaw) -> Option<Digest> {
        row.pointer_address
            .as_deref()
            .and_then(|p| Digest::parse(p).ok())
            .or_else(|| self.inner.store.pointer_address(self.pointer_seed(aid)))
    }

    fn private_key(&self, row: &ArchiveRowRaw) -> Option<PrivateKey> {
        let raw = row.private_key.as_ref()?;
        let arr: [u8; 32] = raw.as_slice().try_into().ok()?;
        Some(PrivateKey::from_bytes(arr))
    }

    fn cache_path(&self, sha: &Digest) -> PathBuf {
        self.inner.dirs.cache.join(format!("{sha}.bundle"))
    }

    fn pending_path(&self, aid: &Digest, sha: &Digest) -> PathBuf {
        self.inner.dirs.pending.join(format!("{aid}-{sha}.bundle"))
    }

    /// Install bytes (or rename a file) into the cache under the quota mutex,
    /// so admission, write and eviction are serialized. Returns false if full.
    fn cache_install(&self, path: &Path, size: u64, source: CacheSource<'_>) -> bool {
        let Ok(mut d) = self.inner.disk.lock() else {
            return false;
        };
        if d.0 + size > MAX_CACHE_BYTES {
            return false;
        }
        let ok = match source {
            CacheSource::Bytes(b) => write_atomic(path, b).is_ok(),
            CacheSource::Rename(from) => std::fs::rename(from, path).is_ok(),
        };
        if ok {
            d.0 += size;
        }
        ok
    }

    fn quarantine(&self, path: &Path, sha: &Digest) -> Result<(), JobError> {
        // Measure, rename and account under the quota mutex: only the caller whose
        // rename succeeds adjusts the counters (concurrent readers of the same
        // corrupt file do not double-count).
        let mut d = self.inner.disk.lock().map_err(|_| internal("disk lock"))?;
        let Ok(meta) = std::fs::metadata(path) else {
            return Ok(()); // already moved by another reader
        };
        let size = meta.len();
        if d.1 + size > MAX_QUARANTINE_BYTES {
            return Err(internal("quarantine full: failing closed"));
        }
        let seq = self.inner.quarantine_seq.fetch_add(1, Ordering::Relaxed);
        let dest = self.inner.dirs.quarantine.join(format!(
            "{sha}-{}-{}-{seq}.bundle",
            now(),
            std::process::id()
        ));
        match std::fs::rename(path, &dest) {
            Ok(()) => {
                d.1 += size;
                d.0 = d.0.saturating_sub(size);
                tracing::warn!("quarantined corrupt cache file {}", dest.display());
                Ok(())
            }
            Err(_) if !path.exists() => Ok(()), // moved by a concurrent reader
            // Fail closed: a download would otherwise replace the bytes promised to be kept.
            Err(e) => Err(internal(format!(
                "cannot quarantine the corrupt cache file {}: {e}",
                path.display()
            ))),
        }
    }

    /// Plaintext bytes of a segment: verified cache first, else the store (one
    /// cold download per segment at a time, at most 2 overall). The returned
    /// buffer holds its byte-budget reservation. A mismatching cache file is
    /// quarantined, never deleted.
    ///
    /// # Errors
    /// Store errors or integrity failures.
    pub async fn segment_plaintext(
        &self,
        aid: &Digest,
        desc: &SegmentDesc,
    ) -> Result<Held, JobError> {
        let reservation = self
            .inner
            .budget
            .reserve(desc.size.saturating_mul(2))
            .await
            .map_err(internal)?;
        let bytes = self.segment_bytes(aid, desc).await?;
        Ok(Held {
            bytes,
            _reservation: reservation,
        })
    }

    /// One piece of a segment, for a reader: read at its offset from the
    /// cache and checked against the piece's SHA-256 in the signed manifest,
    /// so serving a piece costs its own size, not its segment's. A piece
    /// missing from the cache, or wrong there, takes the whole-segment path
    /// ([`Archiver::segment_plaintext`]: verified whole, the cache quarantined
    /// and fetched again from Autonomi when wrong).
    ///
    /// # Errors
    /// An index past the segment, store errors or integrity failures.
    pub async fn segment_piece(
        &self,
        aid: &Digest,
        desc: &SegmentDesc,
        index: u64,
    ) -> Result<Vec<u8>, JobError> {
        let len = piece_len(desc, index)
            .ok_or_else(|| JobError::Internal(format!("piece {index} is past the segment")))?;
        let start = index.saturating_mul(u64::from(desc.piece_size));
        if let Some(bytes) = read_range(&self.cache_path(&desc.sha256), start, len).await {
            if verify_piece(desc, index, &bytes).is_ok() {
                self.inner
                    .sources
                    .segment_cache
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(bytes);
            }
        }
        let held = self.segment_plaintext(aid, desc).await?;
        let from = usize::try_from(start).unwrap_or(usize::MAX);
        let to = from.saturating_add(usize::try_from(len).unwrap_or(0));
        held.bytes()
            .get(from..to)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| JobError::Internal(format!("piece {index} is past the segment")))
    }

    /// [`Archiver::segment_plaintext`] for a caller already holding a byte
    /// budget that covers the segment (a build reserving for its compaction):
    /// no reservation of its own, which would wait on the caller's.
    ///
    /// # Errors
    /// Store errors or integrity failures.
    async fn segment_bytes(&self, aid: &Digest, desc: &SegmentDesc) -> Result<Vec<u8>, JobError> {
        let path = self.cache_path(&desc.sha256);
        if let Some(bytes) = self.read_verified(&path, desc).await? {
            self.inner
                .sources
                .segment_cache
                .fetch_add(1, Ordering::Relaxed);
            return Ok(bytes);
        }
        let lock = lock_for(&self.inner.download_locks, desc.sha256);
        let _single = lock.lock().await;
        if let Some(bytes) = self.read_verified(&path, desc).await? {
            self.inner
                .sources
                .segment_cache
                .fetch_add(1, Ordering::Relaxed);
            return Ok(bytes);
        }
        let _cold = self
            .inner
            .cold_downloads
            .acquire()
            .await
            .map_err(internal)?;
        // A cold read goes to the network, not the store client's memory cache.
        self.inner.store.evict_memory();
        let row = self.job_row(aid)?;
        let bytes = if row.visibility.as_deref() == Some("private") {
            let seg = self
                .inner
                .db
                .segment(&aid.to_hex(), &desc.sha256.to_hex())?
                .and_then(|s| s.private_datamap)
                .ok_or_else(|| {
                    JobError::Store(StoreError::NotFound("private datamap".to_string()))
                })?;
            let stored = self.inner.store.get_private(seg).await?;
            let key = self
                .private_key(&row)
                .ok_or_else(|| internal("missing private key"))?;
            let (aid_c, sha) = (*aid, desc.sha256);
            tokio::task::spawn_blocking(move || open_private(&key, &aid_c, &sha, &stored))
                .await
                .map_err(internal)?
                .map_err(|e| JobError::Store(StoreError::Integrity(e.to_string())))?
        } else {
            let addr = desc.autonomi.ok_or_else(|| {
                JobError::Store(StoreError::NotFound("segment address".to_string()))
            })?;
            self.inner.store.get_public(addr).await?
        };
        let (bytes, ok) = Self::verify_off_thread(desc, bytes).await?;
        if !ok {
            return Err(JobError::Store(StoreError::Integrity(format!(
                "segment {} mismatch",
                desc.sha256
            ))));
        }
        self.inner
            .sources
            .segment_store
            .fetch_add(1, Ordering::Relaxed);
        let (this, path_c, size) = (self.clone(), path.clone(), desc.size);
        let bytes = tokio::task::spawn_blocking(move || {
            this.cache_install(&path_c, size, CacheSource::Bytes(&bytes));
            bytes
        })
        .await
        .map_err(internal)?;
        Ok(bytes)
    }

    async fn verify_off_thread(
        desc: &SegmentDesc,
        bytes: Vec<u8>,
    ) -> Result<(Vec<u8>, bool), JobError> {
        let d = desc.clone();
        tokio::task::spawn_blocking(move || {
            let ok = check_segment_bytes(0, &d, &bytes).is_ok();
            (bytes, ok)
        })
        .await
        .map_err(internal)
    }

    async fn read_verified(
        &self,
        path: &Path,
        desc: &SegmentDesc,
    ) -> Result<Option<Vec<u8>>, JobError> {
        let Ok(bytes) = tokio::fs::read(path).await else {
            return Ok(None);
        };
        let (bytes, ok) = Self::verify_off_thread(desc, bytes).await?;
        if ok {
            return Ok(Some(bytes));
        }
        self.quarantine(path, &desc.sha256)?;
        Ok(None)
    }

    /// Run jobs until the archive is clean (bounded passes). Returns the versions committed.
    /// Holds the per-archive lock and one of the 2 archiver-wide job slots.
    ///
    /// # Errors
    /// The first [`JobError`]; the archive stays dirty and resumes next time.
    pub async fn run_until_clean(&self, aid: &Digest, hooks: &Hooks) -> Result<Vec<u64>, JobError> {
        // Every job checks its owner's account binding with the forge before
        // its first payment (the cache spares only the job's later ones): a
        // name that changed hands since an earlier job never pays from the
        // previous holder's account.
        if let Ok(mut g) = self.inner.account_checks.lock() {
            g.clear();
        }
        let lock = lock_for(&self.inner.archive_locks, *aid);
        let _archive = lock.lock().await;
        let _slot = self.inner.jobs.acquire().await.map_err(internal)?;
        let mut committed = Vec::new();
        for _ in 0..8 {
            let row = self.job_row(aid)?;
            let pending = self.inner.db.job(&aid.to_hex())?.is_some();
            if row.clean_gen >= row.change_gen && !pending {
                break;
            }
            match self.run_once(aid, hooks).await {
                Ok(Some(v)) => committed.push(v),
                Ok(None) => {}
                Err(e) => {
                    if !matches!(
                        e,
                        JobError::Frozen(_) | JobError::Tombstoned | JobError::Unsupported(_)
                    ) {
                        let _ = self.inner.db.set_error(&aid.to_hex(), &e.to_string());
                    }
                    return Err(e);
                }
            }
        }
        Ok(committed)
    }

    fn crash(hooks: &Hooks, phase: Phase) -> Result<(), JobError> {
        if hooks.crash_after == Some(phase) {
            Err(JobError::Crashed(phase))
        } else {
            Ok(())
        }
    }

    /// Freeze/tombstone atomically with the error status for the head's branch tip.
    async fn stop_archive(
        &self,
        aid: &Digest,
        row: &ArchiveRowRaw,
        state: &str,
        reason: &str,
    ) -> Result<JobError, JobError> {
        let hex = aid.to_hex();
        let head = if state == "frozen" {
            self.head(aid).await.ok().flatten()
        } else {
            None
        };
        let status = if state == "frozen" {
            head.and_then(|head| {
                let tip = head
                    .manifest
                    .refs
                    .iter()
                    .find(|r| r.name == head.manifest.head)
                    .or_else(|| {
                        head.manifest
                            .refs
                            .iter()
                            .find(|r| r.name.starts_with("refs/heads/"))
                    })?;
                json(&StatusPayload {
                    forge_repo_id: row.forge_repo_id,
                    sha: tip.oid.to_string(),
                    state: "error".to_string(),
                    description: format!("autonomi archive {state}: {reason}"),
                })
                .ok()
            })
        } else {
            None
        };
        self.inner
            .db
            .set_state_with_status(&hex, state, reason, status.as_deref())?;
        Ok(if state == "frozen" {
            JobError::Frozen(reason.to_string())
        } else {
            JobError::Tombstoned
        })
    }

    /// Lifecycle gate: re-resolve the repository by id and compare visibility.
    /// Runs before the first fetch, after the snapshot, on resume, and before
    /// every upload, so a visibility change is never published under the old one.
    /// Visibility is only compared once pinned; it is pinned (by
    /// [`Self::pin_identity`]) when the first non-empty snapshot is frozen.
    async fn lifecycle_gate(&self, aid: &Digest) -> Result<RepoInfo, JobError> {
        let row = self.job_row(aid)?;
        let info = match self.inner.forge.repo_by_id(row.forge_repo_id).await {
            Ok(i) => i,
            Err(ForgeError::NotFound) => {
                return Err(self
                    .stop_archive(aid, &row, "tombstoned", "repository deleted in the forge")
                    .await?)
            }
            Err(e) => return Err(forge_err(e)),
        };
        // Every pass sees the repository (the reconciler asks every 30 s):
        // private, its automatic public zips stop, pushed to or not.
        if info.private {
            self.note_private(aid)
                .map_err(|e| JobError::Internal(e.to_string()))?;
        }
        // A sealed archive stays sealed whatever the repository's visibility
        // becomes (nothing is ever stored in clear for it). A public archive
        // (in clear) is frozen when its repository turns private: nothing of
        // it may be published in clear any more.
        match row.visibility.as_deref() {
            Some("public") if info.private => Err(self
                .stop_archive(aid, &row, "frozen", "visibility_changed")
                .await?),
            _ => Ok(info),
        }
    }

    /// Is (or will) `aid`'s storage be sealed? Its pinned visibility once
    /// pinned; before that, sealed for a private repository and, with
    /// `seal_all`, for every repository.
    fn storage_private(&self, row: &ArchiveRowRaw, info: &RepoInfo) -> bool {
        match row.visibility.as_deref() {
            Some(v) => v == "private",
            None => info.private || self.inner.seal_all,
        }
    }

    /// Pin the archive's visibility (and create its private key) on its first
    /// archived snapshot. A no-op once pinned.
    fn pin_identity(&self, aid: &Digest, info: &RepoInfo) -> Result<(), JobError> {
        if self.job_row(aid)?.visibility.is_some() {
            return Ok(());
        }
        let sealed = info.private || self.inner.seal_all;
        let vis = if sealed { "private" } else { "public" };
        let key = sealed.then(|| PrivateKey::generate().to_bytes());
        self.inner.db.set_identity(
            &aid.to_hex(),
            &info.full_name,
            vis,
            key.as_ref().map(<[u8; 32]>::as_slice),
        )?;
        Ok(())
    }

    async fn run_once(&self, aid: &Digest, hooks: &Hooks) -> Result<Option<u64>, JobError> {
        let hex = aid.to_hex();
        let row = self.job_row(aid)?;
        match row.state.as_str() {
            "frozen" => {
                if self.inner.forge.repo_by_id(row.forge_repo_id).await == Err(ForgeError::NotFound)
                {
                    return Err(self
                        .stop_archive(aid, &row, "tombstoned", "repository deleted in the forge")
                        .await?);
                }
                // Still there: nothing to take (asked again at each reconcile
                // pass, so its deletion is seen).
                self.inner.db.settle_stopped(&hex)?;
                return Ok(None);
            }
            "tombstoned" => {
                self.inner.db.settle_stopped(&hex)?;
                return Err(JobError::Tombstoned);
            }
            _ => {}
        }
        let mut job = match self.inner.db.job(&hex)? {
            Some(j) => {
                self.lifecycle_gate(aid).await?;
                j
            }
            None => match self.start_job(aid, hooks).await? {
                Some(j) => j,
                None => return Ok(None),
            },
        };
        let mut phase =
            Phase::parse(&job.phase).ok_or_else(|| internal(format!("bad phase {}", job.phase)))?;
        if phase == Phase::Snapshotted {
            self.build_pending(aid, &mut job).await?;
            phase = Phase::Built;
            Self::crash(hooks, phase)?;
        }
        if phase == Phase::Built {
            self.lifecycle_gate(aid).await?;
            self.store_segment(aid, &mut job).await?;
            phase = Phase::SegmentStored;
            Self::crash(hooks, phase)?;
        }
        if phase == Phase::SegmentStored {
            self.sign_manifest(aid, &mut job).await?;
            phase = Phase::ManifestSigned;
            Self::crash(hooks, phase)?;
        }
        if phase == Phase::ManifestSigned {
            self.lifecycle_gate(aid).await?;
            self.store_manifest(aid, &mut job).await?;
            phase = Phase::ManifestStored;
            Self::crash(hooks, phase)?;
        }
        self.commit(aid, &job).await.map(Some)
    }

    fn mirror_path(&self, aid: &Digest) -> PathBuf {
        self.inner.dirs.mirrors.join(format!("{aid}.git"))
    }

    /// Fetch and freeze the snapshot. `None` = no change.
    async fn start_job(&self, aid: &Digest, hooks: &Hooks) -> Result<Option<JobRow>, JobError> {
        let hex = aid.to_hex();
        // Any sight of the repository private from here to the snapshot's
        // end (a look of this job, a push's admission) keeps it from public
        // zips: counted before the first look.
        let private_seen = self.inner.db.private_seen(&hex)?;
        let info = self.lifecycle_gate(aid).await?;
        let row = self.job_row(aid)?;
        let gen = row.change_gen;
        let visibility = if self.storage_private(&row, &info) {
            Visibility::Private
        } else {
            Visibility::Public
        };
        let forge = ForgeInfo {
            instance: self.inner.forge.instance_id(),
            repo_id: info.id,
            full_name: info.full_name.clone(),
            visibility,
        };
        let source = self.inner.forge.git_source(&info).map_err(forge_err)?;
        let default_head = format!("refs/heads/{}", info.default_branch);
        let mirror_path = self.mirror_path(aid);
        // The forge must be able to serve the repository before anything is read
        // from Autonomi (head manifest, rehydration): a forge whose working copy
        // is missing or being restored fails here, and nothing is archived from it.
        let (probe_path, probe_source) = (mirror_path.clone(), source.clone());
        let probe = tokio::task::spawn_blocking(move || -> Result<Advertisement, JobError> {
            Mirror::open_or_init(&probe_path)
                .map_err(|e| JobError::Pipeline(e.to_string()))?
                .advertisement(&probe_source)
                .map_err(|e| {
                    // The git command line is noise here; keep git's own message.
                    let text = e.to_string();
                    let reason = text.rsplit("): ").next().unwrap_or(&text).trim();
                    JobError::Forge(format!("cannot read the repository: {reason}"))
                })
        })
        .await
        .map_err(internal)?;
        let advertised = match probe {
            Ok(a) => a,
            // A 503 is either a busy forge or a missing working copy: ask which,
            // so the status says exactly that (and only that).
            Err(e) => return Err(match e {
                JobError::Forge(msg)
                    if msg.contains("503") && self.inner.forge.working_copy_missing(&info).await =>
                {
                    JobError::Forge(format!(
                        "no working copy: the forge has no Git working copy of {} (it answers 503); restore it from its archive",
                        info.full_name
                    ))
                }
                other => other,
            }),
        };
        let current = self.head(aid).await.map_err(head_err)?;
        // A default branch renamed in Gitea's pages to a name the archive
        // cannot store (no hook sees a rename): the archive stops in words
        // that say how to undo it, as for any other branch. Not while the
        // repository is still empty (nothing to lose, and nothing would clear
        // the stop before its first push).
        if !valid_ref_name(&default_head) && (current.is_some() || !advertised.refs.is_empty()) {
            return Err(self.close_generation(
                aid,
                gen,
                &format!(
                    "the default branch {:?} cannot be archived (names are ASCII only: no accented or non-Latin letters): rename it in Gitea to an ordinary name, and archiving resumes",
                    info.default_branch
                ),
            )?);
        }
        // An empty repository (no archive yet, nothing advertised): nothing
        // to archive, and nothing missing from the archive.
        if current.is_none() && advertised.refs.is_empty() && advertised.retained.is_empty() {
            self.inner.db.mark_matching(&hex, gen)?;
            return Ok(None);
        }
        // Nothing changed since the archived head (most reconcile passes): no
        // rehydration and no fetch. The same refs and HEAD, the same name and
        // visibility, and no retained history the archive lacks (every
        // retained object one of its archived tips); anything else takes the
        // full path below.
        if let Some(cur) = &current {
            let tips: BTreeSet<Oid> = cur.manifest.archived_tips().into_iter().collect();
            // Retained objects a completed job found covered by the archive
            // (a merged branch deleted: its tip is reachable, not a tip).
            let covered = self
                .inner
                .covered_retained
                .lock()
                .ok()
                .and_then(|m| m.get(aid).cloned())
                .unwrap_or_default();
            let retained_held = advertised
                .retained
                .iter()
                .all(|o| tips.contains(o) || covered.contains(o));
            let others = |refs: &[RefEntry]| -> Vec<(String, Oid)> {
                refs.iter()
                    .filter(|r| !r.name.starts_with(PULL_PREFIX))
                    .map(|r| (r.name.clone(), r.oid.clone()))
                    .collect()
            };
            // Only over a warm mirror (every archived tip present, one Git
            // process): a cold one (after a restore or an eviction) is warmed
            // by the full job below, so the next push finds it ready.
            let (warm_path, warm_tips) = (
                mirror_path.clone(),
                tips.iter().cloned().collect::<Vec<Oid>>(),
            );
            let warm = tokio::task::spawn_blocking(move || {
                Mirror::open_or_init(&warm_path)
                    .and_then(|m| m.has_objects(&warm_tips))
                    .unwrap_or(false)
            })
            .await
            .unwrap_or(false);
            let base = warm
                && cur.manifest.forge == forge
                // (An unborn HEAD is advertised as nothing: the default
                // branch, as the snapshot takes it.)
                && advertised.head.as_deref().unwrap_or(default_head.as_str())
                    == cur.manifest.head.as_str()
                && retained_held;
            if base && advertised.refs == cur.manifest.refs {
                self.inner.db.mark_matching(&hex, gen)?;
                return Ok(None);
            }
            // Pull-request heads alone, waiting for their batch (as below):
            // no rehydration and no fetch meanwhile either.
            let waited = now().saturating_sub(cur.manifest.created_at);
            let flushed = self.inner.flushed_at.load(Ordering::SeqCst) >= cur.manifest.created_at;
            let stranded = self.inner.db.stranded(&hex).unwrap_or(1) > 0;
            if base
                && others(&advertised.refs) == others(&cur.manifest.refs)
                && waited < self.inner.pull_batch_secs
                && !flushed
                && !stranded
            {
                self.inner.db.mark_clean(&hex, gen)?;
                return Ok(None);
            }
        }
        let this = self.clone();
        let aid_c = *aid;
        let cur_manifest = current.as_ref().map(|o| o.manifest.clone());
        let handle = tokio::runtime::Handle::current();
        let first_fetch = current.is_none();
        let snapshot: Result<(Snapshot, Vec<Oid>, bool), JobError> =
            tokio::task::spawn_blocking(move || -> Result<(Snapshot, Vec<Oid>, bool), JobError> {
                let mirror = Mirror::open_or_init(&mirror_path)
                    .map(|m| m.with_max_bytes(this.inner.mirror_max_bytes))
                    .map_err(|e| JobError::Pipeline(e.to_string()))?;
                if let Some(m) = &cur_manifest {
                    let slot: ReservationSlot = Arc::new(Mutex::new(None));
                    mirror
                        .rehydrate(m, &mut |_, d| {
                            // The previous segment's bytes are already dropped: release its
                            // reservation before asking for the next one (no hold-and-wait).
                            if let Ok(mut s) = slot.lock() {
                                *s = None;
                            }
                            let (bytes, reservation) = handle
                                .block_on(this.segment_plaintext(&aid_c, d))
                                .map(Held::into_parts)
                                .map_err(|e| e.to_string())?;
                            if let Ok(mut s) = slot.lock() {
                                *s = Some(reservation);
                            }
                            Ok(bytes)
                        })
                        .map_err(|e| JobError::Pipeline(e.to_string()))?;
                }
                // One pack per fetch, each completed with full copies of its
                // bases: consolidated once they pile up (here, in the job's
                // blocking thread and under its archive lock, never in front of
                // a Pointer), so the mirror's room measures the history, not
                // the copies. An admission measuring the mirror meanwhile
                // retries (the eviction sequence is odd).
                if mirror.pack_count() > MAX_MIRROR_PACKS {
                    this.consolidation_step(&aid_c);
                    if let Err(e) = mirror.consolidate() {
                        tracing::warn!("archive {aid_c}: the mirror was not repacked: {e}");
                    }
                    this.consolidation_step(&aid_c);
                }
                // A history over what one fetch into an empty mirror can take
                // (an archive older than that limit, started again on a new
                // network, or forked) cannot be archived: it is not fetched
                // again until the forge's refs change (a cheap advertisement
                // tells), and its archive stays stranded meanwhile.
                let too_big = |detail: &str| {
                    JobError::Unsupported(format!(
                        "limit: the repository's history is larger than the archiver can fetch at once ({detail})"
                    ))
                };
                if first_fetch {
                    let known = this
                        .inner
                        .too_big
                        .lock()
                        .ok()
                        .and_then(|m| m.get(&aid_c).cloned());
                    if let Some(prev) = known {
                        if mirror.advertisement(&source).ok().as_ref() == Some(&prev) {
                            return Err(too_big("unchanged since it was last fetched"));
                        }
                    }
                }
                let mut snap = match mirror.snapshot(&source, &default_head) {
                    Ok(s) => {
                        if let Ok(mut m) = this.inner.too_big.lock() {
                            m.remove(&aid_c);
                        }
                        s
                    }
                    // Only the size limits (the mirror's room, its storage
                    // allowance, a pack's file size): a deadline is a slow
                    // fetch, retried.
                    Err(e @ GitError::Limit { .. })
                        if first_fetch
                            && matches!(&e, GitError::Limit { detail, .. }
                                if !detail.starts_with("deadline")
                                    && !detail.starts_with("stdout exceeded")) =>
                    {
                        if let (Ok(adv), Ok(mut m)) =
                            (mirror.advertisement(&source), this.inner.too_big.lock())
                        {
                            m.insert(aid_c, adv);
                        }
                        return Err(too_big(&e.to_string()));
                    }
                    Err(e) => return Err(JobError::Pipeline(e.to_string())),
                };
                // Of the history the forge retained, keep what the archive lacks.
                let archived = cur_manifest
                    .as_ref()
                    .map(Manifest::archived_tips)
                    .unwrap_or_default();
                let ref_oids: Vec<Oid> = snap.refs.iter().map(|r| r.oid.clone()).collect();
                let all_retained = snap.retained.clone();
                // Covered by what is archived for sure (the archived tips and
                // the refs other than pull-request heads, which may be new):
                // only then may a change of pull-request heads wait, and the
                // retained objects be remembered as covered.
                let settled_oids: Vec<Oid> = snap
                    .refs
                    .iter()
                    .filter(|r| !r.name.starts_with(PULL_PREFIX))
                    .map(|r| r.oid.clone())
                    .collect();
                let strictly_covered =
                    uncovered_retained(&mirror, &all_retained, &archived, &settled_oids)
                        .map_err(pipeline)?
                        .is_empty();
                snap.retained = uncovered_retained(&mirror, &snap.retained, &archived, &ref_oids)
                    .map_err(pipeline)?;
                // Retain every snapshot object until commit, even if the forge
                // force-pushes it away before a resumed job rebuilds the segment
                // (one Git process for all of them).
                // (Distinct: one transaction refuses two updates of a ref, and
                // branches and tags often share a commit.)
                let distinct: BTreeSet<&Oid> = ref_oids.iter().chain(&snap.retained).collect();
                let mut pins = String::new();
                for oid in distinct {
                    pins.push_str(&format!("update {PENDING_REFS}{oid} {oid}\n"));
                }
                if !pins.is_empty() {
                    mirror
                        .git()
                        .run_bytes(&["update-ref", "--stdin"], Some(pins.as_bytes()))
                        .map_err(|e| JobError::Pipeline(e.to_string()))?;
                }
                Ok((snap, all_retained, strictly_covered))
            })
            .await
            .map_err(internal)?;
        let (snapshot, all_retained, strictly_covered) = match snapshot {
            Ok(s) => s,
            Err(JobError::Unsupported(reason)) => {
                return Err(self.close_generation(aid, gen, &reason)?)
            }
            Err(e) => return Err(e),
        };
        if let Some(hook) = &hooks.after_snapshot {
            hook();
        }
        // Re-check lifecycle after the fetch: the repo may have gone private, or the
        // name we fetched by may have been moved to another repository (rename +
        // reuse). Only a snapshot whose id->name binding held across the fetch counts
        // as successfully observed.
        let after = self.lifecycle_gate(aid).await?;
        if after.full_name != info.full_name {
            return Err(JobError::Forge(format!(
                "repository renamed during fetch ({} -> {}); retrying",
                info.full_name, after.full_name
            )));
        }
        if self.storage_private(&row, &after) != self.storage_private(&row, &info) {
            // Only reachable before visibility is pinned (otherwise the gate froze).
            return Err(JobError::Forge(
                "visibility changed during the first fetch; retrying".to_string(),
            ));
        }
        // Every observed branch and tag is archived: the segment target only
        // decides how versions are cut.
        // A forge copy with no refs at all under an archive that holds some:
        // its Git directory was emptied (lost, or reinitialized by Gitea's
        // admin action for missing repositories), not every ref deleted
        // (a deletion keeps its tip retained). Nothing is archived from it.
        if let Some(cur) = &current {
            if !cur.manifest.refs.is_empty() && snapshot.refs.is_empty() && all_retained.is_empty()
            {
                return Err(self.close_generation(
                    aid,
                    gen,
                    &format!(
                        "the forge's copy of this repository has no refs while its archive holds {}: its Git directory was emptied; restore it from the archive (scripts/forge.sh stop, then scripts/forge.sh restore)",
                        cur.manifest.refs.len()
                    ),
                )?);
            }
        }
        if current.is_none() && snapshot.refs.is_empty() && snapshot.retained.is_empty() {
            // Unborn repository (e.g. found by reconciliation before its first
            // push): nothing to archive and visibility stays unpinned;
            // nothing of it is missing from the archive either.
            self.inner.db.mark_matching(&hex, gen)?;
            return Ok(None);
        }
        self.pin_identity(aid, &after)?;
        if let Some(cur) = &current {
            let unchanged = cur.manifest.refs == snapshot.refs
                && cur.manifest.head == snapshot.head
                && cur.manifest.forge.full_name == forge.full_name
                && snapshot.retained.is_empty();
            if unchanged {
                // Exactly what the archive holds: a change it could not
                // archive (a branch renamed to a name it cannot store) was
                // undone, and nothing accepted is missing.
                if strictly_covered {
                    self.note_covered_retained(aid, all_retained);
                }
                self.inner.db.mark_matching(&hex, gen)?;
                return Ok(None);
            }
            // Pull-request heads alone: their commits are the repository's own
            // (the hooks admit only heads reachable from its refs), and
            // nothing retained depends on them (strictly covered); the names
            // wait for the next push or the batch time.
            let waited = now().saturating_sub(cur.manifest.created_at);
            let flushed = self.inner.flushed_at.load(Ordering::SeqCst) >= cur.manifest.created_at;
            // (A stranded archive waits for nothing: the next version is
            // what clears it.)
            let stranded = self.inner.db.stranded(&hex).unwrap_or(1) > 0;
            if only_pull_heads_changed(&cur.manifest, &snapshot, &forge)
                && strictly_covered
                && waited < self.inner.pull_batch_secs
                && !flushed
                && !stranded
            {
                self.note_covered_retained(aid, all_retained);
                self.inner.db.mark_clean(&hex, gen)?;
                return Ok(None);
            }
        }
        let job = JobRow {
            gen,
            phase: Phase::Snapshotted.name().to_string(),
            snapshot: json(&SnapshotJson {
                head: snapshot.head.clone(),
                refs: snapshot.refs.clone(),
                retained: snapshot.retained.clone(),
            })?,
            forge: json(&forge)?,
            ..JobRow::default()
        };
        // Whether a public zip may hold this snapshot: the repository was
        // public before it was taken and still is after (a change of
        // visibility in between counts as private).
        // (A forge that cannot answer is no sight of a private repository:
        // the job is tried again.)
        let last_look = self
            .inner
            .forge
            .repo_by_id(info.id)
            .await
            .map_err(forge_err)?;
        if last_look.private {
            self.note_private(aid)
                .map_err(|e| JobError::Internal(e.to_string()))?;
        }
        let looked_public = !info.private && !after.private && !last_look.private;
        let source = if looked_public && self.inner.db.private_seen(&hex)? == private_seen {
            SnapshotSource::Public
        } else {
            SnapshotSource::Private
        };
        self.inner.db.set_snapshot_source(&hex, gen, source)?;
        self.inner.db.save_job(&hex, &job, now())?;
        Self::crash(hooks, Phase::Snapshotted)?;
        Ok(Some(job))
    }

    /// Build the segment from the frozen snapshot into durable pending storage,
    /// after checking that the resulting manifest will be valid (so nothing is
    /// uploaded for a snapshot that can never be signed).
    async fn build_pending(&self, aid: &Digest, job: &mut JobRow) -> Result<(), JobError> {
        let snap: SnapshotJson = from_json(&job.snapshot)?;
        let forge: ForgeInfo = from_json(&job.forge)?;
        let current = self.head(aid).await.map_err(head_err)?;
        let current_manifest = current.as_ref().map(|o| o.manifest.clone());
        let snapshot = Snapshot {
            head: snap.head,
            refs: snap.refs,
            retained: snap.retained,
        };
        let max_segments = usize::try_from(self.policy(aid).map_err(internal)?.max_segments)
            .unwrap_or(MAX_SEGMENTS);
        let mirror_path = self.mirror_path(aid);
        // Step 1: restore the mirror invariant. No build reservation is held yet,
        // so rehydration's own reservations cannot deadlock against it.
        if let Some(m) = current_manifest.clone() {
            let (this, aid_c, path) = (self.clone(), *aid, mirror_path.clone());
            let handle = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || -> Result<(), JobError> {
                let mirror = Mirror::open_or_init(&path)
                    .map(|m| m.with_max_bytes(this.inner.mirror_max_bytes))
                    .map_err(|e| JobError::Pipeline(e.to_string()))?;
                let slot: ReservationSlot = Arc::new(Mutex::new(None));
                mirror
                    .rehydrate(&m, &mut |_, d| {
                        if let Ok(mut s) = slot.lock() {
                            *s = None;
                        }
                        let (bytes, reservation) = handle
                            .block_on(this.segment_plaintext(&aid_c, d))
                            .map(Held::into_parts)
                            .map_err(|e| e.to_string())?;
                        if let Ok(mut s) = slot.lock() {
                            *s = Some(reservation);
                        }
                        Ok(bytes)
                    })
                    .map(|_| ())
                    .map_err(|e| JobError::Pipeline(e.to_string()))
            })
            .await
            .map_err(internal)??;
        }
        // Step 2: build under a reservation sized so that the later upload (4x the
        // segment) is guaranteed to fit the budget too.
        let total = self.inner.budget.total_bytes();
        let need = BUILD_RESERVATION.min(total);
        let _build = self.inner.budget.reserve(need).await.map_err(internal)?;
        let cap = usize::try_from((need / 2).min(total / 4)).unwrap_or(usize::MAX);
        let pending_dir = self.inner.dirs.pending.clone();
        let aid_c = *aid;
        let (snap_c, forge_c) = (snapshot.clone(), forge.clone());
        // A compaction copies the stored segments it replaces (fetched as a
        // rehydration would).
        let (this, handle) = (self.clone(), tokio::runtime::Handle::current());
        let built = tokio::task::spawn_blocking(move || -> Result<BuildOutcome, JobError> {
            let mirror = Mirror::open_or_init(&mirror_path)
                .map_err(|e| JobError::Pipeline(e.to_string()))?;
            // Only verifiably missing snapshot objects discard the observation:
            // the refs' and the retained history's (a lost mirror is rehydrated
            // with archived objects only, so a retained tip may be missing).
            let oids: Vec<Oid> = snap_c
                .refs
                .iter()
                .map(|r| r.oid.clone())
                .chain(snap_c.retained.iter().cloned())
                .collect();
            if !mirror
                .has_closure(&oids)
                .map_err(|e| JobError::Pipeline(e.to_string()))?
            {
                return Ok(BuildOutcome::MissingObjects);
            }
            let plan = match prepare(&mirror, &snap_c, current_manifest.as_ref(), &forge_c)
                .map_err(pipeline)?
            {
                Prepared::NoChange => return Ok(BuildOutcome::Built(None)),
                Prepared::Changes { plan } => plan,
            };
            let keep = |seg: &BuiltSegment| -> Result<(), JobError> {
                let path = pending_dir.join(format!("{aid_c}-{}.bundle", seg.desc.sha256));
                write_atomic(&path, &seg.bytes).map_err(internal)
            };
            let save = |seg: BuiltSegment| -> Result<BuildOutcome, JobError> {
                keep(&seg)?;
                Ok(BuildOutcome::Built(Some(seg.desc)))
            };
            let interim = |seg: BuiltSegment| -> Result<BuildOutcome, JobError> {
                keep(&seg)?;
                Ok(BuildOutcome::Interim(seg.desc))
            };
            // Segment target: a version that would list more than `max_segments`
            // segments is written as one checkpoint holding the complete history
            // (the list it replaces stays on Autonomi with the earlier versions).
            // A checkpoint over the segment cap is replaced by a compaction of
            // the longest run of adjacent segments that fits, in a version of
            // its own; only when no two adjacent segments fit together is a
            // segment appended past the target. Never less history.
            if let Some(m) = current_manifest.as_ref() {
                let listed = m.segments.len() + usize::from(plan.is_some());
                if !m.segments.is_empty() && listed > max_segments {
                    let mut fetch = |_: usize, d: &SegmentDesc| -> Result<Vec<u8>, String> {
                        // Within the build's reservation (2x the cap).
                        handle
                            .block_on(this.segment_bytes(&aid_c, d))
                            .map_err(|e| e.to_string())
                    };
                    // A checkpoint concatenates every stored segment and the
                    // change's own (built self-contained): the complete
                    // history, stored as it already is, so a mirror rebuilt
                    // from it never needs more than the list did plus the
                    // change (which admission reserved).
                    let stored: u64 = m.segments.iter().map(|d| d.size).sum();
                    let checkpoint = if stored > cap as u64 {
                        Err(PipelineError::Limit(format!(
                            "the history's {stored} bytes are over the {cap}-byte cap"
                        )))
                    } else {
                        plan.as_ref()
                            .map(|p| build_segment_capped(&mirror, p, cap))
                            .transpose()
                            .and_then(|change| {
                                concatenated_run(
                                    &mirror,
                                    m,
                                    0,
                                    m.segments.len(),
                                    change,
                                    cap,
                                    &mut fetch,
                                )
                            })
                    };
                    match checkpoint {
                        Ok(seg) => return save(seg),
                        Err(PipelineError::Limit(detail)) => {
                            // A compaction concatenates stored segments: the list it
                            // leaves rebuilds into no more than the list did (each
                            // segment's pack, now one header less per merged
                            // segment). That is all to check: admission keeps the
                            // room for the changes not archived yet against the
                            // list as it is, so a list that does not grow keeps it
                            // (a fetch obligation already archived by an interim
                            // version is not counted again).
                            let fits = |seg: &BuiltSegment, replaced: u64, _count: usize| {
                                seg.desc.size <= replaced
                            };
                            if let Some(seg) =
                                compaction(&mirror, m, cap, &fits, &mut fetch).map_err(pipeline)?
                            {
                                return interim(seg);
                            }
                            tracing::warn!(
                                "archive {aid_c}: no checkpoint or compaction fits ({detail}); adding an incremental segment"
                            );
                        }
                        Err(e) => return Err(pipeline(e)),
                    }
                }
            }
            match plan {
                None => Ok(BuildOutcome::Built(None)),
                Some(plan) => match build_segment_capped(&mirror, &plan, cap) {
                    Ok(seg) => save(seg),
                    // Too large for one segment: archive it in bounded parts, one
                    // version each, oldest commits first.
                    Err(PipelineError::Limit(detail)) => match fitting_part(&mirror, &plan, cap)
                        .map_err(pipeline)?
                    {
                        Some(seg) => interim(seg),
                        None => Err(JobError::Unsupported(format!(
                            "limit: a single commit's new objects exceed the segment cap ({detail})"
                        ))),
                    },
                    Err(e) => Err(pipeline(e)),
                },
            }
        })
        .await
        .map_err(internal)?;
        let hex = aid.to_hex();
        let (segment, interim) = match built {
            Ok(BuildOutcome::Built(seg)) => (seg, false),
            Ok(BuildOutcome::Interim(seg)) => (Some(seg), true),
            Ok(BuildOutcome::MissingObjects) => {
                // Nothing signed or uploaded yet, and the observation cannot be rebuilt.
                self.inner.db.clear_job(&hex)?;
                return Err(JobError::Pipeline(
                    "frozen snapshot objects are missing; snapshot discarded, will refetch"
                        .to_string(),
                ));
            }
            Err(JobError::Frozen(reason)) => {
                let row = self.job_row(aid)?;
                return Err(self.stop_archive(aid, &row, "frozen", &reason).await?);
            }
            Err(JobError::Unsupported(reason)) => {
                return Err(self.close_generation(aid, job.gen, &reason)?)
            }
            // Transient (git, IO): keep the observed snapshot and retry later.
            Err(other) => return Err(other),
        };
        // An interim version keeps the head's refs, HEAD and name (or, before
        // the first version, no refs): it only adds history. The archive stays
        // dirty (a newer generation), so the change itself follows at once.
        let (snapshot, forge) = if interim {
            let kept = match current.as_ref() {
                Some(o) => (
                    Snapshot {
                        head: o.manifest.head.clone(),
                        refs: o.manifest.refs.clone(),
                        retained: Vec::new(),
                    },
                    o.manifest.forge.clone(),
                ),
                None => (
                    Snapshot {
                        head: snapshot.head.clone(),
                        refs: Vec::new(),
                        retained: Vec::new(),
                    },
                    forge,
                ),
            };
            let row = self.job_row(aid)?;
            self.inner
                .db
                .bump_generation(&hex, row.forge_repo_id, now())?;
            kept
        } else {
            (snapshot, forge)
        };
        // Pre-validate the manifest this snapshot will produce (refs/segments/payload
        // limits) before uploading anything.
        if let Err(reason) =
            self.precheck_manifest(aid, current.as_ref(), &forge, &snapshot, segment.as_ref())
        {
            return Err(self.close_generation(aid, job.gen, &reason)?);
        }
        if interim {
            // It keeps the previous head: no public zip of it by itself.
            self.inner
                .db
                .set_snapshot_source(&hex, job.gen, SnapshotSource::Interim)?;
            job.snapshot = json(&SnapshotJson {
                head: snapshot.head.clone(),
                refs: snapshot.refs.clone(),
                retained: Vec::new(),
            })?;
            job.forge = json(&forge)?;
        }
        job.segment = segment.as_ref().map(json).transpose()?;
        job.phase = Phase::Built.name().to_string();
        self.inner.db.save_job(&hex, job, now())?;
        Ok(())
    }

    /// Close a generation that cannot be archived: drop its job, mark it
    /// clean, record why, and mark the archive stranded (the forge accepted
    /// history Autonomi does not hold): not drained, refusing pushes, until a
    /// later version is stored (reconciliation retries the forge's state).
    fn close_generation(&self, aid: &Digest, gen: u64, reason: &str) -> Result<JobError, JobError> {
        let hex = aid.to_hex();
        // Accepted history is not on Autonomi: say so (in the same transaction
        // as the generation's closing) until a later version stores it.
        let msg = format!("generation {gen} not archivable: {reason}");
        self.inner.db.close_generation(&hex, gen, &msg)?;
        Ok(JobError::Unsupported(msg))
    }

    fn precheck_manifest(
        &self,
        aid: &Digest,
        current: Option<&Opened>,
        forge: &ForgeInfo,
        snapshot: &Snapshot,
        segment: Option<&SegmentDesc>,
    ) -> Result<(), String> {
        let mut seg = segment.cloned();
        if let Some(s) = seg.as_mut() {
            if forge.visibility == Visibility::Public {
                s.autonomi = Some(Digest::of(b"precheck-placeholder-address"));
            }
        }
        let ctx = ArchiveContext {
            archive_id: *aid,
            forge: forge.clone(),
            epoch: 1,
        };
        let prev = current.map(|o| {
            (
                &o.manifest,
                o.payload_sha256,
                Some(Digest::of(b"precheck-prev")),
            )
        });
        let m = next_manifest(&ctx, prev, snapshot, seg, now());
        m.validate().map_err(|e| e.to_string())?;
        let payload = canonical(&m)?;
        if payload.len() > MAX_PAYLOAD_BYTES {
            return Err(format!("manifest payload would be {} bytes", payload.len()));
        }
        Ok(())
    }

    fn domain(aid: &Digest, row: &ArchiveRowRaw) -> String {
        if row.visibility.as_deref() == Some("private") {
            aid.to_hex()
        } else {
            "public".to_string()
        }
    }

    async fn store_segment(&self, aid: &Digest, job: &mut JobRow) -> Result<(), JobError> {
        let hex = aid.to_hex();
        let row = self.job_row(aid)?;
        let step = Unrecorded::new(&self.inner.store, self.inner.pay_turn.lock().await);
        if let Some(seg_json) = &job.segment {
            let desc: SegmentDesc = from_json(seg_json)?;
            let domain = Self::domain(aid, &row);
            if let Some(existing) = self.inner.db.segment(&domain, &desc.sha256.to_hex())? {
                // Dedup: identical segment already stored in this domain.
                job.segment_address = existing.address;
                job.private_datamap = existing.private_datamap;
                job.stored_sha = existing.stored_sha;
            } else {
                let _reservation =
                    match self.inner.budget.reserve(desc.size.saturating_mul(4)).await {
                        Ok(r) => r,
                        Err(e) => {
                            return Err(self.close_generation(
                                aid,
                                job.gen,
                                &format!("upload budget: {e}"),
                            )?)
                        }
                    };
                // A built segment lost or damaged before it reached the disk (a
                // host crash) is rebuilt: nothing is signed before it is stored,
                // so the job is dropped and the archive stays dirty.
                let read = tokio::fs::read(self.pending_path(aid, &desc.sha256)).await;
                let verified = match read {
                    Ok(bytes) => Some(Self::verify_off_thread(&desc, bytes).await?),
                    Err(_) => None,
                };
                let Some((bytes, true)) = verified else {
                    self.inner.db.clear_job(&hex)?;
                    self.inner
                        .db
                        .bump_generation(&hex, row.forge_repo_id, now())?;
                    return Err(JobError::Pipeline(
                        "the built segment was lost or damaged before it was stored; rebuilding it"
                            .to_string(),
                    ));
                };
                if row.visibility.as_deref() == Some("private") {
                    let key = self
                        .private_key(&row)
                        .ok_or_else(|| internal("missing private key"))?;
                    let (aid_c, sha) = (*aid, desc.sha256);
                    // The same nonce on every attempt at this segment: a
                    // retried upload sends the same bytes (stored, paid once).
                    let nonce = self.job_nonce(&hex, job, false, &sha)?;
                    let sealed = tokio::task::spawn_blocking(move || {
                        seal_private_with_nonce(&key, &aid_c, &sha, &bytes, &nonce)
                    })
                    .await
                    .map_err(internal)?
                    .map_err(internal)?;
                    job.stored_sha = Some(Digest::of(sealed.as_bytes()).to_hex());
                    let owner = self.job_owner(job)?;
                    let (payer, by) = self.payer(&owner, aid, "segment", desc.size).await?;
                    let id = self.begin_payment(
                        &owner,
                        aid,
                        row.head_version + 1,
                        "segment",
                        desc.size,
                        by,
                        &payer,
                    )?;
                    let datamap = self.finish_payment(id, payer.put_private_paid(sealed).await)?;
                    job.private_datamap = Some(datamap);
                } else {
                    let owner = self.job_owner(job)?;
                    let (payer, by) = self.payer(&owner, aid, "segment", desc.size).await?;
                    let id = self.begin_payment(
                        &owner,
                        aid,
                        row.head_version + 1,
                        "segment",
                        desc.size,
                        by,
                        &payer,
                    )?;
                    let address = self.finish_payment(id, payer.put_public_paid(bytes).await)?;
                    job.segment_address = Some(address.to_hex());
                }
            }
        }
        job.phase = Phase::SegmentStored.name().to_string();
        self.inner.db.save_job(&hex, job, now())?;
        step.recorded();
        Ok(())
    }

    async fn sign_manifest(&self, aid: &Digest, job: &mut JobRow) -> Result<(), JobError> {
        let hex = aid.to_hex();
        let row = self.job_row(aid)?;
        let snap: SnapshotJson = from_json(&job.snapshot)?;
        let forge: ForgeInfo = from_json(&job.forge)?;
        let mut segment: Option<SegmentDesc> = job.segment.as_deref().map(from_json).transpose()?;
        if let Some(seg) = segment.as_mut() {
            seg.autonomi = job
                .segment_address
                .as_deref()
                .and_then(|a| Digest::parse(a).ok());
        }
        let prev = if row.head_version == 0 {
            None
        } else {
            let opened = self
                .head(aid)
                .await
                .map_err(head_err)?
                .ok_or_else(|| internal("head manifest missing"))?;
            let addr = self
                .manifest_address(aid, row.head_version)
                .map_err(internal)?;
            Some((opened.manifest, opened.payload_sha256, addr))
        };
        let ctx = ArchiveContext {
            archive_id: *aid,
            forge,
            epoch: 1,
        };
        let snapshot = Snapshot {
            head: snap.head,
            refs: snap.refs,
            retained: snap.retained,
        };
        let manifest = next_manifest(
            &ctx,
            prev.as_ref().map(|(m, s, a)| (m, *s, *a)),
            &snapshot,
            segment,
            now(),
        );
        let envelope = match seal_manifest(&self.inner.key, &manifest) {
            Ok(e) => e,
            Err(e) => {
                return Err(self.close_generation(aid, job.gen, &format!("manifest: {e}"))?)
            }
        };
        job.envelope = Some(envelope);
        job.phase = Phase::ManifestSigned.name().to_string();
        self.inner.db.save_job(&hex, job, now())?;
        Ok(())
    }

    /// Store the signed envelope on Autonomi: public archives as public data
    /// (its address goes into the manifest chain and the Pointer), private
    /// archives sealed with the archive key (datamap kept in the DB). After the
    /// commit the DB keeps only where it lives and its SHA-256.
    async fn store_manifest(&self, aid: &Digest, job: &mut JobRow) -> Result<(), JobError> {
        let row = self.job_row(aid)?;
        let step = Unrecorded::new(&self.inner.store, self.inner.pay_turn.lock().await);
        let env = job
            .envelope
            .clone()
            .ok_or_else(|| internal("signed envelope missing"))?;
        if row.visibility.as_deref() == Some("private") {
            let key = self
                .private_key(&row)
                .ok_or_else(|| internal("missing private key"))?;
            let (aid_c, sha) = (*aid, Digest::of(&env));
            let nonce = self.job_nonce(&aid.to_hex(), job, true, &sha)?;
            let sealed = tokio::task::spawn_blocking(move || {
                seal_private_with_nonce(&key, &aid_c, &sha, &env, &nonce)
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            let owner = self.job_owner(job)?;
            let bytes = sealed.as_bytes().len() as u64;
            let (payer, by) = self.payer(&owner, aid, "manifest", bytes).await?;
            let id = self.begin_payment(
                &owner,
                aid,
                row.head_version + 1,
                "manifest",
                bytes,
                by,
                &payer,
            )?;
            let datamap = self.finish_payment(id, payer.put_private_paid(sealed).await)?;
            job.manifest_datamap = Some(datamap);
        } else {
            let owner = self.job_owner(job)?;
            let bytes = env.len() as u64;
            let (payer, by) = self.payer(&owner, aid, "manifest", bytes).await?;
            let id = self.begin_payment(
                &owner,
                aid,
                row.head_version + 1,
                "manifest",
                bytes,
                by,
                &payer,
            )?;
            let address = self.finish_payment(id, payer.put_public_paid(env).await)?;
            job.manifest_address = Some(address.to_hex());
        }
        job.phase = Phase::ManifestStored.name().to_string();
        self.inner.db.save_job(&aid.to_hex(), job, now())?;
        step.recorded();
        Ok(())
    }

    async fn commit(&self, aid: &Digest, job: &JobRow) -> Result<u64, JobError> {
        let hex = aid.to_hex();
        let row = self.job_row(aid)?;
        let envelope = job
            .envelope
            .clone()
            .ok_or_else(|| internal("signed envelope missing"))?;
        let opened = open_manifest(&envelope, &self.inner.key.public(), aid).map_err(internal)?;
        let m: &Manifest = &opened.manifest;
        let previous = self.head(aid).await.map_err(head_err)?;
        let mut outbox = Vec::new();
        if m.forge.visibility == Visibility::Public || self.inner.recovery_root.is_some() {
            outbox.push((
                "pointer".to_string(),
                json(&serde_json::json!({ "archive_id": hex }))?,
            ));
        }
        let source = self.inner.db.snapshot_source(&hex, job.gen)?;
        let public_source = source == SnapshotSource::Public;
        if public_source {
            // Queued in the commit's own transaction, only if the switch is on
            // then (`Db::commit`), replacing a waiting one: pushes in quick
            // succession share the newest version's zip. A switch turned on
            // meanwhile queues the head itself.
            outbox.push((
                PUBLIC_ZIP_AUTO_OUTBOX.to_string(),
                json(&ZipTarget { version: m.version })?,
            ));
        } else if source == SnapshotSource::Private && self.inner.db.public_zip_auto(&hex)? {
            // Archived while the repository was private: that ends the
            // automatic publication (an admin turns it on again).
            self.stop_auto_zips(aid, m.version)?;
        }
        for r in m.refs.iter().filter(|r| r.name.starts_with("refs/heads/")) {
            let changed = previous.as_ref().is_none_or(|p| {
                !p.manifest
                    .refs
                    .iter()
                    .any(|o| o.name == r.name && o.oid == r.oid)
            });
            if changed {
                let payload = StatusPayload {
                    forge_repo_id: row.forge_repo_id,
                    sha: r.oid.to_string(),
                    state: "success".to_string(),
                    description: format!("archived on Autonomi in manifest v{}", m.version),
                };
                outbox.push(("status".to_string(), json(&payload)?));
            }
        }
        let segment_desc: Option<SegmentDesc> =
            job.segment.as_deref().map(from_json).transpose()?;
        let domain = Self::domain(aid, &row);
        let seg_sha = segment_desc.as_ref().map(|d| d.sha256.to_hex());
        let segment = match (&segment_desc, &seg_sha) {
            (Some(d), Some(sha)) => Some((
                domain.as_str(),
                sha.as_str(),
                d.size,
                SegmentRow {
                    address: job.segment_address.clone(),
                    private_datamap: job.private_datamap.clone(),
                    stored_sha: job.stored_sha.clone(),
                },
            )),
            _ => None,
        };
        let payload_sha = opened.payload_sha256.to_hex();
        let envelope_sha = Digest::of(&envelope);
        let ok = self.inner.db.commit(&Commit {
            archive_id: &hex,
            gen: job.gen,
            version: m.version,
            payload_sha: &payload_sha,
            envelope_sha: &envelope_sha.to_hex(),
            manifest_address: job.manifest_address.as_deref(),
            manifest_datamap: job.manifest_datamap.as_deref(),
            full_name: &m.forge.full_name,
            segment,
            checkpoint: match (&previous, &segment_desc) {
                (Some(p), Some(d)) => replaced_run(&p.manifest, d).is_some(),
                _ => false,
            },
            outbox,
            public_source,
            now: now(),
        })?;
        if !ok {
            return Err(JobError::Conflict);
        }
        // The job row (with its write-ahead envelope) is gone: fold the WAL so no
        // frame still carries it. A reader holding a snapshot can delay this; it
        // is retried at the next commit and at the next start, and reported.
        if !self.inner.db.compact_wal().unwrap_or(false) {
            tracing::warn!(
                "archive.db WAL not emptied after a commit (a reader holds it); retried later"
            );
        }
        // Warm the hot manifest cache with the bytes just stored on Autonomi.
        let _ = write_atomic(
            &self.manifest_cache_path(aid, m.version, &envelope_sha),
            &envelope,
        );
        self.after_commit(aid, m, segment_desc.as_ref());
        Ok(m.version)
    }

    /// Post-commit housekeeping: archived tips get retention refs, pending refs
    /// go, and the pending segment moves into the cache (or aside if full).
    fn after_commit(&self, aid: &Digest, m: &Manifest, seg: Option<&SegmentDesc>) {
        if let Ok(mirror) = Mirror::open_or_init(&self.mirror_path(aid)) {
            let _ = mirror.mark_archived(&m.archived_tips());
            if let Ok(names) =
                mirror
                    .git()
                    .run_text(&["for-each-ref", "--format=%(refname)", PENDING_REFS])
            {
                let drops: String = names
                    .lines()
                    .filter(|l| !l.is_empty())
                    .map(|n| format!("delete {n}\n"))
                    .collect();
                if !drops.is_empty() {
                    let _ = mirror
                        .git()
                        .run_bytes(&["update-ref", "--stdin"], Some(drops.as_bytes()));
                }
            }
        }
        if let Some(d) = seg {
            let pending = self.pending_path(aid, &d.sha256);
            if pending.exists()
                && !self.cache_install(
                    &self.cache_path(&d.sha256),
                    d.size,
                    CacheSource::Rename(&pending),
                )
            {
                let _ = std::fs::rename(
                    &pending,
                    self.inner
                        .dirs
                        .evicted
                        .join(format!("{aid}-{}.bundle", d.sha256)),
                );
            }
        }
    }

    /// Process due outbox rows (Pointer publication and forge statuses) and
    /// reconcile recovery cards. Failed rows stay pending with backoff.
    /// Public zips wait for [`Self::process_public_zips`]: optional, and
    /// slow, they never hold up what makes pushes durable.
    ///
    /// # Errors
    /// DB errors (individual row failures are counted, not returned).
    pub async fn process_outbox(&self) -> Result<OutboxReport, JobError> {
        self.process_rows(false).await
    }

    /// Publish the due public zips (asked for, or automatic), one after the
    /// other; run it apart from [`Self::process_outbox`]. Failed ones stay
    /// pending with backoff.
    ///
    /// # Errors
    /// DB errors (individual row failures are counted, not returned).
    pub async fn process_public_zips(&self) -> Result<OutboxReport, JobError> {
        self.process_rows(true).await
    }

    async fn process_rows(&self, zips: bool) -> Result<OutboxReport, JobError> {
        let newest_first = self.inner.outbox_newest_first.load(Ordering::Relaxed);
        let mut report = OutboxReport::default();
        for row in self.inner.db.pending_outbox(newest_first, now())? {
            let zip = matches!(
                row.kind.as_str(),
                PUBLIC_ZIP_OUTBOX | PUBLIC_ZIP_AUTO_OUTBOX
            );
            if zip != zips {
                continue;
            }
            let res = match row.kind.as_str() {
                "pointer" => self.publish_pointer(&row.archive_id).await,
                PUBLIC_ZIP_OUTBOX => {
                    self.publish_public_zip(&row.archive_id, &row.payload, false)
                        .await
                }
                PUBLIC_ZIP_AUTO_OUTBOX => {
                    self.publish_public_zip(&row.archive_id, &row.payload, true)
                        .await
                }
                "status" => self.post_status(&row.payload).await,
                other => Err(internal(format!("unknown outbox kind {other}"))),
            };
            match res {
                Ok(()) => {
                    report.done += 1;
                    self.inner
                        .db
                        .outbox_result(row.id, &row.payload, None, now())?;
                }
                Err(e) => {
                    report.failed += 1;
                    tracing::warn!(
                        "archive {}: {} failed (retried later): {e}",
                        row.archive_id,
                        row.kind
                    );
                    // A zip's error is shown to its repository's readers:
                    // local paths are left out (the log above has them).
                    let shown = if zip {
                        reader_error(&e.to_string())
                    } else {
                        e.to_string()
                    };
                    self.inner
                        .db
                        .outbox_result(row.id, &row.payload, Some(&shown), now())?;
                }
            }
        }
        if !zips {
            for hex in self.inner.db.archives_with_pointer()? {
                if let Ok(aid) = Digest::parse(&hex) {
                    let _ = self.ensure_recovery_card(&aid);
                }
            }
        }
        Ok(report)
    }

    /// Post a status for the *current* name of the stable repository id.
    async fn post_status(&self, payload: &str) -> Result<(), JobError> {
        let p: StatusPayload = from_json(payload)?;
        let info = match self.inner.forge.repo_by_id(p.forge_repo_id).await {
            Ok(i) => i,
            // Deleted repository: nothing to report on; the row is finished.
            Err(ForgeError::NotFound) => return Ok(()),
            Err(e) => return Err(forge_err(e)),
        };
        self.inner
            .forge
            .post_status(&info.full_name, &p.sha, &p.state, &p.description)
            .await
            .map_err(forge_err)
    }

    /// Point the archive's Pointer at the **current** committed head, never lower.
    /// Serialized with jobs by the per-archive lock; fails closed when the
    /// current target cannot be verified or equivocates.
    async fn publish_pointer(&self, hex: &str) -> Result<(), JobError> {
        let aid = Digest::parse(hex).map_err(JobError::Internal)?;
        let lock = lock_for(&self.inner.archive_locks, aid);
        let _archive = lock.lock().await;
        let row = self.job_row(&aid)?;
        if row.head_version == 0 {
            return Ok(());
        }
        if row.visibility.as_deref() == Some("private") {
            return match self.inner.recovery_root.clone() {
                Some(root) => self.publish_sealed_pointer(&aid, &row, &root).await,
                None => Ok(()),
            };
        }
        let head_addr = self
            .manifest_address(&aid, row.head_version)
            .map_err(internal)?
            .ok_or_else(|| internal("head manifest has no address"))?;
        let head_sha = self
            .inner
            .db
            .manifest(hex, row.head_version)?
            .map(|r| r.payload_sha)
            .unwrap_or_default();
        // Known, or derived: a Pointer write that landed before the archiver
        // could save it (a crash, a lost answer) is found here, not paid again.
        if let Some(pointer) = self.known_pointer(&aid, &row) {
            if let Some(target) = self.inner.store.pointer_get(pointer).await? {
                if target == head_addr {
                    self.inner
                        .db
                        .set_pointer(hex, &pointer, row.head_version, now())?;
                    return self.ensure_recovery_card(&aid);
                }
                let env = self.inner.store.get_public(target).await?;
                let current = open_manifest(&env, &self.inner.key.public(), &aid).map_err(|e| {
                    internal(format!(
                        "pointer target unverifiable, refusing to overwrite: {e}"
                    ))
                })?;
                if current.manifest.version > row.head_version {
                    return Err(internal("pointer is ahead of the committed head"));
                }
                if current.manifest.version == row.head_version
                    && current.payload_sha256.to_hex() != head_sha
                {
                    return Err(internal(
                        "pointer target equivocates with the committed head",
                    ));
                }
            }
        }
        let owner = owner_of(row.full_name.as_deref().unwrap_or_default());
        let step = Unrecorded::new(&self.inner.store, self.inner.pay_turn.lock().await);
        let (payer, by) = self.payer(&owner, &aid, "pointer", 0).await?;
        let id = self.begin_payment(&owner, &aid, row.head_version, "pointer", 0, by, &payer)?;
        let pointer = self.finish_payment(
            id,
            payer
                .pointer_publish_paid(self.pointer_seed(&aid), head_addr)
                .await,
        )?;
        self.inner
            .db
            .set_pointer(hex, &pointer, row.head_version, now())?;
        step.recorded();
        self.ensure_recovery_card(&aid)
    }

    /// The sealed archive's Pointer: it targets a recovery record (sealed
    /// under the operator's recovery root, stored on Autonomi) holding the
    /// archive's data key and the capabilities of its head manifest and of
    /// every segment that manifest lists. With the root and the recovery card,
    /// `forge-cli recover` rebuilds the archive from Autonomi alone. The
    /// Pointer never moves to a lower version, and an equal version must be
    /// the same manifest.
    async fn publish_sealed_pointer(
        &self,
        aid: &Digest,
        row: &ArchiveRowRaw,
        root: &RecoveryRoot,
    ) -> Result<(), JobError> {
        let hex = aid.to_hex();
        let mrow = self
            .inner
            .db
            .manifest(&hex, row.head_version)?
            .ok_or_else(|| internal("head manifest row missing"))?;
        if let Some(pointer) = self.known_pointer(aid, row) {
            if let Some(target) = self.inner.store.pointer_get(pointer).await? {
                let sealed = self.inner.store.get_public(target).await?;
                let current = open_record(root, aid, &sealed).map_err(|e| {
                    internal(format!(
                        "pointer target is not this archive's record ({e}); refusing to overwrite"
                    ))
                })?;
                let current: RecoveryRecord =
                    from_json(std::str::from_utf8(&current).map_err(internal)?)?;
                if current.version > row.head_version {
                    return Err(internal("pointer is ahead of the committed head"));
                }
                if current.version == row.head_version {
                    if current.manifest.envelope_sha256 != mrow.envelope_sha {
                        return Err(internal(
                            "pointer target equivocates with the committed head",
                        ));
                    }
                    let stored = self.inner.db.artifacts(&hex)?.len();
                    if current.artifacts.len() >= stored {
                        self.inner
                            .db
                            .set_pointer(&hex, &pointer, row.head_version, now())?;
                        self.inner
                            .db
                            .set_record_artifacts(&hex, current.artifacts.len() as u64)?;
                        return self.ensure_recovery_card(aid);
                    }
                    // Same head, newer artifacts: the record is republished.
                }
            }
        }
        let head = self
            .head(aid)
            .await
            .map_err(head_err)?
            .ok_or_else(|| internal("sealed archive without a head manifest"))?;
        let key = self
            .private_key(row)
            .ok_or_else(|| internal("sealed archive without a key"))?;
        let domain = Self::domain(aid, row);
        let mut segments = Vec::with_capacity(head.manifest.segments.len());
        for seg in &head.manifest.segments {
            let srow = self
                .inner
                .db
                .segment(&domain, &seg.sha256.to_hex())?
                .ok_or_else(|| internal(format!("segment {} has no stored row", seg.sha256)))?;
            segments.push(RecordSegment {
                sha256: seg.sha256.to_hex(),
                stored_sha256: srow
                    .stored_sha
                    .ok_or_else(|| internal("sealed segment without a stored hash"))?,
                datamap: STANDARD.encode(
                    srow.private_datamap
                        .ok_or_else(|| internal("sealed segment without a datamap"))?,
                ),
            });
        }
        let record = RecoveryRecord {
            schema: RECOVERY_RECORD_SCHEMA.to_string(),
            archive_id: hex.clone(),
            version: row.head_version,
            key: hex::encode(key.to_bytes()),
            manifest: RecordManifest {
                envelope_sha256: mrow.envelope_sha.clone(),
                payload_sha256: mrow.payload_sha.clone(),
                datamap: STANDARD.encode(
                    mrow.private_datamap
                        .clone()
                        .ok_or_else(|| internal("sealed manifest without a datamap"))?,
                ),
            },
            segments,
            artifacts: self
                .inner
                .db
                .artifacts(&hex)?
                .into_iter()
                .map(|a| RecordArtifact {
                    uuid: a.uuid,
                    tag: record_name(a.tag),
                    release_name: record_name(a.release_name),
                    name: record_name(a.name),
                    size: a.size,
                    sha256: a.sha256,
                    stored_sha256: a.stored_sha256,
                    datamap: STANDARD.encode(a.datamap),
                })
                .collect(),
        };
        let listed = record.artifacts.len() as u64;
        let plain = serde_json::to_vec(&record).map_err(internal)?;
        let sealed = seal_record(root, aid, &plain).map_err(internal)?;
        let owner = owner_of(row.full_name.as_deref().unwrap_or_default());
        let bytes = sealed.len() as u64;
        let step = Unrecorded::new(&self.inner.store, self.inner.pay_turn.lock().await);
        // Both writes are admitted before either pays: the Pointer is not
        // refused once its record is paid for.
        let (payer, by) = self.payer(&owner, aid, "record", bytes).await?;
        let (pointer_payer, pointer_by) = self.payer(&owner, aid, "pointer", 0).await?;
        let id = self.begin_payment(&owner, aid, row.head_version, "record", bytes, by, &payer)?;
        let target = self.finish_payment(id, payer.put_public_paid(sealed).await)?;
        let (payer, by) = (pointer_payer, pointer_by);
        let id = self.begin_payment(&owner, aid, row.head_version, "pointer", 0, by, &payer)?;
        let pointer = self.finish_payment(
            id,
            payer
                .pointer_publish_paid(self.pointer_seed(aid), target)
                .await,
        )?;
        self.inner
            .db
            .set_pointer(&hex, &pointer, row.head_version, now())?;
        self.inner.db.set_record_artifacts(&hex, listed)?;
        step.recorded();
        self.ensure_recovery_card(aid)
    }

    /// Publish the requested public zip ([`public_zip`]) of `hex`'s
    /// committed head, if its repository is public and that version has none
    /// yet. The request is done when it returns `Ok`; an error keeps it
    /// pending (retried with backoff, and shown on the archive page).
    /// Publish the public zip an outbox row asks for (`payload`: a
    /// [`ZipTarget`]; `auto`: an automatic one). A zip that will not be
    /// published (a private repository or version, too large...) settles the
    /// row with its reason kept for the archive page; a failure to store it
    /// is retried.
    async fn publish_public_zip(
        &self,
        hex: &str,
        payload: &str,
        auto: bool,
    ) -> Result<(), JobError> {
        let aid = Digest::parse(hex).map_err(JobError::Internal)?;
        // A row from before versions were named asks for the head.
        let version = serde_json::from_str::<ZipTarget>(payload)
            .ok()
            .map(|t| t.version);
        // No archive lock: archiving goes on meanwhile (the zip reads a
        // committed version, from the view under its own lock).
        if let Ok(mut running) = self.inner.zip_running.lock() {
            *running = Some((hex.to_string(), version));
        }
        let published = self.publish_public_zip_locked(&aid, version, auto).await;
        if let Ok(mut running) = self.inner.zip_running.lock() {
            *running = None;
        }
        self.release_unadmitted(&zip_slot(hex));
        // An automatic one turned off meanwhile is no failure to report: no
        // row is left to retry it.
        let cancelled = auto && !self.inner.db.public_zip_auto(hex).unwrap_or(false);
        // The other kind's request, waiting after a failure of its own, keeps
        // the archive reported as failing whatever this one did.
        let other = if auto {
            PUBLIC_ZIP_OUTBOX
        } else {
            PUBLIC_ZIP_AUTO_OUTBOX
        };
        let other_failing = self
            .inner
            .db
            .pending_of(hex, &[other])
            .ok()
            .flatten()
            .is_some_and(|(_, e)| e.is_some());
        let failing = match &published {
            Err(e) if !cancelled => Some(Some(e.to_string())),
            _ if other_failing => None,
            _ => Some(None),
        };
        if let Some(failing) = failing {
            if let Err(e) = self
                .inner
                .db
                .set_public_zip_failing(hex, failing.as_deref(), now())
            {
                tracing::warn!("archive {aid}: public zip health not recorded: {e}");
            }
        }
        published
    }

    /// Archives whose public zip keeps failing: archive id, since when
    /// (Unix seconds), the latest reason.
    #[must_use]
    pub fn public_zip_failures(&self) -> Vec<(String, u64, String)> {
        self.inner.db.public_zips_failing().unwrap_or_default()
    }

    /// Clear `hex`'s public zip failure from health unless a zip asked for
    /// still waits (its own failure stays reported).
    fn clear_failing_unless_asked(&self, hex: &str) -> Result<(), DbError> {
        if self
            .inner
            .db
            .pending_of(hex, &[PUBLIC_ZIP_OUTBOX])?
            .is_none()
        {
            self.inner.db.set_public_zip_failing(hex, None, now())?;
        }
        Ok(())
    }

    /// The repository of `aid` was seen private (a job's look, the
    /// reconciler's, a push's admission): no snapshot taken across this is
    /// published as a public zip, and automatic zips stop.
    ///
    /// # Errors
    /// DB errors.
    pub fn note_private(&self, aid: &Digest) -> Result<(), ArchiverError> {
        let hex = aid.to_hex();
        self.inner.db.note_private(&hex)?;
        let head = self.inner.db.archive(&hex)?.map_or(0, |r| r.head_version);
        self.stop_auto_zips(aid, head)
            .map_err(|e| ArchiverError::Io(e.to_string()))
    }

    /// Turn `aid`'s automatic public zips off because `version` was archived
    /// while the repository was private (or it is private now), and drop the
    /// one waiting.
    fn stop_auto_zips(&self, aid: &Digest, version: u64) -> Result<(), JobError> {
        let hex = aid.to_hex();
        if self.inner.db.public_zip_auto(&hex)? {
            self.inner
                .db
                .switch_public_zip_auto(&hex, false, "", now())?;
            self.clear_failing_unless_asked(&hex)?;
            self.inner.db.set_public_zip_problem(
                &hex,
                Some((
                    version,
                    "the repository was private: automatic public zips were turned off",
                    false,
                )),
                now(),
            )?;
            tracing::info!(
                "archive {aid}: automatic public zips turned off: the repository was private at v{version}"
            );
        }
        Ok(())
    }

    /// The repository of `repo_id` if it is public now (`None`: private,
    /// internal, hidden through its owner, or deleted).
    async fn public_repo(&self, repo_id: u64) -> Result<Option<RepoInfo>, JobError> {
        match self.inner.forge.repo_by_id(repo_id).await {
            Ok(i) if !i.private => Ok(Some(i)),
            Ok(_) | Err(ForgeError::NotFound) => Ok(None),
            Err(e) => Err(forge_err(e)),
        }
    }

    /// Is the zip of `commit` (on `branch`) still wanted? Exactly what
    /// anyone, signed in or not, reads from the forge as the repository's
    /// default branch now, for the same repository, and (an automatic one,
    /// `auto`) its switch still on: else [`StoreError::Withdrawn`] with why
    /// (`Unavailable`: the forge could not say, or the repository changed
    /// hands: prepared again). The forge is asked first and the switch read
    /// after it: nothing is awaited after the switch.
    async fn zip_wanted(
        &self,
        aid: &Digest,
        info: &RepoInfo,
        branch: &str,
        commit: &str,
        auto: bool,
    ) -> Result<(), StoreError> {
        let looked = match self.inner.forge.public_head(info).await {
            // Another repository at that name now (a transfer, a rename and a
            // reuse): prepared again, for whoever owns it.
            Ok(Some(head)) if head.id != info.id || head.full_name != info.full_name => {
                return Err(StoreError::Unavailable(
                    "the repository was renamed or transferred while its zip was prepared; prepared again".to_string(),
                ))
            }
            Ok(Some(head)) if head.branch != branch => Err(format!(
                "the forge's default branch is now {:?}, not {branch:?}: the next version can be published",
                head.branch
            )),
            Ok(Some(head)) if head.tip.as_deref() == Some(commit) => Ok(()),
            Ok(Some(_)) => Err(format!(
                "the forge's default branch ({branch}) is no longer this version's commit: the next version can be published"
            )),
            Ok(None) => {
                let _ = self.note_private(aid);
                Err("anyone not signed in can no longer read the repository (it is private, or hidden)".to_string())
            }
            Err(e) => {
                return Err(StoreError::Unavailable(format!(
                    "the forge could not say whether it is public: {e}"
                )))
            }
        };
        looked.map_err(StoreError::Withdrawn)?;
        let hex = aid.to_hex();
        if auto && !self.inner.db.public_zip_auto(&hex).unwrap_or(false) {
            return Err(StoreError::Withdrawn(
                "its automatic zips were turned off while it was prepared".to_string(),
            ));
        }
        // Its funds are still set aside (a reservation left waiting too long
        // is released, and another push may have taken them): else it is
        // tried again, reserving afresh.
        let held = self
            .inner
            .unadmitted
            .lock()
            .ok()
            .and_then(|g| g.get(&zip_slot(&hex)).cloned())
            .unwrap_or_default();
        if !held
            .iter()
            .all(|id| self.inner.db.reservation_held(*id).unwrap_or(false))
        {
            return Err(StoreError::Unavailable(
                "the funds set aside for it were released while it waited; tried again".to_string(),
            ));
        }
        Ok(())
    }

    async fn publish_public_zip_locked(
        &self,
        aid: &Digest,
        version: Option<u64>,
        auto: bool,
    ) -> Result<(), JobError> {
        let hex = aid.to_hex();
        let row = self.job_row(aid)?;
        let version = version.unwrap_or(row.head_version);
        if version == 0 || version > row.head_version || row.state == "tombstoned" {
            return Ok(());
        }
        // Turned off since it was queued.
        if auto && !self.inner.db.public_zip_auto(&hex)? {
            return Ok(());
        }
        if self.inner.db.public_zip(&hex, version)?.is_some() {
            return Ok(());
        }
        // `permanent`: asking again for this version cannot help.
        let not_published = |why: &str, permanent: bool| -> Result<(), JobError> {
            tracing::info!("archive {aid}: no public zip of v{version}: {why}");
            self.inner
                .db
                .set_public_zip_problem(&hex, Some((version, why, permanent)), now())?;
            Ok(())
        };
        if !self.inner.db.version_public(&hex, version)? {
            return not_published(
                "it was archived while the repository was not public: only a version archived while it is public is published",
                true,
            );
        }
        let Some(info) = self.public_repo(row.forge_repo_id).await? else {
            // Seen private (or gone), whichever request looked.
            self.note_private(aid)
                .map_err(|e| JobError::Internal(e.to_string()))?;
            return not_published(
                "the repository is not public now (private, or deleted)",
                false,
            );
        };
        let Some(envelope) = self
            .manifest_envelope(aid, version)
            .await
            .map_err(head_err)?
        else {
            return not_published("its manifest is not recorded", true);
        };
        let opened = open_manifest(&envelope, &self.inner.key.public(), aid).map_err(internal)?;
        let Some(commit) = zip_commit(&opened.manifest) else {
            return not_published("its HEAD names no archived branch", true);
        };
        let name = zip_name(&info.full_name);
        let cap = self.segment_cap();
        // The archived history up to the head: every archived version's
        // commits are in it.
        let (view, _) = self.view_repo(aid).await?;
        // Built on disk (one file per archive, replaced each time): its bytes
        // come into memory only for the upload, under the pay turn and a
        // budget reservation, as a segment's do.
        // (Absolute: git runs inside the view, and a relative state folder
        // would put it there.) Removed after this attempt, whatever happens.
        let staged = StagedZip(absolute(
            &self.inner.dirs.pending.join(format!("{aid}.public-zip")),
        )?);
        let file = staged.0.clone();
        // The view is not rebuilt while the zip reads it.
        let guard = lock_for(&self.inner.view_locks, *aid).lock_owned().await;
        let (commit_c, name_c, file_c) = (commit.clone(), name.clone(), file.clone());
        let built = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            public_zip::zip_to_file(&view, &commit_c, &name_c, cap, &file_c)
        })
        .await
        .map_err(internal)?;
        let size = match built {
            Ok(n) => n,
            // Too slow (the machine busy): asking again may do; too large:
            // never for this version.
            Err(GitError::Limit { detail, .. }) if detail.contains("deadline") => {
                return not_published(
                    &format!(
                        "zipping its files took over {} s: ask again later",
                        ZIP_DEADLINE.as_secs()
                    ),
                    false,
                );
            }
            Err(GitError::Limit { .. }) => {
                return not_published(&format!("its files make a zip over {cap} bytes"), true);
            }
            // (Its words name local paths: the log has them, readers see a
            // fixed reason.)
            Err(e) => {
                tracing::warn!("archive {aid}: public zip of v{version} not built: {e}");
                return Err(JobError::Pipeline(
                    "the zip could not be built (the archiver's log says why)".to_string(),
                ));
            }
        };
        // Built: is it still the same repository, under the same owner (who
        // pays)? A transfer or a rename meanwhile: prepared again.
        match self.public_repo(row.forge_repo_id).await? {
            Some(now) if now.full_name == info.full_name => {}
            Some(_) => {
                return Err(JobError::Forge(
                    "the repository was renamed or transferred while its zip was prepared; prepared again".to_string(),
                ))
            }
            None => {
                self.note_private(aid).map_err(|e| JobError::Internal(e.to_string()))?;
                return not_published(
                    "the repository stopped being public while its zip was prepared",
                    false,
                );
            }
        }
        let owner = owner_of(&info.full_name);
        let branch = opened
            .manifest
            .head
            .strip_prefix("refs/heads/")
            .unwrap_or(&opened.manifest.head)
            .to_string();
        // Still wanted before any funds are reserved (an obsolete request is
        // settled even when it could not be paid for); asked again, last,
        // inside the paid write.
        match self.zip_wanted(aid, &info, &branch, &commit, auto).await {
            Ok(()) => {}
            Err(StoreError::Withdrawn(why)) => return not_published(&why, false),
            Err(e) => return Err(JobError::from(e)),
        }
        // The pay turn (no other write is paid until this one is recorded),
        // then the memory its upload needs (the zip and its encryption), in
        // that order, as for a segment.
        let step = Unrecorded::new(&self.inner.store, self.inner.pay_turn.lock().await);
        let _memory = self
            .inner
            .budget
            .reserve(size.saturating_mul(4))
            .await
            .map_err(internal)?;
        let bytes = tokio::fs::read(&file).await.map_err(internal)?;
        if bytes.len() as u64 != size {
            return Err(internal("the public zip changed on disk before its upload"));
        }
        let sha = Digest::of(&bytes);
        let (payer, by) = self.payer(&owner, aid, PUBLIC_ZIP, size).await?;
        let id = self.begin_payment(&owner, aid, version, PUBLIC_ZIP, size, by, &payer)?;
        // The last word, inside the paid write once the wallet is ready and
        // just before anything is sent: the zip holds exactly what anyone,
        // signed in or not, reads from the forge as its default branch now,
        // and (an automatic one) the switch is still on.
        let ready = self.zip_wanted(aid, &info, &branch, &commit, auto);
        let address = match payer.put_public_paid_if(bytes, ready).await {
            Err(PaidError {
                error: StoreError::Withdrawn(why),
                paid,
            }) => {
                self.inner.db.finish_payment(id, paid, "withdrawn")?;
                step.recorded();
                return not_published(&why, false);
            }
            // A refusal of the payment gate (a halt, a limit, a lapsed lease)
            // names files: the log has it, readers see a fixed reason.
            Err(PaidError {
                error: StoreError::Refused(why),
                paid,
            }) => {
                tracing::warn!("archive {aid}: public zip of v{version} not paid: {why}");
                self.finish_payment(
                    id,
                    Err::<(Digest, Paid), _>(PaidError {
                        error: StoreError::Refused(
                            "the archiver pays nothing now (spending is halted, or a spend limit is reached: ./run.sh status says why)".to_string(),
                        ),
                        paid,
                    }),
                )?
            }
            res => self.finish_payment(id, res)?,
        };
        self.inner.db.insert_public_zip(
            &hex,
            &PublicZipRow {
                version,
                commit,
                name,
                address: address.to_hex(),
                bytes: size,
                sha256: sha.to_hex(),
                published_at: now(),
            },
        )?;
        self.inner.db.set_public_zip_problem(&hex, None, now())?;
        step.recorded();
        tracing::info!("archive {aid}: public zip of v{version} stored at {address}");
        Ok(())
    }

    /// Store `aid`'s new release attachments on Autonomi (sealed archives
    /// only), at most [`ARTIFACTS_PER_PASS`] per call, then republish the
    /// recovery record when it lists fewer than are stored. Attachments are
    /// immutable: one already stored (by UUID) is never fetched again, and one
    /// the forge deletes stays stored. Returns how many were stored.
    ///
    /// # Errors
    /// Forge, store, payment or DB errors (the next call retries).
    pub async fn sync_artifacts(&self, aid: &Digest) -> Result<usize, JobError> {
        self.sync_artifacts_until(aid, None).await
    }

    /// [`Self::sync_artifacts`], starting no attachment after `deadline`
    /// once one is stored (the rest wait for the next call). Why attachments
    /// are not being stored (an error, one over the size limit, the archive
    /// full) is kept for [`Self::attachment_problems`] until a call stores
    /// everything there is.
    ///
    /// # Errors
    /// As [`Self::sync_artifacts`].
    pub async fn sync_artifacts_until(
        &self,
        aid: &Digest,
        deadline: Option<Instant>,
    ) -> Result<usize, JobError> {
        let hex = aid.to_hex();
        let r = self.sync_artifacts_inner(aid, deadline).await;
        // Whatever happened, nothing stays reserved for these writes.
        self.release_unadmitted(&hex);
        // Health is anonymous: it gets a fixed reason, never names (an
        // owner's, a file's); the detail goes to the log.
        let problem = match &r {
            Ok((_, standing)) => standing.clone(),
            Err(e) => {
                tracing::warn!("archive {aid}: release attachments: {e}");
                Some("storing them failed (the archiver's log says why)".to_string())
            }
        };
        if let Ok(mut map) = self.inner.artifact_problems.lock() {
            match problem {
                None => {
                    map.remove(&hex);
                }
                Some(why) => {
                    let since = map.get(&hex).map_or_else(now, |(s, _)| *s);
                    map.insert(hex, (since, why));
                }
            }
        }
        r.map(|(stored, _)| stored)
    }

    /// Archives whose release attachments are not being stored: archive id,
    /// since when (Unix seconds), the latest reason.
    #[must_use]
    pub fn attachment_problems(&self) -> Vec<(String, u64, String)> {
        self.inner
            .artifact_problems
            .lock()
            .map(|m| {
                m.iter()
                    .map(|(k, (s, w))| (k.clone(), *s, w.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// How many were stored, and why some cannot be (`None`: nothing stands
    /// in the way).
    async fn sync_artifacts_inner(
        &self,
        aid: &Digest,
        deadline: Option<Instant>,
    ) -> Result<(usize, Option<String>), JobError> {
        let hex = aid.to_hex();
        let row = self.job_row(aid)?;
        if row.visibility.as_deref() != Some("private")
            || row.state != "active"
            || row.head_version == 0
        {
            return Ok((0, None));
        }
        let info = match self.inner.forge.repo_by_id(row.forge_repo_id).await {
            Ok(i) => i,
            Err(ForgeError::NotFound) => return Ok((0, None)),
            Err(e) => return Err(forge_err(e)),
        };
        let known: HashSet<String> = self.inner.db.artifact_uuids(&hex)?.into_iter().collect();
        let listed = self
            .inner
            .forge
            .release_assets(&info)
            .await
            .map_err(forge_err)?;
        // A release published, or made a draft, since an attachment was
        // stored: who the archive lists it to follows (drafts: writers only).
        let drafts: Vec<(String, bool)> = listed
            .iter()
            .filter(|a| known.contains(&a.uuid))
            .map(|a| (a.uuid.clone(), a.draft))
            .collect();
        self.inner.db.set_artifact_drafts(&hex, &drafts)?;
        let (fitting, too_big): (Vec<ReleaseAsset>, Vec<ReleaseAsset>) = listed
            .into_iter()
            .filter(|a| valid_uuid(&a.uuid) && !known.contains(&a.uuid))
            .partition(|a| a.size <= MAX_ARTIFACT_BYTES);
        // One over the limit is never stored (said, for health) and never
        // keeps the ones after it waiting.
        if let Some(a) = too_big.first() {
            tracing::warn!(
                "archive {aid}: {} release attachment(s) over {MAX_ARTIFACT_BYTES} bytes are not stored (first: {}, {} bytes)",
                too_big.len(),
                a.name,
                a.size
            );
        }
        let mut standing = (!too_big.is_empty()).then(|| {
            format!(
                "{} attachment(s) over {MAX_ARTIFACT_BYTES} bytes are not stored",
                too_big.len()
            )
        });
        // One whose download failed in the last hour waits (reported),
        // and the ones after it go first.
        let recently_failed = |uuid: &str| {
            self.inner.artifact_failures.lock().is_ok_and(|m| {
                m.get(uuid)
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(ARTIFACT_RETRY_SECS))
            })
        };
        let (waiting, fitting): (Vec<ReleaseAsset>, Vec<ReleaseAsset>) =
            fitting.into_iter().partition(|a| recently_failed(&a.uuid));
        let mut unfetched = waiting.len();
        let room =
            usize::try_from(MAX_ARTIFACTS.saturating_sub(known.len() as u64)).unwrap_or(usize::MAX);
        if room == 0 && !fitting.is_empty() {
            standing = Some(format!(
                "{MAX_ARTIFACTS} release attachments are stored, the most one archive holds: {} newer one(s) are not",
                fitting.len()
            ));
        }
        let assets: Vec<ReleaseAsset> = fitting
            .into_iter()
            .take(ARTIFACTS_PER_PASS.min(room))
            .collect();
        // Nothing new (most passes): no further forge request.
        if assets.is_empty() {
            if unfetched > 0 && standing.is_none() {
                standing = Some(format!(
                    "{unfetched} attachment(s) could not be downloaded from the forge (the archiver's log says which)"
                ));
            }
            return Ok((0, standing));
        }
        // Releases are listed by name: the name must still denote this
        // repository after the listing (a rename and a reused name meanwhile
        // would list another repository's attachments).
        let again = self
            .inner
            .forge
            .repo_by_id(row.forge_repo_id)
            .await
            .map_err(forge_err)?;
        if again.full_name != info.full_name {
            return Err(JobError::Forge(
                "the repository was renamed while its releases were listed; retrying at the next pass".to_string(),
            ));
        }
        let key = self
            .private_key(&row)
            .ok_or_else(|| internal("sealed archive without a key"))?;
        let owner = owner_of(&info.full_name);
        self.ensure_account(&owner).await?;
        let mut stored = 0usize;
        let failed = |uuid: &str| {
            if let Ok(mut m) = self.inner.artifact_failures.lock() {
                if m.len() > 10_000 {
                    m.clear();
                }
                m.insert(uuid.to_string(), Instant::now());
            }
        };
        for asset in assets {
            // At least one per call, so the archive always moves on.
            if stored > 0 && deadline.is_some_and(|d| Instant::now() >= d) {
                break;
            }
            // One that cannot be downloaded (its file missing in the forge)
            // is skipped and reported: the others are stored all the same.
            let bytes = match self
                .inner
                .forge
                .download_asset(&info, &asset, MAX_ARTIFACT_BYTES)
                .await
            {
                Ok(b) if b.len() as u64 == asset.size => b,
                Ok(b) => {
                    tracing::warn!(
                        "archive {aid}: attachment {}: the forge sent {} bytes, it lists {}",
                        asset.name,
                        b.len(),
                        asset.size
                    );
                    failed(&asset.uuid);
                    unfetched = unfetched.saturating_add(1);
                    continue;
                }
                Err(e) => {
                    tracing::warn!("archive {aid}: attachment {}: {e}", asset.name);
                    failed(&asset.uuid);
                    unfetched = unfetched.saturating_add(1);
                    continue;
                }
            };
            let sha = Digest::of(&bytes);
            let (key_c, aid_c) = (key.clone(), *aid);
            // Derived from the attachment and its content: a retried upload
            // (lost answer, crash) stores the same bytes and pays nothing new.
            let nonce = derived_nonce(
                &key,
                ARTIFACT_NONCE_DOMAIN,
                &[asset.uuid.as_bytes(), &sha.0],
            );
            let sealed = tokio::task::spawn_blocking(move || {
                seal_private_with_nonce(&key_c, &aid_c, &sha, &bytes, &nonce)
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            let stored_sha = Digest::of(sealed.as_bytes());
            let size = sealed.as_bytes().len() as u64;
            let step = Unrecorded::new(&self.inner.store, self.inner.pay_turn.lock().await);
            let (payer, by) = self.payer(&owner, aid, "artifact", size).await?;
            let id =
                self.begin_payment(&owner, aid, row.head_version, "artifact", size, by, &payer)?;
            let datamap = self.finish_payment(id, payer.put_private_paid(sealed).await)?;
            self.inner.db.insert_artifact(
                &hex,
                &ArtifactRow {
                    uuid: asset.uuid.clone(),
                    asset_id: asset.asset_id,
                    release_id: asset.release_id,
                    tag: asset.tag.clone(),
                    release_name: asset.release_name.clone(),
                    name: asset.name.clone(),
                    size: asset.size,
                    sha256: sha.to_hex(),
                    stored_sha256: stored_sha.to_hex(),
                    datamap,
                    archived_at: now(),
                    draft: asset.draft,
                },
            )?;
            step.recorded();
            stored += 1;
            tracing::info!(
                "archive {aid}: release attachment {} ({}) stored",
                asset.name,
                asset.tag
            );
        }
        let total = self.inner.db.artifact_count(&hex)?;
        let published = if total > self.inner.db.record_artifacts(&hex)?
            && self.inner.recovery_root.is_some()
        {
            self.publish_pointer(&hex).await
        } else {
            Ok(())
        };
        published?;
        if unfetched > 0 && standing.is_none() {
            standing = Some(format!(
                "{unfetched} attachment(s) could not be downloaded from the forge (the archiver's log says which)"
            ));
        }
        Ok((stored, standing))
    }

    /// Make sure the archive account `login` belongs to the forge account now
    /// holding that name (its permanent id): bound on first use; when the name
    /// has changed hands, everything kept for the previous holder is set
    /// aside (`Db::retire_account`) and a fresh account starts. Without an id
    /// from the forge (no such account, or a forge without ids) nothing is
    /// bound.
    ///
    /// # Errors
    /// Forge or DB errors (the caller refuses: fail closed).
    pub async fn ensure_account(&self, login: &str) -> Result<(), JobError> {
        let _one_at_a_time = self.inner.account_lock.lock().await;
        let id = match self.inner.forge.account_id(login).await {
            Ok(Some(id)) => id,
            Ok(None) => return Ok(()),
            Err(e) => return Err(forge_err(e)),
        };
        let db = &self.inner.db;
        let bound = db.account_binding(login)?;
        if bound == Some(id) {
            return Ok(());
        }
        if let Some(old) = bound {
            // The name changed hands: what is kept for it is set aside; the
            // newcomer never inherits it, and its owner gets it back under
            // their new name (below, when they are next seen).
            let aside = format!("{login}~former-{old}-{}", now());
            db.retire_account(login, &aside)?;
            tracing::warn!(
                "account {login}: the name now belongs to another forge account; what was kept for it is set aside as {aside}"
            );
        }
        if let Some(previous) = db.login_for_forge_id(id)?.filter(|p| p != login) {
            // The same forge account under a new name (a rename): its account
            // moves with it. Unbound rows under the new name (made before it
            // was ever checked) are set aside first.
            if db.account(login)?.is_some() {
                let aside = format!("{login}~unbound-{}", now());
                db.retire_account(login, &aside)?;
            }
            db.rename_account(&previous, login)?;
            tracing::info!("account {previous} is now {login} in the forge: its account follows");
        } else {
            db.bind_account(login, id, now())?;
        }
        Ok(())
    }

    /// [`Self::ensure_account`], at most once per [`ACCOUNT_CHECK_SECS`] per
    /// name (it is asked before every paid write).
    async fn ensure_account_cached(&self, login: &str) -> Result<(), JobError> {
        let fresh = self
            .inner
            .account_checks
            .lock()
            .ok()
            .and_then(|g| g.get(login).copied())
            .is_some_and(|at| at.elapsed() < Duration::from_secs(ACCOUNT_CHECK_SECS));
        if fresh {
            return Ok(());
        }
        self.ensure_account(login).await?;
        if let Ok(mut g) = self.inner.account_checks.lock() {
            if g.len() > 10_000 {
                g.clear();
            }
            g.insert(login.to_string(), Instant::now());
        }
        Ok(())
    }

    /// Republish the recovery record of every sealed archive whose record
    /// lists fewer release attachments than are stored: a publication that
    /// failed, or was cut short by a crash, after an attachment was stored.
    /// Independent of the repository still existing (a deleted repository's
    /// attachments stay recoverable). Returns how many records were
    /// republished.
    pub async fn refresh_records(&self) -> usize {
        self.refresh_records_until(None).await
    }

    /// [`Self::refresh_records`], starting no publication after `deadline`
    /// once one was tried (the rest wait for the next call): the worker that
    /// archives pushes runs it.
    pub async fn refresh_records_until(&self, deadline: Option<Instant>) -> usize {
        if self.inner.recovery_root.is_none() {
            return 0;
        }
        let mut done = 0;
        let mut tried = 0usize;
        for aid in self.archive_ids().unwrap_or_default() {
            if tried > 0 && deadline.is_some_and(|d| Instant::now() >= d) {
                break;
            }
            let hex = aid.to_hex();
            let Ok(row) = self.job_row(&aid) else {
                continue;
            };
            if row.visibility.as_deref() != Some("private") || row.head_version == 0 {
                continue;
            }
            let stored = self.inner.db.artifact_count(&hex).unwrap_or_default();
            let listed = self.inner.db.record_artifacts(&hex).unwrap_or(u64::MAX);
            if stored <= listed {
                continue;
            }
            tried = tried.saturating_add(1);
            match self.publish_pointer(&hex).await {
                Ok(()) => done += 1,
                Err(e) => tracing::warn!("archive {aid}: recovery record not republished: {e}"),
            }
        }
        done
    }

    /// Drop the reservations held for `hex`'s release-attachment writes.
    fn release_unadmitted(&self, hex: &str) {
        let ids = self
            .inner
            .unadmitted
            .lock()
            .ok()
            .and_then(|mut g| g.remove(hex))
            .unwrap_or_default();
        for id in ids {
            if let Err(e) = self.inner.db.drop_reservation(id) {
                tracing::warn!(
                    "archive {hex}: reservation {id} not released ({e}); released when stale"
                );
            }
        }
    }

    /// Since when (Unix seconds) `aid` has held release attachments its
    /// published recovery record does not list (`None`: it lists them all, or
    /// the archive publishes no sealed records).
    #[must_use]
    pub fn record_backlog_since(&self, aid: &Digest) -> Option<u64> {
        self.inner.recovery_root.as_ref()?;
        let hex = aid.to_hex();
        let listed = self.inner.db.record_artifacts(&hex).ok()?;
        self.inner.db.artifact_stored_at(&hex, listed).ok()?
    }

    /// Ask for a public zip of `aid`'s archived `version` ([`public_zip`]):
    /// the next pass of the zip worker publishes it. `false` when that
    /// version (or a newer one) is already asked for.
    ///
    /// # Errors
    /// DB errors.
    pub fn request_public_zip(&self, aid: &Digest, version: u64) -> Result<bool, ArchiverError> {
        let payload = serde_json::to_string(&ZipTarget { version }).map_err(io)?;
        // One waits per archive: a newer version takes an older one's place.
        Ok(self
            .inner
            .db
            .enqueue_replacing(&aid.to_hex(), PUBLIC_ZIP_OUTBOX, &payload)?)
    }

    /// The public zip of `aid` waiting to be published, if any.
    ///
    /// # Errors
    /// DB errors.
    pub fn public_zip_request(&self, aid: &Digest) -> Result<Option<ZipRequest>, ArchiverError> {
        let hex = aid.to_hex();
        let waiting = self
            .inner
            .db
            .pending_of(&hex, &[PUBLIC_ZIP_OUTBOX, PUBLIC_ZIP_AUTO_OUTBOX])?
            .map(|(payload, last_error)| ZipRequest {
                version: serde_json::from_str::<ZipTarget>(&payload)
                    .ok()
                    .map(|t| t.version),
                last_error,
            });
        // One under way whose row was settled meanwhile (an automatic one
        // turned off during its upload) is still shown until it ends.
        let running = self
            .inner
            .zip_running
            .lock()
            .ok()
            .and_then(|r| r.clone())
            .filter(|(h, _)| *h == hex)
            .map(|(_, version)| ZipRequest {
                version,
                last_error: None,
            });
        Ok(waiting.or(running))
    }

    /// Why the last public zip of `aid` asked for was not published.
    ///
    /// # Errors
    /// DB errors.
    pub fn public_zip_problem(&self, aid: &Digest) -> Result<Option<ZipProblem>, ArchiverError> {
        Ok(self.inner.db.public_zip_problem(&aid.to_hex())?)
    }

    /// Whether `aid`'s `version` was archived while the repository was
    /// public (only such a version is published as a zip).
    ///
    /// # Errors
    /// DB errors.
    pub fn version_public(&self, aid: &Digest, version: u64) -> Result<bool, ArchiverError> {
        Ok(self.inner.db.version_public(&aid.to_hex(), version)?)
    }

    /// Whether new versions of `aid` get a public zip.
    ///
    /// # Errors
    /// DB errors.
    pub fn public_zip_auto(&self, aid: &Digest) -> Result<bool, ArchiverError> {
        Ok(self.inner.db.public_zip_auto(&aid.to_hex())?)
    }

    /// Give new versions of `aid` a public zip from now on (`on`, as `login`
    /// asked), or stop (a waiting automatic one is dropped). Turned on, the
    /// archived head gets one too if it has none and was archived while the
    /// repository was public. Each zip is published only while the
    /// repository is public. Returns whether a zip of the head was queued.
    ///
    /// # Errors
    /// DB errors.
    pub fn set_public_zip_auto(
        &self,
        aid: &Digest,
        on: bool,
        login: &str,
    ) -> Result<bool, ArchiverError> {
        let hex = aid.to_hex();
        // The switch, the head and its row in one transaction.
        let queued = self
            .inner
            .db
            .switch_public_zip_auto(&hex, on, login, now())?;
        if !on {
            self.clear_failing_unless_asked(&hex)?;
        }
        Ok(queued)
    }

    /// `aid`'s public zips on Autonomi, newest version first.
    ///
    /// # Errors
    /// DB errors.
    pub fn public_zips(&self, aid: &Digest) -> Result<Vec<PublicZipRow>, ArchiverError> {
        Ok(self.inner.db.public_zips(&aid.to_hex())?)
    }

    /// Release attachments of `aid` stored on Autonomi.
    ///
    /// # Errors
    /// DB errors.
    pub fn artifacts(&self, aid: &Digest) -> Result<Vec<ArtifactRow>, ArchiverError> {
        Ok(self.inner.db.artifacts(&aid.to_hex())?)
    }

    /// How many release attachments of `aid` are stored on Autonomi.
    ///
    /// # Errors
    /// DB errors.
    pub fn artifact_count(&self, aid: &Digest) -> Result<u64, ArchiverError> {
        Ok(self.inner.db.artifact_count(&aid.to_hex())?)
    }

    /// The nonce `job` seals its private segment (or, with `manifest`, its
    /// manifest) of plaintext hash `sha` with: the one kept for that same
    /// plaintext, else a fresh one, kept (with the hash) before it is used.
    /// A retried upload then sends the same bytes; a nonce never seals two
    /// plaintexts.
    fn job_nonce(
        &self,
        hex: &str,
        job: &mut JobRow,
        manifest: bool,
        sha: &Digest,
    ) -> Result<[u8; SEAL_NONCE_LEN], JobError> {
        let kept = if manifest {
            &job.manifest_seal_nonce
        } else {
            &job.seal_nonce
        };
        if let Some(k) = kept {
            if k.get(..32) == Some(sha.0.as_slice()) {
                if let Some(n) = k
                    .get(32..)
                    .and_then(|n| <[u8; SEAL_NONCE_LEN]>::try_from(n).ok())
                {
                    return Ok(n);
                }
            }
        }
        let nonce = new_seal_nonce();
        let value = [sha.0.as_slice(), nonce.as_slice()].concat();
        self.inner.db.set_job_seal(hex, manifest, &value)?;
        if manifest {
            job.manifest_seal_nonce = Some(value);
        } else {
            job.seal_nonce = Some(value);
        }
        Ok(nonce)
    }

    fn job_owner(&self, job: &JobRow) -> Result<String, JobError> {
        let forge: ForgeInfo = from_json(&job.forge)?;
        Ok(owner_of(&forge.full_name))
    }

    /// The store paying one of `owner`'s writes to archive `aid` (`what`:
    /// segment, manifest, record, pointer, artifact or public zip, of
    /// `bytes`): the archiver's own
    /// wallet, charged to the owner's sponsored budget. An accepted change is
    /// archived, but never with funds promised to another (see
    /// [`Archiver::take_payer`]); otherwise the write waits (the archive
    /// reports why) until an admin raises the budget.
    ///
    /// # Errors
    /// The sponsor cannot take the write; DB or chain errors.
    async fn payer(
        &self,
        owner: &str,
        aid: &Digest,
        what: &str,
        bytes: u64,
    ) -> Result<(S, PaidBy), JobError> {
        // Whatever started the write (a push, the reconciler, a resumed job):
        // the account paying is the one the forge account holding the name owns.
        self.ensure_account_cached(owner).await?;
        let mut need = self.write_estimate(what, bytes);
        if what == "artifact" {
            // It also sets off a recovery record (listing it with every
            // attachment stored before and at most every segment a version
            // lists) and a Pointer update.
            let stored = self.inner.db.artifact_count(&aid.to_hex())?;
            let record = self.write_estimate(
                "record",
                record_bytes(MAX_SEGMENTS_LISTED, stored.saturating_add(1)),
            );
            let pointer = self.write_estimate("pointer", 0);
            need.storage_atto = need
                .storage_atto
                .saturating_add(record.storage_atto)
                .saturating_add(pointer.storage_atto);
            need.gas_wei = need
                .gas_wei
                .saturating_add(record.gas_wei)
                .saturating_add(pointer.gas_wei);
        }
        // A release attachment and a public zip come with no push: nothing
        // was reserved for them at admission, so they must fit what is free
        // of every reservation. Their reservations are kept apart, each
        // released by its own worker.
        let hex = aid.to_hex();
        let unadmitted = match what {
            "artifact" => Some(hex),
            PUBLIC_ZIP => Some(zip_slot(&hex)),
            _ => None,
        };
        let sponsor = self.inner.store.payer_address().unwrap_or_default();
        match self
            .take_payer(owner, aid, &sponsor, need, unadmitted.as_deref())
            .await?
        {
            None => Ok((self.inner.store.clone(), PaidBy::Sponsor)),
            Some(reason) => {
                tracing::warn!("{owner}'s write waits: {reason}");
                // A release attachment or a public zip: only a budget is raised
                // by an admin; the rest clears by itself or by the operator
                // (funds, a spending halt). A push's writes keep their advice.
                let then = if unadmitted.is_none() || reason.contains("budget") {
                    "archiving waits until an admin raises the budget"
                } else {
                    "it is tried again"
                };
                Err(JobError::Pipeline(format!("{reason}: {then}")))
            }
        }
    }

    /// Whether the archiver's wallet (`wallet`) may pay a write of `aid`
    /// estimated at `need`, charged to `owner`'s sponsored budget: `None`
    /// when it may, else why not (no amounts: the reason becomes the
    /// archive's public error).
    ///
    /// When `aid`'s reservations are already on this wallet (it was admitted
    /// for it), they cover the write: the sponsor pays while the owner's
    /// budget is not spent.
    ///
    /// Otherwise (nothing reserved, or reserved on another wallet) the wallet
    /// must have the larger of this write's estimate and `aid`'s reservations
    /// free of what other changes reserved (on the wallet and on the owner's
    /// budget), and the reservations move to it. Decided under the admission
    /// lock, with the wallet's balances read under it too: no admission
    /// counts the same funds meanwhile.
    ///
    /// A write that no admission reserved (`unadmitted`: a release
    /// attachment or a public zip, with the key its worker releases it by)
    /// needs its estimate free of every reservation, this archive's
    /// included, and moves none.
    async fn take_payer(
        &self,
        owner: &str,
        aid: &Digest,
        wallet: &str,
        need: Paid,
        unadmitted: Option<&str>,
    ) -> Result<Option<String>, JobError> {
        let _one = self.inner.admit_lock.lock().await;
        if unadmitted.is_some() {
            // Reservations of changes archived since hold no funds any more:
            // released first, as an admission does (no push needs to come by
            // for a zip or an attachment to see the funds they free).
            self.inner
                .db
                .release_reservations(now(), RESERVATION_STALE_SECS)
                .map_err(internal)?;
        }
        let balances = self.inner.store.balances().await?;
        let hex = aid.to_hex();
        let db = &self.inner.db;
        let ArchiveHolds {
            payers,
            atto: own_atto,
            gas_wei: own_gas,
        } = db.reservations_of(&hex).map_err(internal)?;
        let covered = !payers.is_empty()
            && payers
                .iter()
                .all(|(b, w)| b == PaidBy::Sponsor.name() && w.eq_ignore_ascii_case(wallet));
        let (budget, _, spent) = self.sponsorship(owner).map_err(internal)?;
        if let Some(slot) = unadmitted {
            let others = db
                .reserved_by_others(owner, wallet, &hex)
                .map_err(internal)?;
            let free_atto = balances
                .tokens_atto
                .saturating_sub(others.wallet_atto)
                .saturating_sub(own_atto);
            let free_gas = balances
                .gas_wei
                .saturating_sub(others.wallet_gas_wei)
                .saturating_sub(own_gas);
            if free_atto < need.storage_atto || free_gas < need.gas_wei {
                // The store's own reason when its guard refuses (a halt, a
                // floor, a ceiling), else what the balances say.
                // (The reason itself names files and amounts: the operator's
                // log has it; the error repository readers see stays fixed.)
                if let Some(why) = self.inner.store.spend_refusal().await {
                    tracing::warn!(
                        "archive {aid}: a write waits: the archiver pays nothing now: {why}"
                    );
                    return Ok(Some(
                        "the archiver pays nothing now (spending is halted, or a spend limit is reached: ./run.sh status says why)".to_string(),
                    ));
                }
                let why = if balances.tokens_atto == 0 && balances.gas_wei == 0 {
                    "the archiver's wallet is empty"
                } else if balances.tokens_atto < need.storage_atto
                    || balances.gas_wei < need.gas_wei
                {
                    "the archiver's wallet holds less than this write is estimated to cost"
                } else {
                    "the archiver's free funds are promised to pushes being archived"
                };
                return Ok(Some(why.to_string()));
            }
            let room = budget
                .saturating_sub(spent.storage_atto)
                .saturating_sub(others.budget_atto)
                .saturating_sub(own_atto);
            if room < need.storage_atto {
                return Ok(Some(format!(
                    "{owner}'s sponsored budget has no room for it"
                )));
            }
            // Held like a push's reservation, under the same lock, until the
            // attachment and the record publication it sets off are paid
            // (`release_unadmitted`): no admission counts these funds again.
            let id = db
                .reserve(
                    &PushReservation {
                        login: owner.to_string(),
                        archive_id: hex.clone(),
                        paid_by: PaidBy::Sponsor,
                        wallet: wallet.to_string(),
                        atto: need.storage_atto,
                        gas_wei: need.gas_wei,
                        bytes: 0,
                        manifest_bytes: 0,
                        segments: 0,
                        walk_bytes: 0,
                        refs: 0,
                    },
                    now(),
                )
                .map_err(internal)?;
            if let Ok(mut g) = self.inner.unadmitted.lock() {
                g.entry(slot.to_string()).or_default().push(id);
            }
            return Ok(None);
        }
        if covered {
            return Ok((budget <= spent.storage_atto)
                .then(|| format!("{owner}'s sponsored budget is used up")));
        }
        let others = db
            .reserved_by_others(owner, wallet, &hex)
            .map_err(internal)?;
        let atto = need.storage_atto.max(own_atto);
        let gas = need.gas_wei.max(own_gas);
        let free_atto = balances.tokens_atto.saturating_sub(others.wallet_atto);
        let free_gas = balances.gas_wei.saturating_sub(others.wallet_gas_wei);
        if free_atto < atto || free_gas < gas {
            return Ok(Some(
                "the sponsor's free funds are promised to other pushes".to_string(),
            ));
        }
        let room = budget
            .saturating_sub(spent.storage_atto)
            .saturating_sub(others.budget_atto);
        if room < atto {
            return Ok(Some(format!(
                "{owner}'s sponsored budget has no room for it"
            )));
        }
        if !payers.is_empty() {
            db.move_reservations(&hex, PaidBy::Sponsor, wallet)
                .map_err(internal)?;
        }
        Ok(None)
    }

    /// What one write of `bytes` (`what`: a pointer update, else a content
    /// write) may cost: its chunks at the highest price seen (or the bootstrap price),
    /// and the gas of one write: the highest seen (approvals included), or
    /// [`MIN_GAS_WEI`] before any was seen, as admission counts it.
    fn write_estimate(&self, what: &str, bytes: u64) -> Paid {
        let o = self.observed_prices().or_bootstrap();
        Paid {
            storage_atto: if what == "pointer" {
                o.pointer_atto
            } else {
                o.chunk_atto.saturating_mul(u128::from(chunks_paid(bytes)))
            },
            gas_wei: if o.gas_write_wei > 0 {
                o.gas_write_wei
            } else {
                MIN_GAS_WEI
            },
            unmeasured: false,
        }
    }

    /// Journal a paid write before it starts (so a crash during it leaves an
    /// `interrupted` row rather than nothing).
    #[allow(clippy::too_many_arguments)]
    fn begin_payment(
        &self,
        owner: &str,
        aid: &Digest,
        version: u64,
        what: &str,
        bytes: u64,
        by: PaidBy,
        payer: &S,
    ) -> Result<i64, JobError> {
        // What it will cost at the highest prices seen (the same estimate the
        // payer was chosen with, gas included): recorded instead of the cost
        // when the cost cannot be measured.
        let estimate = Paid {
            unmeasured: true,
            ..self.write_estimate(what, bytes)
        };
        Ok(self.inner.db.begin_payment(
            &PaymentRow {
                at: now(),
                login: owner.to_string(),
                archive_id: aid.to_hex(),
                version: Some(version),
                what: what.to_string(),
                bytes,
                storage_atto: 0,
                gas_wei: 0,
                paid_by: by,
                wallet: payer.payer_address(),
                status: "started".to_string(),
                measured: false,
            },
            estimate,
        )?)
    }

    /// Complete a journaled write: what it paid, done or failed. A ledger that
    /// cannot be written fails the job (retried), never silently.
    fn finish_payment<T>(&self, id: i64, res: Result<(T, Paid), PaidError>) -> Result<T, JobError> {
        match res {
            Ok((v, paid)) => {
                self.inner.db.finish_payment(id, paid, "done")?;
                Ok(v)
            }
            Err(e) => {
                self.inner.db.finish_payment(id, e.paid, "failed")?;
                Err(JobError::from(e.error))
            }
        }
    }

    /// The highest prices ever observed on this archiver.
    fn observed_prices(&self) -> Observed {
        let o = self.inner.db.price_marks().unwrap_or_default();
        let floor = self.inner.price_floor;
        // A known price, at least the floor; an unknown one stays unknown
        // (its bootstrap price applies).
        let at_least = |seen: u128, min: u128| if seen > 0 { seen.max(min) } else { 0 };
        Observed {
            chunk_atto: at_least(o.chunk_atto, floor.chunk_atto),
            pointer_atto: at_least(o.pointer_atto, floor.pointer_atto),
            gas_write_wei: o.gas_write_wei,
        }
    }

    /// The sponsored budget of `login` and what the sponsor paid for it.
    fn sponsorship(&self, login: &str) -> Result<(u128, bool, Totals), ArchiverError> {
        let set = self.inner.db.account(login)?.and_then(|a| a.budget_atto);
        let spent = self
            .inner
            .db
            .payment_totals(Some(login), None, Some(PaidBy::Sponsor))?;
        Ok((
            set.unwrap_or(self.inner.sponsor_budget_atto),
            set.is_none(),
            spent,
        ))
    }

    /// The segment cap the build step uses (half of the build reservation,
    /// at most a quarter of the byte budget).
    fn segment_cap(&self) -> u64 {
        let total = self.inner.budget.total_bytes();
        (BUILD_RESERVATION.min(total) / 2).min(total / 4)
    }

    /// The bound ([`segment_bound`]) of everything the head of `aid` lists:
    /// its objects (uncompressed) and the header lines of its segments,
    /// computed from the mirror and kept per head version. A cold mirror
    /// (evicted, never warmed) is rehydrated first ([`Archiver::warm_mirror`]);
    /// `None` when that does not finish in time. With it, how many objects
    /// the head holds (what a rebuilt mirror indexes).
    async fn history_bound(&self, aid: &Digest, head: &Opened) -> Option<(u64, u64)> {
        let version = head.manifest.version;
        let path = self.mirror_path(aid);
        let tips = head.manifest.archived_tips();
        // Warmth first, every time (a cached bound says nothing about the
        // mirror: it may have been evicted since).
        let warm = {
            let (path, tips) = (path.clone(), tips.clone());
            tokio::task::spawn_blocking(move || {
                path.join("objects").is_dir()
                    && Mirror::open_or_init(&path)
                        .and_then(|m| m.has_closure(&tips))
                        .unwrap_or(false)
            })
            .await
            .unwrap_or(false)
        };
        if !warm && !self.warm_mirror(aid, head).await {
            return None;
        }
        if let Ok(cache) = self.inner.history_bounds.lock() {
            if let Some((v, b, n)) = cache.get(aid) {
                if *v == version {
                    return Some((*b, *n));
                }
            }
        }
        let lines: u64 = head
            .manifest
            .segments
            .iter()
            .map(|s| (s.tips.len() + s.prerequisites.len()) as u64)
            .sum();
        let (bound, objects) = tokio::task::spawn_blocking(move || -> Option<(u64, u64)> {
            let mirror = Mirror::open_or_init(&path).ok()?;
            if !mirror.has_closure(&tips).ok()? {
                return None;
            }
            let (bound, objects) = segment_measure(&mirror, &tips, &[]).ok()?;
            Some((
                bound.saturating_add(lines.saturating_mul(HEADER_LINE_BYTES)),
                objects,
            ))
        })
        .await
        .ok()
        .flatten()?;
        if let Ok(mut cache) = self.inner.history_bounds.lock() {
            cache.insert(*aid, (version, bound, objects));
        }
        Some((bound, objects))
    }

    /// Rehydrate the cold mirror of `aid` from the store (the segments
    /// `head` lists), as a job does before fetching, under the archive's lock
    /// (taken within 20 s, and held by the rehydration itself until it ends).
    /// `true` once it is warm within 30 s; otherwise it goes on in the
    /// background and the caller asks for a retry.
    async fn warm_mirror(&self, aid: &Digest, head: &Opened) -> bool {
        let lock = lock_for(&self.inner.archive_locks, *aid);
        let Ok(guard) =
            tokio::time::timeout(Duration::from_secs(20), Arc::clone(&lock).lock_owned()).await
        else {
            return false;
        };
        let path = self.mirror_path(aid);
        let this = self.clone();
        let aid_c = *aid;
        let manifest = head.manifest.clone();
        let handle = tokio::runtime::Handle::current();
        let task = tokio::task::spawn_blocking(move || -> Result<(), String> {
            let _archive = guard;
            let mirror = Mirror::open_or_init(&path)
                .map(|m| m.with_max_bytes(this.inner.mirror_max_bytes))
                .map_err(|e| e.to_string())?;
            let slot: ReservationSlot = Arc::new(Mutex::new(None));
            mirror
                .rehydrate(&manifest, &mut |_, d| {
                    if let Ok(mut s) = slot.lock() {
                        *s = None;
                    }
                    let (bytes, reservation) = handle
                        .block_on(this.segment_plaintext(&aid_c, d))
                        .map(Held::into_parts)
                        .map_err(|e| e.to_string())?;
                    if let Ok(mut s) = slot.lock() {
                        *s = Some(reservation);
                    }
                    Ok(bytes)
                })
                .map(|_| ())
                .map_err(|e| e.to_string())
        });
        matches!(
            tokio::time::timeout(Duration::from_secs(30), task).await,
            Ok(Ok(Ok(())))
        )
    }

    /// Push admission: may the forge accept `ask`, a change to a
    /// repository? Refuses when the archive is stopped (frozen, tombstoned)
    /// or its visibility differs from the repository's (it would be frozen),
    /// its head cannot be read, its mirror is cold (rehydrated first: the
    /// worker is woken, the push can be retried), the archive's name would
    /// not fit a manifest, a limit is broken, the archive, its manifest or its
    /// mirror has no room, or the payer cannot pay the estimate (and gas)
    /// after the reservations of accepted changes not archived yet. One
    /// admission at a time: an accepted change reserves its estimate before
    /// the next is decided, and returns the reservation's id for the forge to
    /// settle once the change is published or abandoned.
    pub async fn admit(&self, ask: AdmissionAsk<'_>) -> Decision {
        // Refused only because pushes accepted moments ago still hold the
        // budget (their reservations are released as each is archived): a
        // burst of pushes waits for them, a second at a time, rather than
        // being refused with a budget that is not spent.
        let mut decision = self.admit_once(ask).await;
        let started = Instant::now();
        while decision.held_only && started.elapsed() < self.inner.held_budget_wait {
            tokio::time::sleep(HELD_BUDGET_POLL).await;
            decision = self.admit_once(ask).await;
        }
        decision
    }

    /// One admission decision ([`Archiver::admit`]), under the admission lock.
    async fn admit_once(&self, ask: AdmissionAsk<'_>) -> Decision {
        let AdmissionAsk {
            repo_id,
            full_name,
            owner,
            pusher,
            private,
            needs,
        } = ask;
        let _one = self.inner.admit_lock.lock().await;
        let aid = self.archive_id_for(repo_id);
        let refuse = Decision::refused;
        if let Err(e) = self.ensure_account(owner).await {
            return refuse(format!(
                "the archiver cannot check {owner}'s account with the forge: {e}"
            ));
        }
        // Reservations of changes archived since are released first, then the
        // head is read: whatever is archived after the release is still
        // reserved (counted twice for a moment, never not at all).
        let now_s = now();
        if let Err(e) = self
            .inner
            .db
            .release_reservations(now_s, RESERVATION_STALE_SECS)
        {
            return refuse(format!("the archiver cannot read its reservations: {e}"));
        }
        // The mirror is measured below: an eviction meanwhile (moving it away)
        // makes the measurement void (see `evictions`).
        let evictions = self.inner.evictions.load(Ordering::SeqCst);
        let consolidation = self.consolidation_seq(&aid);
        if consolidation % 2 == 1 {
            let _ = self.notify_push(repo_id);
            return Decision {
                wake: true,
                ..refuse(
                    "the archiver is repacking its copy of this repository; push again in a moment"
                        .to_string(),
                )
            };
        }
        let restoring = || {
            Decision {
            wake: true,
            ..refuse(
                "the archiver is still restoring its copy of this repository from Autonomi; push again in a minute".to_string(),
            )
        }
        };
        if evictions % 2 == 1 {
            let _ = self.notify_push(repo_id);
            return restoring();
        }
        if full_name.is_empty()
            || full_name.len() > MAX_FULL_NAME_BYTES
            || full_name.chars().any(char::is_control)
        {
            return refuse(format!(
                "the repository's name ({} bytes) does not fit an archive (at most {MAX_FULL_NAME_BYTES})",
                full_name.len()
            ));
        }
        let row = match self.inner.db.archive(&aid.to_hex()) {
            Ok(row) => row,
            Err(e) => return refuse(format!("the archiver cannot read this archive: {e}")),
        };
        if let Some(row) = &row {
            if row.state != "active" {
                return refuse(format!(
                    "archiving of this repository is stopped ({}: {}); an operator must act first",
                    row.state,
                    row.last_error.clone().unwrap_or_default()
                ));
            }
            if self.inner.db.stranded(&aid.to_hex()).unwrap_or(1) > 0 {
                return refuse(format!(
                    "changes accepted earlier could not be archived ({}); pushes wait until that is resolved",
                    row.last_error.clone().unwrap_or_default()
                ));
            }
            // Only an archive kept in clear cannot follow its repository
            // turning private; a sealed one follows any visibility.
            if private && row.visibility.as_deref() == Some("public") {
                return refuse(
                    "this repository is now private but its archive is public (stored in clear): archiving of it is stopped (an operator must act first)".to_string(),
                );
            }
        }
        // A repository never archived has no head yet; a known one's head must
        // be readable (capacity is checked against it).
        let head = if row.is_some() {
            match self.head(&aid).await {
                Ok(h) => h,
                Err(e) => {
                    return refuse(format!("the archive's head cannot be read just now: {e}"))
                }
            }
        } else {
            None
        };
        // What the archive holds, as a bound that only adds up (whatever Git
        // does with deltas when it repacks): measured on the mirror, which
        // must be warm. A cold one is rehydrated first: wake the worker.
        let (history, history_objects) = match &head {
            Some(h) => match self.history_bound(&aid, h).await {
                Some(b) => b,
                None => {
                    let _ = self.notify_push(repo_id);
                    return restoring();
                }
            },
            None => (0, 0),
        };
        let cap = self.segment_cap();
        let max_segments = self
            .policy(&aid)
            .map(|p| usize::try_from(p.max_segments).unwrap_or(MAX_SEGMENTS))
            .unwrap_or(MAX_SEGMENTS);
        let sizes: Vec<u64> = head
            .as_ref()
            .map(|h| h.manifest.segments.iter().map(|s| s.size).collect())
            .unwrap_or_default();
        let full = archive_full(&sizes, MAX_SEGMENTS, cap);
        let observed = self.observed_prices();
        let balances = match self.inner.store.balances().await {
            Ok(b) => b,
            Err(e) => return refuse(format!("the archiver's own wallet cannot be read: {e}")),
        };
        let wallet = self.inner.store.payer_address().unwrap_or_default();
        let held = match self.inner.db.reserved(owner, &wallet, &aid.to_hex()) {
            Ok(h) => h,
            Err(e) => return refuse(format!("the archiver cannot read its reservations: {e}")),
        };
        // History the forge holds that no archived version holds and no
        // accepted push reserved (a fork Gitea copied, a repository archived
        // again on a new network): a push standing on it would leave it
        // unmeasured and unpaid. The reconciler archives it first, paid by its
        // owner if they can; until then pushes wait.
        let pending = held.manifest_bytes > 0 || held.mirror_bytes > 0;
        if head.is_none() && !pending && needs.refs_before > 0 {
            let _ = self.notify_push(repo_id);
            return Decision {
                wake: true,
                ..refuse(
                    "this repository holds history its archive has not stored yet (a fork, or an archive started again on a new network): the archiver stores it from the forge first, paid by the owner if they can; push again once it is archived".to_string(),
                )
            };
        }
        // The mirror (warm: checked above) fetches what the forge has and it
        // has not: the pushes accepted and not archived yet, then this one;
        // each fetch may take half of the room left (see `Mirror::fetch`).
        let objects_dir = self.mirror_path(&aid).join("objects");
        // The mirror as it is, or as rebuilt from the head's segments after a
        // loss (each segment's pack and an index), whichever is larger: the
        // accepted changes must fit either.
        let mirror_used = tree_bytes(&objects_dir).max(cold_bytes(&sizes, history_objects));
        if head.is_some()
            && (!objects_dir.is_dir()
                || self.inner.evictions.load(Ordering::SeqCst) != evictions
                || self.consolidation_seq(&aid) != consolidation)
        {
            let _ = self.notify_push(repo_id);
            if self.consolidation_seq(&aid) != consolidation {
                return Decision {
                    wake: true,
                    ..refuse(
                        "the archiver is repacking its copy of this repository; push again in a moment".to_string(),
                    )
                };
            }
            return restoring();
        }
        // The whole history must fit one fetch into an empty mirror (a new
        // network, a fork), which takes at most half of it: the history is
        // kept under half the mirror (and a warm fetch then always fits).
        let mirror_room = (self.inner.mirror_max_bytes / 2)
            .saturating_sub(mirror_used)
            .saturating_sub(held.mirror_bytes);
        // The segment list must always be able to take the next segment:
        // history below `history_capacity(cap)` (in bounds, which add up)
        // guarantees a compaction.
        let history_room = history_capacity(cap)
            .saturating_sub(history)
            .saturating_sub(held.mirror_bytes);
        // The manifest lists every archived tip: it must stay under the
        // payload limit with what accepted pushes may add.
        let manifest_len = match &head {
            Some(h) => canonical(&h.manifest)
                .map(|p| p.len() as u64)
                .unwrap_or(u64::MAX),
            None => 0,
        };
        let manifest_room = (MAX_PAYLOAD_BYTES as u64)
            .saturating_sub(MANIFEST_MARGIN_BYTES)
            .saturating_sub(manifest_len)
            .saturating_sub(held.manifest_bytes);
        // The parts it may be split into, header lines included (the fetch
        // above is sized by its pack bound alone).
        let interim_versions = interim_bound(archive_bound(needs), cap);
        // The splitter walks every accepted change not archived yet at once
        // (bounded: `WALK_OUTPUT_CAP`): this one must fit with the others.
        if held.walk_bytes.saturating_add(needs.walk_bytes) > WALK_OUTPUT_CAP as u64 {
            return refuse(format!(
                "the archive of this repository still has {} MiB of accepted commits to go through and this push adds {} MiB, over the {} MiB it walks at once: push again once the earlier changes are archived",
                held.walk_bytes / (1024 * 1024),
                needs.walk_bytes.div_ceil(1024 * 1024),
                WALK_OUTPUT_CAP / (1024 * 1024)
            ));
        }
        let segments = if needs.objects == 0 {
            0
        } else {
            interim_versions + 1
        };
        // Its segments, after those of the head and of the accepted pushes,
        // may cross the segment target: each crossing one sets off a
        // checkpoint (the whole history, when it fits a segment) or a
        // compaction (at most a segment's worth), in a version of its own.
        let listed = sizes.len() as u64 + held.segments;
        let over = (listed + segments).saturating_sub(max_segments as u64);
        let work = Work {
            compactions: over.min(segments.max(u64::from(over > 0))),
            checkpoint_bytes: cap.min(
                history
                    .saturating_add(held.mirror_bytes)
                    .saturating_add(pack_bound(needs)),
            ),
            interim_versions,
            segment_cap: cap,
            mirror_room: Some(mirror_room),
            history_room: Some(history_room),
            manifest_room: Some(manifest_room),
            // A sealed archive's Pointer update also stores a recovery record,
            // listing every segment of the version and every attachment.
            record_bytes: if self.inner.recovery_root.is_some()
                && row
                    .as_ref()
                    .and_then(|r| r.visibility.as_deref())
                    .map_or(private || self.inner.seal_all, |v| v == "private")
            {
                record_bytes(
                    (sizes.len() as u64)
                        .saturating_add(segments)
                        .min(MAX_SEGMENTS as u64),
                    self.inner
                        .db
                        .artifact_count(&aid.to_hex())
                        .unwrap_or(MAX_ARTIFACTS),
                )
            } else {
                0
            },
        };
        let (budget, _, spent) = match self.sponsorship(owner) {
            Ok(x) => x,
            Err(e) => return refuse(format!("the archiver cannot read {owner}'s budget: {e}")),
        };
        // A wallet the spend guard reads as empty (spending halted, or a
        // payment under way) is not one to fund: a refusal for its sake says
        // which, read now, before the decision.
        let unreadable = if balances == Balances::default() {
            if self.inner.store.spending_halt().is_some() {
                Some("the archiver pays nothing now: spending is halted (./run.sh status says why; funding the wallet does not lift it)")
            } else if self.inner.store.payment_under_way() {
                Some("the archiver is paying for another write, so its wallet reads as busy: push again in a minute")
            } else {
                None
            }
        } else {
            None
        };
        let means = Means {
            remaining_atto: budget
                .saturating_sub(spent.storage_atto)
                .saturating_sub(held.budget_atto),
            // Only what the reservations hold of the budget still unspent:
            // past that, released reservations free nothing.
            held_atto: held
                .budget_atto
                .min(budget.saturating_sub(spent.storage_atto)),
            wallet_atto: balances.tokens_atto.saturating_sub(held.wallet_atto),
            wallet_gas_wei: balances.gas_wei.saturating_sub(held.wallet_gas_wei),
        };
        // Refs accepted pushes not archived yet may still add count too: two
        // concurrent pushes each under the limit must not cross it together.
        let counted = PushNeeds {
            refs_after: needs.refs_after.saturating_add(held.refs),
            ..needs
        };
        let checked_first = over_limits(counted, work).is_none() && full.is_none();
        let mut decision = decide(owner, counted, full, means, observed, work, pusher == owner);
        if let Some(why) = unreadable {
            if !decision.ok && checked_first {
                decision.reason = why.to_string();
            }
        }
        // The owner's upload limits: the most one push may be estimated to
        // cost (a very large push, or prices spiking, is refused).
        if decision.ok {
            let limits = match self.push_limits(owner) {
                Ok((l, _)) => l,
                Err(e) => {
                    return refuse(format!(
                        "the archiver cannot read {owner}'s upload limits: {e}"
                    ))
                }
            };
            if let Some(why) = over_push_limits(
                owner,
                decision.need_atto,
                gas_estimate(work, observed),
                limits,
                pusher == owner,
                &self.inner.account_page,
            ) {
                decision.ok = false;
                decision.reason = why;
            }
        }
        if decision.ok {
            let r = PushReservation {
                login: owner.to_string(),
                archive_id: aid.to_hex(),
                paid_by: PaidBy::Sponsor,
                wallet,
                atto: decision.need_atto,
                gas_wei: decision.need_gas_wei,
                bytes: pack_bound(needs),
                manifest_bytes: manifest_growth(needs, work),
                segments,
                walk_bytes: needs.walk_bytes,
                // Every ref it creates or moves may be a new one.
                refs: needs.ref_updates,
            };
            match self.inner.db.reserve(&r, now_s) {
                Ok(id) => decision.admission_id = Some(id),
                Err(e) => return refuse(format!("the archiver cannot reserve the cost: {e}")),
            }
        }
        decision
    }

    /// The forge says the changes admitted as `ids` to repository `repo_id`
    /// are published or abandoned. Each starts a new generation (an
    /// observation after the change, which archives it if an earlier hook call
    /// was lost); its reservation is released once that generation is archived.
    ///
    /// # Errors
    /// DB errors.
    pub fn settle(&self, repo_id: u64, ids: &[i64]) -> Result<u64, ArchiverError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let aid = self.archive_id_for(repo_id);
        let gen = self
            .inner
            .db
            .bump_generation(&aid.to_hex(), repo_id, now())?;
        let mut settled = 0;
        for id in ids {
            if self.inner.db.settle_reservation(*id, &aid.to_hex(), gen)? {
                settled += 1;
            }
        }
        Ok(settled)
    }

    /// Everything `login` should see about paying for archiving: the budget,
    /// spending per archive and the newest payments (`recent` of them).
    ///
    /// # Errors
    /// DB errors.
    pub async fn account_view(
        &self,
        login: &str,
        recent: usize,
    ) -> Result<AccountView, ArchiverError> {
        let (budget, default_budget, sponsored) = self.sponsorship(login)?;
        let (push_limits, push_limits_default) = self.push_limits(login)?;
        let payments = self.inner.db.payments(login, recent)?;
        // One pass over the account's ledger, not a query per archive.
        let (by_archive, archives_total) = self
            .inner
            .db
            .totals_by_archive(login, ACCOUNT_MAX_ARCHIVES)?;
        let mut per_archive = Vec::with_capacity(by_archive.len());
        for (a, t) in by_archive {
            let name = self.inner.db.archive(&a)?.and_then(|r| r.full_name);
            per_archive.push((a, name, t));
        }
        Ok(AccountView {
            login: login.to_string(),
            budget_atto: budget,
            budget_is_default: default_budget,
            push_limits,
            push_limits_default,
            default_push_limits: self.inner.push_limits,
            sponsored,
            per_archive,
            archives_total,
            payments,
        })
    }

    /// Set (or, with `None`, reset to the default) `login`'s sponsored budget.
    ///
    /// # Errors
    /// DB errors.
    pub fn set_budget(&self, login: &str, budget_atto: Option<u128>) -> Result<(), ArchiverError> {
        Ok(self.inner.db.set_budget(login, budget_atto, now())?)
    }

    /// `login`'s upload limits (its own, else the defaults), and which are
    /// the defaults (tokens, gas).
    ///
    /// # Errors
    /// DB errors.
    pub fn push_limits(&self, login: &str) -> Result<(PushLimits, (bool, bool)), ArchiverError> {
        let row = self.inner.db.account(login)?;
        let own_atto = row.as_ref().and_then(|r| r.max_push_atto);
        let own_gas = row.as_ref().and_then(|r| r.max_push_gas_wei);
        let d = self.inner.push_limits;
        Ok((
            PushLimits {
                max_atto: own_atto.unwrap_or(d.max_atto),
                max_gas_wei: own_gas.unwrap_or(d.max_gas_wei),
            },
            (own_atto.is_none(), own_gas.is_none()),
        ))
    }

    /// Set (or, with `None`, reset to the default) `login`'s upload limits.
    ///
    /// # Errors
    /// DB errors.
    pub fn set_push_limits(
        &self,
        login: &str,
        max_atto: Option<u128>,
        max_gas_wei: Option<u128>,
    ) -> Result<(), ArchiverError> {
        Ok(self
            .inner
            .db
            .set_push_limits(login, max_atto, max_gas_wei, now())?)
    }

    /// Who pays for archive `aid` (owned by `owner`), and what it cost so far.
    ///
    /// # Errors
    /// DB errors.
    pub fn repo_payment(&self, aid: &Digest, owner: &str) -> Result<RepoPayment, ArchiverError> {
        let (budget, _, spent) = self.sponsorship(owner)?;
        Ok(RepoPayment {
            owner: owner.to_string(),
            paid_by: PaidBy::Sponsor,
            budget_atto: budget,
            remaining_atto: budget.saturating_sub(spent.storage_atto),
            repo: self
                .inner
                .db
                .payment_totals(None, Some(&aid.to_hex()), None)?,
        })
    }

    /// Write the recovery card atomically if it is missing or does not parse.
    fn ensure_recovery_card(&self, aid: &Digest) -> Result<(), JobError> {
        let row = self.job_row(aid)?;
        let Some(pointer) = row
            .pointer_address
            .as_deref()
            .and_then(|p| Digest::parse(p).ok())
        else {
            return Ok(());
        };
        let card = RecoveryCard {
            archive_id: *aid,
            pointer_address: pointer,
            archive_public_key: self.inner.key.public().to_hex(),
            key_id: self.inner.key.key_id(),
            forge_instance: self.inner.forge.instance_id(),
            forge_repo_id: row.forge_repo_id,
            full_name: row.full_name.clone().unwrap_or_default(),
            sealed: row.visibility.as_deref() == Some("private"),
        };
        let path = self.card_path(aid);
        let existing = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<RecoveryCard>(&t).ok());
        // Rewritten when anything on it changed, the repository's name
        // included (a rename or transfer); restores never rely on that name:
        // they look the repository up by id in the forge.
        if existing.is_some_and(|c| c == card) {
            return Ok(());
        }
        let text = serde_json::to_string_pretty(&card).map_err(internal)?;
        write_atomic(&path, text.as_bytes()).map_err(internal)?;
        let back: RecoveryCard = from_json(&std::fs::read_to_string(&path).map_err(internal)?)?;
        if back == card {
            Ok(())
        } else {
            Err(internal("recovery card did not round-trip"))
        }
    }
}
