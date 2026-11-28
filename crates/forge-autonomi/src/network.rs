//! Guarded connection to the local devnet described by a manifest file, and
//! the explicit, opt-in connection to Autonomi mainnet (`docs/MAINNET.md`).

use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ant_core::config::resolve_evm_network;
use ant_core::data::{Client, ClientConfig, EvmNetwork, MultiAddr, PaymentMode, Wallet, U256};
use ant_core::network_defaults::bundled_bootstrap_seeds;
use bytes::Bytes;
#[cfg(unix)]
use rustix::process::{getuid, setrlimit, Resource, Rlimit};
#[cfg(target_os = "linux")]
use rustix::process::{set_dumpable_behavior, DumpableBehavior};
use serde::{Serialize, Serializer};

use crate::guard::{parse_local_manifest, GuardError, LocalManifest, LocalPeers};

/// Errors connecting to or probing the local devnet.
#[derive(Debug, thiserror::Error)]
pub enum NetworkError {
    /// The manifest file could not be read.
    #[error("cannot read devnet manifest {path}: {source}")]
    Read {
        /// Manifest path.
        path: PathBuf,
        /// IO error.
        source: std::io::Error,
    },
    /// The manifest is not local-only.
    #[error(transparent)]
    Guard(#[from] GuardError),
    /// ant-core refused or failed.
    #[error("autonomi: {0}")]
    Autonomi(String),
    /// The operation did not finish in time (network frozen or gone).
    #[error("autonomi operation timed out after {0:?}")]
    Timeout(Duration),
    /// A mainnet wallet key file was refused (its content is never quoted).
    #[error("wallet key {path}: {why}")]
    WalletKey {
        /// The key file.
        path: PathBuf,
        /// Why it was refused.
        why: String,
    },
}

/// Whether `text` holds what looks like a private key: a run of 64 or more
/// hex digits. Such a value is never echoed back in an error.
#[must_use]
pub fn looks_like_key(text: &str) -> bool {
    let mut run = 0usize;
    for b in text.bytes() {
        run = if b.is_ascii_hexdigit() { run + 1 } else { 0 };
        if run >= 64 {
            return true;
        }
    }
    false
}

/// `text` with every run of 64 hex digits or more (an optional `0x`
/// included) replaced: a library's error can carry a signed transaction, or
/// its signature's 64-digit parts, which would let anyone broadcast it, and
/// such text is logged and kept. Addresses (40 digits) stay readable;
/// transaction hashes are elided too (the wallet's address finds them).
#[must_use]
pub fn redact_hex(text: &str) -> String {
    fn flush(out: &mut String, run: &mut String) {
        if run.len() >= 64 {
            if out.ends_with("0x") || out.ends_with("0X") {
                out.truncate(out.len() - 2);
            }
            out.push_str("[long hex elided]");
        } else {
            out.push_str(run);
        }
        run.clear();
    }
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    for c in text.chars() {
        if c.is_ascii_hexdigit() {
            run.push(c);
        } else {
            flush(&mut out, &mut run);
            out.push(c);
        }
    }
    flush(&mut out, &mut run);
    out
}

/// A library's error, as this crate reports it (see [`redact_hex`]).
fn lib_error(e: impl std::fmt::Display) -> NetworkError {
    NetworkError::Autonomi(redact_hex(&e.to_string()))
}

/// No core dump of this process, which is about to hold a private key: its
/// memory never reaches a file.
///
/// # Errors
/// The limit cannot be set.
#[cfg(unix)]
pub fn disable_core_dumps() -> Result<(), String> {
    setrlimit(
        Resource::Core,
        Rlimit {
            current: Some(0),
            maximum: Some(0),
        },
    )
    .map_err(|e| format!("cannot turn core dumps off ({e}), so the key is not read"))?;
    // On Linux a crash can also go to a collector program whatever the
    // limit: the process is made not dumpable at all.
    #[cfg(target_os = "linux")]
    set_dumpable_behavior(DumpableBehavior::NotDumpable).map_err(|e| {
        format!("cannot make this process not dumpable ({e}), so the key is not read")
    })?;
    Ok(())
}

/// Every folder above `path`, up to `/`, belongs to this user or the system
/// and only its owner can write to it: no other user can swap the file.
#[cfg(unix)]
fn safe_folders(path: &Path) -> Result<(), String> {
    let me = getuid().as_raw();
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let real = std::fs::canonicalize(parent).map_err(|e| format!("its folder: {e}"))?;
    for dir in real.ancestors() {
        // A folder named like a key is never echoed either.
        let shown = if dir.to_str().is_some_and(looks_like_key) {
            "(a folder whose path looks like a key)".to_string()
        } else {
            dir.display().to_string()
        };
        let meta = std::fs::metadata(dir).map_err(|e| format!("{shown}: {e}"))?;
        if meta.uid() != me && meta.uid() != 0 {
            return Err(format!(
                "a folder above it belongs to another user ({shown}): keep it under folders only you or the system own"
            ));
        }
        if meta.permissions().mode() & 0o022 != 0 {
            return Err(format!(
                "a folder above it can be written by others ({shown}): keep it in folders only their owner can change"
            ));
        }
    }
    Ok(())
}

/// A mainnet wallet's private key, read from a file only its owner can read.
///
/// It is never printed: the type has no `Debug` or `Display`, and no error
/// quotes the file's content.
#[derive(Clone)]
pub struct WalletKey(String);

impl WalletKey {
    /// Read the key at `path`: one 32-byte private key in hex (an optional
    /// `0x`), alone in a regular file (not a link, and with no other name)
    /// that this user owns, of mode 600, in folders that only this user or
    /// the system own and only their owner can change, all the way up. Core
    /// dumps are turned off first. The file is opened once and checked
    /// through that handle against the path's own entry (no swap between the
    /// check and the read). Access lists (ACLs) are checked by the scripts
    /// (`docs/MAINNET.md`). A path that looks like a key is never echoed.
    ///
    /// # Errors
    /// [`NetworkError::WalletKey`]: unreadable, a link, not this user's, not
    /// mode 600, in an unsafe folder, or not one key; core dumps cannot be
    /// turned off.
    pub fn read(path: &Path) -> Result<Self, NetworkError> {
        let as_key = path.to_str().is_some_and(looks_like_key);
        let shown = if as_key {
            PathBuf::from("(a path that looks like a key, not printed)")
        } else {
            path.to_path_buf()
        };
        let refuse = |why: String| NetworkError::WalletKey {
            path: shown.clone(),
            why,
        };
        if as_key && !path.exists() {
            return Err(refuse(
                "give the path of a file holding the key, never the key itself".to_string(),
            ));
        }
        #[cfg(unix)]
        disable_core_dumps().map_err(&refuse)?;
        let entry = std::fs::symlink_metadata(path).map_err(|e| refuse(e.to_string()))?;
        if entry.file_type().is_symlink() {
            return Err(refuse(
                "it is a symbolic link: give the file itself".to_string(),
            ));
        }
        let mut file = File::open(path).map_err(|e| refuse(e.to_string()))?;
        let meta = file.metadata().map_err(|e| refuse(e.to_string()))?;
        if !meta.is_file() {
            return Err(refuse("not a regular file".to_string()));
        }
        #[cfg(unix)]
        {
            if meta.dev() != entry.dev() || meta.ino() != entry.ino() {
                return Err(refuse(
                    "it was replaced while it was being opened".to_string(),
                ));
            }
            if meta.nlink() != 1 {
                return Err(refuse(
                    "it has other names (hard links): keep a single file only you can read"
                        .to_string(),
                ));
            }
            if meta.uid() != getuid().as_raw() {
                return Err(refuse(
                    "it belongs to another user: it must be yours".to_string(),
                ));
            }
            if meta.permissions().mode() & 0o7777 != 0o600 {
                return Err(refuse(format!(
                    "its mode is {:o}: make it its owner's only, mode 600 (chmod 600 {})",
                    meta.permissions().mode() & 0o7777,
                    shown.display()
                )));
            }
            safe_folders(path).map_err(&refuse)?;
        }
        let mut text = String::new();
        file.read_to_string(&mut text)
            .map_err(|e| refuse(e.to_string()))?;
        let hex = text.trim();
        let hex = hex.strip_prefix("0x").unwrap_or(hex);
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(refuse(
                "it must hold one 32-byte private key in hex, and nothing else".to_string(),
            ));
        }
        // The wallet must build from it (a key of all zeroes, or past the
        // curve's order, does not).
        Wallet::new_from_private_key(EvmNetwork::ArbitrumOne, hex)
            .map_err(|_| refuse("it is not a valid private key".to_string()))?;
        Ok(Self(hex.to_string()))
    }

