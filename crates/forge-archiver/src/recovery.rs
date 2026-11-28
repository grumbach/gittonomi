//! Read-only DB-loss recovery. No archiver DB, mirror or cache
//! is used.
//!
//! - Public archives: the recovery card (non-secret) and a store. Pointer ->
//!   latest manifest envelope -> verify against the card's key and archive id
//!   -> walk the `prev` chain on the store back to v1 and verify every link ->
//!   restore the repository segment by segment.
//! - Sealed archives (`card.sealed`): the card and the operator's recovery
//!   root. Pointer -> recovery record (sealed under the root, bound to the
//!   archive id) -> the archive's data key and the capabilities of the head
//!   manifest and its segments -> open and verify the head manifest (signature,
//!   archive id) -> fetch, check the stored hash of, decrypt and authenticate
//!   every segment -> restore. The predecessor chain is verified by the
//!   archiver when it writes and by browsers as they follow versions; sealed
//!   recovery checks the head (and every byte it restores) only.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use forge_archive::restore::{restore_into, RestoreReport};
use forge_core::digest::Digest;
use forge_core::envelope::{open_manifest, Opened};
use forge_core::keys::ArchivePublicKey;
use forge_core::private::{open_private, open_record, PrivateKey, RecoveryRoot};
use forge_core::store::ImmutableStore;
use serde::{Deserialize, Serialize};

/// Non-secret recovery inputs, written when the Pointer is first published.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryCard {
    /// Archive id.
    pub archive_id: Digest,
    /// Pointer address on Autonomi.
    pub pointer_address: Digest,
    /// Archive public key (hex) to trust.
    pub archive_public_key: String,
    /// Its key id.
    pub key_id: String,
    /// Forge instance id.
    pub forge_instance: String,
    /// Forge repository id.
    pub forge_repo_id: u64,
    /// Name when the card was written (metadata only).
    pub full_name: String,
    /// The archive is sealed: recovery needs the operator's recovery root
    /// (its Pointer targets a sealed recovery record, not a manifest).
    #[serde(default)]
    pub sealed: bool,
}

/// Schema of a sealed archive's recovery record.
pub const RECOVERY_RECORD_SCHEMA: &str = "autonomi-forge/recovery-record/v1";

/// What a sealed archive's Pointer leads to (sealed under the recovery root
/// with `forge_core::private::seal_record`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryRecord {
    /// [`RECOVERY_RECORD_SCHEMA`].
    pub schema: String,
    /// Archive id (hex), also bound by the sealing.
    pub archive_id: String,
    /// Head version the record describes.
    pub version: u64,
    /// The archive's data key (hex).
    pub key: String,
    /// The head manifest.
    pub manifest: RecordManifest,
    /// Every segment the head manifest lists.
    pub segments: Vec<RecordSegment>,
    /// Every release attachment stored for the archive (kept after the forge
    /// deletes it).
    #[serde(default)]
    pub artifacts: Vec<RecordArtifact>,
}

/// One sealed release attachment in a [`RecoveryRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordArtifact {
    /// Attachment UUID in the forge.
    pub uuid: String,
    /// Release tag.
    pub tag: String,
    /// Release title.
    pub release_name: String,
    /// File name.
    pub name: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 of the file (also its sealing's associated data).
    pub sha256: String,
    /// SHA-256 of the stored (sealed) bytes.
    pub stored_sha256: String,
    /// Private datamap (base64).
    pub datamap: String,
}

/// The sealed head manifest in a [`RecoveryRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordManifest {
    /// SHA-256 of the signed envelope (also its sealing's associated data).
    pub envelope_sha256: String,
    /// SHA-256 of the manifest payload.
    pub payload_sha256: String,
    /// Private datamap of the sealed envelope (base64).
    pub datamap: String,
}

/// One sealed segment in a [`RecoveryRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordSegment {
    /// Plaintext bundle SHA-256 (the manifest's segment id).
    pub sha256: String,
    /// SHA-256 of the stored (sealed) bytes.
    pub stored_sha256: String,
    /// Private datamap (base64).
    pub datamap: String,
}

