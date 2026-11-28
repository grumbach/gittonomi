//! Archive steps between "mirror is fresh" and "manifest is ready to sign".

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use forge_core::digest::{Digest, Oid};
use forge_core::manifest::{
    ForgeInfo, Manifest, Prev, SegmentDesc, MAX_SEGMENT_BYTES, PIECE_SIZE, SCHEMA,
};
use forge_core::pieces::piece_hashes;

use sha1::{Digest as _, Sha1};

use crate::git::GitError;
use crate::mirror::{Mirror, Snapshot, ARCHIVE_TIPS};
use crate::restore::SegmentFetch;

/// POC limit on a mirror's packed size.
pub const MAX_MIRROR_BYTES: u64 = 256 * 1024 * 1024;

/// Who/what is being archived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveContext {
    /// Stable archive id.
    pub archive_id: Digest,
    /// Forge metadata at job time.
    pub forge: ForgeInfo,
    /// Reserved, always 1.
    pub epoch: u32,
}

/// Objects to put in the next segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentPlan {
    /// New tips (sorted, unique).
    pub tips: Vec<Oid>,
    /// Already archived tips to exclude (sorted, unique).
    pub exclude: Vec<Oid>,
    /// Bundle prerequisites: the excluded commits the new commits have as
    /// parents (Git's boundary), which is all a thin pack can delta against.
    /// [`build_segment_capped`] computes them from `tips` and `exclude`;
    /// this field only reports them.
    pub prerequisites: Vec<Oid>,
}

/// The boundary of `tips` excluding `exclude`: the excluded commits that are
/// parents of commits `tips` brings (`rev-list --boundary`). These are a
/// segment's prerequisites, as `git bundle create` lists them: only what the
/// new commits stand on, not every archived tip, so a manifest does not grow
/// with the square of its versions.
///
/// # Errors
/// Git failures.
pub fn boundary(mirror: &Mirror, tips: &[Oid], exclude: &[Oid]) -> Result<Vec<Oid>, PipelineError> {
    let mut revs = String::new();
    for t in tips {
        revs.push_str(&format!("{t}\n"));
    }
    for e in exclude {
        revs.push_str(&format!("^{e}\n"));
    }
    let out = mirror.git().run_bytes(
        &["rev-list", "--boundary", "--stdin"],
        Some(revs.as_bytes()),
    )?;
    let text = String::from_utf8_lossy(&out);
    let mut found = Vec::new();
    for line in text.lines() {
        if let Some(b) = line.strip_prefix('-') {
            found.push(Oid::parse(b).map_err(|e| PipelineError::Mirror(format!("rev-list: {e}")))?);
        }
    }
    Ok(sorted_unique(found))
}

/// Outcome of comparing a snapshot with the current manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prepared {
    /// Refs and HEAD unchanged.
    NoChange,
    /// Something changed; `plan` is `None` for ref-only changes.
    Changes {
        /// New objects to archive, if any.
        plan: Option<SegmentPlan>,
    },
}

/// A built segment.
#[derive(Debug, Clone)]
pub struct BuiltSegment {
    /// Exact bundle bytes.
    pub bytes: Vec<u8>,
    /// Descriptor (address not yet known).
    pub desc: SegmentDesc,
}

/// Pipeline failures.
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    /// Git failed.
    #[error(transparent)]
    Git(#[from] GitError),
    /// Repository shape not supported by the POC.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// A POC limit was exceeded.
    #[error("limit exceeded: {0}")]
    Limit(String),
    /// The mirror invariant does not hold.
    #[error("mirror invariant broken: {0}")]
    Mirror(String),
    /// Visibility changed since the last manifest; the archive is frozen.
    #[error("visibility_changed: archive frozen until an operator acts")]
    VisibilityChanged,
}

fn sorted_unique(mut v: Vec<Oid>) -> Vec<Oid> {
    v.sort();
    v.dedup();
    v
}

/// Peel many object ids to commits with one `cat-file --batch-check` call
/// (`None` where the object is missing or does not peel to a commit).
fn peel_commits(mirror: &Mirror, oids: &[Oid]) -> Result<Vec<Option<Oid>>, PipelineError> {
    if oids.is_empty() {
        return Ok(Vec::new());
    }
    let mut input = String::new();
    for o in oids {
        input.push_str(&format!("{o}^{{commit}}\n"));
    }
    let out = mirror.git().run_bytes(
        &["cat-file", "--batch-check=%(objectname) %(objecttype)"],
        Some(input.as_bytes()),
    )?;
    let text = String::from_utf8_lossy(&out);
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() != oids.len() {
        return Err(PipelineError::Mirror(format!(
            "peel: {} answers for {} objects",
            lines.len(),
            oids.len()
        )));
    }
    Ok(lines
        .iter()
        .map(|l| match l.split_once(' ') {
            Some((oid, "commit")) => Oid::parse(oid).ok(),
            _ => None,
        })
        .collect())
}

