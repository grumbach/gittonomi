//! `forge-server archiver ...` (the archiver beside Gitea) and
//! `forge-server hook ...` (the Git hooks Gitea runs).
#![recursion_limit = "512"]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use forge_archiver::payments::DEVNET_PRICE_FLOOR;
use forge_archiver::recovery::RecoveryCard;
use forge_archiver::{Archiver, ArchiverConfig};
use forge_autonomi::network::{load_manifest, manifest_path, WalletKey};
use forge_autonomi::store::{AutonomiStore, Lease, SpendGuard};
use forge_core::keys::{write_private, ArchiveKey};
use forge_core::private::RecoveryRoot;
use forge_server::archiver_http::{router as archiver_router, OAuthClient, Service, ServiceConfig};
use forge_server::args::{read_secret, Args};
use forge_server::forge_client::HttpForge;
use forge_server::net::{serve_http1, DeadlineListener};
use rand::rngs::OsRng;
use rand::RngCore;
use serde_json::Value;
use tokio::signal::unix::{signal, SignalKind};

type AnyResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const USAGE: &str = "usage:
  forge-server archiver --state-dir DIR --port N --origin URL --forge-origin URL --forge-instance ID
                        --service-user U --service-token-file F --hook-secret-file F
                        --oauth-client-file F [--operator-token-file F] [--pull-batch-secs SECS]
                        [--devnet-state-dir DIR] [--test-hooks]
                        [--mainnet --wallet-key-file F --wallet-address ADDR]
                        [--spend-min-tokens-atto N --spend-min-gas-wei N]
                        [--spend-max-tokens-atto N --spend-max-gas-wei N]
                        [--spend-lease-file F --spend-lease-secs SECS]
  forge-server hook (pre-receive|post-receive|reference-transaction) --config FILE [phase]
                    (run by Gitea from each repository's Git hooks; see scripts/forge.sh)";

/// Resolves on SIGTERM or SIGINT. Libraries in the Autonomi stack install their
/// own handlers, so the default "terminate" action cannot be relied on.
async fn shutdown_signal() {
    let term = async {
        match signal(SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        () = term => {},
    }
}

/// A response write that makes no progress for this long drops the connection.
const WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(30);

async fn listen(port: &str) -> AnyResult<DeadlineListener> {
    // Loopback only.
    let inner = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await?;
    Ok(DeadlineListener::new(inner, WRITE_STALL_TIMEOUT))
}

/// Every flag `archiver` reads.
const ARCHIVER_FLAGS: &[&str] = &[
    "oauth-client-file",
    "operator-token-file",
    "state-dir",
    "port",
    "origin",
    "forge-origin",
    "forge-instance",
    "service-user",
    "service-token-file",
    "hook-secret-file",
    "devnet-state-dir",
    "mainnet",
    "wallet-key-file",
    "wallet-address",
    "spend-min-tokens-atto",
    "spend-min-gas-wei",
    "spend-max-tokens-atto",
    "spend-max-gas-wei",
    "spend-lease-file",
    "spend-lease-secs",
    "test-hooks",
    "pull-batch-secs",
];

/// The spend guard the operator asked for: both floors, or neither (a
/// mainnet archiver must have one, see `run_archiver`), with optional
/// ceilings (both or neither) and lease. Its halt file is `spending-halted`
/// in the state directory.
fn spend_guard(a: &Args, state_dir: &Path) -> AnyResult<Option<SpendGuard>> {
    let whole = |flag: &str, unit: &str| -> AnyResult<Option<u128>> {
        a.opt(flag)
            .map(|v| v.parse::<u128>())
            .transpose()
            .map_err(|_| format!("--{flag} must be a whole number of {unit}").into())
    };
    let (min_tokens, min_gas) = (
        whole("spend-min-tokens-atto", "atto")?,
        whole("spend-min-gas-wei", "wei")?,
    );
    let (max_tokens, max_gas) = (
        whole("spend-max-tokens-atto", "atto")?,
        whole("spend-max-gas-wei", "wei")?,
    );
    if max_tokens.is_some() != max_gas.is_some() {
        return Err("--spend-max-tokens-atto and --spend-max-gas-wei go together".into());
    }
    let lease = match (a.opt("spend-lease-file"), a.opt("spend-lease-secs")) {
        (None, None) => None,
        (Some(file), Some(secs)) => Some(Lease::new(
            PathBuf::from(file),
            Duration::from_secs(
                secs.parse::<u64>()
                    .ok()
                    .filter(|s| (30..=3600).contains(s))
                    .ok_or("--spend-lease-secs must be 30..=3600")?,
            ),
        )),
        _ => return Err("--spend-lease-file and --spend-lease-secs go together".into()),
    };
    match (min_tokens, min_gas) {
        (None, None) => {
            if max_tokens.is_some() || lease.is_some() {
                return Err("the spending ceilings and lease need the floors, --spend-min-tokens-atto and --spend-min-gas-wei".into());
            }
            Ok(None)
        }
        (Some(min_tokens_atto), Some(min_gas_wei)) => Ok(Some(SpendGuard {
            min_tokens_atto,
            min_gas_wei,
            halt_file: state_dir.join("spending-halted"),
            max_tokens_atto: max_tokens,
            max_gas_wei: max_gas,
            lease,
        })),
        _ => Err("--spend-min-tokens-atto and --spend-min-gas-wei go together".into()),
    }
}

/// A fresh operator token for `/api/debug/*`, written (0600) to
/// `<state-dir>/debug-token` for the test harness.
fn write_debug_token(state_dir: &Path) -> AnyResult<String> {
    let mut raw = [0u8; 24];
    OsRng.fill_bytes(&mut raw);
    let token = hex::encode(raw);
    let tmp = state_dir.join(format!("debug-token.tmp-{}", std::process::id()));
    write_private(&tmp, &token)?;
    std::fs::rename(&tmp, state_dir.join("debug-token"))?;
    Ok(token)
}

async fn run_archiver(a: &Args) -> AnyResult<()> {
    a.only(ARCHIVER_FLAGS)?;
    let state_dir = PathBuf::from(a.req("state-dir")?);
    // Which network, and what it may spend: checked before anything is
    // written or connected (a mainnet command line that is wrong in any way
    // stops here).
    let mainnet = a.has("mainnet");
    // A mainnet write collects quotes for a minute or more, and one cut short
    // by its deadline may already have paid.
    let op_deadline = Duration::from_secs(if mainnet { 600 } else { 90 });
    let guard = spend_guard(a, &state_dir)?;
    let mainnet_key = if mainnet {
        // Opt-in only, never with a devnet or the test hooks (a debug route
        // that evicts the local caches).
        for flag in ["devnet-state-dir", "test-hooks"] {
            if a.has(flag) || a.opt(flag).is_some() {
                return Err(format!("--mainnet and --{flag} exclude each other").into());
            }
        }
        if guard.is_none() {
            return Err("--mainnet needs --spend-min-tokens-atto and --spend-min-gas-wei: the balances at which new payments stop (docs/MAINNET.md)".into());
        }
        let key = WalletKey::read(Path::new(&a.req("wallet-key-file")?))?;
        // The wallet the operator approved: a key file swapped since then
        // pays from nothing.
        let approved = a.opt("wallet-address").ok_or(
            "--mainnet needs --wallet-address: the public address of the wallet the key file must hold (docs/MAINNET.md)",
        )?;
        // An address: 0x and 40 hex digits. Anything else (a private key by
        // mistake) is refused without being echoed.
        let hex40 = approved
            .trim()
            .strip_prefix("0x")
            .is_some_and(|h| h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit()));
        if !hex40 {
            return Err("--wallet-address must be a wallet's public address (0x and 40 hex digits); what was given is not one, and is not printed".into());
        }
        let actual = key.address()?;
        if !actual.eq_ignore_ascii_case(approved.trim()) {
            return Err(format!(
                "the key in --wallet-key-file pays from {actual}, not the approved wallet {approved}; nothing was started"
            )
            .into());
        }
        Some(key)
    } else {
        if a.opt("wallet-key-file").is_some() || a.opt("wallet-address").is_some() {
            return Err(
                "--wallet-key-file is for --mainnet only (the devnet pays with its own funded key)"
                    .into(),
            );
        }
        None
    };
    // Before anything connects or writes.
    refuse_lost_database(&state_dir, &a.req("forge-instance")?, mainnet)?;
    // The signing key every archive's manifests and Pointers depend on is
    // never made again under existing archives (a new one would verify
    // none of them, and every recovery card would name it).
    let key_path = state_dir.join("archive-key.hex");
    if state_dir.join("archive.db").exists() && !key_path.exists() {
        return Err(format!(
            "{} is missing, but this archiver already holds archives signed with it: restore it from its backup (a new key would verify none of them), or move archive.db (with its -wal and -shm files) aside and give the instance a new id (docs/OPERATIONS.md: The archiver's signing key is lost)",
            key_path.display()
        )
        .into());
    }
    std::fs::create_dir_all(&state_dir)?;
    let key = ArchiveKey::load_or_create(&key_path)?;
    let forge = HttpForge::new(
        &a.req("forge-origin")?,
        &a.req("forge-instance")?,
        &a.req("service-user")?,
        &read_secret(&a.req("service-token-file")?)?,
    )?
    .with_archive_origin(&a.req("origin")?);
    let mut config = ArchiverConfig::new(state_dir.clone());
    // Where a push over its owner's upload limits says to raise them.
    config.account_page = format!("{}/#/account", a.req("origin")?);
    // Every new archive is sealed (public repositories' too); sealed archives
    // are recoverable with the recovery root (created once, 0600; back it up
    // off this host).
    config.seal_all = true;
    let root = load_or_create_root(&state_dir.join("recovery-root.key"), &state_dir)?;
    tracing::info!("recovery root {}", root.fingerprint());
    config.recovery_root = Some(root);
    // Estimates never below the local devnet's measured prices (on mainnet,
    // prices observed there raise them from the first write on).
    config.price_floor = DEVNET_PRICE_FLOOR;
    if let Some(s) = a.opt("pull-batch-secs") {
        config.pull_batch_secs = s
            .parse::<u64>()
            .ok()
            .filter(|s| *s <= 86_400)
            .ok_or("--pull-batch-secs must be 0..=86400")?;
    }
    let debug_token = if a.has("test-hooks") {
        Some(write_debug_token(&state_dir)?)
    } else {
        None
    };
    // Sign-in with the forge (OAuth2): `{"client_id", "client_secret"}`,
    // registered at the forge with `<origin>/auth/callback` as its only
    // redirect URI (scripts/forge.sh setup does it).
    let oauth = {
        let f = a.req("oauth-client-file")?;
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&f)?)?;
        let field = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .ok_or_else(|| format!("{f}: {k} missing"))
        };
        OAuthClient {
            client_id: field("client_id")?,
            client_secret: field("client_secret")?,
            forge_public_origin: a.req("forge-origin")?,
        }
    };
    let service_config = ServiceConfig {
        oauth,
        operator_token: match a.opt("operator-token-file") {
            Some(f) => {
                let t = read_secret(&f)?;
                if t.len() < 32 {
                    return Err(
                        format!("the operator token in {f} is shorter than 32 characters").into(),
                    );
                }
                Some(t)
            }
            None => None,
        },
        origin: a.req("origin")?,
        hook_secret: {
            // The hooks refuse a shorter one; so does the archiver.
            let s = read_secret(&a.req("hook-secret-file")?)?.into_bytes();
            if s.len() < 32 {
                return Err("the hook secret is shorter than 32 bytes".into());
            }
            s
        },
        test_hooks: a.has("test-hooks"),
        debug_token,
        mainnet,
    };
    // Bound before anything may pay: a port in use stops here.
    let listener = listen(&a.req("port")?).await?;
    // Every local check above passed: only now does the store connect
    // (sending nothing on mainnet: the first payment grants the allowance).
    let store = match (mainnet_key, guard) {
        (Some(wallet_key), Some(guard)) => {
            tracing::warn!(
                "Autonomi MAINNET: paying with real tokens from the operator's wallet {}; no new payment starts at or below {} atto of tokens or {} wei of gas (one in progress can cross them)",
                wallet_key.address()?,
                guard.min_tokens_atto,
                guard.min_gas_wei
            );
            AutonomiStore::connect_mainnet(&wallet_key, Duration::from_secs(300), guard).await?
        }
        (Some(_), None) => return Err("--mainnet needs a spend guard".into()),
        (None, guard) => {
            let devnet_dir = a
                .opt("devnet-state-dir")
                .map_or_else(|| PathBuf::from(".poc/state"), PathBuf::from);
            let manifest = load_manifest(&manifest_path(&devnet_dir))?;
            let store = AutonomiStore::connect(&manifest, Duration::from_secs(90)).await?;
            match guard {
                Some(g) => store.with_spend_guard(g),
                None => store,
            }
        }
    }
    .with_op_deadline(op_deadline);
    let archiver = Archiver::open(config, key, store, forge.clone())?;
    let svc = Service::new(archiver, forge, service_config);
    tokio::spawn(Arc::clone(&svc).supervise_worker());
    println!(
        "ARCHIVER_READY {} key_id={}",
        a.req("origin")?,
        svc_key_id(&svc)
    );
    serve_http1(listener, archiver_router(svc), shutdown_signal()).await?;
    println!("ARCHIVER_STOPPED");
    // Background workers and the Autonomi client hold tasks open: exit explicitly.
    std::process::exit(0);
}

