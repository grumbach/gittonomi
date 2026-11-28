//! Restore a bare repository from a verified manifest, one segment at a time.

use std::path::Path;

use forge_core::digest::Digest;
use forge_core::manifest::{Manifest, SegmentDesc};
use forge_core::pieces::piece_hashes;

use crate::git::{Git, GitError};
use crate::inventory::{all_objects, reachable_objects};
use crate::mirror::{fetch_bundle, write_segment_file, ARCHIVE_TIPS, RETAINED_REFS};

/// The `git fsck` findings Gitea's `transfer.fsckObjects` ignores in what it
/// receives (its own repository configuration): a restore checks what the
/// forge checks, no more, so whatever it accepted restores.
pub const GITEA_FSCK_IGNORED: [&str; 3] = [
    "fsck.badTimezone=ignore",
    "fsck.missingSpaceBeforeDate=ignore",
    "fsck.zeroPaddedFilemode=ignore",
];

/// Restore failures.
#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    /// Destination exists and is not empty.
    #[error("destination is not empty")]
    DestinationNotEmpty,
    /// The segment source could not provide a segment.
    #[error("segment {index} unavailable: {detail}")]
    Unavailable {
        /// Segment index.
        index: usize,
        /// Source error.
        detail: String,
    },
    /// Byte length differs from the signed size.
    #[error("segment {index}: {got} bytes, manifest says {expected}")]
    SizeMismatch {
        /// Segment index.
        index: usize,
        /// Signed size.
        expected: u64,
        /// Received size.
        got: u64,
    },
    /// Segment bytes do not match the signed SHA-256.
    #[error("segment {index}: sha256 mismatch")]
    HashMismatch {
        /// Segment index.
        index: usize,
    },
    /// Piece list does not match the bytes.
    #[error("segment {index}: piece hashes mismatch")]
    PieceMismatch {
        /// Segment index.
        index: usize,
    },
    /// Manifest invalid.
    #[error("invalid manifest: {0}")]
    Manifest(String),
    /// Git refused (prerequisites, corrupt pack, fsck).
    #[error(transparent)]
    Git(#[from] GitError),
    /// Restored refs differ from the manifest.
    #[error("restored refs differ from the manifest")]
    RefsDiffer,
    /// Restored HEAD differs from the manifest.
    #[error("restored HEAD {got:?} differs from manifest {expected}")]
    HeadDiffers {
        /// Manifest HEAD.
        expected: String,
        /// Restored HEAD.
        got: Option<String>,
    },
}

/// Supplies plaintext bytes for segment `index` (one at a time).
pub type SegmentFetch<'a> = dyn FnMut(usize, &SegmentDesc) -> Result<Vec<u8>, String> + 'a;

/// What was restored.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    /// Refs set.
    pub refs: usize,
    /// Segments applied.
    pub segments: usize,
    /// Objects reachable from the restored branches and tags.
    pub reachable_objects: usize,
    /// `refs/retained/*` recreated: archived tips no branch or tag reaches
    /// (force-pushed-away or deleted history), so it stays reachable.
    pub retained_refs: usize,
    /// All stored objects: the complete archived history.
    pub total_objects: usize,
}

/// Check one segment's bytes against its signed descriptor (size, SHA-256, pieces).
///
/// # Errors
/// [`RestoreError::SizeMismatch`], [`RestoreError::HashMismatch`] or [`RestoreError::PieceMismatch`].
pub fn check_segment_bytes(
    index: usize,
    desc: &SegmentDesc,
    bytes: &[u8],
) -> Result<(), RestoreError> {
    let got = bytes.len() as u64;
    if got != desc.size {
        return Err(RestoreError::SizeMismatch {
            index,
            expected: desc.size,
            got,
        });
    }
    if Digest::of(bytes) != desc.sha256 {
        return Err(RestoreError::HashMismatch { index });
    }
    if piece_hashes(bytes, desc.piece_size) != desc.pieces {
        return Err(RestoreError::PieceMismatch { index });
    }
    Ok(())
}