/// Retained tips (`snapshot.retained`, history the forge kept after a rewind or
/// deletion) that the archive does not hold yet: not an archived tip, not a
/// current ref target, and with at least one object outside the archived
/// closure and the current refs. Covered ones need no segment and no version.
///
/// # Errors
/// Git failures (a retained object missing from the mirror included).
pub fn uncovered_retained(
    mirror: &Mirror,
    retained: &[Oid],
    archived: &[Oid],
    ref_oids: &[Oid],
) -> Result<Vec<Oid>, PipelineError> {
    let candidates: Vec<&Oid> = retained
        .iter()
        .filter(|o| !archived.contains(o) && !ref_oids.contains(o))
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut exclude = String::new();
    for e in archived.iter().chain(ref_oids) {
        exclude.push_str(&format!("^{e}\n"));
    }
    let adds_objects = |tips: &[&Oid]| -> Result<bool, PipelineError> {
        let mut revs = String::new();
        for t in tips {
            revs.push_str(&format!("{t}\n"));
        }
        revs.push_str(&exclude);
        let out = mirror
            .git()
            .run_bytes(&["rev-list", "--objects", "--stdin"], Some(revs.as_bytes()))?;
        Ok(!out.iter().all(u8::is_ascii_whitespace))
    };
    // One walk answers the common case (everything covered); only then one per tip.
    if !adds_objects(&candidates)? {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for c in candidates {
        if adds_objects(&[c])? {
            out.push(c.clone());
        }
    }
    Ok(sorted_unique(out))
}

/// Check support and limits, compare with `current`, and plan the next segment.
///
/// `forge` is the forge metadata frozen with the snapshot: a rename alone yields
/// a (zero-segment) change, and a visibility change freezes the archive.
/// Retained history the archive lacks (see [`uncovered_retained`]) is a change
/// too: its tips go into the segment, so no rewritten commit is ever skipped.
///
/// # Errors
/// [`PipelineError`] for unsupported shapes, limits, a visibility change or a
/// broken mirror invariant.
pub fn prepare(
    mirror: &Mirror,
    snapshot: &Snapshot,
    current: Option<&Manifest>,
    forge: &ForgeInfo,
) -> Result<Prepared, PipelineError> {
    if let Some(cur) = current {
        if cur.forge.visibility != forge.visibility {
            return Err(PipelineError::VisibilityChanged);
        }
    }
    let format = mirror.object_format()?;
    if format != "sha1" {
        return Err(PipelineError::Unsupported(format!(
            "object format {format}"
        )));
    }
    let size = mirror.stored_bytes();
    if size > MAX_MIRROR_BYTES {
        return Err(PipelineError::Limit(format!("mirror is {size} bytes")));
    }
    for r in &snapshot.refs {
        if !forge_core::manifest::valid_ref_name(&r.name) {
            // Only a change the hooks could not see brings one (a branch
            // renamed in Gitea's pages: Git renames outside a ref
            // transaction): the owner can undo it.
            return Err(PipelineError::Unsupported(format!(
                "ref name {:?} cannot be archived (names are ASCII only: no accented or non-Latin letters): rename it in Gitea to an ordinary name, and archiving resumes",
                r.name
            )));
        }
    }
    let ref_oids: Vec<Oid> = snapshot.refs.iter().map(|r| r.oid.clone()).collect();
    for (r, peeled) in snapshot.refs.iter().zip(peel_commits(mirror, &ref_oids)?) {
        if peeled.is_none() {
            return Err(PipelineError::Unsupported(format!(
                "{} does not peel to a commit",
                r.name
            )));
        }
    }
    let archived = current.map(Manifest::archived_tips).unwrap_or_default();
    let retained = uncovered_retained(mirror, &snapshot.retained, &archived, &ref_oids)?;
    for (oid, peeled) in retained.iter().zip(peel_commits(mirror, &retained)?) {
        if peeled.is_none() {
            return Err(PipelineError::Unsupported(format!(
                "retained object {oid} does not peel to a commit"
            )));
        }
    }
    if let Some(cur) = current {
        if cur.refs == snapshot.refs
            && cur.head == snapshot.head
            && cur.forge.full_name == forge.full_name
            && retained.is_empty()
        {
            return Ok(Prepared::NoChange);
        }
    }
    let tips = sorted_unique(
        ref_oids
            .iter()
            .chain(&retained)
            .filter(|o| !archived.contains(o))
            .cloned()
            .collect(),
    );
    if tips.is_empty() {
        return Ok(Prepared::Changes { plan: None });
    }
    // One Git process for every archived tip (they only grow).
    if !mirror.has_objects(&archived)? {
        return Err(PipelineError::Mirror(
            "an archived tip is missing; rehydrate first".to_string(),
        ));
    }
    let prerequisites = boundary(mirror, &tips, &archived)?;
    // Refs moved onto already archived objects (e.g. a branch moved backward)
    // need no segment: only ref-map changes.
    let mut revs = String::new();
    for t in &tips {
        revs.push_str(&format!("{t}\n"));
    }
    for e in &archived {
        revs.push_str(&format!("^{e}\n"));
    }
    let new_objects = mirror
        .git()
        .run_bytes(&["rev-list", "--objects", "--stdin"], Some(revs.as_bytes()))?;
    if new_objects.iter().all(u8::is_ascii_whitespace) {
        return Ok(Prepared::Changes { plan: None });
    }
    Ok(Prepared::Changes {
        plan: Some(SegmentPlan {
            tips,
            exclude: archived,
            prerequisites: sorted_unique(prerequisites),
        }),
    })
}

/// Which run of `prev`'s segments the new segment `seg` replaces, as
/// `(first, end)` (end exclusive): the segments all of whose tips are tips of
/// `seg`. A segment built from the tips of the consecutive run `first..end`,
/// excluding the tips before `first`, holds every object of that run (each of
/// those segments excluded only tips before it), and its prerequisites are in
/// the segments before `first`; so it can stand in for the run, in its place,
/// and the list stays complete and applies in order. A checkpoint replaces the
/// whole list. `None` for an incremental segment: its tips are never already
/// archived (`prepare` leaves archived tips out), so it replaces nothing; and
/// for tips covering a non-consecutive set, which this pipeline never builds.
#[must_use]
pub fn replaced_run(prev: &Manifest, seg: &SegmentDesc) -> Option<(usize, usize)> {
    let covered: Vec<bool> = prev
        .segments
        .iter()
        .map(|s| s.tips.iter().all(|t| seg.tips.binary_search(t).is_ok()))
        .collect();
    let first = covered.iter().position(|c| *c)?;
    let end = first + covered.iter().skip(first).take_while(|c| **c).count();
    covered
        .iter()
        .skip(end)
        .all(|c| !*c)
        .then_some((first, end))
}

/// The most output the splitter's commit walk may produce (one line per
/// commit and per path a commit changes against its first parent). The forge
/// measures each push's walk (the same lines; one over 256 MiB is refused),
/// and admission keeps the walks of an archive's accepted changes not
/// archived yet within this, together.
pub const WALK_OUTPUT_CAP: usize = 1024 * 1024 * 1024;

/// Bytes a bundle header takes per tip or prerequisite line, at most.
pub const HEADER_LINE_BYTES: u64 = 128;

/// The most bytes a segment holding objects of `sizes` (uncompressed) can
/// take, whatever Git does with deltas: each object stored whole, deflated
/// at worst as zlib's `deflateBound` allows (`n + n/4096 + n/16384 + 13`,
/// and the zlib wrapper's 6: bounded here by `n/2048` and 64 bytes per
/// object, entry header included), the pack's header and trailer, and
/// `lines` bundle header lines. Additive: the bound of a union of disjoint
/// object sets is at most the sum of their bounds.
#[must_use]
pub fn bytes_bound(object_bytes: u64, objects: u64, lines: u64) -> u64 {
    object_bytes
        .saturating_add(object_bytes / 2048)
        .saturating_add(objects.saturating_mul(64))
        .saturating_add(lines.saturating_mul(HEADER_LINE_BYTES))
        .saturating_add(1024)
}

/// The objects reachable from `tips` and from nothing `exclude` reaches,
/// exactly, one object id each (in `rev-list` order; no path names: a path
/// may be longer than a line `pack-objects` reads, or hold a newline). Git alone
/// excludes only the trees of excluded commits next to included ones: a root
/// reusing blobs of an unrelated archived root would bring them again. So
/// every commit `exclude` reaches is excluded by name, and Git told to mark
/// all their trees (`--objects-edge-aggressive`): what a segment lists is
/// exactly what the archive lacks, segments never share an object, and what
/// is measured is what is packed ([`build_segment_capped`] packs this list).
fn object_lines(
    mirror: &Mirror,
    tips: &[Oid],
    exclude: &[Oid],
) -> Result<Vec<String>, PipelineError> {
    let mut revs = String::new();
    for t in tips {
        revs.push_str(&format!("{t}\n"));
    }
    if !exclude.is_empty() {
        let mut excluded = String::new();
        for e in exclude {
            excluded.push_str(&format!("{e}\n"));
        }
        let commits = mirror
            .git()
            .run_bytes(&["rev-list", "--stdin"], Some(excluded.as_bytes()))?;
        for e in exclude {
            revs.push_str(&format!("^{e}\n"));
        }
        for c in String::from_utf8_lossy(&commits).lines() {
            if !c.is_empty() {
                revs.push_str(&format!("^{c}\n"));
            }
        }
    }
    let listed = mirror.git().run_bytes(
        &[
            "rev-list",
            "--objects",
            "--objects-edge-aggressive",
            "--no-object-names",
            "--stdin",
        ],
        Some(revs.as_bytes()),
    )?;
    Ok(String::from_utf8_lossy(&listed)
        .lines()
        // `-<oid>`: an excluded commit (an edge), not an object to pack.
        .filter(|l| !l.is_empty() && !l.starts_with('-'))
        .map(str::to_string)
        .collect())
}

/// The new objects of `tips` excluding `exclude` ([`object_lines`]), with
/// their types and sizes.
fn new_objects(
    mirror: &Mirror,
    tips: &[Oid],
    exclude: &[Oid],
) -> Result<Vec<(String, String, u64)>, PipelineError> {
    let mut listed = String::new();
    for oid in object_lines(mirror, tips, exclude)? {
        listed.push_str(&oid);
        listed.push('\n');
    }
    let sized = mirror.git().run_bytes(
        &[
            "cat-file",
            "--batch-check=%(objectname) %(objecttype) %(objectsize)",
        ],
        Some(listed.as_bytes()),
    )?;
    let mut out = Vec::new();
    for line in String::from_utf8_lossy(&sized).lines() {
        let mut it = line.split(' ');
        let (Some(oid), Some(kind), Some(size)) = (it.next(), it.next(), it.next()) else {
            return Err(PipelineError::Mirror(format!("cat-file: {line}")));
        };
        let size = size
            .parse::<u64>()
            .map_err(|_| PipelineError::Mirror(format!("cat-file: {line}")))?;
        out.push((oid.to_string(), kind.to_string(), size));
    }
    Ok(out)
}

/// The bound ([`bytes_bound`]) of a segment of `tips` excluding `exclude`.
///
/// # Errors
/// Git failures.
pub fn segment_bound(mirror: &Mirror, tips: &[Oid], exclude: &[Oid]) -> Result<u64, PipelineError> {
    segment_measure(mirror, tips, exclude).map(|(bound, _)| bound)
}

/// [`segment_bound`], and how many objects the segment holds.
///
/// # Errors
/// Git failures.
pub fn segment_measure(
    mirror: &Mirror,
    tips: &[Oid],
    exclude: &[Oid],
) -> Result<(u64, u64), PipelineError> {
    let objects = new_objects(mirror, tips, exclude)?;
    let bytes = objects
        .iter()
        .map(|(_, _, s)| *s)
        .fold(0u64, u64::saturating_add);
    let prereqs = boundary(mirror, tips, exclude)?.len() as u64;
    Ok((
        bytes_bound(bytes, objects.len() as u64, tips.len() as u64 + prereqs),
        objects.len() as u64,
    ))
}

/// The largest part of `plan` whose bound ([`bytes_bound`]) fits `cap`,
/// built (it always fits: a bundle never exceeds its bound):
/// - while new commits remain: commits are added greedily, again and again
///   until none more fits, each one whose parents are archived or already in
///   the part, at the cost of its objects not yet in the part (its root tree
///   and what its diff against each parent shows). Admission measured every
///   push against everything accepted before it, so in the order the pushes
///   came every commit fits an empty part: some commit always fits, and when
///   a part is closed the first commit of the next did not fit it, so two
///   consecutive parts exceed `cap` together (which bounds their number:
///   see `payments::interim_bound` in the archiver). Tips: the part's heads.
/// - then the new tag objects, innermost of every chain first (however
///   deep); tips: the outermost selected tag of each chain only.
///
/// `None`: no single unit fits (one commit's objects, or one tag object, over
/// the cap, which push admission refuses).
///
/// # Errors
/// Git failures.
pub fn fitting_part(
    mirror: &Mirror,
    plan: &SegmentPlan,
    cap: usize,
) -> Result<Option<BuiltSegment>, PipelineError> {
    let cap64 = u64::try_from(cap).unwrap_or(u64::MAX);
    let objects = new_objects(mirror, &plan.tips, &plan.exclude)?;
    let index: HashMap<&str, usize> = objects
        .iter()
        .enumerate()
        .map(|(i, (o, _, _))| (o.as_str(), i))
        .collect();
    let commits = commit_candidates(mirror, plan, &index)?;
    if !commits.is_empty() {
        let in_plan: HashSet<&Oid> = commits.iter().map(|(c, _, _)| c).collect();
        let mut chosen_obj = vec![false; objects.len()];
        let mut chosen: HashSet<&Oid> = HashSet::new();
        let (mut bytes, mut count, mut lines) = (0u64, 0u64, 0u64);
        loop {
            let mut added = false;
            for (c, parents, cands) in &commits {
                if chosen.contains(c) {
                    continue;
                }
                if !parents
                    .iter()
                    .all(|p| chosen.contains(p) || !in_plan.contains(p))
                {
                    continue;
                }
                let mut mb = 0u64;
                let mut mc = 0u64;
                for &i in cands {
                    if !chosen_obj.get(i).copied().unwrap_or(true) {
                        mb = mb.saturating_add(objects.get(i).map_or(0, |o| o.2));
                        mc += 1;
                    }
                }
                let l = lines + 1 + parents.len() as u64;
                if bytes_bound(bytes.saturating_add(mb), count + mc, l) > cap64 {
                    continue;
                }
                for &i in cands {
                    if let Some(slot) = chosen_obj.get_mut(i) {
                        *slot = true;
                    }
                }
                chosen.insert(c);
                bytes = bytes.saturating_add(mb);
                count += mc;
                lines = l;
                added = true;
            }
            if !added {
                break;
            }
        }
        if chosen.is_empty() {
            return Ok(None);
        }
        let parents_of_chosen: HashSet<&Oid> = commits
            .iter()
            .filter(|(c, _, _)| chosen.contains(c))
            .flat_map(|(_, ps, _)| ps.iter())
            .collect();
        let heads = sorted_unique(
            chosen
                .iter()
                .filter(|c| !parents_of_chosen.contains(**c))
                .map(|c| (*c).clone())
                .collect(),
        );
        let part = SegmentPlan {
            tips: heads,
            exclude: plan.exclude.clone(),
            prerequisites: Vec::new(),
        };
        return build_segment_capped(mirror, &part, cap).map(Some);
    }
    // No new commits: the new tag objects, innermost first.
    let units = tag_units(mirror, plan, &objects)?;
    let mut bytes = 0u64;
    let mut best = 0usize;
    for (k, (_, size, _)) in units.iter().enumerate() {
        bytes = bytes.saturating_add(*size);
        if bytes_bound(bytes, k as u64 + 1, k as u64 + 1) > cap64 {
            break;
        }
        best = k + 1;
    }
    if best == 0 {
        return Ok(None);
    }
    // Tips: the selected tags no other selected tag points at (the outer
    // frontier of each chain), and the plain tips selected.
    let selected = units.get(..best).unwrap_or_default();
    let pointed: HashSet<&Oid> = selected.iter().filter_map(|(_, _, t)| t.as_ref()).collect();
    let part = SegmentPlan {
        tips: sorted_unique(
            selected
                .iter()
                .filter(|(o, _, _)| !pointed.contains(o))
                .map(|(o, _, _)| o.clone())
                .collect(),
        ),
        exclude: plan.exclude.clone(),
        prerequisites: Vec::new(),
    };
    build_segment_capped(mirror, &part, cap).map(Some)
}

/// New commits of `plan`, oldest first (topological), with their parents and
/// the indexes (into `index`) of the new objects each can bring: the commit,
/// its root tree, and what its diff against its first parent shows (trees
/// included; everything, for a root). An object of a commit that none of
/// these show is in its first parent, which is archived or in the part
/// before it (a commit is taken only after all its parents). One line per
/// commit and per changed path: linear in parents (a diff against every
/// parent would repeat them all for each), within a cap and a deadline.
#[allow(clippy::type_complexity)]
fn commit_candidates(
    mirror: &Mirror,
    plan: &SegmentPlan,
    index: &HashMap<&str, usize>,
) -> Result<Vec<(Oid, Vec<Oid>, Vec<usize>)>, PipelineError> {
    let mut revs = String::new();
    for t in &plan.tips {
        revs.push_str(&format!("{t}\n"));
    }
    for e in &plan.exclude {
        revs.push_str(&format!("^{e}\n"));
    }
    let walked = mirror
        .git()
        .clone()
        .with_deadline(Duration::from_secs(900))
        .run_raw_capped(
            &[
                "log",
                "--stdin",
                "--reverse",
                "--topo-order",
                "--format=commit %H %T %P",
                "--raw",
                "-t",
                "--diff-merges=first-parent",
                "--root",
                "--no-renames",
                "--no-abbrev",
            ],
            Some(revs.as_bytes()),
            WALK_OUTPUT_CAP,
        )?;
    if let Some(detail) = walked.limited {
        return Err(PipelineError::Limit(format!("commit walk: {detail}")));
    }
    if walked.code != Some(0) {
        return Err(PipelineError::Mirror(format!(
            "log: {}",
            walked.stderr.trim()
        )));
    }
    let out = walked.stdout;
    let parse = |l: &str| Oid::parse(l).map_err(|e| PipelineError::Mirror(format!("log: {e}")));
    let text = String::from_utf8_lossy(&out);
    let mut commits: Vec<(Oid, Vec<Oid>, Vec<usize>)> = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("commit ") {
            let mut it = rest.split_whitespace();
            let (Some(c), Some(tree)) = (it.next(), it.next()) else {
                return Err(PipelineError::Mirror(format!("log: {line}")));
            };
            let parents = it.map(parse).collect::<Result<Vec<_>, _>>()?;
            // `-m` repeats a merge once per parent: one entry per commit.
            if commits
                .last()
                .is_some_and(|(last, _, _)| last.as_str() == c)
            {
                continue;
            }
            let mut cands = Vec::new();
            for o in [c, tree] {
                if let Some(i) = index.get(o) {
                    cands.push(*i);
                }
            }
            commits.push((parse(c)?, parents, cands));
        } else if line.starts_with(':') {
            let fields = line.split('\t').next().unwrap_or_default();
            let Some(oid) = fields.split_whitespace().nth(3) else {
                return Err(PipelineError::Mirror(format!("log: {line}")));
            };
            if let (Some(i), Some(entry)) = (index.get(oid), commits.last_mut()) {
                entry.2.push(*i);
            }
        }
    }
    for entry in &mut commits {
        entry.2.sort_unstable();
        entry.2.dedup();
    }
    Ok(commits)
}

