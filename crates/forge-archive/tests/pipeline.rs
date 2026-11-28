//! Archive/restore correctness with real git and an in-memory store fake.

mod common;

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;

use common::{every_object, fail, git, head, reachable, refs, retained, FakeStore, Harness, Step};
use forge_archive::fixtures::{build_demo, build_secret, DemoStage};
use forge_archive::mirror::{Mirror, RemoteSource, Snapshot};
use forge_archive::pipeline::{build_segment, prepare, PipelineError, Prepared};
use forge_archive::restore::{restore_into, RestoreError};
use forge_archive::scratch::fresh_dir;
use forge_core::manifest::Visibility;

fn demo(label: &str, stage: DemoStage) -> std::path::PathBuf {
    let dir = fresh_dir(label).join("src");
    build_demo(&dir, stage).unwrap_or_else(|e| fail(&format!("fixture: {e}")));
    dir
}

#[test]
fn first_archive_restores_identical_refs_head_and_objects() {
    let src = demo("p1", DemoStage::One);
    let observed = reachable(&src);
    let mut h = Harness::new("p1", 1);
    assert!(matches!(
        h.archive(&src),
        Step::Archived {
            new_segment: Some(_)
        }
    ));
    let (dest, report) = h.restore("p1-restore");
    assert!(report.is_ok(), "{report:?}");
    assert_eq!(refs(&dest), refs(&src));
    assert_eq!(head(&dest), head(&src));
    assert_eq!(
        reachable(&dest),
        observed,
        "reachable inventory from the source fixture"
    );
    assert_eq!(every_object(&dest), observed, "nothing extra was archived");
    git(&dest, &["fsck", "--full", "--strict", "--no-dangling"]);
}

#[test]
fn incremental_archive_retains_exactly_the_observed_union() {
    let src = demo("p2", DemoStage::One);
    let stage1 = reachable(&src);
    let mut h = Harness::new("p2", 2);
    h.archive(&src);
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("stage2: {e}")));
    let stage2 = reachable(&src);
    let Step::Archived {
        new_segment: Some(seg),
    } = h.archive(&src)
    else {
        fail("stage 2 produced no segment")
    };
    assert!(
        !seg.prerequisites.is_empty(),
        "second segment is incremental"
    );
    let manifest = h.manifest();
    assert_eq!((manifest.version, manifest.segments.len()), (2, 2));
    let (dest, report) = h.restore("p2-restore");
    assert!(report.is_ok(), "{report:?}");
    assert_eq!(refs(&dest), refs(&src));
    assert_eq!(head(&dest), head(&src));
    assert_eq!(reachable(&dest), stage2);
    let union: BTreeSet<String> = stage1.union(&stage2).cloned().collect();
    assert_eq!(
        every_object(&dest),
        union,
        "retained inventory = union of observed snapshots"
    );
    let old_rewrite = "d8507f438b567f18bd22981ffce831bff82cd468".to_string();
    assert!(every_object(&dest).contains(&old_rewrite) && !reachable(&dest).contains(&old_rewrite));
    // The restore keeps that history reachable, as the forge does.
    assert_eq!(retained(&dest), vec![old_rewrite]);
}

#[test]
fn unchanged_repo_is_a_no_op() {
    let src = demo("p3", DemoStage::One);
    let mut h = Harness::new("p3", 3);
    h.archive(&src);
    let writes = h.writes();
    assert!(matches!(h.archive(&src), Step::NoChange));
    assert_eq!(h.writes(), writes);
    assert_eq!(h.chain.len(), 1);
}

