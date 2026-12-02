//! The archiver's HTTP + WebSocket face.
//!
//! - `POST /hooks/admission`, `/hooks/settled`: Gitea's hooks
//!   (`forge-server hook ...`), signed (`forge_core::webhook`: HMAC over path,
//!   timestamp, nonce and body; each nonce accepted once). A push is only a
//!   generation bump: the repo is re-resolved by id through the forge.
//! - background worker: per-archive single flight, archiver-wide limit of 2 jobs,
//!   at most one fetch every 2 s per archive, 30 s reconciler, outbox.
//! - browser API: sign-in (with the forge, OAuth2), archive status, manifests,
//!   pieces, tickets; every read re-checks the caller's permission with the
//!   forge.
//! - `GET /ws/signal`: authenticated signaling relay for WebRTC.
//! - `POST /api/debug/evict-caches` only with `--test-hooks`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::rejection::JsonRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use forge_archiver::forge_api::{ForgeApi, ForgeError, Permission};
use forge_archiver::public_zip::try_link;
use forge_archiver::{ArchiveState, Archiver, ArchiverError, Hooks};
use forge_autonomi::store::AutonomiStore;
use forge_core::digest::Digest;
use forge_core::envelope::Opened;
use forge_core::manifest::SegmentDesc;
use forge_core::pieces::piece_len;
use forge_core::store::ImmutableStore;
use forge_core::ticket::{verify_ticket, Role, TicketClaims, MAX_TTL_SECS};
use forge_core::webhook::{
    verify_hook_request, HookError, HookHeaders, ReplayGuard, HOOK_MAX_SKEW_SECS,
    HOOK_NONCE_HEADER, HOOK_SIG_HEADER, HOOK_TS_HEADER, MAX_HOOK_BODY,
};
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use rand::RngCore;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify, OwnedSemaphorePermit, Semaphore};

use crate::forge_client::HttpForge;

mod account;
mod agent;
mod oauth;
mod settings;

pub use oauth::OAuthClient;

/// The concrete archiver type served here (real store, HTTP forge).
pub type RealArchiver = Archiver<AutonomiStore, HttpForge>;

/// Archiver service configuration.
#[derive(Debug, Clone)]
pub struct ServiceConfig {
    /// Exact origin browsers use (WebSocket Origin must equal it).
    pub origin: String,
    /// The hooks' HMAC secret.
    pub hook_secret: Vec<u8>,
    /// Sign in with the forge (OAuth2).
    pub oauth: OAuthClient,
    /// The operator's token for operator endpoints (`/api/admin/budget`).
    pub operator_token: Option<String>,
    /// Enable the `/api/debug/*` endpoint the tests use.
    pub test_hooks: bool,
    /// Operator token every `/api/debug/*` call must present (`X-Debug-Token`).
    pub debug_token: Option<String>,
    /// The archive is on Autonomi's public network (real tokens), not the
    /// local devnet: what the pages say about payments follows it.
    pub mainnet: bool,
}

#[derive(Debug, Clone)]
struct Session {
    login: String,
    forge_token: String,
    expires: Instant,
}

#[derive(Debug, Default)]
struct SessionStats {
    window: Mutex<(Option<Instant>, u32)>,
}

impl SessionStats {
    /// Per-session HTTP piece rate limit.
    fn allow_piece(&self) -> bool {
        let Ok(mut w) = self.window.lock() else {
            return false;
        };
        if w.0.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            *w = (Some(Instant::now()), 0);
        }
        w.1 = w.1.saturating_add(1);
        w.1 <= MAX_PIECES_PER_SEC
    }
}

struct Peer {
    login: String,
    session: String,
    archive: Option<Digest>,
    ticket_exp: u64,
    targets: HashSet<String>,
    tx: mpsc::Sender<String>,
    /// Set when the peer must be torn down (relay queue overflow); its
    /// connection task wakes on `kick` and closes both halves.
    kicked: bool,
    kick: Arc<Notify>,
}

/// Shared service state.
pub struct Service {
    archiver: RealArchiver,
    forge: HttpForge,
    cfg: ServiceConfig,
    sessions: Mutex<HashMap<String, Session>>,
    stats: Mutex<HashMap<String, Arc<SessionStats>>>,
    peers: Mutex<HashMap<String, Peer>>,
    admission: Arc<Semaphore>,
    /// Concurrent agent reads (tree/blob/commits) and `wait` long-polls.
    agent_reads: Arc<Semaphore>,
    waiters: Arc<Semaphore>,
    /// Signalled after every worker pass, so `wait` does not poll the database.
    versions: Notify,
    wake: Notify,
    /// Wakes the public zip worker (a zip asked for).
    zip_wake: Notify,
    jobs: Semaphore,
    last_run: Mutex<HashMap<Digest, Instant>>,
    egress: Mutex<(Instant, u64)>,
    /// Nonces of the hook requests accepted recently (replay protection).
    replay: ReplayGuard,
    /// Sign-ins with the forge in progress (`oauth`).
    oauth_states: oauth::States,
    /// Admissions of pushes in flight, by `(repository id, push key)`: the
    /// `pre-receive` hook asks with the push's key, `post-receive` settles
    /// with the same key (`hooks::push_key`). Unsettled ones are released by
    /// the archiver after `RESERVATION_STALE_SECS` anyway.
    push_admissions: Mutex<HashMap<PushKey, PushAdmission>>,
    started_at: u64,
    /// Worker heartbeat (unix seconds): when the current pass began and when
    /// the last one ended (0: none yet), and how often the worker was restarted.
    pass_started_at: AtomicU64,
    pass_ended_at: AtomicU64,
    worker_restarts: AtomicU64,
}

type Shared = Arc<Service>;

const SESSION_TTL: Duration = Duration::from_secs(3600);
const MAX_SESSIONS_PER_USER: usize = 4;
const MAX_SIGNAL_SESSIONS: usize = 64;
/// Counters kept before those of ended sessions are dropped.
const MAX_STATS: usize = 4096;
/// The most time one reconcile spends looking for release attachments.
const ATTACHMENT_PASS_SECS: u64 = 10;
const MAX_WS_MSG: usize = 64 * 1024;
const MAX_WS_PER_SEC: u32 = 50;
const EGRESS_BYTES_PER_SEC: u64 = 32 * 1024 * 1024;
const MAX_PIECES_PER_SEC: u32 = 200;
const MAX_PEERS_PER_SESSION: usize = 8;
const RELAY_QUEUE: usize = 256;
const MAX_AGENT_READS: usize = 8;
const MAX_WAITERS: usize = 64;
/// A single WebSocket write that takes longer than this ends the connection.
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Authenticate a request from the forge's hooks to `path` (this route, not
/// a value from the request): signature, fresh timestamp, unseen nonce.
///
/// # Errors
/// `401` (or `503` when the replay guard is full), ready to return.
fn check_hook(svc: &Service, path: &str, headers: &HeaderMap, body: &[u8]) -> Result<(), Response> {
    let h = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let parts = HookHeaders {
        timestamp: h(HOOK_TS_HEADER),
        nonce: h(HOOK_NONCE_HEADER),
        signature: h(HOOK_SIG_HEADER),
    };
    match verify_hook_request(
        &svc.cfg.hook_secret,
        path,
        parts,
        body,
        now_secs(),
        &svc.replay,
    ) {
        Ok(()) => {}
        Err(HookError::Busy) => return Err(err(StatusCode::SERVICE_UNAVAILABLE, "busy; retry")),
        Err(e) => {
            tracing::warn!("hook request to {path} refused: {e}");
            return Err(err(StatusCode::UNAUTHORIZED, &e.to_string()));
        }
    }
    // Also kept in the database, so a restart forgets no nonce still in its
    // timestamp window.
    let ts: u64 = parts
        .timestamp
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or_default();
    let nonce = parts.nonce.unwrap_or_default().trim();
    match svc
        .archiver
        .use_hook_nonce(nonce, ts.saturating_add(HOOK_MAX_SKEW_SECS))
    {
        Ok(true) => Ok(()),
        Ok(false) => {
            tracing::warn!("hook request to {path} refused: replayed request");
            Err(err(StatusCode::UNAUTHORIZED, "replayed request"))
        }
        Err(e) => Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("the archiver cannot record the request ({e}); retry"),
        )),
    }
}

/// A push in flight: its repository id and the hooks' push key.
type PushKey = (u64, String);

/// The one push of `repo_id` whose update lines include every line in
/// `lines` (`None`: no such push, or more than one).
fn only_including_push<'a>(
    pushes: impl Iterator<Item = (&'a PushKey, &'a HashSet<String>)>,
    repo_id: u64,
    lines: &HashSet<String>,
) -> Option<PushKey> {
    let mut found = None;
    for (key, have) in pushes {
        if key.0 == repo_id && !lines.is_empty() && lines.is_subset(have) {
            if found.is_some() {
                return None;
            }
            found = Some(key.clone());
        }
    }
    found
}

