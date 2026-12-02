//! [`ImmutableStore`] over the guarded local devnet (ant-core 0.15), or, when
//! the operator opts in, over Autonomi mainnet (`docs/MAINNET.md`).
//!
//! Counters record every real network operation, so acceptance tests can prove
//! that bytes came from (or went to) Autonomi and not from a cache.
//!
//! A [`SpendGuard`] (required on mainnet) bounds what the store may spend: it
//! pays nothing while the wallet holds no more than a floor, and nothing at
//! all after a payment that did not finish cleanly (a marker on disk).

use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use std::collections::HashMap;
use std::sync::LazyLock;

use ant_core::data::{
    ml_dsa_65, pointer_address, Client, ClientConfig, DataMap, Error as AntError, PointerTarget,
    PointerTargetKind, Wallet, U256,
};
use bytes::Bytes;
use forge_core::digest::Digest;
use forge_core::private::SealedBlob;
use forge_core::store::{Balances, ImmutableStore, Paid, PaidError, StoreError};
use serde::Serialize;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::guard::{LocalManifest, LocalPeers};
use crate::network::{
    connect_funded_with_key, connect_mainnet_funded, connect_mainnet_read_only, funded_address,
    lock_wallet_across_processes, redact_hex, with_deadline, NetworkError, WalletKey,
};

/// What the store may spend (required on mainnet).
///
/// - **Floors.** It pays for nothing while the wallet holds `min_tokens_atto`
///   tokens or `min_gas_wei` gas, or less. They are checked against the
///   wallet's balances before each payment: a write that starts above a floor
///   may end below it, by its own cost. The wallet's whole balance is the only
///   hard limit.
/// - **Ceilings** (optional). It pays for nothing while the wallet holds more
///   than `max_tokens_atto` tokens or `max_gas_wei` gas: a run's cap, which
///   the wallet may never hold more than (funds added during a run stop it).
/// - **The lease** (optional). It pays for nothing unless the lease file was
///   renewed within its age: the run that started the archiver renews it, so
///   a run that is killed stops the payments within that age.
/// - **The marker** (`halt_file`). It is created, and synced to disk, before
///   a payment, and removed only once the paid writes since succeeded, their
///   cost was measured, and the caller durably recorded what they produced
///   ([`ImmutableStore::payments_recorded`]). Anything else leaves it: a
///   failed or timed-out write (even one that seems to have paid nothing: a
///   lagging node can hide a payment), a cost that cannot be measured, a
///   result the caller could not record, a panic, a kill or a crash at any
///   point before the record. While it exists (and this process did not just
///   pay and await the record) the store pays for nothing, after any restart
///   too, until the operator has checked the wallet's transactions and
///   removed it. A marker that cannot be written or read also means nothing
///   is paid.
#[derive(Debug, Clone)]
pub struct SpendGuard {
    /// Pay nothing while the wallet holds this many tokens (atto) or fewer.
    pub min_tokens_atto: u128,
    /// Pay nothing while the wallet holds this much gas (wei) or less.
    pub min_gas_wei: u128,
    /// The marker: while it exists, the store pays for nothing.
    pub halt_file: PathBuf,
    /// Pay nothing while the wallet holds more tokens (atto) than this.
    pub max_tokens_atto: Option<u128>,
    /// Pay nothing while the wallet holds more gas (wei) than this.
    pub max_gas_wei: Option<u128>,
    /// Pay nothing unless this lease was renewed recently.
    pub lease: Option<Lease>,
}

/// A run's lease on the store's spending: a file it renews (its modification
/// time), and the most time that may pass between two renewals. Once it has
/// lapsed it stays lapsed for this process: no later renewal, and no clock
/// set back, revives it (a new run restarts the archiver).
#[derive(Debug, Clone)]
pub struct Lease {
    file: PathBuf,
    max_age: Duration,
    lapsed_once: Arc<AtomicBool>,
    /// The renewal last seen (its timestamp) and when, on this process's
    /// monotonic clock: the same renewal seen past its age has lapsed,
    /// whatever the wall clock says.
    seen: Arc<Mutex<Option<(SystemTime, Instant)>>>,
    /// The wall and monotonic clocks at the last check: the wall clock going
    /// back between two checks (it moved less than the monotonic one) means
    /// no lease age read from it can be trusted.
    last_check: Arc<Mutex<Option<(SystemTime, Instant)>>>,
}

impl Lease {
    /// The lease kept in `file`, lapsing past `max_age` without a renewal.
    #[must_use]
    pub fn new(file: PathBuf, max_age: Duration) -> Self {
        Self {
            file,
            max_age,
            lapsed_once: Arc::new(AtomicBool::new(false)),
            seen: Arc::new(Mutex::new(None)),
            last_check: Arc::new(Mutex::new(None)),
        }
    }

    /// Why the lease does not allow a payment now (`None`: it does). A file
    /// that is missing or cannot be read counts as a lapsed lease, and so
    /// does one dated ahead of this clock.
    #[must_use]
    pub fn lapsed(&self) -> Option<String> {
        if self.lapsed_once.load(Ordering::SeqCst) {
            return Some(format!(
                "spend limit reached: the run's lease {} lapsed earlier, and this archiver pays nothing more until it is restarted; nothing was paid",
                self.file.display()
            ));
        }
        let why = self.lapsed_now();
        if why.is_some() {
            self.lapsed_once.store(true, Ordering::SeqCst);
        }
        why
    }

