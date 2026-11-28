//! Fixture repositories must be reproducible bit-for-bit: every later test pins
//! commit ids, segment hashes and dedup behaviour on top of them.

use forge_archive::fixtures::{build_demo, build_secret, DemoStage};
use forge_archive::git::Git;
use forge_archive::scratch::fresh_dir;

fn refs_of(dir: &std::path::Path) -> Vec<(String, String)> {
    Git::new(dir)
        .refs()
        .unwrap_or_else(|e| unreachable_test(&format!("refs failed: {e}")))
}

fn unreachable_test(msg: &str) -> Vec<(String, String)> {
    // Tests may fail loudly; keep the panic in one place.
    #[allow(clippy::panic)]
    {
        panic!("{msg}")
    }
}

#[test]
fn demo_stage1_is_identical_across_independent_builds() {
    let a = fresh_dir("fixture-a");
    let b = fresh_dir("fixture-b");
    build_demo(&a, DemoStage::One).ok();
    build_demo(&b, DemoStage::One).ok();
    let refs_a = refs_of(&a);
    assert!(!refs_a.is_empty(), "fixture has refs");
    assert_eq!(refs_a, refs_of(&b));
}

#[test]
fn demo_stage1_has_branches_tags_and_a_multi_piece_blob() {
    let dir = fresh_dir("fixture-shape");
    build_demo(&dir, DemoStage::One).ok();
    let names: Vec<String> = refs_of(&dir).into_iter().map(|(name, _)| name).collect();
    for expected in [
        "refs/heads/main",
        "refs/heads/feature",
        "refs/heads/rewrite",
        "refs/tags/v1.0",
        "refs/tags/light",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "missing {expected} in {names:?}"
        );
    }
    let size = std::fs::metadata(dir.join("assets/blob.bin"))
        .map(|m| m.len())
        .unwrap_or(0);
    assert!(
        size >= 256 * 1024,
        "blob spans several 64 KiB pieces, got {size}"
    );
    let tag_type = Git::new(&dir)
        .cat_type("refs/tags/v1.0")
        .unwrap_or_default();
    assert_eq!(tag_type, "tag", "v1.0 is an annotated tag");
}

#[test]
fn demo_stage2_adds_commits_force_pushes_and_deletes_a_tag() {
    let dir = fresh_dir("fixture-stage2");
    build_demo(&dir, DemoStage::One).ok();
    let before = refs_of(&dir);
    build_demo(&dir, DemoStage::Two).ok();
    let after = refs_of(&dir);
    let get = |refs: &[(String, String)], name: &str| {
        refs.iter()
            .find(|(n, _)| n == name)
            .map(|(_, oid)| oid.clone())
    };
    assert_ne!(
        get(&before, "refs/heads/main"),
        get(&after, "refs/heads/main")
    );
    assert!(get(&after, "refs/tags/v2.0").is_some());
    assert!(
        get(&after, "refs/tags/light").is_none(),
        "light tag deleted"
    );
    let old_rewrite = get(&before, "refs/heads/rewrite").unwrap_or_default();
    let new_rewrite = get(&after, "refs/heads/rewrite").unwrap_or_default();
    let is_ancestor = Git::new(&dir)
        .is_ancestor(&old_rewrite, &new_rewrite)
        .unwrap_or(true);
    assert!(
        !is_ancestor,
        "rewrite branch was force-pushed (old tip not an ancestor)"
    );
}

#[test]
fn demo_stage2_from_scratch_equals_stage1_then_stage2() {
    let stepwise = fresh_dir("fixture-stepwise");
    build_demo(&stepwise, DemoStage::One).ok();
    build_demo(&stepwise, DemoStage::Two).ok();
    let direct = fresh_dir("fixture-direct");
    build_demo(&direct, DemoStage::Two).ok();
    assert_eq!(refs_of(&stepwise), refs_of(&direct));
}

#[test]
fn secret_fixture_is_distinct_and_deterministic() {
    let a = fresh_dir("secret-a");
    let b = fresh_dir("secret-b");
    build_secret(&a).ok();
    build_secret(&b).ok();
    assert_eq!(refs_of(&a), refs_of(&b));
    let demo = fresh_dir("secret-vs-demo");
    build_demo(&demo, DemoStage::One).ok();
    assert_ne!(refs_of(&a), refs_of(&demo));
}

/// Golden ids: if these change, git or the fixture recipe changed and every
/// pinned hash downstream must be reviewed.
#[test]
fn fixture_commit_ids_match_golden_values() {
    let one = fresh_dir("golden-1");
    build_demo(&one, DemoStage::One).ok();
    let expected_one = [
        (
            "refs/heads/feature",
            "742d761c26cf75a560faea7f70e83f390d5b2f61",
        ),
        (
            "refs/heads/main",
            "4db38b2543fb014420d6af3f73ca92ad3852ad00",
        ),
        (
            "refs/heads/rewrite",
            "d8507f438b567f18bd22981ffce831bff82cd468",
        ),
        (
            "refs/tags/light",
            "4db38b2543fb014420d6af3f73ca92ad3852ad00",
        ),
        ("refs/tags/v1.0", "d62f8e77bcc45bb9c69e93981511ff6c563b93bc"),
    ];
    let to_owned = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(a, b)| ((*a).to_string(), (*b).to_string()))
            .collect()
    };
    assert_eq!(refs_of(&one), to_owned(&expected_one));

    let two = fresh_dir("golden-2");
    build_demo(&two, DemoStage::Two).ok();
    let expected_two = [
        (
            "refs/heads/feature",
            "915c409f83c608ff634de6b8697dfe2c6ac4a288",
        ),
        (
            "refs/heads/main",
            "f7a0f6f5c4a27f8d064e032b7c2a67be2dd4ca7c",
        ),
        (
            "refs/heads/rewrite",
            "a5e066fac4478059683c1a09ebf0c94f880af102",
        ),
        ("refs/tags/v1.0", "d62f8e77bcc45bb9c69e93981511ff6c563b93bc"),
        ("refs/tags/v2.0", "ca6332ae66992006464f2f0f1910db55f2388994"),
    ];
    assert_eq!(refs_of(&two), to_owned(&expected_two));

    let secret = fresh_dir("golden-secret");
    build_secret(&secret).ok();
    let expected_secret = [
        (
            "refs/heads/main",
            "36802fbd53bcf4377a4dfac2e9d8a974c26d6ac0",
        ),
        ("refs/tags/s1", "7104d22fb58689f584f769edb7650f5a54cf2c64"),
    ];
    assert_eq!(refs_of(&secret), to_owned(&expected_secret));
}
