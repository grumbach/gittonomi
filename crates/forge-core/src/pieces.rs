//! Fixed-size verification pieces of a segment.

use crate::digest::Digest;
use crate::manifest::SegmentDesc;

/// SHA-256 of every `piece_size` slice of `bytes` (the last one may be short).
#[must_use]
pub fn piece_hashes(bytes: &[u8], piece_size: u32) -> Vec<Digest> {
    let size = usize::try_from(piece_size).unwrap_or(usize::MAX).max(1);
    bytes.chunks(size).map(Digest::of).collect()
}

/// Number of pieces a segment of `size` bytes has.
#[must_use]
pub fn piece_count(size: u64, piece_size: u32) -> u64 {
    if piece_size == 0 {
        return 0;
    }
    size.div_ceil(u64::from(piece_size))
}

/// Expected length of piece `index`.
#[must_use]
pub fn piece_len(desc: &SegmentDesc, index: u64) -> Option<u64> {
    let start = index.checked_mul(u64::from(desc.piece_size))?;
    if start >= desc.size {
        return None;
    }
    Some((desc.size - start).min(u64::from(desc.piece_size)))
}

/// Check one piece against the signed piece list.
///
/// # Errors
/// Returns a message for out-of-range indexes, wrong length or wrong hash.
pub fn verify_piece(desc: &SegmentDesc, index: u64, bytes: &[u8]) -> Result<(), String> {
    let expected_len =
        piece_len(desc, index).ok_or_else(|| format!("piece {index} out of range"))?;
    if bytes.len() as u64 != expected_len {
        return Err(format!(
            "piece {index}: length {} != {expected_len}",
            bytes.len()
        ));
    }
    let want = usize::try_from(index)
        .ok()
        .and_then(|i| desc.pieces.get(i))
        .ok_or_else(|| format!("piece {index} has no hash"))?;
    if Digest::of(bytes) == *want {
        Ok(())
    } else {
        Err(format!("piece {index}: hash mismatch"))
    }
}
