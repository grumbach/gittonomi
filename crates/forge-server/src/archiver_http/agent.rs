//! Agent read API: the *archived* state of a repository.
//!
//! Every answer names the signed manifest `version` it reflects. Contents come
//! from a view repository rebuilt from verified segment bytes (hot cache or
//! Autonomi), never from the forge. Writes go to the forge (Gitea content API);
//! the archiver archives them like any push. `GET .../wait` lets an agent block
//! until a newer version is archived.
//!
//! Authentication: a browser session (`Bearer`) or a forge token (`token`), and
//! the caller's permission is re-checked with the forge on every request.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use forge_archive::git::Git;
use forge_archiver::forge_api::{ForgeApi, Permission};
use forge_archiver::JobError;
use forge_core::digest::Digest;
use forge_core::envelope::Opened;
use forge_core::manifest::Visibility;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::OwnedSemaphorePermit;

use super::{err, head_or_err, Service, Shared};

/// Largest file served by `blob`.
const MAX_BLOB: usize = 16 * 1024 * 1024;
/// Longest `wait`.
const MAX_WAIT: Duration = Duration::from_secs(60);

type Res<T> = Result<T, Response>;

#[derive(Debug, Deserialize)]
pub(super) struct ViewQuery {
    #[serde(default, rename = "ref")]
    rev: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(super) struct WaitQuery {
    #[serde(default)]
    after: Option<u64>,
    #[serde(default)]
    timeout: Option<u64>,
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Res<T> + Send + 'static) -> Res<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
}

fn clean_path(raw: Option<&str>) -> Res<String> {
    let Some(p) = raw.map(|p| p.trim_matches('/')).filter(|p| !p.is_empty()) else {
        return Ok(String::new());
    };
    let ok = p.len() <= 4096
        && !p.chars().any(|c| c.is_control() || c == '\\')
        && p.split('/').all(|c| !c.is_empty() && c != "." && c != "..");
    if ok {
        Ok(p.to_string())
    } else {
        Err(err(StatusCode::UNPROCESSABLE_ENTITY, "invalid path"))
    }
}

fn is_oid(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The archived commit for `rev`, as the browser resolves it (web/refs.js):
/// a full ref name of the signed head manifest exactly; else a commit id the
/// archive holds (reachable from this version's refs); else a short name, the
/// branch before the tag. A branch named `refs/tags/x`, or named like a
/// commit id, never takes over the tag `x` or that commit: it is reached by
/// its full name. Default: the manifest's HEAD branch.
fn resolve_rev(git: &Git, head: &Opened, rev: Option<&str>) -> Res<(String, String)> {
    let m = &head.manifest;
    let want = rev.filter(|r| !r.is_empty()).unwrap_or(&m.head).to_string();
    let exact = m.refs.iter().find(|r| r.name == want);
    let short = || {
        m.refs
            .iter()
            .find(|r| r.name == format!("refs/heads/{want}"))
            .or_else(|| {
                m.refs
                    .iter()
                    .find(|r| r.name == format!("refs/tags/{want}"))
            })
    };
    let peel = |oid: &str| {
        git.run_text(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{oid}^{{commit}}"),
        ])
        .ok()
        .filter(|c| is_oid(c))
    };
    let not_found = || err(StatusCode::NOT_FOUND, "commit not in this archived version");
    // A raw commit id counts only when this version archived it: reachable
    // from one of its archived tips (its refs, and the history pushes rewound
    // or deleted, which it keeps), not merely present in the shared view
    // repository, which may hold a newer version's objects.
    let archived_commit = || -> Option<String> {
        if !is_oid(&want) {
            return None;
        }
        let commit = peel(&want.to_lowercase())?;
        // One walk, however many tips: what `commit` reaches that no archived
        // tip does; nothing means an archived tip reaches it.
        let mut revs = format!("{commit}\n");
        for t in m.archived_tips() {
            revs.push_str(&format!("^{t}\n"));
        }
        let outside = git
            .clone()
            .with_deadline(Duration::from_secs(20))
            .run_text_stdin(&["rev-list", "-n", "1", "--stdin"], revs.as_bytes())
            .ok()?;
        outside.trim().is_empty().then_some(commit)
    };
    let commit = if let Some(r) = exact {
        peel(r.oid.as_str()).ok_or_else(not_found)?
    } else if let Some(c) = archived_commit() {
        c
    } else if let Some(r) = short() {
        peel(r.oid.as_str()).ok_or_else(not_found)?
    } else if is_oid(&want) {
        return Err(not_found());
    } else {
        return Err(err(
            StatusCode::NOT_FOUND,
            "ref not in the archived manifest",
        ));
    };
    Ok((want, commit))
}

/// Caller permission + the archive's view repository at its signed head, and a
/// read slot (released when the blocking work that holds it ends).
async fn view(
    svc: &Shared,
    headers: &HeaderMap,
    owner: &str,
    name: &str,
) -> Res<(PathBuf, Opened, OwnedSemaphorePermit)> {
    let slot = Arc::clone(&svc.agent_reads)
        .try_acquire_owned()
        .map_err(|_| err(StatusCode::SERVICE_UNAVAILABLE, "agent reads busy; retry"))?;
    let (aid, _) = svc.resolve(headers, owner, name).await?;
    // Hydration runs in its own task that owns the read slot: if this request
    // is cancelled, the slot stays taken until the hydration really ends.
    let svc2 = Arc::clone(svc);
    let task = tokio::spawn(async move {
        let result = svc2.archiver.view_repo(&aid).await;
        (result, slot)
    });
    let (result, slot) = task
        .await
        .map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "view task failed"))?;
    match result {
        Ok((path, head)) => Ok((path, head, slot)),
        Err(JobError::NotArchived) => Err(err(StatusCode::NOT_FOUND, "not archived yet")),
        // An archived manifest or segment the store cannot provide now (also a
        // "not found" from a frozen network) is unavailable, not unarchived.
        Err(e) => Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("archived content not available from Autonomi just now: {e}"),
        )),
    }
}