/// What is remembered of an admitted push until its `post-receive` settles it.
struct PushAdmission {
    ids: Vec<i64>,
    at: u64,
    /// Hashes of its update lines (`old new ref`).
    lines: HashSet<String>,
}

/// Most push admissions remembered for settling by key.
const MAX_PUSH_ADMISSIONS: usize = 4096;
/// How long a push's admission waits for its `post-receive` settling.
const PUSH_ADMISSION_TTL_SECS: u64 = 900;

impl Service {
    /// Remember that the push `key` to `repo_id` was admitted as `id`.
    fn remember_push_admission(&self, repo_id: u64, key: &str, id: i64, lines: HashSet<String>) {
        let now = now_secs();
        let mut g = match self.push_admissions.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if g.len() >= MAX_PUSH_ADMISSIONS {
            g.retain(|_, a| now.saturating_sub(a.at) < PUSH_ADMISSION_TTL_SECS);
        }
        if g.len() < MAX_PUSH_ADMISSIONS {
            g.entry((repo_id, key.to_string()))
                .or_insert_with(|| PushAdmission {
                    ids: Vec::new(),
                    at: now,
                    lines,
                })
                .ids
                .push(id);
        }
    }

    /// The admissions of the push `key` to `repo_id`, forgotten. Git hands
    /// `post-receive` only the refs it really updated, so a push that partly
    /// failed has another key: it is then the one push of that repository
    /// whose update lines include every line `post-receive` got. Anything
    /// else (no such push, or several) settles nothing: the reservations stay
    /// until they are stale, rather than releasing a push still in flight.
    fn take_push_admissions(&self, repo_id: u64, key: &str, lines: &HashSet<String>) -> Vec<i64> {
        let mut g = match self.push_admissions.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(a) = g.remove(&(repo_id, key.to_string())) {
            return a.ids;
        }
        if lines.is_empty() {
            return Vec::new();
        }
        match only_including_push(g.iter().map(|(k, a)| (k, &a.lines)), repo_id, lines) {
            Some(k) => g.remove(&k).map(|a| a.ids).unwrap_or_default(),
            None => Vec::new(),
        }
    }

    /// Put back admissions taken for a settle that failed (retried by the
    /// next push, or released by the archiver once stale).
    fn restore_push_admissions(
        &self,
        repo_id: u64,
        key: &str,
        ids: Vec<i64>,
        lines: HashSet<String>,
    ) {
        if ids.is_empty() {
            return;
        }
        let mut g = match self.push_admissions.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.entry((repo_id, key.to_string()))
            .or_insert_with(|| PushAdmission {
                ids: Vec::new(),
                at: now_secs(),
                lines,
            })
            .ids
            .extend(ids);
    }
}

fn err(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

/// The signed head manifest, from the hot cache or Autonomi. 404 when nothing
/// is archived yet; 503 when Autonomi cannot provide it (there is no local
/// fallback copy).
async fn head_or_err(svc: &Service, aid: &Digest) -> Result<Opened, Response> {
    match svc.archiver.head(aid).await {
        Ok(Some(h)) => Ok(h),
        Ok(None) => Err(err(StatusCode::NOT_FOUND, "not archived yet")),
        Err(ArchiverError::Store(e)) => Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("manifest not available from Autonomi: {e}"),
        )),
        Err(e) => Err(err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string())),
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

fn random_token() -> String {
    let mut b = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut b);
    hex::encode(b)
}

macro_rules! tri {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(resp) => return resp,
        }
    };
}

impl Service {
    /// Build the service.
    #[must_use]
    pub fn new(archiver: RealArchiver, forge: HttpForge, cfg: ServiceConfig) -> Shared {
        Arc::new(Self {
            archiver,
            forge,
            cfg,
            sessions: Mutex::new(HashMap::new()),
            stats: Mutex::new(HashMap::new()),
            peers: Mutex::new(HashMap::new()),
            admission: Arc::new(Semaphore::new(MAX_SIGNAL_SESSIONS)),
            agent_reads: Arc::new(Semaphore::new(MAX_AGENT_READS)),
            waiters: Arc::new(Semaphore::new(MAX_WAITERS)),
            versions: Notify::new(),
            wake: Notify::new(),
            zip_wake: Notify::new(),
            jobs: Semaphore::new(2),
            last_run: Mutex::new(HashMap::new()),
            egress: Mutex::new((Instant::now(), 0)),
            replay: ReplayGuard::default(),
            oauth_states: oauth::States::default(),
            push_admissions: Mutex::new(HashMap::new()),
            started_at: now_secs(),
            pass_started_at: AtomicU64::new(0),
            pass_ended_at: AtomicU64::new(0),
            worker_restarts: AtomicU64::new(0),
        })
    }

    /// Run the worker forever: if it ever stops (a panic in a pass), log it and
    /// start it again after 2 s, so the archiver never stays up without
    /// archiving. The heartbeat in the status API shows the restarts.
    pub async fn supervise_worker(self: Arc<Self>) {
        tokio::spawn(Arc::clone(&self).supervise_zip_worker());
        loop {
            let run = tokio::spawn(Arc::clone(&self).run_worker()).await;
            self.worker_restarts.fetch_add(1, Ordering::Relaxed);
            match run {
                Ok(()) => tracing::error!("archive worker returned; restarting it in 2 s"),
                Err(e) => tracing::error!("archive worker stopped ({e}); restarting it in 2 s"),
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// Public zips have a worker of their own (each may take minutes to
    /// build and store): never in front of what makes pushes durable. It
    /// wakes on a request and every 2 s, and is started again if it stops.
    async fn supervise_zip_worker(self: Arc<Self>) {
        loop {
            let svc = Arc::clone(&self);
            let run = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        () = svc.zip_wake.notified() => {}
                        () = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                    if let Err(e) = svc.archiver.process_public_zips().await {
                        tracing::warn!("public zips: {e}");
                    }
                }
            })
            .await;
            // It only ever ends by stopping (a panic in a pass).
            let Err(e) = run;
            tracing::error!("public zip worker stopped ({e}); restarting it in 2 s");
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// The worker heartbeat for the status API: `busy_since` while a pass runs,
    /// `last_pass_at` when the last one ended, and restarts. The loop wakes at
    /// least every 2 s, so an idle worker whose last pass is old is stalled.
    fn worker_json(&self) -> Value {
        let started = self.pass_started_at.load(Ordering::Relaxed);
        let ended = self.pass_ended_at.load(Ordering::Relaxed);
        json!({
            "busy_since": (started > ended).then_some(started),
            "last_pass_at": (ended > 0).then_some(ended),
            "restarts": self.worker_restarts.load(Ordering::Relaxed),
            "started_at": self.started_at,
            "now": now_secs(),
        })
    }

    /// Key id of the archive signing key.
    #[must_use]
    pub fn key_id(&self) -> String {
        self.archiver.public_key().key_id()
    }

    /// The caller: a browser session (`Bearer <session>`), or an agent's forge
    /// token (`token <forge token>`), used as is for the forge permission check.
    fn session(&self, headers: &HeaderMap) -> Option<(String, Session)> {
        let value = headers.get("authorization").and_then(|v| v.to_str().ok())?;
        if let Some(forge_token) = value
            .strip_prefix("token ")
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            let key = format!(
                "forge-token:{}",
                Digest::of(forge_token.as_bytes())
                    .to_hex()
                    .get(..16)
                    .unwrap_or_default()
            );
            return Some((
                key,
                Session {
                    login: String::new(),
                    forge_token: forge_token.to_string(),
                    expires: Instant::now() + SESSION_TTL,
                },
            ));
        }
        let token = value.strip_prefix("Bearer ")?.trim().to_string();
        self.session_by_token(&token).map(|s| (token, s))
    }

    /// Start a session for `login` holding `forge_token`; returns its bearer
    /// token. Over the per-user limit the *oldest* session (earliest expiry;
    /// all sessions have the same lifetime) is evicted.
    fn insert_session(&self, login: &str, forge_token: &str) -> String {
        let session = random_token();
        if let Ok(mut g) = self.sessions.lock() {
            let mine = g.values().filter(|s| s.login == login).count();
            if mine >= MAX_SESSIONS_PER_USER {
                let oldest = g
                    .iter()
                    .filter(|(_, s)| s.login == login)
                    .min_by_key(|(_, s)| s.expires)
                    .map(|(k, _)| k.clone());
                if let Some(k) = oldest {
                    g.remove(&k);
                }
            }
            g.insert(
                session.clone(),
                Session {
                    login: login.to_string(),
                    forge_token: forge_token.to_string(),
                    expires: Instant::now() + SESSION_TTL,
                },
            );
        }
        session
    }

    /// End the caller's browser session (and close its signaling peers).
    /// `false` when there was none.
    fn end_session(&self, headers: &HeaderMap) -> bool {
        let Some(token) = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim)
        else {
            return false;
        };
        let removed = self
            .sessions
            .lock()
            .ok()
            .and_then(|mut g| g.remove(token))
            .is_some();
        if removed {
            if let Ok(mut peers) = self.peers.lock() {
                for p in peers.values_mut().filter(|p| p.session == token) {
                    p.kicked = true;
                    p.kick.notify_one();
                }
            }
        }
        removed
    }