/// What a recovery did.
#[derive(Debug, Clone, Serialize)]
pub struct RecoverReport {
    /// Recovered manifest version.
    pub version: u64,
    /// Manifests verified along the `prev` chain.
    pub chain_verified: usize,
    /// Restored repository.
    pub repository: PathBuf,
    /// Refs restored.
    pub refs: usize,
    /// Segments applied.
    pub segments: usize,
    /// Objects reachable from the restored branches and tags.
    pub reachable_objects: usize,
    /// `refs/retained/*` recreated for archived history no branch or tag reaches.
    pub retained_refs: usize,
    /// All objects: the complete archived history (retained history included).
    pub total_objects: usize,
    /// Segments the restored version lists (what was downloaded).
    pub downloaded_bytes: u64,
    /// Release attachments written (sealed archives, with an artifacts
    /// directory).
    pub artifacts: usize,
}

/// Recovery failures.
#[derive(Debug, thiserror::Error)]
pub enum RecoverError {
    /// Bad card.
    #[error("recovery card: {0}")]
    Card(String),
    /// Store failure.
    #[error("store: {0}")]
    Store(String),
    /// Verification failure.
    #[error("verification: {0}")]
    Verify(String),
    /// Older than required.
    #[error("stale: the Pointer gives v{got}, at least v{want} is archived (its Pointer lags): start the instance, wait until /api/health shows no pointer lag, stop it, and restore again")]
    Stale {
        /// Version found.
        got: u64,
        /// Minimum required.
        want: u64,
    },
    /// Restore failure.
    #[error("restore: {0}")]
    Restore(String),
}

fn store_err(e: impl std::fmt::Display) -> RecoverError {
    RecoverError::Store(e.to_string())
}

/// Recover the archive described by `card` into the empty directory `dest`.
///
/// # Errors
/// Any [`RecoverError`].
pub async fn recover_repository<S>(
    store: &S,
    card: &RecoveryCard,
    dest: &Path,
    min_version: Option<u64>,
) -> Result<RecoverReport, RecoverError>
where
    S: ImmutableStore + Clone + 'static,
{
    recover_version(store, card, dest, min_version, None).await
}

/// [`recover_repository`] restoring version `at` (a restore point) instead of
/// the head: the whole chain is still verified from the Pointer's head to v1,
/// and version `at` is restored from its own segment list.
///
/// # Errors
/// As [`recover_repository`], or a version `at` the chain does not have.
pub async fn recover_version<S>(
    store: &S,
    card: &RecoveryCard,
    dest: &Path,
    min_version: Option<u64>,
    at: Option<u64>,
) -> Result<RecoverReport, RecoverError>
where
    S: ImmutableStore + Clone + 'static,
{
    let trusted =
        ArchivePublicKey::from_hex(&card.archive_public_key).map_err(RecoverError::Card)?;
    if trusted.key_id() != card.key_id {
        return Err(RecoverError::Card(
            "key_id does not match the public key".to_string(),
        ));
    }
    let target = store
        .pointer_get(card.pointer_address)
        .await
        .map_err(store_err)?
        .ok_or_else(|| RecoverError::Store("pointer not found".to_string()))?;
    let envelope = store.get_public(target).await.map_err(store_err)?;
    let head = open_manifest(&envelope, &trusted, &card.archive_id)
        .map_err(|e| RecoverError::Verify(e.to_string()))?;
    if let Some(want) = min_version {
        if head.manifest.version < want {
            return Err(RecoverError::Stale {
                got: head.manifest.version,
                want,
            });
        }
    }
    // Walk the prev chain on the store back to v1, verifying each link as it is
    // read; only the head and the current predecessor are held in memory.
    let mut newer: Opened = head.clone();
    let mut verified = 1usize;
    let mut chosen = at
        .is_none_or(|v| v == head.manifest.version)
        .then(|| head.clone());
    while let Some(prev) = newer.manifest.prev.clone() {
        let addr = prev
            .autonomi
            .ok_or_else(|| RecoverError::Verify("prev link has no store address".to_string()))?;
        let env = store.get_public(addr).await.map_err(store_err)?;
        let older = open_manifest(&env, &trusted, &card.archive_id)
            .map_err(|e| RecoverError::Verify(e.to_string()))?;
        if older.payload_sha256 != prev.sha256
            || older.manifest.version.saturating_add(1) != newer.manifest.version
        {
            return Err(RecoverError::Verify(format!(
                "broken chain at v{}",
                newer.manifest.version
            )));
        }
        verified += 1;
        if at == Some(older.manifest.version) {
            chosen = Some(older.clone());
        }
        newer = older;
    }
    if newer.manifest.version != 1 {
        return Err(RecoverError::Verify(
            "chain does not start at v1".to_string(),
        ));
    }
    let chosen = chosen.ok_or_else(|| {
        RecoverError::Verify(format!(
            "version {} is not in the chain (head v{})",
            at.unwrap_or_default(),
            head.manifest.version
        ))
    })?;
    let manifest = chosen.manifest.clone();
    let downloaded_bytes = manifest.segments.iter().map(|s| s.size).sum();
    let dest_c = dest.to_path_buf();
    let store_c = store.clone();
    let handle = tokio::runtime::Handle::current();
    let report: RestoreReport = tokio::task::spawn_blocking(move || {
        restore_into(&dest_c, &manifest, &mut |_, desc| {
            let addr = desc
                .autonomi
                .ok_or_else(|| "segment has no store address".to_string())?;
            handle
                .block_on(store_c.get_public(addr))
                .map_err(|e| e.to_string())
        })
    })
    .await
    .map_err(|e| RecoverError::Restore(e.to_string()))?
    .map_err(|e| RecoverError::Restore(e.to_string()))?;
    Ok(RecoverReport {
        artifacts: 0,
        version: chosen.manifest.version,
        chain_verified: verified,
        repository: dest.to_path_buf(),
        refs: report.refs,
        segments: report.segments,
        reachable_objects: report.reachable_objects,
        retained_refs: report.retained_refs,
        total_objects: report.total_objects,
        downloaded_bytes,
    })
}

