//! T-scratch: a passing test's scratch directories go, a failing one's stay.

use forge_archive::scratch::{fresh_dir, keep_this_tests_dirs, KEEP_VAR};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::mpsc;

#[allow(clippy::panic)]
fn fail(msg: &str) -> ! {
    panic!("{msg}")
}

/// A passing test's directories go (a read-only part included); a
/// failing test's stay.
#[test]
fn a_passing_tests_directories_go_and_a_failing_ones_stay() {
    if std::env::var_os(KEEP_VAR).is_some() {
        return;
    }
    let passed = std::thread::Builder::new()
        .name("scratch-passing-test".to_string())
        .spawn(|| {
            let dir = fresh_dir("scratch-pass");
            let locked = dir.join("locked");
            let _ = std::fs::create_dir_all(locked.join("inner"));
            let _ = std::fs::write(locked.join("inner").join("f"), b"x");
            let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555));
            dir
        })
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .join()
        .unwrap_or_else(|_| fail("the passing thread panicked"));
    assert!(!passed.as_os_str().is_empty());
    assert!(
        !passed.exists(),
        "a passing test's directory goes: {}",
        passed.display()
    );

    let (tx, rx) = mpsc::channel::<PathBuf>();
    let failed = std::thread::Builder::new()
        .name("scratch-failing-test".to_string())
        .spawn(move || {
            let dir = fresh_dir("scratch-fail");
            let _ = tx.send(dir);
            fail("this failure is deliberate (a failing test's directory stays)");
        })
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .join();
    assert!(failed.is_err(), "the failing thread failed");
    let kept = rx.recv().unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(
        kept.exists(),
        "a failing test's directory stays: {}",
        kept.display()
    );
    let _ = std::fs::remove_dir_all(&kept);

    // A test failing by returning an error (no panic) keeps its directory
    // through `keep_this_tests_dirs`.
    let returned = std::thread::Builder::new()
        .name("scratch-erring-test".to_string())
        .spawn(|| {
            let dir = fresh_dir("scratch-err");
            keep_this_tests_dirs();
            dir
        })
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .join()
        .unwrap_or_else(|_| fail("the erring thread panicked"));
    assert!(
        returned.exists(),
        "an erring test's directory stays: {}",
        returned.display()
    );
    let _ = std::fs::remove_dir_all(&returned);
}
