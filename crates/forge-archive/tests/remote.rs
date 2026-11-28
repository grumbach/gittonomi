//! Remote access: destinations are restricted, credentials never reach argv or
//! error text, and every remote command has a deadline that kills its helpers.

use std::io::Read;
use std::net::TcpListener;
use std::time::{Duration, Instant};

use forge_archive::git::GitError;
use forge_archive::mirror::{Mirror, RemoteSource};
use forge_archive::scratch::fresh_dir;

#[allow(clippy::panic)]
fn fail(msg: &str) -> ! {
    panic!("{msg}")
}

#[test]
fn forge_sources_only_accept_a_clean_origin_and_owner_name() {
    let ok =
        RemoteSource::forge("http://127.0.0.1:3000", "alice/demo", None).map(|s| s.display_url());
    assert_eq!(
        ok.ok().as_deref(),
        Some("http://127.0.0.1:3000/alice/demo.git")
    );
    // A leading dot is a name like any other (Gitea's `.profile`).
    let profile = RemoteSource::forge("http://127.0.0.1:3000", "alice/.profile", None)
        .map(|s| s.display_url());
    assert_eq!(
        profile.ok().as_deref(),
        Some("http://127.0.0.1:3000/alice/.profile.git")
    );
    for (origin, name) in [
        ("ftp://x", "a/b"),
        ("http://user:pw@host", "a/b"),
        ("http://host/path", "a/b"),
        ("http://host?q=1", "a/b"),
        ("http://host", "a/b/c"),
        ("http://host", "../etc"),
        ("http://host", "a/.."),
        ("http://host", "./b"),
        ("http://host", "a b/c"),
        ("file:///tmp", "a/b"),
    ] {
        assert!(
            RemoteSource::forge(origin, name, None).is_err(),
            "{origin} {name}"
        );
    }
    let newline = RemoteSource::forge(
        "http://host",
        "a/b",
        Some("Authorization: x\r\nX-Evil: 1".to_string()),
    );
    assert!(newline.is_err());
}

#[test]
fn credentials_never_appear_in_errors_or_debug_output() {
    // Nothing listens on port 9 on loopback; the fetch fails fast.
    let secret = "c2VjcmV0LXRva2VuLXZhbHVl";
    let src = RemoteSource::forge(
        "http://127.0.0.1:9",
        "alice/demo",
        Some(format!("Authorization: Basic {secret}")),
    )
    .unwrap_or_else(|e| fail(&format!("{e}")));
    assert!(!format!("{src:?}").contains(secret));
    let mirror = Mirror::open_or_init(&fresh_dir("cred").join("m.git"))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    // The runner that carries the secret must not print it either.
    let runner = forge_archive::git::Git::new(mirror.path()).with_secret_config(
        "http.extraHeader",
        &format!("Authorization: Basic {secret}"),
    );
    assert!(
        !format!("{runner:?}").contains(secret),
        "Git Debug leaked the secret"
    );
    let err = mirror
        .fetch(&src)
        .err()
        .map(|e| format!("{e} {e:?}"))
        .unwrap_or_default();
    assert!(!err.is_empty(), "fetch to a closed port must fail");
    assert!(!err.contains(secret), "secret leaked: {err}");
    let err = mirror
        .advertisement(&src)
        .err()
        .map(|e| format!("{e} {e:?}"))
        .unwrap_or_default();
    assert!(!err.contains(secret), "secret leaked: {err}");
}

#[test]
fn a_stalled_forge_cannot_hold_a_worker_past_the_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| fail(&format!("{e}")));
    let port = listener.local_addr().map(|a| a.port()).unwrap_or_default();
    // Accept connections and never answer.
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            let mut s = stream;
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            held.push(s);
        }
    });
    let src = RemoteSource::forge(&format!("http://127.0.0.1:{port}"), "alice/demo", None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let mirror = Mirror::open_or_init(&fresh_dir("stall").join("m.git"))
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .with_remote_deadline(Duration::from_secs(2));
    for op in ["ls-remote", "fetch"] {
        let t = Instant::now();
        let res = if op == "fetch" {
            mirror.fetch(&src)
        } else {
            mirror.advertisement(&src).map(|_| ())
        };
        let took = t.elapsed();
        assert!(matches!(res, Err(GitError::Limit { .. })), "{op}: {res:?}");
        assert!(took < Duration::from_secs(10), "{op} took {took:?}");
    }
}
