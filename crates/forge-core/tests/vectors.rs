//! J-vectors: Rust-generated cross-language test vectors for the browser verifier.
//! `web/tests/vectors.json` is golden; regenerate with `UPDATE_VECTORS=1`.

use forge_core::archive_id::archive_id;
use forge_core::digest::{Digest, Oid};
use forge_core::envelope::{
    b64_encode, canonical, open_manifest, seal_manifest, seal_payload, EnvelopeError,
    DOMAIN_MANIFEST, DOMAIN_TICKET,
};
use forge_core::keys::ArchiveKey;
use forge_core::manifest::{
    ForgeInfo, Manifest, RefEntry, SegmentDesc, Visibility, PIECE_SIZE, SCHEMA,
};
use forge_core::pieces::piece_hashes;
use forge_core::ticket::{issue_ticket, verify_ticket, Role, TicketClaims};
use serde_json::{json, Value};

#[allow(clippy::panic)]
fn fail(msg: &str) -> ! {
    panic!("{msg}")
}

fn oid(c: char) -> Oid {
    Oid::parse(&c.to_string().repeat(40)).unwrap_or_else(|_| Oid::zero())
}

fn manifest() -> Manifest {
    let bytes = vec![3u8; 70_000];
    Manifest {
        schema: SCHEMA.to_string(),
        archive_id: archive_id("vectors", 1),
        forge: ForgeInfo {
            instance: "vectors".to_string(),
            repo_id: 1,
            full_name: "alice/demo".to_string(),
            visibility: Visibility::Public,
        },
        epoch: 1,
        version: 2,
        prev: Some(forge_core::manifest::Prev {
            sha256: Digest::of(b"v1"),
            autonomi: Some(Digest::of(b"addr1")),
        }),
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
        segments: vec![SegmentDesc {
            sha256: Digest::of(&bytes),
            size: bytes.len() as u64,
            piece_size: PIECE_SIZE,
            pieces: piece_hashes(&bytes, PIECE_SIZE),
            tips: vec![oid('a')],
            prerequisites: vec![],
            autonomi: Some(Digest::of(b"seg-addr")),
        }],
    }
}

fn env_with(key: &ArchiveKey, domain: &[u8], payload: &str) -> Value {
    serde_json::from_slice(&env_text(key, domain, payload).into_bytes()).unwrap_or_default()
}

/// Exact envelope text (for cases whose bytes matter, e.g. duplicate fields).
fn env_text(key: &ArchiveKey, domain: &[u8], payload: &str) -> String {
    String::from_utf8(seal_payload(key, domain, payload.as_bytes()).unwrap_or_default())
        .unwrap_or_default()
}

fn canonical_text<T: serde::Serialize>(v: &T) -> String {
    String::from_utf8(canonical(v).unwrap_or_default()).unwrap_or_default()
}

/// A manifest with other forge texts, signed without validation.
fn with_forge_text(key: &ArchiveKey, m: &Manifest, instance: &str, full_name: &str) -> Value {
    let mut bad = m.clone();
    bad.forge.instance = instance.to_string();
    bad.forge.full_name = full_name.to_string();
    env_with(key, DOMAIN_MANIFEST, &canonical_text(&bad))
}

/// Raw-text edits of an envelope.
fn edit(text: &str, from: &str, to: &str) -> String {
    assert!(text.contains(from), "{from} not in {text}");
    text.replacen(from, to, 1)
}

fn sig_unpadded(text: &str) -> String {
    let v: Value = serde_json::from_str(text).unwrap_or_default();
    let sig = v
        .get("sig_b64")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    assert!(sig.ends_with("=="), "64-byte signatures are padded");
    edit(text, &sig, sig.trim_end_matches('='))
}

