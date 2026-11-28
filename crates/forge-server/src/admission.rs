//! What a change brings, measured for push admission.
//!
//! Every ref update is measured here, in the forge process, before it is
//! applied: a `git push` (the `pre-receive` hook forwards its update lines and
//! the quarantine where the pushed objects wait), a content-API commit (built
//! in a quarantine of its own) and a new branch. The measure is what the
//! archive must store: the objects reachable from the new tips and from no
//! existing ref (`refs/retained/*` included: Git walks them itself, so their
//! number costs the forge no memory), their sizes, the most one commit and its
//! tags bring (the smallest part a change can be split into) and the branches
//! and tags after the change. Every git step must succeed, within a deadline
//! and an output cap; anything else refuses the change.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use forge_archive::git::Git;
use forge_archive::pipeline::bytes_bound;
use forge_archiver::payments::{MAX_PULL_REFS, MAX_PUSH_OBJECTS, MAX_REFS};
use forge_core::manifest::{valid_ref_name, ARCHIVED_REF_PREFIXES};
use serde::Serialize;

/// Gitea's AGit pushes (`git push origin HEAD:refs/for/<branch>`): handled by
/// `proc-receive`, never stored as refs.
pub(crate) const AGIT_PREFIX: &str = "refs/for/";

/// The all-zero object id Git uses for "no object".
pub(crate) const ZERO_OID: &str = "0000000000000000000000000000000000000000";

/// Longest any one measuring step may take.
const STEP_DEADLINE: Duration = Duration::from_secs(60);

/// Cap on the per-commit walk's output (raw diff lines of every new commit):
/// a quarter of the splitter's (`WALK_OUTPUT_CAP`), so pushes archived
/// together still walk within it.
const MAX_WALK_OUTPUT: usize = 256 * 1024 * 1024;

/// Cap on the listing of branch and tag names: more than [`MAX_REFS`] names
/// of at most 1 KiB each refuses the change.
const MAX_NAMES_OUTPUT: usize = (MAX_REFS as usize + 1) * 1024;

/// One ref update: `old new name`, as Git hands it to `pre-receive`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Update {
    pub old: String,
    pub new: String,
    pub name: String,
}

/// What a change brings (sent to the archiver's admission).
#[derive(Debug, Default, Clone, Copy, Serialize, PartialEq, Eq)]
pub(crate) struct Needs {
    pub new_bytes: u64,
    pub max_object: u64,
    pub max_commit: u64,
    pub objects: u64,
    pub refs_after: u64,
    pub refs_before: u64,
    pub ref_updates: u64,
    pub commits: u64,
    pub boundary: u64,
    pub new_ref_bytes: u64,
    pub tags: u64,
    pub parents: u64,
    pub walk_bytes: u64,
}

fn is_oid(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The archived refs (branches, tags, pull-request heads, notes) the
/// repository `git` reads holds now.
///
/// # Errors
/// More than the archive holds, or the listing failing (fail closed).
fn archived_ref_names(git: &Git) -> Result<HashSet<String>, String> {
    let failed =
        |what: &str, e: &dyn std::fmt::Display| format!("{what} could not be measured ({e})");
    let listed = git
        .run_raw_capped(
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/heads",
                "refs/tags",
                "refs/pull",
                "refs/notes",
            ],
            None,
            MAX_NAMES_OUTPUT,
        )
        .map_err(|e| failed("the existing refs", &e))?;
    if listed.limited.is_some() {
        return Err(format!(
            "the repository has more branches and tags than the archive holds ({MAX_REFS})"
        ));
    }
    if listed.code != Some(0) {
        return Err(failed("the existing refs", &listed.stderr.trim()));
    }
    let listed = String::from_utf8(listed.stdout).map_err(|e| failed("the existing refs", &e))?;
    Ok(listed.lines().map(str::to_string).collect())
}

/// The archive's ref limit for one ref transaction (`reference-transaction`
/// lines, `old new ref`). Gitea's own ref changes (release tags, tags and
/// branches made in its pages or API, pull-request heads) never pass
/// `pre-receive` and its admission; only a transaction that creates or
/// moves archived refs is counted.
///
/// # Errors
/// Over the limit, or the listing failing (fail closed).
pub(crate) fn ref_limit_holds(repo_dir: &Path, text: &str) -> Result<(), String> {
    let mut changes = Vec::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(_old), Some(new), Some(name)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        if ARCHIVED_REF_PREFIXES.iter().any(|p| name.starts_with(p)) {
            changes.push((name.to_string(), new == ZERO_OID));
        }
    }
    if changes.iter().all(|(_, deleted)| *deleted) {
        return Ok(());
    }
    let git = Git::new(repo_dir).with_deadline(STEP_DEADLINE);
    let mut names = archived_ref_names(&git)?;
    for (name, deleted) in changes {
        if deleted {
            names.remove(&name);
        } else {
            names.insert(name);
        }
    }
    let n = names.len() as u64;
    if n > MAX_REFS {
        return Err(format!(
            "the repository would have {n} branches, tags, pull-request heads and notes; the archive holds at most {MAX_REFS}"
        ));
    }
    let pulls = names.iter().filter(|n| n.starts_with(PULL_PREFIX)).count() as u64;
    if pulls > MAX_PULL_REFS {
        return Err(format!(
            "the repository would have {pulls} pull-request heads; the archive keeps at most {MAX_PULL_REFS}"
        ));
    }
    Ok(())
}

