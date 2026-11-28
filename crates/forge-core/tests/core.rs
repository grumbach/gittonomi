//! Public contract of forge-core.

use forge_core::archive_id::archive_id;
use forge_core::digest::{Digest, Oid};
use forge_core::envelope::{open_manifest, seal_manifest, EnvelopeError};
use forge_core::keys::ArchiveKey;
use forge_core::manifest::{
    ForgeInfo, Manifest, ManifestError, Prev, RefEntry, SegmentDesc, Visibility, PIECE_SIZE, SCHEMA,
};
use forge_core::pieces::{piece_hashes, verify_piece};
use forge_core::ticket::{issue_ticket, verify_ticket, Role, TicketClaims, TicketError};

fn key(seed: u8) -> ArchiveKey {
    ArchiveKey::from_seed([seed; 32])
}

fn oid(c: char) -> Oid {
    Oid::parse(&c.to_string().repeat(40)).unwrap_or_else(|_| Oid::zero())
}

fn segment(bytes: &[u8], visibility: Visibility) -> SegmentDesc {
    SegmentDesc {
        sha256: Digest::of(bytes),
        size: bytes.len() as u64,
        piece_size: PIECE_SIZE,
        pieces: piece_hashes(bytes, PIECE_SIZE),
        tips: vec![oid('a')],
        prerequisites: vec![],
        autonomi: match visibility {
            Visibility::Public => Some(Digest::of(b"datamap-address")),
            Visibility::Private => None,
        },
    }
}

fn manifest(version: u64, prev: Option<Prev>) -> Manifest {
    let id = archive_id("forge-instance-1", 7);
    Manifest {
        schema: SCHEMA.to_string(),
        archive_id: id,
        forge: ForgeInfo {
            instance: "forge-instance-1".to_string(),
            repo_id: 7,
            full_name: "alice/demo".to_string(),
            visibility: Visibility::Public,
        },
        epoch: 1,
        version,
        prev,
        created_at: 1_700_000_000,
        object_format: "sha1".to_string(),
        head: "refs/heads/main".to_string(),
        refs: vec![
            RefEntry {
                name: "refs/heads/main".to_string(),
                oid: oid('a'),
            },
            RefEntry {
                name: "refs/tags/v1.0".to_string(),
                oid: oid('b'),
            },
        ],
        segments: vec![segment(&vec![7u8; 200_000], Visibility::Public)],
    }
}

// ---------- archive id ----------

#[test]
fn archive_id_depends_on_instance_and_stable_repo_id_only() {
    assert_eq!(archive_id("i1", 7), archive_id("i1", 7));
    assert_ne!(
        archive_id("i1", 7),
        archive_id("i1", 8),
        "name reuse => new forge id => new archive"
    );
    assert_ne!(archive_id("i1", 7), archive_id("i2", 7));
}

// ---------- manifest validation ----------

#[test]
fn valid_manifest_passes_validation() {
    assert_eq!(manifest(1, None).validate(), Ok(()));
}

#[test]
fn version_one_has_no_prev_and_later_versions_need_one() {
    let mut m = manifest(2, None);
    assert_eq!(m.validate(), Err(ManifestError::PrevMismatch));
    m = manifest(
        1,
        Some(Prev {
            sha256: Digest::of(b"x"),
            autonomi: None,
        }),
    );
    assert_eq!(m.validate(), Err(ManifestError::PrevMismatch));
}

#[test]
fn piece_count_must_match_size() {
    let mut m = manifest(1, None);
    if let Some(seg) = m.segments.first_mut() {
        seg.pieces.pop();
    }
    assert_eq!(m.validate(), Err(ManifestError::PieceCount));
}

