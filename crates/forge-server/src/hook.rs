//! `forge-server hook <name> --config FILE`: the programs Gitea runs from the
//! Git hooks of every repository it hosts (installed through Git's template
//! directory, `[git.config] init.templateDir`; see `scripts/forge.sh`).
//!
//! - `pre-receive` (from `hooks/pre-receive.d/`): the ref policy (only the
//!   namespaces the archive stores; no AGit, no wiki pushes), then push
//!   admission: the push is measured in its quarantine and the archiver is
//!   asked whether it can store it and its owner can pay. Fails
//!   closed: no answer refuses the push.
//! - `reference-transaction` (prepared phase): before a ref loses the object
//!   it points at (force-push, rewind, deletion, moved tag), keep that object
//!   under `refs/retained/<oid>`, so the archive stores history a push drops
//!   even if the archiver never observed it. Fails closed.
//! - `post-receive` (from `hooks/post-receive.d/`): settle the push's
//!   admission and tell the archiver to archive it now.
//!
//! Every request to the archiver is signed (`forge_core::webhook`: path,
//! timestamp, nonce, body). The hooks run only for repositories under the
//! configured repository root, in its `<owner>/<name>.git` layout; Gitea's
//! temporary repositories (merges, edits) get the hooks from the template too,
//! and they do nothing there.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use forge_archive::git::Git;
use forge_archive::mirror::RETAINED_REFS as RETAINED_PREFIX;
use forge_archiver::payments::MAX_REFS;
use forge_core::manifest::{valid_ref_name, ARCHIVED_REF_PREFIXES};

use forge_core::webhook::hook_headers;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::admission::{self, AGIT_PREFIX, PULL_PREFIX, ZERO_OID};

/// Most bytes a hook reads from its standard input (ref update lines).
const MAX_STDIN: u64 = 8 * 1024 * 1024;
/// Longest the archiver may take to answer an admission.
const ADMISSION_TIMEOUT: Duration = Duration::from_secs(100);
/// Longest a settle request may take.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(20);
/// Longest one Git step of the retention hook may take.
const GIT_STEP: Duration = Duration::from_secs(60);
/// How a hook says the archiver could not be reached at all.
const UNREACHABLE: &str = "the archiver could not be reached";
/// How a hook says the archiver was reached but did not answer in time.
const UNANSWERED: &str = "the archiver did not answer in time";
/// The archive's own refs: never written by a push.
const INTERNAL_PREFIX: &str = "refs/archive/";

/// What the hook programs need, written by the setup (`hook.json`, 0600).
#[derive(Debug, Deserialize)]
pub struct HookConfig {
    /// The archiver's origin, e.g. `http://127.0.0.1:3380`.
    pub archiver: String,
    /// File holding the hook secret shared with the archiver.
    pub secret_file: PathBuf,
    /// Gitea's repository root (`[repository] ROOT`).
    pub repo_root: PathBuf,
}

/// Where a hook runs: a repository Gitea hosts, or somewhere it must not act.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// `<root>/<owner>/<name>.git`: `owner/name` as on disk (lower case).
    Repository(String),
    /// `<root>/<owner>/<name>.wiki.git`.
    Wiki(String),
    /// Anything else (Gitea's temporary repositories, a test's clone).
    Elsewhere,
}

/// Classify the repository directory `dir` against `root` (both
/// canonicalized by the caller).
#[must_use]
pub fn place_of(root: &Path, dir: &Path) -> Place {
    let Ok(rel) = dir.strip_prefix(root) else {
        return Place::Elsewhere;
    };
    let parts: Vec<&str> = rel.iter().filter_map(|c| c.to_str()).collect();
    let [owner, repo] = parts.as_slice() else {
        return Place::Elsewhere;
    };
    if owner.is_empty() || owner.starts_with('.') {
        return Place::Elsewhere;
    }
    if let Some(name) = repo.strip_suffix(".wiki.git") {
        return Place::Wiki(format!("{owner}/{name}"));
    }
    match repo.strip_suffix(".git") {
        Some(name) if !name.is_empty() => Place::Repository(format!("{owner}/{name}")),
        _ => Place::Elsewhere,
    }
}