/// The new tag objects of a plan without new commits, innermost first: a
/// tag's depth is the number of new tags below it (its target, its target's
/// target...), counted in full however deep, from the targets read in one
/// `cat-file --batch`. Then the tips that are not new tags (refs moved onto
/// archived objects). Every prefix is closed under "inner", so its objects
/// only grow with it.
fn tag_units(
    mirror: &Mirror,
    plan: &SegmentPlan,
    objects: &[(String, String, u64)],
) -> Result<Vec<(Oid, u64, Option<Oid>)>, PipelineError> {
    let tags: Vec<&(String, String, u64)> = objects.iter().filter(|(_, k, _)| k == "tag").collect();
    let mut input = String::new();
    for (o, _, _) in &tags {
        input.push_str(o);
        input.push('\n');
    }
    let body = mirror
        .git()
        .run_bytes(&["cat-file", "--batch"], Some(input.as_bytes()))?;
    // `<oid> tag <size>\n<content>\n` per object: the target is the content's
    // first line, `object <oid>`.
    let mut target: HashMap<String, String> = HashMap::new();
    let mut rest: &[u8] = &body;
    while !rest.is_empty() {
        let Some(nl) = rest.iter().position(|b| *b == b'\n') else {
            break;
        };
        let header = String::from_utf8_lossy(rest.get(..nl).unwrap_or_default()).to_string();
        let mut it = header.split(' ');
        let (Some(oid), Some(_kind), Some(size)) = (it.next(), it.next(), it.next()) else {
            return Err(PipelineError::Mirror(format!("cat-file --batch: {header}")));
        };
        let size: usize = size
            .parse()
            .map_err(|_| PipelineError::Mirror(format!("cat-file --batch: {header}")))?;
        let content = rest.get(nl + 1..nl + 1 + size).unwrap_or_default();
        let first = content.split(|b| *b == b'\n').next().unwrap_or_default();
        if let Some(t) = String::from_utf8_lossy(first).strip_prefix("object ") {
            target.insert(oid.to_string(), t.trim().to_string());
        }
        rest = rest.get(nl + 1 + size + 1..).unwrap_or_default();
    }
    let is_new_tag: HashSet<&str> = tags.iter().map(|(o, _, _)| o.as_str()).collect();
    let mut depth: HashMap<String, u64> = HashMap::new();
    for (o, _, _) in &tags {
        // Walk down to the first target that is not a new tag (iteratively),
        // then assign depths on the way back.
        let mut chain = vec![o.clone()];
        let mut cur = o.clone();
        while let Some(t) = target.get(&cur) {
            if !is_new_tag.contains(t.as_str()) || depth.contains_key(t) || chain.len() > tags.len()
            {
                break;
            }
            chain.push(t.clone());
            cur = t.clone();
        }
        let mut d = chain
            .last()
            .and_then(|last| target.get(last))
            .and_then(|t| depth.get(t))
            .map_or(0, |x| x + 1);
        for c in chain.iter().rev() {
            depth.entry(c.clone()).or_insert(d);
            d = depth.get(c).copied().unwrap_or(d) + 1;
        }
    }
    let mut units: Vec<(u64, Oid, u64, Option<Oid>)> = Vec::new();
    for (o, _, size) in &tags {
        // The target, when it is itself a new tag (an inner one of the chain).
        let inner = target
            .get(o)
            .filter(|t| is_new_tag.contains(t.as_str()))
            .and_then(|t| Oid::parse(t).ok());
        units.push((
            depth.get(o).copied().unwrap_or(0),
            Oid::parse(o).map_err(|e| PipelineError::Mirror(format!("tag: {e}")))?,
            *size,
            inner,
        ));
    }
    units.sort();
    let mut out: Vec<(Oid, u64, Option<Oid>)> =
        units.into_iter().map(|(_, o, s, t)| (o, s, t)).collect();
    for t in &plan.tips {
        if !out.iter().any(|(o, _, _)| o == t) {
            out.push((t.clone(), 0, None));
        }
    }
    Ok(out)
}

