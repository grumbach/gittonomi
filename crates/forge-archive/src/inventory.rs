//! Object inventories used to prove restores object-for-object.

use std::collections::BTreeSet;

use crate::git::{Git, GitError};

fn objects_of(git: &Git, args: &[&str]) -> Result<BTreeSet<String>, GitError> {
    let mut argv = vec!["rev-list", "--objects"];
    argv.extend_from_slice(args);
    let text = git.run_text(&argv)?;
    Ok(text
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_string)
        .collect())
}

/// Every object reachable from the repository's archived refs: branches,
/// tags, pull-request heads and notes (what a mirror clone sees).
///
/// # Errors
/// Propagates git failures.
pub fn reachable_objects(git: &Git) -> Result<BTreeSet<String>, GitError> {
    objects_of(
        git,
        &[
            "--branches",
            "--tags",
            "--glob=refs/pull/*",
            "--glob=refs/notes/*",
        ],
    )
}

/// The repository's complete history: every object reachable from its
/// archived refs and the history the forge retained after rewinds and
/// deletions (`refs/retained/*`).
///
/// # Errors
/// Propagates git failures.
pub fn history_objects(git: &Git) -> Result<BTreeSet<String>, GitError> {
    objects_of(
        git,
        &[
            "--branches",
            "--tags",
            "--glob=refs/pull/*",
            "--glob=refs/notes/*",
            "--glob=refs/retained/*",
        ],
    )
}

/// Every object stored in the repository, reachable or not.
///
/// # Errors
/// Propagates git failures.
pub fn all_objects(git: &Git) -> Result<BTreeSet<String>, GitError> {
    let text = git.run_text(&[
        "cat-file",
        "--batch-all-objects",
        "--batch-check=%(objectname)",
    ])?;
    Ok(text
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}
