//! Signatures of the requests Gitea's hooks (`forge-server hook ...`) send
//! the archiver ([`hook_headers`], [`verify_hook_request`]). The MAC covers a
//! domain, the request path, a timestamp, a random nonce and the body; the
//! archiver accepts a timestamp within [`HOOK_MAX_SKEW_SECS`] of its clock and
//! each nonce once ([`ReplayGuard`]), so a captured request can neither be
//! replayed nor sent to another endpoint.

use std::collections::HashMap;
use std::sync::Mutex;

use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::Sha256;
use subtle::ConstantTimeEq;

/// Domain separating hook signatures from every other MAC under the same
/// secret.
pub const HOOK_DOMAIN: &str = "autonomi-forge/hook/v2";
/// Largest difference between a hook request's timestamp and the
/// receiver's clock.
pub const HOOK_MAX_SKEW_SECS: u64 = 300;
/// Header carrying the request's timestamp (Unix seconds).
pub const HOOK_TS_HEADER: &str = "x-forge-timestamp";
/// Header carrying the request's nonce (32 lowercase hex characters).
pub const HOOK_NONCE_HEADER: &str = "x-forge-nonce";
/// Header carrying the request's signature (hex HMAC-SHA256).
pub const HOOK_SIG_HEADER: &str = "x-forge-signature";
/// Most nonces a [`ReplayGuard`] remembers; past it, requests are refused
/// until older ones expire (fail closed, bounded memory).
pub const REPLAY_GUARD_CAPACITY: usize = 65_536;

/// Largest hook request body the archiver will hash.
pub const MAX_HOOK_BODY: usize = 1024 * 1024;

/// Why a hook request was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HookError {
    /// Body over [`MAX_HOOK_BODY`].
    #[error("hook request body too large")]
    TooLarge,
    /// Signature missing, malformed or wrong.
    #[error("bad hook request signature")]
    BadSignature,
    /// Timestamp missing, malformed or outside [`HOOK_MAX_SKEW_SECS`].
    #[error("stale or missing request timestamp")]
    Stale,
    /// Nonce missing or malformed.
    #[error("bad request nonce")]
    BadNonce,
    /// The nonce was already used: a replay.
    #[error("replayed request")]
    Replayed,
    /// The replay guard is full; retry later.
    #[error("too many requests to remember; retry later")]
    Busy,
}

fn raw_mac(secret: &[u8], body: &[u8]) -> Vec<u8> {
    match <Hmac<Sha256> as Mac>::new_from_slice(secret) {
        Ok(mut mac) => {
            mac.update(body);
            mac.finalize().into_bytes().to_vec()
        }
        // HMAC accepts keys of any length; this arm is unreachable in practice.
        Err(_) => Vec::new(),
    }
}