#[test]
fn refs_must_be_sorted_unique_and_well_formed() {
    let mut m = manifest(1, None);
    m.refs.reverse();
    assert_eq!(m.validate(), Err(ManifestError::RefsNotSorted));
    let mut m = manifest(1, None);
    m.refs.push(RefEntry {
        name: "refs/tags/v1.0".to_string(),
        oid: oid('c'),
    });
    assert_eq!(m.validate(), Err(ManifestError::RefsNotSorted));
    let mut m = manifest(1, None);
    if let Some(r) = m.refs.first_mut() {
        r.name = "refs/heads/bad name".to_string();
    }
    assert!(matches!(m.validate(), Err(ManifestError::BadRefName(_))));
    let mut m = manifest(1, None);
    if let Some(r) = m.refs.first_mut() {
        r.name = "refs/meta/config".to_string();
    }
    assert!(
        matches!(m.validate(), Err(ManifestError::BadRefName(_))),
        "only the archived namespaces (heads, tags, pull, notes)"
    );
    for name in ["refs/notes/commits", "refs/pull/7/head"] {
        let mut m = manifest(1, None);
        m.refs = vec![RefEntry {
            name: name.to_string(),
            oid: oid('a'),
        }];
        assert!(
            !matches!(m.validate(), Err(ManifestError::BadRefName(_))),
            "{name} is an archived namespace"
        );
    }
}

#[test]
fn head_must_be_a_branch_name_but_may_be_unborn() {
    let mut m = manifest(1, None);
    m.head = "refs/heads/not-yet-created".to_string();
    assert_eq!(m.validate(), Ok(()), "unborn default branch is legal");
    m.head = "refs/tags/v1.0".to_string();
    assert_eq!(m.validate(), Err(ManifestError::BadHead));
    m.head = "refs/heads/x.lock".to_string();
    assert_eq!(m.validate(), Err(ManifestError::BadHead));
}

#[test]
fn every_ref_component_follows_check_ref_format() {
    for bad in [
        "refs/heads/foo.lock/bar",
        "refs/heads/.hidden/x",
        "refs/heads/a//b",
        "refs/heads/a..b",
        "refs/heads/x@{1}",
        "refs/heads/end.",
    ] {
        let mut m = manifest(1, None);
        if let Some(r) = m.refs.first_mut() {
            r.name = bad.to_string();
        }
        let res = m.validate();
        assert!(
            matches!(
                res,
                Err(ManifestError::BadRefName(_)) | Err(ManifestError::RefsNotSorted)
            ),
            "{bad}: {res:?}"
        );
    }
}

#[test]
fn integers_beyond_javascript_safe_range_are_rejected() {
    let mut m = manifest(1, None);
    m.version = 1 << 53;
    m.prev = Some(Prev {
        sha256: Digest::of(b"x"),
        autonomi: None,
    });
    assert_eq!(m.validate(), Err(ManifestError::OutOfRange("version")));
}

#[test]
fn public_segments_need_an_address_and_private_ones_must_not_publish_one() {
    let mut m = manifest(1, None);
    if let Some(seg) = m.segments.first_mut() {
        seg.autonomi = None;
    }
    assert_eq!(m.validate(), Err(ManifestError::VisibilityMismatch));
    let mut m = manifest(1, None);
    m.forge.visibility = Visibility::Private;
    assert_eq!(m.validate(), Err(ManifestError::VisibilityMismatch));
}