fn version_headers(resp: &mut Response, head: &Opened) {
    for (k, v) in [
        ("x-archive-version", head.manifest.version.to_string()),
        ("x-manifest-sha256", head.payload_sha256.to_hex()),
    ] {
        if let Ok(hv) = HeaderValue::from_str(&v) {
            resp.headers_mut().insert(k, hv);
        }
    }
}

/// `GET /api/info`: what an agent needs to start (no authentication).
pub(super) async fn info(State(svc): State<Shared>) -> Response {
    let pk = svc.archiver.public_key();
    Json(json!({
        "service": "autonomi-forge archiver",
        "forge_origin": svc.forge.origin(),
        "forge_instance": svc.forge.instance_id(),
        // Where the archive UI's sign-in (OAuth2: GET /auth/login) sends
        // the browser: the forge's own pages.
        "forge_web": svc.cfg.oauth.forge_public_origin,
        // Started for tests (--test-hooks): the pages' test switches work.
        "test_hooks": svc.cfg.test_hooks,
        "archive_key": { "public_key": pk.to_hex(), "key_id": pk.key_id(), "alg": "ed25519" },
        "docs": "/api/agent",
    }))
    .into_response()
}

/// `GET /api/agent`: a machine-readable index of the agent API.
pub(super) async fn agent_index() -> Response {
    Json(json!({
        "auth": "Authorization: token <forge token> (or Bearer <archiver session>)",
        "read_archived_state_here": {
            "GET /api/archives": "archived repositories you can read",
            "GET /api/repos/{owner}/{repo}": "archive status: head_version, lags, last_error",
            "GET /api/repos/{owner}/{repo}/refs": "signed head manifest: version, refs, HEAD",
            "GET /api/repos/{owner}/{repo}/tree?ref=&path=": "directory listing at an archived ref",
            "GET /api/repos/{owner}/{repo}/blob?ref=&path=": "file bytes at an archived ref",
            "GET /api/repos/{owner}/{repo}/commits?ref=&path=&limit=": "archived history, newest first",
            "GET /api/repos/{owner}/{repo}/wait?after=N&timeout=S": "block until version > N is archived",
            "GET /api/repos/{owner}/{repo}/manifest": "the signed manifest envelope (verify it yourself)"
        },
        "write_through_the_forge": {
            "POST {forge}/api/v1/repos/{owner}/{repo}/contents": "commit several files (create/update/delete)",
            "POST|PUT|DELETE {forge}/api/v1/repos/{owner}/{repo}/contents/{path}": "one file (update/delete need its sha)",
            "POST {forge}/api/v1/repos/{owner}/{repo}/branches": "create a branch",
            "GET {forge}/api/v1/repos/{owner}/{repo}/contents/{path}?ref=": "live (not yet archived) state"
        },
        "flow": "write via the forge -> its push hook -> archiver signs vN+1 and stores it on Autonomi -> /wait returns -> read the archived state here; the web UI updates live"
    }))
    .into_response()
}