/// Compact the longest run of adjacent segments of `current` that fits one
/// segment of `cap` bytes: their bundles, fetched as stored (`fetch`), are
/// concatenated (see [`concatenated_run`]), so the compacted segment is never
/// larger than the segments it replaces (a rebuilt mirror never grows). A
/// run fits when its segments' sizes do (sizes are at most their bounds, so
/// whenever two adjacent bounds fit, as admission guarantees at the segment
/// limit, a run does). Runs are tried longest first (up to eight), and the
/// first whose result `fits` (given it, the bytes of the segments it
/// replaces and how many) is kept: the caller checks that the list left can
/// still be rebuilt into a mirror. `None`: no two adjacent segments fit
/// together, or no candidate fits.
///
/// # Errors
/// Git failures, a segment that cannot be fetched or parsed.
pub fn compaction(
    mirror: &Mirror,
    current: &Manifest,
    cap: usize,
    fits: &dyn Fn(&BuiltSegment, u64, usize) -> bool,
    fetch: &mut SegmentFetch<'_>,
) -> Result<Option<BuiltSegment>, PipelineError> {
    let cap64 = u64::try_from(cap).unwrap_or(u64::MAX);
    let sizes: Vec<u64> = current.segments.iter().map(|s| s.size).collect();
    // For every start, the longest run whose sizes fit.
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for first in 0..sizes.len() {
        let mut total = 0u64;
        let mut end = first;
        for s in sizes.iter().skip(first) {
            total = total.saturating_add(*s);
            if total > cap64 {
                break;
            }
            end += 1;
        }
        if end - first >= 2 {
            runs.push((first, end));
        }
    }
    runs.sort_by(|a, b| (b.1 - b.0).cmp(&(a.1 - a.0)).then(a.0.cmp(&b.0)));
    for (first, end) in runs.into_iter().take(8) {
        let seg = concatenated_run(mirror, current, first, end, None, cap, fetch)?;
        let replaced = sizes
            .iter()
            .skip(first)
            .take(end - first)
            .fold(0u64, |a, s| a.saturating_add(*s));
        if fits(&seg, replaced, end - first) {
            return Ok(Some(seg));
        }
    }
    Ok(None)
}