fn is_empty_dir(path: &Path) -> bool {
    std::fs::read_dir(path)
        .map(|mut d| d.next().is_none())
        .unwrap_or(true)
}

/// Restore `manifest` into the empty (or absent) directory `dest`.
///
/// Segments are requested one at a time through `fetch`, checked, written to
/// `<dest>.segments/` (kept as evidence), applied and dropped, so memory holds at
/// most one segment.
///
/// # Errors
/// Any [`RestoreError`].
pub fn restore_into(
    dest: &Path,
    manifest: &Manifest,
    fetch: &mut SegmentFetch<'_>,
) -> Result<RestoreReport, RestoreError> {
    manifest
        .validate()
        .map_err(|e| RestoreError::Manifest(e.to_string()))?;
    if dest.exists() && !is_empty_dir(dest) {
        return Err(RestoreError::DestinationNotEmpty);
    }
    std::fs::create_dir_all(dest).map_err(|source| GitError::Io {
        path: dest.to_path_buf(),
        source,
    })?;
    let git = Git::new(dest);
    git.run_bytes(&["init", "-q", "--bare", "-b", "main", "."], None)?;
    let seg_dir = dest.with_extension("segments");
    for (index, desc) in manifest.segments.iter().enumerate() {
        let bytes =
            fetch(index, desc).map_err(|detail| RestoreError::Unavailable { index, detail })?;
        check_segment_bytes(index, desc, &bytes)?;
        let file = write_segment_file(&seg_dir, index, desc, &bytes)?;
        drop(bytes);
        fetch_bundle(&git, &file, &desc.tips)?;
    }
    for r in &manifest.refs {
        git.run_bytes(&["update-ref", &r.name, r.oid.as_str()], None)?;
    }
    git.run_bytes(&["symbolic-ref", "HEAD", &manifest.head], None)?;
    let synthetic = git.run_text(&["for-each-ref", "--format=%(refname)", ARCHIVE_TIPS])?;
    for name in synthetic.lines().filter(|l| !l.is_empty()) {
        git.run_bytes(&["update-ref", "-d", name], None)?;
    }
    // Archived history no branch or tag reaches keeps a ref, as on the forge.
    let reachable = reachable_objects(&git)?;
    let mut retained_refs = 0;
    for tip in manifest.archived_tips() {
        if !reachable.contains(tip.as_str()) {
            let name = format!("{RETAINED_REFS}{tip}");
            git.run_bytes(&["update-ref", &name, tip.as_str()], None)?;
            retained_refs += 1;
        }
    }
    // The checks the forge applies to what it receives (Gitea's
    // `transfer.fsckObjects`, which ignores these three findings in old
    // histories): what it accepted, and the archive stored, always restores.
    let mut fsck: Vec<&str> = Vec::new();
    for finding in GITEA_FSCK_IGNORED {
        fsck.extend(["-c", finding]);
    }
    fsck.extend(["fsck", "--full", "--no-dangling", "--no-progress"]);
    git.run_bytes(&fsck, None)?;
    let restored: Vec<(String, String)> = git
        .refs()?
        .into_iter()
        .filter(|(name, _)| !name.starts_with(RETAINED_REFS))
        .collect();
    let expected: Vec<(String, String)> = manifest
        .refs
        .iter()
        .map(|r| (r.name.clone(), r.oid.to_string()))
        .collect();
    if restored != expected {
        return Err(RestoreError::RefsDiffer);
    }
    let head = git.head_symref()?;
    if head.as_deref() != Some(manifest.head.as_str()) {
        return Err(RestoreError::HeadDiffers {
            expected: manifest.head.clone(),
            got: head,
        });
    }
    Ok(RestoreReport {
        refs: restored.len(),
        segments: manifest.segments.len(),
        reachable_objects: reachable.len(),
        retained_refs,
        total_objects: all_objects(&git)?.len(),
    })
}