/// The operator's recovery root at `path` (64 hex characters, 0600), created
/// on the first start. Never created again under existing archives: their
/// recovery records are sealed under the old root, which a new one cannot
/// read, so a missing root is an operator's restore.
fn load_or_create_root(path: &Path, state_dir: &Path) -> AnyResult<RecoveryRoot> {
    if path.exists() {
        return Ok(RecoveryRoot::from_hex(&std::fs::read_to_string(path)?)?);
    }
    if state_dir.join("archive.db").exists() {
        return Err(format!(
            "{} is missing, but this archiver already holds archives sealed under it: restore it from its backup (a new root could not read their recovery records)",
            path.display()
        )
        .into());
    }
    let root = RecoveryRoot::generate();
    write_private(path, &root.to_hex())?;
    Ok(root)
}

/// A missing `archive.db` beside recovery cards of this forge instance: the
/// archiver archived before and lost its database. Started anyway, it would
/// number those archives again from v1 and publish them over the recovery
/// Pointers the cards name. Cards of another instance (the documented
/// recovery gives the instance a new id) are kept and readable, and allowed.
fn refuse_lost_database(state_dir: &Path, instance: &str, mainnet: bool) -> AnyResult<()> {
    if state_dir.join("archive.db").exists() {
        return Ok(());
    }
    let Ok(entries) = std::fs::read_dir(state_dir.join("recovery")) else {
        return Ok(());
    };
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let card: Option<RecoveryCard> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        if card.is_none_or(|c| c.forge_instance == instance) {
            let how = if mainnet {
                "recover every repository from mainnet with scripts/mainnet-recover.sh --kit DIR (DIR holding recovery-root.key and these cards in cards/: docs/MAINNET.md), then give the instance a new id"
            } else {
                "follow docs/OPERATIONS.md, \"The archiver's database is lost too\" (recover with scripts/forge.sh restore, then give the instance a new id)"
            };
            return Err(format!(
                "{} is missing, but {} is a recovery card of this instance's archives: starting would publish new archives over their recovery Pointers. Restore archive.db from its backup, or {how}",
                state_dir.join("archive.db").display(),
                path.display()
            )
            .into());
        }
    }
    Ok(())
}