    fn session_by_token(&self, token: &str) -> Option<Session> {
        let mut g = self.sessions.lock().ok()?;
        match g.get(token) {
            Some(s) if s.expires > Instant::now() => Some(s.clone()),
            Some(_) => {
                g.remove(token);
                None
            }
            None => None,
        }
    }

    /// The rate limit of the caller of `headers`: its own for
    /// a signed-in session, one shared bucket for everyone else (anonymous
    /// and forge-token callers, whose tokens are not checked before this).
    fn caller_stats(&self, headers: &HeaderMap) -> Arc<SessionStats> {
        let key = match self.session(headers) {
            Some((token, session)) if !session.login.is_empty() => token,
            _ => "anonymous".to_string(),
        };
        self.stats_for(&key)
    }

    fn stats_for(&self, session: &str) -> Arc<SessionStats> {
        match self.stats.lock() {
            Ok(mut g) => {
                if g.len() > MAX_STATS && !g.contains_key(session) {
                    // Ended sessions' rate limits go (only live sessions count).
                    let live: HashSet<String> = self
                        .sessions
                        .lock()
                        .map(|s| s.keys().cloned().collect())
                        .unwrap_or_default();
                    g.retain(|k, _| k == "anonymous" || live.contains(k));
                }
                Arc::clone(g.entry(session.to_string()).or_default())
            }
            Err(_) => Arc::new(SessionStats::default()),
        }
    }

    /// Resolve `owner/name` for the caller: forge permission (caller token or
    /// anonymous) plus the archive id. Private repos the caller cannot read are 404.
    async fn resolve(
        &self,
        headers: &HeaderMap,
        owner: &str,
        name: &str,
    ) -> Result<(Digest, Option<(String, Session)>), Response> {
        self.resolve_visible(headers, owner, name)
            .await
            .map(|(aid, session, _)| (aid, session))
    }

    /// [`Self::resolve`], with whether the forge has the repository private
    /// now (an archive's own `visibility` is how it is stored: `private`
    /// means sealed, which every new archive is).
    async fn resolve_visible(
        &self,
        headers: &HeaderMap,
        owner: &str,
        name: &str,
    ) -> Result<(Digest, Option<(String, Session)>, bool), Response> {
        self.resolve_permission(headers, owner, name)
            .await
            .map(|(aid, session, private, _)| (aid, session, private))
    }

    /// [`Self::resolve_visible`], with the caller's permission in the forge
    /// (at least [`Permission::Read`]).
    async fn resolve_permission(
        &self,
        headers: &HeaderMap,
        owner: &str,
        name: &str,
    ) -> Result<(Digest, Option<(String, Session)>, bool, Permission), Response> {
        let session = self.session(headers);
        let token = session.as_ref().map(|(_, s)| s.forge_token.clone());
        match self
            .forge
            .repo_for_caller(token.as_deref(), owner, name)
            .await
        {
            Ok(r) if r.permission >= Permission::Read => Ok((
                self.archiver.archive_id_for(r.info.id),
                session,
                r.info.private,
                r.permission,
            )),
            Ok(_) | Err(ForgeError::NotFound) => Err(err(StatusCode::NOT_FOUND, "not found")),
            Err(ForgeError::Unauthorized) => {
                Err(err(StatusCode::UNAUTHORIZED, "forge rejected the session"))
            }
            Err(e) => Err(err(StatusCode::BAD_GATEWAY, &e.to_string())),
        }
    }

    fn take_egress(&self, bytes: u64) -> bool {
        let Ok(mut g) = self.egress.lock() else {
            return false;
        };
        if g.0.elapsed() >= Duration::from_secs(1) {
            *g = (Instant::now(), 0);
        }
        if g.1 + bytes > EGRESS_BYTES_PER_SEC {
            return false;
        }
        g.1 += bytes;
        true
    }

    /// One worker pass over every dirty archive.
    async fn work_once(self: &Arc<Self>) {
        let ids = self.archiver.archive_ids().unwrap_or_default();
        for aid in ids {
            let Ok(st) = self.archiver.archive_state(&aid) else {
                continue;
            };
            // A saved job in any phase resumes at once (never held by a window).
            let pending = self.archiver.has_pending_job(&aid).unwrap_or(true);
            if st.change_gen <= st.clean_gen && !pending {
                continue;
            }
            // A tombstoned archive takes nothing more (a stop settles its
            // generation and drops its job; this covers older databases).
            if st.state == ArchiveState::Tombstoned && !pending {
                continue;
            }
            let throttled = self
                .last_run
                .lock()
                .ok()
                .and_then(|g| g.get(&aid).copied())
                .is_some_and(|t| t.elapsed() < Duration::from_secs(2));
            if throttled {
                continue;
            }
            let Ok(_permit) = self.jobs.acquire().await else {
                return;
            };
            if let Ok(mut g) = self.last_run.lock() {
                g.insert(aid, Instant::now());
            }
            match self.archiver.run_until_clean(&aid, &Hooks::default()).await {
                // Release attachments wait for the reconcile pass (bounded
                // in time), never in front of the next push.
                Ok(v) if !v.is_empty() => tracing::info!("archive {aid}: committed {v:?}"),
                Ok(_) => {}
                Err(e) => tracing::warn!("archive {aid}: {e}"),
            }
        }
        if let Err(e) = self.archiver.process_outbox().await {
            tracing::warn!("outbox: {e}");
        }
    }

    /// Background worker: wakes on each settled push, every 2 s, and reconciles
    /// every 30 s.
    pub async fn run_worker(self: Arc<Self>) {
        // The first pass reconciles at once (catch-up after a restart).
        let mut last_reconcile: Option<Instant> = None;
        // Where the next attachment pass starts (it goes round the archives).
        let mut attachment_cursor = 0usize;
        loop {
            tokio::select! {
                () = self.wake.notified() => {}
                () = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
            let reconcile = last_reconcile.is_none_or(|t| t.elapsed() >= Duration::from_secs(30));
            if reconcile {
                last_reconcile = Some(Instant::now());
                // Known archives plus every repository the forge lists, so a
                // repository whose first hook call was lost is still archived.
                // A job over a warm mirror whose forge advertises exactly
                // the archived head does nothing (one `ls-remote`).
                let mut ids: HashSet<u64> = self
                    .archiver
                    .archive_ids()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|aid| self.archiver.archive_state(aid).ok())
                    // A tombstoned archive (its repository deleted) has
                    // nothing to take; a frozen one is asked again, so that
                    // its repository's deletion tombstones it.
                    .filter(|st| st.state != ArchiveState::Tombstoned)
                    .map(|st| st.forge_repo_id)
                    .collect();
                match self.forge.list_repo_ids().await {
                    Ok(listed) => ids.extend(listed),
                    Err(e) => tracing::warn!("reconciler: repository discovery failed: {e}"),
                }
                for id in ids {
                    let _ = self.archiver.notify_push(id);
                }
            }
            self.pass_started_at.store(now_secs(), Ordering::Relaxed);
            self.work_once().await;
            self.pass_ended_at.store(now_secs(), Ordering::Relaxed);
            self.versions.notify_waiters();
            if reconcile {
                attachment_cursor = self.sync_attachments(attachment_cursor).await;
                // Records that lag their stored attachments (an interrupted
                // publication, a deleted repository) are published again.
                // (Bounded like the attachments: pushes come first.)
                let until = Instant::now() + Duration::from_secs(ATTACHMENT_PASS_SECS);
                self.archiver.refresh_records_until(Some(until)).await;
            }
        }
    }

    /// Release attachments have no hook: every reconcile looks for new ones,
    /// a few per archive, after the pass's pushes and Pointer updates (which
    /// never wait for them), and for at most [`ATTACHMENT_PASS_SECS`]; the
    /// next pass goes on from where this one stopped. Returns that place.
    async fn sync_attachments(&self, cursor: usize) -> usize {
        let ids = self.archiver.archive_ids().unwrap_or_default();
        let started = Instant::now();
        let mut done = 0usize;
        let mut order = ids
            .iter()
            .cycle()
            .skip(cursor.checked_rem(ids.len()).unwrap_or(0));
        let deadline = started + Duration::from_secs(ATTACHMENT_PASS_SECS);
        while done < ids.len() && Instant::now() < deadline {
            let Some(aid) = order.next() else { break };
            if let Err(e) = self
                .archiver
                .sync_artifacts_until(aid, Some(deadline))
                .await
            {
                tracing::warn!("archive {aid}: release attachments: {e}");
            }
            done = done.saturating_add(1);
        }
        cursor
            .saturating_add(done)
            .checked_rem(ids.len())
            .unwrap_or(0)
    }
}

