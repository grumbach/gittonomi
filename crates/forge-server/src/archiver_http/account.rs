//! Paying for archiving: push admission for the forge, the account
//! page's data and operations, and the admin budget.
//!
//! - `POST /hooks/admission` (signed by the forge's `pre-receive` hook):
//!   may the forge accept this push? Every push is archived, so a push the
//!   archive could not store or its owner could not pay for is refused here.
//! - `GET /api/account` (signed in): the sponsored budget, spending per
//!   repository, the newest payments. Amounts are decimal strings (atto,
//!   wei): they exceed JavaScript's exact integers. The archiver's own wallet
//!   pays for every write; it never holds or pays with anyone else's key.
//! - `POST /api/account/limits {max_push_atto, max_push_gas_wei}` (signed
//!   in): the account's upload limits, the most one of its pushes may be
//!   estimated to cost (`null` resets one to the default).
//! - `POST /api/admin/budget {login, budget_atto}`: set or reset an account's
//!   sponsored budget, with the operator token (`x-operator-token`).
//! - `GET /api/admin/budget?login=L` (the operator token): an account's
//!   budget and what is left of it, a user's or an organization's (nobody
//!   signs in as an organization to see its own).

use axum::body::Bytes;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use forge_archiver::payments::{PaymentRow, PushNeeds, NO_BUDGET_LIMIT};
use forge_archiver::{AccountView, AdmissionAsk, Totals};
use forge_core::digest::Digest;
use serde::Deserialize;
use serde_json::{json, Value};
use subtle::ConstantTimeEq;

use super::{check_hook, err, Shared};
use forge_archiver::forge_api::{ForgeApi, ForgeError, Permission};

fn totals_json(t: &Totals) -> Value {
    json!({
        "writes": t.writes, "bytes": t.bytes,
        "storage_atto": t.storage_atto.to_string(), "gas_wei": t.gas_wei.to_string(),
        "estimated_atto": t.estimated_atto.to_string(), "estimated_writes": t.estimated_writes,
    })
}

/// A repository's current name, if the caller may read it now; payments
/// outlive access (a transfer, a lost collaboration), and the current name of
/// a repository one can no longer read is not one's business.
type Readable = std::collections::HashMap<String, Option<String>>;

fn payment_json(p: &PaymentRow, readable: &Readable) -> Value {
    let name = readable.get(&p.archive_id).cloned().flatten();
    json!({
        "at": p.at, "archive_id": p.archive_id, "full_name": name, "version": p.version,
        "what": p.what, "bytes": p.bytes,
        "storage_atto": p.storage_atto.to_string(), "gas_wei": p.gas_wei.to_string(),
        "paid_by": p.paid_by, "wallet": p.wallet, "status": p.status, "measured": p.measured,
    })
}

/// For every archive the account view names, its current name if the caller
/// may read the repository now (asked with the caller's token), else `None`.
async fn readable_names(svc: &Shared, token: &str, v: &AccountView) -> Readable {
    let mut out = Readable::new();
    let ids = v
        .per_archive
        .iter()
        .map(|(aid, _, _)| aid.clone())
        .chain(v.payments.iter().map(|p| p.archive_id.clone()));
    for aid in ids {
        if out.contains_key(&aid) {
            continue;
        }
        let name = Digest::parse(&aid)
            .ok()
            .and_then(|d| svc.archiver.archive_state(&d).ok())
            .and_then(|st| st.full_name);
        let shown = match name.as_deref().and_then(|n| n.split_once('/')) {
            Some((o, n)) => match svc.forge.repo_for_caller(Some(token), o, n).await {
                Ok(r) if r.permission >= Permission::Read => name.clone(),
                _ => None,
            },
            None => None,
        };
        out.insert(aid, shown);
    }
    out
}

/// The account page's JSON.
pub(super) fn account_json(v: &AccountView, readable: &Readable) -> Value {
    json!({
        "login": v.login,
        "paid_by": "sponsor",
        "budget_atto": v.budget_atto.to_string(),
        "budget_is_default": v.budget_is_default,
        "budget_unlimited": v.budget_atto >= NO_BUDGET_LIMIT / 2,
        "remaining_atto": v.budget_atto.saturating_sub(v.sponsored.storage_atto).to_string(),
        "limits": {
            "max_push_atto": v.push_limits.max_atto.to_string(),
            "max_push_gas_wei": v.push_limits.max_gas_wei.to_string(),
            "atto_is_default": v.push_limits_default.0,
            "gas_is_default": v.push_limits_default.1,
            "default_atto": v.default_push_limits.max_atto.to_string(),
            "default_gas_wei": v.default_push_limits.max_gas_wei.to_string(),
        },
        "sponsored": totals_json(&v.sponsored),
        "repos": v.per_archive.iter().map(|(aid, _, t)| {
            let mut j = totals_json(t);
            if let Some(o) = j.as_object_mut() {
                o.insert("archive_id".to_string(), json!(aid));
                o.insert("full_name".to_string(), json!(readable.get(aid).cloned().flatten()));
            }
            j
        }).collect::<Vec<_>>(),
        "repos_total": v.archives_total,
        "payments": v.payments.iter().map(|p| payment_json(p, readable)).collect::<Vec<_>>(),
    })
}

