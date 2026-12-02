//! `forge-cli recover|download|quote|wallet|fixture|inventory|restore-local`.
//!
//! - `recover --card F --dest DIR [--min-version N] [--version N] [--devnet-state-dir DIR | --mainnet] [--timeout-secs S]`:
//!   read-only DB-loss recovery from the recovery card, from the local devnet
//!   or (`--mainnet`) Autonomi mainnet. Reading pays nothing.
//! - `download --address HEX --out F [--devnet-state-dir DIR | --mainnet]`: a
//!   public file (such as a repository's public zip) by its address, from the
//!   local devnet or mainnet, written to F; prints its size and SHA-256.
//!   Reading pays nothing.
//! - `quote --file F (--devnet-state-dir DIR | --mainnet)`: what storing the
//!   file would cost, from live quotes. Nothing is paid.
//! - `wallet (--devnet-state-dir DIR | --mainnet --wallet-key-file F)`: the
//!   paying wallet's address and balances. Nothing is sent.
//! - `fixture --out DIR --stage 1|secret`: build a deterministic fixture repo.
//! - `inventory --repo DIR`: refs, HEAD and object inventories as JSON.
//! - `restore-local --envelope F --trusted-key HEX --archive-id HEX --segments-dir DIR --dest DIR`:
//!   verify a manifest envelope and restore from `<segments-dir>/<sha256>.bundle`
//!   files (e.g. bytes a browser received over WebRTC).
#![recursion_limit = "512"]

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use forge_archive::fixtures::{build_demo, build_secret, DemoStage};
use forge_archive::git::Git;
use forge_archive::inventory::{all_objects, history_objects, reachable_objects};
use forge_archive::mirror::RETAINED_REFS;
use forge_archive::restore::restore_into;
use forge_archiver::forge_api::valid_uuid;
use forge_archiver::recovery::{recover_sealed_picked, recover_version, RecoveryCard};
use forge_autonomi::guard::parse_local_peers;
use forge_autonomi::network::{
    connect_local_read_only, connect_mainnet_read_only, estimate_upload, funded_wallet,
    load_manifest, manifest_path, wallet_report, WalletKey,
};
use forge_autonomi::store::AutonomiStore;
use forge_core::digest::Digest;
use forge_core::envelope::open_manifest;
use forge_core::keys::ArchivePublicKey;
use forge_core::private::RecoveryRoot;
use forge_core::store::ImmutableStore;
use forge_server::args::Args;
use serde_json::json;

type AnyResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const USAGE: &str = "usage:
  forge-cli recover --card FILE --dest DIR [--recovery-key FILE] [--artifacts-dir DIR [--artifacts-only] [--artifacts-uuids U1,U2,...]] [--min-version N] [--version N] [--devnet-state-dir DIR | --mainnet] [--timeout-secs S]
                    (a sealed archive's card needs --recovery-key, the operator's recovery root;
                     --artifacts-dir writes its release attachments there, by UUID, with index.json;
                     --artifacts-uuids only those (empty: index.json alone))
  forge-cli download --address HEX --out FILE [--devnet-state-dir DIR | --mainnet] [--timeout-secs S]
                     (a public file by its address, such as a public zip; nothing is paid)
  forge-cli quote --file FILE (--devnet-state-dir DIR | --mainnet) [--timeout-secs S]
                  (live quotes: what storing FILE would cost; nothing is paid)
  forge-cli wallet (--devnet-state-dir DIR | --mainnet --wallet-key-file FILE) [--timeout-secs S]
                   (the paying wallet's address and balances; nothing is sent)
  forge-cli fixture --out DIR --stage 1|secret
  forge-cli inventory --repo DIR
  forge-cli restore-local --envelope FILE --trusted-key HEX --archive-id HEX --segments-dir DIR --dest DIR";

/// `--mainnet` or `--devnet-state-dir`, not both.
fn network_choice(a: &Args) -> AnyResult<bool> {
    let mainnet = a.has("mainnet");
    if mainnet && a.opt("devnet-state-dir").is_some() {
        return Err("--mainnet and --devnet-state-dir exclude each other".into());
    }
    Ok(mainnet)
}

/// `--timeout-secs`, or `default`.
fn timeout(a: &Args, default: u64) -> AnyResult<Duration> {
    let secs = a
        .opt("timeout-secs")
        .map(|t| t.parse::<u64>())
        .transpose()?
        .unwrap_or(default);
    Ok(Duration::from_secs(secs))
}

/// The devnet state directory (`--devnet-state-dir`, default `.poc/state`).
fn devnet_dir(a: &Args) -> PathBuf {
    a.opt("devnet-state-dir")
        .map_or_else(|| PathBuf::from(".poc/state"), PathBuf::from)
}

async fn recover(a: &Args) -> AnyResult<()> {
    let card: RecoveryCard = serde_json::from_str(&std::fs::read_to_string(a.req("card")?)?)?;
    // Reading only: a read-only store has no wallet and refuses every write.
    let store = if network_choice(a)? {
        // A mainnet read gathers from far peers: a longer default.
        AutonomiStore::connect_mainnet_read_only(timeout(a, 600)?).await?
    } else {
        let peers = parse_local_peers(&std::fs::read_to_string(manifest_path(&devnet_dir(a)))?)?;
        AutonomiStore::connect_read_only(&peers, timeout(a, 60)?).await?
    };
    let min = a.opt("min-version").map(|v| v.parse::<u64>()).transpose()?;
    let at = a.opt("version").map(|v| v.parse::<u64>()).transpose()?;
    let dest = PathBuf::from(a.req("dest")?);
    let report = if card.sealed {
        let key_file = a.opt("recovery-key").ok_or(
            "this archive is sealed: give the operator's recovery root with --recovery-key FILE",
        )?;
        if at.is_some() {
            return Err(
                "--version is not supported for sealed archives (the head is restored)".into(),
            );
        }
        let root = RecoveryRoot::from_hex(&std::fs::read_to_string(key_file)?)?;
        let artifacts = a.opt("artifacts-dir").map(PathBuf::from);
        // --artifacts-only: the release attachments, not the repository.
        let repo = (!a.has("artifacts-only")).then_some(dest.as_path());
        if repo.is_none() && artifacts.is_none() {
            return Err("--artifacts-only needs --artifacts-dir".into());
        }
        let only = match a.opt("artifacts-uuids") {
            None => None,
            Some(list) => {
                let set: HashSet<String> = list
                    .split(',')
                    .filter(|u| !u.is_empty())
                    .map(str::to_string)
                    .collect();
                if let Some(bad) = set.iter().find(|u| !valid_uuid(u)) {
                    return Err(
                        format!("--artifacts-uuids: {bad:?} is not an attachment UUID").into(),
                    );
                }
                Some(set)
            }
        };
        recover_sealed_picked(
            &store,
            &card,
            &root,
            repo,
            min,
            artifacts.as_deref(),
            only.as_ref(),
        )
        .await?
    } else {
        recover_version(&store, &card, &dest, min, at).await?
    };
    let counters = store.counters().snapshot();
    println!("{}", json!({ "report": report, "store": counters }));
    Ok(())
}

/// `download`: a public file by its address, written to `--out` (refused if
/// it exists); nothing is paid.
async fn download(a: &Args) -> AnyResult<()> {
    let address = Digest::parse(&a.req("address")?)?;
    let out = PathBuf::from(a.req("out")?);
    if out.exists() {
        return Err(format!("{} exists: give a new file with --out", out.display()).into());
    }
    let store = if network_choice(a)? {
        AutonomiStore::connect_mainnet_read_only(timeout(a, 600)?).await?
    } else {
        let peers = parse_local_peers(&std::fs::read_to_string(manifest_path(&devnet_dir(a)))?)?;
        AutonomiStore::connect_read_only(&peers, timeout(a, 60)?).await?
    };
    let bytes = store.get_public(address).await?;
    let sha256 = Digest::of(&bytes).to_hex();
    let mut file = OpenOptions::new().write(true).create_new(true).open(&out)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    println!(
        "{}",
        json!({ "address": address.to_hex(), "out": out.display().to_string(),
                "bytes": bytes.len(), "sha256": sha256 })
    );
    Ok(())
}

/// `quote`: live quotes for storing `--file`; nothing is paid.
async fn quote(a: &Args) -> AnyResult<()> {
    let file = PathBuf::from(a.req("file")?);
    let deadline = timeout(a, 900)?;
    let estimate = if network_choice(a)? {
        let client = connect_mainnet_read_only(deadline).await?;
        estimate_upload(&client, &file, deadline).await?
    } else {
        let manifest = load_manifest(&manifest_path(&devnet_dir(a)))?;
        let client = connect_local_read_only(&manifest.peers(), deadline).await?;
        estimate_upload(&client, &file, deadline).await?
    };
    println!("{}", serde_json::to_string(&estimate)?);
    Ok(())
}

/// `wallet`: the paying wallet's address and balances; nothing is sent.
async fn wallet(a: &Args) -> AnyResult<()> {
    let deadline = timeout(a, 120)?;
    let wallet = if network_choice(a)? {
        WalletKey::read(Path::new(&a.req("wallet-key-file")?))?.wallet()?
    } else {
        if a.opt("wallet-key-file").is_some() {
            return Err("--wallet-key-file is for --mainnet only".into());
        }
        funded_wallet(&load_manifest(&manifest_path(&devnet_dir(a)))?)?
    };
    let report = wallet_report(&wallet, deadline).await?;
    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}

fn fixture(a: &Args) -> AnyResult<()> {
    let out = PathBuf::from(a.req("out")?);
    match a.req("stage")?.as_str() {
        "1" => build_demo(&out, DemoStage::One)?,
        "secret" => build_secret(&out)?,
        other => return Err(format!("unknown stage {other}").into()),
    }
    println!("{}", json!({ "fixture": out.display().to_string() }));
    Ok(())
}

fn digest_lines<'a>(items: impl Iterator<Item = &'a String>) -> String {
    let joined: Vec<&str> = items.map(String::as_str).collect();
    Digest::of(joined.join("\n").as_bytes()).to_hex()
}

