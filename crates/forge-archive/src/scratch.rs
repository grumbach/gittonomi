//! Disposable directories for tests, under
//! `<workspace>/.poc/test-runs/`.
//!
//! A directory made on a test's own thread goes when that test passes (when
//! its thread ends without a panic) and stays when it fails, to be looked at:
//! its path is printed with the failure. A test that fails by returning an
//! error, not by panicking, calls [`keep_this_tests_dirs`] on that error's
//! way out. `FORGE_POC_KEEP_TEST_DIRS=1` keeps every one. Directories made
//! elsewhere (helper threads) are kept.

use std::cell::Cell;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Once;
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);
static WATCH_PANICS: Once = Once::new();

/// Set (to anything) to keep every test directory, passing tests' too.
pub const KEEP_VAR: &str = "FORGE_POC_KEEP_TEST_DIRS";

/// The directories a test thread made, removed when the thread ends unless
/// it panicked.
struct Owned {
    dirs: Cell<Vec<PathBuf>>,
    failed: Cell<bool>,
}

impl Drop for Owned {
    fn drop(&mut self) {
        let dirs = self.dirs.take();
        if self.failed.get() || std::env::var_os(KEEP_VAR).is_some() {
            return;
        }
        let root = test_root();
        for dir in dirs {
            // Only what this module made: a named directory under the root.
            if dir.starts_with(&root) && dir != root {
                remove_tree(&dir);
            }
        }
    }
}

thread_local! {
    static OWNED: Owned = const {
        Owned {
            dirs: Cell::new(Vec::new()),
            failed: Cell::new(false),
        }
    };
}

/// Workspace root, derived from this crate's manifest directory.
#[must_use]
pub fn workspace_root() -> PathBuf {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    crate_dir
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| crate_dir.to_path_buf(), Path::to_path_buf)
}

/// Root for disposable test directories (`FORGE_POC_TEST_ROOT` overrides).
#[must_use]
pub fn test_root() -> PathBuf {
    std::env::var_os("FORGE_POC_TEST_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root().join(".poc").join("test-runs"))
}

/// A new, empty, uniquely named directory under [`test_root`]. Made on a
/// test's thread, it goes when the test passes (see the module).
///
/// Creation errors surface later as git errors with the path in the message,
/// which keeps test code free of unwraps.
#[must_use]
pub fn fresh_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = test_root().join(format!("{label}-{pid}-{nanos}-{n}"));
    let _ = std::fs::create_dir_all(&dir);
    if on_a_test_thread() {
        watch_panics();
        let _ = OWNED.try_with(|o| {
            let mut dirs = o.dirs.take();
            dirs.push(dir.clone());
            o.dirs.set(dirs);
        });
    }
    dir
}

/// Whether this is a test's own thread: the test harness names each one
/// after its test. The main thread (a demo, or a harness running tests on
/// it) and runtime or unnamed helper threads, which may end while the test
/// still uses the directory, are not.
fn on_a_test_thread() -> bool {
    std::thread::current()
        .name()
        .is_some_and(|n| n != "main" && !n.starts_with("tokio-"))
}

/// Mark the panicking thread's directories to be kept (a failing test),
/// then report the panic as before.
fn watch_panics() {
    WATCH_PANICS.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            keep_this_tests_dirs();
            previous(info);
        }));
    });
}

/// Keep the directories this thread made (its test failed), and say where
/// they are. Called by the panic hook, and by a test that fails by returning
/// an error.
pub fn keep_this_tests_dirs() {
    let _ = OWNED.try_with(|o| {
        if o.failed.replace(true) {
            return;
        }
        let dirs = o.dirs.take();
        for dir in &dirs {
            eprintln!("test directory kept: {}", dir.display());
        }
        o.dirs.set(dirs);
    });
}

/// Remove `dir`; a test may leave part of it read-only, so on failure the
/// tree is made writable and removed again. Errors are ignored (what stays
/// is left under `.poc/test-runs/`).
fn remove_tree(dir: &Path) {
    if std::fs::remove_dir_all(dir).is_ok() {
        return;
    }
    make_writable(dir);
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(unix)]
fn make_writable(dir: &Path) {
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        // Not followed: a link to a directory is removed as a link.
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            make_writable(&entry.path());
        }
    }
}

#[cfg(not(unix))]
fn make_writable(_dir: &Path) {}