/// Router for the archiver service.
pub fn router(svc: Shared) -> Router {
    let mut r = Router::new()
        .route(
            "/hooks/admission",
            post(account::admission).layer(DefaultBodyLimit::max(MAX_HOOK_BODY + 1)),
        )
        .route(
            "/hooks/settled",
            post(account::settled).layer(DefaultBodyLimit::max(MAX_HOOK_BODY + 1)),
        )
        .route("/api/account", get(account::get_account))
        .route("/api/account/limits", post(account::set_limits))
        .route(
            "/api/admin/budget",
            post(account::set_budget).get(account::get_budget),
        )
        .route("/api/admin/archive-now", post(account::archive_now))
        .route("/api/archive-key", get(archive_key))
        .route("/api/logout", post(oauth::logout))
        .route("/auth/login", get(oauth::login))
        .route("/auth/callback", get(oauth::callback))
        .route("/auth/claim", post(oauth::claim))
        .route("/api/repos/{owner}/{repo}", get(repo_status))
        .route("/api/repos/{owner}/{repo}/manifest", get(manifest))
        .route("/api/repos/{owner}/{repo}/storage", get(storage))
        .route("/api/repos/{owner}/{repo}/public-zip", post(public_zip))
        .route(
            "/api/repos/{owner}/{repo}/public-zip/auto",
            post(public_zip_auto),
        )
        .route(
            "/api/repos/{owner}/{repo}/settings",
            get(settings::get_settings),
        )
        .route(
            "/api/repos/{owner}/{repo}/settings/unlock",
            post(settings::unlock),
        )
        .route(
            "/api/repos/{owner}/{repo}/archive-settings",
            get(settings::get_granularity).post(settings::set_granularity),
        )
        .route(
            "/api/repos/{owner}/{repo}/segments/{sha}/pieces/{index}",
            get(piece),
        )
        .route("/api/repos/{owner}/{repo}/tickets", post(ticket))
        .route("/api/info", get(agent::info))
        .route("/api/health", get(health))
        .route("/api/session", get(session_info))
        .route("/api/agent", get(agent::agent_index))
        .route("/api/archives", get(agent::list_archives))
        .route("/api/repos", get(list_repos))
        .route("/api/repos/{owner}/{repo}/refs", get(agent::refs))
        .route("/api/repos/{owner}/{repo}/tree", get(agent::tree))
        .route("/api/repos/{owner}/{repo}/blob", get(agent::blob))
        .route("/api/repos/{owner}/{repo}/commits", get(agent::commits))
        .route("/api/repos/{owner}/{repo}/wait", get(agent::wait))
        .route("/ws/signal", get(signal));
    if svc.cfg.test_hooks {
        r = r.route("/api/debug/evict-caches", post(debug_evict));
    }
    r.fallback(static_file)
        .layer(middleware::from_fn_with_state(Arc::clone(&svc), guard))
        .layer(middleware::map_response(nosniff))
        .with_state(svc)
}

/// The Host must be the archiver's own authority (blocks DNS rebinding), and
/// debug endpoints additionally need the operator token.
async fn guard(State(svc): State<Shared>, req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let authority = svc
        .cfg
        .origin
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    if host != authority {
        return err(StatusCode::MISDIRECTED_REQUEST, "unexpected Host");
    }
    if req.uri().path().starts_with("/api/debug/") {
        let given = req
            .headers()
            .get("x-debug-token")
            .and_then(|v| v.to_str().ok());
        let ok = matches!((&svc.cfg.debug_token, given), (Some(t), Some(g)) if constant_eq(t, g));
        if !ok {
            return err(StatusCode::FORBIDDEN, "debug token required");
        }
    }
    next.run(req).await
}

fn constant_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// The browser app, built into the binary: the pages served always match the
/// API of the binary serving them (a page newer than its server cannot load).
const PAGES: &[(&str, &[u8])] = &[
    ("index.html", include_bytes!("../../../web/index.html")),
    ("style.css", include_bytes!("../../../web/style.css")),
    ("logo.svg", include_bytes!("../../../web/logo.svg")),
    ("app.js", include_bytes!("../../../web/app.js")),
    ("gitstore.js", include_bytes!("../../../web/gitstore.js")),
    ("icons.js", include_bytes!("../../../web/icons.js")),
    ("inflate.js", include_bytes!("../../../web/inflate.js")),
    ("markdown.js", include_bytes!("../../../web/markdown.js")),
    ("peer.js", include_bytes!("../../../web/peer.js")),
    ("refs.js", include_bytes!("../../../web/refs.js")),
    ("segments.js", include_bytes!("../../../web/segments.js")),
    ("ui.js", include_bytes!("../../../web/ui.js")),
    ("verify.js", include_bytes!("../../../web/verify.js")),
];

/// No response is read as another type than it says (a piece served as
/// `application/octet-stream` is never run as a script).
async fn nosniff(mut res: Response) -> Response {
    res.headers_mut().insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    res
}

async fn static_file(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    let Some(&(_, bytes)) = PAGES.iter().find(|(name, _)| *name == path) else {
        return err(StatusCode::NOT_FOUND, "not found");
    };
    let ct = match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        _ => "application/octet-stream",
    };
    // The archive pages render repository content: no inline or foreign
    // script, no plugin, no <base>, and never inside another site's frame.
    let csp = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self' blob:; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";
    (
        [
            ("content-type", ct),
            ("cache-control", "no-store"),
            ("content-security-policy", csp),
        ],
        bytes,
    )
        .into_response()
}

/// `GET /api/health`: the operator's summary, counts only (no repository
/// names: anyone may ask). `status` is `ok`, or `degraded` with `problems` in
/// words: archives with an error, frozen ones, a push waiting more than 10
/// minutes to be archived, a recovery Pointer more than 10 minutes behind
/// its head, a worker pass that has run for 30 minutes, release attachments
/// or public zips failing to be stored for a minute.
async fn health(State(svc): State<Shared>) -> Response {
    let now = now_secs();
    let ids = svc.archiver.archive_ids().unwrap_or_default();
    let (mut active, mut frozen, mut tombstoned, mut errors, mut dirty) =
        (0u64, 0u64, 0u64, 0u64, 0u64);
    let (mut oldest_unarchived, mut pointer_behind, mut sealed, mut artifacts) =
        (0u64, 0u64, 0u64, 0u64);
    let (mut records_behind, mut pointers_pending) = (0u64, 0u64);
    for aid in &ids {
        let Ok(st) = svc.archiver.archive_state(aid) else {
            continue;
        };
        match st.state {
            ArchiveState::Active => active += 1,
            ArchiveState::Frozen => frozen += 1,
            ArchiveState::Tombstoned => tombstoned += 1,
        }
        if st.visibility.as_deref() == Some("private") {
            sealed += 1;
        }
        if st.last_error.is_some() && st.state == ArchiveState::Active {
            errors += 1;
        }
        // Only an active archive has a backlog (a stopped one takes nothing).
        if st.change_gen > st.clean_gen && st.state == ArchiveState::Active {
            dirty += 1;
            if let Some(since) = st.backlog_since {
                oldest_unarchived = oldest_unarchived.max(now.saturating_sub(since));
            }
        }
        // Archives that publish a Pointer: public ones, and sealed ones when a
        // recovery root is configured.
        let publishes =
            st.visibility.as_deref() == Some("public") || svc.archiver.publishes_sealed_pointers();
        if publishes && st.head_version > 0 {
            if let Some(since) = st.pointer_pending_since {
                pointers_pending += 1;
                pointer_behind = pointer_behind.max(now.saturating_sub(since));
            }
        }
        artifacts += svc.archiver.artifact_count(aid).unwrap_or_default();
        if let Some(since) = svc.archiver.record_backlog_since(aid) {
            records_behind = records_behind.max(now.saturating_sub(since));
        }
    }
    let started = svc.pass_started_at.load(Ordering::Relaxed);
    let ended = svc.pass_ended_at.load(Ordering::Relaxed);
    let busy_for = if started > ended {
        now.saturating_sub(started)
    } else {
        0
    };
    let mut problems = Vec::new();
    if errors > 0 {
        problems.push(format!(
            "{errors} archive(s) report an error (see each repository's archive status)"
        ));
    }
    if frozen > 0 {
        problems.push(format!(
            "{frozen} archive(s) frozen: a plaintext archive whose repository turned private"
        ));
    }
    if oldest_unarchived > 600 {
        problems.push(format!(
            "a push has waited {oldest_unarchived} s to be archived"
        ));
    }
    if pointer_behind > 600 {
        problems.push(format!(
            "a recovery Pointer is {pointer_behind} s behind its archive"
        ));
    }
    if records_behind > 600 {
        problems.push(format!("a release attachment has been stored for {records_behind} s but its recovery record does not list it yet"));
    }
    if busy_for > 1800 {
        problems.push(format!("the worker has been in one pass for {busy_for} s"));
    }
    // Release attachments that are not being stored (an error, one over the
    // size limit, an archive full), reported once it lasts a minute.
    let failing = svc.archiver.attachment_problems();
    let oldest_failing = failing.iter().min_by_key(|(_, since, _)| *since);
    if let Some((_, since, why)) = oldest_failing {
        let for_secs = now.saturating_sub(*since);
        if for_secs >= 60 {
            problems.push(format!(
                "release attachments of {} archive(s) are not being stored (for {for_secs} s: {why})",
                failing.len()
            ));
        }
    }
    // A spending halt stops every paid write (pushes included) until the
    // operator lifts it: reported for as long as it lasts, whatever set it.
    // (A fixed reason: anyone may ask, and the halt's own words name files
    // and amounts; the operator reads them with ./run.sh status.)
    if svc.archiver.store().spending_halt().is_some() {
        problems.push(
            "spending is halted: no paid write until the operator has checked the wallet and lifted it (./run.sh status says why)".to_string(),
        );
    }
    // Public zips whose upload keeps failing (they are retried), reported
    // once it lasts a minute.
    let zips_failing = svc.archiver.public_zip_failures();
    if let Some((_, since, _)) = zips_failing.iter().min_by_key(|(_, since, _)| *since) {
        let for_secs = now.saturating_sub(*since);
        if for_secs >= 60 {
            problems.push(format!(
                "public zips of {} archive(s) are not being stored (for {for_secs} s; the archiver's log says why)",
                zips_failing.len()
            ));
        }
    }
    let c = svc.archiver.store().counters().snapshot();
    Json(json!({
        "status": if problems.is_empty() { "ok" } else { "degraded" },
        "problems": problems,
        "archives": { "total": ids.len(), "active": active, "frozen": frozen, "tombstoned": tombstoned, "sealed": sealed, "with_error": errors, "archiving": dirty },
        "oldest_unarchived_push_secs": oldest_unarchived,
        "pointer_lag_secs": pointer_behind,
        "pointers_pending": pointers_pending,
        "release_attachments": artifacts,
        "attachments_unlisted_secs": records_behind,
        "attachments_failing": failing.len(),
        "public_zips_failing": zips_failing.len(),
        "worker": { "last_pass_ended_secs_ago": if ended > 0 { Some(now.saturating_sub(ended)) } else { None }, "busy_for_secs": busy_for },
        "autonomi": c,
    }))
    .into_response()
}