/// SHA-256 (hex) of each update line: `post-receive` gets only the lines of
/// the refs Git really updated, so a push that partly failed is recognised
/// as the one whose lines include them.
#[must_use]
pub fn line_hashes(lines: &[u8]) -> Vec<String> {
    // As many as the archiver reads (a push of more refs than the archive
    // holds is refused before this anyway).
    lines
        .split(|b| *b == b'\n')
        .filter(|l| !l.iter().all(u8::is_ascii_whitespace))
        .take(MAX_PUSH_LINES)
        .map(|l| hex::encode(Sha256::digest(l.trim_ascii())))
        .collect()
}

/// The most update-line hashes a hook request carries (the archiver reads as
/// many).
const MAX_PUSH_LINES: usize = 10_001;

/// The key a push's `pre-receive` and `post-receive` share: both read the
/// same update lines for the same repository.
#[must_use]
pub fn push_key(repo_id: u64, lines: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(b"autonomi-forge/push-key/v1\n");
    h.update(repo_id.to_string().as_bytes());
    h.update(b"\n");
    h.update(lines);
    hex::encode(h.finalize())
}

/// The ref policy of a push, before anything is measured: only namespaces
/// the archive stores, with ordinary names; never the archive's own refs;
/// no AGit (`refs/for/*`: Gitea writes the pull request ref without any
/// hook the archive could follow).
///
/// # Errors
/// The first refused update, in words for the pusher.
pub(crate) fn check_policy(updates: &[admission::Update]) -> Result<(), String> {
    for u in updates {
        let n = u.name.as_str();
        if n.starts_with(RETAINED_PREFIX) || n.starts_with(INTERNAL_PREFIX) {
            if u.new == ZERO_OID {
                return Err(format!(
                    "{n} keeps history the archive holds (a commit a force-push, a deletion or a moved tag dropped) and cannot be deleted; nothing in this push was accepted. A `git push --mirror` deletes it: {MIRROR_REMEDY}; to re-sync, add --force --prune, and keep every other refspec you imported with (such as GitHub's pull-request heads), or --prune deletes those branches"
                ));
            }
            return Err(format!(
                "{n} is the archive's own ref and cannot be pushed; nothing in this push was accepted"
            ));
        }
        if n.starts_with(AGIT_PREFIX) {
            return Err(format!(
                "{n}: AGit pushes are disabled here; push a branch and open a pull request"
            ));
        }
        if n.starts_with(PULL_PREFIX) {
            let more = updates
                .iter()
                .filter(|o| o.name.starts_with(PULL_PREFIX))
                .count()
                .saturating_sub(1);
            let and_more = if more > 0 {
                format!(" and {more} more refs/pull/* refs")
            } else {
                String::new()
            };
            return Err(format!(
                "{n}{and_more}: pull-request refs are written by the forge and cannot be pushed (a mirror of GitHub or another forge carries them); nothing in this push was accepted. {MIRROR_REMEDY}"
            ));
        }
        if !valid_ref_name(n) {
            if ARCHIVED_REF_PREFIXES.iter().any(|p| n.starts_with(p)) {
                return Err(format!(
                    "{n} cannot be archived: ref names must be ASCII, without spaces, '..' or any of ~^:?*[\\; nothing in this push was accepted"
                ));
            }
            return Err(format!(
                "{n} cannot be archived: only branches (refs/heads/), tags (refs/tags/) and notes (refs/notes/) can be pushed; nothing in this push was accepted. {MIRROR_REMEDY}"
            ));
        }
    }
    Ok(())
}

/// What to push instead of a mirror (an import, or a re-sync from another
/// forge): the namespaces a push may write. Repeated in docs/GUIDE.md
/// ("Importing a repository").
const MIRROR_REMEDY: &str = "To import or re-sync a mirror, push branches, tags and notes only: git push <remote> 'refs/heads/*:refs/heads/*' 'refs/tags/*:refs/tags/*' 'refs/notes/*:refs/notes/*' (docs/GUIDE.md, \"Importing a repository\")";

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

