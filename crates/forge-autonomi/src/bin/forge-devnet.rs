//! `forge-devnet start|health --state-dir DIR`
//!
//! `start` runs a real local Autonomi devnet (ant-node 0.24 nodes in this
//! process + Anvil) until SIGTERM/SIGINT, writing `DIR/devnet/manifest.json`
//! and `DIR/devnet/pid`. Nothing is deleted on exit: the manifest and pid file
//! are renamed with a `.stopped-<ts>` suffix and node data stays in
//! `DIR/devnet/runs/`.
//!
//! `health` loads the guarded manifest, connects a funded client and performs
//! one store + fetch round-trip, printing a JSON report.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ant_core::data::LocalDevnet;
use ant_node::devnet::DevnetConfig;
use forge_autonomi::guard::check_manifest_json;
use forge_autonomi::network::{fund_probe_wallet, load_manifest, manifest_path, probe};
use tokio::signal::unix::{signal, SignalKind};

type AnyResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct Args {
    command: String,
    state_dir: PathBuf,
    nodes: usize,
    timeout: Duration,
}

fn parse_args() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let command = it
        .next()
        .ok_or("usage: forge-devnet start|health --state-dir DIR [--nodes N] [--timeout-secs S]")?;
    let mut state_dir = PathBuf::from(".poc/state");
    let mut nodes = 25usize;
    let mut timeout = Duration::from_secs(60);
    while let Some(flag) = it.next() {
        let value = it.next().ok_or(format!("missing value for {flag}"))?;
        match flag.as_str() {
            "--state-dir" => state_dir = PathBuf::from(value),
            "--nodes" => nodes = value.parse().map_err(|e| format!("--nodes: {e}"))?,
            "--timeout-secs" => {
                timeout =
                    Duration::from_secs(value.parse().map_err(|e| format!("--timeout-secs: {e}"))?);
            }
            other => return Err(format!("unknown flag {other}")),
        }
    }
    Ok(Args {
        command,
        state_dir,
        nodes,
        timeout,
    })
}

fn stamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

fn retire(path: &Path) {
    if path.exists() {
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".stopped-{}", stamp()));
        let _ = std::fs::rename(path, PathBuf::from(name));
    }
}

fn write_private(path: &Path, contents: &str) -> std::io::Result<()> {
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(contents.as_bytes())
}

async fn start(args: &Args) -> AnyResult<()> {
    let devnet_dir = args.state_dir.join("devnet");
    let runs = devnet_dir.join("runs");
    std::fs::create_dir_all(&runs)?;
    let runs = runs.canonicalize()?;
    let manifest_file = manifest_path(&args.state_dir);
    let pid_file = devnet_dir.join("pid");
    if manifest_file.exists() {
        return Err(format!(
            "{} exists: a devnet is running or was killed uncleanly; run scripts/testnet-stop.sh",
            manifest_file.display()
        )
        .into());
    }
    let config = DevnetConfig {
        node_count: args.nodes,
        bootstrap_count: 3.min(args.nodes),
        data_dir: runs,
        cleanup_data_dir: false,
        ..DevnetConfig::default()
    };
    let mut devnet = LocalDevnet::start(config).await?;
    let json = serde_json::to_string_pretty(devnet.manifest())?;
    // Guard what we are about to hand to every client.
    check_manifest_json(&json)?;
    write_private(&pid_file, &format!("{}\n", std::process::id()))?;
    write_private(&manifest_file, &json)?;
    // The health probe's own wallet, funded before anything else uses the
    // devnet (it never pays with the archiver's).
    let local = load_manifest(&manifest_file)?;
    fund_probe_wallet(&local, Duration::from_secs(60)).await?;
    println!(
        "FORGE_DEVNET_READY nodes={} bootstrap={:?} manifest={}",
        devnet.manifest().node_count,
        devnet.bootstrap_addrs(),
        manifest_file.display()
    );

    let mut term = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = term.recv() => {},
    }
    println!("FORGE_DEVNET_STOPPING");
    retire(&manifest_file);
    let outcome = devnet.shutdown().await;
    retire(&pid_file);
    outcome?;
    println!("FORGE_DEVNET_STOPPED");
    Ok(())
}

async fn health(args: &Args) -> AnyResult<()> {
    let manifest = load_manifest(&manifest_path(&args.state_dir))?;
    let report = probe(&manifest, args.timeout).await?;
    println!("{}", serde_json::to_string(&report)?);
    if report.ok {
        Ok(())
    } else {
        Err("probe bytes differ".into())
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    let outcome = parse_args().map_err(Into::into).and_then(|args| {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_stack_size(8 * 1024 * 1024)
            .build()?;
        rt.block_on(async {
            match args.command.as_str() {
                "start" => start(&args).await,
                "health" => health(&args).await,
                other => Err(format!("unknown command {other}").into()),
            }
        })
    });
    if let Err(e) = outcome {
        eprintln!("forge-devnet: {e}");
        std::process::exit(1);
    }
}