    fn lapsed_now(&self) -> Option<String> {
        let path = self.file.display();
        let max = self.max_age.as_secs();
        if self.clock_went_back() {
            return Some(format!(
                "spend limit reached: this machine's clock was set back since the last check of the run's lease {path}, so its age cannot be told; nothing was paid. Stop this archiver (scripts/forge.sh stop)"
            ));
        }
        match std::fs::metadata(&self.file).and_then(|m| m.modified()) {
            Ok(at) if self.unrenewed_for(at) > self.max_age => Some(format!(
                "spend limit reached: the run's lease {path} has not been renewed for more than {max} s by this process's own clock; nothing was paid. Stop this archiver (scripts/forge.sh stop)"
            )),
            Ok(at) => match SystemTime::now().duration_since(at) {
                Ok(age) if age > self.max_age => Some(format!(
                    "spend limit reached: the run that started this archiver has stopped renewing its lease ({path}, last renewed {} s ago, at most {max} s allowed); nothing was paid. Stop this archiver (scripts/forge.sh stop)",
                    age.as_secs()
                )),
                Ok(_) => None,
                // Stamped ahead of this clock: a renewal cannot be, so the
                // clock went back, and the lease's age cannot be told.
                Err(ahead) if ahead.duration() > Duration::from_secs(5) => Some(format!(
                    "spend limit reached: the run's lease {path} is dated {} s ahead of this clock (was the clock set back?); nothing was paid",
                    ahead.duration().as_secs()
                )),
                Err(_) => None,
            },
            Err(e) => Some(format!(
                "spend limit reached: the run's lease {path} cannot be read ({e}); nothing was paid"
            )),
        }
    }

    /// Whether the wall clock moved back (by more than five seconds) against
    /// the monotonic one since the last check; records this check.
    fn clock_went_back(&self) -> bool {
        let (wall, mono) = (SystemTime::now(), Instant::now());
        let mut last = match self.last_check.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let back = last.is_some_and(|(w, m)| {
            let mono_elapsed = mono.duration_since(m);
            let wall_elapsed = wall.duration_since(w).unwrap_or(Duration::ZERO);
            wall_elapsed + Duration::from_secs(5) < mono_elapsed
        });
        *last = Some((wall, mono));
        back
    }

    /// How long the renewal stamped `at` has been the latest one, on the
    /// monotonic clock (zero the first time it is seen).
    fn unrenewed_for(&self, at: SystemTime) -> Duration {
        let now = Instant::now();
        let mut seen = match self.seen.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        match *seen {
            Some((stamp, since)) if stamp == at => now.duration_since(since),
            _ => {
                *seen = Some((at, now));
                Duration::ZERO
            }
        }
    }
}

impl SpendGuard {
    /// Why the store may not pay now because of the lease, the floors or the
    /// ceilings (`None`: it may). `balances` are the wallet's own.
    #[must_use]
    pub fn refusal(&self, balances: Balances) -> Option<String> {
        self.lease_or_ceiling_refusal(balances)
            .or_else(|| self.floor_refusal(balances))
    }

    /// The lease or a ceiling forbids paying (something is wrong: the run
    /// stopped, or funds were added); `None`: neither does.
    #[must_use]
    pub fn lease_or_ceiling_refusal(&self, balances: Balances) -> Option<String> {
        if let Some(why) = self.lease.as_ref().and_then(Lease::lapsed) {
            return Some(why);
        }
        if let Some(max) = self
            .max_tokens_atto
            .filter(|max| balances.tokens_atto > *max)
        {
            return Some(format!(
                "spend limit reached: the wallet holds {} atto of tokens, more than the run's cap of {max} atto (were funds added during the run?); nothing was paid",
                balances.tokens_atto
            ));
        }
        if let Some(max) = self.max_gas_wei.filter(|max| balances.gas_wei > *max) {
            return Some(format!(
                "spend limit reached: the wallet holds {} wei of gas, more than the run's cap of {max} wei (were funds added during the run?); nothing was paid",
                balances.gas_wei
            ));
        }
        None
    }

    /// The wallet holds no more than a floor: nothing is paid until it is
    /// funded; `None`: it holds more than both.
    #[must_use]
    pub fn floor_refusal(&self, balances: Balances) -> Option<String> {
        if balances.tokens_atto <= self.min_tokens_atto {
            return Some(format!(
                "spend limit reached: the wallet holds {} atto of tokens, at or below the floor of {} atto set by the operator; nothing was paid",
                balances.tokens_atto, self.min_tokens_atto
            ));
        }
        if balances.gas_wei <= self.min_gas_wei {
            return Some(format!(
                "spend limit reached: the wallet holds {} wei of gas, at or below the floor of {} wei set by the operator; nothing was paid",
                balances.gas_wei, self.min_gas_wei
            ));
        }
        None
    }

    /// What may still be spent from `balances`: zero at or below the floor,
    /// and nothing at all while the lease has lapsed or the wallet holds
    /// more than a ceiling (admission then refuses what could not be paid).
    #[must_use]
    pub fn spendable(&self, balances: Balances) -> Balances {
        let over = self
            .max_tokens_atto
            .is_some_and(|max| balances.tokens_atto > max)
            || self.max_gas_wei.is_some_and(|max| balances.gas_wei > max);
        if over || self.lease.as_ref().and_then(Lease::lapsed).is_some() {
            return Balances::default();
        }
        Balances {
            tokens_atto: balances.tokens_atto.saturating_sub(self.min_tokens_atto),
            gas_wei: balances.gas_wei.saturating_sub(self.min_gas_wei),
        }
    }

    /// Why nothing may be paid because of the marker (`None`: there is none).
    /// A marker that cannot be checked counts as one.
    #[must_use]
    pub fn halted(&self) -> Option<String> {
        let path = self.halt_file.display();
        match self.halt_file.try_exists() {
            Ok(false) => None,
            Ok(true) => {
                let why = std::fs::read_to_string(&self.halt_file)
                    .unwrap_or_else(|e| format!("(its reason cannot be read: {e})"));
                Some(format!(
                    "spending is halted ({path}): {}. Check the wallet's transactions, then remove that file to let the archiver pay again; nothing was paid",
                    why.trim()
                ))
            }
            Err(e) => Some(format!(
                "cannot tell whether spending is halted ({path}: {e}); nothing was paid"
            )),
        }
    }