#[test]
fn limits_are_enforced() {
    let mut m = manifest(1, None);
    let seg = m.segments.first().cloned();
    if let Some(seg) = seg {
        m.segments = vec![seg; 257];
    }
    assert_eq!(m.validate(), Err(ManifestError::TooMany("segments")));

    let mut m = manifest(1, None);
    m.refs = (0..10_001)
        .map(|i| RefEntry {
            name: format!("refs/tags/t{i:06}"),
            oid: oid('a'),
        })
        .collect();
    assert_eq!(m.validate(), Err(ManifestError::TooMany("refs")));

    let mut m = manifest(1, None);
    if let Some(s) = m.segments.first_mut() {
        s.size = 64 * 1024 * 1024 + 1;
    }
    assert_eq!(m.validate(), Err(ManifestError::OutOfRange("segment.size")));

    let mut m = manifest(1, None);
    if let Some(s) = m.segments.first_mut() {
        s.size = 0;
    }
    assert_eq!(m.validate(), Err(ManifestError::OutOfRange("segment.size")));

    let mut m = manifest(1, None);
    if let Some(s) = m.segments.first_mut() {
        s.piece_size = 32 * 1024;
    }
    assert_eq!(m.validate(), Err(ManifestError::Unsupported("piece_size")));

    let mut m = manifest(1, None);
    m.forge.full_name = "x".repeat(201);
    assert_eq!(m.validate(), Err(ManifestError::BadText("forge.full_name")));
    m.forge.full_name = format!("alice/{}bell", char::from(7));
    assert_eq!(m.validate(), Err(ManifestError::BadText("forge.full_name")));

    let mut m = manifest(1, None);
    m.forge.instance = "i".repeat(129);
    assert_eq!(m.validate(), Err(ManifestError::BadText("forge.instance")));

    let mut m = manifest(1, None);
    m.created_at = 1 << 53;
    assert_eq!(m.validate(), Err(ManifestError::OutOfRange("created_at")));

    let mut m = manifest(1, None);
    m.forge.repo_id = 1 << 53;
    assert_eq!(m.validate(), Err(ManifestError::OutOfRange("repo_id")));

    let mut m = manifest(1, None);
    let dup = m.segments.first().cloned();
    m.segments.extend(dup);
    assert_eq!(m.validate(), Err(ManifestError::DuplicateSegment));

    let mut m = manifest(1, None);
    if let Some(s) = m.segments.first_mut() {
        s.tips = vec![oid('b'), oid('a')];
    }
    assert_eq!(m.validate(), Err(ManifestError::NotSortedUnique("tips")));
}

#[test]
fn oversized_payload_is_refused_when_sealing() {
    let k = key(1);
    let mut m = manifest(1, None);
    // 100 segments x 1024 piece hashes is a valid manifest above the 4 MiB payload cap.
    m.segments = (0..100u32)
        .map(|i| SegmentDesc {
            sha256: Digest::of(&i.to_be_bytes()),
            size: 64 * 1024 * 1024,
            piece_size: PIECE_SIZE,
            pieces: vec![Digest::of(b"p"); 1024],
            tips: vec![oid('a')],
            prerequisites: vec![],
            autonomi: Some(Digest::of(b"addr")),
        })
        .collect();
    assert_eq!(m.validate(), Ok(()));
    assert_eq!(seal_manifest(&k, &m).err(), Some(EnvelopeError::TooLarge));
}

#[test]
fn only_sha1_object_format_is_supported() {
    let mut m = manifest(1, None);
    m.object_format = "sha256".to_string();
    assert_eq!(
        m.validate(),
        Err(ManifestError::Unsupported("object_format"))
    );
}

// ---------- envelope ----------

#[test]
fn sealed_manifest_opens_with_the_trusted_key() {
    let k = key(1);
    let m = manifest(1, None);
    let sealed = seal_manifest(&k, &m).unwrap_or_default();
    let opened = open_manifest(&sealed, &k.public(), &m.archive_id);
    assert_eq!(opened.map(|v| v.manifest), Ok(m));
}

#[test]
fn tampered_payload_fails_signature() {
    let k = key(1);
    let m = manifest(1, None);
    let sealed = seal_manifest(&k, &m).unwrap_or_default();
    let mut env: serde_json::Value = serde_json::from_slice(&sealed).unwrap_or_default();
    let payload = env
        .get("payload_b64")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let mut raw = forge_core::envelope::b64_decode(&payload).unwrap_or_default();
    if let Some(byte) = raw.iter_mut().find(|b| **b == b'7') {
        *byte = b'8';
    }
    if let Some(slot) = env.get_mut("payload_b64") {
        *slot = serde_json::Value::String(forge_core::envelope::b64_encode(&raw));
    }
    let tampered = serde_json::to_vec(&env).unwrap_or_default();
    assert_eq!(
        open_manifest(&tampered, &k.public(), &m.archive_id).err(),
        Some(EnvelopeError::BadSignature)
    );
}

#[test]
fn other_key_is_rejected() {
    let m = manifest(1, None);
    let sealed = seal_manifest(&key(1), &m).unwrap_or_default();
    assert_eq!(
        open_manifest(&sealed, &key(2).public(), &m.archive_id).err(),
        Some(EnvelopeError::UnknownKey)
    );
}