#[test]
fn ref_only_changes_produce_zero_segment_manifests() {
    let src = demo("p4", DemoStage::One);
    let mut h = Harness::new("p4", 4);
    h.archive(&src);
    let cases: [(&str, &[&[&str]]); 4] = [
        ("delete branch", &[&["branch", "-D", "feature"]]),
        (
            "move main backward",
            &[&["update-ref", "refs/heads/main", "refs/heads/main~1"]],
        ),
        (
            "head only",
            &[&["symbolic-ref", "HEAD", "refs/heads/rewrite"]],
        ),
        (
            "all refs deleted (HEAD becomes unborn)",
            &[
                &["update-ref", "-d", "refs/heads/main"],
                &["update-ref", "-d", "refs/heads/rewrite"],
                &["update-ref", "-d", "refs/tags/v1.0"],
                &["update-ref", "-d", "refs/tags/light"],
            ],
        ),
    ];
    for (name, commands) in cases {
        for args in commands {
            git(&src, args);
        }
        let Step::Archived { new_segment } = h.archive(&src) else {
            fail(&format!("{name}: treated as no-op"))
        };
        assert!(new_segment.is_none(), "{name}: no new objects expected");
        let (dest, report) = h.restore(&format!("p4-{}", name.split(' ').next().unwrap_or("x")));
        assert!(report.is_ok(), "{name}: {report:?}");
        assert_eq!(refs(&dest), refs(&src), "{name}: ref map replaced exactly");
        assert_eq!(
            head(&dest),
            head(&src),
            "{name}: HEAD restored exactly (possibly unborn)"
        );
    }
    assert_eq!(h.chain.len(), 5);
    assert_eq!(h.manifest().segments.len(), 1);
    assert_eq!(h.manifest().head, "refs/heads/rewrite");
}

#[test]
fn rename_only_produces_a_manifest_and_visibility_change_freezes() {
    let src = demo("p4b", DemoStage::One);
    let mut h = Harness::new("p4b", 41);
    h.archive(&src);
    h.ctx.forge.full_name = "alice/renamed".to_string();
    let Step::Archived { new_segment } = h.archive(&src) else {
        fail("rename treated as no-op")
    };
    assert!(new_segment.is_none());
    assert_eq!(h.manifest().forge.full_name, "alice/renamed");
    let mirror = h.mirror();
    let snapshot = mirror
        .snapshot(&RemoteSource::local_fixture(&src), "refs/heads/main")
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let mut private = h.ctx.forge.clone();
    private.visibility = Visibility::Private;
    let res = prepare(&mirror, &snapshot, Some(&h.manifest()), &private);
    assert!(
        matches!(res, Err(PipelineError::VisibilityChanged)),
        "{res:?}"
    );
}

#[test]
fn identical_history_in_a_fork_adds_zero_writes() {
    let a = demo("p5-a", DemoStage::One);
    let b = demo("p5-b", DemoStage::One);
    let store = Rc::new(RefCell::new(FakeStore::default()));
    let mut h1 = Harness::with_store("p5-1", 51, Visibility::Public, Rc::clone(&store));
    let mut h2 = Harness::with_store("p5-2", 52, Visibility::Public, Rc::clone(&store));
    let Step::Archived {
        new_segment: Some(s1),
    } = h1.archive(&a)
    else {
        fail("a")
    };
    let after_first = store.borrow().writes;
    let Step::Archived {
        new_segment: Some(s2),
    } = h2.archive(&b)
    else {
        fail("b")
    };
    assert_eq!(
        s1.sha256, s2.sha256,
        "same object set => same segment bytes"
    );
    assert_eq!(
        store.borrow().writes,
        after_first,
        "the fork's archive wrote nothing new"
    );
    let (dest, report) = h2.restore("p5-restore");
    assert!(report.is_ok());
    assert_eq!(refs(&dest), refs(&b));
}

/// Build one segment from a bare mirror at `dir` whose object layout was arranged by the caller.
fn segment_from_layout(dir: &std::path::Path) -> forge_core::digest::Digest {
    let mirror = Mirror::open_or_init(dir).unwrap_or_else(|e| fail(&format!("{e}")));
    let refs = mirror
        .local_refs()
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let snapshot = Snapshot {
        head: "refs/heads/main".to_string(),
        refs,
        retained: Vec::new(),
    };
    let forge = Harness::new("p6-ctx", 60).ctx.forge;
    let Ok(Prepared::Changes { plan: Some(plan) }) = prepare(&mirror, &snapshot, None, &forge)
    else {
        fail("no plan")
    };
    build_segment(&mirror, &plan)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .desc
        .sha256
}

fn layout_counts(dir: &std::path::Path) -> (String, String) {
    let text = git(dir, &["count-objects", "-v"]);
    let get = |k: &str| {
        text.lines()
            .find(|l| l.starts_with(k))
            .unwrap_or_default()
            .to_string()
    };
    (get("count:"), get("packs:"))
}