// The messages below reach whoever pushes (Git shows them as `remote:`):
// they name what failed, never a path on the server.
fn read_config(path: &str) -> Result<(HookConfig, Vec<u8>), String> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        format!(
            "the archive hook's configuration cannot be read ({}); the operator must run scripts/forge.sh install-hooks",
            e.kind()
        )
    })?;
    let cfg: HookConfig = serde_json::from_str(&text)
        .map_err(|e| format!("the archive hook's configuration is not valid ({e})"))?;
    let secret = std::fs::read_to_string(&cfg.secret_file)
        .map(|s| s.trim().as_bytes().to_vec())
        .map_err(|e| format!("the archive hook's secret cannot be read ({})", e.kind()))?;
    if secret.len() < 32 {
        return Err("the hook secret is shorter than 32 bytes".to_string());
    }
    Ok((cfg, secret))
}

fn read_stdin() -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    std::io::stdin()
        .take(MAX_STDIN + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("reading the ref updates: {e}"))?;
    if buf.len() as u64 > MAX_STDIN {
        return Err("too many ref updates in one push".to_string());
    }
    Ok(buf)
}

/// Where this hook runs, from its working directory (Git runs hooks in the
/// repository directory) against the configured root.
fn here(cfg: &HookConfig) -> Result<(Place, PathBuf), String> {
    let dir = std::env::current_dir()
        .and_then(|d| d.canonicalize())
        .map_err(|e| format!("the repository directory cannot be read ({})", e.kind()))?;
    let root = cfg
        .repo_root
        .canonicalize()
        .map_err(|e| format!("the forge's repository root cannot be read ({})", e.kind()))?;
    Ok((place_of(&root, &dir), dir))
}

fn post_signed(
    cfg: &HookConfig,
    secret: &[u8],
    path: &str,
    body: &Value,
    timeout: Duration,
) -> Result<Value, String> {
    let body = serde_json::to_vec(body).map_err(|e| format!("encoding the request: {e}"))?;
    let url = format!("{}{path}", cfg.archiver.trim_end_matches('/'));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("starting the hook's runtime: {e}"))?;
    rt.block_on(async {
        // Loopback only: never through a proxy the environment names (the
        // body is signed with the hook secret's key).
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("building the HTTP client: {e}"))?;
        let mut req = client
            .post(&url)
            .header("content-type", "application/json")
            .body(body.clone());
        for (name, value) in hook_headers(secret, path, &body, now_secs()) {
            req = req.header(name, value);
        }
        let resp = req.send().await.map_err(|e| {
            if e.is_timeout() {
                format!("{UNANSWERED} ({} s)", timeout.as_secs())
            } else {
                format!("{UNREACHABLE} ({e})")
            }
        })?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("the archiver's answer could not be read ({e})"))?;
        if !status.is_success() {
            return Err(format!("the archiver answered {status}: {}", text.trim()));
        }
        serde_json::from_str(&text).map_err(|e| format!("the archiver answered nonsense ({e})"))
    })
}

fn repo_id_from_env() -> Result<u64, String> {
    std::env::var("GITEA_REPO_ID")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|id| *id > 0)
        .ok_or_else(|| "the forge did not name the repository (GITEA_REPO_ID)".to_string())
}

/// Gitea's own pre-receive checks (protected branches and files, who may
/// push) run from the same hook directory, before this hook, but Gitea's
/// delegate fails a push only once every hook has run. They run again here,
/// quietly (the pusher already has their message), so a push the forge
/// refuses asks for no admission and reserves nothing.
fn forge_allows(dir: &Path, input: &[u8]) -> Result<(), String> {
    let hook = dir.join("hooks").join("pre-receive.d").join("gitea");
    if !hook.is_file() {
        return Ok(());
    }
    let mut child = Command::new(&hook)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("the forge's own checks could not run: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        // A check that stops reading early answers through its exit status.
        let _ = stdin.write_all(input);
    }
    let status = child
        .wait()
        .map_err(|e| format!("the forge's own checks could not run: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(
            "the forge refuses this push (its reason is above); nothing was reserved for it"
                .to_string(),
        )
    }
}