/// `GET /api/session`: is this browser session still valid?
async fn session_info(State(svc): State<Shared>, headers: HeaderMap) -> Response {
    match svc.session(&headers) {
        Some((_, s)) if !s.login.is_empty() => Json(json!({ "login": s.login })).into_response(),
        _ => err(StatusCode::UNAUTHORIZED, "no valid session"),
    }
}

async fn archive_key(State(svc): State<Shared>) -> Response {
    let pk = svc.archiver.public_key();
    Json(json!({ "public_key": pk.to_hex(), "key_id": pk.key_id(), "alg": "ed25519" }))
        .into_response()
}

async fn repo_status(
    State(svc): State<Shared>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let (aid, _, private) = tri!(svc.resolve_visible(&headers, &owner, &name).await);
    let repository_visibility = if private { "private" } else { "public" };
    let Ok(st) = svc.archiver.archive_state(&aid) else {
        // The forge has it and the caller may read it, but the archiver has not
        // seen it yet (created through the API, before reconciliation): nothing
        // is archived, which is version 0, not "no such repository".
        return Json(json!({
            "archive_id": aid.to_hex(), "full_name": format!("{owner}/{name}"), "visibility": null,
            "repository_visibility": repository_visibility, "sealed": null,
            "state": "active", "head_version": 0, "change_gen": 0, "clean_gen": 0, "last_error": null,
            "pointer_address": null,
            "lags": { "push_seen_at": null, "archived_at": null, "discoverable_at": null, "discoverable_version": null },
            "worker": svc.worker_json(),
        }))
        .into_response();
    };
    // `visibility` is how the archive is stored (`private`: sealed);
    // `repository_visibility` is the forge's, now.
    let sealed = st.visibility.as_deref().map(|v| v == "private");
    Json(json!({
        "archive_id": st.archive_id, "full_name": st.full_name, "visibility": st.visibility, "state": st.state,
        "repository_visibility": repository_visibility, "sealed": sealed,
        "head_version": st.head_version, "change_gen": st.change_gen, "clean_gen": st.clean_gen,
        "last_error": st.last_error, "pointer_address": st.pointer_address,
        "lags": { "push_seen_at": st.push_seen_at, "archived_at": st.archived_at, "discoverable_at": st.discoverable_at,
                  "discoverable_version": st.discoverable_version },
        "worker": svc.worker_json(),
    }))
    .into_response()
}

/// The most release attachments `/storage` lists by name (all are counted).
const RELEASE_ATTACHMENTS_LISTED: usize = 1_000;

/// The storage boundary of one archive, from real state: what is durable on
/// Autonomi (and where), what this archiver holds only as a disposable hot
/// cache, what is metadata, and where this process's reads came from.
async fn storage(
    State(svc): State<Shared>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let (aid, _, repo_private, permission) =
        tri!(svc.resolve_permission(&headers, &owner, &name).await);
    let Ok(st) = svc.archiver.archive_state(&aid) else {
        return err(StatusCode::NOT_FOUND, "not archived yet");
    };
    let signed_in = svc
        .session(&headers)
        .is_some_and(|(_, s)| !s.login.is_empty());
    // What waits, read before what is done: a zip finished in between shows
    // as done (or as both), never as neither.
    let zip_waiting = svc.archiver.public_zip_request(&aid).ok().flatten();
    let zips_done = svc.archiver.public_zips(&aid).unwrap_or_default();
    let private = st.visibility.as_deref() == Some("private");
    // A draft release's attachments are listed (and counted) only for those
    // the forge shows drafts to: who can write to the repository.
    let sees_drafts = permission >= Permission::Write;
    // Metadata only (no network): where the head manifest and its segments live.
    let address = svc
        .archiver
        .manifest_address(&aid, st.head_version)
        .ok()
        .flatten();
    let head = svc.archiver.head(&aid).await;
    let shas: Vec<Digest> = match &head {
        Ok(Some(h)) => h.manifest.segments.iter().map(|s| s.sha256).collect(),
        _ => Vec::new(),
    };
    let (manifest_cached, seg_cached) = svc.archiver.cached(&aid, st.head_version, &shas);
    let segments: Vec<Value> = match &head {
        Ok(Some(h)) => h
            .manifest
            .segments
            .iter()
            .zip(&seg_cached)
            .map(|(s, cached)| {
                json!({
                    "sha256": s.sha256.to_hex(), "size": s.size, "pieces": s.pieces.len(),
                    "autonomi_address": s.autonomi.map(|a| a.to_hex()),
                    "sealed": private, "hot_cached": cached,
                })
            })
            .collect(),
        _ => Vec::new(),
    };
    let head_error = match &head {
        Err(e) => Some(e.to_string()),
        _ => None,
    };
    // Unknown is not empty: without the manifest the segment list is unavailable.
    let known = head_error.is_none();
    // Counted from v1 by the archiver (None: archive older than the counters).
    let counters = svc.archiver.counters(&aid).unwrap_or_default();
    Json(json!({
        "archive_id": aid.to_hex(),
        "version": st.head_version,
        "visibility": st.visibility,
        "repository_visibility": if repo_private { "private" } else { "public" },
        "sealed": private,
        "durable": {
            "backend": if svc.cfg.mainnet { "Autonomi (public network)" } else { "Autonomi (local devnet)" },
            "manifest": {
                "version": st.head_version,
                "autonomi_address": address.map(|a| a.to_hex()),
                "sealed": private,
                "versions_on_autonomi": svc.archiver.manifest_count(&aid).unwrap_or_default(),
            },
            "segments": if known { json!(segments) } else { Value::Null },
            "pointer": st.pointer_address.as_ref().map(|p| json!({
                "address": p, "targets_version": st.discoverable_version,
            })),
        },
        // Public zips of the repository's files (asked for on the archive
        // page), which anyone can download by address: newest first.
        "public_zips": zips_done.iter().map(|z| json!({
            "version": z.version, "commit": z.commit, "name": z.name, "address": z.address,
            "bytes": z.bytes, "sha256": z.sha256, "published_at": z.published_at,
            // The public network's browser download page (none on a local devnet).
            "download_url": svc.cfg.mainnet.then(|| try_link(&z.address)),
        })).collect::<Vec<_>>(),
        // Whether new versions get a public zip (while it is public).
        "public_zip_auto": svc.archiver.public_zip_auto(&aid).unwrap_or(false),
        // A zip waiting to be stored (its version; null: the head), and why
        // its last try failed.
        "public_zip_request": zip_waiting.map(|r| json!({ "version": r.version, "last_error": r.last_error })),
        // Why the last zip asked for was not published, and will not be.
        "public_zip_problem": svc.archiver.public_zip_problem(&aid).ok().flatten().map(|p| json!({ "version": p.version, "reason": p.reason, "at": p.at, "permanent": p.permanent })),
        // Whether the head was archived while the repository was public
        // (only such a version is published).
        "public_zip_head_eligible": svc.archiver.version_public(&aid, st.head_version).unwrap_or(false),
        // What this caller may do here (signed in to these pages): publish
        // (who can push), turn automatic zips on or off (admins).
        "can_publish_zip": signed_in && permission >= Permission::Write,
        "can_set_zip_auto": signed_in && permission == Permission::Admin,
        "hot_cache": {
            "disposable": true,
            "manifest_cached": manifest_cached,
            "segments_cached": if known { json!(seg_cached.iter().filter(|c| **c).count()) } else { Value::Null },
            "segments_total": if known { json!(seg_cached.len()) } else { Value::Null },
        },
        "metadata": {
            "archiver_sqlite": ["archive id and forge repo id", "head version and change generations",
                "Autonomi addresses and SHA-256 of manifests and segments", "job phases and outbox"],
            "forge_sqlite": ["users, tokens and permissions", "repository names and ids"],
        },
        "counters": {
            "restore_segments": if known { json!(seg_cached.len()) } else { Value::Null },
            "restore_bytes": match &head {
                Ok(Some(h)) => json!(h.manifest.segments.iter().map(|s| s.size).sum::<u64>()),
                _ => Value::Null,
            },
            "stored_segments": counters.stored_segments,
            "stored_bytes": counters.stored_bytes,
            "checkpoints": counters.checkpoints,
        },
        // Release attachments stored on Autonomi for this archive (sealed
        // like its segments): what a restore brings back, file by file.
        // Newest first, at most RELEASE_ATTACHMENTS_LISTED (the count is all).
        "release_attachments": svc.archiver.artifacts(&aid).ok().map(|mut rows| {
            rows.retain(|a| sees_drafts || !a.draft);
            rows.sort_by(|a, b| b.archived_at.cmp(&a.archived_at).then_with(|| a.uuid.cmp(&b.uuid)));
            json!({
                "stored": rows.len(),
                "files": rows.iter().take(RELEASE_ATTACHMENTS_LISTED).map(|a| json!({
                    "tag": a.tag, "release": a.release_name, "name": a.name, "size": a.size,
                    "sha256": a.sha256, "archived_at": a.archived_at, "draft": a.draft,
                })).collect::<Vec<_>>(),
            })
        }),
        "head_error": head_error,
        "wal_checkpointed": svc.archiver.wal_clean(),
        "archiving": st.change_gen > st.clean_gen,
        "last_error": st.last_error,
        "reads_since_start": svc.archiver.source_counts(),
        "autonomi_ops_since_start": svc.archiver.store().counters().snapshot(),
        "archiver_started_at": svc.started_at,
    }))
    .into_response()
}

