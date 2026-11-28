//! Signing in to the archive UI with the forge (Gitea as OAuth2 provider:
//! authorization code with PKCE, S256).
//!
//! - `GET /auth/login?return=PATH`: a one-use `state` and a PKCE verifier
//!   are kept here for ten minutes (bounded), and the browser is sent to the
//!   forge's consent page. `PATH` must be a path of this site (it starts with
//!   one `/`; anything else returns to `/`): no open redirect.
//!   The sign-in is bound to the browser that starts it: a random value in an
//!   HttpOnly, `SameSite=Lax` cookie (`af_signin`), whose hash is kept with
//!   the state.
//! - `GET /auth/callback?code&state`: the state is taken (used once) and must
//!   belong to this browser (the cookie), so a callback URL made in another
//!   browser cannot sign this one in. The code is exchanged with the client
//!   secret and the verifier at the forge's token endpoint (server to server,
//!   on the configured forge origin), the user is read with the new access
//!   token, and a session is made. The browser gets only a one-use handoff
//!   code, in the URL fragment (`/#signin=..`, never sent to a server).
//! - `POST /auth/claim {code}`: the page trades the handoff code, within a
//!   minute and only from the browser holding the cookie, for its session
//!   bearer token and the login (the page shows the login the server gives).
//!   The forge's access token stays on the server.
//! - `POST /api/logout`: the session ends (its signaling peers are closed).
//!
//! The archiver never sees a password: settings changes are authorized by
//! the session and the forge's permissions.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::RngCore;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use super::{err, Shared};

/// How long a sign-in may take (state and verifier kept).
const STATE_TTL: Duration = Duration::from_secs(600);
/// Sign-ins in progress kept at once.
const MAX_STATES: usize = 1024;
/// A sign-in in progress younger than this is never dropped to make room.
const STATE_KEPT: Duration = Duration::from_secs(60);

/// The archive UI's OAuth2 client at the forge.
#[derive(Debug, Clone)]
pub struct OAuthClient {
    /// Client id.
    pub client_id: String,
    /// Client secret (confidential client).
    pub client_secret: String,
    /// The forge's origin as browsers reach it (where the consent page is).
    pub forge_public_origin: String,
}

/// How long the page has to claim its session after the callback.
const HANDOFF_TTL: Duration = Duration::from_secs(60);
/// The cookie binding a sign-in to the browser that started it.
const BROWSER_COOKIE: &str = "af_signin";

/// A sign-in in progress.
pub(super) struct Pending {
    verifier: String,
    return_to: String,
    /// SHA-256 of the browser's cookie value.
    browser: [u8; 32],
    at: Instant,
}

/// A finished sign-in waiting for its page to claim the session.
pub(super) struct Handoff {
    session: String,
    login: String,
    return_to: String,
    browser: [u8; 32],
    at: Instant,
}

/// Sign-ins in progress (by state) and handoffs waiting (by code).
#[derive(Default)]
pub(super) struct States(
    pub(super) Mutex<HashMap<String, Pending>>,
    pub(super) Mutex<HashMap<String, Handoff>>,
);

fn browser_hash(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

/// The sign-in cookie's value in `headers`, if any.
fn browser_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == BROWSER_COOKIE)
        .map(|(_, v)| v.to_string())
        .filter(|v| !v.is_empty() && v.len() <= 128)
}

fn cookie_header(value: &str, max_age: u64) -> String {
    format!("{BROWSER_COOKIE}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}")
}

fn random_b64(n: usize) -> String {
    let mut raw = vec![0u8; n];
    rand::rngs::OsRng.fill_bytes(&mut raw);
    URL_SAFE_NO_PAD.encode(raw)
}

/// `application/x-www-form-urlencoded` encoding of one value.
fn form_encode(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", form_encode(k), form_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// A return path of this site, or `/`: one leading `/`, no second `/` or
/// `\` right after it (no `//host` or `/\host`), no scheme, no control
/// characters, at most 512 bytes.
#[must_use]
pub fn safe_return(path: Option<&str>) -> String {
    let Some(p) = path else {
        return "/".to_string();
    };
    let ok = p.len() <= 512
        && p.starts_with('/')
        && !p.starts_with("//")
        && !p.starts_with("/\\")
        && !p.chars().any(|c| c.is_control() || c == '\\');
    if ok {
        p.to_string()
    } else {
        "/".to_string()
    }
}

#[derive(Deserialize)]
pub(super) struct LoginQuery {
    #[serde(rename = "return")]
    return_to: Option<String>,
}

fn redirect(to: &str) -> Response {
    redirect_with(to, None)
}

fn redirect_with(to: &str, cookie: Option<String>) -> Response {
    let mut r = (
        StatusCode::FOUND,
        [
            (header::LOCATION, to.to_string()),
            (header::CACHE_CONTROL, "no-store".to_string()),
            (header::REFERRER_POLICY, "no-referrer".to_string()),
        ],
    )
        .into_response();
    if let Some(c) = cookie.and_then(|c| header::HeaderValue::from_str(&c).ok()) {
        r.headers_mut().insert(header::SET_COOKIE, c);
    }
    r
}

fn callback_url(svc: &Shared) -> String {
    format!("{}/auth/callback", svc.cfg.origin.trim_end_matches('/'))
}

/// `GET /auth/login`.
/// Whether a request may start a sign-in. In a browser (it sends
/// `Sec-Fetch-Site`), only a top-level navigation from this origin or the
/// address bar does (the archive's own sign-in link): a page elsewhere,
/// another loopback port included, loading this address in the background (a
/// fetch, an image) cannot fill the sign-in states. A client without these
/// headers is not a web page.
fn starts_here(headers: &HeaderMap) -> bool {
    let fetch_mode = headers.get("sec-fetch-mode").and_then(|v| v.to_str().ok());
    let fetch_site = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok());
    match fetch_site {
        None => true,
        Some(site) => matches!(site, "same-origin" | "none") && fetch_mode == Some("navigate"),
    }
}