/// The pull-request heads Gitea writes.
pub(crate) const PULL_PREFIX: &str = "refs/pull/";

/// Gitea's own ref changes in one ref transaction (`old new ref` lines), past
/// the limit: every archived ref created or moved has a name the archive can
/// store (a release tag made in its pages; a branch renamed there is not
/// seen: Git renames outside a ref transaction). Outside a push
/// (`pushed`: Gitea ran `receive-pack`, whose `pre-receive` measured and
/// admitted the new objects), nothing new may come in unmeasured: every ref
/// Gitea creates or moves itself (a tag or branch made in its pages or API, a
/// pull-request head) must point at a commit the repository's own refs (or
/// its retained history) already hold. An annotated tag made in Gitea's pages
/// (a new tag object) and a pull request from a fork (another repository's
/// commits) are refused. The only exception is the first transaction of an
/// empty repository: Gitea copying a fork, archived later as its owner's.
///
/// # Errors
/// The first refused change, or a check failing (fail closed).
pub(crate) fn forge_updates_hold(repo_dir: &Path, text: &str, pushed: bool) -> Result<(), String> {
    let mut held = Vec::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(_old), Some(new), Some(name)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        if new == ZERO_OID || !ARCHIVED_REF_PREFIXES.iter().any(|p| name.starts_with(p)) {
            continue;
        }
        if !valid_ref_name(name) {
            return Err(format!(
                "{name} cannot be archived: only branches, tags and notes with ordinary names (ASCII only: no accented or non-Latin letters)"
            ));
        }
        // A push's new objects were admitted; a pull-request head never
        // comes from a push (`pre-receive` refuses them).
        if !pushed || name.starts_with(PULL_PREFIX) {
            if !is_oid(new) {
                return Err(format!("malformed ref update {line:?}"));
            }
            held.push((name, new));
        }
    }
    if held.is_empty() {
        return Ok(());
    }
    let git = Git::new(repo_dir).with_deadline(STEP_DEADLINE);
    if !pushed {
        // An empty repository's first refs (a fork Gitea copies): no ref at
        // all, retained history included (a repository whose refs were all
        // deleted is not empty: its history is kept).
        let any = git
            .run_raw_capped(
                &["for-each-ref", "--count=1", "--format=%(refname)"],
                None,
                4096,
            )
            .map_err(|e| format!("the change could not be checked ({e})"))?;
        if any.code != Some(0) {
            return Err(format!(
                "the change could not be checked ({})",
                any.stderr.trim()
            ));
        }
        if any.stdout.is_empty() {
            return Ok(());
        }
    }
    let checked = |e: &dyn std::fmt::Display| format!("the change could not be checked ({e})");
    let mut batch = String::new();
    for (_, new) in &held {
        batch.push_str(new);
        batch.push('\n');
    }
    let types = git
        .run_raw_capped(
            &["cat-file", "--batch-check=%(objecttype)"],
            Some(batch.as_bytes()),
            held.len().saturating_mul(16).saturating_add(64),
        )
        .map_err(|e| checked(&e))?;
    if types.code != Some(0) {
        return Err(checked(&types.stderr.trim()));
    }
    let types = String::from_utf8_lossy(&types.stdout).into_owned();
    let mut kinds = types.lines();
    for (name, new) in held {
        let fork = name.starts_with(PULL_PREFIX);
        if kinds.next() != Some("commit") {
            return Err(format!(
                "{name}: only a commit already in the repository can be named here outside a push (an annotated tag made in the forge's pages is a new object the archive did not measure): push the tag instead"
            ));
        }
        let out = git
            .run_raw_capped(
                &[
                    "rev-list",
                    "-n",
                    "1",
                    new,
                    "--not",
                    "--branches",
                    "--tags",
                    "--glob=refs/notes/*",
                    "--glob=refs/retained/*",
                ],
                None,
                4096,
            )
            .map_err(|e| checked(&e))?;
        if out.code != Some(0) {
            return Err(checked(&out.stderr.trim()));
        }
        if !out.stdout.is_empty() {
            return Err(if fork {
                format!(
                    "{name}: a pull request's commits must already be in this repository; pull requests from other repositories (forks) are not archived: push the branch here and open the pull request from it"
                )
            } else {
                format!(
                    "{name}: outside a push, only commits already in the repository can be named (new commits come in by push, measured and paid for)"
                )
            });
        }
    }
    Ok(())
}

/// Parse `pre-receive` lines (`old new ref`). Only branches and tags with
/// names the archive can store; anything malformed refuses the push.
///
/// # Errors
/// The first bad line, in words for the pusher.
pub(crate) fn parse_updates(text: &str) -> Result<Vec<Update>, String> {
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let mut it = line.split_whitespace();
        let (Some(old), Some(new), Some(name), None) = (it.next(), it.next(), it.next(), it.next())
        else {
            return Err(format!("malformed ref update {line:?}"));
        };
        if !is_oid(old) || !is_oid(new) {
            let sha256 = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
            if sha256(old) || sha256(new) {
                return Err("this repository uses SHA-256 object ids, which the archive does not store: create it with SHA-1 (Gitea's default)".to_string());
            }
            return Err(format!("malformed ref update {line:?}"));
        }
        out.push(Update {
            old: old.to_string(),
            new: new.to_string(),
            name: name.to_string(),
        });
    }
    Ok(out)
}