#[test]
fn manifest_for_another_archive_is_rejected() {
    let k = key(1);
    let m = manifest(1, None);
    let sealed = seal_manifest(&k, &m).unwrap_or_default();
    let other = archive_id("forge-instance-1", 99);
    assert_eq!(
        open_manifest(&sealed, &k.public(), &other).err(),
        Some(EnvelopeError::WrongArchive)
    );
}

#[test]
fn ticket_signature_cannot_be_replayed_as_a_manifest() {
    // Same key, same bytes, different domain: must not verify.
    let k = key(1);
    let m = manifest(1, None);
    let payload = serde_json::to_vec(&m).unwrap_or_default();
    let sig = k.sign_domain(forge_core::envelope::DOMAIN_TICKET, &payload);
    let env = serde_json::json!({
        "payload_b64": forge_core::envelope::b64_encode(&payload),
        "alg": "ed25519",
        "key_id": k.key_id(),
        "sig_b64": forge_core::envelope::b64_encode(&sig),
    });
    let bytes = serde_json::to_vec(&env).unwrap_or_default();
    assert_eq!(
        open_manifest(&bytes, &k.public(), &m.archive_id).err(),
        Some(EnvelopeError::BadSignature)
    );
}

#[test]
fn validly_signed_but_malformed_payloads_are_rejected() {
    let k = key(1);
    let m = manifest(1, None);
    let good = String::from_utf8(serde_json::to_vec(&m).unwrap_or_default()).unwrap_or_default();
    let cases = [
        // duplicate key
        good.replacen("\"epoch\":1", "\"epoch\":1,\"epoch\":2", 1),
        // unknown field
        good.replacen("\"epoch\":1", "\"epoch\":1,\"extra\":true", 1),
        // integer beyond 2^53
        good.replacen(
            "\"created_at\":1700000000",
            "\"created_at\":9007199254740993",
            1,
        ),
        // trailing garbage
        format!("{good}x"),
        // non-canonical whitespace (payload must equal its canonical re-serialization)
        good.replacen(",", ", ", 1),
    ];
    for payload in cases {
        let sig = k.sign_domain(forge_core::envelope::DOMAIN_MANIFEST, payload.as_bytes());
        let env = serde_json::json!({
            "payload_b64": forge_core::envelope::b64_encode(payload.as_bytes()),
            "alg": "ed25519",
            "key_id": k.key_id(),
            "sig_b64": forge_core::envelope::b64_encode(&sig),
        });
        let bytes = serde_json::to_vec(&env).unwrap_or_default();
        let res = open_manifest(&bytes, &k.public(), &m.archive_id);
        assert!(
            matches!(res, Err(EnvelopeError::Malformed(_))),
            "payload {payload:.60} => {res:?}"
        );
    }
}

#[test]
fn unknown_envelope_alg_and_oversize_are_rejected() {
    let k = key(1);
    let m = manifest(1, None);
    let sealed = seal_manifest(&k, &m).unwrap_or_default();
    let mut env: serde_json::Value = serde_json::from_slice(&sealed).unwrap_or_default();
    if let Some(slot) = env.get_mut("alg") {
        *slot = serde_json::Value::String("none".to_string());
    }
    let bytes = serde_json::to_vec(&env).unwrap_or_default();
    assert_eq!(
        open_manifest(&bytes, &k.public(), &m.archive_id).err(),
        Some(EnvelopeError::UnsupportedAlg)
    );
    let huge = vec![b' '; 7 * 1024 * 1024];
    assert_eq!(
        open_manifest(&huge, &k.public(), &m.archive_id).err(),
        Some(EnvelopeError::TooLarge)
    );
}

// ---------- pieces ----------

#[test]
fn pieces_cover_the_segment_and_detect_corruption() {
    let bytes: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let hashes = piece_hashes(&bytes, PIECE_SIZE);
    assert_eq!(hashes.len(), 4);
    let desc = SegmentDesc {
        sha256: Digest::of(&bytes),
        size: bytes.len() as u64,
        piece_size: PIECE_SIZE,
        pieces: hashes,
        tips: vec![],
        prerequisites: vec![],
        autonomi: None,
    };
    let piece3 = bytes.get(3 * 65536..).unwrap_or_default();
    assert!(verify_piece(&desc, 3, piece3).is_ok());
    let mut bad = piece3.to_vec();
    if let Some(b) = bad.first_mut() {
        *b ^= 1;
    }
    assert!(verify_piece(&desc, 3, &bad).is_err());
    assert!(
        verify_piece(&desc, 4, piece3).is_err(),
        "index out of range"
    );
}

