//! `archive.db`: the archiver's mutable index.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use forge_core::digest::Digest;
use forge_core::store::Paid;

use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row, Transaction};
use serde_json::Value;

use crate::payments::{Observed, PaidBy, PaymentRow};
use crate::public_zip::{SnapshotSource, ZipProblem, PUBLIC_ZIP_AUTO_OUTBOX};

/// DB failures (as text: rusqlite errors are not `Clone`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("db: {0}")]
pub struct DbError(pub String);

impl From<rusqlite::Error> for DbError {
    fn from(e: rusqlite::Error) -> Self {
        Self(e.to_string())
    }
}

const SCHEMA: &str = r"
PRAGMA journal_mode = WAL;
-- Every commit is on the disk itself when it returns (on macOS a plain fsync
-- leaves it in the drive's cache): what a paid write stored is recorded for
-- good before its halt marker goes.
PRAGMA synchronous = FULL;
PRAGMA fullfsync = ON;
PRAGMA checkpoint_fullfsync = ON;
PRAGMA foreign_keys = ON;
-- Deleted rows are overwritten, not left in free space: the job's write-ahead
-- copy of a signed envelope must not outlive its commit (the committed copy
-- is on Autonomi). See also the checkpoint after every commit.
PRAGMA secure_delete = ON;
CREATE TABLE IF NOT EXISTS archives (
  archive_id TEXT PRIMARY KEY,
  forge_repo_id INTEGER NOT NULL UNIQUE,
  full_name TEXT,
  visibility TEXT,
  state TEXT NOT NULL DEFAULT 'active',
  change_gen INTEGER NOT NULL DEFAULT 0,
  clean_gen INTEGER NOT NULL DEFAULT 0,
  head_version INTEGER NOT NULL DEFAULT 0,
  private_key BLOB,
  pointer_address TEXT,
  last_error TEXT,
  push_seen_at INTEGER,
  archived_at INTEGER,
  discoverable_at INTEGER,
  pointer_version INTEGER,
  stranded_gen INTEGER NOT NULL DEFAULT 0
);
-- Metadata only: the signed envelope itself lives on Autonomi (public: `address`;
-- private: sealed, `private_datamap`) and, disposably, in the hot manifest cache.
CREATE TABLE IF NOT EXISTS manifests (
  archive_id TEXT NOT NULL REFERENCES archives(archive_id),
  version INTEGER NOT NULL,
  payload_sha TEXT NOT NULL,
  envelope_sha TEXT NOT NULL,
  address TEXT,
  private_datamap BLOB,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (archive_id, version)
);
CREATE TABLE IF NOT EXISTS segments (
  domain TEXT NOT NULL,
  sha TEXT NOT NULL,
  size INTEGER NOT NULL,
  address TEXT,
  private_datamap BLOB,
  stored_sha TEXT,
  PRIMARY KEY (domain, sha)
);
CREATE TABLE IF NOT EXISTS jobs (
  archive_id TEXT PRIMARY KEY REFERENCES archives(archive_id),
  gen INTEGER NOT NULL,
  phase TEXT NOT NULL,
  snapshot TEXT NOT NULL,
  forge TEXT NOT NULL,
  segment TEXT,
  segment_address TEXT,
  private_datamap BLOB,
  stored_sha TEXT,
  envelope BLOB,
  manifest_address TEXT,
  manifest_datamap BLOB,
  updated_at INTEGER NOT NULL,
  seal_nonce BLOB,
  manifest_seal_nonce BLOB
);
CREATE TABLE IF NOT EXISTS outbox (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  archive_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  payload TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'pending',
  attempts INTEGER NOT NULL DEFAULT 0,
  next_attempt_at INTEGER NOT NULL DEFAULT 0,
  last_error TEXT
);
-- Every phase each archive job reached, with when: an audit trail for an
-- operator reading the database (the archiver itself never reads it).
CREATE TABLE IF NOT EXISTS phase_log (
  archive_id TEXT NOT NULL,
  gen INTEGER NOT NULL,
  phase TEXT NOT NULL,
  at INTEGER NOT NULL
);
-- Payments, metadata only. Amounts are decimal text (atto, wei):
-- they can exceed SQLite's 64-bit integers.
CREATE TABLE IF NOT EXISTS accounts (
  login TEXT PRIMARY KEY,
  budget_atto TEXT,
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS payments (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  at INTEGER NOT NULL,
  login TEXT NOT NULL,
  archive_id TEXT NOT NULL,
  version INTEGER,
  what TEXT NOT NULL,
  bytes INTEGER NOT NULL,
  storage_atto TEXT NOT NULL,
  gas_wei TEXT NOT NULL,
  paid_by TEXT NOT NULL,
  wallet TEXT
);
CREATE INDEX IF NOT EXISTS payments_login ON payments(login, id);
CREATE INDEX IF NOT EXISTS payments_archive ON payments(archive_id);
-- Accepted pushes not archived yet: their estimate is held against the payer.
CREATE TABLE IF NOT EXISTS reservations (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  login TEXT NOT NULL,
  archive_id TEXT NOT NULL,
  paid_by TEXT NOT NULL,
  atto TEXT NOT NULL,
  at INTEGER NOT NULL,
  gen INTEGER NOT NULL DEFAULT 0,
  wallet TEXT NOT NULL DEFAULT '',
  gas TEXT NOT NULL DEFAULT '0',
  bytes INTEGER NOT NULL DEFAULT 0,
  manifest_bytes INTEGER NOT NULL DEFAULT 0,
  segments INTEGER NOT NULL DEFAULT 0,
  settled_gen INTEGER,
  walk INTEGER NOT NULL DEFAULT 0
);
-- The highest prices ever observed (chunk, pointer, gas of one write).
CREATE TABLE IF NOT EXISTS price_marks (
  kind TEXT PRIMARY KEY,
  atto TEXT NOT NULL
);
-- Nonces of authentic hook requests, until their timestamp is out of the
-- window: a captured request is refused even after a restart.
CREATE TABLE IF NOT EXISTS hook_nonces (
  nonce TEXT PRIMARY KEY,
  expires INTEGER NOT NULL
);
-- Which forge account (permanent id) each archive account name belongs to:
-- a name that changes hands gets a fresh account; the previous holder's
-- budget and payments are set aside under another name.
CREATE TABLE IF NOT EXISTS account_bindings (
  login TEXT PRIMARY KEY,
  forge_id INTEGER NOT NULL,
  bound_at INTEGER NOT NULL
);
-- Release attachments stored on Autonomi (sealed, like the archive's
-- segments): immutable, kept after the forge deletes them. The capability
-- (`datamap`) is also in the archive's sealed recovery record.
CREATE TABLE IF NOT EXISTS artifacts (
  archive_id TEXT NOT NULL,
  uuid TEXT NOT NULL,
  asset_id INTEGER NOT NULL,
  release_id INTEGER NOT NULL,
  tag TEXT NOT NULL,
  release_name TEXT NOT NULL,
  name TEXT NOT NULL,
  size INTEGER NOT NULL,
  sha256 TEXT NOT NULL,
  stored_sha256 TEXT NOT NULL,
  datamap BLOB NOT NULL,
  archived_at INTEGER NOT NULL,
  draft INTEGER,
  PRIMARY KEY (archive_id, uuid)
);
-- Public zips of public repositories (crate::public_zip): one per archived
-- version asked for, stored on Autonomi as a public file.
CREATE TABLE IF NOT EXISTS public_zips (
  archive_id TEXT NOT NULL,
  version INTEGER NOT NULL,
  commit_oid TEXT NOT NULL,
  name TEXT NOT NULL,
  address TEXT NOT NULL,
  bytes INTEGER NOT NULL,
  sha256 TEXT NOT NULL,
  published_at INTEGER NOT NULL,
  PRIMARY KEY (archive_id, version)
);
-- Archives whose new versions get a public zip (a repository admin turned
-- it on; still only while the repository is public).
CREATE TABLE IF NOT EXISTS public_zip_auto (
  archive_id TEXT PRIMARY KEY,
  set_by TEXT NOT NULL,
  set_at INTEGER NOT NULL
);
-- What the archive's current job (generation `gen`) took its snapshot
-- from: 1 a repository public all along, 0 one seen private, 2 an interim
-- version (it keeps the previous head: never published by itself).
CREATE TABLE IF NOT EXISTS snapshot_public (
  archive_id TEXT PRIMARY KEY,
  gen INTEGER NOT NULL,
  public INTEGER NOT NULL
);
-- How many times the repository was seen private (a job's look, the
-- reconciler's, a push's admission): a snapshot across a change of it is
-- never published.
CREATE TABLE IF NOT EXISTS private_seen (
  archive_id TEXT PRIMARY KEY,
  times INTEGER NOT NULL
);
-- Versions archived from a snapshot taken while the repository was public:
-- the only ones a public zip may hold.
CREATE TABLE IF NOT EXISTS public_versions (
  archive_id TEXT NOT NULL,
  version INTEGER NOT NULL,
  PRIMARY KEY (archive_id, version)
);
-- Archives whose public zip keeps failing (it is retried): since when, and
-- the latest reason (health; kept across restarts).
CREATE TABLE IF NOT EXISTS public_zip_failing (
  archive_id TEXT PRIMARY KEY,
  since INTEGER NOT NULL,
  reason TEXT NOT NULL
);
-- Why the last public zip asked for was not published (it will not be:
-- too large, a private version...); cleared when one is.
CREATE TABLE IF NOT EXISTS public_zip_problems (
  archive_id TEXT PRIMARY KEY,
  version INTEGER NOT NULL,
  reason TEXT NOT NULL,
  at INTEGER NOT NULL,
  permanent INTEGER NOT NULL
);
";

/// Fold the WAL into the database and truncate it. SQLite reports a checkpoint
/// blocked by a reader in the result row (`busy` = 1), not as an error: retry a
/// few times, then report `false` (frames may remain; the next commit or the next
/// open retries).
fn truncate_wal(conn: &Connection) -> Result<bool, rusqlite::Error> {
    for attempt in 0..5u64 {
        let (busy, log, done): (i64, i64, i64) =
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        if busy == 0 && log <= 0 && done <= 0 {
            return Ok(true);
        }
        std::thread::sleep(std::time::Duration::from_millis(10 * (attempt + 1)));
    }
    Ok(false)
}

/// One `archives` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveRowRaw {
    /// Archive id (hex).
    pub archive_id: String,
    /// Forge repository id.
    pub forge_repo_id: u64,
    /// Last known name.
    pub full_name: Option<String>,
    /// `public` / `private` once known.
    pub visibility: Option<String>,
    /// `active` / `frozen` / `tombstoned`.
    pub state: String,
    /// Generation bumped by settled pushes and the reconciler.
    pub change_gen: u64,
    /// Highest generation fully archived.
    pub clean_gen: u64,
    /// Committed head version.
    pub head_version: u64,
    /// Private-archive key.
    pub private_key: Option<Vec<u8>>,
    /// Pointer address once published.
    pub pointer_address: Option<String>,
    /// Last job error.
    pub last_error: Option<String>,
    /// Lag timestamps.
    pub push_seen_at: Option<u64>,
    /// Lag timestamps.
    pub archived_at: Option<u64>,
    /// Lag timestamps.
    pub discoverable_at: Option<u64>,
    /// Manifest version the Pointer targets (recovery-discoverable version).
    pub pointer_version: Option<u64>,
    /// Since when changes have waited to be archived (`None`: none waits).
    pub backlog_since: Option<u64>,
    /// Since when the Pointer has been behind the head (`None`: it is not).
    pub pointer_pending_since: Option<u64>,
}

/// What an archive stored, counted from v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ArchiveCounters {
    /// Bytes of every segment this archive's versions added (`None`: archive
    /// older than this counter).
    pub stored_bytes: Option<u64>,
    /// Segments this archive's versions added.
    pub stored_segments: Option<u64>,
    /// How many of them were checkpoints.
    pub checkpoints: Option<u64>,
}