pub(super) async fn login(
    State(svc): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<LoginQuery>,
) -> Response {
    let client = svc.cfg.oauth.clone();
    if !starts_here(&headers) {
        return err(
            StatusCode::FORBIDDEN,
            "a sign-in starts from the archive's own page",
        );
    }
    let state = random_b64(32);
    let verifier = random_b64(32);
    // One cookie per browser, kept across sign-ins it starts meanwhile.
    let cookie = browser_cookie(&headers).unwrap_or_else(|| random_b64(32));
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    {
        let mut g = match svc.oauth_states.0.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.retain(|_, p| p.at.elapsed() < STATE_TTL);
        // Full: the oldest sign-in in progress makes room, but never one
        // started in the last minute (a flood of unauthenticated starts
        // cannot cancel the sign-ins people are completing; it can only make
        // new ones wait, and those are refused in words).
        while g.len() >= MAX_STATES {
            let Some((oldest, at)) = g
                .iter()
                .min_by_key(|(_, p)| p.at)
                .map(|(k, p)| (k.clone(), p.at))
            else {
                break;
            };
            if at.elapsed() < STATE_KEPT {
                return err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "too many sign-ins are in progress; try again in a minute",
                );
            }
            g.remove(&oldest);
        }
        g.insert(
            state.clone(),
            Pending {
                verifier,
                return_to: safe_return(q.return_to.as_deref()),
                browser: browser_hash(&cookie),
                at: Instant::now(),
            },
        );
    }
    let url = format!(
        "{}/login/oauth/authorize?{}",
        client.forge_public_origin.trim_end_matches('/'),
        form(&[
            ("client_id", &client.client_id),
            ("redirect_uri", &callback_url(&svc)),
            ("response_type", "code"),
            ("state", &state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("scope", "read:repository read:user"),
        ])
    );
    redirect_with(&url, Some(cookie_header(&cookie, STATE_TTL.as_secs())))
}