/// Check that `quarantine` (from the hook's `GIT_QUARANTINE_PATH`) is a
/// directory under `repo_dir/objects`.
///
/// # Errors
/// Anything else.
pub(crate) fn quarantine_in(repo_dir: &Path, quarantine: &str) -> Result<PathBuf, String> {
    let objects = repo_dir
        .join("objects")
        .canonicalize()
        .map_err(|e| format!("the repository's objects: {e}"))?;
    let q = Path::new(quarantine)
        .canonicalize()
        .map_err(|e| format!("the push's quarantine: {e}"))?;
    if q.starts_with(&objects) && q != objects && q.is_dir() {
        Ok(q)
    } else {
        Err("the push's quarantine is not in its repository".to_string())
    }
}

/// Every new tip must be a commit or peel to one (an annotated tag of a commit):
/// the archive format stores nothing else, and a tag of a tree or a blob
/// accepted here could never be archived. Checked with the push's objects in
/// `quarantine` when they are not in the repository yet.
///
/// # Errors
/// The first update that is not a commit, in words for the pusher, or a
/// failing check (fail closed).
pub(crate) fn require_commits(
    repo_dir: &Path,
    quarantine: Option<&Path>,
    updates: &[Update],
) -> Result<(), String> {
    let objects_dir = repo_dir.join("objects");
    let mut git = Git::new(repo_dir).with_deadline(STEP_DEADLINE);
    if let Some(q) = quarantine {
        git = git
            .with_env("GIT_OBJECT_DIRECTORY", &q.display().to_string())
            .with_env(
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                &objects_dir.display().to_string(),
            );
    }
    // Every new tip peeled in one Git process: `<oid>^{commit}` answers
    // `<commit> commit`, or `missing` when it is not a commit (nor a tag of one).
    let tips: Vec<&Update> = updates.iter().filter(|u| u.new != ZERO_OID).collect();
    if tips.is_empty() {
        return Ok(());
    }
    let mut batch = String::new();
    for u in &tips {
        batch.push_str(&format!("{}^{{commit}}\n", u.new));
    }
    let out = git
        .run_raw_capped(
            &["cat-file", "--batch-check=%(objecttype)"],
            Some(batch.as_bytes()),
            tips.len().saturating_mul(64).saturating_add(64),
        )
        .map_err(|e| format!("the new tips could not be checked ({e})"))?;
    if out.code != Some(0) {
        return Err(format!(
            "the new tips could not be checked ({})",
            out.stderr.trim()
        ));
    }
    let answers = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut kinds = answers.lines();
    for u in tips {
        if kinds.next() != Some("commit") {
            return Err(format!(
                "{} must point at a commit (or a tag of one): the archive stores nothing else",
                u.name
            ));
        }
    }
    Ok(())
}

/// The ref limit for a push, counted once from the repository's refs before
/// any work per update (Gitea's own checks, peeling the tips).
///
/// # Errors
/// Over the limit, or the listing failing (fail closed).
pub(crate) fn push_ref_limit_holds(repo_dir: &Path, updates: &[Update]) -> Result<(), String> {
    let git = Git::new(repo_dir).with_deadline(STEP_DEADLINE);
    let mut names = archived_ref_names(&git)?;
    for u in updates {
        if u.new == ZERO_OID {
            names.remove(&u.name);
        } else {
            names.insert(u.name.clone());
        }
    }
    let n = names.len() as u64;
    if n > MAX_REFS {
        return Err(format!(
            "the repository would have {n} branches, tags, pull-request heads and notes; the archive holds at most {MAX_REFS}"
        ));
    }
    Ok(())
}