/// One account's payment settings (`accounts` row).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountRow {
    /// Forge login.
    pub login: String,
    /// Sponsored budget set by an admin (`None`: the archiver's default).
    pub budget_atto: Option<u128>,
    /// Upload limit in tokens the account set (`None`: the default).
    pub max_push_atto: Option<u128>,
    /// Upload limit in gas the account set (`None`: the default).
    pub max_push_gas_wei: Option<u128>,
}

/// Sums over recorded payments.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    /// Writes.
    pub writes: u64,
    /// Bytes written.
    pub bytes: u64,
    /// Payment tokens (atto).
    pub storage_atto: u128,
    /// Gas (wei).
    pub gas_wei: u128,
    /// The part of `storage_atto` that is estimated, not measured (writes
    /// whose balances could not be read afterwards, interrupted or under way).
    pub estimated_atto: u128,
    /// Writes whose cost is estimated.
    pub estimated_writes: u64,
}

impl Totals {
    /// Count one payment row in.
    fn add(&mut self, bytes: u64, storage: u128, gas: u128, measured: bool) {
        self.writes += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        self.storage_atto = self.storage_atto.saturating_add(storage);
        self.gas_wei = self.gas_wei.saturating_add(gas);
        if !measured {
            self.estimated_atto = self.estimated_atto.saturating_add(storage);
            self.estimated_writes += 1;
        }
    }
}

fn amount(text: &str) -> u128 {
    text.parse().unwrap_or(0)
}

/// An accepted push's reservation (see [`Db::reserve`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushReservation {
    /// The account charged (the repository's owner).
    pub login: String,
    /// The archive the push goes to.
    pub archive_id: String,
    /// Who pays.
    pub paid_by: PaidBy,
    /// The paying wallet's address.
    pub wallet: String,
    /// The estimate (atto).
    pub atto: u128,
    /// The gas it needs (wei).
    pub gas_wei: u128,
    /// The push's pack bound (bytes the mirror must fetch, and history the
    /// archive must hold).
    pub bytes: u64,
    /// The most the push can add to the archive's manifest (bytes).
    pub manifest_bytes: u64,
    /// The most segments it can add to the archive's list.
    pub segments: u64,
    /// The bytes its commits add to the splitter's walk.
    pub walk_bytes: u64,
    /// The most refs it can add (its ref creations and updates).
    pub refs: u64,
}

/// One archive's reservations (see [`Db::reservations_of`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ArchiveHolds {
    /// The payers they are on: (`paid_by` name, wallet address).
    pub payers: Vec<(String, String)>,
    /// What they hold in all (atto).
    pub atto: u128,
    /// And in gas (wei).
    pub gas_wei: u128,
}

/// What outstanding reservations hold (see [`Db::reserved`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Held {
    /// Against the account's sponsored budget.
    pub budget_atto: u128,
    /// Against the paying wallet's tokens.
    pub wallet_atto: u128,
    /// Against its gas.
    pub wallet_gas_wei: u128,
    /// Against the archive's mirror and history.
    pub mirror_bytes: u64,
    /// Against the archive's manifest.
    pub manifest_bytes: u64,
    /// Segments the archive's accepted pushes may still add.
    pub segments: u64,
    /// Bytes of commit walk the archive's accepted pushes add.
    pub walk_bytes: u64,
    /// Refs the archive's accepted pushes may still add.
    pub refs: u64,
}

/// An error as a repository's readers may see it: the paying wallet is the
/// archiver's own (the operator's), so a payment refused for want of funds is
/// named without its amounts and points at the operator, and any other long
/// number (an amount in atto or wei) is left out too.
#[must_use]
pub fn public_error(text: &str) -> String {
    // Not "insufficient peers" (a network outage, which readers should see).
    let lower = text.to_lowercase();
    if lower.contains("insufficient tokens") || lower.contains("insufficient funds") {
        return "the archiver's own wallet holds too little for this write: tell the archiver's operator (an owner's budget does not refill it)".to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut digits = String::new();
    let flush = |digits: &mut String, out: &mut String| {
        if digits.len() >= 10 {
            out.push('…');
        } else {
            out.push_str(digits);
        }
        digits.clear();
    };
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else {
            flush(&mut digits, &mut out);
            out.push(ch);
        }
    }
    flush(&mut digits, &mut out);
    out
}

/// Raise the persisted price high-water marks to `mark` where it is higher.
fn raise_marks(c: &Connection, mark: Observed) -> rusqlite::Result<()> {
    for (kind, v) in [
        ("chunk", mark.chunk_atto),
        ("pointer", mark.pointer_atto),
        ("gas_write", mark.gas_write_wei),
    ] {
        let old: Option<String> = c
            .query_row(
                "SELECT atto FROM price_marks WHERE kind = ?1",
                params![kind],
                |r| r.get(0),
            )
            .optional()?;
        if old.as_deref().map_or(0, amount) < v {
            c.execute(
                "INSERT INTO price_marks (kind, atto) VALUES (?1, ?2)
                 ON CONFLICT(kind) DO UPDATE SET atto = ?2",
                params![kind, v.to_string()],
            )?;
        }
    }
    Ok(())
}

/// The columns [`payment_row`] reads, in order.
const PAYMENT_COLUMNS: &str =
    "at, login, archive_id, version, what, bytes, storage_atto, gas_wei, paid_by, wallet, status, measured";

fn payment_row(r: &Row<'_>) -> rusqlite::Result<PaymentRow> {
    Ok(PaymentRow {
        status: r.get(10)?,
        measured: r.get::<_, i64>(11)? != 0,
        at: u(r.get(0)?),
        login: r.get(1)?,
        archive_id: r.get(2)?,
        version: r.get::<_, Option<i64>>(3)?.map(u),
        what: r.get(4)?,
        bytes: u(r.get(5)?),
        storage_atto: amount(&r.get::<_, String>(6)?),
        gas_wei: amount(&r.get::<_, String>(7)?),
        paid_by: PaidBy::parse(&r.get::<_, String>(8)?).unwrap_or(PaidBy::Sponsor),
        wallet: r.get(9)?,
    })
}

/// One `jobs` row (persisted phases).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JobRow {
    /// Generation this job serves.
    pub gen: u64,
    /// Phase name.
    pub phase: String,
    /// Frozen snapshot JSON.
    pub snapshot: String,
    /// Frozen forge metadata JSON.
    pub forge: String,
    /// Segment descriptor JSON (address not yet filled), if any.
    pub segment: Option<String>,
    /// Public segment address.
    pub segment_address: Option<String>,
    /// Private segment datamap.
    pub private_datamap: Option<Vec<u8>>,
    /// SHA-256 of stored (sealed) bytes.
    pub stored_sha: Option<String>,
    /// Exact signed envelope (write-ahead until the commit; the committed copy
    /// is on Autonomi).
    pub envelope: Option<Vec<u8>>,
    /// Manifest address on the store (public archives).
    pub manifest_address: Option<String>,
    /// Datamap of the sealed manifest on the store (private archives).
    pub manifest_datamap: Option<Vec<u8>>,
    /// The private segment's plaintext SHA-256 and the nonce it is sealed
    /// with (56 bytes), kept before its first upload.
    pub seal_nonce: Option<Vec<u8>>,
    /// The same for the private manifest.
    pub manifest_seal_nonce: Option<Vec<u8>>,
}

/// One stored segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentRow {
    /// Public address.
    pub address: Option<String>,
    /// Private datamap.
    pub private_datamap: Option<Vec<u8>>,
    /// SHA-256 of stored bytes.
    pub stored_sha: Option<String>,
}

/// Everything the commit transaction writes.
#[derive(Debug, Clone)]
pub struct Commit<'a> {
    /// Archive.
    pub archive_id: &'a str,
    /// Job generation.
    pub gen: u64,
    /// New version.
    pub version: u64,
    /// Payload sha.
    pub payload_sha: &'a str,
    /// SHA-256 of the exact envelope bytes (the bytes are on the store).
    pub envelope_sha: &'a str,
    /// Manifest address (public).
    pub manifest_address: Option<&'a str>,
    /// Datamap of the sealed manifest (private).
    pub manifest_datamap: Option<&'a [u8]>,
    /// Current name.
    pub full_name: &'a str,
    /// New segment row `(domain, sha, size, segment row)`.
    pub segment: Option<(&'a str, &'a str, u64, SegmentRow)>,
    /// Whether the new segment is a checkpoint (replaces the segment list).
    pub checkpoint: bool,
    /// Outbox rows `(kind, payload)`. A `public-zip-auto` row replaces the
    /// archive's waiting one, if any: one waits per archive.
    pub outbox: Vec<(String, String)>,
    /// The snapshot was taken while the repository was public: a public
    /// zip may hold this version.
    pub public_source: bool,
    /// Unix seconds.
    pub now: u64,
}

/// Where one committed manifest version lives, and the hashes that pin it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestRecord {
    /// SHA-256 of the exact signed envelope bytes.
    pub envelope_sha: String,
    /// Store address (public archives).
    pub address: Option<String>,
    /// Datamap of the sealed envelope (private archives).
    pub private_datamap: Option<Vec<u8>>,
    /// SHA-256 of the manifest payload.
    pub payload_sha: String,
}

/// A pending outbox row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxRow {
    /// Row id.
    pub id: i64,
    /// Archive.
    pub archive_id: String,
    /// `pointer`, `public-zip`, `public-zip-auto` or `status`.
    pub kind: String,
    /// JSON payload.
    pub payload: String,
}

/// A public zip of an archived version ([`crate::public_zip`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicZipRow {
    /// Archive version whose default branch it holds.
    pub version: u64,
    /// The commit whose files it holds.
    pub commit: String,
    /// Its folder (and file) name.
    pub name: String,
    /// Its public address on Autonomi (hex).
    pub address: String,
    /// Its size.
    pub bytes: u64,
    /// Its SHA-256 (hex).
    pub sha256: String,
    /// When it was stored (Unix seconds).
    pub published_at: u64,
}