/// The hashes of a push's update lines the hooks send (`push_lines`: up to
/// 10,001 SHA-256 hex strings).
fn push_lines(v: &Value) -> std::collections::HashSet<String> {
    v.get("push_lines")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .take(10_001)
                .filter_map(Value::as_str)
                .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// `POST /hooks/admission`: the forge's `pre-receive` hook asks before Gitea
/// accepts a ref update (a push, a new branch, an edit). Body (signed with
/// the hook secret): `{repository: {id}, pusher, push_key?, needs:
/// {new_bytes, max_object, max_commit, objects, refs_after, refs_before,
/// ref_updates, commits, boundary, new_ref_bytes, tags, parents, walk_bytes}}`, every
/// measure required. The repository's name and visibility are read from the
/// forge by id (never taken from the request). `push_key` (the
/// `pre-receive` hook's key of the push) lets `post-receive` settle the
/// admission with the same key.
pub(super) async fn admission(
    State(svc): State<Shared>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(r) = check_hook(&svc, "/hooks/admission", &headers, &body) {
        return r;
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return err(StatusCode::BAD_REQUEST, "bad json");
    };
    let id = v.pointer("/repository/id").and_then(Value::as_u64);
    let pusher = v.get("pusher").and_then(Value::as_str);
    let (Some(id), Some(pusher)) = (id, pusher) else {
        return err(StatusCode::BAD_REQUEST, "repository id and pusher required");
    };
    let push_key = v
        .get("push_key")
        .and_then(Value::as_str)
        .filter(|k| k.len() == 64 && k.bytes().all(|b| b.is_ascii_hexdigit()));
    let info = match svc.forge.repo_by_id(id).await {
        Ok(info) => info,
        Err(ForgeError::NotFound) => {
            return Json(json!({ "ok": false, "reason": "the repository is gone" })).into_response()
        }
        Err(e) => {
            return Json(json!({ "ok": false, "reason": format!("the forge could not be asked about the repository ({e})") }))
                .into_response()
        }
    };
    let (full, private) = (info.full_name.as_str(), info.private);
    // A change made while the repository is private: no snapshot taken
    // across it becomes a public zip, and automatic zips stop. Unrecorded,
    // the push is refused (a public zip could otherwise hold it).
    if private {
        if let Err(e) = svc
            .archiver
            .note_private(&svc.archiver.archive_id_for(info.id))
        {
            return Json(json!({ "ok": false, "reason": format!("the archive could not record the push ({e})") }))
                .into_response();
        }
    }
    let owner = full.split('/').next().unwrap_or_default();
    let field = |name: &str| v.pointer(&format!("/needs/{name}")).and_then(Value::as_u64);
    let measures = [
        "new_bytes",
        "max_object",
        "max_commit",
        "objects",
        "refs_after",
        "refs_before",
        "ref_updates",
        "commits",
        "boundary",
        "new_ref_bytes",
        "tags",
        "parents",
        "walk_bytes",
    ]
    .map(field);
    let [Some(new_bytes), Some(max_object), Some(max_commit), Some(objects), Some(refs_after), Some(refs_before), Some(ref_updates), Some(commits), Some(boundary), Some(new_ref_bytes), Some(tags), Some(parents), Some(walk_bytes)] =
        measures
    else {
        return err(StatusCode::BAD_REQUEST, "needs: every measure required");
    };
    let needs = PushNeeds {
        new_bytes,
        max_object,
        max_commit,
        objects,
        refs_after,
        refs_before,
        ref_updates,
        commits,
        boundary,
        new_ref_bytes,
        tags,
        parents,
        walk_bytes,
    };
    let decision = svc
        .archiver
        .admit(AdmissionAsk {
            repo_id: id,
            full_name: full,
            owner,
            pusher,
            private,
            needs,
        })
        .await;
    if decision.wake {
        svc.wake.notify_one();
    }
    if !decision.ok {
        tracing::info!("push to {full} refused: {}", decision.reason);
    }
    if let (true, Some(key), Some(aid)) = (decision.ok, push_key, decision.admission_id) {
        svc.remember_push_admission(id, key, aid, push_lines(&v));
    }
    Json(decision).into_response()
}

/// `POST /hooks/settled` (signed by the forge's `post-receive` hook):
/// `{repository: {id}, admissions: [id...]}`: the changes admitted under
/// these ids are published (or abandoned). Each reservation is released once
/// an observation made after this is archived; this also starts that
/// observation, so a change whose earlier hook call was lost is archived too.
pub(super) async fn settled(
    State(svc): State<Shared>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(r) = check_hook(&svc, "/hooks/settled", &headers, &body) {
        return r;
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return err(StatusCode::BAD_REQUEST, "bad json");
    };
    let Some(id) = v.pointer("/repository/id").and_then(Value::as_u64) else {
        return err(StatusCode::BAD_REQUEST, "repository id required");
    };
    let mut ids: Vec<i64> = v
        .get("admissions")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let key = v
        .get("push_key")
        .and_then(Value::as_str)
        .map(str::to_string);
    let lines = push_lines(&v);
    let keyed = key
        .as_deref()
        .map(|k| svc.take_push_admissions(id, k, &lines))
        .unwrap_or_default();
    let restore = |keyed: Vec<i64>| {
        if let Some(k) = key.as_deref() {
            svc.restore_push_admissions(id, k, keyed, lines.clone());
        }
    };
    // A settled push is also the signal to archive it (the `post-receive`
    // hook sends nothing else).
    if let Err(e) = svc.archiver.notify_push(id) {
        restore(keyed);
        return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    ids.extend(keyed.iter().copied());
    match svc.archiver.settle(id, &ids) {
        Ok(n) => {
            svc.wake.notify_one();
            Json(json!({ "settled": n })).into_response()
        }
        Err(e) => {
            restore(keyed);
            err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string())
        }
    }
}

/// The signed-in user, re-checked with the forge on every account call: the
/// session's token must still be accepted and still name the same user (a
/// revoked grant or a deleted user stops here), and the archive account must
/// belong to the forge account now holding that name.
async fn current_user(svc: &Shared, headers: &HeaderMap) -> Result<super::Session, Response> {
    let Some((_, session)) = svc.session(headers) else {
        return Err(err(StatusCode::UNAUTHORIZED, "sign in first"));
    };
    if session.login.is_empty() {
        return Err(err(
            StatusCode::FORBIDDEN,
            "sign in to the archive to see your account",
        ));
    }
    match svc.forge.whoami(&session.forge_token).await {
        Ok(l) if l.eq_ignore_ascii_case(&session.login) => {}
        Ok(_) | Err(ForgeError::Unauthorized) => {
            return Err(err(
                StatusCode::UNAUTHORIZED,
                "the forge no longer accepts this sign-in; sign in again",
            ))
        }
        Err(e) => {
            return Err(err(
                StatusCode::BAD_GATEWAY,
                &format!("the forge could not be asked ({e})"),
            ))
        }
    }
    if let Err(e) = svc.archiver.ensure_account(&session.login).await {
        return Err(err(
            StatusCode::BAD_GATEWAY,
            &format!("the account could not be checked with the forge ({e})"),
        ));
    }
    Ok(session)
}

/// `GET /api/account`.
pub(super) async fn get_account(State(svc): State<Shared>, headers: HeaderMap) -> Response {
    let session = match current_user(&svc, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match svc.archiver.account_view(&session.login, 50).await {
        Ok(v) => {
            let readable = readable_names(&svc, &session.forge_token, &v).await;
            let mut body = account_json(&v, &readable);
            if let Some(fields) = body.as_object_mut() {
                let network = if svc.cfg.mainnet { "mainnet" } else { "devnet" };
                fields.insert("network".to_string(), json!(network));
            }
            Json(body).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Limits {
    /// Decimal atto; `null` resets to the default.
    max_push_atto: Option<String>,
    /// Decimal wei; `null` resets to the default.
    max_push_gas_wei: Option<String>,
}

/// A limit given: a whole number above 0, or `None` (the default).
fn limit_value(v: Option<&str>) -> Result<Option<u128>, ()> {
    match v {
        None => Ok(None),
        Some(t) => match t.parse::<u128>() {
            Ok(n) if n > 0 => Ok(Some(n)),
            _ => Err(()),
        },
    }
}

/// `POST /api/account/limits {max_push_atto, max_push_gas_wei}` (signed in):
/// the account's own upload limits. A push whose estimate is over one is
/// refused, telling its owner where to raise it.
pub(super) async fn set_limits(
    State(svc): State<Shared>,
    headers: HeaderMap,
    body: Result<Json<Limits>, JsonRejection>,
) -> Response {
    let session = match current_user(&svc, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(Json(body)) = body else {
        return err(
            StatusCode::BAD_REQUEST,
            "give {max_push_atto, max_push_gas_wei}: whole numbers of atto and wei above 0, or null for the defaults",
        );
    };
    let (Ok(atto), Ok(gas)) = (
        limit_value(body.max_push_atto.as_deref()),
        limit_value(body.max_push_gas_wei.as_deref()),
    ) else {
        return err(
            StatusCode::BAD_REQUEST,
            "the upload limits are whole numbers of atto and wei above 0 (or null for the defaults)",
        );
    };
    if let Err(e) = svc.archiver.set_push_limits(&session.login, atto, gas) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    tracing::info!("{}: upload limits set", session.login);
    match svc.archiver.push_limits(&session.login) {
        Ok((l, (atto_default, gas_default))) => Json(json!({
            "max_push_atto": l.max_atto.to_string(),
            "max_push_gas_wei": l.max_gas_wei.to_string(),
            "atto_is_default": atto_default,
            "gas_is_default": gas_default,
        }))
        .into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Budget {
    login: String,
    /// Decimal atto; `null` resets to the archiver's default.
    budget_atto: Option<String>,
}

/// Whether `headers` carry the operator token (`x-operator-token`); the
/// refusal otherwise.
fn operator_token_given(want: &str, headers: &HeaderMap) -> Result<(), Response> {
    let given = headers
        .get("x-operator-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !bool::from(given.as_bytes().ct_eq(want.as_bytes())) || given.is_empty() {
        return Err(err(
            StatusCode::UNAUTHORIZED,
            "the operator token (x-operator-token) is required",
        ));
    }
    Ok(())
}

/// `POST /api/admin/archive-now` with the operator token: every archive's
/// next version takes the changes waiting for a batch (pull-request heads),
/// and every archive is looked at now. The restore proof calls it before it
/// waits for the archives to match Gitea.
pub(super) async fn archive_now(State(svc): State<Shared>, headers: HeaderMap) -> Response {
    let Some(want) = svc.cfg.operator_token.as_deref() else {
        return err(
            StatusCode::FORBIDDEN,
            "this needs the operator token: start the archiver with --operator-token-file",
        );
    };
    if let Err(refused) = operator_token_given(want, &headers) {
        return refused;
    }
    svc.archiver.flush_batched();
    let ids = match svc.archiver.archive_ids() {
        Ok(ids) => ids,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let mut bumped = 0usize;
    for aid in &ids {
        if let Ok(st) = svc.archiver.archive_state(aid) {
            if svc.archiver.notify_push(st.forge_repo_id).is_ok() {
                bumped = bumped.saturating_add(1);
            }
        }
    }
    svc.wake.notify_one();
    Json(json!({ "ok": true, "archives": bumped })).into_response()
}

/// `POST /api/admin/budget {login, budget_atto}` with the operator token.
pub(super) async fn set_budget(
    State(svc): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Budget>,
) -> Response {
    // Only the operator token sets budgets: no forge account, an admin's
    // included, can.
    let Some(want) = svc.cfg.operator_token.as_deref() else {
        return err(
            StatusCode::FORBIDDEN,
            "budgets are set with the operator token: start the archiver with --operator-token-file",
        );
    };
    if let Err(refused) = operator_token_given(want, &headers) {
        return refused;
    }
    apply_budget(&svc, body)
}

/// `GET /api/admin/budget?login=L`.
#[derive(Deserialize)]
pub(super) struct BudgetQuery {
    login: String,
}

/// `GET /api/admin/budget?login=L` with the operator token: `login`'s
/// sponsored budget, what it spent and what is left.
pub(super) async fn get_budget(
    State(svc): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<BudgetQuery>,
) -> Response {
    let Some(want) = svc.cfg.operator_token.as_deref() else {
        return err(
            StatusCode::FORBIDDEN,
            "budgets are read with the operator token: start the archiver with --operator-token-file",
        );
    };
    if let Err(refused) = operator_token_given(want, &headers) {
        return refused;
    }
    match svc.archiver.account_view(&q.login, 0).await {
        Ok(v) => Json(json!({
            "login": q.login,
            "budget_atto": v.budget_atto.to_string(),
            "budget_is_default": v.budget_is_default,
            "spent_atto": v.sponsored.storage_atto.to_string(),
            "remaining_atto": v.budget_atto.saturating_sub(v.sponsored.storage_atto).to_string(),
        }))
        .into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

fn apply_budget(svc: &Shared, body: Budget) -> Response {
    let budget = match body.budget_atto.as_deref().map(str::parse::<u128>) {
        None => None,
        Some(Ok(b)) => Some(b),
        Some(Err(_)) => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "budget_atto: a whole number of atto",
            )
        }
    };
    match svc.archiver.set_budget(&body.login, budget) {
        Ok(()) => {
            Json(json!({ "login": body.login, "budget_atto": budget.map(|b| b.to_string()) }))
                .into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}