    /// Record that a payment (`what`) is about to start: the marker, synced
    /// to disk. Refused (and nothing may be paid) when a marker exists or
    /// cannot be written.
    ///
    /// # Errors
    /// Why nothing may be paid.
    pub fn begin(&self, what: &str) -> Result<(), String> {
        if let Some(why) = self.halted() {
            return Err(why);
        }
        write_synced(&self.halt_file, &in_flight_text(what), true).map_err(|e| {
            format!(
                "cannot record the payment about to start ({}: {e}); nothing was paid",
                self.halt_file.display()
            )
        })
    }

    /// Another payment (`what`) of the same unrecorded step, the marker
    /// already this process's (see [`SpendGuard::awaiting`]).
    ///
    /// # Errors
    /// Why nothing may be paid (the marker cannot be written).
    pub fn begin_next(&self, what: &str) -> Result<(), String> {
        self.replace(&in_flight_text(what)).map_err(|e| {
            format!(
                "cannot record the payment about to start ({}: {e}); nothing was paid",
                self.halt_file.display()
            )
        })
    }

    /// The payments so far succeeded and were measured; what they produced
    /// is not recorded yet: the marker stays, saying so.
    pub fn awaiting(&self, what: &str) {
        let text = format!(
            "unix time {}: payments succeeded (the last: {what}), but the archiver had not recorded what they stored; if it is not running, a retry would pay again",
            unix_now()
        );
        if let Err(e) = self.replace(&text) {
            tracing::error!(
                "the marker {} could not be updated ({e}); it stays",
                self.halt_file.display()
            );
        }
    }

    /// Everything paid was recorded: the marker goes. If it cannot be
    /// removed, it stays, and the store pays for nothing more.
    pub fn finish(&self) {
        if let Err(e) = std::fs::remove_file(&self.halt_file) {
            tracing::error!(
                "payments were recorded, but {} could not be removed ({e}): spending stays halted",
                self.halt_file.display()
            );
        }
    }

    /// A payment did not finish cleanly, or what it produced could not be
    /// recorded: the marker stays, saying why.
    pub fn fail(&self, why: &str) {
        if let Err(e) = self.replace(&format!("unix time {}: {why}", unix_now())) {
            tracing::error!(
                "spending halted (the marker {} stays), but its reason could not be written: {e}",
                self.halt_file.display()
            );
        }
        tracing::error!("spending halted: {why} ({})", self.halt_file.display());
    }

    /// Replace the marker's text (written aside, synced, renamed over: the
    /// marker exists throughout).
    fn replace(&self, text: &str) -> std::io::Result<()> {
        let tmp = self.halt_file.with_extension("writing");
        write_synced(&tmp, text, false)?;
        std::fs::rename(&tmp, &self.halt_file)?;
        sync_parent(&self.halt_file)
    }
}

fn in_flight_text(what: &str) -> String {
    format!(
        "unix time {}: a payment ({what}) started and has not finished cleanly; if the archiver is not running, it may have paid without storing",
        unix_now()
    )
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// Write `text` to `path` (0600), synced to disk with its directory entry.
/// With `create_new`, an existing file is an error.
fn write_synced(path: &Path, text: &str, create_new: bool) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true);
    if create_new {
        opts.create_new(true);
    } else {
        opts.create(true).truncate(true);
    }
    #[cfg(unix)]
    opts.mode(0o600);
    let mut f = opts.open(path)?;
    f.write_all(text.as_bytes())?;
    f.write_all(b"\n")?;
    f.sync_all()?;
    sync_parent(path)
}

/// Sync `path`'s directory, so a created or renamed entry survives a crash.
fn sync_parent(path: &Path) -> std::io::Result<()> {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => File::open(dir)?.sync_all(),
        _ => Ok(()),
    }
}

/// Real network operations performed by this store.
#[derive(Debug, Default)]
pub struct Counters {
    /// Successful content uploads (`data_upload`).
    pub puts: AtomicU64,
    /// Successful content downloads (`data_download`).
    pub gets: AtomicU64,
    /// Successful Pointer writes.
    pub pointer_puts: AtomicU64,
    /// Bytes uploaded.
    pub bytes_put: AtomicU64,
    /// Bytes downloaded.
    pub bytes_got: AtomicU64,
}

/// Snapshot of [`Counters`] for JSON.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct CounterSnapshot {
    /// See [`Counters::puts`].
    pub autonomi_puts: u64,
    /// See [`Counters::gets`].
    pub autonomi_gets: u64,
    /// See [`Counters::pointer_puts`].
    pub autonomi_pointer_puts: u64,
    /// See [`Counters::bytes_put`].
    pub autonomi_bytes_put: u64,
    /// See [`Counters::bytes_got`].
    pub autonomi_bytes_got: u64,
}

impl Counters {
    /// Current values.
    #[must_use]
    pub fn snapshot(&self) -> CounterSnapshot {
        CounterSnapshot {
            autonomi_puts: self.puts.load(Ordering::Relaxed),
            autonomi_gets: self.gets.load(Ordering::Relaxed),
            autonomi_pointer_puts: self.pointer_puts.load(Ordering::Relaxed),
            autonomi_bytes_put: self.bytes_put.load(Ordering::Relaxed),
            autonomi_bytes_got: self.bytes_got.load(Ordering::Relaxed),
        }
    }
}