fn pre_receive(cfg: &HookConfig, secret: &[u8], input: &[u8]) -> Result<String, String> {
    let (place, dir) = here(cfg)?;
    let name = match place {
        Place::Repository(n) => n,
        Place::Wiki(_) => {
            return Err(
                "wikis are not archived on Autonomi, so they are read-only here".to_string(),
            )
        }
        // Not a repository the forge hosts: a temporary one never receives a
        // push. A push the forge names a repository for must land in one,
        // though: elsewhere means the hook's repository root is out of date,
        // and admission would be skipped.
        Place::Elsewhere => {
            if std::env::var("GITEA_REPO_ID").is_ok_and(|v| !v.is_empty()) {
                // (The path stays out of the message: the pusher reads it.)
                return Err("this repository is not under the archive hooks' repository root: the instance's hook configuration is out of date, so the push is refused (an operator runs scripts/forge.sh install-hooks)".to_string());
            }
            return Ok(String::new());
        }
    };
    let repo_id = repo_id_from_env()?;
    let text =
        std::str::from_utf8(input).map_err(|_| "the ref updates are not text".to_string())?;
    let updates = admission::parse_updates(text)?;
    check_policy(&updates)?;
    // More new tips than the archive holds refs: refused before any work per
    // update (Gitea's own checks, a Git process per tip).
    let tips = updates.iter().filter(|u| u.new != ZERO_OID).count() as u64;
    if tips > MAX_REFS {
        return Err(format!(
            "this push updates {tips} refs; the archive holds at most {MAX_REFS}"
        ));
    }
    admission::push_ref_limit_holds(&dir, &updates)?;
    forge_allows(&dir, input)?;
    let quarantine = match std::env::var("GIT_QUARANTINE_PATH") {
        Ok(q) if !q.is_empty() => Some(admission::quarantine_in(&dir, &q)?),
        _ => None,
    };
    admission::require_commits(&dir, quarantine.as_deref(), &updates)?;
    let needs = admission::measure(&dir, quarantine.as_deref(), &updates)?;
    let pusher = std::env::var("GITEA_PUSHER_NAME").unwrap_or_default();
    let body = json!({
        "repository": { "id": repo_id, "path_name": name },
        "pusher": pusher,
        "push_key": push_key(repo_id, input),
        "push_lines": line_hashes(input),
        "needs": needs,
    });
    let answer = post_signed(cfg, secret, "/hooks/admission", &body, ADMISSION_TIMEOUT)
        .map_err(|e| {
            if e.starts_with(UNREACHABLE) {
                format!("{e}. Every push waits for the archive: nothing is accepted until the archiver is back. Try again later, or tell the forge's operator (scripts/forge.sh status, then scripts/forge.sh start)")
            } else if e.starts_with(UNANSWERED) {
                format!("{e}: it is up but busy (a burst of pushes, or a slow network). Nothing in this push was accepted; try again in a minute, and if it keeps happening, tell the forge's operator (scripts/forge.sh status)")
            } else {
                e
            }
        })?;
    let reason = answer
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("no reason given")
        .to_string();
    if answer.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(reason)
    } else {
        Err(format!("the archive refused it: {reason}"))
    }
}

fn post_receive(cfg: &HookConfig, secret: &[u8], input: &[u8]) -> Result<(), String> {
    let (place, _) = here(cfg)?;
    if !matches!(place, Place::Repository(_)) {
        return Ok(());
    }
    let repo_id = repo_id_from_env()?;
    let body = json!({
        "repository": { "id": repo_id },
        "push_key": push_key(repo_id, input),
        "push_lines": line_hashes(input),
    });
    post_signed(cfg, secret, "/hooks/settled", &body, SETTLE_TIMEOUT).map(|_| ())
}

