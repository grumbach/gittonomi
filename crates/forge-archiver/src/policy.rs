//! How an archive's complete history is cut into segments: every push is
//! archived as it comes; the segment target (the granularity a
//! repository admin sets in the archive UI, 1 to 256, the manifest limit by
//! default) only decides where checkpoints and compactions fall.
//!
//! `archive.db` may hold policies written by earlier versions: the
//! ref-selecting `{"branches","tags"}` shape and the granularity shape with
//! `cadence_secs` and `triggers`. Both are read; only `max_segments` (if any)
//! is kept. Neither can leave a ref out or delay a push any more.

use serde::{Deserialize, Serialize};

/// Fewest segments a version may list (1 = every new segment is a checkpoint).
pub const MIN_SEGMENTS: u32 = 1;
/// Most segments a version may list (the manifest limit).
pub const MAX_SEGMENTS: u32 = 256;

/// The segment target of one archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivePolicy {
    /// A target for the segments a version lists: a version that would list
    /// more is written as one checkpoint (or preceded by a compaction).
    pub max_segments: u32,
}

impl Default for ArchivePolicy {
    /// Checkpoints only at the manifest limit.
    fn default() -> Self {
        Self {
            max_segments: MAX_SEGMENTS,
        }
    }
}

/// A policy that cannot be stored.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("archive policy: {0}")]
pub struct PolicyError(pub String);

impl ArchivePolicy {
    /// Parse what `archive.db` holds, whatever version wrote it: only
    /// `max_segments` is kept (the default when absent or out of bounds).
    ///
    /// # Errors
    /// Text that is not a JSON object.
    pub fn from_stored(text: &str) -> Result<Self, String> {
        let v: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let map = v.as_object().ok_or("a stored policy is an object")?;
        let max_segments = map
            .get("max_segments")
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| (MIN_SEGMENTS..=MAX_SEGMENTS).contains(n))
            .unwrap_or(MAX_SEGMENTS);
        Ok(Self { max_segments })
    }

    /// Check the bound.
    ///
    /// # Errors
    /// `max_segments` outside [`MIN_SEGMENTS`]..=[`MAX_SEGMENTS`].
    pub fn validate(&self) -> Result<(), PolicyError> {
        if (MIN_SEGMENTS..=MAX_SEGMENTS).contains(&self.max_segments) {
            Ok(())
        } else {
            Err(PolicyError(format!(
                "segments per version: {MIN_SEGMENTS} to {MAX_SEGMENTS}"
            )))
        }
    }

    /// The default target.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policies_of_every_earlier_version_parse_and_keep_only_the_target() {
        let legacy = r#"{"branches":{"mode":"none"},"tags":{"mode":"only","patterns":["v*"]}}"#;
        assert_eq!(
            ArchivePolicy::from_stored(legacy),
            Ok(ArchivePolicy::default())
        );
        let granularity = r#"{"cadence_secs":300,"triggers":{"branches":{"mode":"none"},"tags":{"mode":"all"}},"max_segments":16}"#;
        assert_eq!(
            ArchivePolicy::from_stored(granularity),
            Ok(ArchivePolicy { max_segments: 16 })
        );
        assert_eq!(
            ArchivePolicy::from_stored(r#"{"max_segments":0}"#),
            Ok(ArchivePolicy::default())
        );
        assert!(ArchivePolicy::from_stored("[]").is_err());
    }

    #[test]
    fn the_bound_is_enforced_at_both_ends() {
        let at = |max_segments| ArchivePolicy { max_segments }.validate();
        assert!(at(MIN_SEGMENTS).is_ok());
        assert!(at(MAX_SEGMENTS).is_ok());
        assert!(at(MIN_SEGMENTS - 1).is_err());
        assert!(at(MAX_SEGMENTS + 1).is_err());
        assert!(ArchivePolicy::default().is_default());
    }
}