/// One segment holding exactly the segments `first..end` of `current`, and
/// `extra` (a segment just built for the change, for a checkpoint; copied
/// first and dropped, so no more than the result and one segment are held at
/// once): tips, every tip of the run (and of `extra`); prerequisites,
/// the archived commits they stand on outside the run (Git's boundary, from
/// the mirror; none for a whole-list checkpoint); pack, the entries of the
/// packs copied as they are, in order, under one header and a new checksum.
/// Offset deltas stay valid (each segment's entries stay together) and
/// reference deltas name their base: the pack holds the same objects stored
/// the same way, so it is no larger than the segments it replaces, and the
/// same bytes on every retry.
///
/// # Errors
/// A segment that cannot be fetched or is not a v2 bundle with a pack; the
/// cap; Git failures.
pub fn concatenated_run(
    mirror: &Mirror,
    current: &Manifest,
    first: usize,
    end: usize,
    extra: Option<BuiltSegment>,
    cap: usize,
    fetch: &mut SegmentFetch<'_>,
) -> Result<BuiltSegment, PipelineError> {
    let tips_of = |from: usize, to: usize| -> Vec<Oid> {
        sorted_unique(
            current
                .segments
                .iter()
                .skip(from)
                .take(to.saturating_sub(from))
                .flat_map(|s| s.tips.iter().cloned())
                .collect(),
        )
    };
    let mut tips = tips_of(first, end);
    if let Some(e) = &extra {
        tips = sorted_unique(
            tips.into_iter()
                .chain(e.desc.tips.iter().cloned())
                .collect(),
        );
    }
    let prerequisites = boundary(mirror, &tips, &tips_of(0, first))?;
    // Header first, then each segment's entries straight after it: no more
    // than the result and one segment in memory at once.
    let mut bytes = b"# v2 git bundle\n".to_vec();
    for p in &prerequisites {
        bytes.extend_from_slice(format!("-{p}\n").as_bytes());
    }
    for t in &tips {
        bytes.extend_from_slice(format!("{t} {ARCHIVE_TIPS}{t}\n").as_bytes());
    }
    bytes.push(b'\n');
    let pack_start = bytes.len();
    bytes.extend_from_slice(b"PACK");
    bytes.extend_from_slice(&2u32.to_be_bytes());
    bytes.extend_from_slice(&0u32.to_be_bytes());
    let mut count: u64 = 0;
    if let Some(e) = extra {
        append_pack(&mut bytes, &mut count, &e.bytes, "the change", cap)?;
    }
    for (i, desc) in current
        .segments
        .iter()
        .enumerate()
        .skip(first)
        .take(end - first)
    {
        let segment = fetch(i, desc)
            .map_err(|e| PipelineError::Mirror(format!("compaction: segment {i}: {e}")))?;
        append_pack(
            &mut bytes,
            &mut count,
            &segment,
            &format!("segment {i}"),
            cap,
        )?;
    }
    let count = u32::try_from(count)
        .map_err(|_| PipelineError::Limit("compaction: too many objects".to_string()))?;
    if let Some(slot) = bytes.get_mut(pack_start + 8..pack_start + 12) {
        slot.copy_from_slice(&count.to_be_bytes());
    }
    let checksum = Sha1::digest(bytes.get(pack_start..).unwrap_or_default());
    bytes.extend_from_slice(&checksum);
    if bytes.len() > cap {
        return Err(PipelineError::Limit(format!(
            "compaction: {} bytes over the {cap}-byte cap",
            bytes.len()
        )));
    }
    let size = bytes.len() as u64;
    let desc = SegmentDesc {
        sha256: Digest::of(&bytes),
        size,
        piece_size: PIECE_SIZE,
        pieces: piece_hashes(&bytes, PIECE_SIZE),
        tips,
        prerequisites,
        autonomi: None,
    };
    Ok(BuiltSegment { bytes, desc })
}