/// Queue `payload` as `archive_id`'s waiting row of `kind`, replacing the
/// waiting one unless it names the same or a newer version: `true` when
/// queued or replaced.
fn queue_newer(
    tx: &Transaction<'_>,
    archive_id: &str,
    kind: &str,
    payload: &str,
) -> Result<bool, rusqlite::Error> {
    let version = |p: &str| {
        serde_json::from_str::<Value>(p)
            .ok()
            .and_then(|v| v.get("version").and_then(Value::as_u64))
    };
    let waiting: Option<String> = tx
        .query_row(
            "SELECT payload FROM outbox WHERE archive_id = ?1 AND kind = ?2 AND state = 'pending'
             ORDER BY id DESC LIMIT 1",
            params![archive_id, kind],
            |r| r.get(0),
        )
        .optional()?;
    match waiting {
        Some(w) if version(&w) >= version(payload) => Ok(false),
        Some(_) => tx
            .execute(
                "UPDATE outbox SET payload = ?3, attempts = 0, next_attempt_at = 0, last_error = NULL
                 WHERE archive_id = ?1 AND kind = ?2 AND state = 'pending'",
                params![archive_id, kind, payload],
            )
            .map(|_| true),
        None => tx
            .execute(
                "INSERT INTO outbox (archive_id, kind, payload) VALUES (?1, ?2, ?3)",
                params![archive_id, kind, payload],
            )
            .map(|_| true),
    }
}

/// The database handle.
#[derive(Debug)]
pub struct Db {
    conn: Mutex<Connection>,
    wal_clean: AtomicBool,
}

fn u(v: i64) -> u64 {
    u64::try_from(v).unwrap_or_default()
}

fn i(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// One stored release attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactRow {
    /// Attachment UUID.
    pub uuid: String,
    /// Attachment id in the forge.
    pub asset_id: u64,
    /// Release id.
    pub release_id: u64,
    /// Release tag.
    pub tag: String,
    /// Release title.
    pub release_name: String,
    /// File name.
    pub name: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 of the file.
    pub sha256: String,
    /// SHA-256 of the sealed bytes stored.
    pub stored_sha256: String,
    /// Private datamap of the sealed bytes.
    pub datamap: Vec<u8>,
    /// When it was stored.
    pub archived_at: u64,
    /// Whether its release was a draft when the forge last listed it (a
    /// release becomes one, or stops being one, later). Unknown (a row from
    /// before this was kept) counts as a draft until the forge lists it.
    pub draft: bool,
}