#[derive(Deserialize)]
pub(super) struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// `GET /auth/callback`.
pub(super) async fn callback(
    State(svc): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let client = svc.cfg.oauth.clone();
    let pending = q.state.as_deref().and_then(|s| {
        let mut g = match svc.oauth_states.0.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.remove(s)
    });
    let Some(pending) = pending.filter(|p| p.at.elapsed() < STATE_TTL) else {
        return err(
            StatusCode::BAD_REQUEST,
            "this sign-in expired or was already used; sign in again",
        );
    };
    let Some(cookie) = browser_cookie(&headers).filter(|c| browser_hash(c) == pending.browser)
    else {
        return err(
            StatusCode::BAD_REQUEST,
            "this sign-in was started in another browser; sign in again",
        );
    };
    if q.error.is_some() {
        // A code, never words: the page says it in words of its own (a link
        // can carry any text after `#signin-error=`).
        return redirect("/#signin-error=denied");
    }
    let Some(code) = q.code.filter(|c| !c.is_empty() && c.len() <= 4096) else {
        return err(StatusCode::BAD_REQUEST, "no authorization code");
    };
    let body = form(&[
        ("grant_type", "authorization_code"),
        ("code", &code),
        ("redirect_uri", &callback_url(&svc)),
        ("client_id", &client.client_id),
        ("client_secret", &client.client_secret),
        ("code_verifier", &pending.verifier),
    ]);
    let token = match svc.forge.oauth_token(&body).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("OAuth code exchange failed: {e}");
            return err(
                StatusCode::BAD_GATEWAY,
                "the forge refused the sign-in; sign in again",
            );
        }
    };
    let Some(access) = token.get("access_token").and_then(Value::as_str) else {
        return err(StatusCode::BAD_GATEWAY, "the forge sent no access token");
    };
    let login = match svc.forge.whoami(access).await {
        Ok(l) if !l.is_empty() => l,
        _ => {
            return err(
                StatusCode::BAD_GATEWAY,
                "the forge did not say who signed in",
            )
        }
    };
    // Room for the handoff first: a session made and never handed over
    // would take one of the account's sessions.
    {
        let mut g = match svc.oauth_states.1.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.retain(|_, h| h.at.elapsed() < HANDOFF_TTL);
        if g.len() >= MAX_STATES {
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "too many sign-ins in progress; retry in a minute",
            );
        }
    }
    let session = svc.insert_session(&login, access);
    let handoff = random_b64(32);
    {
        let mut g = match svc.oauth_states.1.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.insert(
            handoff.clone(),
            Handoff {
                session,
                login,
                return_to: pending.return_to,
                browser: browser_hash(&cookie),
                at: Instant::now(),
            },
        );
    }
    redirect(&format!("/#signin={}", form_encode(&handoff)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Claim {
    code: String,
}

/// `POST /auth/claim {code}`: the session of a finished sign-in, once, for
/// the browser that started it (the cookie), within [`HANDOFF_TTL`].
pub(super) async fn claim(
    State(svc): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Claim>,
) -> Response {
    let handoff = {
        let mut g = match svc.oauth_states.1.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.remove(&body.code)
    };
    let cookie = browser_cookie(&headers);
    let Some(h) = handoff.filter(|h| {
        h.at.elapsed() < HANDOFF_TTL
            && cookie
                .as_deref()
                .is_some_and(|c| browser_hash(c) == h.browser)
    }) else {
        return err(
            StatusCode::BAD_REQUEST,
            "this sign-in expired, was already used, or was started in another browser; sign in again",
        );
    };
    // The browser's sign-in cookie stays: another sign-in it started
    // meanwhile (another tab) still needs it.
    let mut r = Json(json!({ "session": h.session, "login": h.login, "return": h.return_to }))
        .into_response();
    r.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    r
}

/// `POST /api/logout`.
pub(super) async fn logout(State(svc): State<Shared>, headers: HeaderMap) -> Response {
    match svc.end_session(&headers) {
        true => Json(json!({ "signed_out": true })).into_response(),
        false => err(StatusCode::UNAUTHORIZED, "no valid session"),
    }
}

#[cfg(test)]
mod tests {
    use super::{form, form_encode, safe_return};

    #[test]
    fn return_paths_never_leave_the_site() {
        assert_eq!(safe_return(Some("/alice/demo")), "/alice/demo");
        assert_eq!(safe_return(Some("/#/alice/demo")), "/#/alice/demo");
        for bad in [
            "//evil.example/x",
            "/\\evil.example",
            "https://evil.example",
            "evil",
            "/x\\y",
            "/a\nb",
            "",
        ] {
            assert_eq!(safe_return(Some(bad)), "/", "{bad:?}");
        }
        assert_eq!(safe_return(None), "/");
        assert_eq!(safe_return(Some(&format!("/{}", "a".repeat(600)))), "/");
    }

    #[test]
    fn only_this_sites_navigations_start_a_sign_in() {
        use super::{header, starts_here, HeaderMap};
        let with = |site: Option<&'static str>, mode: Option<&'static str>| {
            let mut h = HeaderMap::new();
            if let Some(s) = site {
                h.insert("sec-fetch-site", header::HeaderValue::from_static(s));
            }
            if let Some(m) = mode {
                h.insert("sec-fetch-mode", header::HeaderValue::from_static(m));
            }
            starts_here(&h)
        };
        assert!(
            with(Some("same-origin"), Some("navigate")),
            "the archive's own link"
        );
        assert!(with(Some("none"), Some("navigate")), "the address typed");
        assert!(with(None, None), "not a browser");
        assert!(
            with(None, Some("cors")),
            "a script's fetch outside a browser"
        );
        assert!(
            !with(Some("cross-site"), Some("navigate")),
            "a link from elsewhere"
        );
        assert!(
            !with(Some("cross-site"), Some("no-cors")),
            "an image elsewhere"
        );
        assert!(
            !with(Some("same-site"), Some("no-cors")),
            "another loopback port"
        );
        assert!(
            !with(Some("same-origin"), Some("cors")),
            "a background fetch"
        );
        assert!(!with(Some("same-origin"), None), "no mode");
    }

    #[test]
    fn the_signin_cookie_is_read_exactly() {
        use super::{browser_cookie, header, HeaderMap};
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            header::HeaderValue::from_static("a=1; af_signin=xyz; b=2"),
        );
        assert_eq!(browser_cookie(&h).as_deref(), Some("xyz"));
        let mut other = HeaderMap::new();
        other.insert(
            header::COOKIE,
            header::HeaderValue::from_static("af_signin_x=1; x_af_signin=2"),
        );
        assert_eq!(browser_cookie(&other), None);
        assert_eq!(browser_cookie(&HeaderMap::new()), None);
    }

    #[test]
    fn form_values_are_percent_encoded() {
        assert_eq!(form_encode("a b&c=d/é"), "a%20b%26c%3Dd%2F%C3%A9");
        assert_eq!(form(&[("k", "v 1"), ("x", "&")]), "k=v%201&x=%26");
    }
}
