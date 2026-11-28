//! Mandatory encryption of private segments before they reach Autonomi.
//!
//! Stored format: `"AFP1" || nonce(24) || ciphertext || tag(16)` using
//! XChaCha20-Poly1305 with a random per-archive key and a random nonce per
//! segment. Associated data binds the blob to `archive_id || segment_sha256`, so
//! a stored blob cannot be replayed into another archive or segment slot.
//! Random nonces defeat Autonomi's convergent self-encryption dedup, so private
//! content never shares chunks with identical public content.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::RngCore;

use crate::digest::Digest;

/// Magic prefix of stored private blobs.
pub const STORED_MAGIC: [u8; 4] = *b"AFP1";
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;

/// Per-archive symmetric key (kept only in `archive.db`).
#[derive(Clone)]
pub struct PrivateKey([u8; 32]);

impl std::fmt::Debug for PrivateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PrivateKey(..)")
    }
}

impl PrivateKey {
    /// Key from raw bytes.
    #[must_use]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Fresh random key.
    #[must_use]
    pub fn generate() -> Self {
        let mut k = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut k);
        Self(k)
    }

    /// Raw bytes (for persisting in the DB).
    #[must_use]
    pub fn to_bytes(&self) -> [u8; 32] {
        self.0
    }
}

/// A blob produced by [`seal_private`]. It cannot be built from arbitrary bytes, so
/// a private upload API that takes a `SealedBlob` cannot be handed plaintext, not
/// even plaintext that happens to start with `AFP1`.
#[derive(Clone, PartialEq, Eq)]
pub struct SealedBlob(Vec<u8>);

impl std::fmt::Debug for SealedBlob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SealedBlob({} bytes)", self.0.len())
    }
}

impl SealedBlob {
    /// Stored bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Consume into the stored bytes.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

/// Sealing/opening failures.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PrivateError {
    /// Plaintext does not match the declared segment hash.
    #[error("plaintext does not match segment sha256")]
    HashMismatch,
    /// Not a stored private blob.
    #[error("not an AFP1 blob")]
    Format,
    /// Authentication failed (tampering, wrong key, wrong archive/segment).
    #[error("authentication failed")]
    Authentication,
    /// Decrypted bytes do not match the segment hash.
    #[error("decrypted bytes do not match segment sha256")]
    PlaintextMismatch,
}

fn aad(archive: &Digest, segment: &Digest) -> Vec<u8> {
    let mut v = Vec::with_capacity(64);
    v.extend_from_slice(&archive.0);
    v.extend_from_slice(&segment.0);
    v
}

/// Bytes of a sealing nonce.
pub const SEAL_NONCE_LEN: usize = NONCE_LEN;

/// A fresh random nonce for [`seal_private_with_nonce`].
#[must_use]
pub fn new_seal_nonce() -> [u8; SEAL_NONCE_LEN] {
    let mut nonce = [0u8; NONCE_LEN];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    nonce
}

/// Encrypt a private segment for upload, with a fresh random nonce: two
/// sealings of one plaintext never share stored bytes.
///
/// # Errors
/// [`PrivateError::HashMismatch`] if `plaintext` is not `segment_sha256`.
pub fn seal_private(
    key: &PrivateKey,
    archive: &Digest,
    segment_sha256: &Digest,
    plaintext: &[u8],
) -> Result<SealedBlob, PrivateError> {
    seal_private_with_nonce(key, archive, segment_sha256, plaintext, &new_seal_nonce())
}

/// [`seal_private`] with `nonce`: the same stored bytes for the same nonce
/// (a retried upload of one plaintext, whose chunks are then already stored
/// and paid). A nonce must never seal two different plaintexts under one
/// key: callers keep it with the plaintext's hash.
///
/// # Errors
/// [`PrivateError::HashMismatch`] if `plaintext` is not `segment_sha256`.
pub fn seal_private_with_nonce(
    key: &PrivateKey,
    archive: &Digest,
    segment_sha256: &Digest,
    plaintext: &[u8],
    nonce: &[u8; SEAL_NONCE_LEN],
) -> Result<SealedBlob, PrivateError> {
    if Digest::of(plaintext) != *segment_sha256 {
        return Err(PrivateError::HashMismatch);
    }
    let cipher = XChaCha20Poly1305::new((&key.0).into());
    let nonce = *nonce;
    let ct = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad: &aad(archive, segment_sha256),
            },
        )
        .map_err(|_| PrivateError::Authentication)?;
    let mut out = Vec::with_capacity(4 + NONCE_LEN + ct.len());
    out.extend_from_slice(&STORED_MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(SealedBlob(out))
}