/// `GET /api/archives`: archived repositories the caller may read.
pub(super) async fn list_archives(State(svc): State<Shared>, headers: HeaderMap) -> Response {
    let token = svc.session(&headers).map(|(_, s)| s.forge_token);
    let mut out = Vec::new();
    for aid in svc.archiver.archive_ids().unwrap_or_default() {
        let Ok(st) = svc.archiver.archive_state(&aid) else {
            continue;
        };
        if st.head_version == 0 {
            continue;
        }
        let Some(full_name) = st.full_name.clone() else {
            continue;
        };
        let Some((owner, name)) = full_name.split_once('/') else {
            continue;
        };
        // The forge's visibility now; `visibility` is how the archive is
        // stored (`private`: sealed, as every new archive is).
        let readable = match svc
            .forge
            .repo_for_caller(token.as_deref(), owner, name)
            .await
        {
            Ok(r)
                if r.permission >= Permission::Read
                    && svc.archiver.archive_id_for(r.info.id) == aid =>
            {
                Some(r.info.private)
            }
            _ => None,
        };
        if let Some(private) = readable {
            out.push(json!({
                "owner": owner, "name": name, "full_name": full_name, "visibility": st.visibility,
                "repository_visibility": if private { "private" } else { "public" },
                "sealed": st.visibility.as_deref() == Some("private"),
                "version": st.head_version, "state": st.state, "archived_at": st.archived_at,
                "archive_id": st.archive_id,
            }));
        }
    }
    Json(Value::Array(out)).into_response()
}

/// `GET /api/repos/{owner}/{repo}/refs`.
pub(super) async fn refs(
    State(svc): State<Shared>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let (aid, _, private) = match svc.resolve_visible(&headers, &owner, &name).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let head = match head_or_err(&svc, &aid).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let m = &head.manifest;
    let mut resp = Json(json!({
        "archive_id": aid.to_hex(),
        "version": m.version,
        "manifest_sha256": head.payload_sha256.to_hex(),
        "key_id": head.key_id,
        "visibility": m.forge.visibility,
        "repository_visibility": if private { "private" } else { "public" },
        "sealed": m.forge.visibility == Visibility::Private,
        "head": m.head,
        "refs": m.refs.iter().map(|r| json!({ "name": r.name, "oid": r.oid.as_str() })).collect::<Vec<_>>(),
        "segments": m.segments.len(),
        "created_at": m.created_at,
    }))
    .into_response();
    version_headers(&mut resp, &head);
    resp
}