#[test]
fn segment_bytes_do_not_depend_on_mirror_object_layout() {
    let src = demo("p6", DemoStage::One);
    let src_path = src.display().to_string();
    let base = fresh_dir("p6-layouts");
    // (a) loose objects only
    let loose = base.join("loose.git");
    git(
        &base,
        &["init", "-q", "--bare", &loose.display().to_string()],
    );
    git(
        &loose,
        &[
            "-c",
            "fetch.unpackLimit=100000",
            "fetch",
            "-q",
            &src_path,
            "+refs/heads/*:refs/heads/*",
            "+refs/tags/*:refs/tags/*",
        ],
    );
    // (b) one fetched pack
    let packed = base.join("packed.git");
    git(
        &base,
        &["init", "-q", "--bare", &packed.display().to_string()],
    );
    git(
        &packed,
        &[
            "-c",
            "fetch.unpackLimit=1",
            "fetch",
            "-q",
            &src_path,
            "+refs/heads/*:refs/heads/*",
            "+refs/tags/*:refs/tags/*",
        ],
    );
    // (c) aggressively repacked with different delta choices
    let repacked = base.join("repacked.git");
    git(
        &base,
        &[
            "clone",
            "-q",
            "--bare",
            "--no-local",
            &packed.display().to_string(),
            &repacked.display().to_string(),
        ],
    );
    git(
        &repacked,
        &[
            "repack",
            "-q",
            "-a",
            "-d",
            "-f",
            "--window=250",
            "--depth=250",
        ],
    );
    // (d) restored from an archive
    let mut h = Harness::new("p6-r", 61);
    h.archive(&src);
    let (restored, report) = h.restore("p6-restored");
    assert!(report.is_ok());
    let la = layout_counts(&loose);
    let lb = layout_counts(&packed);
    assert_ne!(la.0, "count: 0", "layout (a) really has loose objects");
    assert_eq!(
        lb,
        ("count: 0".to_string(), "packs: 1".to_string()),
        "layout (b) is one pack"
    );
    let reference = segment_from_layout(&loose);
    for dir in [&packed, &repacked, &restored] {
        assert_eq!(
            segment_from_layout(dir),
            reference,
            "layout {} gave different bytes",
            dir.display()
        );
    }
}

#[test]
fn cold_mirror_after_orphaning_force_push_rehydrates_from_the_store() {
    let src = demo("p7", DemoStage::One);
    let mut h = Harness::new("p7", 7);
    h.archive(&src);
    let lost = h.mirror_dir.with_extension("lost");
    std::fs::rename(&h.mirror_dir, &lost).unwrap_or_else(|e| fail(&format!("rename: {e}")));
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("stage2: {e}")));
    let Step::Archived {
        new_segment: Some(seg),
    } = h.archive(&src)
    else {
        fail("no segment")
    };
    assert!(
        !seg.prerequisites.is_empty(),
        "still incremental after rehydration"
    );
    let (dest, report) = h.restore("p7-restore");
    assert!(report.is_ok(), "{report:?}");
    assert_eq!(refs(&dest), refs(&src));
    assert!(every_object(&dest).contains("d8507f438b567f18bd22981ffce831bff82cd468"));
}

