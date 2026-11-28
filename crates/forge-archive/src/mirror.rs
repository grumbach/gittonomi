//! The archiver's mirror of a forge repository.
//!
//! Invariant: the mirror holds every object of the current manifest's segments,
//! kept alive by `refs/archive/tips/*`. A cold or partially damaged mirror is
//! rehydrated from the stored segments before fetching from the forge.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use forge_core::digest::Oid;
use forge_core::manifest::{
    valid_ref_name, Manifest, RefEntry, SegmentDesc, ARCHIVED_REF_PREFIXES,
};

use crate::git::{Git, GitError};
use crate::restore::{check_segment_bytes, SegmentFetch};

/// Default POC limit on a mirror's total object storage.
pub const DEFAULT_MAX_MIRROR_BYTES: u64 = 256 * 1024 * 1024;
/// Wall-clock deadline for every remote command (ls-remote, fetch).
pub const REMOTE_DEADLINE: Duration = Duration::from_secs(120);

/// Synthetic ref namespace for archived tips.
pub const ARCHIVE_TIPS: &str = "refs/archive/tips/";

/// History the forge keeps for the archive: before a push rewinds, replaces or
/// deletes a branch or tag (force-push, deleted branch, moved tag), the forge
/// points `refs/retained/<oid>` at the object it is about to lose.
/// The archiver fetches and archives these tips like any other, so a rewrite
/// between two observations loses nothing; a restore recreates them.
pub const RETAINED_REFS: &str = "refs/retained/";

/// Where a mirror may fetch from.
///
/// Opaque: the only forge constructor, [`RemoteSource::forge`], derives the URL
/// from the configured forge origin plus a validated `owner/name`, so neither a
/// request body nor any other caller can point credentials at another host.
#[derive(Clone)]
pub struct RemoteSource(Source);

#[derive(Clone)]
enum Source {
    Forge {
        url: String,
        auth_header: Option<String>,
    },
    LocalFixture {
        path: PathBuf,
    },
}

impl std::fmt::Debug for RemoteSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Source::Forge { url, auth_header } => f
                .debug_struct("Forge")
                .field("url", url)
                .field("auth_header", &auth_header.as_ref().map(|_| "<redacted>"))
                .finish(),
            Source::LocalFixture { path } => {
                f.debug_struct("LocalFixture").field("path", path).finish()
            }
        }
    }
}

/// Whether `part` is a name a forge account or repository can have, safe as
/// one URL path segment: letters, digits, `-`, `_` and `.`, at most 100
/// bytes, never `.` or `..` (the segments a URL path resolves away). A leading
/// dot is a name like any other (Gitea's `.profile` repositories).
#[must_use]
pub fn safe_name_part(part: &str) -> bool {
    !part.is_empty()
        && part.len() <= 100
        && part != "."
        && part != ".."
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

impl RemoteSource {
    /// Build the forge source for `owner/name` under `origin`
    /// (`http(s)://host[:port]`, no path, query or userinfo).
    ///
    /// # Errors
    /// [`GitError::Parse`] for anything else.
    pub fn forge(
        origin: &str,
        full_name: &str,
        auth_header: Option<String>,
    ) -> Result<Self, GitError> {
        let rest = origin
            .strip_prefix("http://")
            .or_else(|| origin.strip_prefix("https://"))
            .ok_or_else(|| parse_err("forge origin", format!("not http(s): {origin}")))?;
        let host_ok = !rest.is_empty()
            && rest.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || b == b'.'
                    || b == b'-'
                    || b == b':'
                    || b == b'['
                    || b == b']'
            });
        if !host_ok {
            return Err(parse_err("forge origin", format!("bad host in {origin}")));
        }
        let (owner, name) = full_name
            .split_once('/')
            .ok_or_else(|| parse_err("full_name", full_name.to_string()))?;
        if !safe_name_part(owner) || !safe_name_part(name) {
            return Err(parse_err("full_name", full_name.to_string()));
        }
        if let Some(h) = &auth_header {
            if h.contains('\n') || h.contains('\r') {
                return Err(parse_err("auth header", "contains a newline".to_string()));
            }
        }
        Ok(Self(Source::Forge {
            url: format!("{origin}/{owner}/{name}.git"),
            auth_header,
        }))
    }

    /// A local fixture path.
    #[must_use]
    pub fn local_fixture(path: &Path) -> Self {
        Self(Source::LocalFixture {
            path: path.to_path_buf(),
        })
    }

    /// URL or path, without credentials (for logs and tests).
    #[must_use]
    pub fn display_url(&self) -> String {
        self.url()
    }

    fn url(&self) -> String {
        match &self.0 {
            Source::Forge { url, .. } => url.clone(),
            Source::LocalFixture { path } => path.display().to_string(),
        }
    }

    fn runner(&self, base: &Git) -> (Git, Vec<&'static str>) {
        let mut git = if base.has_deadline() {
            base.clone()
        } else {
            base.clone().with_deadline(REMOTE_DEADLINE)
        };
        let mut args = vec![
            "-c",
            "http.followRedirects=false",
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.http.allow=always",
            "-c",
            "protocol.https.allow=always",
        ];
        match &self.0 {
            Source::Forge { auth_header, .. } => {
                args.extend(["-c", "protocol.file.allow=never"]);
                if let Some(h) = auth_header {
                    git = git.with_secret_config("http.extraHeader", h);
                }
            }
            Source::LocalFixture { .. } => args.extend(["-c", "protocol.file.allow=always"]),
        }
        (git, args)
    }
}