    /// The byte strings a copy of this key would show in a file, a log or a
    /// process listing: its hex in lower case, upper case and as the file
    /// holds it, and its 32 raw bytes. For a leak scan only: never print them.
    #[must_use]
    pub fn leak_patterns(&self) -> Vec<Vec<u8>> {
        let mut out = vec![
            self.0.to_ascii_lowercase().into_bytes(),
            self.0.to_ascii_uppercase().into_bytes(),
            self.0.clone().into_bytes(),
        ];
        if let Ok(raw) = hex::decode(&self.0) {
            out.push(raw);
        }
        out.sort();
        out.dedup();
        out
    }

    /// The wallet's address on Arbitrum One (public).
    ///
    /// # Errors
    /// Never for a key [`WalletKey::read`] accepted.
    pub fn address(&self) -> Result<String, NetworkError> {
        Ok(self.wallet()?.address().to_string())
    }

    /// The wallet on Arbitrum One (Autonomi mainnet's payment chain).
    ///
    /// # Errors
    /// Never for a key [`WalletKey::read`] accepted.
    pub fn wallet(&self) -> Result<Wallet, NetworkError> {
        Wallet::new_from_private_key(EvmNetwork::ArbitrumOne, &self.0)
            .map_err(|e| NetworkError::Autonomi(format!("wallet: {e}")))
    }
}