/// Body of `POST .../public-zip` (optional): the version the page showed.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ZipAsk {
    version: u64,
}

/// Ask for a public zip of a public repository's archived default branch, at
/// the archived head (`{"version": N}`: only if that is still the head): one
/// paid public upload (charged like its pushes), queued and stored by the
/// worker a moment later; `GET .../storage` lists it with its address. Only
/// a sign-in to these pages by someone who can push asks for one, and only
/// for a version archived while the repository was public.
async fn public_zip(
    State(svc): State<Shared>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // No body: the head. A body must be JSON, said so: `{"version": N}`.
    let json_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"));
    let asked = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<ZipAsk>(&body) {
            Ok(b) if json_type => Some(b.version),
            _ => {
                return err(
                    StatusCode::BAD_REQUEST,
                    "send {\"version\": N} as application/json, or no body",
                )
            }
        }
    };
    let Some((_, session)) = svc.session(&headers) else {
        return err(StatusCode::UNAUTHORIZED, "sign in first");
    };
    if session.login.is_empty() {
        return err(
            StatusCode::FORBIDDEN,
            "a public zip is asked for only from a sign-in to the archive's pages",
        );
    }
    let repo = match svc
        .forge
        .repo_for_caller(Some(&session.forge_token), &owner, &name)
        .await
    {
        Ok(r) if r.permission >= Permission::Write => r,
        Ok(r) if r.permission >= Permission::Read => {
            return err(
                StatusCode::FORBIDDEN,
                "only those who can push to the repository publish it",
            )
        }
        Ok(_) | Err(ForgeError::NotFound) => return err(StatusCode::NOT_FOUND, "not found"),
        // The forge no longer takes this sign-in's token: sign in again.
        Err(ForgeError::Unauthorized) => return err(StatusCode::UNAUTHORIZED, "sign in again"),
        Err(e) => return err(StatusCode::BAD_GATEWAY, &e.to_string()),
    };
    if repo.info.private {
        return err(
            StatusCode::CONFLICT,
            "only a public repository's files are published: anyone could download them",
        );
    }
    let aid = svc.archiver.archive_id_for(repo.info.id);
    let version = match svc.archiver.archive_state(&aid) {
        Ok(st) if st.head_version > 0 => st.head_version,
        _ => return err(StatusCode::CONFLICT, "nothing is archived yet: push first"),
    };
    if asked.is_some_and(|v| v != version) {
        return err(
            StatusCode::CONFLICT,
            &format!("the archive is at v{version} now: reload the page and publish that one"),
        );
    }
    if let Ok(zips) = svc.archiver.public_zips(&aid) {
        if zips.iter().any(|z| z.version == version) {
            return Json(json!({ "version": version, "published": true })).into_response();
        }
    }
    if let Ok(Some(p)) = svc.archiver.public_zip_problem(&aid) {
        if p.permanent && p.version == version {
            return err(
                StatusCode::CONFLICT,
                &format!("v{version} is not published: {}", p.reason),
            );
        }
    }
    if !svc.archiver.version_public(&aid, version).unwrap_or(false) {
        return err(
            StatusCode::CONFLICT,
            &format!("v{version} cannot be published (archived while the repository was not public, before this forge recorded that, or as part of a large change archived in steps): push again, and the next version can be"),
        );
    }
    match svc.archiver.request_public_zip(&aid, version) {
        Ok(queued) => {
            svc.zip_wake.notify_one();
            (
                StatusCode::ACCEPTED,
                Json(json!({ "version": version, "queued": queued })),
            )
                .into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// Body of `POST .../public-zip/auto`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AutoZip {
    enabled: bool,
}

/// Turn automatic public zips on or off: with it on, every new archived
/// version (a push, a tag, a release's tag) gets a public zip, each one a
/// paid upload from the owner's budget, while the repository is public.
/// Turned on, the archived head gets one too if it has none. Only the
/// repository's admins, signed in to these pages, change it.
async fn public_zip_auto(
    State(svc): State<Shared>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
    body: Result<Json<AutoZip>, JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return err(
            StatusCode::BAD_REQUEST,
            "send {\"enabled\": true} or {\"enabled\": false}",
        );
    };
    let Some((_, session)) = svc.session(&headers) else {
        return err(StatusCode::UNAUTHORIZED, "sign in first");
    };
    if session.login.is_empty() {
        return err(
            StatusCode::FORBIDDEN,
            "automatic public zips change only from a sign-in to the archive's pages",
        );
    }
    let repo = match svc
        .forge
        .repo_for_caller(Some(&session.forge_token), &owner, &name)
        .await
    {
        Ok(r) if r.permission == Permission::Admin => r,
        Ok(r) if r.permission >= Permission::Read => {
            return err(
                StatusCode::FORBIDDEN,
                "only the repository's admins turn automatic public zips on or off",
            )
        }
        Ok(_) | Err(ForgeError::NotFound) => return err(StatusCode::NOT_FOUND, "not found"),
        // The forge no longer takes this sign-in's token: sign in again.
        Err(ForgeError::Unauthorized) => return err(StatusCode::UNAUTHORIZED, "sign in again"),
        Err(e) => return err(StatusCode::BAD_GATEWAY, &e.to_string()),
    };
    if body.enabled && repo.info.private {
        return err(
            StatusCode::CONFLICT,
            "only a public repository's files are published: anyone could download them",
        );
    }
    let aid = svc.archiver.archive_id_for(repo.info.id);
    match svc
        .archiver
        .set_public_zip_auto(&aid, body.enabled, &session.login)
    {
        Ok(queued) => {
            if queued {
                svc.zip_wake.notify_one();
            }
            Json(json!({ "enabled": body.enabled, "queued": queued })).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// `GET /api/repos`: every repository the caller can read in the forge, with
/// its archive state (version 0: nothing archived yet). The home page lists
/// these; `/api/archives` keeps listing archived ones only.
async fn list_repos(State(svc): State<Shared>, headers: HeaderMap) -> Response {
    let token = svc.session(&headers).map(|(_, s)| s.forge_token);
    let (repos, complete) = match svc.forge.repos_for_caller(token.as_deref()).await {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_GATEWAY, &e.to_string()),
    };
    let out: Vec<Value> = repos
        .iter()
        .filter_map(|info| {
            let (owner, name) = info.full_name.split_once('/')?;
            let aid = svc.archiver.archive_id_for(info.id);
            let st = svc.archiver.archive_state(&aid).ok();
            Some(json!({
                "owner": owner, "name": name, "full_name": info.full_name,
                "visibility": if info.private { "private" } else { "public" },
                "version": st.as_ref().map_or(0, |s| s.head_version),
                "state": st.as_ref().map(|s| s.state),
                "archived_at": st.as_ref().and_then(|s| s.archived_at),
                "archiving": st.as_ref().is_some_and(|s| s.change_gen > s.clean_gen),
                "archive_id": aid.to_hex(),
            }))
        })
        .collect();
    // Whether this is every repository (the forge's list may be cut at
    // 10,000): a page shows a partial list as partial.
    let complete = if complete { "true" } else { "false" };
    ([("x-repos-complete", complete)], Json(Value::Array(out))).into_response()
}

#[derive(Deserialize)]
struct VersionQuery {
    version: Option<u64>,
}

async fn manifest(
    State(svc): State<Shared>,
    Path((owner, name)): Path<(String, String)>,
    Query(q): Query<VersionQuery>,
    headers: HeaderMap,
) -> Response {
    let (aid, _) = tri!(svc.resolve(&headers, &owner, &name).await);
    let Ok(st) = svc.archiver.archive_state(&aid) else {
        return err(StatusCode::NOT_FOUND, "not archived yet");
    };
    if st.head_version == 0 {
        return err(StatusCode::NOT_FOUND, "not archived yet");
    }
    let wanted = q.version.unwrap_or(st.head_version);
    let bytes = match svc.archiver.manifest_envelope(&aid, wanted).await {
        Ok(Some(b)) => b,
        Ok(None) => return err(StatusCode::NOT_FOUND, "no such version"),
        Err(ArchiverError::Store(e)) => {
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("manifest not available from Autonomi: {e}"),
            )
        }
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    (
        [
            ("content-type", "application/json"),
            ("cache-control", "no-store"),
        ],
        bytes,
    )
        .into_response()
}

async fn find_segment(svc: &Service, aid: &Digest, sha: &str) -> Result<SegmentDesc, Response> {
    let head = head_or_err(svc, aid).await?;
    head.manifest
        .segments
        .into_iter()
        .find(|s| s.sha256.to_hex() == sha)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "segment not in the current manifest"))
}

