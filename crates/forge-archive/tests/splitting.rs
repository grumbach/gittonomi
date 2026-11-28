//! How a change too large for one segment is cut (real git, a mirror
//! built in place).

mod common;

use std::slice;

use common::fail;
use forge_archive::git::Git;
use forge_archive::mirror::Mirror;
use forge_archive::pipeline::{build_segment, fitting_part, segment_bound, SegmentPlan};
use forge_archive::scratch::fresh_dir;
use forge_core::digest::Oid;

/// Deterministic bytes that do not compress (an LCG's high bits).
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

/// Printable text that compresses little (hex of noise).
fn noisy_text(n: usize, seed: u64) -> String {
    hex::encode(noise(n / 2, seed))
}

fn mirror(label: &str) -> (Mirror, Git) {
    let path = fresh_dir(label).join("mirror.git");
    let m = Mirror::open_or_init(&path).unwrap_or_else(|e| fail(&format!("mirror: {e}")));
    let g = m
        .git()
        .clone()
        .with_env("GIT_AUTHOR_NAME", "t")
        .with_env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .with_env("GIT_COMMITTER_NAME", "t")
        .with_env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .with_env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .with_env("GIT_COMMITTER_DATE", "1700000000 +0000");
    (m, g)
}

fn oid(text: &str) -> Oid {
    Oid::parse(text.trim()).unwrap_or_else(|e| fail(&format!("oid {text:?}: {e}")))
}

/// A commit on `parent` adding `bytes` as file `name`.
fn commit(g: &Git, parent: Option<&Oid>, name: &str, bytes: &[u8]) -> Oid {
    let blob = g
        .run_text_stdin(&["hash-object", "-w", "--stdin"], bytes)
        .unwrap_or_else(|e| fail(&format!("blob: {e}")));
    let tree = g
        .run_text_stdin(
            &["mktree"],
            format!("100644 blob {blob}\t{name}\n").as_bytes(),
        )
        .unwrap_or_else(|e| fail(&format!("tree: {e}")));
    let mut args = vec![
        "commit-tree".to_string(),
        tree,
        "-m".to_string(),
        name.to_string(),
    ];
    if let Some(p) = parent {
        args.push("-p".to_string());
        args.push(p.to_string());
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    oid(&g
        .run_text(&refs)
        .unwrap_or_else(|e| fail(&format!("commit: {e}"))))
}

/// An annotated tag of `target` (of type `kind`) with `message`.
fn tag(g: &Git, target: &Oid, kind: &str, name: &str, message: &str) -> Oid {
    let text = format!(
        "object {target}\ntype {kind}\ntag {name}\ntagger t <t@example.invalid> 1700000000 +0000\n\n{message}\n"
    );
    oid(&g
        .run_text_stdin(&["mktag"], text.as_bytes())
        .unwrap_or_else(|e| fail(&format!("mktag: {e}"))))
}

/// A segment's prerequisites are the commits its new commits stand
/// on (Git's boundary), not every archived tip: a linear history archived
/// push by push lists one prerequisite per segment, so the manifest grows
/// linearly with its versions.
#[test]
fn prerequisites_are_the_boundary_only() {
    let (m, g) = mirror("split-boundary");
    let mut tips = Vec::new();
    let mut parent = None;
    for n in 0..5u64 {
        let c = commit(&g, parent.as_ref(), &format!("f{n}"), &noise(64, n));
        tips.push(c.clone());
        parent = Some(c);
    }
    let (Some(last), Some(before)) = (tips.last(), tips.get(3)) else {
        fail("five commits");
    };
    let plan = SegmentPlan {
        tips: vec![last.clone()],
        exclude: tips.iter().take(4).cloned().collect(),
        prerequisites: Vec::new(),
    };
    let seg = build_segment(&m, &plan).unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        seg.desc.prerequisites,
        vec![before.clone()],
        "only the parent"
    );
}

