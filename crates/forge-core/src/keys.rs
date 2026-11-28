//! The archive signing key (Ed25519) with domain-separated signatures.

use std::path::Path;

use ed25519_dalek::{Signer, SigningKey, VerifyingKey};

use crate::digest::Digest;

/// Ed25519 archive key.
#[derive(Clone)]
pub struct ArchiveKey {
    signing: SigningKey,
}

impl std::fmt::Debug for ArchiveKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ArchiveKey({})", self.key_id())
    }
}

/// Public half of the archive key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArchivePublicKey(pub VerifyingKey);

impl ArchivePublicKey {
    /// `hex(sha256(pk))[..16]`.
    #[must_use]
    pub fn key_id(&self) -> String {
        Digest::of(self.0.as_bytes())
            .to_hex()
            .chars()
            .take(16)
            .collect()
    }

    /// Hex of the 32-byte public key.
    #[must_use]
    pub fn to_hex(&self) -> String {
        hex::encode(self.0.as_bytes())
    }

    /// Parse 64-hex public key.
    ///
    /// # Errors
    /// Returns a message for bad hex or an invalid point.
    pub fn from_hex(text: &str) -> Result<Self, String> {
        let mut raw = [0u8; 32];
        hex::decode_to_slice(text.trim(), &mut raw).map_err(|e| format!("public key hex: {e}"))?;
        VerifyingKey::from_bytes(&raw)
            .map(Self)
            .map_err(|e| format!("public key: {e}"))
    }

    /// Verify `sig` over `domain || message` (strict Ed25519).
    #[must_use]
    pub fn verify_domain(&self, domain: &[u8], message: &[u8], sig: &[u8]) -> bool {
        let Ok(sig) = ed25519_dalek::Signature::from_slice(sig) else {
            return false;
        };
        let mut buf = Vec::with_capacity(domain.len() + message.len());
        buf.extend_from_slice(domain);
        buf.extend_from_slice(message);
        self.0.verify_strict(&buf, &sig).is_ok()
    }
}

impl ArchiveKey {
    /// Deterministic key from a 32-byte seed.
    #[must_use]
    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            signing: SigningKey::from_bytes(&seed),
        }
    }

    /// Fresh random key.
    #[must_use]
    pub fn generate() -> Self {
        Self {
            signing: SigningKey::generate(&mut rand::rngs::OsRng),
        }
    }

    /// Load a hex seed from `path`, or create one (mode 0600) if absent.
    ///
    /// # Errors
    /// IO errors or a malformed seed file.
    pub fn load_or_create(path: &Path) -> Result<Self, String> {
        if path.exists() {
            let text =
                std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
            let mut seed = [0u8; 32];
            hex::decode_to_slice(text.trim(), &mut seed)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            return Ok(Self::from_seed(seed));
        }
        let key = Self::generate();
        write_private(path, &hex::encode(key.signing.to_bytes()))?;
        Ok(key)
    }

    /// Public half.
    #[must_use]
    pub fn public(&self) -> ArchivePublicKey {
        ArchivePublicKey(self.signing.verifying_key())
    }

    /// Key id of the public half.
    #[must_use]
    pub fn key_id(&self) -> String {
        self.public().key_id()
    }

    /// Sign `domain || message`.
    #[must_use]
    pub fn sign_domain(&self, domain: &[u8], message: &[u8]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(domain.len() + message.len());
        buf.extend_from_slice(domain);
        buf.extend_from_slice(message);
        self.signing.sign(&buf).to_bytes().to_vec()
    }

    /// The 32 secret seed bytes (used to derive per-archive Pointer keys).
    #[must_use]
    pub fn seed_bytes(&self) -> [u8; 32] {
        self.signing.to_bytes()
    }
}

/// Write a file readable only by the owner.
///
/// # Errors
/// IO errors as text.
pub fn write_private(path: &Path, contents: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    f.write_all(contents.as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    // The new name is durable too: a crash cannot lose a key already used.
    if let Some(parent) = path.parent() {
        std::fs::File::open(parent)
            .and_then(|d| d.sync_all())
            .map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    Ok(())
}