/// Decrypt and authenticate a stored private segment.
///
/// # Errors
/// [`PrivateError::Format`], [`PrivateError::Authentication`] or
/// [`PrivateError::PlaintextMismatch`].
pub fn open_private(
    key: &PrivateKey,
    archive: &Digest,
    segment_sha256: &Digest,
    stored: &[u8],
) -> Result<Vec<u8>, PrivateError> {
    let rest = stored
        .strip_prefix(STORED_MAGIC.as_slice())
        .ok_or(PrivateError::Format)?;
    if rest.len() < NONCE_LEN + TAG_LEN {
        return Err(PrivateError::Format);
    }
    let (nonce, ct) = rest.split_at(NONCE_LEN);
    let cipher = XChaCha20Poly1305::new((&key.0).into());
    let pt = cipher
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: ct,
                aad: &aad(archive, segment_sha256),
            },
        )
        .map_err(|_| PrivateError::Authentication)?;
    if Digest::of(&pt) == *segment_sha256 {
        Ok(pt)
    } else {
        Err(PrivateError::PlaintextMismatch)
    }
}

/// Domain of the key that seals an archive's recovery record.
const RECORD_KEY_DOMAIN: &[u8] = b"autonomi-forge/recovery-record-key/v1";
/// Associated-data domain of a sealed recovery record.
pub const RECORD_DOMAIN: &[u8] = b"autonomi-forge/recovery-record/v1";

/// The operator's recovery root: 32 random bytes kept by the operator off the
/// archiver host (and in the archiver's state directory, 0600). Each archive's
/// recovery record (its data key and the capabilities of its sealed manifest
/// and segments) is sealed under a key derived from it and the archive id, so
/// the root plus a recovery card rebuild the archive from Autonomi alone, with
/// no archiver database.
#[derive(Clone)]
pub struct RecoveryRoot([u8; 32]);

impl std::fmt::Debug for RecoveryRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RecoveryRoot(..)")
    }
}

impl RecoveryRoot {
    /// Root from raw bytes.
    #[must_use]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Fresh random root.
    #[must_use]
    pub fn generate() -> Self {
        let mut k = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut k);
        Self(k)
    }

    /// Parse the hex form (64 hex characters, surrounding whitespace ignored).
    ///
    /// # Errors
    /// Anything that is not 32 hex-encoded bytes.
    pub fn from_hex(text: &str) -> Result<Self, String> {
        let mut k = [0u8; 32];
        hex::decode_to_slice(text.trim(), &mut k).map_err(|e| format!("recovery root: {e}"))?;
        Ok(Self(k))
    }

    /// Hex form (what the root file holds).
    #[must_use]
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    /// Short public fingerprint (to check a backup is the right root without
    /// revealing it).
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let d = Digest::of_parts(&[b"autonomi-forge/recovery-root-id/v1", &self.0]);
        d.to_hex().chars().take(16).collect()
    }

    /// The key sealing `archive`'s recovery record: HMAC-SHA256 of the archive
    /// id under the root (the root is already uniformly random).
    #[must_use]
    pub fn record_key(&self, archive: &Digest) -> PrivateKey {
        use hmac::{Hmac, Mac};
        let mut out = [0u8; 32];
        if let Ok(mut mac) = <Hmac<sha2::Sha256> as Mac>::new_from_slice(&self.0) {
            mac.update(RECORD_KEY_DOMAIN);
            mac.update(&archive.0);
            out.copy_from_slice(&mac.finalize().into_bytes());
        }
        PrivateKey(out)
    }
}

/// Associated data binding a sealed recovery record to its archive.
#[must_use]
pub fn record_context(archive: &Digest) -> Vec<u8> {
    [RECORD_DOMAIN, archive.0.as_slice()].concat()
}

/// A nonce derived from `key`, a `domain` and `parts` (HMAC-SHA256, first 24
/// bytes): sealing the same plaintext again in the same context gives the
/// same bytes (a retried upload stores, and pays for, nothing new), while two
/// different plaintexts get different nonces unless HMAC-SHA256 collides.
#[must_use]
pub fn derived_nonce(key: &PrivateKey, domain: &[u8], parts: &[&[u8]]) -> [u8; SEAL_NONCE_LEN] {
    use hmac::{Hmac, Mac};
    let mut out = [0u8; SEAL_NONCE_LEN];
    if let Ok(mut mac) = <Hmac<sha2::Sha256> as Mac>::new_from_slice(&key.0) {
        mac.update(domain);
        for p in parts {
            mac.update(&(p.len() as u64).to_be_bytes());
            mac.update(p);
        }
        let full = mac.finalize().into_bytes();
        if let Some(head) = full.get(..SEAL_NONCE_LEN) {
            out.copy_from_slice(head);
        }
    }
    out
}

/// Domain of a recovery record's derived nonce.
const RECORD_NONCE_DOMAIN: &[u8] = b"autonomi-forge/recovery-record-nonce/v1";

/// Seal `archive`'s recovery record under `root`. The nonce is derived from
/// the record's own hash, so a retried publication of the same record stores
/// the same bytes.
///
/// # Errors
/// [`PrivateError::Authentication`] (encryption failure).
pub fn seal_record(
    root: &RecoveryRoot,
    archive: &Digest,
    plaintext: &[u8],
) -> Result<Vec<u8>, PrivateError> {
    let key = root.record_key(archive);
    let nonce = derived_nonce(&key, RECORD_NONCE_DOMAIN, &[&Digest::of(plaintext).0]);
    seal_secret_with_nonce(&key, &record_context(archive), plaintext, &nonce)
}

