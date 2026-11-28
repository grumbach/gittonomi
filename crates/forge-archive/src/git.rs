//! Scrubbed `git` subprocess runner.
//!
//! Every invocation starts from an empty environment plus a fixed set of
//! variables and `-c` overrides, so user/system config (signing, hooks, autocrlf,
//! pack threads) can never change the bytes we produce.

use std::io::{Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Errors from running `git`.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    /// The process could not be started or its pipes failed.
    #[error("cannot run git {args}: {source}")]
    Spawn {
        /// Arguments that were attempted.
        args: String,
        /// Underlying IO error.
        source: std::io::Error,
    },
    /// Git ran and exited unsuccessfully.
    #[error("git {args} failed ({status}): {stderr}")]
    Failed {
        /// Arguments that were run.
        args: String,
        /// Exit status text.
        status: String,
        /// Captured stderr.
        stderr: String,
    },
    /// Output was not what the caller expected.
    #[error("unexpected git output for {args}: {detail}")]
    Parse {
        /// Arguments that were run.
        args: String,
        /// What was wrong.
        detail: String,
    },
    /// A resource limit stopped the process (output cap, file size, deadline).
    #[error("git {args} stopped by a limit: {detail}")]
    Limit {
        /// Arguments that were run.
        args: String,
        /// Which limit.
        detail: String,
    },
    /// Filesystem error while preparing a repository.
    #[error("io error at {path}: {source}")]
    Io {
        /// Path involved.
        path: PathBuf,
        /// Underlying IO error.
        source: std::io::Error,
    },
}

/// Fixed identity used for fixtures and synthetic commits.
pub const FIXTURE_NAME: &str = "Fixture Author";
/// Fixed e-mail used for fixtures (reserved `.invalid` TLD).
pub const FIXTURE_EMAIL: &str = "fixture@example.invalid";

const CONFIG_OVERRIDES: &[&str] = &[
    "-c",
    "core.autocrlf=false",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "init.defaultBranch=main",
    "-c",
    "pack.threads=1",
    // Stream blobs over 16 MiB instead of inflating them in memory (fetch,
    // index-pack, pack-objects; inherited by child git processes).
    "-c",
    "core.bigFileThreshold=16m",
    "-c",
    "gc.auto=0",
    "-c",
    "commit.gpgsign=false",
    "-c",
    "tag.gpgsign=false",
    "-c",
    "advice.detachedHead=false",
    "-c",
    "protocol.file.allow=always",
];