// ---------- tickets ----------

fn claims(exp: u64) -> TicketClaims {
    TicketClaims {
        archive_id: archive_id("i", 1),
        segments: vec![Digest::of(b"s1")],
        holder_pub: "11".repeat(32),
        session: "sess-1".to_string(),
        role: Role::Fetch,
        iat: 1000,
        exp,
    }
}

#[test]
fn ticket_round_trip_and_checks() {
    let k = key(3);
    let t = issue_ticket(&k, &claims(1100)).unwrap_or_default();
    let ok = verify_ticket(
        &t,
        &k.public(),
        1050,
        &archive_id("i", 1),
        &Digest::of(b"s1"),
    );
    assert!(ok.is_ok());
    assert_eq!(
        verify_ticket(
            &t,
            &k.public(),
            1101,
            &archive_id("i", 1),
            &Digest::of(b"s1")
        )
        .err(),
        Some(TicketError::Expired)
    );
    assert_eq!(
        verify_ticket(
            &t,
            &k.public(),
            1050,
            &archive_id("i", 2),
            &Digest::of(b"s1")
        )
        .err(),
        Some(TicketError::WrongArchive)
    );
    assert_eq!(
        verify_ticket(
            &t,
            &k.public(),
            1050,
            &archive_id("i", 1),
            &Digest::of(b"s2")
        )
        .err(),
        Some(TicketError::SegmentNotCovered)
    );
    assert_eq!(
        verify_ticket(
            &t,
            &key(4).public(),
            1050,
            &archive_id("i", 1),
            &Digest::of(b"s1")
        )
        .err(),
        Some(TicketError::BadSignature)
    );
}

#[test]
fn ticket_ttl_is_capped() {
    let k = key(3);
    assert_eq!(
        issue_ticket(&k, &claims(1000 + 121)).err(),
        Some(TicketError::TtlTooLong)
    );
}

#[test]
fn manifest_signature_cannot_be_replayed_as_a_ticket() {
    let k = key(3);
    let payload = serde_json::to_vec(&claims(1100)).unwrap_or_default();
    let sig = k.sign_domain(forge_core::envelope::DOMAIN_MANIFEST, &payload);
    let env = serde_json::json!({
        "payload_b64": forge_core::envelope::b64_encode(&payload),
        "alg": "ed25519",
        "key_id": k.key_id(),
        "sig_b64": forge_core::envelope::b64_encode(&sig),
    });
    let bytes = serde_json::to_vec(&env).unwrap_or_default();
    assert_eq!(
        verify_ticket(
            &bytes,
            &k.public(),
            1050,
            &archive_id("i", 1),
            &Digest::of(b"s1")
        )
        .err(),
        Some(TicketError::BadSignature)
    );
}

#[test]
fn epoch_is_reserved_at_one() {
    let mut m = manifest(1, None);
    m.epoch = 2;
    assert_eq!(m.validate(), Err(ManifestError::Unsupported("epoch")));
}

/// Threat 23: the signed `schema` names the format; an unknown version is
/// refused even when validly signed.
#[test]
fn unknown_schema_versions_are_rejected() {
    let k = key(1);
    let mut m = manifest(1, None);
    m.schema = "autonomi-forge/manifest/v2".to_string();
    assert!(m.validate().is_err(), "v2 schema must not validate");
    let payload = forge_core::envelope::canonical(&m).unwrap_or_default();
    let sealed =
        forge_core::envelope::seal_payload(&k, forge_core::envelope::DOMAIN_MANIFEST, &payload)
            .unwrap_or_default();
    let opened = forge_core::envelope::open_manifest(&sealed, &k.public(), &m.archive_id);
    assert!(
        matches!(
            opened,
            Err(forge_core::envelope::EnvelopeError::Malformed(_))
        ),
        "{opened:?}"
    );
}