/// The object `name` points at now, exactly (no prefix matching), or `None`.
fn current_values(git: &Git, names: &[&str]) -> Result<HashMap<String, String>, String> {
    if names.is_empty() {
        return Ok(HashMap::new());
    }
    // The namespaces the names are in, listed once (never the names on the
    // command line: thousands of long names would not fit), then the exact
    // names looked up.
    let mut prefixes: Vec<&str> = names
        .iter()
        .map(|n| match n.match_indices('/').nth(1) {
            Some((i, _)) => n.get(..=i).unwrap_or(n),
            None => n,
        })
        .collect();
    prefixes.sort_unstable();
    prefixes.dedup();
    let mut args = vec!["for-each-ref", "--format=%(refname) %(objectname)"];
    args.extend(prefixes);
    let out = git
        .run_text(&args)
        .map_err(|e| format!("reading the refs this change names: {e}"))?;
    let wanted: HashSet<&str> = names.iter().copied().collect();
    Ok(out
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(n, _)| wanted.contains(n))
        .map(|(n, oid)| (n.to_string(), oid.to_string()))
        .collect())
}

/// Should the update `old -> new` of `name` keep `old` (now `cur`)?
fn needs_retaining(git: &Git, cur: &str, new: &str) -> Result<bool, String> {
    if cur == new {
        return Ok(false);
    }
    if new == ZERO_OID {
        return Ok(true);
    }
    let kind = git
        .run_text(&["cat-file", "-t", cur])
        .map_err(|e| format!("reading {cur}: {e}"))?;
    if kind != "commit" {
        // A moved tag (or a ref to a tag object): keep the old object.
        return Ok(true);
    }
    let out = git
        .run_raw_capped(&["merge-base", "--is-ancestor", cur, new], None, 4096)
        .map_err(|e| format!("comparing {cur} and {new}: {e}"))?;
    match out.code {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => Err(format!("comparing {cur} and {new}: {}", out.stderr.trim())),
    }
}

fn reference_transaction(cfg: &HookConfig, phase: &str, input: &[u8]) -> Result<(), String> {
    if phase != "prepared" {
        return Ok(());
    }
    let (place, dir) = here(cfg)?;
    if !matches!(place, Place::Repository(_)) {
        return Ok(());
    }
    let text = std::str::from_utf8(input).map_err(|_| "ref updates are not text".to_string())?;
    // Refused here, the transaction is aborted: no ref change, the forge's
    // own included, takes the repository past what its archive holds.
    admission::ref_limit_holds(&dir, text)?;
    // Inside a push Gitea names the pusher (its `receive-pack`, whose
    // `pre-receive` admitted the new objects); its own changes do not.
    let pushed = ["GITEA_PUSHER_ID", "GITEA_PUSHER_NAME"]
        .iter()
        .any(|k| std::env::var(k).is_ok_and(|v| !v.is_empty()));
    admission::forge_updates_hold(&dir, text, pushed)?;
    let git = Git::new(&dir).with_deadline(GIT_STEP);
    // The current values of every ref the transaction names without an
    // expected old value, read once (one Git process, not one per ref).
    let mut unknown_old: Vec<&str> = Vec::new();
    let mut lines = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let mut it = line.split_whitespace();
        let (Some(old), Some(new), Some(name)) = (it.next(), it.next(), it.next()) else {
            return Err(format!("malformed ref update {line:?}"));
        };
        // The archive's own refs, the forge's pull-request refs (rewritten
        // without this hook anyway) and symbolic HEAD updates are not kept.
        if name.starts_with(RETAINED_PREFIX)
            || name.starts_with(INTERNAL_PREFIX)
            || name.starts_with("refs/pull/")
            || !name.starts_with("refs/")
        {
            continue;
        }
        if old == ZERO_OID {
            unknown_old.push(name);
        }
        lines.push((old, new, name));
    }
    let current = current_values(&git, &unknown_old)?;
    // What loses its last ref here is kept, each object once, in one
    // transaction.
    let mut keep: BTreeSet<String> = BTreeSet::new();
    for (old, new, name) in lines {
        let cur = if old == ZERO_OID {
            // No expected old value (a creation, or an update forced without
            // one): only a read that finds nothing is a creation.
            match current.get(name) {
                Some(c) => c.clone(),
                None => continue,
            }
        } else {
            old.to_string()
        };
        if keep.contains(&cur) || !needs_retaining(&git, &cur, new)? {
            continue;
        }
        keep.insert(cur);
    }
    if keep.is_empty() {
        return Ok(());
    }
    let mut batch = String::new();
    for cur in &keep {
        batch.push_str(&format!("update {RETAINED_PREFIX}{cur} {cur}\n"));
    }
    git.run_bytes(&["update-ref", "--stdin"], Some(batch.as_bytes()))
        .map_err(|e| format!("keeping what this change drops: {e}"))?;
    Ok(())
}