/// The QUIC addresses of the Autonomi mainnet seeds bundled with ant-core.
///
/// # Errors
/// The bundled list does not parse, or holds no QUIC seed.
pub fn mainnet_seeds() -> Result<Vec<SocketAddr>, NetworkError> {
    let seeds = bundled_bootstrap_seeds().map_err(lib_error)?;
    let addrs: Vec<SocketAddr> = seeds
        .quic
        .iter()
        .filter_map(MultiAddr::socket_addr)
        .collect();
    if addrs.is_empty() {
        return Err(NetworkError::Autonomi(
            "ant-core bundles no mainnet seed".to_string(),
        ));
    }
    Ok(addrs)
}

/// A client of the guarded local devnet without a wallet: it reads and gets
/// quotes, and cannot pay for anything.
///
/// # Errors
/// Connection failure or timeout.
pub async fn connect_local_read_only(
    peers: &LocalPeers,
    deadline: Duration,
) -> Result<Client, NetworkError> {
    let config = ClientConfig {
        allow_loopback: true,
        ..ClientConfig::default()
    };
    with_deadline(deadline, Client::connect(peers.addrs(), config)).await
}

/// A client of Autonomi mainnet without a wallet: it reads and gets quotes,
/// which cost nothing, and cannot pay for anything.
///
/// # Errors
/// No seed, connection failure or timeout.
pub async fn connect_mainnet_read_only(deadline: Duration) -> Result<Client, NetworkError> {
    let addrs = mainnet_seeds()?;
    with_deadline(deadline, Client::connect(&addrs, ClientConfig::default())).await
}

/// A client of Autonomi mainnet paying with `key` on Arbitrum One. It sends
/// nothing: the payment library grants the payment vault an unlimited
/// allowance over the wallet's tokens inside the first payment (and again
/// whenever it is short), so the wallet must hold only what may be spent
/// (`docs/MAINNET.md`).
///
/// # Errors
/// Connection or wallet failure, or timeout.
pub async fn connect_mainnet_funded(
    key: &WalletKey,
    deadline: Duration,
) -> Result<Client, NetworkError> {
    let wallet = key.wallet()?;
    Ok(connect_mainnet_read_only(deadline)
        .await?
        .with_wallet(wallet))
}