#[test]
fn rehydration_needs_complete_inputs_and_repairs_partial_damage() {
    let src = demo("p7b", DemoStage::One);
    let mut h = Harness::new("p7b", 71);
    h.archive(&src);
    let manifest = h.manifest();
    // Cold mirror + a source that cannot provide segments: must fail, not "succeed".
    let cold = Mirror::open_or_init(&fresh_dir("p7b-cold").join("m.git"))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let res = cold.rehydrate(&manifest, &mut |_, _| Err("unavailable".to_string()));
    assert!(res.is_err(), "empty input must not rehydrate: {res:?}");
    // Partial damage: tip commit present but its blob missing (loose layout, one object moved away).
    let damaged_dir = fresh_dir("p7b-damaged").join("m.git");
    let base = damaged_dir
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    git(
        &base,
        &["init", "-q", "--bare", &damaged_dir.display().to_string()],
    );
    git(
        &damaged_dir,
        &[
            "-c",
            "fetch.unpackLimit=100000",
            "fetch",
            "-q",
            &src.display().to_string(),
            "+refs/heads/*:refs/heads/*",
            "+refs/tags/*:refs/tags/*",
        ],
    );
    let blob = git(&src, &["rev-parse", "HEAD:README.md"]);
    let (a, b) = blob.split_at(2);
    let loose = damaged_dir.join("objects").join(a).join(b);
    std::fs::rename(&loose, damaged_dir.join("moved-away-object"))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let damaged = Mirror::open_or_init(&damaged_dir).unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(
        !damaged
            .has_closure(&manifest.archived_tips())
            .unwrap_or(true),
        "damage visible"
    );
    let applied = damaged
        .rehydrate(&manifest, &mut |_, d| h.get(d))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(applied, 1);
    assert!(
        damaged
            .has_closure(&manifest.archived_tips())
            .unwrap_or(false),
        "repaired"
    );
    let tips = git(
        &damaged_dir,
        &["for-each-ref", "--format=%(refname)", "refs/archive/tips/"],
    );
    assert_eq!(
        tips.lines().count(),
        manifest.archived_tips().len(),
        "retention refs exist for every tip"
    );
}

#[test]
fn unsupported_shapes_are_rejected_and_nested_tags_work() {
    let forge = Harness::new("p8-ctx", 80).ctx.forge;
    // SHA-256 repository.
    let sha256 = fresh_dir("p8-sha256").join("r");
    std::fs::create_dir_all(&sha256).ok();
    git(&sha256, &["init", "-q", "--object-format=sha256"]);
    std::fs::write(sha256.join("f"), "x").ok();
    git(&sha256, &["add", "f"]);
    git(&sha256, &["commit", "-q", "-m", "x"]);
    let mirror = Mirror::open_or_init(&fresh_dir("p8-m1").join("m.git"))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let outcome = mirror.snapshot(&RemoteSource::local_fixture(&sha256), "refs/heads/main");
    let refused = match outcome {
        Err(_) => true,
        Ok(s) => matches!(
            prepare(&mirror, &s, None, &forge),
            Err(PipelineError::Unsupported(_))
        ),
    };
    assert!(refused, "sha256 must be refused");

    // Tag pointing at a blob.
    let src = demo("p8-blobtag", DemoStage::One);
    let blob = git(&src, &["rev-parse", "HEAD:README.md"]);
    git(&src, &["tag", "blob-tag", &blob]);
    let mirror = Mirror::open_or_init(&fresh_dir("p8-m2").join("m.git"))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let snap = mirror
        .snapshot(&RemoteSource::local_fixture(&src), "refs/heads/main")
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(matches!(
        prepare(&mirror, &snap, None, &forge),
        Err(PipelineError::Unsupported(_))
    ));

    // Nested annotated tag (tag of a tag) is supported.
    let src = demo("p8-nested", DemoStage::One);
    git(&src, &["tag", "-a", "nested", "-m", "tag of a tag", "v1.0"]);
    let mut h = Harness::new("p8-nested", 8);
    h.archive(&src);
    let (dest, report) = h.restore("p8-nested-restore");
    assert!(report.is_ok(), "{report:?}");
    assert_eq!(refs(&dest), refs(&src));
}

#[test]
fn restore_refuses_a_non_empty_destination() {
    let src = demo("p9", DemoStage::One);
    let mut h = Harness::new("p9", 9);
    h.archive(&src);
    let dest = fresh_dir("p9-dest");
    std::fs::write(dest.join("leftover"), "x").ok();
    let res = restore_into(&dest, &h.manifest(), &mut |_, d| h.get(d));
    assert!(matches!(res, Err(RestoreError::DestinationNotEmpty)));
}