/// The leading part taken is the longest whose bound (uncompressed
/// bytes, entry and header overheads) fits: eight small commits and two large
/// ones, the part holds the eight and the first large one, and its bundle
/// fits the cap.
#[test]
fn takes_the_longest_leading_part_that_fits() {
    let (m, g) = mirror("split-prefix");
    let mut parent = None;
    let mut commits = Vec::new();
    for n in 0..8u64 {
        let c = commit(
            &g,
            parent.as_ref(),
            &format!("small{n}"),
            &noise(8 * 1024, n),
        );
        commits.push(c.clone());
        parent = Some(c);
    }
    for n in 0..2u64 {
        let c = commit(
            &g,
            parent.as_ref(),
            &format!("big{n}"),
            &noise(120 * 1024, 100 + n),
        );
        commits.push(c.clone());
        parent = Some(c);
    }
    let (Some(ninth), Some(last)) = (commits.get(8), commits.last()) else {
        fail("ten commits");
    };
    let plan = SegmentPlan {
        tips: vec![last.clone()],
        exclude: Vec::new(),
        prerequisites: Vec::new(),
    };
    let cap = 230 * 1024;
    let part = fitting_part(&m, &plan, cap)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("a part fits"));
    assert_eq!(
        part.desc.tips,
        vec![ninth.clone()],
        "eight small and the first large"
    );
    assert!(part.bytes.len() <= cap);
}

/// A tag of a tag of a tag, all new and too large together: the
/// split takes the innermost tag first, then the next, never giving up
/// (the chain is walked in full, however deep: see the next test).
#[test]
fn cuts_nested_tag_chains() {
    let (m, g) = mirror("split-tags");
    let a = commit(&g, None, "a", b"archived");
    let t1 = tag(&g, &a, "commit", "t1", &noisy_text(150 * 1024, 1));
    let t2 = tag(&g, &t1, "tag", "t2", &noisy_text(150 * 1024, 2));
    let t3 = tag(&g, &t2, "tag", "t3", &noisy_text(150 * 1024, 3));
    // Parts are chosen by their uncompressed bound: one 150 KiB tag fits
    // 200 KiB, two do not (whatever they would pack to).
    let cap = 200 * 1024;
    let mut exclude = vec![a.clone()];
    for want in [&t1, &t2] {
        let plan = SegmentPlan {
            tips: vec![t3.clone()],
            exclude: exclude.clone(),
            prerequisites: Vec::new(),
        };
        let part = fitting_part(&m, &plan, cap)
            .unwrap_or_else(|e| fail(&format!("{e}")))
            .unwrap_or_else(|| fail("one tag fits"));
        assert_eq!(&part.desc.tips, &vec![want.clone()], "innermost first");
        exclude.push(want.clone());
        exclude.sort();
    }
    let last = SegmentPlan {
        tips: vec![t3.clone()],
        exclude,
        prerequisites: Vec::new(),
    };
    let part = fitting_part(&m, &last, cap)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("the outer tag fits"));
    assert_eq!(part.desc.tips, vec![t3]);
}

/// A chain of 1,200 nested tags (more than any walk limit), then a
/// large inner one: the units are ordered innermost first over the whole
/// chain, so the first part holds the innermost tags, listed by one tip (the
/// outermost one taken), not one tip per tag.
#[test]
fn walks_whole_tag_chains() {
    let (m, g) = mirror("split-deep");
    let a = commit(&g, None, "a", b"archived");
    let big = tag(&g, &a, "commit", "big", &noisy_text(150 * 1024, 9));
    let mut cur = big.clone();
    for n in 0..1200 {
        cur = tag(&g, &cur, "tag", &format!("t{n}"), "small");
    }
    let plan = SegmentPlan {
        tips: vec![cur.clone()],
        exclude: vec![a],
        prerequisites: Vec::new(),
    };
    let part = fitting_part(&m, &plan, 200 * 1024)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("the innermost tags fit"));
    // One tip, the outer frontier of the tags taken (not one per tag, not
    // the whole chain), and the large innermost tag among them (its bytes).
    assert_eq!(part.desc.tips.len(), 1, "one tip per chain");
    assert_ne!(part.desc.tips, vec![cur], "not the whole chain");
    assert!(
        !part.desc.tips.contains(&big),
        "the frontier is above the large tag"
    );
    assert!(part.bytes.len() > 70 * 1024, "the large tag is in the part");
    assert!(part.bytes.len() <= 200 * 1024);
}