fn build() -> Value {
    let key = ArchiveKey::from_seed([11; 32]);
    let other = ArchiveKey::from_seed([12; 32]);
    let m = manifest();
    let good = String::from_utf8(canonical(&m).unwrap_or_default()).unwrap_or_default();
    let sealed: Value =
        serde_json::from_slice(&seal_manifest(&key, &m).unwrap_or_default()).unwrap_or_default();
    let mut tampered = sealed.clone();
    if let Some(Value::String(p)) = tampered.get_mut("payload_b64") {
        let mut raw = forge_core::envelope::b64_decode(p).unwrap_or_default();
        if let Some(b) = raw.iter_mut().find(|b| **b == b'2') {
            *b = b'3';
        }
        *p = b64_encode(&raw);
    }
    let mut bad = m.clone();
    if let Some(seg) = bad.segments.first_mut() {
        seg.pieces.pop();
    }
    let bad_pieces = env_with(
        &key,
        DOMAIN_MANIFEST,
        &String::from_utf8(canonical(&bad).unwrap_or_default()).unwrap_or_default(),
    );
    let mut cases = vec![
        json!({"name": "valid", "envelope": sealed, "expect": "ok"}),
        json!({"name": "tampered_payload", "envelope": tampered, "expect": "bad_signature"}),
        json!({"name": "other_key", "envelope": serde_json::from_slice::<Value>(&seal_manifest(&other, &m).unwrap_or_default()).unwrap_or_default(), "expect": "unknown_key"}),
        json!({"name": "ticket_domain", "envelope": env_with(&key, DOMAIN_TICKET, &good), "expect": "bad_signature"}),
        json!({"name": "non_canonical_space", "envelope": env_with(&key, DOMAIN_MANIFEST, &good.replacen(',', ", ", 1)), "expect": "malformed"}),
        json!({"name": "duplicate_key", "envelope": env_with(&key, DOMAIN_MANIFEST, &good.replacen("\"epoch\":1", "\"epoch\":1,\"epoch\":1", 1)), "expect": "malformed"}),
        json!({"name": "unknown_field", "envelope": env_with(&key, DOMAIN_MANIFEST, &good.replacen("\"epoch\":1", "\"epoch\":1,\"x\":1", 1)), "expect": "malformed"}),
        json!({"name": "beyond_2_53", "envelope": env_with(&key, DOMAIN_MANIFEST, &good.replacen("\"created_at\":1700000000", "\"created_at\":9007199254740993", 1)), "expect": "malformed"}),
        json!({"name": "bad_piece_count", "envelope": bad_pieces, "expect": "malformed"}),
    ];
    let wrong_archive = archive_id("vectors", 2);
    cases.push(json!({"name": "wrong_archive", "envelope": sealed, "archive_id": wrong_archive.to_hex(), "expect": "wrong_archive"}));
    let sealed_text =
        String::from_utf8(seal_manifest(&key, &m).unwrap_or_default()).unwrap_or_default();
    cases.extend([
        json!({"name": "envelope_duplicate_field", "envelope_text": edit(&sealed_text, "\"alg\":\"ed25519\"", "\"alg\":\"ed25519\",\"alg\":\"ed25519\""), "expect": "malformed"}),
        json!({"name": "envelope_alg_not_string", "envelope_text": edit(&sealed_text, "\"alg\":\"ed25519\"", "\"alg\":1"), "expect": "malformed"}),
        json!({"name": "envelope_sig_unpadded", "envelope_text": sig_unpadded(&sealed_text), "expect": "malformed"}),
        json!({"name": "instance_c0_control", "envelope": with_forge_text(&key, &m, "vec\u{7}tors", "alice/demo"), "expect": "malformed"}),
        json!({"name": "instance_c1_control", "envelope": with_forge_text(&key, &m, "vec\u{85}tors", "alice/demo"), "expect": "malformed"}),
        json!({"name": "instance_over_128_bytes", "envelope": with_forge_text(&key, &m, &"\u{e9}".repeat(65), "alice/demo"), "expect": "malformed"}),
        json!({"name": "full_name_over_200_bytes", "envelope": with_forge_text(&key, &m, "vectors", &format!("alice/{}", "\u{e9}".repeat(100))), "expect": "malformed"}),
        json!({"name": "instance_at_128_bytes", "envelope": with_forge_text(&key, &m, &"\u{e9}".repeat(64), "alice/demo"), "expect": "ok"}),
        json!({"name": "unknown_schema_version", "envelope": env_with(&key, DOMAIN_MANIFEST, &good.replacen("autonomi-forge/manifest/v1", "autonomi-forge/manifest/v2", 1)), "expect": "malformed"}),
    ]);
    let claims = TicketClaims {
        archive_id: m.archive_id,
        segments: m.segments.iter().map(|s| s.sha256).collect(),
        holder_pub: "22".repeat(32),
        session: "s".to_string(),
        role: Role::Seed,
        iat: 1_700_000_000,
        exp: 1_700_000_100,
    };
    let ticket: Value = serde_json::from_slice(&issue_ticket(&key, &claims).unwrap_or_default())
        .unwrap_or_default();
    let good_claims = canonical_text(&claims);
    let signed = |payload: &str| env_text(&key, DOMAIN_TICKET, payload);
    let variant = |f: &dyn Fn(&mut TicketClaims)| {
        let mut c = claims.clone();
        f(&mut c);
        signed(&canonical_text(&c))
    };
    let ticket_text =
        String::from_utf8(issue_ticket(&key, &claims).unwrap_or_default()).unwrap_or_default();
    let archive_hex = m.archive_id.to_hex();
    let ticket_cases = vec![
        json!({"name": "valid", "envelope_text": signed(&good_claims), "expect": "ok"}),
        json!({"name": "iat_string", "envelope_text": signed(&edit(&good_claims, "\"iat\":1700000000", "\"iat\":\"1700000000\"")), "expect": "reject"}),
        json!({"name": "exp_float", "envelope_text": signed(&edit(&good_claims, "\"exp\":1700000100", "\"exp\":1700000100.5")), "expect": "reject"}),
        json!({"name": "role_invalid", "envelope_text": signed(&edit(&good_claims, "\"role\":\"seed\"", "\"role\":\"admin\"")), "expect": "reject"}),
        json!({"name": "archive_uppercase", "envelope_text": signed(&edit(&good_claims, &archive_hex, &archive_hex.to_uppercase())), "expect": "reject"}),
        json!({"name": "segment_not_digest", "envelope_text": signed(&edit(&good_claims, "\"segments\":[\"", "\"segments\":[\"zz")), "expect": "reject"}),
        json!({"name": "segments_empty", "envelope_text": variant(&|c| c.segments.clear()), "expect": "reject"}),
        json!({"name": "session_over_128", "envelope_text": variant(&|c| c.session = "s".repeat(129)), "expect": "reject"}),
        json!({"name": "holder_short", "envelope_text": variant(&|c| c.holder_pub = "22".repeat(31)), "expect": "reject"}),
        json!({"name": "ttl_over_120", "envelope_text": variant(&|c| c.exp = c.iat + 121), "expect": "reject"}),
        json!({"name": "duplicate_payload_key", "envelope_text": signed(&edit(&good_claims, "\"role\":\"seed\"", "\"role\":\"seed\",\"role\":\"seed\"")), "expect": "reject"}),
        json!({"name": "envelope_duplicate_field", "envelope_text": edit(&ticket_text, "\"alg\":\"ed25519\"", "\"alg\":\"ed25519\",\"alg\":\"ed25519\""), "expect": "reject"}),
        json!({"name": "envelope_sig_unpadded", "envelope_text": sig_unpadded(&ticket_text), "expect": "reject"}),
    ];
    json!({
        "comment": "Generated by crates/forge-core/tests/vectors.rs. Do not edit; regenerate with UPDATE_VECTORS=1.",
        "public_key": key.public().to_hex(),
        "key_id": key.key_id(),
        "archive_id": m.archive_id.to_hex(),
        "manifest_cases": cases,
        "ticket": { "envelope": ticket, "now_ok": 1_700_000_050u64, "now_expired": 1_700_000_101u64,
                    "segment": m.segments.first().map(|s| s.sha256.to_hex()), "holder_pub": "22".repeat(32) },
        "ticket_cases": ticket_cases,
    })
}