/// Measure `updates` on the repository at `repo_dir`, with the new objects
/// in `quarantine` when they are not in the repository yet.
///
/// # Errors
/// A refusal, in words for the pusher: a ref the archive cannot store, too
/// many refs or objects, or any measuring step failing (fail closed).
pub(crate) fn measure(
    repo_dir: &Path,
    quarantine: Option<&Path>,
    updates: &[Update],
) -> Result<Needs, String> {
    let objects_dir = repo_dir.join("objects");
    let mut git = Git::new(repo_dir).with_deadline(STEP_DEADLINE);
    if let Some(q) = quarantine {
        git = git
            .with_env("GIT_OBJECT_DIRECTORY", &q.display().to_string())
            .with_env(
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                &objects_dir.display().to_string(),
            );
    }
    let failed =
        |what: &str, e: &dyn std::fmt::Display| format!("{what} could not be measured ({e})");
    let mut names = archived_ref_names(&git)?;
    let refs_before = names.len() as u64;
    let mut tips = String::new();
    let mut new_ref_bytes = 0u64;
    for u in updates {
        if u.name.starts_with(AGIT_PREFIX) {
            // Gitea's AGit flow: `proc-receive` turns the push into a pull
            // request and stores no such ref; the pull request's head
            // (`refs/pull/<n>/head`) is archived when the forge writes it.
            continue;
        }
        if !valid_ref_name(&u.name) {
            return Err(format!(
                "{} cannot be archived: only branches, tags, pull-request heads and notes with ordinary names",
                u.name
            ));
        }
        if u.new == ZERO_OID {
            names.remove(&u.name);
        } else {
            if !names.contains(&u.name) {
                // A new ref in the manifest: its JSON entry exactly as
                // serialized (names may hold characters JSON escapes).
                let entry = serde_json::json!({ "name": u.name, "oid": u.new });
                new_ref_bytes = new_ref_bytes.saturating_add(entry.to_string().len() as u64 + 1);
            }
            names.insert(u.name.clone());
            tips.push_str(&u.new);
            tips.push('\n');
        }
    }
    let refs_after = names.len() as u64;
    if refs_after > MAX_REFS {
        return Err(format!(
            "the repository would have {refs_after} branches and tags; the archive holds at most {MAX_REFS}"
        ));
    }
    let mut needs = Needs {
        refs_after,
        refs_before,
        ref_updates: updates.iter().filter(|u| u.new != ZERO_OID).count() as u64,
        new_ref_bytes,
        ..Needs::default()
    };
    if tips.is_empty() {
        return Ok(needs);
    }
    // The new tips on stdin (stays positive: a `--not` on the command line
    // does not apply to revisions read from stdin), every existing ref
    // excluded by Git itself.
    let cap = usize::try_from(MAX_PUSH_OBJECTS + 1)
        .unwrap_or(usize::MAX)
        .saturating_mul(41);
    let listed = git
        .run_raw_capped(
            &[
                "rev-list",
                "--objects",
                "--no-object-names",
                "--boundary",
                "--stdin",
                "--not",
                "--all",
            ],
            Some(tips.as_bytes()),
            cap,
        )
        .map_err(|e| failed("the pushed objects", &e))?;
    if listed.limited.is_some() {
        return Err(format!(
            "this push brings more than {MAX_PUSH_OBJECTS} objects; push it in parts"
        ));
    }
    if listed.code != Some(0) {
        return Err(failed("the pushed objects", &listed.stderr.trim()));
    }
    let listed = String::from_utf8(listed.stdout).map_err(|e| failed("the pushed objects", &e))?;
    // Boundary commits (existing commits the new ones stand on) come as `-<oid>`.
    let mut oids = String::new();
    for line in listed.lines() {
        if line.starts_with('-') {
            needs.boundary += 1;
        } else {
            oids.push_str(line);
            oids.push('\n');
        }
    }
    // The parent links of the new commits: each may become a bundle header
    // line (a prerequisite) when the change is split.
    let linked = git
        .run_raw_capped(
            &["rev-list", "--parents", "--stdin", "--not", "--all"],
            Some(tips.as_bytes()),
            cap.saturating_mul(2),
        )
        .map_err(|e| failed("the pushed commits' parents", &e))?;
    if linked.limited.is_some() {
        return Err(format!(
            "this push's commits have more parent links than the archive can list (over {MAX_PUSH_OBJECTS}); push it in parts"
        ));
    }
    if linked.code != Some(0) {
        return Err(failed("the pushed commits' parents", &linked.stderr.trim()));
    }
    needs.parents = String::from_utf8_lossy(&linked.stdout)
        .lines()
        .map(|l| l.split_whitespace().count().saturating_sub(1) as u64)
        .sum();
    let sized = git
        .run_bytes(
            &[
                "cat-file",
                "--batch-check=%(objectname) %(objecttype) %(objectsize)",
            ],
            Some(oids.as_bytes()),
        )
        .map_err(|e| failed("the pushed objects' sizes", &e))?;
    let sized = String::from_utf8(sized).map_err(|e| failed("the pushed objects' sizes", &e))?;
    let mut sizes: HashMap<String, (String, u64)> = HashMap::new();
    for line in sized.lines() {
        let mut it = line.split(' ');
        let (Some(oid), Some(kind), Some(size), None) =
            (it.next(), it.next(), it.next(), it.next())
        else {
            return Err(failed("an object's size", &line));
        };
        let size: u64 = size
            .parse()
            .map_err(|_| failed("an object's size", &line))?;
        needs.new_bytes = needs.new_bytes.saturating_add(size);
        needs.max_object = needs.max_object.max(size);
        if kind == "commit" {
            needs.commits += 1;
        } else if kind == "tag" {
            needs.tags += 1;
        }
        sizes.insert(oid.to_string(), (kind.to_string(), size));
    }
    needs.objects = sizes.len() as u64;
    if needs.objects != oids.lines().count() as u64 {
        return Err(failed("the pushed objects", &"sizes missing"));
    }
    // Always walked: the archiver's splitter walks these commits the same
    // way, and a walk over the cap is refused here, before publication.
    (needs.max_commit, needs.walk_bytes) = per_commit_max(&git, &tips, &sizes)?;
    Ok(needs)
}

