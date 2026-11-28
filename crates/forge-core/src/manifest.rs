//! The archive manifest: a signed, cumulative snapshot of refs + segment list.
//!
//! Field order is the canonical wire order. Payloads must equal the canonical
//! re-serialization of what they parse to (see `envelope`), so Rust and the
//! browser can never interpret the same signed bytes differently.

use serde::{Deserialize, Serialize};

use crate::digest::{Digest, Oid};
use crate::pieces::piece_count;

/// Manifest schema identifier (signed).
pub const SCHEMA: &str = "autonomi-forge/manifest/v1";
/// Verification piece size.
pub const PIECE_SIZE: u32 = 65_536;
/// Largest integer both Rust and JavaScript represent exactly.
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
/// POC limit: bytes per segment.
pub const MAX_SEGMENT_BYTES: u64 = 64 * 1024 * 1024;
/// POC limit: segments per manifest.
pub const MAX_SEGMENTS: usize = 256;
/// Longest `forge.full_name` (`owner/name`, bytes) a manifest carries.
pub const MAX_FULL_NAME_BYTES: usize = 200;
/// POC limit: refs per manifest.
pub const MAX_REFS: usize = 10_000;

/// Repository visibility at snapshot time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    /// Datamaps published; readable by anyone with the address.
    Public,
    /// Datamaps kept in the archiver DB only.
    Private,
}

/// Where the archive came from. Names are metadata; identity is `archive_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeInfo {
    /// Forge instance identifier.
    pub instance: String,
    /// Stable numeric repository id in that forge.
    pub repo_id: u64,
    /// `owner/name` at snapshot time.
    pub full_name: String,
    /// Visibility at snapshot time.
    pub visibility: Visibility,
}

/// Link to the previous manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prev {
    /// SHA-256 of the previous manifest payload.
    pub sha256: Digest,
    /// Autonomi datamap address of the previous envelope (public archives).
    pub autonomi: Option<Digest>,
}

/// One archived ref.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefEntry {
    /// Full ref name (`refs/heads/*` or `refs/tags/*`).
    pub name: String,
    /// Target object id.
    pub oid: Oid,
}

/// One immutable segment (a Git bundle).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SegmentDesc {
    /// SHA-256 of the bundle bytes.
    pub sha256: Digest,
    /// Bundle length.
    pub size: u64,
    /// Verification piece size (always [`PIECE_SIZE`]).
    pub piece_size: u32,
    /// SHA-256 of each piece.
    pub pieces: Vec<Digest>,
    /// Bundle tips (sorted, unique).
    pub tips: Vec<Oid>,
    /// Bundle prerequisites (sorted, unique, commits).
    pub prerequisites: Vec<Oid>,
    /// Autonomi datamap address (public archives only).
    pub autonomi: Option<Digest>,
}

/// The manifest payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Always [`SCHEMA`].
    pub schema: String,
    /// Stable archive id.
    pub archive_id: Digest,
    /// Source forge.
    pub forge: ForgeInfo,
    /// Reserved; always 1 (no chain continuation after DB loss).
    pub epoch: u32,
    /// Version within the archive (monotonic).
    pub version: u64,
    /// Previous manifest (None only for version 1).
    pub prev: Option<Prev>,
    /// Unix seconds when signed.
    pub created_at: u64,
    /// Always `sha1` in the POC.
    pub object_format: String,
    /// Symbolic HEAD target (`refs/heads/*`); may name an unborn branch.
    pub head: String,
    /// Sorted unique refs.
    pub refs: Vec<RefEntry>,
    /// Ordered segments; applying them in order restores all objects.
    pub segments: Vec<SegmentDesc>,
}

