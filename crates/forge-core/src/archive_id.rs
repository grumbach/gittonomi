//! Stable archive identity: forge instance + forge repository id, never the name.

use crate::digest::Digest;

/// Domain prefix for archive ids.
pub const DOMAIN_ARCHIVE_ID: &[u8] = b"autonomi-forge/archive-id/v1\0";

/// `sha256(domain || instance || 0x00 || repo_id_be)`.
#[must_use]
pub fn archive_id(forge_instance: &str, forge_repo_id: u64) -> Digest {
    Digest::of_parts(&[
        DOMAIN_ARCHIVE_ID,
        forge_instance.as_bytes(),
        b"\0",
        &forge_repo_id.to_be_bytes(),
    ])
}
