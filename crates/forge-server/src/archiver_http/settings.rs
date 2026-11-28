//! Repository settings (web UI Settings tab).
//!
//! - The forge's own settings (name, description, visibility, default branch)
//!   are changed in Gitea's own pages.
//! - Archiving itself has no setting: every push is archived, with every branch,
//!   tag and retained commit. The settings answer shows what this repository
//!   stored on Autonomi and what a restore downloads (measured); its admins
//!   choose the archive's granularity.
//!
//! Every change needs Gitea to confirm that the user administers the
//! repository, from the permissions it reports for the user's own token (the
//! OAuth sign-in). Refusals are 403 (401 means "unknown session" to the page).

use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use forge_archiver::forge_api::{ForgeError, Permission};
use forge_archiver::policy::{ArchivePolicy, MAX_SEGMENTS, MIN_SEGMENTS};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{err, Shared};

/// `GET /api/repos/{owner}/{repo}/settings` (signed in): the repository as the
/// forge has it, who pays for archiving it, and its current refs (every one is
/// archived). One lookup with the caller's token binds the name to a repository
/// id, the refs are read with the caller's own token, and the id is checked again
/// afterwards, so a rename or a reused name can never show another repository.
pub(super) async fn get_settings(
    State(svc): State<Shared>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some((_, session)) = svc.session(&headers) else {
        return err(StatusCode::UNAUTHORIZED, "sign in first");
    };
    let viewer = session.login.clone();
    let token = session.forge_token;
    let lookup = |v: &Value| -> Option<(u64, String)> {
        let readable = v
            .pointer("/permissions/pull")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let id = v.get("id").and_then(Value::as_u64)?;
        let full = v.get("full_name").and_then(Value::as_str)?.to_string();
        readable.then_some((id, full))
    };
    let repo = match svc
        .forge
        .repo_json_for_caller(Some(&token), &owner, &name)
        .await
    {
        Ok(v) => v,
        Err(ForgeError::NotFound) => return err(StatusCode::NOT_FOUND, "not found"),
        Err(e) => return err(StatusCode::BAD_GATEWAY, &e.to_string()),
    };
    let Some((repo_id, full_name)) = lookup(&repo) else {
        return err(StatusCode::NOT_FOUND, "not found");
    };
    let aid = svc.archiver.archive_id_for(repo_id);
    // A Git read in the blocking pool: bounded like the archive's other reads
    // (a flood answers 503 and never starves pushes' admission). The read runs
    // in a task that holds the slot until it really ends, even if the caller
    // hangs up.
    let Ok(read_slot) = Arc::clone(&svc.agent_reads).try_acquire_owned() else {
        return err(StatusCode::SERVICE_UNAVAILABLE, "reads busy; retry");
    };
    let (refs, retained, refs_error) = match svc.forge.caller_git_source(&token, &full_name) {
        Ok(source) => {
            let archiver = svc.archiver.clone();
            let read = tokio::spawn(async move {
                let advertised = archiver.advertise(&aid, source).await;
                drop(read_slot);
                advertised
            });
            match read.await {
                Ok(Ok(a)) => (a.refs, Some(a.retained.len()), None),
                Ok(Err(e)) => (Vec::new(), None, Some(e.to_string())),
                Err(e) => (Vec::new(), None, Some(e.to_string())),
            }
        }
        Err(e) => (Vec::new(), None, Some(e.to_string())),
    };
    // The name must still denote the same repository after the refs were read.
    match svc
        .forge
        .repo_json_for_caller(Some(&token), &owner, &name)
        .await
    {
        Ok(v) if lookup(&v).is_some_and(|(id, _)| id == repo_id) => {}
        _ => {
            return err(
                StatusCode::CONFLICT,
                "the repository changed while its settings were read; reload",
            )
        }
    }
    let head_version = svc
        .archiver
        .archive_state(&aid)
        .map(|s| s.head_version)
        .unwrap_or_default();
    // Measured, for the trade-off panel: what a restore downloads now (the head
    // version's segment list) and what this archive stored so far.
    let (restore_segments, restore_bytes) = match svc.archiver.head(&aid).await {
        Ok(Some(h)) => (
            json!(h.manifest.segments.len()),
            json!(h.manifest.segments.iter().map(|s| s.size).sum::<u64>()),
        ),
        Ok(None) => (json!(0), json!(0)),
        Err(_) => (Value::Null, Value::Null),
    };
    let counters = svc.archiver.counters(&aid).unwrap_or_default();
    let owner = full_name.split('/').next().unwrap_or_default().to_string();
    // The payment state shown belongs to the forge account now holding the
    // owner's name (a name that changed hands shows a fresh account), and the
    // owner-only figures go to the owner only: the viewer's own name checked
    // the same way, and the session still accepted by the forge.
    if svc.archiver.ensure_account(&owner).await.is_err() {
        return err(
            StatusCode::BAD_GATEWAY,
            "the forge could not confirm the repository owner's account",
        );
    }
    let session_live =
        matches!(svc.forge.whoami(&token).await, Ok(l) if l.eq_ignore_ascii_case(&viewer));
    let viewer_is_owner = viewer.eq_ignore_ascii_case(&owner)
        && svc.archiver.ensure_account(&viewer).await.is_ok()
        && session_live;
    // An organization's figures go to the admins of its repository (nobody
    // signs in as the organization): its owners, and those it made admins.
    let org_admin = !viewer.is_empty()
        && !viewer_is_owner
        && session_live
        && repo
            .pointer("/permissions/admin")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        && matches!(svc.forge.is_organization(&owner).await, Ok(true));
    // Who pays and what this repository cost are shown to its readers; the
    // owner's budget only to the owner.
    let payment = svc.archiver.repo_payment(&aid, &owner).ok().map(|p| {
        let own = (viewer_is_owner && viewer.eq_ignore_ascii_case(&p.owner))
            || (org_admin && owner.eq_ignore_ascii_case(&p.owner));
        json!({
            "owner": p.owner, "paid_by": p.paid_by,
            "budget_atto": if own { json!(p.budget_atto.to_string()) } else { Value::Null },
            "remaining_atto": if own { json!(p.remaining_atto.to_string()) } else { Value::Null },
            "repo_uploads": p.repo.writes, "repo_bytes": p.repo.bytes,
            "repo_storage_atto": p.repo.storage_atto.to_string(), "repo_gas_wei": p.repo.gas_wei.to_string(),
            "repo_estimated_atto": p.repo.estimated_atto.to_string(), "repo_estimated_writes": p.repo.estimated_writes,
        })
    });
    let pick = |k: &str| repo.get(k).cloned().unwrap_or(Value::Null);
    Json(json!({
        "repository": {
            "id": repo_id, "full_name": full_name, "name": pick("name"),
            "description": pick("description"), "default_branch": pick("default_branch"),
            "private": pick("private"),
        },
        // Every ref is archived, at every push.
        "refs": refs.iter().map(|r| json!({
            "name": r.name, "oid": r.oid.as_str(), "archived": true,
        })).collect::<Vec<_>>(),
        "refs_error": refs_error,
        "payment": payment,
        "measured": {
            "restore_segments": restore_segments, "restore_bytes": restore_bytes,
            "stored_segments": counters.stored_segments, "stored_bytes": counters.stored_bytes,
            "checkpoints": counters.checkpoints,
        },
        // Commits the forge keeps after force-pushes and deletions (archived too).
        "retained": retained,
        "head_version": head_version,
    }))
    .into_response()
}

