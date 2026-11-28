//! Access to Autonomi.
//!
//! Paying devnet connections ([`network`], [`store`]) go through
//! [`network::load_manifest`], which runs [`guard::parse_local_manifest`] and
//! refuses any devnet manifest whose bootstrap peers are not loopback or whose
//! EVM RPC is not on localhost: that path never reaches mainnet or a public
//! EVM network. Read-only devnet connections take their peers from
//! [`guard::parse_local_peers`], which refuses non-loopback peers too.
//!
//! Mainnet is paid for only through [`store::AutonomiStore::connect_mainnet`],
//! with the operator's own wallet behind the spend guard. Reading mainnet
//! needs no wallet: [`store::AutonomiStore::connect_mainnet_read_only`] and
//! [`network::connect_mainnet_read_only`] (recovery, quotes) can pay nothing.

pub mod guard;
pub mod network;
pub mod store;