/// Append the entries of the pack of `segment` (a v2 bundle; `what` names it
/// in errors) to `bytes`, adding its object count to `count`, within `cap`
/// (leaving room for the checksum).
fn append_pack(
    bytes: &mut Vec<u8>,
    count: &mut u64,
    segment: &[u8],
    what: &str,
    cap: usize,
) -> Result<(), PipelineError> {
    let bad = |why: &str| PipelineError::Mirror(format!("compaction: {what}: {why}"));
    let start = segment
        .windows(2)
        .position(|w| w == b"\n\n")
        .map(|p| p + 2)
        .ok_or_else(|| bad("no bundle header"))?;
    let pack = segment.get(start..).ok_or_else(|| bad("no pack"))?;
    if pack.len() < 32 || pack.get(..4) != Some(b"PACK".as_slice()) {
        return Err(bad("not a pack"));
    }
    let field = |at: usize| -> Result<u32, PipelineError> {
        let b: [u8; 4] = pack
            .get(at..at + 4)
            .and_then(|x| x.try_into().ok())
            .ok_or_else(|| bad("short pack header"))?;
        Ok(u32::from_be_bytes(b))
    };
    if !matches!(field(4)?, 2 | 3) {
        return Err(bad("unknown pack version"));
    }
    *count = count.saturating_add(u64::from(field(8)?));
    let body = pack
        .get(12..pack.len() - 20)
        .ok_or_else(|| bad("short pack"))?;
    if bytes.len().saturating_add(body.len()).saturating_add(20) > cap {
        return Err(PipelineError::Limit(format!(
            "compaction: over the {cap}-byte cap at {what}"
        )));
    }
    bytes.extend_from_slice(body);
    Ok(())
}