/// `GET /api/repos/{owner}/{repo}/tree?ref=&path=`.
pub(super) async fn tree(
    State(svc): State<Shared>,
    Path((owner, name)): Path<(String, String)>,
    Query(q): Query<ViewQuery>,
    headers: HeaderMap,
) -> Response {
    let (path, head, slot) = match view(&svc, &headers, &owner, &name).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let dir = match clean_path(q.path.as_deref()) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let head2 = head.clone();
    let result = blocking(move || -> Res<Value> {
        let _slot = slot;
        let git = Git::new(&path);
        let (rev, commit) = resolve_rev(&git, &head2, q.rev.as_deref())?;
        let spec = if dir.is_empty() { commit.clone() } else { format!("{commit}:{dir}") };
        let raw = git
            .run_bytes(&["ls-tree", "-l", "-z", &spec], None)
            .map_err(|_| err(StatusCode::NOT_FOUND, "path not found"))?;
        let mut entries = Vec::new();
        for rec in raw.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let text = String::from_utf8_lossy(rec);
            let Some((meta, entry)) = text.split_once('\t') else { continue };
            let parts: Vec<&str> = meta.split_whitespace().collect();
            let (Some(mode), Some(oid), Some(size)) = (parts.first(), parts.get(2), parts.get(3)) else {
                continue;
            };
            let kind = match *mode {
                "040000" => "dir",
                "120000" => "symlink",
                "160000" => "submodule",
                _ => "file",
            };
            entries.push(json!({
                "name": entry,
                "path": if dir.is_empty() { entry.to_string() } else { format!("{dir}/{entry}") },
                "type": kind, "mode": mode, "oid": oid, "size": size.parse::<u64>().ok(),
            }));
        }
        Ok(json!({ "version": head2.manifest.version, "ref": rev, "commit": commit, "path": dir, "entries": entries }))
    })
    .await;
    match result {
        Ok(v) => {
            let mut resp = Json(v).into_response();
            version_headers(&mut resp, &head);
            resp
        }
        Err(r) => r,
    }
}

/// `GET /api/repos/{owner}/{repo}/blob?ref=&path=`: raw bytes.
pub(super) async fn blob(
    State(svc): State<Shared>,
    Path((owner, name)): Path<(String, String)>,
    Query(q): Query<ViewQuery>,
    headers: HeaderMap,
) -> Response {
    let (path, head, slot) = match view(&svc, &headers, &owner, &name).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let file = match clean_path(q.path.as_deref()) {
        Ok(f) if !f.is_empty() => f,
        Ok(_) => return err(StatusCode::UNPROCESSABLE_ENTITY, "path is required"),
        Err(r) => return r,
    };
    let head2 = head.clone();
    let result = blocking(move || -> Res<(String, String, Vec<u8>)> {
        let _slot = slot;
        let git = Git::new(&path);
        let (_, commit) = resolve_rev(&git, &head2, q.rev.as_deref())?;
        let spec = format!("{commit}:{file}");
        let kind = git
            .run_text(&["cat-file", "-t", &spec])
            .map_err(|_| err(StatusCode::NOT_FOUND, "path not found"))?;
        if kind != "blob" {
            return Err(err(StatusCode::UNPROCESSABLE_ENTITY, "not a file"));
        }
        let oid = git
            .run_text(&["rev-parse", &spec])
            .map_err(|_| err(StatusCode::NOT_FOUND, "path not found"))?;
        let bytes = git
            .run_bytes_capped(&["cat-file", "blob", &oid], None, MAX_BLOB)
            .map_err(|_| err(StatusCode::PAYLOAD_TOO_LARGE, "file over the API limit"))?;
        Ok((commit, oid, bytes))
    })
    .await;
    match result {
        Ok((commit, oid, bytes)) => {
            let mut resp = (
                [
                    ("content-type", "application/octet-stream"),
                    ("cache-control", "no-store"),
                    ("x-content-type-options", "nosniff"),
                ],
                bytes,
            )
                .into_response();
            version_headers(&mut resp, &head);
            for (k, v) in [("x-git-oid", oid), ("x-git-commit", commit)] {
                if let Ok(hv) = HeaderValue::from_str(&v) {
                    resp.headers_mut().insert(k, hv);
                }
            }
            resp
        }
        Err(r) => r,
    }
}

fn person(name: &str, email: &str, time: &str) -> Value {
    json!({ "name": name, "email": email, "time": time.parse::<i64>().unwrap_or(0) })
}