/// Hold `address`'s spending against every other process of this user on
/// this machine (an OS file lock on
/// `$TMPDIR/forge-poc-wallet-locks/<address>.lock`, released when the
/// returned file is dropped). A wallet's
/// cost is measured as the difference of its balances around a write: no
/// other process may spend from it meanwhile (the devnet health probe, a
/// second archiver, a CLI), which a lock inside one process cannot ensure.
///
/// # Errors
/// The lock file cannot be created or locked.
pub async fn lock_wallet_across_processes(address: &str) -> Result<std::fs::File, NetworkError> {
    let dir = std::env::temp_dir().join("forge-poc-wallet-locks");
    let path = dir.join(format!("{}.lock", address.to_ascii_lowercase()));
    let locked = tokio::task::spawn_blocking(move || -> std::io::Result<std::fs::File> {
        std::fs::create_dir_all(&dir)?;
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        f.lock()?;
        Ok(f)
    })
    .await
    .map_err(|e| NetworkError::Autonomi(format!("wallet lock: {e}")))?;
    locked.map_err(|e| NetworkError::Autonomi(format!("wallet lock: {e}")))
}

/// The address of the devnet's funded key (the archiver's own wallet).
///
/// # Errors
/// A manifest without its local EVM block, or a malformed key.
pub fn funded_address(local: &LocalManifest) -> Result<String, NetworkError> {
    let key = local
        .get()
        .evm
        .as_ref()
        .map(|e| e.wallet_private_key.trim_start_matches("0x").to_string())
        .ok_or(NetworkError::Guard(GuardError::MissingEvm))?;
    let w = Wallet::new_from_private_key(local_evm(local)?, &key).map_err(lib_error)?;
    Ok(w.address().to_string())
}

/// Standard location of the devnet manifest inside a POC state directory.
#[must_use]
pub fn manifest_path(state_dir: &Path) -> PathBuf {
    state_dir.join("devnet").join("manifest.json")
}

/// Read and guard the manifest at `path`.
///
/// # Errors
/// [`NetworkError::Read`] or [`NetworkError::Guard`].
pub fn load_manifest(path: &Path) -> Result<LocalManifest, NetworkError> {
    let json = std::fs::read_to_string(path).map_err(|source| NetworkError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(parse_local_manifest(&json)?)
}

/// Run `fut` with a deadline, mapping both failure kinds to [`NetworkError`].
///
/// # Errors
/// [`NetworkError::Timeout`] or the future's own error rendered as text.
pub async fn with_deadline<T, E, F>(deadline: Duration, fut: F) -> Result<T, NetworkError>
where
    F: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    match tokio::time::timeout(deadline, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(lib_error(e)),
        Err(_) => Err(NetworkError::Timeout(deadline)),
    }
}

/// The local devnet's EVM network (payment token and vault on the local chain).
///
/// # Errors
/// A manifest without its local EVM block.
pub fn local_evm(local: &LocalManifest) -> Result<EvmNetwork, NetworkError> {
    resolve_evm_network(Some("local"), Some(local.get())).map_err(lib_error)
}

/// Connect a client to the guarded local devnet, paying with `key` (hex) or,
/// without one, the devnet's funded key. With `approve`, connecting approves the payment vault (a transaction:
/// the wallet must hold gas, and the caller holds its wallet lock); a
/// reconnection after an outage passes `false`, since the allowance granted
/// at the first connection stays on the chain.
///
/// # Errors
/// Guard, connection, wallet or approval failures, or timeout.
pub async fn connect_funded_with_key(
    local: &LocalManifest,
    deadline: Duration,
    key: Option<&str>,
    approve: bool,
) -> Result<Client, NetworkError> {
    let manifest = local.get();
    let addrs: Vec<SocketAddr> = manifest
        .bootstrap
        .iter()
        .filter_map(MultiAddr::socket_addr)
        .collect();
    let evm = resolve_evm_network(Some("local"), Some(manifest)).map_err(lib_error)?;
    let key = match key {
        Some(k) => k.trim_start_matches("0x").to_string(),
        None => manifest
            .evm
            .as_ref()
            .map(|e| e.wallet_private_key.trim_start_matches("0x").to_string())
            .ok_or(NetworkError::Guard(GuardError::MissingEvm))?,
    };
    let config = ClientConfig {
        allow_loopback: true,
        ..ClientConfig::default()
    };
    let client = with_deadline(deadline, Client::connect(&addrs, config)).await?;
    let wallet = Wallet::new_from_private_key(evm, &key)
        .map_err(|e| NetworkError::Autonomi(format!("wallet: {e}")))?;
    let client = client.with_wallet(wallet);
    if approve {
        with_deadline(deadline, client.approve_token_spend()).await?;
    }
    Ok(client)
}