/// Open a record sealed by [`seal_record`] for the same archive.
///
/// # Errors
/// [`PrivateError::Format`] or [`PrivateError::Authentication`] (another
/// archive's record, another root, or tampering).
pub fn open_record(
    root: &RecoveryRoot,
    archive: &Digest,
    sealed: &[u8],
) -> Result<Vec<u8>, PrivateError> {
    open_secret(&root.record_key(archive), &record_context(archive), sealed)
}

const SECRET_MAGIC: [u8; 4] = *b"AFK1";

/// Seal a small secret (a recovery record) with `kek`, bound to `context`
/// (for example the archive), so a sealed value cannot be moved to another
/// context. XChaCha20-Poly1305 with `nonce`, which must never seal two
/// different plaintexts under one key (see [`derived_nonce`]).
///
/// # Errors
/// [`PrivateError::Authentication`] (encryption failure).
pub fn seal_secret_with_nonce(
    kek: &PrivateKey,
    context: &[u8],
    plaintext: &[u8],
    nonce: &[u8; SEAL_NONCE_LEN],
) -> Result<Vec<u8>, PrivateError> {
    let cipher = XChaCha20Poly1305::new((&kek.0).into());
    let nonce = *nonce;
    let ct = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad: context,
            },
        )
        .map_err(|_| PrivateError::Authentication)?;
    let mut out = Vec::with_capacity(4 + NONCE_LEN + ct.len());
    out.extend_from_slice(&SECRET_MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Open a value sealed by [`seal_secret_with_nonce`] for the same `context`.
///
/// # Errors
/// [`PrivateError::Format`] or [`PrivateError::Authentication`].
pub fn open_secret(
    kek: &PrivateKey,
    context: &[u8],
    sealed: &[u8],
) -> Result<Vec<u8>, PrivateError> {
    let rest = sealed
        .strip_prefix(SECRET_MAGIC.as_slice())
        .ok_or(PrivateError::Format)?;
    if rest.len() < NONCE_LEN + TAG_LEN {
        return Err(PrivateError::Format);
    }
    let (nonce, ct) = rest.split_at(NONCE_LEN);
    XChaCha20Poly1305::new((&kek.0).into())
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: ct,
                aad: context,
            },
        )
        .map_err(|_| PrivateError::Authentication)
}

#[cfg(test)]
mod secret_tests {
    use super::*;

    #[test]
    fn sealed_secrets_open_only_with_their_key_and_context() {
        let kek = PrivateKey::generate();
        let nonce = [7u8; SEAL_NONCE_LEN];
        let sealed = seal_secret_with_nonce(&kek, b"alice", b"0xabc", &nonce).unwrap_or_default();
        assert_eq!(
            open_secret(&kek, b"alice", &sealed).ok(),
            Some(b"0xabc".to_vec())
        );
        assert!(
            open_secret(&kek, b"bob", &sealed).is_err(),
            "bound to its context"
        );
        assert!(open_secret(&PrivateKey::generate(), b"alice", &sealed).is_err());
        assert!(
            !sealed.windows(5).any(|w| w == b"0xabc"),
            "not stored in clear"
        );
    }
}

#[cfg(test)]
mod record_tests {
    use super::{open_record, seal_record, PrivateError, RecoveryRoot};
    use crate::digest::Digest;

    #[test]
    fn a_record_opens_only_with_its_root_and_archive() -> Result<(), PrivateError> {
        let root = RecoveryRoot::generate();
        let (a, b) = (Digest::of(b"archive a"), Digest::of(b"archive b"));
        let sealed = seal_record(&root, &a, b"record")?;
        assert_eq!(open_record(&root, &a, &sealed)?, b"record");
        assert_eq!(
            open_record(&root, &b, &sealed),
            Err(PrivateError::Authentication)
        );
        let other = RecoveryRoot::generate();
        assert_eq!(
            open_record(&other, &a, &sealed),
            Err(PrivateError::Authentication)
        );
        let mut tampered = sealed.clone();
        if let Some(last) = tampered.last_mut() {
            *last ^= 1;
        }
        assert_eq!(
            open_record(&root, &a, &tampered),
            Err(PrivateError::Authentication)
        );
        // The same record sealed again gives the same bytes (a retried
        // upload adds nothing); another record gets another nonce.
        assert_eq!(seal_record(&root, &a, b"record")?, sealed);
        assert_ne!(
            seal_record(&root, &a, b"record 2")?.get(4..28),
            sealed.get(4..28)
        );
        Ok(())
    }

    #[test]
    fn record_keys_differ_per_archive_and_the_hex_round_trips() -> Result<(), String> {
        let root = RecoveryRoot::generate();
        let (a, b) = (Digest::of(b"a"), Digest::of(b"b"));
        assert_ne!(
            root.record_key(&a).to_bytes(),
            root.record_key(&b).to_bytes()
        );
        let back = RecoveryRoot::from_hex(&root.to_hex())?;
        assert_eq!(
            back.record_key(&a).to_bytes(),
            root.record_key(&a).to_bytes()
        );
        assert_eq!(back.fingerprint(), root.fingerprint());
        assert!(RecoveryRoot::from_hex("00").is_err());
        Ok(())
    }
}