fn svc_key_id(svc: &Arc<Service>) -> String {
    svc.key_id()
}

fn main() {
    // Git hooks first: they run once per push (or ref update) under the
    // forge, write only their own messages (shown to the pusher) and need
    // no logging or multi-threaded runtime.
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if let Some(("hook", rest)) = argv.split_first().map(|(c, r)| (c.as_str(), r)) {
        std::process::exit(forge_server::hook::main(rest));
    }
    // On mainnet the log filter is fixed and the network and payment
    // libraries are silent: their messages can carry a signed transaction.
    // The archiver reports their errors itself, with long hex elided.
    let mainnet = argv.iter().any(|a| a == "--mainnet");
    let filter = if mainnet {
        tracing_subscriber::EnvFilter::new("info,ant=off,saorsa=off,evmlib=off,alloy=off")
    } else {
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            tracing_subscriber::EnvFilter::new("info,ant=warn,saorsa=warn,evmlib=warn")
        })
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    if mainnet && std::env::var_os("RUST_LOG").is_some() {
        tracing::warn!(
            "RUST_LOG is ignored on mainnet: the network and payment libraries do not log there"
        );
    }
    let Some((cmd, rest)) = argv.split_first() else {
        eprintln!("{USAGE}");
        std::process::exit(2);
    };
    let outcome = Args::parse(rest, &["test-hooks", "mainnet"])
        .map_err(Into::into)
        .and_then(|a| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(8 * 1024 * 1024)
                .build()?;
            rt.block_on(async {
                match cmd.as_str() {
                    "archiver" => run_archiver(&a).await,
                    _ => Err(USAGE.into()),
                }
            })
        });
    if let Err(e) = outcome {
        eprintln!("forge-server: {e}");
        std::process::exit(1);
    }
}