/// Commits sharing blobs: three roots each bring a 90 KiB blob,
/// and a merge of all three holds them together. With room for two blobs,
/// the greedy split takes two roots, then the third with the merge (which
/// costs only its tree and itself once its parents are in), whatever the
/// topological order.
#[test]
fn shared_blobs_across_roots_still_split() {
    let (m, g) = mirror("split-shared");
    let blob = |n: u64| noise(90 * 1024, 50 + n);
    let a = commit(&g, None, "a", &blob(1));
    let b = commit(&g, None, "b", &blob(2));
    let c = commit(&g, None, "c", &blob(3));
    let mut tree = String::new();
    for (name, n) in [("a", 1u64), ("b", 2), ("c", 3)] {
        let oid = g
            .run_text_stdin(&["hash-object", "-w", "--stdin"], &blob(n))
            .unwrap_or_else(|e| fail(&format!("{e}")));
        tree.push_str(&format!("100644 blob {oid}\t{name}\n"));
    }
    let t = g
        .run_text_stdin(&["mktree"], tree.as_bytes())
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let d = oid(&g
        .run_text(&[
            "commit-tree",
            &t,
            "-p",
            a.as_str(),
            "-p",
            b.as_str(),
            "-p",
            c.as_str(),
            "-m",
            "merge",
        ])
        .unwrap_or_else(|e| fail(&format!("{e}"))));
    let all = [a.clone(), b.clone(), c.clone(), d.clone()];
    // Room for two blobs.
    let cap = 200 * 1024;
    let mut exclude: Vec<Oid> = Vec::new();
    let mut rounds = 0;
    while !exclude.contains(&d) {
        assert!(rounds < 10, "it ends");
        let p = SegmentPlan {
            tips: vec![d.clone()],
            exclude: exclude.clone(),
            prerequisites: Vec::new(),
        };
        let part = fitting_part(&m, &p, cap)
            .unwrap_or_else(|e| fail(&format!("{e}")))
            .unwrap_or_else(|| fail(&format!("a part fits (round {rounds})")));
        assert!(part.bytes.len() <= cap);
        exclude.extend(part.desc.tips.iter().cloned());
        exclude.sort();
        exclude.dedup();
        rounds += 1;
    }
    assert_eq!(rounds, 2, "two roots, then the third with the merge");
    // The merge's tip covers every root: the segments together hold them all.
    for x in &all {
        assert!(
            g.run_bytes(
                &["merge-base", "--is-ancestor", x.as_str(), d.as_str()],
                None
            )
            .is_ok(),
            "{x} archived under the merge"
        );
    }
}

/// A bundle of incompressible content never exceeds its bound
/// (zlib's worst case: level 9 makes such data slightly larger).
#[test]
fn incompressible_bundles_stay_under_their_bound() {
    let (m, g) = mirror("split-bound");
    let mut parent = None;
    let mut tips = Vec::new();
    for n in 0..3u64 {
        let c = commit(
            &g,
            parent.as_ref(),
            &format!("x{n}"),
            &noise(3 * 1024 * 1024 + 7, 200 + n),
        );
        tips.push(c.clone());
        parent = Some(c);
    }
    let Some(last) = tips.last() else {
        fail("three commits");
    };
    let plan = SegmentPlan {
        tips: vec![last.clone()],
        exclude: Vec::new(),
        prerequisites: Vec::new(),
    };
    let seg = build_segment(&m, &plan).unwrap_or_else(|e| fail(&format!("{e}")));
    let bound =
        segment_bound(&m, &plan.tips, &plan.exclude).unwrap_or_else(|e| fail(&format!("{e}")));
    let uncompressed = 3 * (3 * 1024 * 1024 + 7) as u64;
    assert!(
        seg.bytes.len() as u64 > uncompressed,
        "incompressible: it grew"
    );
    assert!(
        seg.bytes.len() as u64 <= bound,
        "{} <= {bound}",
        seg.bytes.len()
    );
}

