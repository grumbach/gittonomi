//! Signed envelopes: exact payload bytes + domain-separated Ed25519 signature.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::digest::Digest;
use crate::keys::{ArchiveKey, ArchivePublicKey};
use crate::manifest::Manifest;

/// Signature domain for manifests.
pub const DOMAIN_MANIFEST: &[u8] = b"autonomi-forge/manifest/v1\0";
/// Signature domain for transfer tickets.
pub const DOMAIN_TICKET: &[u8] = b"autonomi-forge/ticket/v1\0";
/// Largest envelope accepted.
pub const MAX_ENVELOPE_BYTES: usize = 6 * 1024 * 1024;
/// Largest payload accepted.
pub const MAX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    payload_b64: String,
    alg: String,
    key_id: String,
    sig_b64: String,
}

/// Why an envelope was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvelopeError {
    /// Over the size cap.
    #[error("envelope too large")]
    TooLarge,
    /// Not a well-formed envelope or payload.
    #[error("malformed: {0}")]
    Malformed(String),
    /// Algorithm other than ed25519.
    #[error("unsupported signature algorithm")]
    UnsupportedAlg,
    /// Signed by a key other than the trusted one.
    #[error("unknown signing key")]
    UnknownKey,
    /// Signature does not verify.
    #[error("bad signature")]
    BadSignature,
    /// Manifest is for a different archive.
    #[error("manifest is for another archive")]
    WrongArchive,
}

/// A verified manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opened {
    /// Parsed, validated manifest.
    pub manifest: Manifest,
    /// Exact signed payload bytes.
    pub payload: Vec<u8>,
    /// SHA-256 of the payload (the chain link / freshness hash).
    pub payload_sha256: Digest,
    /// Key id that signed it.
    pub key_id: String,
}

/// Standard base64 encode.
#[must_use]
pub fn b64_encode(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// Standard base64 decode.
///
/// # Errors
/// Malformed base64.
pub fn b64_decode(text: &str) -> Result<Vec<u8>, String> {
    STANDARD.decode(text).map_err(|e| e.to_string())
}

/// Canonical bytes of a value (serde field order, no whitespace).
///
/// # Errors
/// Serialization failure as text.
pub fn canonical<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    serde_json::to_vec(value).map_err(|e| e.to_string())
}

/// Parse `payload` and require it to equal its canonical re-serialization.
///
/// # Errors
/// Parse errors (unknown fields, duplicate keys, bad values) or non-canonical bytes.
pub fn parse_canonical<T: DeserializeOwned + Serialize>(payload: &[u8]) -> Result<T, String> {
    let value: T = serde_json::from_slice(payload).map_err(|e| e.to_string())?;
    if canonical(&value)? == payload {
        Ok(value)
    } else {
        Err("payload is not in canonical form".to_string())
    }
}

/// Sign `payload` under `domain` and wrap it in an envelope.
///
/// # Errors
/// Serialization failure.
pub fn seal_payload(key: &ArchiveKey, domain: &[u8], payload: &[u8]) -> Result<Vec<u8>, String> {
    let env = Envelope {
        payload_b64: b64_encode(payload),
        alg: "ed25519".to_string(),
        key_id: key.key_id(),
        sig_b64: b64_encode(&key.sign_domain(domain, payload)),
    };
    canonical(&env)
}

/// Verify an envelope under `domain` and return the exact payload bytes.
///
/// # Errors
/// Any [`EnvelopeError`] except `WrongArchive`.
pub fn open_payload(
    bytes: &[u8],
    trusted: &ArchivePublicKey,
    domain: &[u8],
) -> Result<Vec<u8>, EnvelopeError> {
    if bytes.len() > MAX_ENVELOPE_BYTES {
        return Err(EnvelopeError::TooLarge);
    }
    let env: Envelope =
        serde_json::from_slice(bytes).map_err(|e| EnvelopeError::Malformed(e.to_string()))?;
    if env.alg != "ed25519" {
        return Err(EnvelopeError::UnsupportedAlg);
    }
    if env.key_id != trusted.key_id() {
        return Err(EnvelopeError::UnknownKey);
    }
    let payload = b64_decode(&env.payload_b64).map_err(EnvelopeError::Malformed)?;
    if payload.len() > MAX_PAYLOAD_BYTES {
        return Err(EnvelopeError::TooLarge);
    }
    let sig = b64_decode(&env.sig_b64).map_err(EnvelopeError::Malformed)?;
    if !trusted.verify_domain(domain, &payload, &sig) {
        return Err(EnvelopeError::BadSignature);
    }
    Ok(payload)
}

/// Validate and sign a manifest.
///
/// # Errors
/// Invalid manifest or serialization failure, as [`EnvelopeError::Malformed`].
pub fn seal_manifest(key: &ArchiveKey, manifest: &Manifest) -> Result<Vec<u8>, EnvelopeError> {
    manifest
        .validate()
        .map_err(|e| EnvelopeError::Malformed(e.to_string()))?;
    let payload = canonical(manifest).map_err(EnvelopeError::Malformed)?;
    if payload.len() > MAX_PAYLOAD_BYTES {
        return Err(EnvelopeError::TooLarge);
    }
    seal_payload(key, DOMAIN_MANIFEST, &payload).map_err(EnvelopeError::Malformed)
}

/// Verify, strictly parse and validate a manifest envelope for `expected_archive`.
///
/// # Errors
/// Any [`EnvelopeError`].
pub fn open_manifest(
    bytes: &[u8],
    trusted: &ArchivePublicKey,
    expected_archive: &Digest,
) -> Result<Opened, EnvelopeError> {
    let payload = open_payload(bytes, trusted, DOMAIN_MANIFEST)?;
    let manifest: Manifest = parse_canonical(&payload).map_err(EnvelopeError::Malformed)?;
    manifest
        .validate()
        .map_err(|e| EnvelopeError::Malformed(e.to_string()))?;
    if manifest.archive_id != *expected_archive {
        return Err(EnvelopeError::WrongArchive);
    }
    Ok(Opened {
        payload_sha256: Digest::of(&payload),
        payload,
        manifest,
        key_id: trusted.key_id(),
    })
}