/// The largest bound one commit brings, as the archiver's splitter counts it
/// ([`bytes_bound`]: its new objects, uncompressed, with zlib's worst case
/// and 64 bytes each, and a header line for it and each parent): each new
/// object counts once, for the oldest new commit that shows it (its root
/// tree, and its diff against its first parent, trees included: as the
/// splitter walks; an object no diff shows is in the first parent); the commit object
/// itself counts too. The bound of every new annotated tag is added to that,
/// so it holds whichever commit they point at. Admission refuses a push whose
/// largest commit cannot fit a segment: the splitter can always place it.
fn per_commit_max(
    git: &Git,
    tips: &str,
    sizes: &HashMap<String, (String, u64)>,
) -> Result<(u64, u64), String> {
    let failed =
        |e: &dyn std::fmt::Display| format!("the pushed commits could not be measured ({e})");
    let out = git
        .run_bytes_capped(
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
                "--not",
                "--all",
            ],
            Some(tips.as_bytes()),
            MAX_WALK_OUTPUT,
        )
        .map_err(|e| failed(&e))?;
    let walk_bytes = out.len() as u64;
    let out = String::from_utf8(out).map_err(|e| failed(&e))?;
    let mut seen: HashSet<&str> = HashSet::new();
    let mut max = 0u64;
    // This commit's new bytes, new objects and header lines; `-m` repeats
    // a merge once per parent: one entry per commit.
    let (mut bytes, mut objects, mut lines) = (0u64, 0u64, 0u64);
    let mut last = "";
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("commit ") {
            let mut it = rest.split(' ');
            let (Some(c), Some(tree)) = (it.next(), it.next()) else {
                return Err(failed(&line));
            };
            if c == last {
                continue;
            }
            if !last.is_empty() {
                max = max.max(bytes_bound(bytes, objects, lines));
            }
            last = c;
            (bytes, objects) = (0, 0);
            lines = 1 + it.filter(|p| !p.is_empty()).count() as u64;
            for oid in [c, tree] {
                if let Some((_, s)) = sizes.get(oid) {
                    if seen.insert(oid) {
                        bytes = bytes.saturating_add(*s);
                        objects += 1;
                    }
                }
            }
        } else if line.starts_with(':') {
            let fields = line.split('\t').next().unwrap_or_default();
            let Some(oid) = fields.split_whitespace().nth(3) else {
                return Err(failed(&line));
            };
            if let Some((_, s)) = sizes.get(oid) {
                if seen.insert(oid) {
                    bytes = bytes.saturating_add(*s);
                    objects += 1;
                }
            }
        }
    }
    if !last.is_empty() {
        max = max.max(bytes_bound(bytes, objects, lines));
    }
    let (tag_bytes, tags) = sizes
        .values()
        .filter(|(kind, _)| kind == "tag")
        .fold((0u64, 0u64), |(b, n), (_, size)| {
            (b.saturating_add(*size), n + 1)
        });
    let tag_bound = if tags == 0 {
        0
    } else {
        bytes_bound(tag_bytes, tags, tags)
    };
    // The walk's own size too: the archiver's splitter walks these commits
    // the same way (each commit's lines once), and reserves it.
    Ok((max.saturating_add(tag_bound), walk_bytes))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use forge_archive::git::Git;
    use forge_archive::pipeline::bytes_bound;
    use forge_archive::scratch::{fresh_dir, keep_this_tests_dirs};
    use std::fmt;

    use super::{
        forge_updates_hold, measure, parse_updates, ref_limit_holds, require_commits, Needs,
        Update, ZERO_OID,
    };
    use forge_archiver::payments::{MAX_PULL_REFS, MAX_REFS};

    /// A test's error: made (by `?` or `check`) only on the way out of a
    /// failing test, it keeps that test's directories (see
    /// `forge_archive::scratch`), and the harness prints it.
    struct Failed(String);

    impl From<String> for Failed {
        fn from(e: String) -> Self {
            keep_this_tests_dirs();
            Self(e)
        }
    }

    impl fmt::Debug for Failed {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(&self.0)
        }
    }

    type TestResult = Result<(), Failed>;

    /// Pseudo-random bytes (incompressible enough), deterministic.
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

    fn git(dir: &std::path::Path) -> Git {
        Git::new(dir)
            .with_env("GIT_AUTHOR_NAME", "t")
            .with_env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .with_env("GIT_COMMITTER_NAME", "t")
            .with_env("GIT_COMMITTER_EMAIL", "t@example.invalid")
    }

    fn run(g: &Git, args: &[&str], stdin: Option<&[u8]>) -> Result<String, String> {
        g.run_bytes(args, stdin)
            .map(|b| String::from_utf8_lossy(&b).trim().to_string())
            .map_err(|e| format!("git {args:?}: {e}"))
    }

    /// A commit with `blobs` (name, bytes) on top of `parent`.
    fn commit(g: &Git, parent: Option<&str>, blobs: &[(&str, Vec<u8>)]) -> Result<String, String> {
        let mut tree = String::new();
        for (name, bytes) in blobs {
            let oid = run(g, &["hash-object", "-w", "--stdin"], Some(bytes))?;
            tree.push_str(&format!("100644 blob {oid}\t{name}\n"));
        }
        let tree = run(g, &["mktree"], Some(tree.as_bytes()))?;
        let mut args = vec!["commit-tree", tree.as_str(), "-m", "c"];
        if let Some(p) = parent {
            args.push("-p");
            args.push(p);
        }
        run(g, &args, None)
    }

    fn bare(label: &str) -> Result<(PathBuf, Git), String> {
        let parent = fresh_dir(label);
        let dir = parent.join("r.git");
        run(
            &Git::new(&parent),
            &["init", "-q", "--bare", &dir.display().to_string()],
            None,
        )?;
        let g = git(&dir);
        Ok((dir, g))
    }

    fn upd(old: &str, new: &str, name: &str) -> Update {
        Update {
            old: old.to_string(),
            new: new.to_string(),
            name: name.to_string(),
        }
    }

    fn check(ok: bool, what: &str) -> TestResult {
        if ok {
            Ok(())
        } else {
            Err(Failed::from(what.to_string()))
        }
    }

    #[test]
    fn new_objects_are_measured_against_every_existing_ref() -> TestResult {
        let (dir, g) = bare("adm-measure")?;
        let base = commit(&g, None, &[("a", b"one".to_vec())])?;
        run(&g, &["update-ref", "refs/heads/main", &base], None)?;
        let next = commit(
            &g,
            Some(&base),
            &[("a", b"one".to_vec()), ("b", vec![7u8; 5000])],
        )?;
        let n: Needs = measure(&dir, None, &[upd(&base, &next, "refs/heads/main")])?;
        // The new commit, its tree and the new blob; not the old blob.
        assert_eq!(n.objects, 3);
        assert_eq!(n.max_object, 5000);
        check(n.new_bytes > 5000, "new bytes")?;
        // One commit: its three new objects, a line for it and one for its parent.
        assert_eq!(n.max_commit, bytes_bound(n.new_bytes, n.objects, 2));
        assert_eq!(n.parents, 1, "one parent link");
        assert_eq!(n.refs_after, 1);
        // A retained (rewound) tip counts as existing: nothing new to store.
        run(&g, &["update-ref", "refs/retained/x", &next], None)?;
        let again = measure(&dir, None, &[upd(&base, &next, "refs/heads/main")]);
        assert_eq!(again.map(|n| n.objects), Ok(0));
        // A deletion and a new tag change the ref count.
        let n = measure(
            &dir,
            None,
            &[
                upd(&base, ZERO_OID, "refs/heads/main"),
                upd(ZERO_OID, &base, "refs/tags/v1"),
            ],
        );
        assert_eq!(n.map(|n| n.refs_after), Ok(1));
        Ok(())
    }

    #[test]
    fn the_largest_commit_is_found_when_the_change_is_big() -> TestResult {
        let (dir, g) = bare("adm-commit")?;
        let big = 6 * 1024 * 1024;
        let first = commit(
            &g,
            None,
            &[
                ("x", noise(big, 1)),
                ("y", noise(big, 2)),
                ("z", noise(big, 3)),
            ],
        )?;
        let second = commit(
            &g,
            Some(&first),
            &[
                ("x", noise(big, 1)),
                ("y", noise(big, 2)),
                ("z", noise(big, 3)),
                ("w", noise(big, 4)),
            ],
        )?;
        let n = measure(&dir, None, &[upd(ZERO_OID, &second, "refs/heads/main")])?;
        let six = big as u64;
        check(n.new_bytes >= 4 * six, "every blob counted")?;
        // Its commit, tree and three blobs, each with 64 bytes of allowance.
        check(
            n.max_commit >= 3 * six + 5 * 64,
            "the first commit brings three blobs",
        )?;
        check(n.max_commit < 4 * six, "not the whole change")?;
        assert_eq!(n.max_object, six);
        // An annotated tag of the first commit, pushed with it: the commit and
        // its tag are one part, so the tag's bytes count with the largest commit.
        let message = "m".repeat(100_000);
        let tag_text = format!(
            "object {first}\ntype commit\ntag v1\ntagger t <t@example.invalid> 0 +0000\n\n{message}\n"
        );
        let tag = run(
            &g,
            &["hash-object", "-t", "tag", "-w", "--stdin"],
            Some(tag_text.as_bytes()),
        )?;
        let with_tag = measure(&dir, None, &[upd(ZERO_OID, &tag, "refs/tags/v1")])?;
        check(
            with_tag.max_commit >= 3 * six + 100_000,
            "the tag counts with its commit",
        )?;
        // The root tree counts too: a commit whose only new object is its tree.
        run(&g, &["update-ref", "refs/heads/main", &second], None)?;
        let blob = run(&g, &["hash-object", "-w", "--stdin"], Some(b""))?;
        let tree = run(
            &g,
            &["mktree"],
            Some(format!("100644 blob {blob}\tnew\n").as_bytes()),
        )?;
        let next = run(&g, &["commit-tree", &tree, "-p", &second, "-m", "n"], None)?;
        let e = measure(&dir, None, &[upd(&second, &next, "refs/heads/main")])?;
        assert_eq!(
            e.objects, 3,
            "the commit, its new root tree and the empty blob"
        );
        Ok(())
    }

    #[test]
    fn tips_that_are_not_commits_are_refused() -> TestResult {
        let (dir, g) = bare("adm-commits")?;
        let c = commit(&g, None, &[("a", b"x".to_vec())])?;
        let blob = run(&g, &["hash-object", "-w", "--stdin"], Some(b"just a blob"))?;
        let tree = run(
            &g,
            &["mktree"],
            Some(format!("100644 blob {blob}\ta\n").as_bytes()),
        )?;
        let tag_of_commit = run(
            &g,
            &["mktag"],
            Some(format!("object {c}\ntype commit\ntag v1\ntagger t <t@example.invalid> 0 +0000\n\nmsg\n").as_bytes()),
        )?;
        check(
            require_commits(
                &dir,
                None,
                &[
                    upd(ZERO_OID, &c, "refs/heads/main"),
                    upd(ZERO_OID, &tag_of_commit, "refs/tags/v1"),
                ],
            )
            .is_ok(),
            "commits and tags of commits pass",
        )?;
        for (oid, what) in [(blob.as_str(), "a blob"), (tree.as_str(), "a tree")] {
            check(
                require_commits(&dir, None, &[upd(ZERO_OID, oid, "refs/tags/bad")])
                    .is_err_and(|e| e.contains("must point at a commit")),
                &format!("a tag of {what} is refused"),
            )?;
        }
        // A deletion has no tip to check.
        check(
            require_commits(&dir, None, &[upd(&c, ZERO_OID, "refs/heads/main")]).is_ok(),
            "deletions pass",
        )
    }

    #[test]
    fn bad_refs_and_failing_steps_refuse() -> TestResult {
        let (dir, g) = bare("adm-refuse")?;
        let c = commit(&g, None, &[("a", b"x".to_vec())])?;
        check(
            measure(&dir, None, &[upd(ZERO_OID, &c, "refs/notes/x")]).is_ok(),
            "notes are archived, so measured",
        )?;
        check(
            measure(&dir, None, &[upd(ZERO_OID, &c, "refs/meta/config")]).is_err(),
            "a namespace the archive does not store is refused",
        )?;
        check(
            measure(&dir, None, &[upd(ZERO_OID, &c, "refs/heads/a..b")]).is_err(),
            "bad name refused",
        )?;
        // A tip that is not in the repository: rev-list fails, so does admission.
        let missing = "1234567890123456789012345678901234567890";
        let e = measure(&dir, None, &[upd(ZERO_OID, missing, "refs/heads/main")]);
        check(
            e.is_err_and(|e| e.contains("could not be measured")),
            "a failed step refuses",
        )?;
        check(
            parse_updates("abc def refs/heads/main").is_err(),
            "malformed",
        )?;
        check(
            parse_updates(&format!("{ZERO_OID} {c} refs/heads/main extra")).is_err(),
            "extra field",
        )?;
        assert_eq!(
            parse_updates(&format!("{ZERO_OID} {c} refs/heads/main\n")),
            Ok(vec![upd(ZERO_OID, &c, "refs/heads/main")])
        );
        Ok(())
    }

    /// The limit holds for any ref transaction (the forge's own tags and
    /// branches too): at the limit, a creation is refused; a deletion with
    /// it, or an update of an existing ref, is not.
    #[test]
    fn a_ref_transaction_past_the_ref_limit_is_refused() -> TestResult {
        let (dir, g) = bare("adm-ref-limit")?;
        let c = commit(&g, None, &[("a", b"a".to_vec())])?;
        let mut batch = format!("create refs/heads/main {c}\n");
        for k in 1..MAX_REFS {
            batch.push_str(&format!("create refs/tags/t{k} {c}\n"));
        }
        run(&g, &["update-ref", "--stdin"], Some(batch.as_bytes()))?;
        let create = format!("{ZERO_OID} {c} refs/tags/one-more\n");
        check(
            ref_limit_holds(&dir, &create).is_err(),
            "a creation past the limit is refused",
        )?;
        let swap = format!("{c} {ZERO_OID} refs/tags/t1\n{ZERO_OID} {c} refs/tags/one-more\n");
        check(
            ref_limit_holds(&dir, &swap).is_ok(),
            "a deletion with it keeps the count",
        )?;
        let update = format!("{c} {c} refs/heads/main\n");
        check(
            ref_limit_holds(&dir, &update).is_ok(),
            "an update adds no ref",
        )?;
        let elsewhere = format!("{ZERO_OID} {c} refs/retained/{c}\n");
        check(
            ref_limit_holds(&dir, &elsewhere).is_ok(),
            "refs the archive does not list are not counted",
        )
    }

    /// Pull-request heads (anyone who can read a repository opens pull
    /// requests) take at most half the ref limit: branches and tags keep
    /// the other half.
    #[test]
    fn pull_request_heads_leave_half_the_refs_to_branches_and_tags() -> TestResult {
        let (dir, g) = bare("adm-pull-limit")?;
        let c = commit(&g, None, &[("a", b"a".to_vec())])?;
        let mut batch = format!("create refs/heads/main {c}\n");
        for k in 1..=MAX_PULL_REFS {
            batch.push_str(&format!("create refs/pull/{k}/head {c}\n"));
        }
        run(&g, &["update-ref", "--stdin"], Some(batch.as_bytes()))?;
        let pull = format!("{ZERO_OID} {c} refs/pull/999999/head\n");
        check(
            ref_limit_holds(&dir, &pull).is_err(),
            "a pull-request head past its half is refused",
        )?;
        let tag = format!("{ZERO_OID} {c} refs/tags/v1\n");
        check(ref_limit_holds(&dir, &tag).is_ok(), "a tag still has room")
    }

    /// Gitea's own ref changes never pass `pre-receive`: a release tag with
    /// a name the archive cannot store is refused when Gitea writes it, and a pull-request head must point at history the
    /// repository's own refs (or retained history) hold: a pull request from
    /// a fork would bring commits no push measured.
    #[test]
    fn gitea_ref_changes_keep_names_and_pull_request_heads_to_this_repository() -> TestResult {
        let (dir, g) = bare("adm-forge-updates")?;
        let c1 = commit(&g, None, &[("a", b"a".to_vec())])?;
        run(&g, &["update-ref", "refs/heads/main", &c1], None)?;
        // In the repository's objects (as a fetch from a fork leaves them),
        // reachable from no ref of its own.
        let foreign = commit(&g, Some(&c1), &[("b", b"from a fork".to_vec())])?;
        let pull = |oid: &str| format!("{ZERO_OID} {oid} refs/pull/1/head\n");
        check(
            forge_updates_hold(&dir, &pull(&c1), false).is_ok(),
            "a pull request of this repository's own commits is kept",
        )?;
        check(
            forge_updates_hold(&dir, &pull(&foreign), false).is_err(),
            "a pull request bringing commits from elsewhere is refused",
        )?;
        let moved = format!("{c1} {foreign} refs/pull/1/head\n");
        check(
            forge_updates_hold(&dir, &moved, false).is_err(),
            "so is a pull-request head moved to them",
        )?;
        run(
            &g,
            &["update-ref", &format!("refs/retained/{foreign}"), &foreign],
            None,
        )?;
        check(
            forge_updates_hold(&dir, &pull(&foreign), false).is_ok(),
            "retained history is the repository's own",
        )?;
        let odd = format!("{ZERO_OID} {c1} refs/tags/v1.0-\u{3b2}\n");
        check(
            forge_updates_hold(&dir, &odd, false).is_err(),
            "a tag name the archive cannot store is refused",
        )?;
        let gone = format!("{c1} {ZERO_OID} refs/tags/v1.0-\u{3b2}\n");
        check(
            forge_updates_hold(&dir, &gone, false).is_ok(),
            "its deletion is not",
        )?;
        let ordinary =
            format!("{ZERO_OID} {c1} refs/tags/v1.0\n{ZERO_OID} {c1} refs/heads/feature/x\n");
        check(
            forge_updates_hold(&dir, &ordinary, false).is_ok(),
            "ordinary names are kept",
        )
    }

    /// Outside a push nothing new comes in unmeasured: a tag object made in
    /// Gitea's pages (an annotated tag) or a branch at a commit the
    /// repository's refs do not hold is refused; inside a push (admitted by
    /// `pre-receive`) both are fine; an empty repository's first refs (a
    /// fork Gitea copies) are taken as they are.
    #[test]
    fn outside_a_push_only_commits_the_repository_holds_can_be_named() -> TestResult {
        let (dir, g) = bare("adm-outside-push")?;
        let c1 = commit(&g, None, &[("a", b"a".to_vec())])?;
        let first = format!("{ZERO_OID} {c1} refs/heads/main\n");
        check(
            forge_updates_hold(&dir, &first, false).is_ok(),
            "an empty repository's first refs (a fork's copy)",
        )?;
        run(&g, &["update-ref", "refs/heads/main", &c1], None)?;
        let tag = run(
            &g,
            &["mktag"],
            Some(
                format!(
                    "object {c1}\ntype commit\ntag v2\ntagger T <t@example.invalid> 0 +0000\n\nmade in the forge's pages\n"
                )
                .as_bytes(),
            ),
        )?;
        let annotated = format!("{ZERO_OID} {tag} refs/tags/v2\n");
        check(
            forge_updates_hold(&dir, &annotated, false).is_err(),
            "an annotated tag made outside a push is refused",
        )?;
        check(
            forge_updates_hold(&dir, &annotated, true).is_ok(),
            "one pushed (admitted) is not",
        )?;
        let light = format!("{ZERO_OID} {c1} refs/tags/v1\n{ZERO_OID} {c1} refs/heads/from-page\n");
        check(
            forge_updates_hold(&dir, &light, false).is_ok(),
            "a tag or branch at a commit the repository holds (a release, a branch made in its pages)",
        )?;
        let new = commit(&g, Some(&c1), &[("b", b"not pushed".to_vec())])?;
        let moved = format!("{c1} {new} refs/heads/main\n");
        check(
            forge_updates_hold(&dir, &moved, false).is_err(),
            "a branch moved outside a push to a commit nothing holds is refused",
        )?;
        check(
            forge_updates_hold(&dir, &moved, true).is_ok(),
            "inside a push it is not",
        )?;
        // Every branch and tag deleted, its history retained: not empty, so
        // the first-copy exception does not apply.
        run(
            &g,
            &["update-ref", &format!("refs/retained/{c1}"), &c1],
            None,
        )?;
        run(&g, &["update-ref", "-d", "refs/heads/main"], None)?;
        run(&g, &["update-ref", "-d", "refs/tags/v2"], None).ok();
        check(
            forge_updates_hold(&dir, &annotated, false).is_err(),
            "a repository holding only retained history is not empty",
        )
    }
}