fn hook_mac(secret: &[u8], path: &str, ts: u64, nonce: &str, body: &[u8]) -> Vec<u8> {
    let mut msg =
        Vec::with_capacity(HOOK_DOMAIN.len() + path.len() + nonce.len() + body.len() + 32);
    msg.extend_from_slice(HOOK_DOMAIN.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(path.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(ts.to_string().as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(nonce.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(body);
    raw_mac(secret, &msg)
}

/// The headers (timestamp, nonce, signature) for a hook request to `path`
/// (e.g. `/hooks/admission`) carrying `body`, signed at `now` (Unix
/// seconds) with a fresh random nonce.
#[must_use]
pub fn hook_headers(
    secret: &[u8],
    path: &str,
    body: &[u8],
    now: u64,
) -> [(&'static str, String); 3] {
    let mut raw = [0u8; 16];
    OsRng.fill_bytes(&mut raw);
    let nonce = hex::encode(raw);
    let sig = hex::encode(hook_mac(secret, path, now, &nonce, body));
    [
        (HOOK_TS_HEADER, now.to_string()),
        (HOOK_NONCE_HEADER, nonce),
        (HOOK_SIG_HEADER, sig),
    ]
}

fn valid_nonce(n: &str) -> bool {
    n.len() == 32
        && n.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Check a hook request to `path` (the receiver's own route, never a value
/// from the request) at `now`: body size, timestamp window, nonce shape,
/// then the signature in constant time, then (only for an authentic
/// request) that `guard` has not seen the nonce.
///
/// # Errors
/// The first check that fails.
pub fn verify_hook_request(
    secret: &[u8],
    path: &str,
    headers: HookHeaders<'_>,
    body: &[u8],
    now: u64,
    guard: &ReplayGuard,
) -> Result<(), HookError> {
    if body.len() > MAX_HOOK_BODY {
        return Err(HookError::TooLarge);
    }
    let ts: u64 = headers
        .timestamp
        .unwrap_or_default()
        .trim()
        .parse()
        .map_err(|_| HookError::Stale)?;
    if ts.abs_diff(now) > HOOK_MAX_SKEW_SECS {
        return Err(HookError::Stale);
    }
    let nonce = headers.nonce.unwrap_or_default().trim();
    if !valid_nonce(nonce) {
        return Err(HookError::BadNonce);
    }
    let given = hex::decode(headers.signature.unwrap_or_default().trim())
        .map_err(|_| HookError::BadSignature)?;
    let want = hook_mac(secret, path, ts, nonce, body);
    if want.is_empty() || given.len() != want.len() || !bool::from(given.ct_eq(&want)) {
        return Err(HookError::BadSignature);
    }
    guard.admit(nonce, ts, now)
}

/// The signature header values of one request, as received (absent = `None`).
#[derive(Debug, Clone, Copy, Default)]
pub struct HookHeaders<'a> {
    /// [`HOOK_TS_HEADER`].
    pub timestamp: Option<&'a str>,
    /// [`HOOK_NONCE_HEADER`].
    pub nonce: Option<&'a str>,
    /// [`HOOK_SIG_HEADER`].
    pub signature: Option<&'a str>,
}

/// Nonces of authentic hook requests seen within the timestamp window. A nonce
/// is remembered until its request's timestamp is out of the window, so the
/// same request is accepted at most once by this process. (The archiver also
/// keeps them in its database, so a restart forgets none.)
#[derive(Debug, Default)]
pub struct ReplayGuard {
    seen: Mutex<HashMap<String, u64>>,
}

impl ReplayGuard {
    /// Remember `nonce` (signed at `ts`) at `now`, refusing one seen before.
    ///
    /// # Errors
    /// [`HookError::Replayed`], or [`HookError::Busy`] when full.
    pub fn admit(&self, nonce: &str, ts: u64, now: u64) -> Result<(), HookError> {
        let mut seen = match self.seen.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if seen.contains_key(nonce) {
            return Err(HookError::Replayed);
        }
        if seen.len() >= REPLAY_GUARD_CAPACITY {
            seen.retain(|_, expiry| *expiry >= now);
            if seen.len() >= REPLAY_GUARD_CAPACITY {
                return Err(HookError::Busy);
            }
        }
        seen.insert(nonce.to_string(), ts.saturating_add(HOOK_MAX_SKEW_SECS));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        hook_headers, verify_hook_request, HookError, HookHeaders, ReplayGuard, HOOK_MAX_SKEW_SECS,
        MAX_HOOK_BODY,
    };

    fn parts<'a>(h: &'a [(&'static str, String); 3]) -> HookHeaders<'a> {
        let get = |name: &str| h.iter().find(|(k, _)| *k == name).map(|(_, v)| v.as_str());
        HookHeaders {
            timestamp: get(super::HOOK_TS_HEADER),
            nonce: get(super::HOOK_NONCE_HEADER),
            signature: get(super::HOOK_SIG_HEADER),
        }
    }

    #[test]
    fn a_signed_request_is_accepted_once() {
        let g = ReplayGuard::default();
        let h = hook_headers(b"s", "/hooks/settled", b"{}", 1000);
        assert_eq!(
            verify_hook_request(b"s", "/hooks/settled", parts(&h), b"{}", 1000, &g),
            Ok(())
        );
        assert_eq!(
            verify_hook_request(b"s", "/hooks/settled", parts(&h), b"{}", 1001, &g),
            Err(HookError::Replayed)
        );
    }

    #[test]
    fn a_body_over_the_limit_is_refused_before_its_signature_is_checked() {
        let g = ReplayGuard::default();
        let at_limit = vec![b'x'; MAX_HOOK_BODY];
        let h = hook_headers(b"s", "/hooks/admission", &at_limit, 1000);
        assert_eq!(
            verify_hook_request(b"s", "/hooks/admission", parts(&h), &at_limit, 1000, &g),
            Ok(()),
            "a body at the limit is hashed"
        );
        let over = vec![b'x'; MAX_HOOK_BODY + 1];
        let h = hook_headers(b"s", "/hooks/admission", &over, 1000);
        assert_eq!(
            verify_hook_request(b"s", "/hooks/admission", parts(&h), &over, 1000, &g),
            Err(HookError::TooLarge)
        );
    }

    #[test]
    fn path_body_secret_and_time_are_bound() {
        let g = ReplayGuard::default();
        let h = hook_headers(b"s", "/hooks/settled", b"{}", 1000);
        let bad = |path: &str, body: &[u8], secret: &[u8], now: u64| {
            verify_hook_request(secret, path, parts(&h), body, now, &g)
        };
        assert_eq!(
            bad("/hooks/admission", b"{}", b"s", 1000),
            Err(HookError::BadSignature)
        );
        assert_eq!(
            bad("/hooks/settled", b"{ }", b"s", 1000),
            Err(HookError::BadSignature)
        );
        assert_eq!(
            bad("/hooks/settled", b"{}", b"t", 1000),
            Err(HookError::BadSignature)
        );
        assert_eq!(
            bad("/hooks/settled", b"{}", b"s", 1000 + HOOK_MAX_SKEW_SECS + 1),
            Err(HookError::Stale)
        );
        // None of the refusals used the nonce up.
        assert_eq!(bad("/hooks/settled", b"{}", b"s", 1000), Ok(()));
    }

    #[test]
    fn missing_or_malformed_parts_are_refused() {
        let g = ReplayGuard::default();
        let h = hook_headers(b"s", "/p", b"", 50);
        let mut p = parts(&h);
        p.nonce = Some("XYZ");
        assert_eq!(
            verify_hook_request(b"s", "/p", p, b"", 50, &g),
            Err(HookError::BadNonce)
        );
        let mut p = parts(&h);
        p.timestamp = None;
        assert_eq!(
            verify_hook_request(b"s", "/p", p, b"", 50, &g),
            Err(HookError::Stale)
        );
        let mut p = parts(&h);
        p.signature = Some("00");
        assert_eq!(
            verify_hook_request(b"s", "/p", p, b"", 50, &g),
            Err(HookError::BadSignature)
        );
    }

    #[test]
    fn the_guard_forgets_expired_nonces_only_when_full() -> Result<(), HookError> {
        let g = ReplayGuard::default();
        for i in 0..super::REPLAY_GUARD_CAPACITY {
            g.admit(&format!("{i:032x}"), 0, 0)?;
        }
        assert_eq!(g.admit("ff", 0, 0), Err(HookError::Busy));
        // Later than every expiry: room again.
        g.admit("ff", 1000, 1000)?;
        Ok(())
    }
}