/// How to rebuild the client after an outage.
#[derive(Clone)]
enum Target {
    /// Paying with the devnet's funded key: the operator's own wallet, the
    /// only one this store ever pays with.
    Funded(LocalManifest),
    ReadOnly(LocalPeers),
    /// Autonomi mainnet, paying with the operator's own key (opt-in).
    Mainnet(WalletKey),
    /// Autonomi mainnet without a wallet (recovery, quotes).
    MainnetReadOnly,
}

/// The Autonomi-backed store. After an operation reports the network
/// unavailable, the client is rebuilt (at most once every 10 s): a long outage
/// empties its routing table, and it does not recover on its own.
#[derive(Clone)]
pub struct AutonomiStore {
    client: Arc<RwLock<Arc<Client>>>,
    target: Target,
    last_heal: Arc<Mutex<Option<Instant>>>,
    deadline: Duration,
    counters: Arc<Counters>,
    spend: Option<Arc<SpendGuard>>,
    /// Where this process stands with the marker: [`CLEAR`], [`IN_FLIGHT`],
    /// [`AWAITING`] or [`HALTED`] (payments are serialized by the wallet's
    /// lock, and recorded by the archiver's single worker between them).
    marker: Arc<AtomicU8>,
}

/// No marker of this process.
const CLEAR: u8 = 0;
/// A payment began (its marker written) and `paid()` has not settled it.
const IN_FLIGHT: u8 = 1;
/// Payments succeeded and were measured; the caller has not recorded them.
const AWAITING: u8 = 2;
/// A payment did not finish cleanly, or was not recorded: nothing more.
const HALTED: u8 = 3;

/// One lock per wallet address in this process, whatever store or connection
/// uses it: a paid write holds its wallet's lock while it measures, so no
/// other payment of that wallet can fall between the two balance readings.
static WALLET_LOCKS: LazyLock<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// What a paid write holds from its start to its end ([`AutonomiStore::paid`]):
/// the wallet's locks, and its balances before the write.
struct PaidWrite {
    _wallet: OwnedMutexGuard<()>,
    _spending: File,
    before: Balances,
}

fn wallet_lock(address: &str) -> Arc<AsyncMutex<()>> {
    let key = address.to_ascii_lowercase();
    match WALLET_LOCKS.lock() {
        Ok(mut g) => Arc::clone(g.entry(key).or_default()),
        Err(p) => Arc::clone(p.into_inner().entry(key).or_default()),
    }
}

fn u128_of(v: U256) -> u128 {
    u128::try_from(v).unwrap_or(u128::MAX)
}

fn refused(e: impl std::fmt::Display) -> StoreError {
    StoreError::Refused(redact_hex(&e.to_string()))
}

/// A library error as the store reports (logs, records, shows) it: never
/// with a signed transaction in it ([`redact_hex`]).
fn classify(e: &AntError) -> StoreError {
    match e {
        AntError::NotFound(m) => StoreError::NotFound(redact_hex(m)),
        AntError::Timeout(m) | AntError::InsufficientPeers(m) => {
            StoreError::Unavailable(redact_hex(m))
        }
        other => {
            let text = redact_hex(&other.to_string());
            let lower = text.to_lowercase();
            // Too little in the wallet: refused, not a sign of corruption.
            if lower.contains("insufficient tokens") || lower.contains("insufficient funds") {
                return StoreError::Refused(text);
            }
            if lower.contains("timeout")
                || lower.contains("insufficient peers")
                || lower.contains("network")
            {
                StoreError::Unavailable(text)
            } else {
                StoreError::Integrity(text)
            }
        }
    }
}

async fn bounded<T, F>(deadline: Duration, fut: F) -> Result<T, StoreError>
where
    F: std::future::Future<Output = Result<T, AntError>>,
{
    match tokio::time::timeout(deadline, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(classify(&e)),
        Err(_) => Err(StoreError::Unavailable(format!(
            "timed out after {deadline:?}"
        ))),
    }
}

impl AutonomiStore {
    /// Connect a funded client to the guarded devnet.
    ///
    /// # Errors
    /// Connection, wallet or approval failure.
    pub async fn connect(local: &LocalManifest, deadline: Duration) -> Result<Self, NetworkError> {
        // Connecting approves the payment vault, a transaction of the wallet:
        // no other process may spend from it meanwhile.
        let _spending = lock_wallet_across_processes(&funded_address(local)?).await?;
        let client = connect_funded_with_key(local, deadline, None, true).await?;
        Ok(Self::new(
            client,
            Target::Funded(local.clone()),
            deadline,
            None,
        ))
    }

    /// Connect to Autonomi mainnet, paying with the operator's own `key`, and
    /// never beyond `guard` (a mainnet store always has one). Connecting
    /// sends nothing: the payment vault's allowance is granted by the payment
    /// library inside the first payment, under that payment's marker and
    /// measurement.
    ///
    /// # Errors
    /// Connection or wallet failure, a halted or exhausted guard.
    pub async fn connect_mainnet(
        key: &WalletKey,
        deadline: Duration,
        guard: SpendGuard,
    ) -> Result<Self, NetworkError> {
        let address = key.address()?;
        let _spending = lock_wallet_across_processes(&address).await?;
        if let Some(why) = guard.halted() {
            return Err(NetworkError::Autonomi(why));
        }
        let wallet = key.wallet()?;
        let tokens = with_deadline(deadline, wallet.balance_of_tokens()).await?;
        let gas = with_deadline(deadline, wallet.balance_of_gas_tokens()).await?;
        let balances = Balances {
            tokens_atto: u128_of(tokens),
            gas_wei: u128_of(gas),
        };
        if let Some(why) = guard.lease_or_ceiling_refusal(balances) {
            return Err(NetworkError::Autonomi(format!(
                "mainnet wallet {address}: {why}"
            )));
        }
        // A wallet not funded yet (or spent down to its floors) starts: the
        // forge reads and serves, and every push is refused until it is
        // funded (each payment checks the floors again).
        if let Some(why) = guard.floor_refusal(balances) {
            tracing::warn!(
                "mainnet wallet {address}: {why}: pushes are refused until it is funded"
            );
        }
        let client = connect_mainnet_funded(key, deadline).await?;
        Ok(Self::new(
            client,
            Target::Mainnet(key.clone()),
            deadline,
            Some(guard),
        ))
    }