/// What a part measures is what it packs, whatever tips it keeps.
/// Archived root `a` holds a 90 KiB blob. Not archived yet: an unrelated
/// root `c` reusing `a`'s tree, an unrelated root `d` with a new 90 KiB blob,
/// and a merge `b` of `a` and `d` adding 80 KiB. `c` brings nothing new (the
/// archive has `a`'s blob, though Git alone would pack it again: `c` never
/// reaches `a`), and no part, alone or with others, packs `a`'s blob again.
#[test]
fn parts_pack_exactly_what_they_measure() {
    let (m, g) = mirror("split-exact");
    let a = commit(&g, None, "a", &noise(90 * 1024, 70));
    let a_tree = g
        .run_text(&["rev-parse", &format!("{a}^{{tree}}")])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let c = oid(&g
        .run_text(&["commit-tree", a_tree.trim(), "-m", "c"])
        .unwrap_or_else(|e| fail(&format!("{e}"))));
    let d = commit(&g, None, "d", &noise(90 * 1024, 71));
    let a_blob = g
        .run_text(&["rev-parse", &format!("{a}:a")])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let d_blob = g
        .run_text(&["rev-parse", &format!("{d}:d")])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let new_blob = g
        .run_text_stdin(&["hash-object", "-w", "--stdin"], &noise(80 * 1024, 72))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let tree = g
        .run_text_stdin(
            &["mktree"],
            format!(
                "100644 blob {}\ta\n100644 blob {}\td\n100644 blob {}\tnew\n",
                a_blob.trim(),
                d_blob.trim(),
                new_blob.trim()
            )
            .as_bytes(),
        )
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let b = oid(&g
        .run_text(&[
            "commit-tree",
            tree.trim(),
            "-p",
            a.as_str(),
            "-p",
            d.as_str(),
            "-m",
            "b",
        ])
        .unwrap_or_else(|e| fail(&format!("{e}"))));
    // `c` alone brings its commit object only.
    let c_alone = segment_bound(&m, slice::from_ref(&c), slice::from_ref(&a))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(c_alone < 8 * 1024, "c brings no blob: {c_alone}");
    // Room for `c` and `d` (90 KiB), not `b` (80 KiB) with them: the first
    // part keeps tips `c` and `d` only, where Git alone would pack `a`'s blob
    // again (no edge to `a` any more) and overflow.
    let cap = 150 * 1024;
    let mut exclude = vec![a.clone()];
    let (mut rounds, mut packed) = (0, 0usize);
    while !(exclude.contains(&b) && exclude.contains(&c)) {
        assert!(rounds < 10, "it ends");
        let plan = SegmentPlan {
            tips: vec![b.clone(), c.clone()],
            exclude: exclude.clone(),
            prerequisites: Vec::new(),
        };
        let part = fitting_part(&m, &plan, cap)
            .unwrap_or_else(|e| fail(&format!("{e}")))
            .unwrap_or_else(|| fail(&format!("a part fits (round {rounds})")));
        let bound =
            segment_bound(&m, &part.desc.tips, &exclude).unwrap_or_else(|e| fail(&format!("{e}")));
        assert!(
            part.bytes.len() <= cap,
            "round {rounds}: {}",
            part.bytes.len()
        );
        assert!(part.bytes.len() as u64 <= bound, "packed within its bound");
        packed += part.bytes.len();
        exclude.extend(part.desc.tips.iter().cloned());
        exclude.sort();
        exclude.dedup();
        rounds += 1;
    }
    assert_eq!(rounds, 2, "c and d, then b");
    // 90 KiB of `d` and 80 KiB of `b`, never `a`'s 90 KiB again.
    assert!(packed < 186 * 1024, "{packed} bytes packed");
}