impl Db {
    /// Open (and migrate) the DB at `path`.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn open(path: &Path) -> Result<Self, DbError> {
        let conn = Connection::open(path)?;
        // It holds every sealed archive's data key: the owner's alone (SQLite
        // gives its WAL and shared-memory files the same mode).
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| DbError(format!("{}: {e}", path.display())))?;
        conn.execute_batch(SCHEMA)?;
        // Additive migration for DBs created before `pointer_version` existed.
        let has_col: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('archives') WHERE name = 'pointer_version'")?
            .exists([])?;
        if !has_col {
            conn.execute_batch("ALTER TABLE archives ADD COLUMN pointer_version INTEGER")?;
        }
        // Additive migration: the nonces a private job seals with (kept so a
        // retried upload sends the same bytes).
        for col in ["seal_nonce", "manifest_seal_nonce"] {
            let has: bool = conn
                .prepare(&format!(
                    "SELECT 1 FROM pragma_table_info('jobs') WHERE name = '{col}'"
                ))?
                .exists([])?;
            if !has {
                conn.execute_batch(&format!("ALTER TABLE jobs ADD COLUMN {col} BLOB"))?;
            }
        }
        // Additive migration: the commit walk an accepted push adds.
        let has_walk: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('reservations') WHERE name = 'walk'")?
            .exists([])?;
        if !has_walk {
            conn.execute_batch(
                "ALTER TABLE reservations ADD COLUMN walk INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        // Additive migration: a generation closed without being archived.
        let has_stranded: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('archives') WHERE name = 'stranded_gen'")?
            .exists([])?;
        if !has_stranded {
            conn.execute_batch(
                "ALTER TABLE archives ADD COLUMN stranded_gen INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        // Additive migration: the archive policy (repository settings, JSON;
        // NULL = the default, every branch and tag).
        let has_policy: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('archives') WHERE name = 'policy'")?
            .exists([])?;
        if !has_policy {
            conn.execute_batch("ALTER TABLE archives ADD COLUMN policy TEXT")?;
        }
        // Additive migration: accounts' upload limits (NULL = the default).
        for col in ["max_push_atto", "max_push_gas_wei"] {
            let has: bool = conn
                .prepare(&format!(
                    "SELECT 1 FROM pragma_table_info('accounts') WHERE name = '{col}'"
                ))?
                .exists([])?;
            if !has {
                conn.execute_batch(&format!("ALTER TABLE accounts ADD COLUMN {col} TEXT"))?;
            }
        }
        // Additive migration: archive counters. They start at the first
        // version, so they stay NULL (unknown) for archives that already had
        // versions before they existed. (Databases of an earlier version may
        // also hold `dirty_since` and `due_now`, never read.)
        for (col, decl) in [
            ("stored_bytes", "INTEGER"),
            ("stored_segments", "INTEGER"),
            ("checkpoints", "INTEGER"),
        ] {
            let has: bool = conn
                .prepare("SELECT 1 FROM pragma_table_info('archives') WHERE name = ?1")?
                .exists(params![col])?;
            if !has {
                conn.execute_batch(&format!("ALTER TABLE archives ADD COLUMN {col} {decl}"))?;
            }
        }
        // Additive migration: the payment journal's status (rows from before it
        // were complete writes).
        let has_status: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('payments') WHERE name = 'status'")?
            .exists([])?;
        if !has_status {
            conn.execute_batch(
                "ALTER TABLE payments ADD COLUMN status TEXT NOT NULL DEFAULT 'done'",
            )?;
        }
        // Additive migrations: whether a cost was measured (rows from before
        // were), the estimate made when a write starts, and the reservations'
        // wallet, gas and bytes (tables made by this version's predecessors).
        for (table, col, decl) in [
            ("payments", "measured", "INTEGER NOT NULL DEFAULT 1"),
            ("payments", "estimate_atto", "TEXT NOT NULL DEFAULT '0'"),
            ("payments", "estimate_gas", "TEXT NOT NULL DEFAULT '0'"),
            ("reservations", "wallet", "TEXT NOT NULL DEFAULT ''"),
            ("reservations", "gas", "TEXT NOT NULL DEFAULT '0'"),
            ("reservations", "bytes", "INTEGER NOT NULL DEFAULT 0"),
            (
                "reservations",
                "manifest_bytes",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("reservations", "segments", "INTEGER NOT NULL DEFAULT 0"),
            ("reservations", "refs", "INTEGER NOT NULL DEFAULT 0"),
            ("reservations", "settled_gen", "INTEGER"),
        ] {
            let has: bool = conn
                .prepare(&format!(
                    "SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?1"
                ))?
                .exists(params![col])?;
            if !has {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} {decl}"))?;
            }
        }
        // Additive migration: since when an archive's changes (or its
        // Pointer) have waited, kept by triggers on the generations and
        // versions, for the operator's health view (a reconcile pass, which
        // bumps every generation, does not reset them).
        for col in ["backlog_since", "pointer_pending_since"] {
            let has: bool = conn
                .prepare("SELECT 1 FROM pragma_table_info('archives') WHERE name = ?1")?
                .exists(params![col])?;
            if !has {
                conn.execute_batch(&format!("ALTER TABLE archives ADD COLUMN {col} INTEGER"))?;
            }
        }
        conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS archives_backlog AFTER UPDATE OF change_gen, clean_gen ON archives
             BEGIN
               UPDATE archives SET backlog_since = CASE WHEN NEW.change_gen > NEW.clean_gen
                 THEN COALESCE(OLD.backlog_since, CAST(strftime('%s', 'now') AS INTEGER)) ELSE NULL END
               WHERE archive_id = NEW.archive_id;
             END;
             CREATE TRIGGER IF NOT EXISTS archives_pointer_backlog AFTER UPDATE OF head_version, pointer_version ON archives
             BEGIN
               UPDATE archives SET pointer_pending_since = CASE WHEN NEW.head_version > COALESCE(NEW.pointer_version, 0)
                 THEN COALESCE(OLD.pointer_pending_since, CAST(strftime('%s', 'now') AS INTEGER)) ELSE NULL END
               WHERE archive_id = NEW.archive_id;
             END;",
        )?;
        // Additive migration: how many artifacts the published recovery
        // record lists (a newer artifact republishes it).
        let has_rec: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('archives') WHERE name = 'record_artifacts'")?
            .exists([])?;
        if !has_rec {
            conn.execute_batch(
                "ALTER TABLE archives ADD COLUMN record_artifacts INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        // Additive migration: whether an attachment's release is a draft
        // (NULL until the forge lists it again: shown as a draft meanwhile).
        let has_draft: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('artifacts') WHERE name = 'draft'")?
            .exists([])?;
        if !has_draft {
            conn.execute_batch("ALTER TABLE artifacts ADD COLUMN draft INTEGER")?;
        }
        // A write under way when the archiver stopped: its cost was not
        // measured, so it counts its estimate.
        conn.execute(
            "UPDATE payments SET status = 'interrupted', measured = 0,
               storage_atto = estimate_atto, gas_wei = estimate_gas WHERE status = 'started'",
            [],
        )?;
        // Price marks at least what every measured payment shows, at every
        // start (marks only rise): payments recorded before marks were kept,
        // or before failed writes counted, raise them too.
        {
            let mut q = conn.prepare(&format!(
                "SELECT {PAYMENT_COLUMNS} FROM payments WHERE status IN ('done', 'failed') AND measured = 1"
            ))?;
            let rows = q.query_map([], payment_row)?;
            let mut mark = Observed::default();
            for r in rows {
                mark = mark.with(&r?);
            }
            drop(q);
            raise_marks(&conn, mark)?;
        }
        // A database from before accounts' own upload keys were removed (the
        // archiver pays with its own wallet only): no key stays stored (secure
        // delete overwrites what is removed), nor the payments of those keys,
        // nor the holds of the devnet faucet that funded them. A reservation
        // a key held for a push still to be archived becomes the sponsor's,
        // on no wallet yet: the first write of that archive checks the
        // sponsor's free funds and the owner's budget room for it, then moves
        // it to the wallet (`take_payer`). Done once: the key columns go with
        // them.
        let key_columns: Vec<String> = conn
            .prepare(
                "SELECT name FROM pragma_table_info('accounts') WHERE name IN ('key_address', 'key_sealed')",
            )?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<_, _>>()?;
        if !key_columns.is_empty() {
            let tx = conn.unchecked_transaction()?;
            for col in &key_columns {
                tx.execute_batch(&format!("UPDATE accounts SET {col} = NULL"))?;
            }
            tx.execute(
                "DELETE FROM payments WHERE paid_by <> ?1",
                params![PaidBy::Sponsor.name()],
            )?;
            tx.execute("DELETE FROM reservations WHERE archive_id = '(faucet)'", [])?;
            tx.execute(
                "UPDATE reservations SET paid_by = ?1, wallet = '' WHERE paid_by <> ?1",
                params![PaidBy::Sponsor.name()],
            )?;
            for col in &key_columns {
                tx.execute_batch(&format!("ALTER TABLE accounts DROP COLUMN {col}"))?;
            }
            tx.commit()?;
        }
        let wal_clean = truncate_wal(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            wal_clean: AtomicBool::new(wal_clean),
        })
    }

    /// Fold the WAL into the database and truncate it, so page images that held
    /// rows deleted since (with `secure_delete`, now zeroed) leave the disk.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn compact_wal(&self) -> Result<bool, DbError> {
        // Not clean until a checkpoint proves it (an error leaves it false).
        self.wal_clean.store(false, Ordering::Relaxed);
        let clean = self.with(|c| truncate_wal(c))?;
        self.wal_clean.store(clean, Ordering::Relaxed);
        Ok(clean)
    }

    /// Whether the last checkpoint emptied the WAL (no frame can still hold a
    /// deleted write-ahead envelope).
    #[must_use]
    pub fn wal_clean(&self) -> bool {
        self.wal_clean.load(Ordering::Relaxed)
    }

    fn with<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, rusqlite::Error>,
    ) -> Result<T, DbError> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| DbError("connection lock poisoned".to_string()))?;
        f(&mut guard).map_err(DbError::from)
    }

    /// Bump the change generation (creating the row on first sight).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn bump_generation(
        &self,
        archive_id: &str,
        repo_id: u64,
        now: u64,
    ) -> Result<u64, DbError> {
        self.with(|c| {
            c.execute(
                "INSERT OR IGNORE INTO archives (archive_id, forge_repo_id) VALUES (?1, ?2)",
                params![archive_id, i(repo_id)],
            )?;
            c.execute(
                "UPDATE archives SET change_gen = change_gen + 1, push_seen_at = ?2 WHERE archive_id = ?1",
                params![archive_id, i(now)],
            )?;
            c.query_row(
                "SELECT change_gen FROM archives WHERE archive_id = ?1",
                params![archive_id],
                |r| r.get::<_, i64>(0),
            )
            .map(u)
        })
    }

    /// Storage bookkeeping of one archive (`None`: unknown archive).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn counters(&self, archive_id: &str) -> Result<Option<ArchiveCounters>, DbError> {
        self.with(|c| {
            c.query_row(
                "SELECT stored_bytes, stored_segments, checkpoints
                 FROM archives WHERE archive_id = ?1",
                params![archive_id],
                |r| {
                    Ok(ArchiveCounters {
                        stored_bytes: r.get::<_, Option<i64>>(0)?.map(u),
                        stored_segments: r.get::<_, Option<i64>>(1)?.map(u),
                        checkpoints: r.get::<_, Option<i64>>(2)?.map(u),
                    })
                },
            )
            .optional()
        })
    }

    /// Store an archive's policy (JSON; `None` = default) and bump its change
    /// generation in one transaction, so the next job freezes a snapshot under
    /// the new policy. Creates the row on first sight. Returns the generation.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn set_policy(
        &self,
        archive_id: &str,
        repo_id: u64,
        policy: Option<&str>,
        now: u64,
    ) -> Result<u64, DbError> {
        self.with(|c| {
            let tx = c.transaction()?;
            tx.execute(
                "INSERT OR IGNORE INTO archives (archive_id, forge_repo_id) VALUES (?1, ?2)",
                params![archive_id, i(repo_id)],
            )?;
            tx.execute(
                "UPDATE archives SET policy = ?2, change_gen = change_gen + 1, push_seen_at = ?3 WHERE archive_id = ?1",
                params![archive_id, policy, i(now)],
            )?;
            let gen = tx.query_row(
                "SELECT change_gen FROM archives WHERE archive_id = ?1",
                params![archive_id],
                |r| r.get::<_, i64>(0),
            )?;
            tx.commit()?;
            Ok(u(gen))
        })
    }

    /// An archive's policy JSON (`None` = default or unknown archive).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn policy(&self, archive_id: &str) -> Result<Option<String>, DbError> {
        self.with(|c| {
            c.query_row(
                "SELECT policy FROM archives WHERE archive_id = ?1",
                params![archive_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .map(Option::flatten)
        })
    }

    /// Read an archive row.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn archive(&self, archive_id: &str) -> Result<Option<ArchiveRowRaw>, DbError> {
        self.with(|c| {
            c.query_row(
                "SELECT archive_id, forge_repo_id, full_name, visibility, state, change_gen, clean_gen, head_version,
                        private_key, pointer_address, last_error, push_seen_at, archived_at, discoverable_at, pointer_version,
                        backlog_since, pointer_pending_since
                 FROM archives WHERE archive_id = ?1",
                params![archive_id],
                |r| {
                    Ok(ArchiveRowRaw {
                        archive_id: r.get(0)?,
                        forge_repo_id: u(r.get(1)?),
                        full_name: r.get(2)?,
                        visibility: r.get(3)?,
                        state: r.get(4)?,
                        change_gen: u(r.get(5)?),
                        clean_gen: u(r.get(6)?),
                        head_version: u(r.get(7)?),
                        private_key: r.get(8)?,
                        pointer_address: r.get(9)?,
                        last_error: r.get(10)?,
                        push_seen_at: r.get::<_, Option<i64>>(11)?.map(u),
                        archived_at: r.get::<_, Option<i64>>(12)?.map(u),
                        discoverable_at: r.get::<_, Option<i64>>(13)?.map(u),
                        pointer_version: r.get::<_, Option<i64>>(14)?.map(u),
                        backlog_since: r.get::<_, Option<i64>>(15)?.map(u),
                        pointer_pending_since: r.get::<_, Option<i64>>(16)?.map(u),
                    })
                },
            )
            .optional()
        })
    }

    /// Record the hook nonce `nonce` (valid until `expires`): `false` when it
    /// was seen already (a replay). Expired nonces are dropped first.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn use_hook_nonce(&self, nonce: &str, expires: u64, now: u64) -> Result<bool, DbError> {
        self.with(|c| {
            c.execute(
                "DELETE FROM hook_nonces WHERE expires < ?1",
                params![i(now)],
            )?;
            c.execute(
                "INSERT OR IGNORE INTO hook_nonces (nonce, expires) VALUES (?1, ?2)",
                params![nonce, i(expires)],
            )
            .map(|n| n == 1)
        })
    }

    /// The forge account id `login` is bound to, if any.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn account_binding(&self, login: &str) -> Result<Option<u64>, DbError> {
        self.with(|c| {
            c.query_row(
                "SELECT forge_id FROM account_bindings WHERE login = ?1",
                params![login],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .map(|v| v.map(u))
        })
    }

    /// Bind `login` to the forge account `forge_id`.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn bind_account(&self, login: &str, forge_id: u64, now: u64) -> Result<(), DbError> {
        self.with(|c| {
            c.execute(
                "INSERT INTO account_bindings (login, forge_id, bound_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(login) DO UPDATE SET forge_id = ?2, bound_at = ?3",
                params![login, i(forge_id), i(now)],
            )
            .map(|_| ())
        })
    }

    /// The archive account name bound to the forge account `forge_id`, if any.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn login_for_forge_id(&self, forge_id: u64) -> Result<Option<String>, DbError> {
        self.with(|c| {
            c.query_row(
                "SELECT login FROM account_bindings WHERE forge_id = ?1 ORDER BY bound_at DESC LIMIT 1",
                params![i(forge_id)],
                |r| r.get::<_, String>(0),
            )
            .optional()
        })
    }

    /// Move the account `from` (renamed in the forge) to `to` in one
    /// transaction: its budget, payments, reservations and binding.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn rename_account(&self, from: &str, to: &str) -> Result<(), DbError> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            for table in ["accounts", "payments", "reservations", "account_bindings"] {
                tx.execute(
                    &format!("UPDATE {table} SET login = ?2 WHERE login = ?1"),
                    params![from, to],
                )?;
            }
            tx.commit()
        })
    }

    /// Set aside everything kept for `login` while it belonged to another
    /// forge account (its budget, payments and reservations) under the name
    /// `aside`, in one transaction.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn retire_account(&self, login: &str, aside: &str) -> Result<(), DbError> {
        self.rename_account(login, aside)
    }

    /// The ids (Gitea's UUIDs) of the release attachments stored for
    /// `archive_id`.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn artifact_uuids(&self, archive_id: &str) -> Result<Vec<String>, DbError> {
        self.with(|c| {
            let mut q = c.prepare("SELECT uuid FROM artifacts WHERE archive_id = ?1")?;
            let rows = q.query_map(params![archive_id], |r| r.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()
        })
    }

    /// How many release attachments are stored for `archive_id`.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn artifact_count(&self, archive_id: &str) -> Result<u64, DbError> {
        self.with(|c| {
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM artifacts WHERE archive_id = ?1",
                params![archive_id],
                |r| r.get(0),
            )?;
            Ok(u(n))
        })
    }

    /// When the attachment at `position` (in [`Self::artifacts`]' order) of
    /// `archive_id` was stored, if there is one.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn artifact_stored_at(
        &self,
        archive_id: &str,
        position: u64,
    ) -> Result<Option<u64>, DbError> {
        self.with(|c| {
            let at: Option<i64> = c
                .query_row(
                    "SELECT archived_at FROM artifacts WHERE archive_id = ?1
                     ORDER BY archived_at, uuid LIMIT 1 OFFSET ?2",
                    params![archive_id, i(position)],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(at.map(u))
        })
    }

    /// The artifacts stored for `archive_id`, oldest first.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn artifacts(&self, archive_id: &str) -> Result<Vec<ArtifactRow>, DbError> {
        self.with(|c| {
            let mut q = c.prepare(
                "SELECT uuid, asset_id, release_id, tag, release_name, name, size, sha256,
                        stored_sha256, datamap, archived_at, COALESCE(draft, 1)
                 FROM artifacts WHERE archive_id = ?1 ORDER BY archived_at, uuid",
            )?;
            let rows = q.query_map(params![archive_id], |r| {
                Ok(ArtifactRow {
                    uuid: r.get(0)?,
                    asset_id: u(r.get(1)?),
                    release_id: u(r.get(2)?),
                    tag: r.get(3)?,
                    release_name: r.get(4)?,
                    name: r.get(5)?,
                    size: u(r.get(6)?),
                    sha256: r.get(7)?,
                    stored_sha256: r.get(8)?,
                    datamap: r.get(9)?,
                    archived_at: u(r.get(10)?),
                    draft: r.get::<_, i64>(11)? != 0,
                })
            })?;
            rows.collect()
        })
    }

    /// Record a stored artifact (a second insert of one UUID is ignored).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn insert_artifact(&self, archive_id: &str, a: &ArtifactRow) -> Result<(), DbError> {
        self.with(|c| {
            c.execute(
                "INSERT OR IGNORE INTO artifacts (archive_id, uuid, asset_id, release_id, tag,
                   release_name, name, size, sha256, stored_sha256, datamap, archived_at, draft)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    archive_id,
                    a.uuid,
                    i(a.asset_id),
                    i(a.release_id),
                    a.tag,
                    a.release_name,
                    a.name,
                    i(a.size),
                    a.sha256,
                    a.stored_sha256,
                    a.datamap,
                    i(a.archived_at),
                    i64::from(a.draft)
                ],
            )
            .map(|_| ())
        })
    }

    /// Record whether the releases of `archive_id`'s stored attachments are
    /// drafts, as the forge lists them now: `(uuid, draft)` pairs; attachments
    /// not stored are ignored, and one the forge no longer lists keeps what
    /// was last known. Returns how many rows changed.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn set_artifact_drafts(
        &self,
        archive_id: &str,
        drafts: &[(String, bool)],
    ) -> Result<u64, DbError> {
        if drafts.is_empty() {
            return Ok(0);
        }
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let mut changed = 0u64;
            {
                let mut q = tx.prepare(
                    "UPDATE artifacts SET draft = ?3
                     WHERE archive_id = ?1 AND uuid = ?2 AND (draft IS NULL OR draft <> ?3)",
                )?;
                for (uuid, draft) in drafts {
                    let n = q.execute(params![archive_id, uuid, i64::from(*draft)])?;
                    changed += n as u64;
                }
            }
            tx.commit()?;
            Ok(changed)
        })
    }

    /// How many artifacts the published recovery record of `archive_id` lists.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn record_artifacts(&self, archive_id: &str) -> Result<u64, DbError> {
        self.with(|c| {
            c.query_row(
                "SELECT record_artifacts FROM archives WHERE archive_id = ?1",
                params![archive_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .map(|v| v.map(u).unwrap_or_default())
        })
    }

    /// Note that the published recovery record lists `n` artifacts.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn set_record_artifacts(&self, archive_id: &str, n: u64) -> Result<(), DbError> {
        self.with(|c| {
            c.execute(
                "UPDATE archives SET record_artifacts = ?2 WHERE archive_id = ?1",
                params![archive_id, i(n)],
            )
            .map(|_| ())
        })
    }

    /// `archive_id`'s public zip of `version`, if one was stored.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn public_zip(
        &self,
        archive_id: &str,
        version: u64,
    ) -> Result<Option<PublicZipRow>, DbError> {
        Ok(self
            .public_zips(archive_id)?
            .into_iter()
            .find(|z| z.version == version))
    }

    /// `archive_id`'s public zips, newest version first.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn public_zips(&self, archive_id: &str) -> Result<Vec<PublicZipRow>, DbError> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT version, commit_oid, name, address, bytes, sha256, published_at
                 FROM public_zips WHERE archive_id = ?1 ORDER BY version DESC",
            )?;
            let rows = st.query_map(params![archive_id], |r| {
                Ok(PublicZipRow {
                    version: u(r.get(0)?),
                    commit: r.get(1)?,
                    name: r.get(2)?,
                    address: r.get(3)?,
                    bytes: u(r.get(4)?),
                    sha256: r.get(5)?,
                    published_at: u(r.get(6)?),
                })
            })?;
            rows.collect()
        })
    }

    /// Record a stored public zip.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn insert_public_zip(&self, archive_id: &str, z: &PublicZipRow) -> Result<(), DbError> {
        self.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO public_zips
                   (archive_id, version, commit_oid, name, address, bytes, sha256, published_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    archive_id,
                    i(z.version),
                    z.commit,
                    z.name,
                    z.address,
                    i(z.bytes),
                    z.sha256,
                    i(z.published_at)
                ],
            )
            .map(|_| ())
        })
    }

    /// Whether every new version of `archive_id` gets a public zip.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn public_zip_auto(&self, archive_id: &str) -> Result<bool, DbError> {
        self.with(|c| {
            c.prepare("SELECT 1 FROM public_zip_auto WHERE archive_id = ?1")?
                .exists(params![archive_id])
        })
    }

    /// Queue an outbox row of `kind` for `archive_id`, or give the pending
    /// one `payload` instead (due now) unless it names the same or a newer
    /// version: one waits per archive. `true` when queued or replaced.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn enqueue_replacing(
        &self,
        archive_id: &str,
        kind: &str,
        payload: &str,
    ) -> Result<bool, DbError> {
        self.with(|c| {
            let tx = c.transaction()?;
            let queued = queue_newer(&tx, archive_id, kind, payload)?;
            tx.commit()?;
            Ok(queued)
        })
    }

    /// Turn automatic public zips of `archive_id` on (by `login`, queueing
    /// the head's zip if it is a candidate and has none, unless a newer one
    /// waits) or off (dropping the one waiting), in one transaction: no other
    /// change of the switch, its row or the head comes in between. `true`
    /// when the head's zip was queued.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn switch_public_zip_auto(
        &self,
        archive_id: &str,
        on: bool,
        login: &str,
        now: u64,
    ) -> Result<bool, DbError> {
        self.with(|c| {
            let tx = c.transaction()?;
            let queued = if on {
                tx.execute(
                    "INSERT OR REPLACE INTO public_zip_auto (archive_id, set_by, set_at) VALUES (?1, ?2, ?3)",
                    params![archive_id, login, i(now)],
                )?;
                // The head as of this transaction: a commit cannot slip in
                // between reading it and turning the switch on.
                let head: i64 = tx
                    .query_row(
                        "SELECT head_version FROM archives WHERE archive_id = ?1",
                        params![archive_id],
                        |r| r.get(0),
                    )
                    .optional()?
                    .unwrap_or(0);
                let zipped = tx
                    .prepare("SELECT 1 FROM public_zips WHERE archive_id = ?1 AND version = ?2")?
                    .exists(params![archive_id, head])?;
                let eligible = tx
                    .prepare("SELECT 1 FROM public_versions WHERE archive_id = ?1 AND version = ?2")?
                    .exists(params![archive_id, head])?;
                // Refused for good already (too large...): not built again.
                let refused = tx
                    .prepare(
                        "SELECT 1 FROM public_zip_problems
                         WHERE archive_id = ?1 AND version = ?2 AND permanent = 1",
                    )?
                    .exists(params![archive_id, head])?;
                if head > 0 && !zipped && eligible && !refused {
                    let payload = format!("{{\"version\":{head}}}");
                    queue_newer(&tx, archive_id, PUBLIC_ZIP_AUTO_OUTBOX, &payload)?
                } else {
                    false
                }
            } else {
                tx.execute(
                    "DELETE FROM public_zip_auto WHERE archive_id = ?1",
                    params![archive_id],
                )?;
                tx.execute(
                    "UPDATE outbox SET state = 'done' WHERE archive_id = ?1 AND kind = ?2 AND state = 'pending'",
                    params![archive_id, PUBLIC_ZIP_AUTO_OUTBOX],
                )?;
                false
            };
            tx.commit()?;
            Ok(queued)
        })
    }

    /// Whether the reservation `id` is still held (a stale one may have been
    /// released).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn reservation_held(&self, id: i64) -> Result<bool, DbError> {
        self.with(|c| {
            c.prepare("SELECT 1 FROM reservations WHERE id = ?1")?
                .exists(params![id])
        })
    }

    /// Record that `archive_id`'s public zip failed (`Some(reason)`; since
    /// when is kept from the first failure) or no longer does (`None`).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn set_public_zip_failing(
        &self,
        archive_id: &str,
        reason: Option<&str>,
        now: u64,
    ) -> Result<(), DbError> {
        self.with(|c| {
            match reason {
                Some(why) => c.execute(
                    "INSERT INTO public_zip_failing (archive_id, since, reason) VALUES (?1, ?2, ?3)
                     ON CONFLICT(archive_id) DO UPDATE SET reason = ?3",
                    params![archive_id, i(now), why],
                ),
                None => c.execute(
                    "DELETE FROM public_zip_failing WHERE archive_id = ?1",
                    params![archive_id],
                ),
            }
            .map(|_| ())
        })
    }

    /// Archives whose public zip keeps failing: archive id, since when, the
    /// latest reason.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn public_zips_failing(&self) -> Result<Vec<(String, u64, String)>, DbError> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT archive_id, since, reason FROM public_zip_failing ORDER BY since",
            )?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, u(r.get(1)?), r.get(2)?)))?;
            rows.collect()
        })
    }

    /// The newest pending outbox row of one of `kinds` for `archive_id`: its
    /// payload and last error.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn pending_of(
        &self,
        archive_id: &str,
        kinds: &[&str],
    ) -> Result<Option<(String, Option<String>)>, DbError> {
        let mut found: Option<(i64, String, Option<String>)> = None;
        for kind in kinds {
            let row = self.with(|c| {
                c.query_row(
                    "SELECT id, payload, last_error FROM outbox
                     WHERE archive_id = ?1 AND kind = ?2 AND state = 'pending' ORDER BY id DESC LIMIT 1",
                    params![archive_id, kind],
                    |r| Ok((r.get::<_, i64>(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
            })?;
            if let Some(r) = row {
                if found.as_ref().is_none_or(|f| r.0 > f.0) {
                    found = Some(r);
                }
            }
        }
        Ok(found.map(|(_, p, e)| (p, e)))
    }

    /// Record what `archive_id`'s job of generation `gen` took its snapshot
    /// from ([`SnapshotSource`]).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn set_snapshot_source(
        &self,
        archive_id: &str,
        gen: u64,
        source: SnapshotSource,
    ) -> Result<(), DbError> {
        self.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO snapshot_public (archive_id, gen, public) VALUES (?1, ?2, ?3)",
                params![archive_id, i(gen), source.code()],
            )
            .map(|_| ())
        })
    }

    /// What `archive_id`'s job of generation `gen` took its snapshot from
    /// (private when not recorded).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn snapshot_source(&self, archive_id: &str, gen: u64) -> Result<SnapshotSource, DbError> {
        self.with(|c| {
            c.query_row(
                "SELECT public FROM snapshot_public WHERE archive_id = ?1 AND gen = ?2",
                params![archive_id, i(gen)],
                |r| r.get::<_, i64>(0),
            )
            .optional()
        })
        .map(|code| code.map_or(SnapshotSource::Private, SnapshotSource::from_code))
    }

    /// Count one more time `archive_id`'s repository was seen private.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn note_private(&self, archive_id: &str) -> Result<(), DbError> {
        self.with(|c| {
            c.execute(
                "INSERT INTO private_seen (archive_id, times) VALUES (?1, 1)
                 ON CONFLICT(archive_id) DO UPDATE SET times = times + 1",
                params![archive_id],
            )
            .map(|_| ())
        })
    }

    /// How many times `archive_id`'s repository was seen private.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn private_seen(&self, archive_id: &str) -> Result<u64, DbError> {
        self.with(|c| {
            c.query_row(
                "SELECT times FROM private_seen WHERE archive_id = ?1",
                params![archive_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()
        })
        .map(|t| t.map_or(0, u))
    }

    /// Whether `archive_id`'s `version` was archived while the repository
    /// was public.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn version_public(&self, archive_id: &str, version: u64) -> Result<bool, DbError> {
        self.with(|c| {
            c.prepare("SELECT 1 FROM public_versions WHERE archive_id = ?1 AND version = ?2")?
                .exists(params![archive_id, i(version)])
        })
    }

    /// Why `archive_id`'s last public zip asked for was not published.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn public_zip_problem(&self, archive_id: &str) -> Result<Option<ZipProblem>, DbError> {
        self.with(|c| {
            c.query_row(
                "SELECT version, reason, at, permanent FROM public_zip_problems WHERE archive_id = ?1",
                params![archive_id],
                |r| {
                    Ok(ZipProblem {
                        version: u(r.get(0)?),
                        reason: r.get(1)?,
                        at: u(r.get(2)?),
                        permanent: r.get::<_, i64>(3)? != 0,
                    })
                },
            )
            .optional()
        })
    }

    /// Record why `archive_id`'s public zip of `version` is not published
    /// (`None`: clear it, one was); `permanent`: asking again for that
    /// version cannot help.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn set_public_zip_problem(
        &self,
        archive_id: &str,
        problem: Option<(u64, &str, bool)>,
        now: u64,
    ) -> Result<(), DbError> {
        self.with(|c| {
            match problem {
                Some((version, reason, permanent)) => c.execute(
                    "INSERT OR REPLACE INTO public_zip_problems (archive_id, version, reason, at, permanent)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![archive_id, i(version), reason, i(now), i64::from(permanent)],
                ),
                None => c.execute(
                    "DELETE FROM public_zip_problems WHERE archive_id = ?1",
                    params![archive_id],
                ),
            }
            .map(|_| ())
        })
    }

    pub fn archive_ids(&self) -> Result<Vec<String>, DbError> {
        self.with(|c| {
            let mut st = c.prepare("SELECT archive_id FROM archives ORDER BY archive_id")?;
            let rows = st.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect()
        })
    }

    /// Record identity facts learned on the first job.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn set_identity(
        &self,
        archive_id: &str,
        full_name: &str,
        visibility: &str,
        private_key: Option<&[u8]>,
    ) -> Result<(), DbError> {
        self.with(|c| {
            c.execute(
                "UPDATE archives SET full_name = ?2, visibility = COALESCE(visibility, ?3),
                        private_key = COALESCE(private_key, ?4) WHERE archive_id = ?1",
                params![archive_id, full_name, visibility, private_key],
            )
            .map(|_| ())
        })
    }

    /// Record the last error without changing state (as [`public_error`]
    /// words it: every reader of the repository sees it).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn set_error(&self, archive_id: &str, error: &str) -> Result<(), DbError> {
        self.with(|c| {
            c.execute(
                "UPDATE archives SET last_error = ?2 WHERE archive_id = ?1",
                params![archive_id, public_error(error)],
            )
            .map(|_| ())
        })
    }

    /// Mark `gen` clean if no newer generation arrived.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn mark_clean(&self, archive_id: &str, gen: u64) -> Result<bool, DbError> {
        // A stranded archive keeps its reason (pushes are refused with it,
        // health reports it) until a version is stored, or the forge holds
        // exactly what the archive does again (`mark_matching`).
        self.with(|c| {
            c.execute(
                "UPDATE archives SET clean_gen = ?2,
                   last_error = CASE WHEN stranded_gen > 0 THEN last_error ELSE NULL END
                 WHERE archive_id = ?1 AND change_gen = ?2",
                params![archive_id, i(gen)],
            )
            .map(|n| n == 1)
        })
    }

    /// Mark `gen` clean when the forge holds exactly what the archive's head
    /// holds (refs, HEAD, name, no history it lacks): nothing accepted is
    /// missing from the archive, so a stranded archive is no longer stranded
    /// (a change it could not archive was undone).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn mark_matching(&self, archive_id: &str, gen: u64) -> Result<bool, DbError> {
        self.with(|c| {
            c.execute(
                "UPDATE archives SET clean_gen = ?2, last_error = NULL, stranded_gen = 0
                 WHERE archive_id = ?1 AND change_gen = ?2",
                params![archive_id, i(gen)],
            )
            .map(|n| n == 1)
        })
    }

    /// An account's payment settings (`None`: never set; the defaults apply).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn account(&self, login: &str) -> Result<Option<AccountRow>, DbError> {
        self.with(|c| {
            c.query_row(
                "SELECT login, budget_atto, max_push_atto, max_push_gas_wei FROM accounts WHERE login = ?1",
                params![login],
                |r| {
                    Ok(AccountRow {
                        login: r.get(0)?,
                        budget_atto: r.get::<_, Option<String>>(1)?.map(|t| amount(&t)),
                        max_push_atto: r.get::<_, Option<String>>(2)?.map(|t| amount(&t)),
                        max_push_gas_wei: r.get::<_, Option<String>>(3)?.map(|t| amount(&t)),
                    })
                },
            )
            .optional()
        })
    }

    /// Set (or, with `None`, reset to the default) an account's sponsored budget.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn set_budget(
        &self,
        login: &str,
        budget_atto: Option<u128>,
        now: u64,
    ) -> Result<(), DbError> {
        self.with(|c| {
            c.execute(
                "INSERT INTO accounts (login, budget_atto, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(login) DO UPDATE SET budget_atto = ?2, updated_at = ?3",
                params![login, budget_atto.map(|b| b.to_string()), i(now)],
            )
            .map(|_| ())
        })
    }

    /// Set (or, with `None`, reset to the default) an account's upload
    /// limits: the most one push may be estimated to cost, in tokens and gas.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn set_push_limits(
        &self,
        login: &str,
        max_push_atto: Option<u128>,
        max_push_gas_wei: Option<u128>,
        now: u64,
    ) -> Result<(), DbError> {
        self.with(|c| {
            c.execute(
                "INSERT INTO accounts (login, max_push_atto, max_push_gas_wei, updated_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(login) DO UPDATE SET max_push_atto = ?2, max_push_gas_wei = ?3, updated_at = ?4",
                params![
                    login,
                    max_push_atto.map(|b| b.to_string()),
                    max_push_gas_wei.map(|b| b.to_string()),
                    i(now)
                ],
            )
            .map(|_| ())
        })
    }

    /// Journal a paid write before it starts (`status` `started`, no cost
    /// yet); [`Db::finish_payment`] completes it. Returns its id.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn begin_payment(&self, p: &PaymentRow, estimate: Paid) -> Result<i64, DbError> {
        self.with(|c| {
            c.execute(
                "INSERT INTO payments (at, login, archive_id, version, what, bytes, storage_atto, gas_wei, paid_by, wallet, status,
                                       measured, estimate_atto, estimate_gas)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?11, ?12, ?9, ?10, 'started', 0, ?11, ?12)",
                params![
                    i(p.at), p.login, p.archive_id, p.version.map(i), p.what, i(p.bytes),
                    p.storage_atto.to_string(), p.gas_wei.to_string(), p.paid_by.name(), p.wallet,
                    estimate.storage_atto.to_string(), estimate.gas_wei.to_string()
                ],
            )?;
            Ok(c.last_insert_rowid())
        })
    }

    /// Complete a journaled write (`done` or `failed`) with what it paid. A
    /// measured cost raises the price high-water marks; an unmeasured one
    /// (the balances could not be read after the write) records the estimate
    /// made when it started, marked unmeasured, so it is counted, not zero.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn finish_payment(&self, id: i64, paid: Paid, status: &str) -> Result<(), DbError> {
        self.with(|c| {
            let tx = c.transaction()?;
            if paid.unmeasured {
                tx.execute(
                    "UPDATE payments SET storage_atto = estimate_atto, gas_wei = estimate_gas,
                       status = ?2, measured = 0 WHERE id = ?1",
                    params![id, status],
                )?;
            } else {
                tx.execute(
                    "UPDATE payments SET storage_atto = ?2, gas_wei = ?3, status = ?4, measured = 1 WHERE id = ?1",
                    params![id, paid.storage_atto.to_string(), paid.gas_wei.to_string(), status],
                )?;
            }
            let row = tx.query_row(
                &format!("SELECT {PAYMENT_COLUMNS} FROM payments WHERE id = ?1"),
                params![id],
                payment_row,
            )?;
            // A measured cost is an observed price, whether the write then
            // succeeded or failed (a failed write paid for at most its
            // chunks, so its price per chunk is never overstated).
            if row.measured && (status == "done" || status == "failed") {
                raise_marks(&tx, Observed::default().with(&row))?;
            }
            tx.commit()
        })
    }

    /// The highest prices ever observed on this archiver.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn price_marks(&self) -> Result<Observed, DbError> {
        self.with(|c| {
            let get = |kind: &str| -> rusqlite::Result<u128> {
                Ok(c.query_row(
                    "SELECT atto FROM price_marks WHERE kind = ?1",
                    params![kind],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .map_or(0, |t| amount(&t)))
            };
            Ok(Observed {
                chunk_atto: get("chunk")?,
                pointer_atto: get("pointer")?,
                gas_write_wei: get("gas_write")?,
            })
        })
    }

    /// Hold an accepted push's estimate: `atto` and `gas_wei` against `login`
    /// (its sponsored budget, for a sponsored push) and against `wallet` (its
    /// balances, whoever reserved them), and `bytes` (the push's pack bound),
    /// `manifest_bytes` and `segments` against the archive. Returns its id,
    /// which the forge settles once the change is published or abandoned.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn reserve(&self, r: &PushReservation, now: u64) -> Result<i64, DbError> {
        self.with(|c| {
            c.execute(
                "INSERT INTO reservations (login, archive_id, paid_by, wallet, atto, gas, bytes, manifest_bytes, segments, at, gen, walk, refs)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                   COALESCE((SELECT change_gen FROM archives WHERE archive_id = ?2), 0), ?11, ?12)",
                params![
                    r.login, r.archive_id, r.paid_by.name(), r.wallet.to_ascii_lowercase(),
                    r.atto.to_string(), r.gas_wei.to_string(), i(r.bytes), i(r.manifest_bytes),
                    i(r.segments), i(now), i(r.walk_bytes), i(r.refs)
                ],
            )?;
            Ok(c.last_insert_rowid())
        })
    }

    /// The forge says the change admitted as `id` (to `archive_id`) is
    /// published or abandoned: the reservation now waits for an observation
    /// made after that, generation `gen` (the caller bumped it).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn settle_reservation(&self, id: i64, archive_id: &str, gen: u64) -> Result<bool, DbError> {
        self.with(|c| {
            let n = c.execute(
                "UPDATE reservations SET settled_gen = ?3 WHERE id = ?1 AND archive_id = ?2 AND settled_gen IS NULL",
                params![id, archive_id, i(gen)],
            )?;
            Ok(n == 1)
        })
    }

    /// Release the reservations whose writes are recorded. A settled
    /// reservation (the forge said its change is published or abandoned) is
    /// released once its archive has nothing left to pay for (clean, and no
    /// Pointer update waiting in the outbox) at or after the generation
    /// bumped when it was settled: that observation began after the change
    /// landed, so its writes are recorded. One never settled (the forge
    /// stopped before saying) is released after `stale` seconds with nothing
    /// left to pay for.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn release_reservations(&self, now: u64, stale: u64) -> Result<(), DbError> {
        let old = i(now.saturating_sub(stale));
        self.with(|c| {
            c.execute(
                // A stopped archive (its repository deleted, or frozen) takes
                // nothing more: its reservations go once nothing of it waits
                // to be published, whatever its generations.
                // A public zip is paid apart (nothing is reserved for it at
                // admission): one waiting holds no push's reservation.
                "DELETE FROM reservations WHERE NOT EXISTS
                   (SELECT 1 FROM outbox o WHERE o.archive_id = reservations.archive_id
                     AND o.state = 'pending' AND o.kind NOT IN ('public-zip', 'public-zip-auto'))
                   AND (EXISTS
                     (SELECT 1 FROM archives a WHERE a.archive_id = reservations.archive_id
                       AND a.state <> 'active')
                   OR (NOT EXISTS
                     (SELECT 1 FROM archives a WHERE a.archive_id = reservations.archive_id
                       AND (a.change_gen > a.clean_gen OR a.stranded_gen > 0))
                   AND ((settled_gen IS NULL AND at < ?1) OR (settled_gen IS NOT NULL AND EXISTS
                     (SELECT 1 FROM archives a WHERE a.archive_id = reservations.archive_id
                       AND a.clean_gen >= reservations.settled_gen)))))",
                params![old],
            )
            .map(|_| ())
        })
    }

    /// What the outstanding reservations hold: against `login`'s sponsored
    /// budget (atto), against `wallet` (atto, gas) and against `archive_id`'s
    /// mirror (bytes).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn reserved(&self, login: &str, wallet: &str, archive_id: &str) -> Result<Held, DbError> {
        self.held(login, wallet, archive_id, false)
    }

    /// [`Db::reserved`], leaving out `archive_id`'s own reservations from the
    /// budget and wallet sums: what other accepted changes hold.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn reserved_by_others(
        &self,
        login: &str,
        wallet: &str,
        archive_id: &str,
    ) -> Result<Held, DbError> {
        self.held(login, wallet, archive_id, true)
    }

    /// The payers `archive_id`'s reservations are on, and what they hold.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn reservations_of(&self, archive_id: &str) -> Result<ArchiveHolds, DbError> {
        self.with(|c| {
            let mut q = c.prepare(
                "SELECT paid_by, wallet, atto, gas FROM reservations WHERE archive_id = ?1",
            )?;
            let rows = q.query_map(params![archive_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    amount(&r.get::<_, String>(2)?),
                    amount(&r.get::<_, String>(3)?),
                ))
            })?;
            let mut holds = ArchiveHolds::default();
            for row in rows {
                let (by, wallet, a, g) = row?;
                if !holds.payers.contains(&(by.clone(), wallet.clone())) {
                    holds.payers.push((by, wallet));
                }
                holds.atto = holds.atto.saturating_add(a);
                holds.gas_wei = holds.gas_wei.saturating_add(g);
            }
            Ok(holds)
        })
    }

    /// Put `archive_id`'s reservations on another payer (when its writes
    /// change payer), so later admissions count them there.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn move_reservations(
        &self,
        archive_id: &str,
        paid_by: PaidBy,
        wallet: &str,
    ) -> Result<(), DbError> {
        self.with(|c| {
            c.execute(
                "UPDATE reservations SET paid_by = ?2, wallet = ?3 WHERE archive_id = ?1",
                params![archive_id, paid_by.name(), wallet],
            )
            .map(|_| ())
        })
    }

    fn held(
        &self,
        login: &str,
        wallet: &str,
        archive_id: &str,
        others_only: bool,
    ) -> Result<Held, DbError> {
        self.with(|c| {
            let mut q = c.prepare(
                "SELECT login, paid_by, wallet, archive_id, atto, gas, bytes, manifest_bytes, segments, walk, refs FROM reservations",
            )?;
            let rows = q.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    amount(&r.get::<_, String>(4)?),
                    amount(&r.get::<_, String>(5)?),
                    u(r.get(6)?),
                    u(r.get(7)?),
                    u(r.get(8)?),
                    u(r.get(9)?),
                    u(r.get(10)?),
                ))
            })?;
            let mut held = Held::default();
            for row in rows {
                let (l, by, w, a, atto, gas, bytes, manifest_bytes, segments, walk, refs) = row?;
                let mine = a == archive_id;
                if mine {
                    held.refs = held.refs.saturating_add(refs);
                    held.mirror_bytes = held.mirror_bytes.saturating_add(bytes);
                    held.manifest_bytes = held.manifest_bytes.saturating_add(manifest_bytes);
                    held.segments = held.segments.saturating_add(segments);
                    held.walk_bytes = held.walk_bytes.saturating_add(walk);
                }
                if others_only && mine {
                    continue;
                }
                if l == login && by == PaidBy::Sponsor.name() {
                    held.budget_atto = held.budget_atto.saturating_add(atto);
                }
                if w.eq_ignore_ascii_case(wallet) {
                    held.wallet_atto = held.wallet_atto.saturating_add(atto);
                    held.wallet_gas_wei = held.wallet_gas_wei.saturating_add(gas);
                }
            }
            Ok(held)
        })
    }

    /// Close generation `gen` of `archive_id` without archiving it, in one
    /// transaction: its job dropped, the generation marked clean (when no
    /// newer one arrived), the archive marked stranded and `error` recorded
    /// (as [`public_error`] words it). No reader ever sees it clean and not
    /// stranded, and a crash leaves either all of it or none.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn close_generation(&self, archive_id: &str, gen: u64, error: &str) -> Result<(), DbError> {
        self.with(|c| {
            let tx = c.transaction()?;
            tx.execute(
                "DELETE FROM jobs WHERE archive_id = ?1",
                params![archive_id],
            )?;
            tx.execute(
                "UPDATE archives SET clean_gen = ?2
                 WHERE archive_id = ?1 AND change_gen = ?2",
                params![archive_id, i(gen)],
            )?;
            tx.execute(
                "UPDATE archives SET stranded_gen = MAX(stranded_gen, ?2), last_error = ?3
                 WHERE archive_id = ?1",
                params![archive_id, i(gen.max(1)), public_error(error)],
            )?;
            tx.commit()
        })?;
        self.compact_wal().map(|_| ())
    }

    /// The generation of `archive_id` closed without being archived (0: none
    /// since its last stored version).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn stranded(&self, archive_id: &str) -> Result<u64, DbError> {
        self.with(|c| {
            Ok(c.query_row(
                "SELECT stranded_gen FROM archives WHERE archive_id = ?1",
                params![archive_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .map_or(0, u))
        })
    }

    /// The newest `limit` payments charged to `login`.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn payments(&self, login: &str, limit: usize) -> Result<Vec<PaymentRow>, DbError> {
        self.with(|c| {
            let mut q = c.prepare(&format!(
                "SELECT {PAYMENT_COLUMNS} FROM payments WHERE login = ?1 ORDER BY id DESC LIMIT ?2"
            ))?;
            let rows = q.query_map(
                params![login, i64::try_from(limit).unwrap_or(i64::MAX)],
                payment_row,
            )?;
            rows.collect()
        })
    }

    /// Sums over payments, optionally only for `login`, one archive, or one payer kind.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn payment_totals(
        &self,
        login: Option<&str>,
        archive_id: Option<&str>,
        paid_by: Option<PaidBy>,
    ) -> Result<Totals, DbError> {
        self.payment_totals_for(login, archive_id, paid_by, None)
    }

    /// [`Db::payment_totals`], optionally only for one paying wallet.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn payment_totals_for(
        &self,
        login: Option<&str>,
        archive_id: Option<&str>,
        paid_by: Option<PaidBy>,
        wallet: Option<&str>,
    ) -> Result<Totals, DbError> {
        // Only the filters given, so the login and archive indexes serve the
        // query (an `?1 IS NULL OR` filter scans the whole ledger).
        let mut sql =
            String::from("SELECT bytes, storage_atto, gas_wei, measured FROM payments WHERE 1 = 1");
        let mut args: Vec<String> = Vec::new();
        if let Some(l) = login {
            args.push(l.to_string());
            sql.push_str(&format!(" AND login = ?{}", args.len()));
        }
        if let Some(a) = archive_id {
            args.push(a.to_string());
            sql.push_str(&format!(" AND archive_id = ?{}", args.len()));
        }
        if let Some(by) = paid_by {
            args.push(by.name().to_string());
            sql.push_str(&format!(" AND paid_by = ?{}", args.len()));
        }
        if let Some(w) = wallet {
            args.push(w.to_string());
            sql.push_str(&format!(" AND lower(wallet) = lower(?{})", args.len()));
        }
        self.with(|c| {
            let mut q = c.prepare(&sql)?;
            let mut t = Totals::default();
            let rows = q.query_map(params_from_iter(args.iter()), |r| {
                Ok((
                    u(r.get(0)?),
                    amount(&r.get::<_, String>(1)?),
                    amount(&r.get::<_, String>(2)?),
                    r.get::<_, i64>(3)? != 0,
                ))
            })?;
            for row in rows {
                let (bytes, storage, gas, measured) = row?;
                t.add(bytes, storage, gas, measured);
            }
            Ok(t)
        })
    }

    /// `login`'s spending per archive, in one pass over its ledger rows: the
    /// `limit` archives with the newest payments first, and how many archives
    /// it paid for in all.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn totals_by_archive(
        &self,
        login: &str,
        limit: usize,
    ) -> Result<(Vec<(String, Totals)>, usize), DbError> {
        self.with(|c| {
            let mut q = c.prepare(
                "SELECT archive_id, bytes, storage_atto, gas_wei, measured, id FROM payments
                 WHERE login = ?1",
            )?;
            let mut by: HashMap<String, (Totals, i64)> = HashMap::new();
            let rows = q.query_map(params![login], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    u(r.get(1)?),
                    amount(&r.get::<_, String>(2)?),
                    amount(&r.get::<_, String>(3)?),
                    r.get::<_, i64>(4)? != 0,
                    r.get::<_, i64>(5)?,
                ))
            })?;
            for row in rows {
                let (archive, bytes, storage, gas, measured, id) = row?;
                let entry = by.entry(archive).or_insert((Totals::default(), id));
                entry.0.add(bytes, storage, gas, measured);
                entry.1 = entry.1.max(id);
            }
            let total = by.len();
            let mut list: Vec<(String, Totals, i64)> = by
                .into_iter()
                .map(|(a, (t, newest))| (a, t, newest))
                .collect();
            list.sort_by_key(|x| Reverse(x.2));
            list.truncate(limit);
            Ok((list.into_iter().map(|(a, t, _)| (a, t)).collect(), total))
        })
    }

    /// Current job row.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn job(&self, archive_id: &str) -> Result<Option<JobRow>, DbError> {
        self.with(|c| {
            c.query_row(
                "SELECT gen, phase, snapshot, forge, segment, segment_address, private_datamap, stored_sha,
                        envelope, manifest_address, manifest_datamap, seal_nonce, manifest_seal_nonce
                 FROM jobs WHERE archive_id = ?1",
                params![archive_id],
                |r| {
                    Ok(JobRow {
                        gen: u(r.get(0)?),
                        phase: r.get(1)?,
                        snapshot: r.get(2)?,
                        forge: r.get(3)?,
                        segment: r.get(4)?,
                        segment_address: r.get(5)?,
                        private_datamap: r.get(6)?,
                        stored_sha: r.get(7)?,
                        envelope: r.get(8)?,
                        manifest_address: r.get(9)?,
                        manifest_datamap: r.get(10)?,
                        seal_nonce: r.get(11)?,
                        manifest_seal_nonce: r.get(12)?,
                    })
                },
            )
            .optional()
        })
    }

    /// Drop reservation `id`.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn drop_reservation(&self, id: i64) -> Result<(), DbError> {
        self.with(|c| {
            c.execute("DELETE FROM reservations WHERE id = ?1", params![id])
                .map(|_| ())
        })
    }

    /// Keep the sealing nonce of `archive_id`'s job (its segment's, or with
    /// `manifest` its manifest's), without a new phase.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn set_job_seal(
        &self,
        archive_id: &str,
        manifest: bool,
        value: &[u8],
    ) -> Result<(), DbError> {
        let col = if manifest {
            "manifest_seal_nonce"
        } else {
            "seal_nonce"
        };
        self.with(|c| {
            c.execute(
                &format!("UPDATE jobs SET {col} = ?2 WHERE archive_id = ?1"),
                params![archive_id, value],
            )
            .map(|_| ())
        })
    }

    /// Insert or replace the job row and log the phase.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn save_job(&self, archive_id: &str, job: &JobRow, now: u64) -> Result<(), DbError> {
        self.with(|c| {
            let tx = c.transaction()?;
            tx.execute(
                "INSERT OR REPLACE INTO jobs (archive_id, gen, phase, snapshot, forge, segment, segment_address,
                        private_datamap, stored_sha, envelope, manifest_address, manifest_datamap, updated_at,
                        seal_nonce, manifest_seal_nonce)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    archive_id,
                    i(job.gen),
                    job.phase,
                    job.snapshot,
                    job.forge,
                    job.segment,
                    job.segment_address,
                    job.private_datamap,
                    job.stored_sha,
                    job.envelope,
                    job.manifest_address,
                    job.manifest_datamap,
                    i(now),
                    job.seal_nonce,
                    job.manifest_seal_nonce
                ],
            )?;
            tx.execute(
                "INSERT INTO phase_log (archive_id, gen, phase, at) VALUES (?1, ?2, ?3, ?4)",
                params![archive_id, i(job.gen), job.phase, i(now)],
            )?;
            tx.commit()
        })
    }

    /// Drop the job row (DB row only; no files are deleted).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn clear_job(&self, archive_id: &str) -> Result<(), DbError> {
        self.with(|c| {
            c.execute(
                "DELETE FROM jobs WHERE archive_id = ?1",
                params![archive_id],
            )?;
            truncate_wal(c).map(|_| ())
        })?;
        self.compact_wal().map(|_| ())
    }

    /// Stored segment for a dedup domain.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn segment(&self, domain: &str, sha: &str) -> Result<Option<SegmentRow>, DbError> {
        self.with(|c| {
            c.query_row(
                "SELECT address, private_datamap, stored_sha FROM segments WHERE domain = ?1 AND sha = ?2",
                params![domain, sha],
                |r| {
                    Ok(SegmentRow {
                        address: r.get(0)?,
                        private_datamap: r.get(1)?,
                        stored_sha: r.get(2)?,
                    })
                },
            )
            .optional()
        })
    }

    /// The atomic commit: head CAS + manifest + segment + outbox + clean mark + job drop.
    ///
    /// Returns `Ok(false)` if the CAS failed (head moved: nothing written).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn commit(&self, c: &Commit<'_>) -> Result<bool, DbError> {
        self.with(|conn| {
            let tx = conn.transaction()?;
            let moved = tx.execute(
                "UPDATE archives SET head_version = ?2, archived_at = ?3, full_name = ?4, last_error = NULL, stranded_gen = 0
                 WHERE archive_id = ?1 AND head_version = ?5",
                params![c.archive_id, i(c.version), i(c.now), c.full_name, i(c.version.saturating_sub(1))],
            )?;
            if moved != 1 {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO manifests (archive_id, version, payload_sha, envelope_sha, address, private_datamap, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![c.archive_id, i(c.version), c.payload_sha, c.envelope_sha, c.manifest_address, c.manifest_datamap, i(c.now)],
            )?;
            if let Some((domain, sha, size, row)) = &c.segment {
                tx.execute(
                    "INSERT OR IGNORE INTO segments (domain, sha, size, address, private_datamap, stored_sha)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![domain, sha, i(*size), row.address, row.private_datamap, row.stored_sha],
                )?;
            }
            // What this archive's versions stored on Autonomi, counted from v1
            // (NULL stays NULL: an archive older than the counters is unknown).
            let (bytes, count) = c.segment.as_ref().map_or((0, 0), |(_, _, size, _)| (i(*size), 1));
            tx.execute(
                "UPDATE archives SET
                   stored_bytes = CASE WHEN ?2 = 1 THEN ?3 ELSE stored_bytes + ?3 END,
                   stored_segments = CASE WHEN ?2 = 1 THEN ?4 ELSE stored_segments + ?4 END,
                   checkpoints = CASE WHEN ?2 = 1 THEN 0 ELSE checkpoints + ?5 END
                 WHERE archive_id = ?1",
                params![c.archive_id, i(c.version), bytes, count, i64::from(c.checkpoint)],
            )?;
            for (kind, payload) in &c.outbox {
                if kind == PUBLIC_ZIP_AUTO_OUTBOX {
                    // Only while the switch is on, read in this transaction.
                    let on = tx
                        .prepare("SELECT 1 FROM public_zip_auto WHERE archive_id = ?1")?
                        .exists(params![c.archive_id])?;
                    if !on {
                        continue;
                    }
                    let replaced = tx.execute(
                        "UPDATE outbox SET payload = ?3, attempts = 0, next_attempt_at = 0, last_error = NULL
                         WHERE archive_id = ?1 AND kind = ?2 AND state = 'pending'",
                        params![c.archive_id, kind, payload],
                    )?;
                    if replaced > 0 {
                        continue;
                    }
                }
                tx.execute(
                    "INSERT INTO outbox (archive_id, kind, payload) VALUES (?1, ?2, ?3)",
                    params![c.archive_id, kind, payload],
                )?;
            }
            if c.public_source {
                tx.execute(
                    "INSERT OR IGNORE INTO public_versions (archive_id, version) VALUES (?1, ?2)",
                    params![c.archive_id, i(c.version)],
                )?;
            }
            tx.execute(
                "UPDATE archives SET clean_gen = ?2
                 WHERE archive_id = ?1 AND change_gen = ?2",
                params![c.archive_id, i(c.gen)],
            )?;
            tx.execute("DELETE FROM jobs WHERE archive_id = ?1", params![c.archive_id])?;
            tx.execute(
                "INSERT INTO phase_log (archive_id, gen, phase, at) VALUES (?1, ?2, 'committed', ?3)",
                params![c.archive_id, i(c.gen), i(c.now)],
            )?;
            tx.commit()?;
            Ok(true)
        })
    }

    /// Freeze (or tombstone) an archive and queue its error status atomically.
    /// A stopped archive takes nothing more: its saved job goes and its
    /// generation counts as done (the worker does not run it again for it).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn set_state_with_status(
        &self,
        archive_id: &str,
        state: &str,
        reason: &str,
        status: Option<&str>,
    ) -> Result<(), DbError> {
        self.with(|c| {
            let tx = c.transaction()?;
            tx.execute(
                "UPDATE archives SET state = ?2, last_error = ?3, clean_gen = change_gen
                 WHERE archive_id = ?1",
                params![archive_id, state, reason],
            )?;
            tx.execute(
                "DELETE FROM jobs WHERE archive_id = ?1",
                params![archive_id],
            )?;
            if let Some(payload) = status {
                tx.execute(
                    "INSERT INTO outbox (archive_id, kind, payload) VALUES (?1, 'status', ?2)",
                    params![archive_id, payload],
                )?;
            }
            tx.commit()
        })
    }

    /// Settle a stopped (frozen or tombstoned) archive asked about again: no
    /// saved job, its generation done. An active archive is left as it is.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn settle_stopped(&self, archive_id: &str) -> Result<(), DbError> {
        self.with(|c| {
            let tx = c.transaction()?;
            let stopped = tx.execute(
                "UPDATE archives SET clean_gen = change_gen
                 WHERE archive_id = ?1 AND state <> 'active'",
                params![archive_id],
            )?;
            if stopped > 0 {
                tx.execute(
                    "DELETE FROM jobs WHERE archive_id = ?1",
                    params![archive_id],
                )?;
            }
            tx.commit()
        })
    }

    /// Public archives that have a Pointer (for recovery-card reconciliation).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn archives_with_pointer(&self) -> Result<Vec<String>, DbError> {
        self.with(|c| {
            let mut st =
                c.prepare("SELECT archive_id FROM archives WHERE pointer_address IS NOT NULL")?;
            let rows = st.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect()
        })
    }

    /// Where a version's envelope lives, and its hashes.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn manifest(
        &self,
        archive_id: &str,
        version: u64,
    ) -> Result<Option<ManifestRecord>, DbError> {
        self.with(|c| {
            c.query_row(
                "SELECT envelope_sha, address, private_datamap, payload_sha FROM manifests
                 WHERE archive_id = ?1 AND version = ?2",
                params![archive_id, i(version)],
                |r| {
                    Ok(ManifestRecord {
                        envelope_sha: r.get(0)?,
                        address: r.get(1)?,
                        private_datamap: r.get(2)?,
                        payload_sha: r.get(3)?,
                    })
                },
            )
            .optional()
        })
    }

    /// Number of manifests for an archive.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn manifest_count(&self, archive_id: &str) -> Result<u64, DbError> {
        self.with(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM manifests WHERE archive_id = ?1",
                params![archive_id],
                |r| r.get::<_, i64>(0),
            )
            .map(u)
        })
    }

    /// Pending outbox rows, oldest first (or newest first).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn pending_outbox(&self, newest_first: bool, now: u64) -> Result<Vec<OutboxRow>, DbError> {
        let sql = if newest_first {
            "SELECT id, archive_id, kind, payload FROM outbox WHERE state = 'pending' AND next_attempt_at <= ?1 ORDER BY id DESC"
        } else {
            "SELECT id, archive_id, kind, payload FROM outbox WHERE state = 'pending' AND next_attempt_at <= ?1 ORDER BY id ASC"
        };
        self.with(|c| {
            let mut st = c.prepare(sql)?;
            let rows = st.query_map(params![i(now)], |r| {
                Ok(OutboxRow {
                    id: r.get(0)?,
                    archive_id: r.get(1)?,
                    kind: r.get(2)?,
                    payload: r.get(3)?,
                })
            })?;
            rows.collect()
        })
    }

    /// Finish an outbox row, or keep it pending with exponential backoff
    /// (capped at 300 s). Rows are never abandoned: transient outages of the
    /// forge or the devnet only delay them.
    ///
    /// # Errors
    /// SQLite errors.
    /// Only while the row still holds `payload`, the one processed: one
    /// given another meanwhile (an automatic public zip replaced by a newer
    /// version's) stays pending as it is.
    pub fn outbox_result(
        &self,
        id: i64,
        payload: &str,
        error: Option<&str>,
        now: u64,
    ) -> Result<(), DbError> {
        self.with(|c| {
            match error {
                None => c.execute(
                    "UPDATE outbox SET state = 'done', last_error = NULL WHERE id = ?1 AND payload = ?2",
                    params![id, payload],
                ),
                Some(e) => c.execute(
                    "UPDATE outbox SET attempts = attempts + 1, last_error = ?2,
                            next_attempt_at = ?3 + MIN(300, (1 << MIN(attempts, 8)))
                     WHERE id = ?1 AND payload = ?4",
                    params![id, public_error(e), i(now), payload],
                ),
            }
            .map(|_| ())
        })
    }

    /// Make every pending outbox row due now (operator "redrive"; tests).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn redrive_outbox(&self) -> Result<usize, DbError> {
        self.with(|c| {
            c.execute(
                "UPDATE outbox SET next_attempt_at = 0 WHERE state = 'pending'",
                [],
            )
        })
    }

    /// Record a published Pointer.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn set_pointer(
        &self,
        archive_id: &str,
        pointer: &Digest,
        version: u64,
        now: u64,
    ) -> Result<(), DbError> {
        self.with(|c| {
            c.execute(
                "UPDATE archives SET pointer_address = ?2, discoverable_at = ?3, pointer_version = ?4 WHERE archive_id = ?1",
                params![archive_id, pointer.to_hex(), i(now), i(version)],
            )
            .map(|_| ())
        })
    }
}