    /// Autonomi mainnet without a wallet (recovery, quotes): it reads, and
    /// every write is refused.
    ///
    /// # Errors
    /// Connection failure or timeout.
    pub async fn connect_mainnet_read_only(deadline: Duration) -> Result<Self, NetworkError> {
        let client = connect_mainnet_read_only(deadline).await?;
        Ok(Self::new(client, Target::MainnetReadOnly, deadline, None))
    }

    /// The same store, spending only within `guard` (on the devnet: what the
    /// mainnet rehearsal and its tests use).
    #[must_use]
    pub fn with_spend_guard(mut self, guard: SpendGuard) -> Self {
        self.spend = Some(Arc::new(guard));
        self.marker = Arc::new(AtomicU8::new(CLEAR));
        self
    }

    fn new(client: Client, target: Target, deadline: Duration, spend: Option<SpendGuard>) -> Self {
        Self {
            client: Arc::new(RwLock::new(Arc::new(client))),
            target,
            last_heal: Arc::new(Mutex::new(None)),
            deadline,
            counters: Arc::new(Counters::default()),
            spend: spend.map(Arc::new),
            marker: Arc::new(AtomicU8::new(CLEAR)),
        }
    }

    /// Read-only client: bootstrap peers only, no wallet and no EVM RPC
    /// (recovery must not depend on payment infrastructure). Writes fail.
    ///
    /// # Errors
    /// Connection failure or timeout.
    pub async fn connect_read_only(
        peers: &LocalPeers,
        deadline: Duration,
    ) -> Result<Self, NetworkError> {
        let config = ClientConfig {
            allow_loopback: true,
            ..ClientConfig::default()
        };
        let client = with_deadline(deadline, Client::connect(peers.addrs(), config)).await?;
        Ok(Self::new(
            client,
            Target::ReadOnly(peers.clone()),
            deadline,
            None,
        ))
    }

    /// The same store with a different per-operation deadline (connecting keeps
    /// the deadline it was given). A short deadline makes an unreachable
    /// network fail fast instead of after the default.
    #[must_use]
    pub fn with_op_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    fn client(&self) -> Arc<Client> {
        match self.client.read() {
            Ok(g) => Arc::clone(&g),
            Err(p) => Arc::clone(&p.into_inner()),
        }
    }

    /// Rebuild the client after an outage (throttled to once every 10 s).
    async fn heal(&self) {
        {
            let Ok(mut last) = self.last_heal.lock() else {
                return;
            };
            if last.is_some_and(|t| t.elapsed() < Duration::from_secs(10)) {
                return;
            }
            *last = Some(Instant::now());
        }
        let fresh = match &self.target {
            // No approval (no wallet transaction): the allowance granted when
            // this store first connected is still on the chain.
            Target::Funded(m) => connect_funded_with_key(m, self.deadline, None, false).await,
            Target::ReadOnly(p) => {
                let config = ClientConfig {
                    allow_loopback: true,
                    ..ClientConfig::default()
                };
                with_deadline(self.deadline, Client::connect(p.addrs(), config)).await
            }
            // No approval either: the allowance is already on the chain.
            Target::Mainnet(key) => connect_mainnet_funded(key, self.deadline).await,
            Target::MainnetReadOnly => connect_mainnet_read_only(self.deadline).await,
        };
        match fresh {
            Ok(c) => {
                if let Ok(mut g) = self.client.write() {
                    *g = Arc::new(c);
                }
                tracing::info!("autonomi client rebuilt after an outage");
            }
            Err(e) => tracing::warn!("autonomi client rebuild failed: {e}"),
        }
    }

    /// After an outage ant-core can report content it cannot locate as
    /// `NotFound` (empty or stale routing). Everything this store reads was
    /// written before and is named by a signed manifest, so `NotFound` is treated
    /// like `Unavailable` for healing; the error itself is still returned.
    async fn checked<T>(&self, r: Result<T, StoreError>) -> Result<T, StoreError> {
        if matches!(r, Err(StoreError::Unavailable(_) | StoreError::NotFound(_))) {
            self.heal().await;
        }
        r
    }

    /// Chunk addresses referenced by a public datamap (evidence for dedup tests).
    ///
    /// # Errors
    /// Store errors.
    #[doc(hidden)]
    pub async fn debug_public_chunks(&self, address: Digest) -> Result<Vec<Digest>, StoreError> {
        let client = self.client();
        let map = bounded(self.deadline, client.data_map_fetch(&address.0)).await?;
        Ok(map.infos().iter().map(|i| Digest(i.dst_hash.0)).collect())
    }

    /// Chunk addresses referenced by a private datamap (evidence for dedup tests).
    ///
    /// # Errors
    /// Decode errors.
    #[doc(hidden)]
    pub fn debug_private_chunks(datamap: &[u8]) -> Result<Vec<Digest>, StoreError> {
        let map = DataMap::from_bytes(datamap)
            .map_err(|e| StoreError::Integrity(format!("datamap decode: {e}")))?;
        Ok(map.infos().iter().map(|i| Digest(i.dst_hash.0)).collect())
    }

    /// Shared counters.
    #[must_use]
    pub fn counters(&self) -> Arc<Counters> {
        Arc::clone(&self.counters)
    }