/// Kill a whole process group (`kill -KILL -<pgid>`); best effort.
fn kill_group(pgid: u32) {
    let _ = Command::new("/bin/kill")
        .arg("-KILL")
        .arg(format!("-{pgid}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// SIGXFSZ: the process wrote past RLIMIT_FSIZE.
const SIGXFSZ: i32 = 25;

/// Output of a git run that is allowed to exit non-zero.
#[derive(Debug)]
pub struct RawOutput {
    /// Exit code, if the process exited normally.
    pub code: Option<i32>,
    /// Captured stdout.
    pub stdout: Vec<u8>,
    /// Captured stderr (lossy UTF-8).
    pub stderr: String,
    /// Which limit stopped the process, if any.
    pub limited: Option<String>,
}

/// A git runner bound to one working directory (repository or parent).
#[derive(Clone)]
pub struct Git {
    dir: PathBuf,
    env: Vec<(String, String)>,
    /// `core.hooksPath` for every command; `None` disables hooks (/dev/null).
    hooks_path: Option<String>,
    max_file_bytes: Option<u64>,
    deadline: Option<Duration>,
    peak_rss: Option<Arc<AtomicU64>>,
}

impl std::fmt::Debug for Git {
    /// Environment values are never printed: they can carry credentials
    /// (`with_secret_config`).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let keys: Vec<&str> = self.env.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("Git")
            .field("dir", &self.dir)
            .field("env_keys", &keys)
            .field("max_file_bytes", &self.max_file_bytes)
            .field("deadline", &self.deadline)
            .finish_non_exhaustive()
    }
}

impl Git {
    /// Runner for `dir`.
    #[must_use]
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            env: Vec::new(),
            hooks_path: None,
            max_file_bytes: None,
            deadline: None,
            peak_rss: None,
        }
    }

    /// Same runner, measuring each git process's peak RSS with `/usr/bin/time -l`.
    /// The maximum seen by this runner and its clones is [`Git::max_peak_rss`].
    #[must_use]
    pub fn with_peak_rss(mut self) -> Self {
        self.peak_rss = Some(Arc::new(AtomicU64::new(0)));
        self
    }

    /// Largest peak RSS (bytes) measured so far, if measuring.
    #[must_use]
    pub fn max_peak_rss(&self) -> Option<u64> {
        self.peak_rss.as_ref().map(|p| p.load(Ordering::Relaxed))
    }

    /// Same runner with RLIMIT_FSIZE applied to git (via `ulimit -f`).
    #[must_use]
    pub fn with_max_file_bytes(mut self, bytes: u64) -> Self {
        self.max_file_bytes = Some(bytes);
        self
    }

    /// Whether a deadline is set.
    #[must_use]
    pub fn has_deadline(&self) -> bool {
        self.deadline.is_some()
    }

    /// Same runner with a wall-clock deadline (the process is killed after it).
    #[must_use]
    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = Some(deadline);
        self
    }

    /// Directory this runner operates on.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Same runner with one config value passed through the environment
    /// (`GIT_CONFIG_COUNT`/`KEY_n`/`VALUE_n`), so it never appears in argv or in
    /// error messages. Used for credentials.
    #[must_use]
    pub fn with_secret_config(mut self, key: &str, value: &str) -> Self {
        let n = self
            .env
            .iter()
            .filter(|(k, _)| k.starts_with("GIT_CONFIG_KEY_"))
            .count();
        self.env.retain(|(k, _)| k != "GIT_CONFIG_COUNT");
        self.env
            .push((format!("GIT_CONFIG_KEY_{n}"), key.to_string()));
        self.env
            .push((format!("GIT_CONFIG_VALUE_{n}"), value.to_string()));
        self.env
            .push(("GIT_CONFIG_COUNT".to_string(), (n + 1).to_string()));
        self
    }

    /// Same runner with an extra environment variable.
    #[must_use]
    pub fn with_env(mut self, key: &str, value: &str) -> Self {
        self.env.push((key.to_string(), value.to_string()));
        self
    }

    /// Same runner running the hooks in `dir` (`core.hooksPath`; inherited by
    /// the git processes it starts, such as `http-backend`'s receive-pack).
    /// Without it, every hook is disabled (`core.hooksPath=/dev/null`).
    #[must_use]
    pub fn with_hooks_path(mut self, dir: &Path) -> Self {
        self.hooks_path = Some(dir.display().to_string());
        self
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = if self.peak_rss.is_some() {
            let mut c = Command::new("/usr/bin/time");
            c.arg("-l");
            c
        } else {
            match self.max_file_bytes {
                Some(_) => Command::new("/bin/bash"),
                None => Command::new("git"),
            }
        };
        match (self.peak_rss.is_some(), self.max_file_bytes) {
            // bash (non-POSIX mode) counts `ulimit -f` in 1024-byte blocks.
            (measured, Some(bytes)) => {
                if measured {
                    cmd.arg("/bin/bash");
                }
                cmd.arg("-c")
                    .arg("ulimit -f \"$0\" && exec git \"$@\"")
                    // Round down: the limit may never exceed the allowance.
                    .arg((bytes / 1024).to_string());
            }
            (true, None) => {
                cmd.arg("git");
            }
            (false, None) => {}
        }
        cmd.env_clear();
        if let Some(path) = std::env::var_os("PATH") {
            cmd.env("PATH", path);
        }
        cmd.env("HOME", &self.dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", FIXTURE_NAME)
            .env("GIT_AUTHOR_EMAIL", FIXTURE_EMAIL)
            .env("GIT_COMMITTER_NAME", FIXTURE_NAME)
            .env("GIT_COMMITTER_EMAIL", FIXTURE_EMAIL)
            .env("LC_ALL", "C")
            .env("TZ", "UTC");
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        cmd.arg("-C").arg(&self.dir);
        for item in CONFIG_OVERRIDES {
            match &self.hooks_path {
                Some(dir) if item.starts_with("core.hooksPath") => {
                    cmd.arg(format!("core.hooksPath={dir}"));
                }
                _ => {
                    cmd.arg(item);
                }
            }
        }
        cmd.args(args);
        cmd
    }

    /// Run and return raw output without judging the exit code.
    ///
    /// # Errors
    /// Fails only if the process cannot be spawned or piped.
    pub fn run_raw(&self, args: &[&str], stdin: Option<&[u8]>) -> Result<RawOutput, GitError> {
        self.run_limited(args, stdin, None)
    }

    /// Like [`Git::run_raw`] but kills the process group once stdout exceeds
    /// `max_stdout` (see [`RawOutput::limited`]).
    ///
    /// # Errors
    /// Fails only if the process cannot be spawned or piped.
    pub fn run_raw_capped(
        &self,
        args: &[&str],
        stdin: Option<&[u8]>,
        max_stdout: usize,
    ) -> Result<RawOutput, GitError> {
        self.run_limited(args, stdin, Some(max_stdout))
    }

    fn run_limited(
        &self,
        args: &[&str],
        stdin: Option<&[u8]>,
        max_stdout: Option<usize>,
    ) -> Result<RawOutput, GitError> {
        let joined = args.join(" ");
        let spawn_err = |source| GitError::Spawn {
            args: joined.clone(),
            source,
        };
        let mut cmd = self.command(args);
        cmd.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        // Own process group, so a deadline or cap kills git's helpers too
        // (index-pack, remote-https) and no orphan can hold our pipes open.
        cmd.process_group(0);
        let mut child = cmd.spawn().map_err(spawn_err)?;
        let pgid = child.id();
        // Feed stdin and drain stderr on threads so no pipe can deadlock.
        let writer = match (stdin, child.stdin.take()) {
            (Some(input), Some(mut pipe)) => {
                let data = input.to_vec();
                // A git that exits early closes the pipe; its stderr explains why.
                Some(std::thread::spawn(move || {
                    let _ = pipe.write_all(&data);
                }))
            }
            _ => None,
        };
        let stderr_reader = child.stderr.take().map(|mut e| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = e.read_to_end(&mut buf);
                buf
            })
        });
        let mut stdout_pipe = child.stdout.take();
        let child = Arc::new(Mutex::new(child));
        let done = Arc::new(AtomicBool::new(false));
        let timed_out = Arc::new(AtomicBool::new(false));
        // Set under the child's lock when git is reaped.
        let reaped = Arc::new(AtomicBool::new(false));
        let watchdog = self.deadline.map(|deadline| {
            let (child, done, timed_out, reaped) = (
                Arc::clone(&child),
                Arc::clone(&done),
                Arc::clone(&timed_out),
                Arc::clone(&reaped),
            );
            std::thread::spawn(move || {
                let start = Instant::now();
                while !done.load(Ordering::Relaxed) {
                    if start.elapsed() > deadline {
                        timed_out.store(true, Ordering::Relaxed);
                        // Decided under the lock the runner reaps under: the
                        // group id is ours while git is unreaped, or while a
                        // member still holds stderr open; otherwise nothing
                        // of the group is left to signal.
                        // Git is reaped only after its pipes are drained, so
                        // while it is unreaped (a zombie at worst) its group
                        // id is reserved; once reaped, nothing is signalled.
                        if let Ok(mut c) = child.lock() {
                            if !reaped.load(Ordering::Relaxed) {
                                kill_group(pgid);
                                let _ = c.kill();
                            }
                        }
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            })
        });
        let mut stdout = Vec::new();
        let mut over_cap = false;
        if let Some(pipe) = stdout_pipe.as_mut() {
            let mut chunk = [0u8; 64 * 1024];
            loop {
                let n = pipe.read(&mut chunk).map_err(spawn_err)?;
                if n == 0 {
                    break;
                }
                stdout.extend_from_slice(chunk.get(..n).unwrap_or_default());
                if max_stdout.is_some_and(|cap| stdout.len() > cap) {
                    over_cap = true;
                    kill_group(pgid);
                    break;
                }
            }
        }
        drop(stdout_pipe);
        // Drain the pipes before reaping git: until it is reaped (a zombie
        // at worst) its group id stays reserved, so the watchdog can still
        // kill the whole group, e.g. a helper that keeps stderr open.
        if let Some(w) = writer {
            let _ = w.join();
        }
        let stderr = stderr_reader
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        // Poll instead of a blocking wait, so the watchdog can always take the lock.
        let status = loop {
            let polled = match child.lock() {
                Ok(mut c) => {
                    let polled = c.try_wait().map_err(spawn_err)?;
                    if polled.is_some() {
                        reaped.store(true, Ordering::Relaxed);
                    }
                    polled
                }
                Err(_) => {
                    return Err(GitError::Parse {
                        args: joined,
                        detail: "child lock poisoned".to_string(),
                    })
                }
            };
            match polled {
                Some(status) => break status,
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        done.store(true, Ordering::Relaxed);
        if let Some(w) = watchdog {
            let _ = w.join();
        }
        if let Some(peak) = &self.peak_rss {
            let text = String::from_utf8_lossy(&stderr);
            let rss = text
                .lines()
                .find(|l| l.contains("maximum resident set size"))
                .and_then(|l| l.split_whitespace().next())
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or(0);
            peak.fetch_max(rss, Ordering::Relaxed);
        }
        let limited = if over_cap {
            Some(format!(
                "stdout exceeded {} bytes",
                max_stdout.unwrap_or_default()
            ))
        } else if timed_out.load(Ordering::Relaxed) {
            Some(format!(
                "deadline {:?} exceeded",
                self.deadline.unwrap_or_default()
            ))
        } else if status.signal() == Some(SIGXFSZ) {
            Some(format!(
                "file size limit {} bytes",
                self.max_file_bytes.unwrap_or_default()
            ))
        } else {
            None
        };
        Ok(RawOutput {
            code: status.code(),
            stdout,
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            limited,
        })
    }

    fn judge(args: &[&str], out: RawOutput) -> Result<Vec<u8>, GitError> {
        if let Some(detail) = out.limited {
            return Err(GitError::Limit {
                args: args.join(" "),
                detail,
            });
        }
        if out.code == Some(0) {
            Ok(out.stdout)
        } else {
            Err(GitError::Failed {
                args: args.join(" "),
                status: out
                    .code
                    .map_or_else(|| "signal".to_string(), |c| format!("exit {c}")),
                stderr: out.stderr.trim().to_string(),
            })
        }
    }

    /// Run, require success, return stdout bytes.
    ///
    /// # Errors
    /// [`GitError::Failed`] on non-zero exit, [`GitError::Limit`] if a limit fired.
    pub fn run_bytes(&self, args: &[&str], stdin: Option<&[u8]>) -> Result<Vec<u8>, GitError> {
        let out = self.run_limited(args, stdin, None)?;
        Self::judge(args, out)
    }

    /// Like [`Git::run_bytes`] but kills the process once stdout exceeds `max_stdout`.
    ///
    /// # Errors
    /// [`GitError::Limit`] on overflow, otherwise as [`Git::run_bytes`].
    pub fn run_bytes_capped(
        &self,
        args: &[&str],
        stdin: Option<&[u8]>,
        max_stdout: usize,
    ) -> Result<Vec<u8>, GitError> {
        let out = self.run_limited(args, stdin, Some(max_stdout))?;
        Self::judge(args, out)
    }

    /// Run with `stdin`, require success, return trimmed stdout text.
    ///
    /// # Errors
    /// As [`Git::run_text`].
    pub fn run_text_stdin(&self, args: &[&str], stdin: &[u8]) -> Result<String, GitError> {
        let bytes = self.run_bytes(args, Some(stdin))?;
        String::from_utf8(bytes)
            .map(|s| s.trim_end().to_string())
            .map_err(|e| GitError::Parse {
                args: args.join(" "),
                detail: e.to_string(),
            })
    }

    /// Run, require success, return trimmed stdout text.
    ///
    /// # Errors
    /// [`GitError::Failed`] on non-zero exit, [`GitError::Parse`] on non-UTF-8.
    pub fn run_text(&self, args: &[&str]) -> Result<String, GitError> {
        let bytes = self.run_bytes(args, None)?;
        String::from_utf8(bytes)
            .map(|s| s.trim_end().to_string())
            .map_err(|e| GitError::Parse {
                args: args.join(" "),
                detail: e.to_string(),
            })
    }

    /// All refs as sorted `(refname, oid)` pairs (excluding HEAD).
    ///
    /// # Errors
    /// Propagates git failures and malformed lines.
    pub fn refs(&self) -> Result<Vec<(String, String)>, GitError> {
        let text = self.run_text(&["for-each-ref", "--format=%(refname) %(objectname)"])?;
        let mut out = Vec::new();
        for line in text.lines().filter(|l| !l.is_empty()) {
            match line.split_once(' ') {
                Some((name, oid)) => out.push((name.to_string(), oid.to_string())),
                None => {
                    return Err(GitError::Parse {
                        args: "for-each-ref".to_string(),
                        detail: format!("bad line {line:?}"),
                    })
                }
            }
        }
        out.sort();
        Ok(out)
    }

    /// Symbolic target of HEAD (e.g. `refs/heads/main`), if HEAD is symbolic.
    ///
    /// # Errors
    /// Propagates spawn failures.
    pub fn head_symref(&self) -> Result<Option<String>, GitError> {
        let out = self.run_raw(&["symbolic-ref", "-q", "HEAD"], None)?;
        if out.code == Some(0) {
            Ok(Some(
                String::from_utf8_lossy(&out.stdout).trim().to_string(),
            ))
        } else {
            Ok(None)
        }
    }

    /// Object type of a revision (`commit`, `tag`, `tree`, `blob`).
    ///
    /// # Errors
    /// Propagates git failures.
    pub fn cat_type(&self, rev: &str) -> Result<String, GitError> {
        self.run_text(&["cat-file", "-t", rev])
    }

    /// Whether `ancestor` is an ancestor of `descendant`.
    ///
    /// # Errors
    /// Fails if git cannot decide (bad revisions).
    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool, GitError> {
        let args = ["merge-base", "--is-ancestor", ancestor, descendant];
        let out = self.run_raw(&args, None)?;
        match out.code {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            other => Err(GitError::Failed {
                args: args.join(" "),
                status: format!("{other:?}"),
                stderr: out.stderr,
            }),
        }
    }
}
