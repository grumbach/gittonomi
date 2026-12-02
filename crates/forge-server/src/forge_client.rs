//! `ForgeApi` over HTTP for Gitea (28.4.0, pinned in `scripts/gitea.lock`).
//! The repository is always resolved by stable id through the configured
//! origin; URLs in a request's payload are never used.

use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use forge_archive::mirror::{safe_name_part, RemoteSource};
use forge_archiver::forge_api::{
    valid_uuid, ForgeApi, ForgeError, Permission, PublicHead, ReleaseAsset, RepoInfo,
};
use serde_json::{json, Value};

/// Page size for repository discovery (Gitea's maximum `limit`).
const SEARCH_PAGE: usize = 50;
/// Pages of the forge's repository search one list reads (10,000
/// repositories): a list that reaches it says it may be incomplete.
const SEARCH_MAX_PAGES: u32 = 200;

/// Page size of the release listing.
const RELEASE_PAGE: usize = 50;
/// Pages of releases one listing reads (2,500 releases).
const RELEASE_MAX_PAGES: u32 = 50;

/// The forge API path of `owner/name`, or `None` for a name no account or
/// repository can have ([`safe_name_part`]). Names come from request paths,
/// already decoded: a `/` (from `%2F`) or `..` in one would make the request
/// reach another endpoint, whose answer would be taken for the repository's.
fn repo_api_path(owner: &str, name: &str) -> Option<String> {
    (safe_name_part(owner) && safe_name_part(name)).then(|| format!("/api/v1/repos/{owner}/{name}"))
}

/// HTTP forge client.
#[derive(Clone)]
pub struct HttpForge {
    origin: String,
    /// The archive UI's origin: the commit statuses link to each
    /// repository's page there (empty: no link).
    archive_origin: String,
    instance: String,
    service_user: String,
    service_token: String,
    http: reqwest::Client,
}

impl std::fmt::Debug for HttpForge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpForge")
            .field("origin", &self.origin)
            .field("instance", &self.instance)
            .field("service_user", &self.service_user)
            .finish_non_exhaustive()
    }
}

fn unavailable(e: impl std::fmt::Display) -> ForgeError {
    ForgeError::Unavailable(e.to_string())
}

/// Caller-visible repository view: info + the caller's permission.
#[derive(Debug, Clone)]
pub struct CallerRepo {
    /// Repository info.
    pub info: RepoInfo,
    /// Caller permission.
    pub permission: Permission,
}

fn parse_repo(v: &Value) -> Result<RepoInfo, ForgeError> {
    let id = v
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| ForgeError::Other("repository without id".to_string()))?;
    Ok(RepoInfo {
        id,
        full_name: v
            .get("full_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        // Readable by anyone only if the repository is public and not
        // internal, and its owner is public: Gitea hides a public repository
        // of a private or limited organization or user from anonymous readers.
        private: v.get("private").and_then(Value::as_bool).unwrap_or(true)
            || v.get("internal").and_then(Value::as_bool).unwrap_or(false)
            || v.pointer("/owner/visibility")
                .and_then(Value::as_str)
                .is_some_and(|s| s != "public"),
        default_branch: v
            .get("default_branch")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("main")
            .to_string(),
    })
}