fn verify_err(e: impl std::fmt::Display) -> RecoverError {
    RecoverError::Verify(e.to_string())
}

/// Recover the sealed archive described by `card` into the empty directory
/// `dest` (`None`: the attachments only), with the operator's recovery
/// `root` (see the module docs).
///
/// # Errors
/// Any [`RecoverError`]: a record this root cannot open (another root, another
/// archive's record, tampering), a manifest or segment that does not verify.
pub async fn recover_sealed<S>(
    store: &S,
    card: &RecoveryCard,
    root: &RecoveryRoot,
    dest: Option<&Path>,
    min_version: Option<u64>,
    artifacts_dir: Option<&Path>,
) -> Result<RecoverReport, RecoverError>
where
    S: ImmutableStore + Clone + 'static,
{
    recover_sealed_picked(store, card, root, dest, min_version, artifacts_dir, None).await
}

/// [`recover_sealed`], writing only the release attachments `only` names
/// (by UUID; `None`: all of them) into `artifacts_dir`; its `index.json`
/// lists every attachment the record holds either way, so a caller can see
/// what it needs before anything is downloaded.
///
/// # Errors
/// As [`recover_sealed`].
pub async fn recover_sealed_picked<S>(
    store: &S,
    card: &RecoveryCard,
    root: &RecoveryRoot,
    dest: Option<&Path>,
    min_version: Option<u64>,
    artifacts_dir: Option<&Path>,
    only: Option<&HashSet<String>>,
) -> Result<RecoverReport, RecoverError>
where
    S: ImmutableStore + Clone + 'static,
{
    let trusted =
        ArchivePublicKey::from_hex(&card.archive_public_key).map_err(RecoverError::Card)?;
    if trusted.key_id() != card.key_id {
        return Err(RecoverError::Card(
            "key_id does not match the public key".to_string(),
        ));
    }
    let aid = card.archive_id;
    let target = store
        .pointer_get(card.pointer_address)
        .await
        .map_err(store_err)?
        .ok_or_else(|| RecoverError::Store("pointer not found".to_string()))?;
    let sealed = store.get_public(target).await.map_err(store_err)?;
    let plain = open_record(root, &aid, &sealed).map_err(|e| {
        RecoverError::Verify(format!(
            "the recovery record does not open with this recovery root ({e})"
        ))
    })?;
    let record: RecoveryRecord = serde_json::from_slice(&plain).map_err(verify_err)?;
    if record.schema != RECOVERY_RECORD_SCHEMA || record.archive_id != aid.to_hex() {
        return Err(RecoverError::Verify(
            "not this archive's recovery record".to_string(),
        ));
    }
    let mut raw_key = [0u8; 32];
    hex::decode_to_slice(&record.key, &mut raw_key).map_err(verify_err)?;
    let key = PrivateKey::from_bytes(raw_key);
    let envelope_sha = Digest::parse(&record.manifest.envelope_sha256).map_err(verify_err)?;
    let datamap = STANDARD
        .decode(&record.manifest.datamap)
        .map_err(verify_err)?;
    let stored = store.get_private(datamap).await.map_err(store_err)?;
    let envelope = open_private(&key, &aid, &envelope_sha, &stored).map_err(verify_err)?;
    let head = open_manifest(&envelope, &trusted, &aid).map_err(verify_err)?;
    if head.manifest.version != record.version {
        return Err(RecoverError::Verify(format!(
            "the record says v{} but its manifest is v{}",
            record.version, head.manifest.version
        )));
    }
    if let Some(want) = min_version {
        if head.manifest.version < want {
            return Err(RecoverError::Stale {
                got: head.manifest.version,
                want,
            });
        }
    }
    let manifest = head.manifest.clone();
    let downloaded_bytes = manifest.segments.iter().map(|s| s.size).sum();
    let report = match dest {
        None => RestoreReport::default(),
        Some(dest) => {
            let dest_c = dest.to_path_buf();
            let store_c = store.clone();
            let handle = tokio::runtime::Handle::current();
            let segments = record.segments.clone();
            let seg_key = key.clone();
            tokio::task::spawn_blocking(move || {
                restore_into(&dest_c, &manifest, &mut |_, desc| {
                    let entry = segments
                        .iter()
                        .find(|s| s.sha256 == desc.sha256.to_hex())
                        .ok_or_else(|| {
                            format!("the record has no capability for segment {}", desc.sha256)
                        })?;
                    let datamap = STANDARD.decode(&entry.datamap).map_err(|e| e.to_string())?;
                    let stored = handle
                        .block_on(store_c.get_private(datamap))
                        .map_err(|e| e.to_string())?;
                    if Digest::of(&stored).to_hex() != entry.stored_sha256 {
                        return Err(format!(
                            "segment {}: stored bytes do not match their hash",
                            desc.sha256
                        ));
                    }
                    open_private(&seg_key, &aid, &desc.sha256, &stored).map_err(|e| e.to_string())
                })
            })
            .await
            .map_err(|e| RecoverError::Restore(e.to_string()))?
            .map_err(|e| RecoverError::Restore(e.to_string()))?
        }
    };
    let mut artifacts = 0usize;
    if let Some(dir) = artifacts_dir {
        std::fs::create_dir_all(dir).map_err(|e| RecoverError::Restore(e.to_string()))?;
        for a in &record.artifacts {
            if !crate::forge_api::valid_uuid(&a.uuid) {
                return Err(RecoverError::Verify(format!("artifact uuid {:?}", a.uuid)));
            }
            if only.is_some_and(|o| !o.contains(&a.uuid)) {
                continue;
            }
            let sha = Digest::parse(&a.sha256).map_err(verify_err)?;
            let datamap = STANDARD.decode(&a.datamap).map_err(verify_err)?;
            let stored = store.get_private(datamap).await.map_err(store_err)?;
            if Digest::of(&stored).to_hex() != a.stored_sha256 {
                return Err(RecoverError::Verify(format!(
                    "artifact {}: stored bytes do not match their hash",
                    a.name
                )));
            }
            let bytes = open_private(&key, &aid, &sha, &stored).map_err(verify_err)?;
            std::fs::write(dir.join(&a.uuid), bytes)
                .map_err(|e| RecoverError::Restore(e.to_string()))?;
            artifacts += 1;
        }
        let index = serde_json::to_vec_pretty(
            &record
                .artifacts
                .iter()
                .map(|a| {
                    serde_json::json!({
                        "uuid": a.uuid, "tag": a.tag, "release_name": a.release_name,
                        "name": a.name, "size": a.size, "sha256": a.sha256,
                    })
                })
                .collect::<Vec<_>>(),
        )
        .map_err(verify_err)?;
        std::fs::write(dir.join("index.json"), index)
            .map_err(|e| RecoverError::Restore(e.to_string()))?;
    }
    Ok(RecoverReport {
        artifacts,
        version: head.manifest.version,
        chain_verified: 1,
        repository: dest.map(Path::to_path_buf).unwrap_or_default(),
        refs: report.refs,
        segments: report.segments,
        reachable_objects: report.reachable_objects,
        retained_refs: report.retained_refs,
        total_objects: report.total_objects,
        downloaded_bytes: if dest.is_some() { downloaded_bytes } else { 0 },
    })
}