/// Why a manifest is invalid.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    /// Field value not supported by this reader.
    #[error("unsupported {0}")]
    Unsupported(&'static str),
    /// Integer outside the allowed range.
    #[error("{0} out of range")]
    OutOfRange(&'static str),
    /// `prev` must be absent exactly for version 1.
    #[error("prev link does not match version")]
    PrevMismatch,
    /// Refs not strictly sorted by name (or duplicated).
    #[error("refs not sorted/unique")]
    RefsNotSorted,
    /// A list that must be sorted and unique is not.
    #[error("{0} not sorted/unique")]
    NotSortedUnique(&'static str),
    /// Ref name not acceptable.
    #[error("bad ref name {0:?}")]
    BadRefName(String),
    /// HEAD is not a branch name.
    #[error("head must be a refs/heads/* name")]
    BadHead,
    /// Piece list length disagrees with size.
    #[error("piece count does not match size")]
    PieceCount,
    /// Too many items.
    #[error("too many {0}")]
    TooMany(&'static str),
    /// Same segment listed twice.
    #[error("duplicate segment")]
    DuplicateSegment,
    /// Public segments need addresses; private ones must not publish them.
    #[error("segment addresses do not match visibility")]
    VisibilityMismatch,
    /// Free-text field too long or containing control characters.
    #[error("bad text field {0}")]
    BadText(&'static str),
}

/// Ref namespaces an archive stores: branches, tags, the forge's pull-request
/// heads (`refs/pull/<n>/head`, which keep a pull request's commits after its
/// source branch or fork is gone) and Git notes. `refs/retained/*` (history a
/// push rewound) is carried separately, as retained tips.
pub const ARCHIVED_REF_PREFIXES: [&str; 4] =
    ["refs/heads/", "refs/tags/", "refs/pull/", "refs/notes/"];

/// Git-style ref name check restricted to archived namespaces
/// ([`ARCHIVED_REF_PREFIXES`]) and ASCII.
#[must_use]
pub fn valid_ref_name(name: &str) -> bool {
    let Some(rest) = ARCHIVED_REF_PREFIXES
        .iter()
        .find_map(|p| name.strip_prefix(p))
    else {
        return false;
    };
    if rest.is_empty() || name.len() > 255 {
        return false;
    }
    let bad_char = |c: char| !c.is_ascii() || c.is_ascii_control() || " ~^:?*[\\".contains(c);
    if name.chars().any(bad_char)
        || name.contains("..")
        || name.contains("//")
        || name.contains("@{")
    {
        return false;
    }
    if name.ends_with('/') || name.ends_with('.') {
        return false;
    }
    // Per component, as `git check-ref-format`: no empty, leading-dot or `.lock` parts.
    rest.split('/')
        .all(|c| !c.is_empty() && !c.starts_with('.') && !c.ends_with(".lock"))
}

fn sorted_unique<T: Ord>(items: &[T]) -> bool {
    items.windows(2).all(|w| matches!(w, [a, b] if a < b))
}

fn text_ok(text: &str, max: usize) -> bool {
    !text.is_empty() && text.len() <= max && !text.chars().any(char::is_control)
}

impl Manifest {
    /// Check every structural invariant.
    ///
    /// # Errors
    /// The first [`ManifestError`] found.
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.schema != SCHEMA {
            return Err(ManifestError::Unsupported("schema"));
        }
        if self.object_format != "sha1" {
            return Err(ManifestError::Unsupported("object_format"));
        }
        if self.version == 0 || self.version > MAX_SAFE_INTEGER {
            return Err(ManifestError::OutOfRange("version"));
        }
        if self.epoch != 1 {
            // Reserved: chain continuation after DB loss is not supported.
            return Err(ManifestError::Unsupported("epoch"));
        }
        if self.created_at > MAX_SAFE_INTEGER {
            return Err(ManifestError::OutOfRange("created_at"));
        }
        if self.forge.repo_id > MAX_SAFE_INTEGER {
            return Err(ManifestError::OutOfRange("repo_id"));
        }
        if !text_ok(&self.forge.instance, 128) {
            return Err(ManifestError::BadText("forge.instance"));
        }
        if !text_ok(&self.forge.full_name, MAX_FULL_NAME_BYTES) {
            return Err(ManifestError::BadText("forge.full_name"));
        }
        if (self.version == 1) != self.prev.is_none() {
            return Err(ManifestError::PrevMismatch);
        }
        self.validate_refs()?;
        self.validate_segments()
    }

    fn validate_refs(&self) -> Result<(), ManifestError> {
        if self.refs.len() > MAX_REFS {
            return Err(ManifestError::TooMany("refs"));
        }
        let names: Vec<&str> = self.refs.iter().map(|r| r.name.as_str()).collect();
        if !sorted_unique(&names) {
            return Err(ManifestError::RefsNotSorted);
        }
        if let Some(bad) = names.iter().find(|n| !valid_ref_name(n)) {
            return Err(ManifestError::BadRefName((*bad).to_string()));
        }
        if !self.head.starts_with("refs/heads/") || !valid_ref_name(&self.head) {
            return Err(ManifestError::BadHead);
        }
        Ok(())
    }

    fn validate_segments(&self) -> Result<(), ManifestError> {
        if self.segments.len() > MAX_SEGMENTS {
            return Err(ManifestError::TooMany("segments"));
        }
        let mut shas: Vec<Digest> = self.segments.iter().map(|s| s.sha256).collect();
        shas.sort();
        if !sorted_unique(&shas) {
            return Err(ManifestError::DuplicateSegment);
        }
        for seg in &self.segments {
            if seg.size == 0 || seg.size > MAX_SEGMENT_BYTES {
                return Err(ManifestError::OutOfRange("segment.size"));
            }
            if seg.piece_size != PIECE_SIZE {
                return Err(ManifestError::Unsupported("piece_size"));
            }
            if seg.pieces.len() as u64 != piece_count(seg.size, seg.piece_size) {
                return Err(ManifestError::PieceCount);
            }
            if !sorted_unique(&seg.tips) {
                return Err(ManifestError::NotSortedUnique("tips"));
            }
            if !sorted_unique(&seg.prerequisites) {
                return Err(ManifestError::NotSortedUnique("prerequisites"));
            }
            let published = seg.autonomi.is_some();
            let should = self.forge.visibility == Visibility::Public;
            if published != should {
                return Err(ManifestError::VisibilityMismatch);
            }
        }
        Ok(())
    }

    /// Tips of every segment (the exclusion set for the next segment).
    #[must_use]
    pub fn archived_tips(&self) -> Vec<Oid> {
        let mut tips: Vec<Oid> = self
            .segments
            .iter()
            .flat_map(|s| s.tips.iter().cloned())
            .collect();
        tips.sort();
        tips.dedup();
        tips
    }
}