#[test]
fn tampered_or_resized_segment_is_rejected() {
    let src = demo("p10", DemoStage::One);
    let mut h = Harness::new("p10", 10);
    h.archive(&src);
    let manifest = h.manifest();
    let flip = |_: usize, d: &forge_core::manifest::SegmentDesc| {
        let mut b = h.get(d)?;
        if let Some(byte) = b.get_mut(5000) {
            *byte ^= 0x01;
        }
        Ok(b)
    };
    let res = restore_into(&fresh_dir("p10-a").join("r.git"), &manifest, &mut { flip });
    assert!(
        matches!(res, Err(RestoreError::HashMismatch { index: 0 })),
        "{res:?}"
    );
    // Signed size off by one within the same piece count: must still be refused.
    let mut resized = manifest.clone();
    if let Some(s) = resized.segments.first_mut() {
        s.size -= 1;
    }
    let res = restore_into(&fresh_dir("p10-b").join("r.git"), &resized, &mut |_, d| {
        h.get(d)
    });
    assert!(
        matches!(res, Err(RestoreError::SizeMismatch { index: 0, .. })),
        "{res:?}"
    );
}

#[test]
fn missing_or_reordered_segments_are_rejected() {
    let src = demo("p11", DemoStage::One);
    let mut h = Harness::new("p11", 11);
    h.archive(&src);
    build_demo(&src, DemoStage::Two).unwrap_or_else(|e| fail(&format!("{e}")));
    h.archive(&src);
    let manifest = h.manifest();
    let res = restore_into(&fresh_dir("p11-a").join("r.git"), &manifest, &mut |i, d| {
        if i == 1 {
            Err("segment 1 unavailable".to_string())
        } else {
            h.get(d)
        }
    });
    assert!(
        matches!(res, Err(RestoreError::Unavailable { index: 1, .. })),
        "{res:?}"
    );
    let mut reversed = manifest.clone();
    reversed.segments.reverse();
    let res = restore_into(&fresh_dir("p11-b").join("r.git"), &reversed, &mut |_, d| {
        h.get(d)
    });
    assert!(
        matches!(res, Err(RestoreError::Git(_))),
        "prerequisites gate ordering: {res:?}"
    );
}

#[test]
fn private_segments_are_sealed_before_storage_and_publish_no_addresses() {
    let dir = fresh_dir("p-private").join("src");
    build_secret(&dir).unwrap_or_else(|e| fail(&format!("{e}")));
    let mut h = Harness::with_visibility("p-private", 12, Visibility::Private);
    h.archive(&dir);
    let manifest = h.manifest();
    assert!(manifest.segments.iter().all(|s| s.autonomi.is_none()));
    for seg in &manifest.segments {
        let stored = h
            .store
            .borrow()
            .blobs
            .get(&seg.sha256)
            .cloned()
            .unwrap_or_default();
        let plain = h.get(seg).unwrap_or_default();
        assert!(stored.starts_with(b"AFP1"), "stored bytes are sealed");
        assert_ne!(forge_core::digest::Digest::of(&stored), seg.sha256);
        assert!(
            !stored.windows(15).any(|w| w == b"# v2 git bundle"),
            "no plaintext bundle header in storage"
        );
        assert!(plain.starts_with(b"# v2 git bundle"));
    }
    let (dest, report) = h.restore("p-private-restore");
    assert!(report.is_ok(), "{report:?}");
    assert_eq!(refs(&dest), refs(&dir));
}

#[test]
fn rehydration_obeys_the_mirror_storage_limit() {
    let src = demo("p7c", DemoStage::One);
    let mut h = Harness::new("p7c", 72);
    h.archive(&src);
    let manifest = h.manifest();
    let cold = Mirror::open_or_init(&fresh_dir("p7c-cold").join("m.git"))
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .with_max_bytes(512 * 1024);
    let res = cold.rehydrate(&manifest, &mut |_, d| h.get(d));
    assert!(
        matches!(res, Err(forge_archive::git::GitError::Limit { .. })),
        "{res:?}"
    );
    assert!(cold.stored_bytes() <= 512 * 1024);
}