/// HEAD + heads/tags (+ forge-retained history) as observed in one consistent state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Symbolic HEAD target (`refs/heads/*`, possibly unborn).
    pub head: String,
    /// Sorted refs (heads and tags only).
    pub refs: Vec<RefEntry>,
    /// Objects of `refs/retained/*` (sorted, unique): history a push rewound or
    /// deleted. Archived as segment tips, never as repository refs.
    pub retained: Vec<Oid>,
}

/// One `ls-remote` advertisement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advertisement {
    /// Advertised symbolic HEAD (absent for unborn HEAD on git 2.39).
    pub head: Option<String>,
    /// Sorted refs.
    pub refs: Vec<RefEntry>,
    /// Sorted unique objects of `refs/retained/*`.
    pub retained: Vec<Oid>,
}

/// A bare mirror repository.
#[derive(Debug, Clone)]
pub struct Mirror {
    git: Git,
    path: PathBuf,
    max_bytes: u64,
}

pub(crate) fn parse_err(what: &str, detail: String) -> GitError {
    GitError::Parse {
        args: what.to_string(),
        detail,
    }
}

/// The most bytes the index (and any reverse index) of a pack of `objects`
/// objects takes: its header and fan-out, 20-byte id, CRC and offset per
/// object, a 4-byte reverse entry, and the trailer, with room to spare.
#[must_use]
pub fn index_bound(objects: u64) -> u64 {
    objects.saturating_mul(40).saturating_add(2048)
}

/// The most a mirror rebuilt from self-contained segments of `sizes`
/// holding `objects` objects in all writes: each segment's pack as stored
/// (its bundle size bounds it) and an index of its objects.
#[must_use]
pub fn cold_bytes(sizes: &[u64], objects: u64) -> u64 {
    sizes
        .iter()
        .fold(0u64, |a, s| a.saturating_add(*s).saturating_add(2048))
        .saturating_add(objects.saturating_mul(40))
}

/// The objects a bundle's pack declares (its header's count).
fn bundle_objects(bytes: &[u8]) -> Option<u64> {
    let end = bytes.windows(2).position(|w| w == b"\n\n")?;
    let pack = bytes.get(end + 2..)?;
    if pack.get(..4)? != b"PACK" {
        return None;
    }
    let count: [u8; 4] = pack.get(8..12)?.try_into().ok()?;
    Some(u64::from(u32::from_be_bytes(count)))
}

fn limit_err(what: &str, detail: String) -> GitError {
    GitError::Limit {
        args: what.to_string(),
        detail,
    }
}

