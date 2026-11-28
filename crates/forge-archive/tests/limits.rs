//! L-fetch, L-loose, L-cap: resource bounds are enforced while git runs.

use forge_archive::fixtures::{build_demo, DemoStage};
use forge_archive::git::{Git, GitError};
use forge_archive::mirror::{Mirror, RemoteSource};
use forge_archive::pipeline::{build_segment_capped, prepare, PipelineError, Prepared};
use forge_archive::scratch::fresh_dir;

#[allow(clippy::panic)]
fn fail(msg: &str) -> ! {
    panic!("{msg}")
}

fn forge() -> forge_core::manifest::ForgeInfo {
    forge_core::manifest::ForgeInfo {
        instance: "test-forge".to_string(),
        repo_id: 1,
        full_name: "alice/limits".to_string(),
        visibility: forge_core::manifest::Visibility::Public,
    }
}

fn demo(label: &str) -> std::path::PathBuf {
    let dir = fresh_dir(label).join("src");
    build_demo(&dir, DemoStage::One).unwrap_or_else(|e| fail(&format!("{e}")));
    dir
}

fn largest_file(dir: &std::path::Path) -> u64 {
    let mut max = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(m) = entry.metadata() {
                max = max.max(m.len());
            }
        }
    }
    max
}

#[test]
fn l_loose_fetch_never_leaves_loose_objects() {
    let src = demo("l-loose");
    let mirror = Mirror::open_or_init(&fresh_dir("l-loose-m").join("m.git"))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    mirror
        .fetch(&RemoteSource::local_fixture(&src))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let counts = mirror
        .git()
        .run_text(&["count-objects", "-v"])
        .unwrap_or_default();
    assert!(
        counts.lines().any(|l| l == "count: 0"),
        "loose objects found:\n{counts}"
    );
    assert!(
        counts.lines().any(|l| l == "packs: 1"),
        "exactly one pack:\n{counts}"
    );
}

#[test]
fn l_fetch_is_killed_at_the_storage_limit() {
    let src = demo("l-fetch");
    let limit = 1024 * 1024;
    let dir = fresh_dir("l-fetch-m").join("m.git");
    let mirror = Mirror::open_or_init(&dir)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .with_max_bytes(limit);
    let res = mirror.fetch(&RemoteSource::local_fixture(&src));
    assert!(matches!(res, Err(GitError::Limit { .. })), "{res:?}");
    assert!(largest_file(&dir) <= limit, "a file outgrew the limit");
}

#[test]
fn l_fetch_refuses_when_the_mirror_is_already_full() {
    let src = demo("l-full");
    let dir = fresh_dir("l-full-m").join("m.git");
    let mirror = Mirror::open_or_init(&dir).unwrap_or_else(|e| fail(&format!("{e}")));
    mirror
        .fetch(&RemoteSource::local_fixture(&src))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let small = mirror.with_max_bytes(64 * 1024);
    assert!(matches!(
        small.fetch(&RemoteSource::local_fixture(&src)),
        Err(GitError::Limit { .. })
    ));
}

#[test]
fn l_cap_kills_a_subprocess_whose_output_overflows() {
    let src = demo("l-cap");
    let git = Git::new(&src);
    let blob = git
        .run_text(&["rev-parse", "HEAD:assets/blob.bin"])
        .unwrap_or_default();
    let res = git.run_bytes_capped(&["cat-file", "-p", &blob], None, 1000);
    assert!(matches!(res, Err(GitError::Limit { .. })), "{res:?}");
    let ok = git.run_bytes_capped(&["cat-file", "-t", &blob], None, 1000);
    assert_eq!(ok.ok(), Some(b"blob\n".to_vec()));
}

#[test]
fn l_cap_bounds_segment_building() {
    let src = demo("l-seg");
    let mirror = Mirror::open_or_init(&fresh_dir("l-seg-m").join("m.git"))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let snap = mirror
        .snapshot(&RemoteSource::local_fixture(&src), "refs/heads/main")
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let Ok(Prepared::Changes { plan: Some(plan) }) = prepare(&mirror, &snap, None, &forge()) else {
        fail("no plan")
    };
    let res = build_segment_capped(&mirror, &plan, 100 * 1024);
    assert!(matches!(res, Err(PipelineError::Limit(_))), "{res:?}");
}

