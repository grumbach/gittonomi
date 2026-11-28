//! Refuse anything that is not a local devnet.
//!
//! The guard runs on the raw manifest JSON before any client is built, so a
//! manifest pointing at public peers or a public EVM RPC never reaches
//! `ant-core`, whose own fallbacks include bundled mainnet seeds.

use std::net::{IpAddr, SocketAddr};

use ant_core::data::{DevnetManifest, MultiAddr};
use url::{Host, Url};

/// Why a devnet manifest was refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum GuardError {
    /// The manifest JSON did not parse.
    #[error("devnet manifest does not parse: {0}")]
    Parse(String),
    /// No bootstrap peers at all.
    #[error("devnet manifest lists no bootstrap peers")]
    NoPeers,
    /// A bootstrap peer is not on a loopback address.
    #[error("refusing non-loopback bootstrap peer {0} (local devnet only)")]
    NonLoopbackPeer(String),
    /// No EVM block, so payments would default to a public chain.
    #[error("devnet manifest has no local EVM block")]
    MissingEvm,
    /// The EVM RPC is not on localhost.
    #[error("refusing non-local EVM RPC {0} (local devnet only)")]
    NonLocalRpc(String),
}

/// A devnet manifest that passed the local-only guard. It can only be built by
/// [`parse_local_manifest`], so holding one proves the check ran.
#[derive(Debug, Clone)]
pub struct LocalManifest(DevnetManifest);

impl LocalManifest {
    /// The checked manifest (read-only).
    #[must_use]
    pub fn get(&self) -> &DevnetManifest {
        &self.0
    }
}

/// Loopback bootstrap peers only (read-only access needs no wallet or EVM RPC).
#[derive(Debug, Clone)]
pub struct LocalPeers(Vec<SocketAddr>);

impl LocalPeers {
    /// The checked peers.
    #[must_use]
    pub fn addrs(&self) -> &[SocketAddr] {
        &self.0
    }
}

impl LocalManifest {
    /// The manifest's (already checked) peers.
    #[must_use]
    pub fn peers(&self) -> LocalPeers {
        LocalPeers(
            self.0
                .bootstrap
                .iter()
                .filter_map(MultiAddr::socket_addr)
                .collect(),
        )
    }
}

/// Parse a devnet manifest for read-only use: peers must be loopback, the EVM
/// block may be absent.
///
/// # Errors
/// [`GuardError::Parse`], [`GuardError::NoPeers`], [`GuardError::NonLoopbackPeer`].
pub fn parse_local_peers(json: &str) -> Result<LocalPeers, GuardError> {
    let manifest: DevnetManifest =
        serde_json::from_str(json).map_err(|e| GuardError::Parse(e.to_string()))?;
    if manifest.bootstrap.is_empty() {
        return Err(GuardError::NoPeers);
    }
    let mut out = Vec::new();
    for addr in &manifest.bootstrap {
        match addr.socket_addr() {
            Some(sa) if sa.ip().is_loopback() => out.push(sa),
            _ => return Err(GuardError::NonLoopbackPeer(addr.to_string())),
        }
    }
    Ok(LocalPeers(out))
}

/// Parse and check a devnet manifest; returns it only if it is local-only.
///
/// # Errors
/// Any [`GuardError`].
pub fn parse_local_manifest(json: &str) -> Result<LocalManifest, GuardError> {
    let manifest: DevnetManifest =
        serde_json::from_str(json).map_err(|e| GuardError::Parse(e.to_string()))?;
    if manifest.bootstrap.is_empty() {
        return Err(GuardError::NoPeers);
    }
    for addr in &manifest.bootstrap {
        let loopback = addr.socket_addr().is_some_and(|sa| sa.ip().is_loopback());
        if !loopback {
            return Err(GuardError::NonLoopbackPeer(addr.to_string()));
        }
    }
    let evm = manifest.evm.as_ref().ok_or(GuardError::MissingEvm)?;
    if !is_local_url(&evm.rpc_url) {
        return Err(GuardError::NonLocalRpc(evm.rpc_url.clone()));
    }
    Ok(LocalManifest(manifest))
}