/// `GET /api/repos/{owner}/{repo}/commits?ref=&path=&limit=`: newest first.
pub(super) async fn commits(
    State(svc): State<Shared>,
    Path((owner, name)): Path<(String, String)>,
    Query(q): Query<ViewQuery>,
    headers: HeaderMap,
) -> Response {
    let (path, head, slot) = match view(&svc, &headers, &owner, &name).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let file = match clean_path(q.path.as_deref()) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let head2 = head.clone();
    let result = blocking(move || -> Res<Value> {
        let _slot = slot;
        let git = Git::new(&path);
        let (rev, commit) = resolve_rev(&git, &head2, q.rev.as_deref())?;
        let fmt = "--format=%H%x1f%T%x1f%P%x1f%an%x1f%ae%x1f%at%x1f%cn%x1f%ce%x1f%ct%x1f%B";
        let max = format!("--max-count={}", limit + 1);
        let mut args = vec!["log", "-z", fmt, max.as_str(), commit.as_str()];
        if !file.is_empty() {
            args.push("--");
            args.push(file.as_str());
        }
        let raw = git
            .run_bytes(&args, None)
            .map_err(|_| err(StatusCode::NOT_FOUND, "history not found"))?;
        let mut list = Vec::new();
        for rec in raw.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let text = String::from_utf8_lossy(rec);
            let f: Vec<&str> = text.splitn(10, '\u{1f}').collect();
            let get = |i: usize| f.get(i).copied().unwrap_or_default();
            list.push(json!({
                "oid": get(0), "tree": get(1),
                "parents": get(2).split_whitespace().collect::<Vec<_>>(),
                "author": person(get(3), get(4), get(5)),
                "committer": person(get(6), get(7), get(8)),
                "message": get(9),
            }));
        }
        let has_more = list.len() > limit;
        list.truncate(limit);
        Ok(json!({ "version": head2.manifest.version, "ref": rev, "commit": commit, "commits": list, "has_more": has_more }))
    })
    .await;
    match result {
        Ok(v) => {
            let mut resp = Json(v).into_response();
            version_headers(&mut resp, &head);
            resp
        }
        Err(r) => r,
    }
}

fn status_json(svc: &Service, aid: &Digest) -> Value {
    svc.archiver.archive_state(aid).map_or(Value::Null, |st| {
        json!({
            "archive_id": st.archive_id, "full_name": st.full_name, "visibility": st.visibility,
            "sealed": st.visibility.as_deref().map(|v| v == "private"),
            "state": st.state, "version": st.head_version, "change_gen": st.change_gen,
            "clean_gen": st.clean_gen, "last_error": st.last_error,
        })
    })
}

/// `GET /api/repos/{owner}/{repo}/wait?after=N&timeout=S`: returns as soon as
/// an archived version greater than `N` exists (`changed: true`), or after
/// `S` seconds (at most 60) with `changed: false`.
pub(super) async fn wait(
    State(svc): State<Shared>,
    Path((owner, name)): Path<(String, String)>,
    Query(q): Query<WaitQuery>,
    headers: HeaderMap,
) -> Response {
    let (aid, _) = match svc.resolve(&headers, &owner, &name).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Ok(_slot) = Arc::clone(&svc.waiters).try_acquire_owned() else {
        return err(StatusCode::SERVICE_UNAVAILABLE, "too many waiters; retry");
    };
    let after = q.after.unwrap_or(0);
    let limit = Duration::from_secs(q.timeout.unwrap_or(25)).min(MAX_WAIT);
    let started = Instant::now();
    loop {
        // Registered before the check, so a pass that commits in between wakes us.
        let notified = svc.versions.notified();
        let version = svc
            .archiver
            .archive_state(&aid)
            .map_or(0, |s| s.head_version);
        if version > after || started.elapsed() >= limit {
            let mut v = status_json(&svc, &aid);
            if let Some(m) = v.as_object_mut() {
                m.insert("changed".to_string(), json!(version > after));
                m.insert(
                    "waited_ms".to_string(),
                    json!(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)),
                );
            }
            return Json(v).into_response();
        }
        let left = limit
            .saturating_sub(started.elapsed())
            .min(Duration::from_secs(5));
        tokio::select! {
            () = notified => {}
            () = tokio::time::sleep(left) => {}
        }
    }
}
