//! Deterministic fixture repositories.
//!
//! Identity, timestamps, file contents and config are all fixed, so the same
//! stage always yields the same commit ids on any machine with a compatible git.
//! Stage one is the "first push"; stage two is a second push with new commits, a
//! merge, a force-pushed branch, a new annotated tag and a deleted tag.

use std::path::Path;

use crate::git::{Git, GitError};

/// Which point of the demo history to build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemoStage {
    /// First push: main, feature, rewrite, v1.0 (annotated), light (lightweight).
    One,
    /// Second push on top of stage one.
    Two,
}

/// Size of the incompressible blob, chosen so its segment spans many 64 KiB pieces.
pub const BLOB_LEN: usize = 2 * 1024 * 1024;

const T0: u64 = 1_700_000_000;

/// Deterministic incompressible bytes (xorshift32).
#[must_use]
pub fn pseudo_random_bytes(len: usize, seed: u32) -> Vec<u8> {
    let mut state = seed.max(1);
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len);
    out
}

struct Builder {
    git: Git,
}

impl Builder {
    fn init(dir: &Path) -> Result<Self, GitError> {
        std::fs::create_dir_all(dir).map_err(|source| GitError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let git = Git::new(dir);
        git.run_bytes(&["init", "-q", "-b", "main"], None)?;
        Ok(Self { git })
    }

    fn open(dir: &Path) -> Self {
        Self { git: Git::new(dir) }
    }

    fn dated(&self, offset: u64) -> Git {
        let date = format!("@{} +0000", T0 + offset);
        self.git
            .clone()
            .with_env("GIT_AUTHOR_DATE", &date)
            .with_env("GIT_COMMITTER_DATE", &date)
    }

    fn write(&self, rel: &str, contents: &[u8]) -> Result<(), GitError> {
        let path = self.git.dir().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| GitError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        std::fs::write(&path, contents).map_err(|source| GitError::Io { path, source })
    }

    fn commit(&self, rel: &str, contents: &[u8], offset: u64, msg: &str) -> Result<(), GitError> {
        self.write(rel, contents)?;
        self.git.run_bytes(&["add", "--", rel], None)?;
        self.dated(offset)
            .run_bytes(&["commit", "-q", "-m", msg], None)
            .map(|_| ())
    }

    fn checkout(&self, args: &[&str]) -> Result<(), GitError> {
        let mut full = vec!["checkout", "-q"];
        full.extend_from_slice(args);
        self.git.run_bytes(&full, None).map(|_| ())
    }

    fn annotated_tag(&self, name: &str, offset: u64, msg: &str) -> Result<(), GitError> {
        self.dated(offset)
            .run_bytes(&["tag", "-a", name, "-m", msg], None)
            .map(|_| ())
    }
}

fn stage_one(b: &Builder) -> Result<(), GitError> {
    b.commit("README.md", b"# demo\n\nFixture repository.\n", 0, "init")?;
    b.commit(
        "assets/blob.bin",
        &pseudo_random_bytes(BLOB_LEN, 0xA5A5_0001),
        100,
        "add incompressible asset",
    )?;
    b.commit("src/lib.txt", b"version 1\n", 200, "add src")?;
    b.annotated_tag("v1.0", 250, "release 1.0")?;
    b.checkout(&["-b", "feature"])?;
    b.commit("feature.txt", b"feature step 1\n", 300, "feature: step 1")?;
    b.checkout(&["main"])?;
    b.checkout(&["-b", "rewrite"])?;
    b.commit("rewrite.txt", b"first draft\n", 350, "rewrite: draft")?;
    b.checkout(&["main"])?;
    b.commit("src/lib.txt", b"version 2\n", 400, "src: v2")?;
    b.git.run_bytes(&["tag", "light"], None)?;
    Ok(())
}

fn stage_two(b: &Builder) -> Result<(), GitError> {
    b.checkout(&["main"])?;
    b.commit("src/lib.txt", b"version 3\n", 500, "src: v3")?;
    b.commit("CHANGELOG.md", b"- v3\n", 600, "changelog")?;
    b.checkout(&["feature"])?;
    b.commit("feature.txt", b"feature step 2\n", 700, "feature: step 2")?;
    b.checkout(&["main"])?;
    b.dated(800).run_bytes(
        &["merge", "--no-ff", "-q", "-m", "merge feature", "feature"],
        None,
    )?;
    // Force-push shape: rewrite is reset behind its old tip and diverges.
    b.checkout(&["rewrite"])?;
    b.git
        .run_bytes(&["reset", "-q", "--hard", "v1.0^{commit}"], None)?;
    b.commit(
        "rewrite.txt",
        b"rewritten from scratch\n",
        900,
        "rewrite: redo",
    )?;
    b.checkout(&["main"])?;
    b.annotated_tag("v2.0", 950, "release 2.0")?;
    b.git.run_bytes(&["tag", "-d", "light"], None)?;
    Ok(())
}

/// Build the public demo repository at `dir` up to `stage`.
///
/// For [`DemoStage::Two`] on a directory that already holds stage one, only
/// the second push is applied; on an empty directory both are applied.
///
/// # Errors
/// Propagates git and filesystem failures.
pub fn build_demo(dir: &Path, stage: DemoStage) -> Result<(), GitError> {
    build_demo_with(dir, stage, None)
}

/// [`build_demo`] with every git command running the hooks in `hooks` (for
/// example the forge's retention hooks, so the fixture's own rewinds and
/// deletions leave `refs/retained/*` exactly as a push to the forge would).
///
/// # Errors
/// Propagates git and filesystem failures.
pub fn build_demo_with(dir: &Path, stage: DemoStage, hooks: Option<&Path>) -> Result<(), GitError> {
    let has_repo = dir.join(".git").exists();
    let mut builder = if has_repo {
        Builder::open(dir)
    } else {
        let b = Builder::init(dir)?;
        stage_one(&b)?;
        b
    };
    if let Some(h) = hooks {
        builder.git = builder.git.with_hooks_path(h);
    }
    if stage == DemoStage::Two {
        stage_two(&builder)?;
    }
    Ok(())
}

/// Build the private fixture repository at `dir`.
///
/// # Errors
/// Propagates git and filesystem failures.
pub fn build_secret(dir: &Path) -> Result<(), GitError> {
    let b = Builder::init(dir)?;
    b.commit("PLAN.md", b"private plan v1\n", 1000, "secret: init")?;
    b.commit("PLAN.md", b"private plan v2\n", 1100, "secret: revise")?;
    b.annotated_tag("s1", 1150, "secret milestone")?;
    Ok(())
}