/// Build the deterministic v2 bundle for `plan` (capped at [`MAX_SEGMENT_BYTES`]).
///
/// # Errors
/// Git failures or the segment size limit.
pub fn build_segment(mirror: &Mirror, plan: &SegmentPlan) -> Result<BuiltSegment, PipelineError> {
    let cap = usize::try_from(MAX_SEGMENT_BYTES).unwrap_or(usize::MAX);
    build_segment_capped(mirror, plan, cap)
}

/// [`build_segment`] with an explicit byte cap; `pack-objects` is killed on overflow.
///
/// # Errors
/// Git failures or [`PipelineError::Limit`].
pub fn build_segment_capped(
    mirror: &Mirror,
    plan: &SegmentPlan,
    cap: usize,
) -> Result<BuiltSegment, PipelineError> {
    let prerequisites = boundary(mirror, &plan.tips, &plan.exclude)?;
    let mut bytes = b"# v2 git bundle\n".to_vec();
    for p in &prerequisites {
        bytes.extend_from_slice(format!("-{p}\n").as_bytes());
    }
    for t in &plan.tips {
        bytes.extend_from_slice(format!("{t} {ARCHIVE_TIPS}{t}\n").as_bytes());
    }
    bytes.push(b'\n');
    // Exactly the objects measured ([`object_lines`]), and a self-contained
    // pack (no delta against an object outside it): unbundling it, when a
    // mirror is rebuilt from the store, appends no base and writes no more
    // than the segment holds.
    let mut list = String::new();
    for oid in object_lines(mirror, &plan.tips, &plan.exclude)? {
        list.push_str(&oid);
        list.push('\n');
    }
    let pack_cap = cap.saturating_sub(bytes.len());
    let packed = mirror.git().run_bytes_capped(
        &[
            "-c",
            "core.compression=9",
            "-c",
            "pack.compression=9",
            "-c",
            "pack.windowMemory=64m",
            "-c",
            "pack.deltaCacheSize=16m",
            "-c",
            "core.bigFileThreshold=16m",
            "-c",
            "core.deltaBaseCacheLimit=16m",
            // Bitmap traversal changes object order: bare repos write bitmaps on
            // repack, so ignore them to keep bytes layout-independent.
            "-c",
            "pack.useBitmaps=false",
            "-c",
            "pack.allowPackReuse=false",
            "pack-objects",
            "--stdout",
            "--delta-base-offset",
            "--no-reuse-object",
            "--window=10",
            "--depth=50",
            "-q",
        ],
        Some(list.as_bytes()),
        pack_cap,
    );
    let pack = match packed {
        Err(GitError::Limit { detail, .. }) => {
            return Err(PipelineError::Limit(format!("segment: {detail}")))
        }
        other => other?,
    };
    bytes.extend_from_slice(&pack);
    let size = bytes.len() as u64;
    let desc = SegmentDesc {
        sha256: Digest::of(&bytes),
        size,
        piece_size: PIECE_SIZE,
        pieces: piece_hashes(&bytes, PIECE_SIZE),
        tips: plan.tips.clone(),
        prerequisites,
        autonomi: None,
    };
    Ok(BuiltSegment { bytes, desc })
}