/// Hash-only description of a repository: its refs (branches and tags), the
/// history the forge retained (`refs/retained/*`), and three object sets:
/// reachable from the refs (what a clone sees), the complete history (refs and
/// retained), and everything stored. Equal sets mean equal commit graphs:
/// commits are content-addressed and name their parents.
fn inventory(a: &Args) -> AnyResult<()> {
    let repo = PathBuf::from(a.req("repo")?);
    let git = Git::new(&repo);
    let all_refs: Vec<(String, String)> = git.refs()?;
    let (retained_refs, refs): (Vec<_>, Vec<_>) = all_refs
        .into_iter()
        .partition(|(name, _)| name.starts_with(RETAINED_REFS));
    let mut retained: Vec<String> = retained_refs.into_iter().map(|(_, oid)| oid).collect();
    retained.sort();
    retained.dedup();
    let reach = reachable_objects(&git)?;
    let history = history_objects(&git)?;
    let all = all_objects(&git)?;
    println!(
        "{}",
        json!({
            "refs": refs, "head": git.head_symref()?, "retained": retained,
            "reachable_count": reach.len(), "reachable_sha256": digest_lines(reach.iter()),
            "history_count": history.len(), "history_sha256": digest_lines(history.iter()),
            "all_count": all.len(), "all_sha256": digest_lines(all.iter()),
            "reachable": reach, "history": history, "all": all,
        })
    );
    Ok(())
}

fn restore_local(a: &Args) -> AnyResult<()> {
    let envelope = std::fs::read(a.req("envelope")?)?;
    let trusted = ArchivePublicKey::from_hex(&a.req("trusted-key")?)?;
    let aid = Digest::parse(&a.req("archive-id")?)?;
    let opened = open_manifest(&envelope, &trusted, &aid)?;
    let dir = PathBuf::from(a.req("segments-dir")?);
    let report = restore_into(
        &PathBuf::from(a.req("dest")?),
        &opened.manifest,
        &mut |_, desc| {
            std::fs::read(dir.join(format!("{}.bundle", desc.sha256))).map_err(|e| e.to_string())
        },
    )?;
    println!(
        "{}",
        json!({ "version": opened.manifest.version, "refs": report.refs, "segments": report.segments,
                "reachable_objects": report.reachable_objects, "retained_refs": report.retained_refs,
                "total_objects": report.total_objects })
    );
    Ok(())
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, rest)) = argv.split_first() else {
        eprintln!("{USAGE}");
        std::process::exit(2);
    };
    let outcome = Args::parse(rest, &["artifacts-only", "mainnet"])
        .map_err(Into::into)
        .and_then(|a| match cmd.as_str() {
            "recover" => tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(8 * 1024 * 1024)
                .build()
                .map_err(Into::into)
                .and_then(|rt| rt.block_on(recover(&a))),
            "download" => tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(8 * 1024 * 1024)
                .build()
                .map_err(Into::into)
                .and_then(|rt| rt.block_on(download(&a))),
            "quote" => tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(8 * 1024 * 1024)
                .build()
                .map_err(Into::into)
                .and_then(|rt| rt.block_on(quote(&a))),
            "wallet" => tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(Into::into)
                .and_then(|rt| rt.block_on(wallet(&a))),
            "fixture" => fixture(&a),
            "inventory" => inventory(&a),
            "restore-local" => restore_local(&a),
            _ => Err(USAGE.into()),
        });
    if let Err(e) = outcome {
        eprintln!("forge-cli: {e}");
        std::process::exit(1);
    }
}