fn case_bytes(c: &Value) -> Vec<u8> {
    match c.get("envelope_text").and_then(Value::as_str) {
        Some(t) => t.as_bytes().to_vec(),
        None => serde_json::to_vec(c.get("envelope").unwrap_or(&Value::Null)).unwrap_or_default(),
    }
}

fn code(r: &Result<forge_core::envelope::Opened, EnvelopeError>) -> &'static str {
    match r {
        Ok(_) => "ok",
        Err(EnvelopeError::TooLarge) => "too_large",
        Err(EnvelopeError::Malformed(_)) => "malformed",
        Err(EnvelopeError::UnsupportedAlg) => "unsupported_alg",
        Err(EnvelopeError::UnknownKey) => "unknown_key",
        Err(EnvelopeError::BadSignature) => "bad_signature",
        Err(EnvelopeError::WrongArchive) => "wrong_archive",
    }
}

/// Every expectation in the vectors is Rust's own verdict.
#[test]
fn vectors_are_rust_verdicts() {
    let v = build();
    let pk = ArchiveKey::from_seed([11; 32]).public();
    let default_aid = v
        .get("archive_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    for c in v
        .get("manifest_cases")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let aid = c
            .get("archive_id")
            .and_then(Value::as_str)
            .unwrap_or(default_aid);
        let aid = Digest::parse(aid).unwrap_or_else(|e| fail(&e));
        let got = code(&open_manifest(&case_bytes(&c), &pk, &aid));
        assert_eq!(
            Some(got),
            c.get("expect").and_then(Value::as_str),
            "manifest case {c}"
        );
    }
    let t = v.get("ticket").cloned().unwrap_or_default();
    let now = t.get("now_ok").and_then(Value::as_u64).unwrap_or_default();
    let seg = Digest::parse(t.get("segment").and_then(Value::as_str).unwrap_or_default())
        .unwrap_or_else(|e| fail(&e));
    let aid = Digest::parse(default_aid).unwrap_or_else(|e| fail(&e));
    for c in v
        .get("ticket_cases")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let ok = verify_ticket(&case_bytes(&c), &pk, now, &aid, &seg).is_ok();
        let want = c.get("expect").and_then(Value::as_str) == Some("ok");
        assert_eq!(ok, want, "ticket case {c}");
    }
}

#[test]
fn vectors_file_is_current() {
    let path = forge_archive_root()
        .join("web")
        .join("tests")
        .join("vectors.json");
    let fresh = serde_json::to_string_pretty(&build()).unwrap_or_default() + "\n";
    if std::env::var_os("UPDATE_VECTORS").is_some() {
        std::fs::write(&path, &fresh).unwrap_or_else(|e| fail(&format!("{e}")));
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_default();
    assert_eq!(committed, fresh, "web/tests/vectors.json is stale: run UPDATE_VECTORS=1 cargo test -p forge-core --test vectors");
}

fn forge_archive_root() -> std::path::PathBuf {
    let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    here.parent()
        .and_then(std::path::Path::parent)
        .map_or_else(|| here.to_path_buf(), std::path::Path::to_path_buf)
}