/// Compose the next cumulative manifest.
///
/// `prev` is `(previous manifest, its payload sha256, its Autonomi address)`.
/// The new segment is appended, unless it replaces a run of `prev`'s segments
/// ([`replaced_run`]: a checkpoint replaces them all, a compaction a run):
/// then it takes the run's place. Either way the list stays complete and
/// applies in order.
#[must_use]
pub fn next_manifest(
    ctx: &ArchiveContext,
    prev: Option<(&Manifest, Digest, Option<Digest>)>,
    snapshot: &Snapshot,
    new_segment: Option<SegmentDesc>,
    created_at: u64,
) -> Manifest {
    let (version, prev_link, mut segments) = match prev {
        Some((m, sha, addr)) => (
            m.version + 1,
            Some(Prev {
                sha256: sha,
                autonomi: addr,
            }),
            m.segments.clone(),
        ),
        None => (1, None, Vec::new()),
    };
    match (new_segment, prev) {
        (Some(seg), Some((m, _, _))) => match replaced_run(m, &seg) {
            None => segments.push(seg),
            Some((first, end)) => {
                let before = segments
                    .get(..first)
                    .map(<[SegmentDesc]>::to_vec)
                    .unwrap_or_default();
                let after = segments
                    .get(end..)
                    .map(<[SegmentDesc]>::to_vec)
                    .unwrap_or_default();
                segments = before
                    .into_iter()
                    .chain(std::iter::once(seg))
                    .chain(after)
                    .collect();
            }
        },
        (Some(seg), None) => segments.push(seg),
        (None, _) => {}
    }
    Manifest {
        schema: SCHEMA.to_string(),
        archive_id: ctx.archive_id,
        forge: ctx.forge.clone(),
        epoch: ctx.epoch,
        version,
        prev: prev_link,
        created_at,
        object_format: "sha1".to_string(),
        head: snapshot.head.clone(),
        refs: snapshot.refs.clone(),
        segments,
    }
}