/// P7d: a cold mirror is rebuilt from self-contained segments when they and
/// their indexes fit what it has left, even when a segment is more than half
/// of it (the old rule gave each file half of what was left, and refused a
/// layout a compaction can make).
#[test]
fn rehydration_takes_a_segment_larger_than_half_of_what_is_left() {
    let src = demo("p7d", DemoStage::One);
    let mut h = Harness::new("p7d", 73);
    h.archive(&src);
    // A second push: 1.5 MiB that does not compress.
    let mut x: u64 = 0x2545_f491_4f6c_dd1d;
    let noise: Vec<u8> = (0..1_536 * 1024)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect();
    std::fs::write(src.join("noise.bin"), &noise).unwrap_or_else(|e| fail(&format!("{e}")));
    git(&src, &["add", "noise.bin"]);
    git(
        &src,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "-m",
            "noise",
        ],
    );
    h.archive(&src);
    let manifest = h.manifest();
    let sizes: Vec<u64> = manifest.segments.iter().map(|s| s.size).collect();
    let [first, second] = sizes.as_slice() else {
        fail(&format!("two segments: {sizes:?}"));
    };
    // Room for both packs and their indexes, with a little to spare: after the
    // first, less than twice the second is left.
    let max = first + second + 256 * 1024;
    assert!(*second > (max - first) / 2, "the old rule would refuse it");
    let cold = Mirror::open_or_init(&fresh_dir("p7d-cold").join("m.git"))
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .with_max_bytes(max);
    let applied = cold
        .rehydrate(&manifest, &mut |_, d| h.get(d))
        .unwrap_or_else(|e| fail(&format!("rebuilt: {e}")));
    assert_eq!(applied, 2);
    assert!(cold.stored_bytes() <= max);
    assert!(cold.has_closure(&manifest.archived_tips()).unwrap_or(false));
}

#[test]
fn restore_accepts_a_relative_destination() {
    let src = demo("p9b", DemoStage::One);
    let mut h = Harness::new("p9b", 92);
    h.archive(&src);
    let base = fresh_dir("p9b-rel");
    let cwd = std::env::current_dir().unwrap_or_default();
    let rel = pathdiff(&base.join("restored.git"), &cwd);
    let res = restore_into(&rel, &h.manifest(), &mut |_, d| h.get(d));
    assert!(res.is_ok(), "relative path {}: {res:?}", rel.display());
}

/// Relative path from `base` to `target` (both absolute).
fn pathdiff(target: &std::path::Path, base: &std::path::Path) -> std::path::PathBuf {
    let t: Vec<_> = target.components().collect();
    let b: Vec<_> = base.components().collect();
    let common = t.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut out = std::path::PathBuf::new();
    for _ in common..b.len() {
        out.push("..");
    }
    for c in t.iter().skip(common) {
        out.push(c.as_os_str());
    }
    out
}

#[test]
fn refs_outside_the_archived_namespaces_never_block_or_enter_a_snapshot() {
    // ls-remote patterns match name suffixes: `refs/heads/*` also lists names
    // like these, in namespaces the archive does not store.
    let src = demo("p12", DemoStage::One);
    git(&src, &["update-ref", "refs/meta/refs/heads/hidden", "HEAD"]);
    git(&src, &["update-ref", "refs/changes/1/refs/tags/v9", "HEAD"]);
    // Pull-request heads and notes are archived.
    git(&src, &["update-ref", "refs/pull/1/head", "HEAD"]);
    git(&src, &["update-ref", "refs/notes/commits", "HEAD"]);
    let mirror = Mirror::open_or_init(&fresh_dir("p12-m").join("m.git"))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let source = RemoteSource::local_fixture(&src);
    let adv = mirror
        .advertisement(&source)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let archived = |n: &str| {
        ["refs/heads/", "refs/tags/", "refs/pull/", "refs/notes/"]
            .iter()
            .any(|p| n.starts_with(p))
    };
    assert!(
        adv.refs.iter().all(|r| archived(&r.name)),
        "only archived namespaces are advertised: {:?}",
        adv.refs.iter().map(|r| r.name.clone()).collect::<Vec<_>>()
    );
    let snap = mirror
        .snapshot(&source, "refs/heads/main")
        .unwrap_or_else(|e| fail(&format!("snapshot blocked: {e}")));
    assert!(snap.refs.iter().any(|r| r.name == "refs/heads/main"));
    assert!(snap.refs.iter().any(|r| r.name == "refs/pull/1/head"));
    assert!(snap.refs.iter().any(|r| r.name == "refs/notes/commits"));
    assert!(!snap
        .refs
        .iter()
        .any(|r| r.name.contains("hidden") || r.name.contains("changes")));
}