fn parse_permission(v: &Value) -> Permission {
    let flag = |k: &str| {
        v.pointer(&format!("/permissions/{k}"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    if flag("admin") {
        Permission::Admin
    } else if flag("push") {
        Permission::Write
    } else if flag("pull") {
        Permission::Read
    } else {
        Permission::None
    }
}

impl HttpForge {
    /// The forge origin this client talks to.
    #[must_use]
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// Client for `origin` (e.g. `http://127.0.0.1:3000`).
    ///
    /// # Errors
    /// HTTP client construction failure.
    pub fn new(
        origin: &str,
        instance: &str,
        service_user: &str,
        service_token: &str,
    ) -> Result<Self, String> {
        // Never through a proxy the environment names: the service token,
        // users' tokens and the OAuth secrets go to the forge only.
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            origin: origin.trim_end_matches('/').to_string(),
            archive_origin: String::new(),
            instance: instance.to_string(),
            service_user: service_user.to_string(),
            service_token: service_token.to_string(),
            http,
        })
    }

    /// The archive UI at `origin`: the commit statuses this client posts
    /// link to each repository's page there (Gitea's *Details*).
    #[must_use]
    pub fn with_archive_origin(mut self, origin: &str) -> Self {
        self.archive_origin = origin.trim_end_matches('/').to_string();
        self
    }

    /// The page of `full_name` in the archive UI, or "" without one.
    fn archive_page(&self, full_name: &str) -> String {
        if self.archive_origin.is_empty() {
            String::new()
        } else {
            format!("{}/#/{full_name}", self.archive_origin)
        }
    }

    /// The forge's OAuth2 token endpoint (`POST /login/oauth/access_token`,
    /// form-encoded `body`), on the configured origin, no redirects.
    ///
    /// # Errors
    /// A refusal or forge errors.
    pub async fn oauth_token(&self, body: &str) -> Result<Value, ForgeError> {
        let r = self
            .http
            .post(format!("{}/login/oauth/access_token", self.origin))
            .header("content-type", "application/x-www-form-urlencoded")
            .header("accept", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(unavailable)?;
        let status = r.status();
        let v: Value = r.json().await.map_err(unavailable)?;
        if status.is_success() && v.get("access_token").is_some() {
            Ok(v)
        } else {
            Err(ForgeError::Other(format!(
                "token endpoint answered {status}: {}",
                v.get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("no reason")
            )))
        }
    }

    /// Login name behind a token (`GET /api/v1/user`).
    ///
    /// # Errors
    /// Unauthorized or forge errors.
    pub async fn whoami(&self, token: &str) -> Result<String, ForgeError> {
        let r = self
            .http
            .get(format!("{}/api/v1/user", self.origin))
            .header("authorization", format!("token {token}"))
            .send()
            .await
            .map_err(unavailable)?;
        if r.status().as_u16() == 401 {
            return Err(ForgeError::Unauthorized);
        }
        let v: Value = r.json().await.map_err(unavailable)?;
        v.get("login")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or(ForgeError::Unauthorized)
    }

    /// Whether `login` names an organization (service credentials):
    /// `GET /api/v1/orgs/{login}` answers 200 for one, 404 for a user.
    ///
    /// # Errors
    /// The forge unreachable or answering otherwise.
    pub async fn is_organization(&self, login: &str) -> Result<bool, ForgeError> {
        if !safe_name_part(login) {
            return Ok(false);
        }
        let r = self
            .http
            .get(format!("{}/api/v1/orgs/{login}", self.origin))
            .header("authorization", self.service_auth())
            .send()
            .await
            .map_err(unavailable)?;
        match r.status().as_u16() {
            200 => Ok(true),
            404 => Ok(false),
            code => Err(ForgeError::Other(format!(
                "organization lookup returned {code}"
            ))),
        }
    }

    /// `GET /api/v1/repos/{o}/{r}` with the caller's token (or anonymously).
    ///
    /// # Errors
    /// [`ForgeError::NotFound`] when the caller cannot see it.
    pub async fn repo_for_caller(
        &self,
        caller_token: Option<&str>,
        owner: &str,
        name: &str,
    ) -> Result<CallerRepo, ForgeError> {
        let path = repo_api_path(owner, name).ok_or(ForgeError::NotFound)?;
        let mut req = self.http.get(format!("{}{path}", self.origin));
        if let Some(t) = caller_token {
            req = req.header("authorization", format!("token {t}"));
        }
        let r = req.send().await.map_err(unavailable)?;
        match r.status().as_u16() {
            200 => {}
            404 => return Err(ForgeError::NotFound),
            401 => return Err(ForgeError::Unauthorized),
            other => return Err(ForgeError::Other(format!("repo lookup returned {other}"))),
        }
        let v: Value = r.json().await.map_err(unavailable)?;
        Ok(CallerRepo {
            info: parse_repo(&v)?,
            permission: parse_permission(&v),
        })
    }

    /// The repository as the caller sees it (raw Gitea JSON).
    ///
    /// # Errors
    /// Not found, unauthorized or forge errors.
    pub async fn repo_json_for_caller(
        &self,
        caller_token: Option<&str>,
        owner: &str,
        name: &str,
    ) -> Result<Value, ForgeError> {
        let path = repo_api_path(owner, name).ok_or(ForgeError::NotFound)?;
        let mut req = self.http.get(format!("{}{path}", self.origin));
        if let Some(t) = caller_token {
            req = req.header("authorization", format!("token {t}"));
        }
        let r = req.send().await.map_err(unavailable)?;
        match r.status().as_u16() {
            200 => r.json().await.map_err(unavailable),
            404 => Err(ForgeError::NotFound),
            401 => Err(ForgeError::Unauthorized),
            other => Err(ForgeError::Other(format!("repo lookup returned {other}"))),
        }
    }

    /// Git smart HTTP source for `full_name` with the *caller's* token (so the
    /// caller's own read permission applies, never the service account's).
    ///
    /// # Errors
    /// An origin or name the source refuses.
    pub fn caller_git_source(
        &self,
        caller_token: &str,
        full_name: &str,
    ) -> Result<RemoteSource, ForgeError> {
        RemoteSource::forge(
            &self.origin,
            full_name,
            Some(format!("Authorization: token {caller_token}")),
        )
        .map_err(|e| ForgeError::Other(e.to_string()))
    }

    /// Every repository the caller can read (`GET /api/v1/repos/search` with the
    /// caller's token, or anonymously: public ones), and whether that is all of
    /// them: `false` when the list stopped at `SEARCH_MAX_PAGES` full pages
    /// (more may exist; said, never dropped silently).
    ///
    /// # Errors
    /// Forge errors.
    pub async fn repos_for_caller(
        &self,
        caller_token: Option<&str>,
    ) -> Result<(Vec<RepoInfo>, bool), ForgeError> {
        self.repos_paged(caller_token, SEARCH_MAX_PAGES).await
    }

    async fn repos_paged(
        &self,
        caller_token: Option<&str>,
        max_pages: u32,
    ) -> Result<(Vec<RepoInfo>, bool), ForgeError> {
        let mut out = Vec::new();
        for page in 1..=max_pages {
            let mut req = self.http.get(format!(
                "{}/api/v1/repos/search?limit={SEARCH_PAGE}&page={page}",
                self.origin
            ));
            if let Some(t) = caller_token {
                req = req.header("authorization", format!("token {t}"));
            }
            let r = req.send().await.map_err(unavailable)?;
            if !r.status().is_success() {
                return Err(ForgeError::Other(format!(
                    "repos/search returned {}",
                    r.status()
                )));
            }
            let v: Value = r.json().await.map_err(unavailable)?;
            let data = v
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for item in &data {
                out.push(parse_repo(item)?);
            }
            if data.len() < SEARCH_PAGE {
                return Ok((out, true));
            }
        }
        Ok((out, false))
    }

    fn service_auth(&self) -> String {
        format!("token {}", self.service_token)
    }
}

impl ForgeApi for HttpForge {
    fn instance_id(&self) -> String {
        self.instance.clone()
    }

    async fn repo_by_id(&self, id: u64) -> Result<RepoInfo, ForgeError> {
        let r = self
            .http
            .get(format!("{}/api/v1/repositories/{id}", self.origin))
            .header("authorization", self.service_auth())
            .send()
            .await
            .map_err(unavailable)?;
        match r.status().as_u16() {
            200 => parse_repo(&r.json::<Value>().await.map_err(unavailable)?),
            404 => Err(ForgeError::NotFound),
            401 | 403 => Err(ForgeError::Unauthorized),
            other => Err(ForgeError::Other(format!(
                "repositories/{id} returned {other}"
            ))),
        }
    }

    async fn working_copy_missing(&self, info: &RepoInfo) -> bool {
        let Ok(r) = self
            .http
            .get(format!(
                "{}/api/v1/repos/{}/branches",
                self.origin, info.full_name
            ))
            .header("authorization", self.service_auth())
            .send()
            .await
        else {
            return false;
        };
        r.status().as_u16() == 503
            && r.text()
                .await
                .is_ok_and(|t| t.contains("working copy of this repository is missing"))
    }

    async fn public_head(&self, info: &RepoInfo) -> Result<Option<PublicHead>, ForgeError> {
        // As an anonymous visitor: no credentials at all.
        let anonymous = |path: String| {
            let url = format!("{}/api/v1/repos/{}{path}", self.origin, info.full_name);
            async move {
                let r = self.http.get(url).send().await.map_err(unavailable)?;
                match r.status().as_u16() {
                    200 => Ok(Some(r.json::<Value>().await.map_err(unavailable)?)),
                    401 | 403 | 404 => Ok(None),
                    other => Err(ForgeError::Other(format!(
                        "{}{path} returned {other}",
                        info.full_name
                    ))),
                }
            }
        };
        let default_of = |repo: &Value| {
            repo.get("default_branch")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        // The repository, its default branch's tip, then the repository
        // again: the tip read between two looks that agree (still readable,
        // same default branch) is the default branch's at that time.
        let Some(before) = anonymous(String::new()).await? else {
            return Ok(None);
        };
        let branch = default_of(&before);
        let path: String = branch
            .bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                    char::from(b).to_string()
                }
                other => format!("%{other:02X}"),
            })
            .collect();
        let tip = if branch.is_empty() {
            None
        } else {
            anonymous(format!("/branches/{path}")).await?.and_then(|b| {
                b.pointer("/commit/id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
        };
        let Some(after) = anonymous(String::new()).await? else {
            return Ok(None);
        };
        let now = default_of(&after);
        Ok(Some(PublicHead {
            id: after.get("id").and_then(Value::as_u64).unwrap_or_default(),
            full_name: after
                .get("full_name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            // Changed between the looks: the tip read belongs to neither.
            tip: tip.filter(|_| now == branch),
            branch: now,
        }))
    }

    fn git_source(&self, info: &RepoInfo) -> Result<RemoteSource, ForgeError> {
        let basic = STANDARD.encode(format!("{}:{}", self.service_user, self.service_token));
        RemoteSource::forge(
            &self.origin,
            &info.full_name,
            Some(format!("Authorization: Basic {basic}")),
        )
        .map_err(|e| ForgeError::Other(e.to_string()))
    }

    async fn permission(
        &self,
        caller_token: &str,
        full_name: &str,
    ) -> Result<Permission, ForgeError> {
        let (owner, name) = full_name
            .split_once('/')
            .ok_or_else(|| ForgeError::Other("bad full_name".to_string()))?;
        match self.repo_for_caller(Some(caller_token), owner, name).await {
            Ok(r) => Ok(r.permission),
            Err(ForgeError::NotFound) => Ok(Permission::None),
            Err(e) => Err(e),
        }
    }

    async fn list_repo_ids(&self) -> Result<Vec<u64>, ForgeError> {
        let mut ids = Vec::new();
        for page in 1..=200u32 {
            let r = self
                .http
                .get(format!(
                    "{}/api/v1/repos/search?limit={SEARCH_PAGE}&page={page}",
                    self.origin
                ))
                .header("authorization", self.service_auth())
                .send()
                .await
                .map_err(unavailable)?;
            if !r.status().is_success() {
                return Err(ForgeError::Other(format!(
                    "repos/search returned {}",
                    r.status()
                )));
            }
            let v: Value = r.json().await.map_err(unavailable)?;
            let data = v
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            ids.extend(
                data.iter()
                    .filter_map(|r| r.get("id").and_then(Value::as_u64)),
            );
            // Search filters by permission before paginating (as Gitea does),
            // so a short page is the last one.
            if data.len() < SEARCH_PAGE {
                break;
            }
        }
        Ok(ids)
    }

    async fn account_id(&self, login: &str) -> Result<Option<u64>, ForgeError> {
        // Gitea's user names (and organization names) are plain path-safe
        // words; anything else is no account.
        if !safe_name_part(login) {
            return Ok(None);
        }
        for path in ["users", "orgs"] {
            let r = self
                .http
                .get(format!("{}/api/v1/{path}/{login}", self.origin))
                .header("authorization", self.service_auth())
                .send()
                .await
                .map_err(unavailable)?;
            match r.status().as_u16() {
                200 => {
                    let v: Value = r.json().await.map_err(unavailable)?;
                    return Ok(v.get("id").and_then(Value::as_u64));
                }
                404 => continue,
                other => {
                    return Err(ForgeError::Other(format!(
                        "account lookup returned {other}"
                    )))
                }
            }
        }
        Ok(None)
    }

    async fn release_assets(&self, info: &RepoInfo) -> Result<Vec<ReleaseAsset>, ForgeError> {
        let mut out = Vec::new();
        for page in 1..=RELEASE_MAX_PAGES {
            let r = self
                .http
                .get(format!(
                    "{}/api/v1/repos/{}/releases?limit={RELEASE_PAGE}&page={page}",
                    self.origin, info.full_name
                ))
                .header("authorization", self.service_auth())
                .send()
                .await
                .map_err(unavailable)?;
            match r.status().as_u16() {
                200 => {}
                404 => return Err(ForgeError::NotFound),
                other => {
                    return Err(ForgeError::Other(format!(
                        "release listing returned {other}"
                    )))
                }
            }
            let v: Value = r.json().await.map_err(unavailable)?;
            let releases = v.as_array().cloned().unwrap_or_default();
            for rel in &releases {
                let release_id = rel.get("id").and_then(Value::as_u64).unwrap_or_default();
                let tag = rel
                    .get("tag_name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let release_name = rel.get("name").and_then(Value::as_str).unwrap_or_default();
                // Gitea lists drafts to writers only (the service account is
                // one): an answer that does not say counts as a draft.
                let draft = rel.get("draft").and_then(Value::as_bool).unwrap_or(true);
                for a in rel
                    .get("assets")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let (Some(asset_id), Some(uuid), Some(name), Some(size)) = (
                        a.get("id").and_then(Value::as_u64),
                        a.get("uuid").and_then(Value::as_str),
                        a.get("name").and_then(Value::as_str),
                        a.get("size").and_then(Value::as_u64),
                    ) else {
                        continue;
                    };
                    out.push(ReleaseAsset {
                        release_id,
                        tag: tag.to_string(),
                        release_name: release_name.to_string(),
                        asset_id,
                        uuid: uuid.to_string(),
                        name: name.to_string(),
                        size,
                        draft,
                    });
                }
            }
            if releases.len() < RELEASE_PAGE {
                break;
            }
        }
        Ok(out)
    }

    async fn download_asset(
        &self,
        _info: &RepoInfo,
        asset: &ReleaseAsset,
        max_bytes: u64,
    ) -> Result<Vec<u8>, ForgeError> {
        // Only a canonical UUID goes into the URL (no path tricks); the
        // download is the forge's own attachment route on the configured
        // origin (redirects are off for this client).
        if !valid_uuid(&asset.uuid) {
            return Err(ForgeError::Other(format!(
                "attachment uuid {:?}",
                asset.uuid
            )));
        }
        let mut r = self
            .http
            .get(format!("{}/attachments/{}", self.origin, asset.uuid))
            .header("authorization", self.service_auth())
            .send()
            .await
            .map_err(unavailable)?;
        match r.status().as_u16() {
            200 => {}
            404 => return Err(ForgeError::NotFound),
            other => {
                return Err(ForgeError::Other(format!(
                    "attachment download returned {other}"
                )))
            }
        }
        if r.content_length().is_some_and(|n| n > max_bytes) {
            return Err(ForgeError::Other(format!(
                "attachment over {max_bytes} bytes"
            )));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = r.chunk().await.map_err(unavailable)? {
            if bytes.len() as u64 + chunk.len() as u64 > max_bytes {
                return Err(ForgeError::Other(format!(
                    "attachment over {max_bytes} bytes"
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    async fn post_status(
        &self,
        full_name: &str,
        sha: &str,
        state: &str,
        description: &str,
    ) -> Result<(), ForgeError> {
        let path = full_name
            .split_once('/')
            .and_then(|(owner, name)| repo_api_path(owner, name))
            .filter(|_| !sha.is_empty() && sha.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| ForgeError::Other(format!("no status for {full_name} at {sha}")))?;
        let r = self
            .http
            .post(format!("{}{path}/statuses/{sha}", self.origin))
            .header("authorization", self.service_auth())
            .json(&json!({ "state": state, "context": "autonomi-archive", "description": description, "target_url": self.archive_page(full_name) }))
            .send()
            .await
            .map_err(unavailable)?;
        if r.status().is_success() {
            Ok(())
        } else {
            Err(ForgeError::Other(format!(
                "status post returned {}",
                r.status()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{HttpForge, SEARCH_PAGE};
    use axum::extract::Query;
    use axum::routing::get;
    use axum::{Json, Router};
    use forge_archiver::forge_api::{ForgeApi, ForgeError};
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A forge whose search lists `total` repositories, `SEARCH_PAGE` a page.
    async fn forge_listing(total: usize) -> Result<String, String> {
        let app = Router::new().route(
            "/api/v1/repos/search",
            get(move |Query(q): Query<HashMap<String, String>>| async move {
                let page: usize = q.get("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let from = (page.saturating_sub(1) * SEARCH_PAGE).min(total);
                let to = (from + SEARCH_PAGE).min(total);
                let data: Vec<Value> = (from..to)
                    .map(|i| json!({"id": i + 1, "full_name": format!("u/r{i}"), "private": false}))
                    .collect();
                Json(json!({ "ok": true, "data": data }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(format!("http://{addr}"))
    }

    #[tokio::test]
    async fn a_list_cut_short_says_so() -> Result<(), String> {
        let origin = forge_listing(2 * SEARCH_PAGE + 3).await?;
        let client = HttpForge::new(&origin, "", "svc", "token")?;
        let (all, complete) = client
            .repos_paged(None, 3)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!((all.len(), complete), (2 * SEARCH_PAGE + 3, true));
        let (cut, complete) = client
            .repos_paged(None, 2)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(
            (cut.len(), complete),
            (2 * SEARCH_PAGE, false),
            "more may exist"
        );
        Ok(())
    }

    /// A forge that answers every request with a repository document (what a
    /// raw file someone pushed could say) and counts the requests.
    async fn forge_answering_anything() -> Result<(String, Arc<AtomicUsize>), String> {
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let app = Router::new().fallback(move || {
            let counted = Arc::clone(&counted);
            async move {
                counted.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "id": 7, "full_name": "alice/secret", "private": true,
                    "permissions": {"admin": true, "push": true, "pull": true}
                }))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok((format!("http://{addr}"), hits))
    }

    /// Request paths arrive decoded (`%2F` is `/`): a name holding `/` or
    /// `..` would send the lookup to another endpoint (a raw file in the
    /// caller's own repository) and its answer would be trusted as the
    /// repository's id and permissions.
    #[tokio::test]
    async fn a_name_that_is_not_one_path_segment_never_reaches_the_forge() -> Result<(), String> {
        let (origin, hits) = forge_answering_anything().await?;
        let client = HttpForge::new(&origin, "", "svc", "token")?;
        let bad = [
            ("carol", "lure/raw/p.json"),
            ("carol/lure/raw", "p.json"),
            ("..", "users"),
            ("carol", ".."),
            ("carol", "."),
            ("", "x"),
            ("carol", "lure?x=1"),
        ];
        for (owner, name) in bad {
            let found = client.repo_for_caller(None, owner, name).await;
            assert!(matches!(found, Err(ForgeError::NotFound)), "{owner}/{name}");
            let json = client.repo_json_for_caller(None, owner, name).await;
            assert!(matches!(json, Err(ForgeError::NotFound)), "{owner}/{name}");
        }
        assert_eq!(client.account_id("../repos").await.ok(), Some(None));
        assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing reached the forge");
        // A real name does reach it.
        let ok = client.repo_for_caller(None, "carol", "lure.v2_x-y").await;
        assert!(ok.is_ok());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        // A leading dot is a name like any other (Gitea's `.profile`).
        let profile = client.repo_for_caller(None, "carol", ".profile").await;
        assert!(profile.is_ok());
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        Ok(())
    }

    /// A public repository whose owner is private or limited (or an internal
    /// one) is hidden from anonymous readers: it counts as private, so a
    /// legacy archive kept in clear never takes its history.
    #[test]
    fn a_repository_hidden_through_its_owner_counts_as_private() {
        let repo = |private: bool, internal: bool, owner: &str| {
            super::parse_repo(&json!({
                "id": 1, "full_name": "acme/r", "private": private, "internal": internal,
                "owner": {"login": "acme", "visibility": owner}, "default_branch": "main"
            }))
            .map(|r| r.private)
            .ok()
        };
        assert_eq!(repo(false, false, "public"), Some(false));
        assert_eq!(repo(false, false, "limited"), Some(true));
        assert_eq!(repo(false, false, "private"), Some(true));
        assert_eq!(repo(false, true, "public"), Some(true));
        assert_eq!(repo(true, false, "public"), Some(true));
    }
}