async fn piece(
    State(svc): State<Shared>,
    Path((owner, name, sha, index)): Path<(String, String, String, u64)>,
    headers: HeaderMap,
) -> Response {
    // Rate limit first: a refused request costs no forge round trip.
    let stats = svc.caller_stats(&headers);
    if !stats.allow_piece() {
        return retry_soon(err(StatusCode::TOO_MANY_REQUESTS, "piece rate limit"));
    }
    let (aid, _) = tri!(svc.resolve(&headers, &owner, &name).await);
    let desc = tri!(find_segment(&svc, &aid, &sha).await);
    let Some(len) = piece_len(&desc, index) else {
        return err(StatusCode::NOT_FOUND, "piece out of range");
    };
    if !svc.take_egress(len) {
        return retry_soon(err(StatusCode::TOO_MANY_REQUESTS, "egress budget exceeded"));
    }
    // The piece alone, checked against its signed SHA-256 (the whole segment
    // only when the cache misses it).
    let slice = match svc.archiver.segment_piece(&aid, &desc, index).await {
        Ok(b) => b,
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
    };
    (
        [
            ("content-type", "application/octet-stream"),
            ("cache-control", "no-store"),
        ],
        slice,
    )
        .into_response()
}

/// A rate limit's answer, with when to ask again: the limits are per second,
/// so a reader waits a second and goes on (the archive page does).
fn retry_soon(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert("retry-after", HeaderValue::from_static("1"));
    resp
}

#[derive(Deserialize)]
struct TicketRequest {
    holder_pub: String,
    role: Role,
}

async fn ticket(
    State(svc): State<Shared>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<TicketRequest>,
) -> Response {
    let (aid, session) = tri!(svc.resolve(&headers, &owner, &name).await);
    let Some((token, _)) = session else {
        return err(StatusCode::UNAUTHORIZED, "login required for peer transfer");
    };
    let head = tri!(head_or_err(&svc, &aid).await);
    let iat = now_secs();
    let claims = TicketClaims {
        archive_id: aid,
        segments: head.manifest.segments.iter().map(|s| s.sha256).collect(),
        holder_pub: body.holder_pub,
        session: Digest::of(token.as_bytes())
            .to_hex()
            .chars()
            .take(32)
            .collect(),
        role: body.role,
        iat,
        exp: iat + MAX_TTL_SECS,
    };
    match svc.archiver.issue_ticket(&claims) {
        Ok(t) => ([("content-type", "application/json")], t).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, &e.to_string()),
    }
}

async fn signal(State(svc): State<Shared>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    let origin = headers
        .get("origin")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if origin != svc.cfg.origin {
        return err(StatusCode::FORBIDDEN, "origin not allowed");
    }
    // Atomic admission: the permit is taken before the upgrade and lives as
    // long as the connection's peer entry.
    let Ok(permit) = Arc::clone(&svc.admission).try_acquire_owned() else {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "too many signaling sessions",
        );
    };
    ws.max_message_size(MAX_WS_MSG)
        .on_upgrade(move |socket| peer_loop(svc, socket, permit))
}

fn ws_error(msg: &str) -> Message {
    Message::Text(json!({"t":"error","error":msg}).to_string().into())
}

/// One signaling connection. The admission `permit` is held until the
/// connection is fully torn down (entry removed, writer stopped, socket dropped).
async fn peer_loop(svc: Shared, socket: WebSocket, permit: OwnedSemaphorePermit) {
    serve_peer(&svc, socket).await;
    drop(permit);
}

async fn send_timed(sink: &mut SplitSink<WebSocket, Message>, msg: Message) -> bool {
    matches!(
        tokio::time::timeout(WS_WRITE_TIMEOUT, sink.send(msg)).await,
        Ok(Ok(()))
    )
}

async fn serve_peer(svc: &Shared, socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();
    // First message must authenticate within 5 s.
    let first = tokio::time::timeout(Duration::from_secs(5), stream.next()).await;
    let Ok(Some(Ok(Message::Text(text)))) = first else {
        return;
    };
    let auth: Value = serde_json::from_str(text.as_str()).unwrap_or_default();
    let token = auth
        .get("session")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let Some(session) = (auth.get("t").and_then(Value::as_str) == Some("auth"))
        .then(|| svc.session_by_token(&token))
        .flatten()
    else {
        send_timed(&mut sink, ws_error("unauthenticated")).await;
        return;
    };
    let peer_id = random_token().chars().take(16).collect::<String>();
    let (tx, mut rx) = mpsc::channel::<String>(RELAY_QUEUE);
    let kick = Arc::new(Notify::new());
    let admitted = svc.peers.lock().is_ok_and(|mut g| {
        let mine = g.values().filter(|p| p.login == session.login).count();
        if mine >= MAX_SESSIONS_PER_USER {
            return false;
        }
        g.insert(
            peer_id.clone(),
            Peer {
                login: session.login.clone(),
                session: token.clone(),
                archive: None,
                ticket_exp: 0,
                targets: HashSet::new(),
                tx,
                kicked: false,
                kick: Arc::clone(&kick),
            },
        );
        true
    });
    if !admitted {
        send_timed(
            &mut sink,
            ws_error("too many signaling sessions for this user"),
        )
        .await;
        return;
    }
    let welcome = json!({"t":"welcome","peer":peer_id,"login":session.login}).to_string();
    let welcomed = send_timed(&mut sink, Message::Text(welcome.into())).await;
    let mut writer_done = false;
    // A write that stalls (slow or stuck reader) ends the writer.
    let mut writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if !send_timed(&mut sink, Message::Text(m.into())).await {
                break;
            }
        }
    });
    let mut window = Instant::now();
    let mut count = 0u32;
    // Ends on: socket closed/errored, message flood, relay-queue overflow (kick),
    // or a stalled writer — whichever comes first, without waiting for the others.
    while welcomed && !writer_done {
        tokio::select! {
            biased;
            () = kick.notified() => break,
            _ = &mut writer => {
                writer_done = true;
            }
            msg = stream.next() => {
                let Some(Ok(msg)) = msg else { break };
                let Message::Text(text) = msg else { continue };
                if window.elapsed() >= Duration::from_secs(1) {
                    window = Instant::now();
                    count = 0;
                }
                count += 1;
                if count > MAX_WS_PER_SEC {
                    break;
                }
                let v: Value = serde_json::from_str(text.as_str()).unwrap_or_default();
                tracing::debug!(peer = %peer_id, t = ?v.get("t"), "signal in");
                handle_signal(svc, &peer_id, &token, &v).await;
                tracing::debug!(peer = %peer_id, "signal handled");
            }
        }
    }
    tracing::debug!(peer = %peer_id, welcomed, writer_done, "signaling connection ends");
    if let Ok(mut g) = svc.peers.lock() {
        g.remove(&peer_id);
    }
    if !writer_done {
        writer.abort();
        let _ = writer.await;
    }
}