    async fn upload(&self, bytes: Vec<u8>) -> Result<DataMap, StoreError> {
        let len = bytes.len() as u64;
        let client = self.client();
        let res = self
            .checked(bounded(self.deadline, client.data_upload(Bytes::from(bytes))).await)
            .await?;
        self.counters.puts.fetch_add(1, Ordering::Relaxed);
        self.counters.bytes_put.fetch_add(len, Ordering::Relaxed);
        Ok(res.data_map)
    }

    fn wallet(&self) -> Result<Arc<Wallet>, StoreError> {
        self.client()
            .wallet()
            .cloned()
            .ok_or_else(|| StoreError::Refused("read-only store: no wallet".to_string()))
    }

    async fn wallet_balances(&self) -> Result<Balances, StoreError> {
        let w = self.wallet()?;
        let tokens = with_store_deadline(self.deadline, w.balance_of_tokens()).await?;
        let gas = with_store_deadline(self.deadline, w.balance_of_gas_tokens()).await?;
        Ok(Balances {
            tokens_atto: u128_of(tokens),
            gas_wei: u128_of(gas),
        })
    }

    /// Transactions `address` sent that are not mined yet: its nonce counted
    /// with the pending block, less the one counted with the latest.
    async fn pending_transactions(&self, address: &str) -> Result<u64, StoreError> {
        let w = self.wallet()?;
        let url = w.network().rpc_url().as_str().to_string();
        let http = reqwest::Client::new();
        let mut counts = [0u64; 2];
        for (slot, block) in counts.iter_mut().zip(["pending", "latest"]) {
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "eth_getTransactionCount",
                "params": [address, block],
            });
            let answer: serde_json::Value = with_store_deadline(self.deadline, async {
                http.post(&url)
                    .json(&body)
                    .send()
                    .await
                    .map_err(refused)?
                    .json()
                    .await
                    .map_err(refused)
            })
            .await?;
            let hex = answer
                .get("result")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| StoreError::Unavailable(format!("nonce: {answer}")))?;
            *slot = u64::from_str_radix(hex.trim_start_matches("0x"), 16)
                .map_err(|e| StoreError::Unavailable(format!("nonce {hex}: {e}")))?;
        }
        let [pending, latest] = counts;
        Ok(pending.saturating_sub(latest))
    }

    /// Wait (up to the store deadline) until none of the wallet's
    /// transactions is pending. `false` when some still are (or the node
    /// cannot say): a balance read now could miss a payment, or count one in
    /// the wrong write.
    async fn settled(&self) -> bool {
        let Ok(w) = self.wallet() else {
            return false;
        };
        let own = format!("{:#x}", w.address());
        let until = Instant::now() + self.deadline;
        loop {
            if let Ok(0) = self.pending_transactions(&own).await {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Run one write while holding the wallet's lock (per address, see
    /// [`WALLET_LOCKS`]), and measure what it paid: also when it fails after
    /// paying for some chunks, so no payment goes unrecorded.
    ///
    /// A write that times out may have sent a payment still to be mined
    /// (dropping the upload cancels no transaction). So the measurement waits
    /// for the wallet to have nothing pending, before the write (an earlier
    /// payment mined late would land in this one's window: the write is not
    /// tried) and after it (a payment not mined yet is not in the balance:
    /// the cost is then unmeasured, and the archiver records its estimate).
    async fn paid<T, F>(&self, write: F) -> Result<(T, Paid), PaidError>
    where
        F: std::future::Future<Output = Result<T, StoreError>>,
    {
        let held = self.paid_prepare().await?;
        let out = write.await;
        self.paid_finish(held, out).await
    }

    /// The first half of [`Self::paid`]: the wallet's locks (this process's
    /// and other processes'), no payment still to be mined, and its balances
    /// before the write.
    async fn paid_prepare(&self) -> Result<PaidWrite, PaidError> {
        let address = self.payer_address().unwrap_or_default();
        let wallet = wallet_lock(&address).lock_owned().await;
        // And against other processes spending from it (the health probe).
        let spending = lock_wallet_across_processes(&address)
            .await
            .map_err(|e| PaidError {
                error: StoreError::Unavailable(e.to_string()),
                paid: Paid::default(),
            })?;
        if !self.settled().await {
            return Err(PaidError {
                error: StoreError::Unavailable(
                    "an earlier payment from this wallet is not mined yet".to_string(),
                ),
                paid: Paid::default(),
            });
        }
        let before = self.wallet_balances().await?;
        Ok(PaidWrite {
            _wallet: wallet,
            _spending: spending,
            before,
        })
    }

    /// The second half of [`Self::paid`], once the write (`out`) ended: what
    /// it cost, and the marker's next state.
    async fn paid_finish<T>(
        &self,
        held: PaidWrite,
        out: Result<T, StoreError>,
    ) -> Result<(T, Paid), PaidError> {
        let before = held.before;
        let settled = self.settled().await;
        let after = self.wallet_balances().await;
        // Without the second reading, or with a payment still pending, the
        // cost is unknown (not zero): the archiver records its estimate
        // instead, marked as such.
        // A balance that rose during the write (a deposit) hides what it
        // cost: unmeasured, like a reading that failed.
        let paid = match &after {
            Ok(a)
                if settled
                    && a.tokens_atto <= before.tokens_atto
                    && a.gas_wei <= before.gas_wei =>
            {
                Paid {
                    storage_atto: before.tokens_atto.saturating_sub(a.tokens_atto),
                    gas_wei: before.gas_wei.saturating_sub(a.gas_wei),
                    unmeasured: false,
                }
            }
            _ => Paid {
                unmeasured: true,
                ..Paid::default()
            },
        };
        // The marker of a payment this write began: once it stored and its
        // cost was measured, it waits for the caller's record; anything else
        // halts spending.
        if self
            .marker
            .compare_exchange(IN_FLIGHT, HALTED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            if let Some(guard) = &self.spend {
                let cost = if paid.unmeasured {
                    "an unknown amount".to_string()
                } else {
                    format!(
                        "{} atto of tokens and {} wei of gas measured",
                        paid.storage_atto, paid.gas_wei
                    )
                };
                match &out {
                    Ok(_) if !paid.unmeasured => {
                        guard.awaiting(&cost);
                        self.marker.store(AWAITING, Ordering::SeqCst);
                    }
                    Ok(_) => guard.fail(
                        "a paid write succeeded, but what it cost could not be measured (the wallet could not be read, or a payment was still pending)",
                    ),
                    Err(error) => guard.fail(&format!(
                        "a paid write failed after it may have paid ({cost}; a lagging node can hide a payment): {error}"
                    )),
                }
            }
        }
        match out {
            Ok(v) => Ok((v, paid)),
            Err(error) => Err(PaidError { error, paid }),
        }
    }

    /// Before a payment: refuse what the spend guard does not allow (no
    /// guard: allowed), then create its marker. Nothing is paid when this
    /// fails. Only `paid()` removes the marker, so a paying method called on
    /// its own leaves it, and spending halts (fail closed).
    async fn spend_gate(&self, what: &str) -> Result<(), StoreError> {
        let state = self.spend_check().await?;
        self.spend_begin(state, what)
    }

    /// The spend gate's checks, with its wallet read (the last wait before a
    /// payment): the marker state its payment begins from
    /// ([`Self::spend_begin`]).
    async fn spend_check(&self) -> Result<u8, StoreError> {
        let Some(guard) = &self.spend else {
            return Ok(CLEAR);
        };
        let state = self.marker.load(Ordering::SeqCst);
        // A marker this process is not awaiting the record of (an earlier
        // run's, a halt, or one a paying method left on its own) stops it.
        if state != AWAITING {
            if let Some(why) = guard.halted() {
                return Err(StoreError::Refused(why));
            }
            if state != CLEAR {
                return Err(StoreError::Refused(
                    "spending is halted in this process: a payment did not finish cleanly; nothing was paid".to_string(),
                ));
            }
        }
        let balances = self.wallet_balances().await?;
        if let Some(why) = guard.refusal(balances) {
            return Err(StoreError::Refused(why));
        }
        Ok(state)
    }

    /// Begin a payment from `state` ([`Self::spend_check`]): its marker. No
    /// wait: the write follows at once.
    fn spend_begin(&self, state: u8, what: &str) -> Result<(), StoreError> {
        let Some(guard) = &self.spend else {
            return Ok(());
        };
        if state == AWAITING {
            guard.begin_next(what).map_err(StoreError::Refused)?;
        } else {
            guard.begin(what).map_err(StoreError::Refused)?;
        }
        self.marker.store(IN_FLIGHT, Ordering::SeqCst);
        Ok(())
    }

    /// Store public bytes once the spend gate has passed, without waiting.
    async fn store_public(&self, bytes: Vec<u8>) -> Result<Digest, StoreError> {
        let map = self.upload(bytes).await?;
        let client = self.client();
        let addr = self
            .checked(bounded(self.deadline, client.data_map_store(&map)).await)
            .await?;
        Ok(Digest(addr))
    }

    /// Whether this process may pay nothing: a marker it is not awaiting the
    /// record of, or a payment of its own that did not finish cleanly.
    fn spending_halted(&self, guard: &SpendGuard) -> bool {
        match self.marker.load(Ordering::SeqCst) {
            AWAITING => false,
            CLEAR => guard.halted().is_some(),
            _ => true,
        }
    }

    async fn download(&self, map: &DataMap) -> Result<Vec<u8>, StoreError> {
        let client = self.client();
        let bytes = self
            .checked(bounded(self.deadline, client.data_download(map)).await)
            .await?;
        self.counters.gets.fetch_add(1, Ordering::Relaxed);
        self.counters
            .bytes_got
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(bytes.to_vec())
    }
}

impl ImmutableStore for AutonomiStore {
    async fn put_public(&self, bytes: Vec<u8>) -> Result<Digest, StoreError> {
        self.spend_gate("a public write").await?;
        self.store_public(bytes).await
    }

    async fn get_public(&self, address: Digest) -> Result<Vec<u8>, StoreError> {
        let client = self.client();
        let map = self
            .checked(bounded(self.deadline, client.data_map_fetch(&address.0)).await)
            .await?;
        self.download(&map).await
    }

    async fn put_private(&self, sealed: SealedBlob) -> Result<Vec<u8>, StoreError> {
        self.spend_gate("a sealed write").await?;
        let map = self.upload(sealed.into_bytes()).await?;
        map.to_bytes()
            .map_err(|e| StoreError::Integrity(format!("datamap encode: {e}")))
    }

    async fn get_private(&self, datamap: Vec<u8>) -> Result<Vec<u8>, StoreError> {
        let map = DataMap::from_bytes(&datamap)
            .map_err(|e| StoreError::Integrity(format!("datamap decode: {e}")))?;
        self.download(&map).await
    }

    async fn pointer_publish(
        &self,
        owner_seed: [u8; 32],
        target: Digest,
    ) -> Result<Digest, StoreError> {
        self.spend_gate("a Pointer write").await?;
        let (pk, sk) = ml_dsa_65().generate_keypair_from_seed(&owner_seed);
        let target = PointerTarget::new(PointerTargetKind::Chunk, target.0);
        let client = self.client();
        self.checked(bounded(self.deadline, client.pointer_update(&sk, &pk, target)).await)
            .await?;
        self.counters.pointer_puts.fetch_add(1, Ordering::Relaxed);
        Ok(Digest(pointer_address(&pk)))
    }

    fn evict_memory(&self) {
        // ant-core keeps fetched chunks in an in-memory cache inside the client.
        self.client().chunk_cache().clear();
    }

    async fn pointer_get(&self, pointer: Digest) -> Result<Option<Digest>, StoreError> {
        let client = self.client();
        let record = self
            .checked(bounded(self.deadline, client.pointer_get(&pointer.0)).await)
            .await?;
        Ok(record.map(|p| Digest(p.target().address)))
    }

    async fn put_public_paid(&self, bytes: Vec<u8>) -> Result<(Digest, Paid), PaidError> {
        self.paid(self.put_public(bytes)).await
    }

    async fn put_private_paid(&self, sealed: SealedBlob) -> Result<(Vec<u8>, Paid), PaidError> {
        self.paid(self.put_private(sealed)).await
    }

    async fn put_public_paid_if<R>(
        &self,
        bytes: Vec<u8>,
        ready: R,
    ) -> Result<(Digest, Paid), PaidError>
    where
        R: Future<Output = Result<(), StoreError>> + Send,
    {
        // Inside the paid write, after every wait (the wallet's locks, the
        // settlement, the spend gate's wallet read) and before the payment's
        // marker: `ready` is the last thing awaited before the upload. Until
        // the marker, nothing was sent: a refusal or a withdrawal costs
        // nothing (measured as such) and halts nothing.
        let held = self.paid_prepare().await?;
        let unsent = |error| {
            Err(PaidError {
                error,
                paid: Paid::default(),
            })
        };
        let state = match self.spend_check().await {
            Ok(s) => s,
            Err(e) => return unsent(e),
        };
        if let Err(e) = ready.await {
            return unsent(e);
        }
        // The run's lease again (it may have lapsed while `ready` waited):
        // read from its file, with no wait.
        if let Some(why) = self
            .spend
            .as_ref()
            .and_then(|g| g.lease.as_ref())
            .and_then(Lease::lapsed)
        {
            return unsent(StoreError::Refused(why));
        }
        if let Err(e) = self.spend_begin(state, "a public write") {
            return unsent(e);
        }
        let out = self.store_public(bytes).await;
        self.paid_finish(held, out).await
    }

    fn spending_halt(&self) -> Option<String> {
        let guard = self.spend.as_ref()?;
        match self.marker.load(Ordering::SeqCst) {
            // A payment of this process that did not finish cleanly.
            HALTED => Some(guard.halted().unwrap_or_else(|| {
                "spending is halted in this process: a payment did not finish cleanly".to_string()
            })),
            // Nothing under way here: a marker on disk was left by an
            // earlier run (or another process), and halts this one.
            CLEAR => guard.halted(),
            // A payment under way, or waiting for its record: its marker is
            // the crash guard of a healthy write, not a halt.
            _ => None,
        }
    }

    fn payment_under_way(&self) -> bool {
        self.spend.is_some() && self.marker.load(Ordering::SeqCst) == IN_FLIGHT
    }

    async fn spend_refusal(&self) -> Option<String> {
        let guard = self.spend.as_ref()?;
        if let Some(why) = guard.halted() {
            return Some(why);
        }
        if self.spending_halted(guard) {
            return Some(
                "spending is halted in this process: a payment did not finish cleanly".to_string(),
            );
        }
        let raw = self.wallet_balances().await.ok()?;
        guard.refusal(raw)
    }

    async fn pointer_publish_paid(
        &self,
        owner_seed: [u8; 32],
        target: Digest,
    ) -> Result<(Digest, Paid), PaidError> {
        self.paid(self.pointer_publish(owner_seed, target)).await
    }

    fn pointer_address(&self, owner_seed: [u8; 32]) -> Option<Digest> {
        Some(pointer_address_for(owner_seed))
    }

    fn payer_address(&self) -> Option<String> {
        self.client().wallet().map(|w| w.address().to_string())
    }

    fn payments_recorded(&self) {
        if let Some(guard) = &self.spend {
            if self
                .marker
                .compare_exchange(AWAITING, CLEAR, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                guard.finish();
            }
        }
    }

    fn payments_unrecorded(&self, why: &str) {
        if let Some(guard) = &self.spend {
            if self
                .marker
                .compare_exchange(AWAITING, HALTED, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                guard.fail(&format!(
                    "payments succeeded, but the archiver could not record what they stored ({why}): a retry would pay again"
                ));
            }
        }
    }

    /// The wallet's balances; with a spend guard, only what it may still
    /// spend (nothing while spending is halted), so admission refuses what
    /// the guard would.
    async fn balances(&self) -> Result<Balances, StoreError> {
        let raw = self.wallet_balances().await?;
        Ok(match &self.spend {
            None => raw,
            Some(guard) if self.spending_halted(guard) => Balances::default(),
            Some(guard) => guard.spendable(raw),
        })
    }
}

async fn with_store_deadline<T, E, F>(deadline: Duration, fut: F) -> Result<T, StoreError>
where
    F: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    match tokio::time::timeout(deadline, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(StoreError::Unavailable(format!(
            "wallet: {}",
            redact_hex(&e.to_string())
        ))),
        Err(_) => Err(StoreError::Unavailable(format!(
            "wallet timed out after {deadline:?}"
        ))),
    }
}

/// Pointer address for an owner seed, without touching the network.
#[must_use]
pub fn pointer_address_for(owner_seed: [u8; 32]) -> Digest {
    let (pk, _) = ml_dsa_65().generate_keypair_from_seed(&owner_seed);
    Digest(pointer_address(&pk))
}