/// A segment's pack is self-contained, and any valid path fits.
/// (a) A child changing a few bytes of its archived parent's 1 MiB file: the
/// child's segment indexes alone (no delta against an object outside it), so
/// rebuilding a mirror from segments appends nothing. (b) A commit whose
/// file sits 6,000 bytes deep (longer than a line `pack-objects` reads) is
/// archived, and its bundle unbundles into an empty repository.
#[test]
fn segments_are_self_contained_and_take_long_paths() {
    let (m, g) = mirror("split-whole");
    let mut big = noise(1024 * 1024, 90);
    let parent = commit(&g, None, "big", &big);
    if let Some(b) = big.get_mut(500_000..500_008) {
        b.copy_from_slice(b"changed!");
    }
    let child = commit(&g, Some(&parent), "big", &big);
    let plan = SegmentPlan {
        tips: vec![child.clone()],
        exclude: vec![parent.clone()],
        prerequisites: Vec::new(),
    };
    let seg = build_segment(&m, &plan).unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        seg.desc.prerequisites,
        vec![parent.clone()],
        "the parent is a prerequisite"
    );
    let pack_at = seg
        .bytes
        .windows(2)
        .position(|w| w == b"\n\n")
        .map(|i| i + 2)
        .unwrap_or_else(|| fail("a bundle header"));
    let pack = seg.bytes.get(pack_at..).unwrap_or_default();
    let alone = fresh_dir("split-whole-alone");
    let g_alone = Git::new(&alone);
    g_alone
        .run_text(&["init", "-q", "--bare", "."])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    // Without --fix-thin: a thin pack would fail here (unresolved deltas).
    g_alone
        .run_bytes(&["index-pack", "--stdin"], Some(pack))
        .unwrap_or_else(|e| fail(&format!("the segment's pack is self-contained: {e}")));

    // (b) 30 directories of 200 bytes each, then the file.
    let blob = g
        .run_text_stdin(&["hash-object", "-w", "--stdin"], b"deep\n")
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let mut entry = format!("100644 blob {}\tfile.txt\n", blob.trim());
    for level in 0..30 {
        let tree = g
            .run_text_stdin(&["mktree"], entry.as_bytes())
            .unwrap_or_else(|e| fail(&format!("{e}")));
        let name = format!("{level:03}{}", "d".repeat(197));
        entry = format!("040000 tree {}\t{name}\n", tree.trim());
    }
    let root = g
        .run_text_stdin(&["mktree"], entry.as_bytes())
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let deep = oid(&g
        .run_text(&["commit-tree", root.trim(), "-m", "deep"])
        .unwrap_or_else(|e| fail(&format!("{e}"))));
    let plan = SegmentPlan {
        tips: vec![deep.clone()],
        exclude: Vec::new(),
        prerequisites: Vec::new(),
    };
    let seg = build_segment(&m, &plan).unwrap_or_else(|e| fail(&format!("a 6,000-byte path: {e}")));
    let dir = fresh_dir("split-deep");
    let file = dir.join("deep.bundle");
    std::fs::write(&file, &seg.bytes).unwrap_or_else(|e| fail(&format!("{e}")));
    let fresh = Git::new(&dir);
    fresh
        .run_text(&["init", "-q", "--bare", "fresh.git"])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let file_arg = file.display().to_string();
    let listed = Git::new(&dir.join("fresh.git"))
        .run_text(&["bundle", "unbundle", &file_arg])
        .unwrap_or_else(|e| fail(&format!("unbundle: {e}")));
    assert!(listed.contains(deep.as_str()), "{listed}");
    let path = Git::new(&dir.join("fresh.git"))
        .run_text(&["ls-tree", "-r", "--name-only", deep.as_str()])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(path.trim().len() > 6000, "the deep path came back whole");
}

/// A merge of many archived parents walks in time linear in its
/// parents (each diffed only against its first parent: the parent list is
/// printed once, not once per parent), and is placed in one part.
#[test]
fn a_merge_of_many_parents_walks_linearly() {
    let (m, g) = mirror("split-octopus");
    let base = commit(&g, None, "a", b"same tree\n");
    let tree = g
        .run_text(&["rev-parse", &format!("{base}^{{tree}}")])
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let mut parents = vec![base.clone()];
    for i in 1..1500 {
        let c = g
            .run_text(&["commit-tree", tree.trim(), "-m", &format!("p{i}")])
            .unwrap_or_else(|e| fail(&format!("{e}")));
        parents.push(oid(&c));
    }
    let blob = g
        .run_text_stdin(&["hash-object", "-w", "--stdin"], &noise(40 * 1024, 91))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let merged = g
        .run_text_stdin(
            &["mktree"],
            format!(
                "100644 blob {}\ta\n100644 blob {}\tnew\n",
                g.run_text(&["rev-parse", &format!("{base}:a")])
                    .unwrap_or_else(|e| fail(&format!("{e}")))
                    .trim(),
                blob.trim()
            )
            .as_bytes(),
        )
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let mut args = vec![
        "commit-tree".to_string(),
        merged.trim().to_string(),
        "-m".to_string(),
        "octopus".to_string(),
    ];
    for p in &parents {
        args.push("-p".to_string());
        args.push(p.to_string());
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let octopus = oid(&g.run_text(&refs).unwrap_or_else(|e| fail(&format!("{e}"))));
    let plan = SegmentPlan {
        tips: vec![octopus.clone()],
        exclude: parents.clone(),
        prerequisites: Vec::new(),
    };
    let started = std::time::Instant::now();
    let part = fitting_part(&m, &plan, 64 * 1024 * 1024)
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("the merge fits"));
    assert!(started.elapsed().as_secs() < 30, "{:?}", started.elapsed());
    assert_eq!(part.desc.tips, vec![octopus], "the merge, in one part");
    assert_eq!(
        part.desc.prerequisites.len(),
        1500,
        "every parent a prerequisite"
    );
}