/// What storing a file would cost, from live quotes (ant-core's estimate:
/// nothing is paid, no wallet is needed).
#[derive(Debug, Serialize)]
pub struct CostEstimate {
    /// The file's size.
    pub file_size: u64,
    /// Chunks it encrypts to (without a public datamap chunk).
    pub chunk_count: usize,
    /// Storage tokens (atto), extrapolated from sampled quotes (JSON: a
    /// string, exact past 2^53).
    #[serde(serialize_with = "as_text")]
    pub storage_cost_atto: u128,
    /// Gas (wei): ant-core's heuristic, not a live gas price (JSON: a string).
    #[serde(serialize_with = "as_text")]
    pub gas_cost_wei_estimate: u128,
    /// How far to trust `storage_cost_atto` (ant-core's own grading).
    pub confidence: String,
}

/// Estimate what storing `path` costs on `client`'s network (one payment
/// per chunk wave, as the archiver's writes pay). Nothing is paid.
///
/// # Errors
/// Unreadable file, encryption or quote failure, or timeout.
pub async fn estimate_upload(
    client: &Client,
    path: &Path,
    deadline: Duration,
) -> Result<CostEstimate, NetworkError> {
    let e = with_deadline(
        deadline,
        client.estimate_upload_cost(path, PaymentMode::Single, None),
    )
    .await?;
    let number = |what: &str, v: &str| {
        v.parse::<u128>()
            .map_err(|_| NetworkError::Autonomi(format!("estimate: {what} {v} is not a number")))
    };
    Ok(CostEstimate {
        file_size: e.file_size,
        chunk_count: e.chunk_count,
        storage_cost_atto: number("storage cost", &e.storage_cost_atto)?,
        gas_cost_wei_estimate: number("gas", &e.estimated_gas_cost_wei)?,
        confidence: format!("{:?}", e.confidence),
    })
}

/// A wallet's public address and balances (reading costs nothing).
#[derive(Debug, Serialize)]
pub struct WalletReport {
    /// The wallet's address.
    pub address: String,
    /// Payment tokens (atto; JSON: a string, exact past 2^53).
    #[serde(serialize_with = "as_text")]
    pub tokens_atto: u128,
    /// Gas (wei; JSON: a string).
    #[serde(serialize_with = "as_text")]
    pub gas_wei: u128,
}

/// An amount as a JSON string: JSON numbers lose precision past 2^53 in
/// most readers (JavaScript), and amounts in atto pass it at 0.01 token.
fn as_text<S: Serializer>(v: &u128, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&v.to_string())
}

/// Read `wallet`'s balances.
///
/// # Errors
/// The chain cannot be read, or timeout.
pub async fn wallet_report(
    wallet: &Wallet,
    deadline: Duration,
) -> Result<WalletReport, NetworkError> {
    let tokens = with_deadline(deadline, wallet.balance_of_tokens()).await?;
    let gas = with_deadline(deadline, wallet.balance_of_gas_tokens()).await?;
    Ok(WalletReport {
        address: wallet.address().to_string(),
        tokens_atto: u128::try_from(tokens).unwrap_or(u128::MAX),
        gas_wei: u128::try_from(gas).unwrap_or(u128::MAX),
    })
}

/// The devnet's funded wallet (the archiver's own on the devnet).
///
/// # Errors
/// A manifest without its local EVM block, or a malformed key.
pub fn funded_wallet(local: &LocalManifest) -> Result<Wallet, NetworkError> {
    let key = local
        .get()
        .evm
        .as_ref()
        .map(|e| e.wallet_private_key.trim_start_matches("0x").to_string())
        .ok_or(NetworkError::Guard(GuardError::MissingEvm))?;
    Wallet::new_from_private_key(local_evm(local)?, &key)
        .map_err(|e| NetworkError::Autonomi(format!("wallet: {e}")))
}