/// Check a devnet manifest without keeping it.
///
/// # Errors
/// Any [`GuardError`].
pub fn check_manifest_json(json: &str) -> Result<(), GuardError> {
    parse_local_manifest(json).map(|_| ())
}

fn is_local_url(raw: &str) -> bool {
    match Url::parse(raw).ok().as_ref().and_then(Url::host) {
        Some(Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(bootstrap: &[&str], rpc: Option<&str>) -> String {
        let evm = rpc.map(|url| {
            serde_json::json!({
                "rpc_url": url,
                // Anvil's public test account 0 (a well-known, local-only key).
                "wallet_private_key": "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
                "payment_token_address": "0x5FbDB2315678afecb367f032d93F642f64180aa3",
                "payment_vault_address": "0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512"
            })
        });
        serde_json::json!({
            "base_port": 30000,
            "node_count": 10,
            "bootstrap": bootstrap,
            "data_dir": "/tmp/x",
            "created_at": "0",
            "evm": evm
        })
        .to_string()
    }

    #[test]
    fn accepts_loopback_devnet_with_local_rpc() {
        let json = manifest(
            &["/ip4/127.0.0.1/udp/30000/quic"],
            Some("http://127.0.0.1:8545/"),
        );
        assert_eq!(check_manifest_json(&json), Ok(()));
    }

    #[test]
    fn accepts_localhost_rpc_name() {
        let json = manifest(
            &["/ip4/127.0.0.1/udp/30000/quic"],
            Some("http://localhost:8545/"),
        );
        assert_eq!(check_manifest_json(&json), Ok(()));
    }

    #[test]
    fn rejects_public_bootstrap_peer() {
        let json = manifest(
            &[
                "/ip4/127.0.0.1/udp/30000/quic",
                "/ip4/203.0.113.7/udp/12000/quic",
            ],
            Some("http://127.0.0.1:8545/"),
        );
        assert!(matches!(
            check_manifest_json(&json),
            Err(GuardError::NonLoopbackPeer(_))
        ));
    }

    #[test]
    fn rejects_lan_bootstrap_peer() {
        let json = manifest(
            &["/ip4/192.168.1.20/udp/30000/quic"],
            Some("http://127.0.0.1:8545/"),
        );
        assert!(matches!(
            check_manifest_json(&json),
            Err(GuardError::NonLoopbackPeer(_))
        ));
    }

    #[test]
    fn rejects_public_rpc() {
        let json = manifest(
            &["/ip4/127.0.0.1/udp/30000/quic"],
            Some("https://arb1.arbitrum.io/rpc"),
        );
        assert!(matches!(
            check_manifest_json(&json),
            Err(GuardError::NonLocalRpc(_))
        ));
    }

    #[test]
    fn rejects_missing_evm_block() {
        let json = manifest(&["/ip4/127.0.0.1/udp/30000/quic"], None);
        assert_eq!(check_manifest_json(&json), Err(GuardError::MissingEvm));
    }

    #[test]
    fn rejects_empty_bootstrap() {
        let json = manifest(&[], Some("http://127.0.0.1:8545/"));
        assert_eq!(check_manifest_json(&json), Err(GuardError::NoPeers));
    }

    #[test]
    fn read_only_peers_need_no_evm_but_still_loopback() {
        let json = manifest(&["/ip4/127.0.0.1/udp/30000/quic"], None);
        assert_eq!(
            parse_local_peers(&json).map(|p| p.addrs().len()).ok(),
            Some(1)
        );
        let json = manifest(&["/ip4/203.0.113.7/udp/12000/quic"], None);
        assert!(matches!(
            parse_local_peers(&json),
            Err(GuardError::NonLoopbackPeer(_))
        ));
    }

    #[test]
    fn rejects_garbage() {
        assert!(matches!(
            check_manifest_json("{not json"),
            Err(GuardError::Parse(_))
        ));
    }
}