/// Run hook `args` (`<name> --config FILE [phase]`); the process exit code.
/// Messages go to standard error, which Git shows the pusher as `remote:`.
#[must_use]
pub fn main(args: &[String]) -> i32 {
    let say = |msg: &str| eprintln!("autonomi-forge: {msg}");
    let (Some(name), Some(flag), Some(config)) = (args.first(), args.get(1), args.get(2)) else {
        say("usage: forge-server hook <pre-receive|post-receive|reference-transaction> --config FILE [phase]");
        return 2;
    };
    if flag != "--config" {
        say("usage: forge-server hook <name> --config FILE");
        return 2;
    }
    let (cfg, secret) = match read_config(config) {
        Ok(c) => c,
        Err(e) => {
            say(&format!("refusing: {e}"));
            return 1;
        }
    };
    let input = match read_stdin() {
        Ok(i) => i,
        Err(e) => {
            say(&format!("refusing: {e}"));
            return 1;
        }
    };
    match name.as_str() {
        "pre-receive" => match pre_receive(&cfg, &secret, &input) {
            Ok(reason) if reason.is_empty() => 0,
            Ok(reason) => {
                say(&format!("archive: {reason}"));
                0
            }
            Err(why) => {
                say(&format!("refusing the push: {}", why.replace('\n', " ")));
                1
            }
        },
        "post-receive" => {
            if let Err(why) = post_receive(&cfg, &secret, &input) {
                // Too late to refuse: the archiver's reconciler archives it.
                say(&format!("the archiver was not told about this push ({why}); it archives it at its next pass"));
            }
            0
        }
        "reference-transaction" => {
            let phase = args.get(3).map(String::as_str).unwrap_or_default();
            match reference_transaction(&cfg, phase, &input) {
                Ok(()) => 0,
                Err(why) => {
                    say(&format!(
                        "refusing the ref update: history it drops could not be kept ({why})"
                    ));
                    1
                }
            }
        }
        other => {
            say(&format!("unknown hook {other}"));
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use serde_json::json;

    use forge_archive::fixtures::{build_demo, DemoStage};
    use forge_archive::git::Git;
    use forge_archive::scratch::fresh_dir;

    use super::{
        check_policy, current_values, needs_retaining, place_of, post_signed, push_key, HookConfig,
        Place, UNANSWERED, UNREACHABLE,
    };
    use crate::admission::{Update, ZERO_OID};

    fn upd(name: &str) -> Update {
        Update {
            old: ZERO_OID.to_string(),
            new: "1111111111111111111111111111111111111111".to_string(),
            name: name.to_string(),
        }
    }

    #[test]
    fn hooks_act_only_in_hosted_repositories() {
        let root = Path::new("/srv/repos");
        assert_eq!(
            place_of(root, Path::new("/srv/repos/alice/demo.git")),
            Place::Repository("alice/demo".to_string())
        );
        assert_eq!(
            place_of(root, Path::new("/srv/repos/alice/demo.wiki.git")),
            Place::Wiki("alice/demo".to_string())
        );
        for other in [
            "/srv/tmp/local-repo/pull.git123",
            "/srv/repos/alice",
            "/srv/repos/alice/x/y.git",
            "/srv/repos/.tmp/y.git",
            "/srv/repos/alice/.git",
            "/elsewhere/alice/demo.git",
        ] {
            assert_eq!(
                place_of(root, Path::new(other)),
                Place::Elsewhere,
                "{other}"
            );
        }
    }

    #[test]
    fn the_policy_keeps_pushes_to_what_the_archive_stores() {
        assert_eq!(
            check_policy(&[
                upd("refs/heads/main"),
                upd("refs/tags/v1"),
                upd("refs/notes/commits")
            ]),
            Ok(())
        );
        for refused in [
            "refs/retained/abc",
            "refs/archive/tips/x",
            "refs/for/main",
            "refs/pull/1/head",
            "refs/meta/config",
            "refs/heads/bad..name",
            "HEAD",
        ] {
            assert!(check_policy(&[upd(refused)]).is_err(), "{refused}");
        }
    }

    /// A mirror push (`git push --mirror` from a GitHub mirror, or a re-sync
    /// that deletes the archive's retained refs) is refused with what to push
    /// instead, and the refusal counts the pull-request refs it carries.
    #[test]
    fn mirror_pushes_are_refused_with_the_refspecs_to_use_instead() {
        let mut mirror = vec![upd("refs/heads/main"), upd("refs/tags/v1")];
        mirror.extend((1..=3).map(|n| upd(&format!("refs/pull/{n}/head"))));
        let why = check_policy(&mirror).err().unwrap_or_default();
        assert!(
            why.starts_with("refs/pull/1/head and 2 more refs/pull/* refs:"),
            "{why}"
        );
        assert!(why.contains("nothing in this push was accepted"), "{why}");
        assert!(
            why.contains(
                "'refs/heads/*:refs/heads/*' 'refs/tags/*:refs/tags/*' 'refs/notes/*:refs/notes/*'"
            ),
            "{why}"
        );

        let deleting = Update {
            old: "1111111111111111111111111111111111111111".to_string(),
            new: ZERO_OID.to_string(),
            name: "refs/retained/1111111111111111111111111111111111111111".to_string(),
        };
        let why = check_policy(&[upd("refs/heads/main"), deleting])
            .err()
            .unwrap_or_default();
        assert!(why.contains("cannot be deleted"), "{why}");
        assert!(why.contains("git push --mirror"), "{why}");
        assert!(why.contains("'refs/heads/*:refs/heads/*'"), "{why}");
        assert!(
            why.contains("keep every other refspec you imported with"),
            "a re-sync that prunes must not drop imported pull-request heads: {why}"
        );

        let why = check_policy(&[upd("refs/backup/old")])
            .err()
            .unwrap_or_default();
        assert!(
            why.contains("only branches (refs/heads/), tags (refs/tags/) and notes (refs/notes/)"),
            "{why}"
        );
        assert!(!why.contains("ASCII"), "{why}");
        let why = check_policy(&[upd("refs/heads/caf\u{e9}")])
            .err()
            .unwrap_or_default();
        assert!(why.contains("ASCII"), "{why}");
    }

    /// An archiver that accepts the connection but never answers is told
    /// apart from one that cannot be reached: the pusher is told to try again,
    /// not that the archiver is down.
    #[test]
    fn a_silent_archiver_is_not_reported_as_down() {
        let cfg = |port: u16| HookConfig {
            archiver: format!("http://127.0.0.1:{port}"),
            secret_file: PathBuf::new(),
            repo_root: PathBuf::new(),
        };
        let silent = TcpListener::bind("127.0.0.1:0").ok();
        let port = silent
            .as_ref()
            .and_then(|l| l.local_addr().ok())
            .map(|a| a.port())
            .unwrap_or_default();
        assert!(port > 0, "a local listener");
        let slow = post_signed(&cfg(port), b"k", "/x", &json!({}), Duration::from_secs(1))
            .err()
            .unwrap_or_default();
        assert!(slow.starts_with(UNANSWERED), "{slow}");
        drop(silent);
        let down = post_signed(&cfg(port), b"k", "/x", &json!({}), Duration::from_secs(1))
            .err()
            .unwrap_or_default();
        assert!(down.starts_with(UNREACHABLE), "{down}");
    }

    #[test]
    fn line_hashes_ignore_blank_lines_and_padding() {
        use super::line_hashes;
        let a = line_hashes(b"x y refs/heads/a\n\nz w refs/heads/b\n");
        assert_eq!(a.len(), 2);
        assert_eq!(line_hashes(b"x y refs/heads/a \n").first(), a.first());
    }

    #[test]
    fn a_push_key_binds_repository_and_updates() {
        let a = push_key(1, b"x y refs/heads/main\n");
        assert_eq!(a, push_key(1, b"x y refs/heads/main\n"));
        assert_ne!(a, push_key(2, b"x y refs/heads/main\n"));
        assert_ne!(a, push_key(1, b"x z refs/heads/main\n"));
        assert_eq!(a.len(), 64);
    }

    /// The demo fixture's `main` tip, its parent, and the `v1.0` tag object.
    fn demo_repo(label: &str) -> Result<(Git, String, String, String), String> {
        let dir = fresh_dir(label).join("src");
        build_demo(&dir, DemoStage::One).map_err(|e| format!("fixture: {e}"))?;
        let git = Git::new(&dir);
        let rev = |r: &str| {
            git.run_text(&["rev-parse", r])
                .map(|s| s.trim().to_string())
                .map_err(|e| format!("{r}: {e}"))
        };
        let (tip, parent, tag) = (rev("main")?, rev("main~1")?, rev("refs/tags/v1.0")?);
        Ok((git, tip, parent, tag))
    }

    #[test]
    fn rewinds_deletions_and_moved_tags_are_kept_and_fast_forwards_are_not() -> Result<(), String> {
        let (git, tip, parent, tag) = demo_repo("hook-retain")?;
        let keeps = |cur: &str, new: &str| needs_retaining(&git, cur, new);
        assert_eq!(keeps(&parent, &tip), Ok(false), "a fast-forward");
        assert_eq!(keeps(&tip, &tip), Ok(false), "no change");
        assert_eq!(keeps(&tip, &parent), Ok(true), "a rewind");
        assert_eq!(keeps(&tip, ZERO_OID), Ok(true), "a deletion");
        assert_eq!(keeps(&tag, &tip), Ok(true), "a moved tag");
        Ok(())
    }

    #[test]
    fn an_unknown_object_type_or_ancestry_aborts_the_update() -> Result<(), String> {
        let (git, tip, _, _) = demo_repo("hook-unknown")?;
        let missing = "1111111111111111111111111111111111111111";
        // The current value cannot be read: its type is unknown.
        assert!(needs_retaining(&git, missing, &tip).is_err());
        // A commit compared with an object the repository does not hold.
        assert!(needs_retaining(&git, &tip, missing).is_err());
        Ok(())
    }

    #[test]
    fn a_failed_lookup_aborts_the_update() -> Result<(), String> {
        // Reading the refs fails (a repository Git cannot open): nothing
        // counts as a creation, and the update is refused.
        let broken = fresh_dir("hook-lookup").join("broken");
        std::fs::create_dir_all(&broken).map_err(|e| e.to_string())?;
        std::fs::write(broken.join(".git"), "gitdir: does-not-exist\n")
            .map_err(|e| e.to_string())?;
        let git = Git::new(&broken);
        assert!(current_values(&git, &["refs/heads/main"]).is_err());
        // In a repository, a missing ref is a creation and an existing one is read.
        let (git, tip, _, _) = demo_repo("hook-lookup-ok")?;
        let found = current_values(&git, &["refs/heads/main", "refs/heads/none"])?;
        assert_eq!(found.get("refs/heads/main"), Some(&tip));
        assert!(!found.contains_key("refs/heads/none"));
        Ok(())
    }
}
