//! A public repository's files as one public zip on Autonomi, published on
//! request (the archive page's **Publish a zip** button) or, once a
//! repository admin ticks **automatically**, for the newest archived version
//! after each push.
//!
//! The zip holds the files of one archived version's default branch, under
//! a folder named after the repository, as `git archive` makes it from the
//! archived (verified) history, with `export-subst` off (no file grows by
//! expanding placeholders; the repository's other attributes, such as
//! `export-ignore` or `ident`, apply as in any `git archive`). It is stored
//! as an ordinary public file, so anyone
//! with its address can download it with any Autonomi client: in a browser
//! at `https://try.autonomi.com/#ADDRESS`, or with
//! `ant file download ADDRESS -o NAME.zip`. A version is stored once.
//!
//! Only a version archived while the repository was public is published,
//! and only while it still is: the archiver checks again just before the
//! upload. A version archived while it was private turns the automatic
//! publication off. The sealed archive is unchanged. A published zip is
//! public for good: making the repository private later does not remove it.

use std::fs;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use forge_archive::git::{Git, GitError};
use forge_core::manifest::Manifest;

/// Payment kind of a public zip's upload.
pub const PUBLIC_ZIP: &str = "public-zip";

/// The outbox kind of a public zip someone asked for: one version, at most
/// one waiting per archive.
pub const PUBLIC_ZIP_OUTBOX: &str = "public-zip";

/// The outbox kind of an automatic public zip: at most one waits per
/// archive, for the newest version archived (pushes in quick succession
/// share it).
pub const PUBLIC_ZIP_AUTO_OUTBOX: &str = "public-zip-auto";

/// The longest `git archive` may run for one zip.
pub const ZIP_DEADLINE: Duration = Duration::from_secs(600);

/// A public zip waiting to be published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipRequest {
    /// The version asked for (`None`: the head, a request from before
    /// versions were named).
    pub version: Option<u64>,
    /// Why its last try failed (it is retried).
    pub last_error: Option<String>,
}

/// What an archive job took its snapshot from, for public zips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotSource {
    /// A repository seen public at every look around the snapshot, with no
    /// change made while it was private: its version may be published.
    Public,
    /// A repository seen private (or a snapshot not recorded): never
    /// published, and automatic zips stop.
    Private,
    /// An interim version, which keeps the previous head: never published
    /// by itself.
    Interim,
}

impl SnapshotSource {
    /// Its code in the database.
    #[must_use]
    pub fn code(self) -> i64 {
        match self {
            Self::Private => 0,
            Self::Public => 1,
            Self::Interim => 2,
        }
    }

    /// From its code in the database (anything else: private).
    #[must_use]
    pub fn from_code(code: i64) -> Self {
        match code {
            1 => Self::Public,
            2 => Self::Interim,
            _ => Self::Private,
        }
    }
}

/// Why a public zip asked for was not published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipProblem {
    /// The version it was asked for.
    pub version: u64,
    /// Why, in words.
    pub reason: String,
    /// When (Unix seconds).
    pub at: u64,
    /// Asking again for that version cannot help (too large, archived while
    /// private, no default branch); otherwise it may (the repository is
    /// public again).
    pub permanent: bool,
}

/// What a public zip's outbox row asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZipTarget {
    /// The archived version whose files it holds.
    pub version: u64,
}

/// Where anyone can download a public file of the public network in a
/// browser, by its address.
pub const TRY_URL: &str = "https://try.autonomi.com/";

/// The name a zip of `full_name` (`owner/name`) goes by: the repository's
/// name, which is also the folder its files are in.
#[must_use]
pub fn zip_name(full_name: &str) -> String {
    let name = full_name.rsplit('/').next().unwrap_or_default();
    let safe = !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if safe {
        name.to_string()
    } else {
        "repository".to_string()
    }
}

/// What readers of a public zip's error see: `text`, unless it mentions a
/// local path (a word with a `/` that is not a URL or `./run.sh`; a folder
/// name with spaces in it splits into such words too), when it is a fixed
/// reason instead. The archiver's log keeps the original.
#[must_use]
pub fn reader_error(text: &str) -> String {
    let path = text
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '(' | ')' | ',' | ';'))
        .any(|w| w.contains('/') && !w.contains("://") && w != "./run.sh");
    if path {
        "preparing it failed (the archiver's log says why); it is tried again".to_string()
    } else {
        text.to_string()
    }
}

/// The browser link that downloads the public file at `address` (hex).
#[must_use]
pub fn try_link(address: &str) -> String {
    format!("{TRY_URL}#{address}")
}

/// The commit whose files a zip of `manifest` holds: the one its HEAD names
/// (`None`: HEAD names no archived branch).
#[must_use]
pub fn zip_commit(manifest: &Manifest) -> Option<String> {
    manifest
        .refs
        .iter()
        .find(|r| r.name == manifest.head)
        .map(|r| r.oid.to_string())
}

/// A zip of `commit`'s files, read from the bare repository at `repo`, under
/// the folder `name/`, written to `out` (replaced): its size. At most `cap`
/// bytes, within [`ZIP_DEADLINE`] ([`GitError::Limit`] beyond). `export-subst`
/// is off (the repository's `info/attributes` says so), so no file grows by
/// expanding placeholders; `export-ignore` still leaves files out.
///
/// # Errors
/// Git or I/O errors.
pub fn zip_to_file(
    repo: &Path,
    commit: &str,
    name: &str,
    cap: u64,
    out: &Path,
) -> Result<u64, GitError> {
    let info = repo.join("info");
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source: std::io::Error| GitError::Io { path, source }
    };
    fs::create_dir_all(&info).map_err(io(&info))?;
    fs::write(info.join("attributes"), "* -export-subst\n").map_err(io(&info))?;
    let prefix = format!("--prefix={name}/");
    let target = out.to_string_lossy().to_string();
    Git::new(repo)
        .with_deadline(ZIP_DEADLINE)
        .with_max_file_bytes(cap)
        .run_bytes(
            &["archive", "--format=zip", &prefix, "-o", &target, commit],
            None,
        )?;
    fs::metadata(out).map(|m| m.len()).map_err(io(out))
}