fn commit_file(dir: &std::path::Path, rel: &str, bytes: &[u8]) {
    let path = dir.join(rel);
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).ok();
    }
    std::fs::write(&path, bytes).unwrap_or_else(|e| fail(&format!("{e}")));
    let git = Git::new(dir);
    git.run_bytes(&["add", "--", rel], None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    git.run_bytes(&["commit", "-q", "-m", rel], None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
}

#[test]
fn l_near_full_mirror_enforces_remaining_capacity() {
    let src = demo("l-near");
    let dir = fresh_dir("l-near-m").join("m.git");
    let first = Mirror::open_or_init(&dir).unwrap_or_else(|e| fail(&format!("{e}")));
    first
        .fetch(&RemoteSource::local_fixture(&src))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let used = first.stored_bytes();
    let limit = used + 512 * 1024;
    let mirror = first.with_max_bytes(limit);
    commit_file(&src, "small.txt", b"small change\n");
    mirror
        .fetch(&RemoteSource::local_fixture(&src))
        .unwrap_or_else(|e| fail(&format!("small fetch: {e}")));
    commit_file(
        &src,
        "big.bin",
        &forge_archive::fixtures::pseudo_random_bytes(2 * 1024 * 1024, 99),
    );
    let res = mirror.fetch(&RemoteSource::local_fixture(&src));
    assert!(matches!(res, Err(GitError::Limit { .. })), "{res:?}");
    let total: u64 = walk_sizes(&dir.join("objects"));
    assert!(total <= limit, "objects total {total} > limit {limit}");
}

fn walk_sizes(dir: &std::path::Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(m) = entry.metadata() {
                total += m.len();
            }
        }
    }
    total
}