/// Exact bytes of the files under `dir` (0 when it does not exist): what
/// [`Mirror::stored_bytes`] counts, for a mirror that may not be open.
#[must_use]
pub fn tree_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = entry.path();
            match entry.metadata() {
                Ok(m) if m.is_dir() => stack.push(p),
                Ok(m) => total = total.saturating_add(m.len()),
                Err(_) => {}
            }
        }
    }
    total
}

impl Mirror {
    /// Open a bare mirror at `path`, creating it if needed.
    ///
    /// # Errors
    /// Filesystem or git failures.
    pub fn open_or_init(path: &Path) -> Result<Self, GitError> {
        std::fs::create_dir_all(path).map_err(|source| GitError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let git = Git::new(path);
        if !path.join("HEAD").exists() {
            git.run_bytes(&["init", "-q", "--bare", "-b", "main", "."], None)?;
        }
        Ok(Self {
            git,
            path: path.to_path_buf(),
            max_bytes: DEFAULT_MAX_MIRROR_BYTES,
        })
    }

    /// Same mirror with a different storage limit.
    #[must_use]
    pub fn with_max_bytes(mut self, bytes: u64) -> Self {
        self.max_bytes = bytes;
        self
    }

    /// Same mirror whose git runner measures peak RSS (tests / evidence).
    #[must_use]
    pub fn measuring(mut self) -> Self {
        self.git = self.git.with_peak_rss();
        self
    }

    /// Same mirror with a different deadline for remote commands (tests).
    #[must_use]
    pub fn with_remote_deadline(mut self, deadline: Duration) -> Self {
        self.git = self.git.with_deadline(deadline);
        self
    }

    /// Runner bound to the mirror.
    #[must_use]
    pub fn git(&self) -> &Git {
        &self.git
    }

    /// Mirror path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// How many packs the mirror holds (one per fetch until consolidated).
    #[must_use]
    pub fn pack_count(&self) -> usize {
        std::fs::read_dir(self.path.join("objects").join("pack"))
            .map(|d| {
                d.flatten()
                    .filter(|e| e.file_name().to_string_lossy().ends_with(".pack"))
                    .count()
            })
            .unwrap_or(0)
    }

    /// Repack every pack into one (`git repack -a -d -k`: unreachable objects
    /// are kept, nothing is lost). Each fetch's thin pack is completed with
    /// full copies of the bases it stands on, so packs pile up duplicates and
    /// the mirror's size drifts from its history's: a file edited push after
    /// push would fill the mirror's room with copies of itself.
    ///
    /// # Errors
    /// Git failures (the packs are then as they were: Git replaces them only
    /// once the new one is complete).
    pub fn consolidate(&self) -> Result<(), GitError> {
        self.set_aside_abandoned()?;
        self.git
            .run_bytes(&["repack", "-a", "-d", "-k", "-q"], None)
            .map(|_| ())
    }

    /// Exact bytes under `objects/` (every pack, index, temp and loose file).
    #[must_use]
    pub fn stored_bytes(&self) -> u64 {
        tree_bytes(&self.path.join("objects"))
    }

    fn remote(&self, source: &RemoteSource) -> (Git, Vec<&'static str>) {
        source.runner(&self.git)
    }

    /// Move what an interrupted Git process left under `objects/` to
    /// `<mirror>.abandoned/`, outside what the mirror's room counts:
    /// temporary packs, indexes and objects (`tmp_*`, `incoming-*`), and a
    /// pack installed without its index (Git installs `pack-X.pack` before
    /// `pack-X.idx`, and finds packs by their index: one killed in between
    /// takes room and serves nothing; so does an index, reverse index or
    /// keep file without its pack). A fetch or a rebuild killed by its limits
    /// leaves them, and nothing else removes them. Only the job holding the
    /// mirror runs Git in it, so none of them is in use. Only the latest set
    /// set aside is kept (the earlier ones are removed): a fetch failing again
    /// and again must not fill the disk.
    ///
    /// # Errors
    /// Filesystem errors.
    pub fn set_aside_abandoned(&self) -> Result<u64, GitError> {
        let objects = self.path.join("objects");
        let io = |path: &Path| {
            let path = path.to_path_buf();
            move |source| GitError::Io { path, source }
        };
        let mut found: Vec<PathBuf> = Vec::new();
        let pack_dir = objects.join("pack");
        for dir in [objects.clone(), pack_dir.clone()] {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with("tmp_") || name.starts_with("incoming-") {
                    found.push(e.path());
                    continue;
                }
                // A pack's files: `pack-X.pack` needs `pack-X.idx`; the
                // others need `pack-X.pack` (and its index).
                if dir == pack_dir && name.starts_with("pack-") {
                    let Some((stem, ext)) = name.rsplit_once('.') else {
                        continue;
                    };
                    let has = |e: &str| pack_dir.join(format!("{stem}.{e}")).is_file();
                    let orphan = match ext {
                        "pack" => !has("idx"),
                        "idx" | "rev" | "keep" | "promisor" | "bitmap" | "mtimes" => {
                            !has("pack") || !has("idx")
                        }
                        _ => false,
                    };
                    if orphan {
                        found.push(e.path());
                    }
                }
            }
        }
        if found.is_empty() {
            return Ok(0);
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        // Only the latest set is kept (for inspection): a fetch failing again
        // and again must not fill the disk with partial packs.
        let abandoned = self.path.with_extension("abandoned");
        if abandoned.is_dir() {
            std::fs::remove_dir_all(&abandoned).map_err(io(&abandoned))?;
        }
        let aside = abandoned.join(stamp.to_string());
        std::fs::create_dir_all(&aside).map_err(io(&aside))?;
        let mut moved = 0u64;
        for (n, p) in found.iter().enumerate() {
            let name = p
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default();
            let dest = aside.join(format!("{n}-{name}"));
            moved = moved.saturating_add(tree_bytes(p));
            std::fs::rename(p, &dest).map_err(io(p))?;
        }
        Ok(moved)
    }

    /// Fetch heads, tags and retained history (pruning deleted ones) under
    /// storage and time limits, after setting aside what an interrupted one
    /// left ([`Mirror::set_aside_abandoned`]).
    ///
    /// # Errors
    /// [`GitError::Limit`] when a limit fires, other git failures otherwise.
    pub fn fetch(&self, source: &RemoteSource) -> Result<(), GitError> {
        self.set_aside_abandoned()?;
        let used = self.stored_bytes();
        let remaining = self.max_bytes.saturating_sub(used);
        // Pack and index are the only files a fetch writes; each gets half of the
        // remaining capacity (rounded down to whole KiB) so that
        // existing + pack + index stays within the limit.
        let allowance = (remaining / 2) / 1024 * 1024;
        if allowance < 1024 {
            return Err(limit_err(
                "fetch",
                format!("mirror holds {used} of {} bytes", self.max_bytes),
            ));
        }
        let (git, mut args) = self.remote(source);
        let url = source.url();
        args.extend([
            // One pack per fetch, never loose objects, so RLIMIT_FSIZE bounds it.
            "-c",
            "fetch.unpackLimit=1",
            "-c",
            "transfer.unpackLimit=1",
            "fetch",
            "-q",
            "--prune",
            "--no-write-fetch-head",
        ]);
        let mut argv: Vec<&str> = args.clone();
        argv.push(&url);
        argv.extend([
            "+refs/heads/*:refs/heads/*",
            "+refs/tags/*:refs/tags/*",
            "+refs/pull/*:refs/pull/*",
            "+refs/notes/*:refs/notes/*",
            "+refs/retained/*:refs/retained/*",
        ]);
        let outcome = git
            .with_max_file_bytes(allowance)
            .run_bytes(&argv, None)
            .map(|_| ());
        match outcome {
            // RLIMIT_FSIZE kills git's index-pack child; the parent only reports
            // "invalid index-pack output". A temp pack at the allowance proves why.
            Err(GitError::Failed { args, .. }) if self.largest_temp_pack() + 1024 >= allowance => {
                Err(GitError::Limit {
                    args,
                    detail: format!("fetch exceeded the {allowance}-byte storage allowance"),
                })
            }
            other => other,
        }
    }

    fn largest_temp_pack(&self) -> u64 {
        std::fs::read_dir(self.path.join("objects").join("pack"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("tmp_"))
            .filter_map(|e| e.metadata().ok().map(|m| m.len()))
            .max()
            .unwrap_or(0)
    }

    /// One `ls-remote --symref` advertisement of HEAD + heads + tags + retained.
    ///
    /// # Errors
    /// Git failures, deadline, or malformed output.
    pub fn advertisement(&self, source: &RemoteSource) -> Result<Advertisement, GitError> {
        let (git, mut args) = self.remote(source);
        let url = source.url();
        args.extend(["ls-remote", "--symref"]);
        let mut argv: Vec<&str> = args.clone();
        argv.push(&url);
        argv.extend([
            "HEAD",
            "refs/heads/*",
            "refs/tags/*",
            "refs/pull/*",
            "refs/notes/*",
            "refs/retained/*",
        ]);
        let raw = git.run_bytes(&argv, None)?;
        let text = String::from_utf8(raw).map_err(|e| parse_err("ls-remote", e.to_string()))?;
        let mut head = None;
        let mut out = Vec::new();
        let mut retained = Vec::new();
        for line in text.lines().filter(|l| !l.is_empty()) {
            let (left, name) = line
                .split_once('\t')
                .ok_or_else(|| parse_err("ls-remote", format!("bad line {line:?}")))?;
            if let Some(target) = left.strip_prefix("ref: ") {
                if name == "HEAD" {
                    head = Some(target.to_string());
                }
                continue;
            }
            if name == "HEAD" || name.ends_with("^{}") {
                continue;
            }
            if name.starts_with(RETAINED_REFS) {
                retained.push(Oid::parse(left).map_err(|e| parse_err("ls-remote", e))?);
                continue;
            }
            // ls-remote patterns match name *suffixes*: `refs/heads/*` also lists
            // `refs/notes/refs/heads/x`. Only the archived namespaces are kept
            // (as the fetch refspecs and `local_refs` see them); anything else
            // would make the snapshot comparison fail forever.
            if !ARCHIVED_REF_PREFIXES.iter().any(|p| name.starts_with(p)) {
                continue;
            }
            let oid = Oid::parse(left).map_err(|e| parse_err("ls-remote", e))?;
            out.push(RefEntry {
                name: name.to_string(),
                oid,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        retained.sort();
        retained.dedup();
        Ok(Advertisement {
            head,
            refs: out,
            retained,
        })
    }

    /// Sorted unique objects of the mirror's `refs/retained/*`.
    ///
    /// # Errors
    /// Git failures.
    pub fn local_retained(&self) -> Result<Vec<Oid>, GitError> {
        let text = self
            .git
            .run_text(&["for-each-ref", "--format=%(objectname)", RETAINED_REFS])?;
        let mut out = text
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| Oid::parse(l).map_err(|e| parse_err("for-each-ref", e)))
            .collect::<Result<Vec<_>, _>>()?;
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// Heads and tags currently in the mirror.
    ///
    /// # Errors
    /// Git failures.
    pub fn local_refs(&self) -> Result<Vec<RefEntry>, GitError> {
        let text = self.git.run_text(&[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads/",
            "refs/tags/",
            "refs/pull/",
            "refs/notes/",
        ])?;
        let mut out = Vec::new();
        for line in text.lines().filter(|l| !l.is_empty()) {
            let (name, oid) = line
                .split_once(' ')
                .ok_or_else(|| parse_err("for-each-ref", format!("bad line {line:?}")))?;
            out.push(RefEntry {
                name: name.to_string(),
                oid: Oid::parse(oid).map_err(|e| parse_err("for-each-ref", e))?,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Consistent snapshot: the fetched refs must equal one advertisement.
    ///
    /// HEAD is the advertised symref when present; git 2.39 does not advertise
    /// an unborn HEAD, so `default_head` (the forge's `default_branch`) is used
    /// then.
    ///
    /// # Errors
    /// Git failures, a bad `default_head`, or the source kept changing for 3 attempts.
    pub fn snapshot(
        &self,
        source: &RemoteSource,
        default_head: &str,
    ) -> Result<Snapshot, GitError> {
        if !default_head.starts_with("refs/heads/") || !valid_ref_name(default_head) {
            return Err(parse_err("default head", default_head.to_string()));
        }
        for _ in 0..3 {
            let advertised = self.advertisement(source)?;
            self.fetch(source)?;
            if self.local_refs()? == advertised.refs
                && self.local_retained()? == advertised.retained
            {
                let head = advertised
                    .head
                    .filter(|h| h.starts_with("refs/heads/") && valid_ref_name(h))
                    .unwrap_or_else(|| default_head.to_string());
                return Ok(Snapshot {
                    head,
                    refs: advertised.refs,
                    retained: advertised.retained,
                });
            }
        }
        Err(parse_err(
            "snapshot",
            "source refs changed during 3 consecutive attempts".to_string(),
        ))
    }

    /// `sha1` or `sha256`.
    ///
    /// # Errors
    /// Git failures.
    pub fn object_format(&self) -> Result<String, GitError> {
        self.git.run_text(&["rev-parse", "--show-object-format"])
    }

    /// Whether every one of `oids` is present, asked in one Git process.
    ///
    /// # Errors
    /// Git failures.
    pub fn has_objects(&self, oids: &[Oid]) -> Result<bool, GitError> {
        if oids.is_empty() {
            return Ok(true);
        }
        let mut batch = String::new();
        for o in oids {
            batch.push_str(o.as_str());
            batch.push('\n');
        }
        let out = self.git.run_bytes(
            &["cat-file", "--batch-check=%(objectname)"],
            Some(batch.as_bytes()),
        )?;
        // A missing object is answered `<oid> missing`.
        Ok(!String::from_utf8_lossy(&out)
            .lines()
            .any(|l| l.ends_with(" missing")))
    }

    /// Whether every object reachable from `tips` is present.
    ///
    /// `Ok(false)` only when git positively reports a missing or unreadable
    /// object; any other failure (signal, spawn error, unexpected exit) is an
    /// error, so callers never mistake a crash for missing data.
    ///
    /// # Errors
    /// Spawn failures or an inconclusive git run.
    pub fn has_closure(&self, tips: &[Oid]) -> Result<bool, GitError> {
        if tips.is_empty() {
            return Ok(true);
        }
        let mut input = String::new();
        for t in tips {
            input.push_str(t.as_str());
            input.push('\n');
        }
        let out = self.git.run_raw(
            &["rev-list", "--objects", "--quiet", "--stdin"],
            Some(input.as_bytes()),
        )?;
        match out.code {
            Some(0) => Ok(true),
            Some(_) if out.limited.is_none() && is_missing_object(&out.stderr) => Ok(false),
            _ => Err(GitError::Failed {
                args: "rev-list --objects --quiet --stdin".to_string(),
                status: out
                    .code
                    .map_or_else(|| "signal".to_string(), |c| format!("exit {c}")),
                stderr: out.stderr,
            }),
        }
    }

    /// Record archived tips so their objects stay reachable in the mirror.
    ///
    /// # Errors
    /// Git failures.
    pub fn mark_archived(&self, tips: &[Oid]) -> Result<(), GitError> {
        // One Git process for all of them (a repository's archived tips only
        // grow, push after push); each tip once (one transaction refuses two
        // updates of a ref).
        let distinct: BTreeSet<&Oid> = tips.iter().collect();
        let mut batch = String::new();
        for tip in distinct {
            batch.push_str(&format!("update {ARCHIVE_TIPS}{tip} {tip}\n"));
        }
        if batch.is_empty() {
            return Ok(());
        }
        self.git
            .run_bytes(&["update-ref", "--stdin"], Some(batch.as_bytes()))
            .map(|_| ())
    }

    /// Restore the mirror invariant for `manifest`, fetching segment bytes one at
    /// a time through `fetch` only for segments whose object closure is missing.
    ///
    /// # Errors
    /// Fetch errors, byte/hash/piece mismatches, git failures, or a closure that
    /// is still incomplete afterwards.
    pub fn rehydrate(
        &self,
        manifest: &Manifest,
        fetch: &mut SegmentFetch<'_>,
    ) -> Result<usize, GitError> {
        let dir = self.path.with_extension("segments");
        self.set_aside_abandoned()?;
        // A warm mirror (most jobs): one walk of every archived tip's
        // closure, not one per segment.
        let all_tips = manifest.archived_tips();
        if self.has_closure(&all_tips)? {
            self.mark_archived(&all_tips)?;
            return Ok(0);
        }
        let mut applied = 0;
        for (index, desc) in manifest.segments.iter().enumerate() {
            if self.has_closure(&desc.tips)? {
                continue;
            }
            let bytes = fetch(index, desc)
                .map_err(|e| parse_err("rehydrate", format!("segment {index}: {e}")))?;
            check_segment_bytes(index, desc, &bytes)
                .map_err(|e| parse_err("rehydrate", e.to_string()))?;
            // A self-contained segment writes its pack as stored and an index
            // of its objects: both must fit what the mirror has left (not half
            // each: a fetch's pack size is not known in advance, a segment's
            // is). Each file may also take half of what is left, as before, so
            // an older, thin segment can still append its delta bases.
            let remaining = self.max_bytes.saturating_sub(self.stored_bytes());
            let objects = bundle_objects(&bytes).unwrap_or(bytes.len() as u64);
            let idx = index_bound(objects);
            let needed = (bytes.len() as u64).saturating_add(idx);
            if needed > remaining {
                return Err(limit_err(
                    "rehydrate",
                    format!(
                        "segment {index} ({} bytes and an index of up to {idx} bytes) exceeds the {remaining} bytes the mirror has left",
                        bytes.len()
                    ),
                ));
            }
            let allowance =
                ((remaining / 2).max((bytes.len() as u64).max(idx) + 65_536)) / 1024 * 1024;
            let file = write_segment_file(&dir, index, desc, &bytes)?;
            drop(bytes);
            fetch_bundle(
                &self.git.clone().with_max_file_bytes(allowance),
                &file,
                &desc.tips,
            )?;
            applied += 1;
        }
        let tips = manifest.archived_tips();
        self.mark_archived(&tips)?;
        if !self.has_closure(&tips)? {
            return Err(parse_err(
                "rehydrate",
                "object closure still incomplete".to_string(),
            ));
        }
        Ok(applied)
    }
}

fn is_missing_object(stderr: &str) -> bool {
    let e = stderr.to_ascii_lowercase();
    [
        "missing",
        "bad object",
        "unable to read",
        "could not read",
        "not a valid object",
    ]
    .iter()
    .any(|m| e.contains(m))
}

/// Write a segment to `<dir>/<index>-<sha>.bundle` (kept as evidence).
///
/// # Errors
/// Filesystem errors.
pub fn write_segment_file(
    dir: &Path,
    index: usize,
    desc: &SegmentDesc,
    bytes: &[u8],
) -> Result<PathBuf, GitError> {
    std::fs::create_dir_all(dir).map_err(|source| GitError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let file = dir.join(format!("{index:04}-{}.bundle", desc.sha256));
    std::fs::write(&file, bytes).map_err(|source| GitError::Io {
        path: file.clone(),
        source,
    })?;
    // Absolute path: git runs with `-C <repo>`, so a relative path would resolve
    // against the repository instead of the caller's directory.
    std::fs::canonicalize(&file).map_err(|source| GitError::Io { path: file, source })
}

/// `git bundle verify`, then `git bundle unbundle` (always runs
/// `index-pack --fix-thin`, unlike `git fetch <bundle>`, which skips the pack when
/// existing refs make the tips look connected), then retention refs for the tips.
///
/// # Errors
/// Git failures (missing prerequisites, corrupt pack).
pub fn fetch_bundle(git: &Git, file: &Path, tips: &[Oid]) -> Result<(), GitError> {
    let path = file.display().to_string();
    git.run_bytes(&["bundle", "verify", "-q", &path], None)?;
    git.run_bytes(&["bundle", "unbundle", &path], None)?;
    for tip in tips {
        let name = format!("{ARCHIVE_TIPS}{tip}");
        git.run_bytes(&["update-ref", &name, tip.as_str()], None)?;
    }
    Ok(())
}