/// `POST .../settings/unlock`: does Gitea say this user administers the
/// repository? (`{"admin": bool}`.) Only a sign-in to the archive's pages
/// asks: a forge token (an agent's) reads settings and changes none.
pub(super) async fn unlock(
    State(svc): State<Shared>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some((_, session)) = svc.session(&headers) else {
        return err(StatusCode::UNAUTHORIZED, "sign in first");
    };
    // A forge token (an agent's) has no sign-in to these pages.
    if session.login.is_empty() {
        return err(
            StatusCode::FORBIDDEN,
            "settings unlock only from a sign-in to the archive's pages through the forge",
        );
    }
    match svc
        .forge
        .repo_for_caller(Some(&session.forge_token), &owner, &name)
        .await
    {
        Ok(r) => Json(json!({ "admin": r.permission == Permission::Admin })).into_response(),
        Err(ForgeError::NotFound) => err(StatusCode::NOT_FOUND, "no such repository"),
        Err(e) => err(StatusCode::BAD_GATEWAY, &e.to_string()),
    }
}

/// What a granularity must be, in words.
fn granularity_range() -> String {
    format!(
        "max_segments must be a whole number from {MIN_SEGMENTS} to {MAX_SEGMENTS}: the most segments one archived version lists before a checkpoint is written"
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Granularity {
    max_segments: u32,
}

fn granularity_json(policy: &ArchivePolicy, listed: usize, head_version: u64) -> Value {
    json!({
        "max_segments": policy.max_segments,
        "min": MIN_SEGMENTS,
        "max": MAX_SEGMENTS,
        "default": ArchivePolicy::default().max_segments,
        "segments_listed": listed,
        "head_version": head_version,
        "applies": "from the next archived version; versions already stored are never rewritten, and the complete history is always kept",
    })
}

/// `GET /api/repos/{owner}/{repo}/archive-settings` (readers): the archive's
/// granularity, the most segments a version may list before the archiver
/// writes a checkpoint (one bundle of the whole history): 1 = every version is
/// a checkpoint (fewest downloads to restore, most storage), 256 = the most
/// incremental segments (least storage per push). Never a history selection.
pub(super) async fn get_granularity(
    State(svc): State<Shared>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let (aid, _) = match svc.resolve(&headers, &owner, &name).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    let policy = match svc.archiver.policy(&aid) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let head = svc
        .archiver
        .archive_state(&aid)
        .map(|s| s.head_version)
        .unwrap_or_default();
    let listed = match svc.archiver.head(&aid).await {
        Ok(Some(o)) => o.manifest.segments.len(),
        _ => 0,
    };
    Json(granularity_json(&policy, listed, head)).into_response()
}

/// `POST /api/repos/{owner}/{repo}/archive-settings {max_segments}` (the
/// repository's admins): store a new granularity (1..=256). It applies from
/// the next archived version: a version that would list more segments is
/// written as a checkpoint (or preceded by a compaction); nothing stored is
/// rewritten and no history is ever left out.
pub(super) async fn set_granularity(
    State(svc): State<Shared>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
    body: Result<Json<Granularity>, JsonRejection>,
) -> Response {
    // A body that is not {"max_segments": <whole number>} gets the same
    // answer, in words, as one out of range.
    let Ok(Json(body)) = body else {
        return err(StatusCode::BAD_REQUEST, &granularity_range());
    };
    let Some((_, session)) = svc.session(&headers) else {
        return err(StatusCode::UNAUTHORIZED, "sign in first");
    };
    // A change is a paid write: only a sign-in to these pages makes it (the
    // forge's permission, asked with that session's token, decides). A forge
    // token (an agent's) reads settings; its scope may be read-only, and the
    // forge reports the user's role whatever the token's scope.
    let admin = if session.login.is_empty() {
        Err(err(
            StatusCode::FORBIDDEN,
            "archive settings change only from a sign-in to the archive's pages; a forge token reads them",
        ))
    } else {
        match svc
            .forge
            .repo_for_caller(Some(&session.forge_token), &owner, &name)
            .await
        {
            Ok(r) if r.permission == Permission::Admin => Ok(r.info.id),
            Ok(_) => Err(err(
                StatusCode::FORBIDDEN,
                "only the repository's admins change its archive settings",
            )),
            Err(ForgeError::NotFound) => Err(err(StatusCode::NOT_FOUND, "no such repository")),
            Err(e) => Err(err(StatusCode::BAD_GATEWAY, &e.to_string())),
        }
    };
    let repo_id = match admin {
        Ok(id) => id,
        Err(r) => return r,
    };
    let policy = ArchivePolicy {
        max_segments: body.max_segments,
    };
    if policy.validate().is_err() {
        return err(StatusCode::BAD_REQUEST, &granularity_range());
    }
    let aid = match svc.archiver.set_policy(repo_id, &policy) {
        Ok(a) => a,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    tracing::info!(
        "archive {aid}: granularity set to {} by {}",
        policy.max_segments,
        session.login
    );
    let head = svc
        .archiver
        .archive_state(&aid)
        .map(|s| s.head_version)
        .unwrap_or_default();
    let listed = match svc.archiver.head(&aid).await {
        Ok(Some(o)) => o.manifest.segments.len(),
        _ => 0,
    };
    Json(granularity_json(&policy, listed, head)).into_response()
}