/// Result of a health probe (one real store + fetch round-trip).
#[derive(Debug, Serialize)]
pub struct HealthReport {
    /// Whether the round-trip succeeded byte-for-byte.
    pub ok: bool,
    /// Node count from the manifest.
    pub nodes: usize,
    /// Bootstrap peers from the manifest.
    pub bootstrap: Vec<String>,
    /// Connect + approve time.
    pub connect_ms: u128,
    /// Store time.
    pub put_ms: u128,
    /// Fetch time.
    pub get_ms: u128,
    /// Datamap address of the probe (empty when no write was tested).
    pub probe_address: String,
    /// Whether a write was tested: the probe pays with a wallet of its own
    /// (funded when the devnet starts); a devnet started before had none,
    /// and the probe then only connects.
    pub write_tested: bool,
}

/// The health probe's own wallet: Anvil's standard test account 9 (a
/// public, local-only test key; the devnet funds account 0, the archiver's
/// wallet). It has test ETH for gas from Anvil; `forge-devnet start` sends it
/// payment tokens. The probe never pays with the archiver's wallet, so it
/// never spends funds held for accepted pushes.
pub const PROBE_KEY: &str = "2a871d0798f97d79848a013d4936a73bf4cc922c825d33c1cf7073dff6d409c6";

/// Payment tokens `forge-devnet start` sends the probe's wallet (atto: 100).
pub const PROBE_TOKENS_ATTO: u128 = 100_000_000_000_000_000_000;

/// Send the probe's wallet its payment tokens from the devnet's funded key,
/// right after the devnet starts (nothing else uses it yet).
///
/// # Errors
/// A wallet or chain failure.
pub async fn fund_probe_wallet(
    local: &LocalManifest,
    deadline: Duration,
) -> Result<(), NetworkError> {
    let evm = local_evm(local)?;
    let key = local
        .get()
        .evm
        .as_ref()
        .map(|e| e.wallet_private_key.trim_start_matches("0x").to_string())
        .ok_or(NetworkError::Guard(GuardError::MissingEvm))?;
    let funded = Wallet::new_from_private_key(evm.clone(), &key).map_err(lib_error)?;
    let probe = Wallet::new_from_private_key(evm, PROBE_KEY).map_err(lib_error)?;
    with_deadline(
        deadline,
        funded.transfer_tokens(probe.address(), U256::from(PROBE_TOKENS_ATTO)),
    )
    .await
    .map(|_| ())
}

/// Store a unique probe and read it back.
///
/// # Errors
/// Any connection/store/fetch failure or timeout.
pub async fn probe(
    local: &LocalManifest,
    deadline: Duration,
) -> Result<HealthReport, NetworkError> {
    let manifest = local.get();
    // Its own wallet (`PROBE_KEY`), never the archiver's. Without payment
    // tokens (a devnet started before probes had a wallet) it only connects.
    let evm = local_evm(local)?;
    let wallet = Wallet::new_from_private_key(evm, PROBE_KEY).map_err(lib_error)?;
    let _spending = lock_wallet_across_processes(&wallet.address().to_string()).await?;
    let tokens = with_deadline(deadline, wallet.balance_of_tokens()).await?;
    let funded = tokens >= U256::from(PROBE_TOKENS_ATTO / 1000);
    let t = Instant::now();
    let client = connect_funded_with_key(local, deadline, Some(PROBE_KEY), funded).await?;
    let connect_ms = t.elapsed().as_millis();
    if !funded {
        return Ok(HealthReport {
            ok: true,
            nodes: manifest.node_count,
            bootstrap: manifest.bootstrap.iter().map(ToString::to_string).collect(),
            connect_ms,
            put_ms: 0,
            get_ms: 0,
            probe_address: String::new(),
            write_tested: false,
        });
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let body = Bytes::from(format!("forge-poc health probe {nonce}"));
    let t = Instant::now();
    let uploaded = with_deadline(deadline, client.data_upload(body.clone())).await?;
    let address = with_deadline(deadline, client.data_map_store(&uploaded.data_map)).await?;
    let put_ms = t.elapsed().as_millis();
    let t = Instant::now();
    let map = with_deadline(deadline, client.data_map_fetch(&address)).await?;
    let back = with_deadline(deadline, client.data_download(&map)).await?;
    let get_ms = t.elapsed().as_millis();
    Ok(HealthReport {
        ok: back == body,
        nodes: manifest.node_count,
        bootstrap: manifest.bootstrap.iter().map(ToString::to_string).collect(),
        connect_ms,
        put_ms,
        get_ms,
        probe_address: hex::encode(address),
        write_tested: true,
    })
}
