//! Mandatory sealing of private segments.

use forge_core::archive_id::archive_id;
use forge_core::digest::Digest;
use forge_core::private::{open_private, seal_private, PrivateError, PrivateKey, STORED_MAGIC};

fn plaintext() -> Vec<u8> {
    b"# v2 git bundle\nsecret history".repeat(100)
}

#[test]
fn round_trip_and_format() {
    let key = PrivateKey::from_bytes([7; 32]);
    let archive = archive_id("i", 1);
    let pt = plaintext();
    let sha = Digest::of(&pt);
    let stored = seal_private(&key, &archive, &sha, &pt)
        .map(|b| b.into_bytes())
        .unwrap_or_default();
    assert_eq!(stored.get(..4), Some(STORED_MAGIC.as_slice()));
    assert_eq!(stored.len(), 4 + 24 + pt.len() + 16);
    assert_ne!(
        Digest::of(&stored),
        sha,
        "stored_sha256 differs from segment_sha256"
    );
    assert_eq!(open_private(&key, &archive, &sha, &stored), Ok(pt));
}

#[test]
fn same_plaintext_never_yields_the_same_stored_bytes() {
    let pt = plaintext();
    let sha = Digest::of(&pt);
    let key = PrivateKey::from_bytes([7; 32]);
    let a = seal_private(&key, &archive_id("i", 1), &sha, &pt)
        .map(|b| b.into_bytes())
        .unwrap_or_default();
    let b = seal_private(&key, &archive_id("i", 1), &sha, &pt)
        .map(|b| b.into_bytes())
        .unwrap_or_default();
    let c = seal_private(
        &PrivateKey::from_bytes([8; 32]),
        &archive_id("i", 2),
        &sha,
        &pt,
    )
    .map(|b| b.into_bytes())
    .unwrap_or_default();
    assert_ne!(a, b, "random nonce");
    assert_ne!(a, c);
    assert!(
        !a.windows(32).any(|w| pt.windows(32).next() == Some(w)),
        "no plaintext run leaks into stored bytes"
    );
}

#[test]
fn any_tampering_or_wrong_context_fails() {
    let key = PrivateKey::from_bytes([7; 32]);
    let archive = archive_id("i", 1);
    let pt = plaintext();
    let sha = Digest::of(&pt);
    let stored = seal_private(&key, &archive, &sha, &pt)
        .map(|b| b.into_bytes())
        .unwrap_or_default();
    for pos in [5usize, 4 + 24 + 3, stored.len() - 1] {
        let mut bad = stored.clone();
        if let Some(b) = bad.get_mut(pos) {
            *b ^= 0x80;
        }
        assert_eq!(
            open_private(&key, &archive, &sha, &bad),
            Err(PrivateError::Authentication),
            "byte {pos}"
        );
    }
    assert_eq!(
        open_private(&key, &archive_id("i", 2), &sha, &stored),
        Err(PrivateError::Authentication),
        "wrong archive AAD"
    );
    assert_eq!(
        open_private(&key, &archive, &Digest::of(b"other"), &stored),
        Err(PrivateError::Authentication),
        "wrong segment AAD"
    );
    assert_eq!(
        open_private(&PrivateKey::from_bytes([9; 32]), &archive, &sha, &stored),
        Err(PrivateError::Authentication)
    );
    assert_eq!(
        open_private(&key, &archive, &sha, b"AFP1short"),
        Err(PrivateError::Format)
    );
    assert_eq!(
        open_private(&key, &archive, &sha, &plaintext()),
        Err(PrivateError::Format),
        "plaintext is not a stored blob"
    );
}

#[test]
fn sealing_requires_the_declared_plaintext_hash() {
    let key = PrivateKey::from_bytes([7; 32]);
    let pt = plaintext();
    assert_eq!(
        seal_private(&key, &archive_id("i", 1), &Digest::of(b"wrong"), &pt),
        Err(PrivateError::HashMismatch)
    );
}