#[test]
fn l_expand_highly_compressible_blob_is_streamed_not_buffered() {
    let src = fresh_dir("l-expand").join("src");
    std::fs::create_dir_all(&src).ok();
    Git::new(&src)
        .run_bytes(&["init", "-q", "-b", "main"], None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let size = 96 * 1024 * 1024;
    commit_file(&src, "zeros.bin", &vec![0u8; size]);
    let mirror = Mirror::open_or_init(&fresh_dir("l-expand-m").join("m.git"))
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .measuring();
    let snap = mirror
        .snapshot(&RemoteSource::local_fixture(&src), "refs/heads/main")
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let fetch_rss = mirror.git().max_peak_rss().unwrap_or(u64::MAX);
    let Ok(Prepared::Changes { plan: Some(plan) }) = prepare(&mirror, &snap, None, &forge()) else {
        fail("no plan")
    };
    let built = forge_archive::pipeline::build_segment(&mirror, &plan)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let build_rss = mirror.git().max_peak_rss().unwrap_or(u64::MAX);
    eprintln!("L-expand: blob={size} segment={} fetch_peak_rss={fetch_rss} max_peak_rss_after_build={build_rss}", built.bytes.len());
    assert!(built.bytes.len() < 2 * 1024 * 1024, "segment stays small");
    assert!(
        build_rss < size as u64,
        "peak RSS {build_rss} >= blob size {size}: buffered, not streamed"
    );
}

/// L-abandoned: a fetch killed midway leaves a temporary pack; the next fetch
/// sets it aside (outside the mirror's counted room) instead of losing that
/// room for good, and succeeds.
#[test]
fn l_an_abandoned_temporary_pack_does_not_take_the_room() {
    let src = demo("l-abandoned");
    let dir = fresh_dir("l-abandoned-m").join("m.git");
    let probe = Mirror::open_or_init(&dir).unwrap_or_else(|e| fail(&format!("{e}")));
    probe
        .fetch(&RemoteSource::local_fixture(&src))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let needed = probe.stored_bytes();
    // A fresh mirror with room for the fetch, but not if a leftover counted.
    let dir2 = fresh_dir("l-abandoned-m2").join("m.git");
    let mirror = Mirror::open_or_init(&dir2)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .with_max_bytes(needed * 3);
    let leftover = dir2.join("objects").join("pack").join("tmp_pack_killed");
    std::fs::write(&leftover, vec![7u8; (needed * 2) as usize])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    mirror
        .fetch(&RemoteSource::local_fixture(&src))
        .unwrap_or_else(|e| fail(&format!("fetched despite the leftover: {e}")));
    assert!(!leftover.exists(), "set aside");
    assert!(
        dir2.with_extension("abandoned").is_dir(),
        "kept, not deleted"
    );
    assert!(mirror.stored_bytes() <= needed * 3);
}

/// L-orphan-pack: a pack installed without its index (a fetch killed between
/// the two) takes room and serves nothing: the next fetch sets it aside too,
/// and succeeds; complete packs stay.
#[test]
fn l_a_pack_without_its_index_does_not_take_the_room() {
    let src = demo("l-orphan");
    let dir = fresh_dir("l-orphan-m").join("m.git");
    let probe = Mirror::open_or_init(&dir).unwrap_or_else(|e| fail(&format!("{e}")));
    probe
        .fetch(&RemoteSource::local_fixture(&src))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let needed = probe.stored_bytes();
    let dir2 = fresh_dir("l-orphan-m2").join("m.git");
    let mirror = Mirror::open_or_init(&dir2)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .with_max_bytes(needed * 3);
    let orphan = dir2
        .join("objects")
        .join("pack")
        .join(format!("pack-{}.pack", "e".repeat(40)));
    std::fs::write(&orphan, vec![7u8; (needed * 2) as usize])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    mirror
        .fetch(&RemoteSource::local_fixture(&src))
        .unwrap_or_else(|e| fail(&format!("fetched despite the orphan pack: {e}")));
    assert!(!orphan.exists(), "set aside");
    // The fetched pack has its index and stays.
    let packs: Vec<String> = std::fs::read_dir(dir2.join("objects").join("pack"))
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    assert!(packs.iter().any(|n| n.ends_with(".pack")), "{packs:?}");
    assert!(packs.iter().any(|n| n.ends_with(".idx")), "{packs:?}");
    let second = mirror
        .set_aside_abandoned()
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(second, 0, "a complete pack is not touched");
    // Fetches failing again and again keep only the latest abandoned set:
    // the disk the forge shares never fills with partial packs.
    for round in 0..3u8 {
        let again = dir2
            .join("objects")
            .join("pack")
            .join(format!("pack-{}.pack", "f".repeat(39) + &round.to_string()));
        std::fs::write(&again, vec![round; 4096]).unwrap_or_else(|e| fail(&format!("{e}")));
        mirror
            .set_aside_abandoned()
            .unwrap_or_else(|e| fail(&format!("{e}")));
        assert!(!again.exists(), "set aside");
    }
    let sets = std::fs::read_dir(dir2.with_extension("abandoned"))
        .map(|d| d.flatten().count())
        .unwrap_or_default();
    assert_eq!(sets, 1, "only the latest set is kept");
}

/// Bytes that do not compress (a simple generator, deterministic).
fn noise(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
    (0..n)
        .map(|_| {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (x >> 33) as u8
        })
        .collect()
}

/// L-consolidate: a file edited push after push. Each fetch's thin pack is
/// completed with a full copy of the base it stands on, so the mirror grows
/// by the file's size per push although the history barely does;
/// consolidating keeps one copy (and every object: nothing is lost).
#[test]
fn l_consolidating_the_mirror_keeps_its_size_near_the_historys() {
    let src = fresh_dir("l-consolidate-src").join("src");
    std::fs::create_dir_all(&src).unwrap_or_else(|e| fail(&format!("{e}")));
    let g = Git::new(&src);
    let git = |args: &[&str]| {
        g.run_text(args)
            .unwrap_or_else(|e| fail(&format!("git {args:?}: {e}")))
    };
    git(&["init", "-q", "-b", "main"]);
    let mut body = noise(512 * 1024, 7);
    let dir = fresh_dir("l-consolidate-m").join("m.git");
    let mirror = Mirror::open_or_init(&dir).unwrap_or_else(|e| fail(&format!("{e}")));
    for round in 0..20u8 {
        // A small edit of the large file each time.
        if let Some(b) = body.get_mut(usize::from(round) * 1000) {
            *b = b.wrapping_add(1);
        }
        std::fs::write(src.join("big.bin"), &body).unwrap_or_else(|e| fail(&format!("{e}")));
        git(&["add", "big.bin"]);
        git(&[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "-m",
            &format!("edit {round}"),
        ]);
        mirror
            .fetch(&RemoteSource::local_fixture(&src))
            .unwrap_or_else(|e| fail(&format!("fetch {round}: {e}")));
    }
    let piled = mirror.stored_bytes();
    assert!(mirror.pack_count() >= 20, "one pack per fetch");
    assert!(piled > 5 * 1024 * 1024, "{piled} bytes: the bases piled up");
    let tip = git(&["rev-parse", "HEAD"]);
    mirror
        .consolidate()
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let after = mirror.stored_bytes();
    assert_eq!(mirror.pack_count(), 1);
    assert!(after < 2 * 1024 * 1024, "{after} bytes after consolidating");
    let have = mirror
        .git()
        .run_text(&["cat-file", "-t", tip.trim()])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(have.trim(), "commit", "the history is all there");
}
