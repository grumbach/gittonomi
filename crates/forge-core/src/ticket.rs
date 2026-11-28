//! Short-lived, archiver-signed transfer tickets for peer exchange.

use serde::{Deserialize, Serialize};

use crate::digest::Digest;
use crate::envelope::{
    canonical, open_payload, parse_canonical, seal_payload, EnvelopeError, DOMAIN_TICKET,
};
use crate::keys::{ArchiveKey, ArchivePublicKey};

/// Longest ticket lifetime (also the maximum revocation delay).
pub const MAX_TTL_SECS: u64 = 120;
/// Allowed clock skew for `iat`.
pub const CLOCK_SKEW_SECS: u64 = 5;

/// What the holder may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Request pieces.
    Fetch,
    /// Serve pieces.
    Seed,
}

/// Ticket body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TicketClaims {
    /// Archive the ticket is for.
    pub archive_id: Digest,
    /// Segments covered.
    pub segments: Vec<Digest>,
    /// Holder's per-connection Ed25519 public key (64 hex).
    pub holder_pub: String,
    /// Archiver session the ticket was issued to.
    pub session: String,
    /// Fetch or seed.
    pub role: Role,
    /// Issued at (unix seconds).
    pub iat: u64,
    /// Expires at (unix seconds).
    pub exp: u64,
}

/// Why a ticket was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TicketError {
    /// Lifetime over [`MAX_TTL_SECS`] or non-positive.
    #[error("ticket lifetime too long")]
    TtlTooLong,
    /// Malformed ticket.
    #[error("malformed ticket: {0}")]
    Malformed(String),
    /// Signature or signer wrong.
    #[error("bad ticket signature")]
    BadSignature,
    /// Past `exp`.
    #[error("ticket expired")]
    Expired,
    /// `iat` in the future.
    #[error("ticket not yet valid")]
    NotYetValid,
    /// For another archive.
    #[error("ticket for another archive")]
    WrongArchive,
    /// Segment not listed.
    #[error("segment not covered by ticket")]
    SegmentNotCovered,
}

fn validate(claims: &TicketClaims) -> Result<(), TicketError> {
    if claims.exp <= claims.iat || claims.exp - claims.iat > MAX_TTL_SECS {
        return Err(TicketError::TtlTooLong);
    }
    let hex_ok =
        claims.holder_pub.len() == 64 && claims.holder_pub.bytes().all(|b| b.is_ascii_hexdigit());
    if !hex_ok {
        return Err(TicketError::Malformed("holder_pub".to_string()));
    }
    if claims.segments.is_empty() || claims.segments.len() > 256 || claims.session.len() > 128 {
        return Err(TicketError::Malformed("segments/session".to_string()));
    }
    Ok(())
}

/// Sign a ticket.
///
/// # Errors
/// [`TicketError::TtlTooLong`] or [`TicketError::Malformed`].
pub fn issue_ticket(key: &ArchiveKey, claims: &TicketClaims) -> Result<Vec<u8>, TicketError> {
    validate(claims)?;
    let payload = canonical(claims).map_err(TicketError::Malformed)?;
    seal_payload(key, DOMAIN_TICKET, &payload).map_err(TicketError::Malformed)
}

/// Verify a ticket for `archive` + `segment` at time `now`.
///
/// # Errors
/// Any [`TicketError`].
pub fn verify_ticket(
    bytes: &[u8],
    trusted: &ArchivePublicKey,
    now: u64,
    archive: &Digest,
    segment: &Digest,
) -> Result<TicketClaims, TicketError> {
    let payload = open_payload(bytes, trusted, DOMAIN_TICKET).map_err(|e| match e {
        EnvelopeError::BadSignature | EnvelopeError::UnknownKey | EnvelopeError::UnsupportedAlg => {
            TicketError::BadSignature
        }
        other => TicketError::Malformed(other.to_string()),
    })?;
    let claims: TicketClaims = parse_canonical(&payload).map_err(TicketError::Malformed)?;
    validate(&claims)?;
    if now > claims.exp {
        return Err(TicketError::Expired);
    }
    if claims.iat > now.saturating_add(CLOCK_SKEW_SECS) {
        return Err(TicketError::NotYetValid);
    }
    if claims.archive_id != *archive {
        return Err(TicketError::WrongArchive);
    }
    if !claims.segments.contains(segment) {
        return Err(TicketError::SegmentNotCovered);
    }
    Ok(claims)
}