/// Queue a message for `peer`. A peer whose bounded queue is full is kicked:
/// it stops being routable at once and its connection task tears both halves
/// down (the entry and its admission permit go away only after that).
fn send_to(svc: &Service, peer: &str, msg: &Value) {
    if let Ok(mut g) = svc.peers.lock() {
        if let Some(p) = g.get_mut(peer) {
            if !p.kicked && p.tx.try_send(msg.to_string()).is_err() {
                p.kicked = true;
                p.archive = None;
                p.kick.notify_one();
            }
        }
    }
}

/// The archive `peer` may signal for: its forge session must still be live
/// and its ticket unexpired; otherwise it loses the membership.
fn membership(svc: &Service, peer: &str) -> Option<Digest> {
    let (session, archive, exp) = svc.peers.lock().ok().and_then(|g| {
        g.get(peer)
            .map(|p| (p.session.clone(), p.archive, p.ticket_exp))
    })?;
    let archive = archive?;
    if exp >= now_secs() && svc.session_by_token(&session).is_some() {
        return Some(archive);
    }
    if let Ok(mut g) = svc.peers.lock() {
        if let Some(p) = g.get_mut(peer) {
            p.archive = None;
        }
    }
    None
}

async fn handle_signal(svc: &Service, me: &str, token: &str, v: &Value) {
    let kicked = svc
        .peers
        .lock()
        .map_or(true, |g| g.get(me).is_none_or(|p| p.kicked));
    if kicked {
        return;
    }
    let t = v.get("t").and_then(Value::as_str).unwrap_or_default();
    match t {
        // join: present a ticket for the archive; only then is the peer routable.
        "join" => {
            let archive = v
                .get("archive")
                .and_then(Value::as_str)
                .and_then(|a| Digest::parse(a).ok());
            let ticket = v.get("ticket").map(Value::to_string).unwrap_or_default();
            let Some(aid) = archive else {
                send_to(
                    svc,
                    me,
                    &json!({"t":"error","error":"join needs an archive id"}),
                );
                return;
            };
            let head = svc.archiver.head(&aid).await.ok().flatten();
            let seg = head
                .as_ref()
                .and_then(|h| h.manifest.segments.first())
                .map(|s| s.sha256);
            let ok = seg.and_then(|s| {
                verify_ticket(
                    ticket.as_bytes(),
                    &svc.archiver.public_key(),
                    now_secs(),
                    &aid,
                    &s,
                )
                .ok()
            });
            let session_tag: String = Digest::of(token.as_bytes())
                .to_hex()
                .chars()
                .take(32)
                .collect();
            match ok {
                Some(claims) if claims.session == session_tag => {
                    if let Ok(mut g) = svc.peers.lock() {
                        if let Some(p) = g.get_mut(me) {
                            p.archive = Some(aid);
                            p.ticket_exp = claims.exp;
                        }
                    }
                    send_to(svc, me, &json!({"t":"joined","archive":aid.to_hex()}));
                }
                _ => send_to(svc, me, &json!({"t":"error","error":"ticket rejected"})),
            }
        }
        // want: list other routable peers of the same archive (seeders announce via have).
        "have" | "want" => {
            let Some(aid) = membership(svc, me) else {
                send_to(
                    svc,
                    me,
                    &json!({"t":"error","error":"join first (ticket or session expired)"}),
                );
                return;
            };
            if t == "have" {
                return;
            }
            let candidates: Vec<String> = svc
                .peers
                .lock()
                .map(|g| {
                    g.iter()
                        .filter(|(id, p)| id.as_str() != me && p.archive == Some(aid))
                        .map(|(id, _)| id.clone())
                        .collect()
                })
                .unwrap_or_default();
            let peers: Vec<String> = candidates
                .into_iter()
                .filter(|id| membership(svc, id) == Some(aid))
                .collect();
            send_to(
                svc,
                me,
                &json!({"t":"peers","archive":aid.to_hex(),"peers":peers}),
            );
        }
        // signal: relay SDP/ICE only between peers joined to the same archive.
        "signal" => {
            let to = v
                .get("to")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let mine = membership(svc, me);
            let same = mine.is_some() && mine == membership(svc, &to) && admit_target(svc, me, &to);
            if same {
                send_to(
                    svc,
                    &to,
                    &json!({"t":"signal","from":me,"data":v.get("data").cloned().unwrap_or(Value::Null)}),
                );
            } else {
                send_to(
                    svc,
                    me,
                    &json!({"t":"error","error":"peer not reachable for this archive"}),
                );
            }
        }
        _ => send_to(svc, me, &json!({"t":"error","error":"unknown message"})),
    }
}

/// At most [`MAX_PEERS_PER_SESSION`] distinct signaling targets per peer.
fn admit_target(svc: &Service, me: &str, to: &str) -> bool {
    svc.peers.lock().is_ok_and(|mut g| {
        g.get_mut(me).is_some_and(|p| {
            if p.targets.contains(to) {
                return true;
            }
            if p.targets.len() >= MAX_PEERS_PER_SESSION {
                return false;
            }
            p.targets.insert(to.to_string());
            true
        })
    })
}

async fn debug_evict(State(svc): State<Shared>) -> Response {
    match svc.archiver.evict_local_caches() {
        Ok(p) => Json(json!({ "moved_to": p.display().to_string() })).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::error::Error;
    use std::fs;
    use std::path::Path as FsPath;

    use super::PAGES;

    /// The files under `dir`, as `/`-separated paths relative to `web/`,
    /// skipping `web/tests` only.
    fn web_files(
        dir: &FsPath,
        prefix: &str,
        out: &mut BTreeSet<String>,
    ) -> Result<(), Box<dyn Error>> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = format!("{prefix}{name}");
            let kind = entry.file_type()?;
            if kind.is_dir() {
                if rel != "tests" {
                    web_files(&entry.path(), &format!("{rel}/"), out)?;
                }
            } else {
                out.insert(rel);
            }
        }
        Ok(())
    }

    /// Every file under `web/` (its tests aside, subdirectories included) is
    /// built in, and only those: a page added or removed there without this
    /// table fails here.
    #[test]
    fn the_built_in_pages_are_exactly_the_web_files() -> Result<(), Box<dyn Error>> {
        let dir = FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../../web");
        let mut on_disk = BTreeSet::new();
        web_files(&dir, "", &mut on_disk)?;
        let built_in: BTreeSet<String> = PAGES.iter().map(|(n, _)| (*n).to_string()).collect();
        assert_eq!(built_in, on_disk);
        assert_eq!(built_in.len(), PAGES.len(), "no page listed twice");
        for (name, bytes) in PAGES {
            assert_eq!(fs::read(dir.join(name))?, *bytes, "{name}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod push_matching_tests {
    use std::collections::HashSet;

    use super::{only_including_push, PushKey};

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn a_partial_push_settles_only_the_push_that_includes_its_lines() {
        let a: PushKey = (1, "a".to_string());
        let b: PushKey = (1, "b".to_string());
        let other_repo: PushKey = (2, "c".to_string());
        let (la, lb, lc) = (set(&["x", "y"]), set(&["z"]), set(&["x", "y"]));
        let pushes = || vec![(&a, &la), (&b, &lb), (&other_repo, &lc)].into_iter();
        // Push A partly applied (only "x"): A, never B nor another repository.
        assert_eq!(
            only_including_push(pushes(), 1, &set(&["x"])),
            Some(a.clone())
        );
        // A line no push has: nothing settled.
        assert_eq!(only_including_push(pushes(), 1, &set(&["q"])), None);
        // No lines: nothing settled.
        assert_eq!(only_including_push(pushes(), 1, &set(&[])), None);
        // Two pushes that both include the lines: ambiguous, nothing settled.
        let a2: PushKey = (1, "a2".to_string());
        let la2 = set(&["x"]);
        let both = vec![(&a, &la), (&a2, &la2)].into_iter();
        assert_eq!(only_including_push(both, 1, &set(&["x"])), None);
    }
}
