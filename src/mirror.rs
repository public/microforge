//! Mirroring repos to external git remotes (mf-msg): `[mirror]` / `[[mirror]]` in mf.toml
//! names a repo, its remote URL, the refs to push, how often, and (when the remote needs one)
//! an https credential file. mf serve pushes on the schedule; a merge can push at once with
//! `on_merge = true` (try-lock: a push already running skips it, and the schedule retries).
//! Each push is bounded (`timeout_seconds`, default 300): git runs in its own process group and
//! is killed at the limit, with HTTP low-speed and SSH connect limits set too. A failure is
//! logged and kept in mf.db (`mf mirror status`), and the owner is told (notify.toml / `[wake]
//! owners`); the next interval retries it.
//!
//! The credential is a token in a file (e.g. a wicket secret under /run/secrets), only ever
//! sent over https. It is never in a URL, mf.toml or a log: git receives it through a
//! short-lived credential helper script that reads the file itself, and any output is redacted
//! before it is stored or printed.

use crate::config::Root;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// How often `mf serve` checks the mirror schedule; one interval is minutes, so this only bounds
/// how late a due push can start.
const TICK: Duration = Duration::from_secs(15);
/// The smallest schedule (`every_minutes`).
pub const MIN_EVERY_MINUTES: u64 = 1;
/// Default schedule when `every_minutes` is omitted.
pub const DEFAULT_EVERY_MINUTES: u64 = 15;
/// Default refs when `refs` is omitted: main and tags, the safe public mirror.
pub const DEFAULT_REFS: &[&str] = &["main", "tags"];
/// Default maximum duration of one `git push`, seconds.
pub const DEFAULT_PUSH_TIMEOUT_SECONDS: u64 = 300;
/// The lock file in the data root serialising pushes across threads and processes.
pub const LOCK_FILE: &str = "mirror.lock";

/// One `[[mirror]]` entry (or a `[mirror.<repo>]` entry).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MirrorEntry {
    /// The repo on this mf server.
    pub repo: String,
    /// The git remote URL (`https://`, `ssh://`, `git://`, `file://` or a local path). No
    /// credentials may appear in it; use `credential_file` for a token.
    pub url: String,
    /// Which refs to push: aliases `main`, `branches`, `tags`, `notes` (CI and review notes),
    /// `audit`, `dolt`, `ci`, `reviews`, or ref names / globs (`refs/heads/main`, `refs/mf/*`).
    #[serde(default = "default_refs")]
    pub refs: Vec<String>,
    /// How often the schedule pushes (minutes).
    #[serde(default = "default_every_minutes")]
    pub every_minutes: u64,
    /// A file holding the token (trimmed of trailing newline), read by a temporary git
    /// credential helper; never the URL or this config. Only with an `https://` URL: the token
    /// must never travel in the clear.
    #[serde(default)]
    pub credential_file: Option<PathBuf>,
    /// HTTPS username the credential helper answers with (default `x-access-token`).
    #[serde(default)]
    pub username: Option<String>,
    /// Push right after a merge lands on main, as well as on the schedule. If another push
    /// already holds the mirror lock, this skips the merge-time push and the schedule retries.
    #[serde(default)]
    pub on_merge: bool,
    /// Maximum seconds one `git push` may run before its process group is killed (default 300).
    #[serde(default = "default_timeout_seconds")]
    pub timeout_seconds: u64,
}

fn default_refs() -> Vec<String> {
    DEFAULT_REFS.iter().map(|s| s.to_string()).collect()
}
fn default_every_minutes() -> u64 {
    DEFAULT_EVERY_MINUTES
}
fn default_timeout_seconds() -> u64 {
    DEFAULT_PUSH_TIMEOUT_SECONDS
}

impl MirrorEntry {
    /// A stable id for this mirror's row in mf.db: repo + URL, hashed.
    pub fn id(&self) -> String {
        let h = Sha256::digest(format!("{}\0{}", self.repo, self.url).as_bytes());
        hex::encode(&h[..8])
    }

    /// Checks the entry before it can run: URL and credential hygiene, schedule, refs.
    pub fn validate(&self) -> Result<()> {
        if self.repo.trim().is_empty() || self.repo.trim() != self.repo {
            bail!("mirror: repo must be a repo name");
        }
        check_url(&self.url)?;
        if self.credential_file.is_some() && !self.url.starts_with("https://") {
            bail!("mirror {}: credential_file needs an https:// URL (a token must never travel in the clear)", self.repo);
        }
        if self.timeout_seconds == 0 {
            bail!("mirror {}: timeout_seconds must be at least 1", self.repo);
        }
        if self.every_minutes < MIN_EVERY_MINUTES {
            bail!("mirror {}: every_minutes must be at least {MIN_EVERY_MINUTES}", self.repo);
        }
        if self.refs.is_empty() {
            bail!("mirror {}: refs must name at least one ref", self.repo);
        }
        if self.username.as_deref().is_some_and(|u| u.trim().is_empty() || u.contains('\n')) {
            bail!("mirror {}: username must be one non-empty line", self.repo);
        }
        Ok(())
    }
}

/// Refuses a remote URL carrying credentials: `scheme://user:token@host` (the token would be in
/// config, process arguments and logs). SSH's `git@host:path` has no URL userinfo form we parse
/// here; HTTP(S) remotes use `credential_file`.
pub fn check_url(url: &str) -> Result<()> {
    if url.is_empty() || url.trim() != url || url.starts_with('-') || url.chars().any(|c| c.is_control()) {
        bail!("mirror: remote URL is empty, has whitespace/control characters or starts with '-'");
    }
    if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "https" | "http" | "ssh" | "git" | "file") {
            bail!("mirror: remote URL scheme {scheme:?} is not one of https, http, ssh, git, file");
        }
        let authority = rest.split('/').next().unwrap_or(rest);
        if authority.contains('@') {
            bail!("mirror: remote URL must not carry credentials (user@host or user:token@host); put a token in credential_file");
        }
        if url.contains('?') || url.contains('#') {
            bail!("mirror: remote URL must not have a query or fragment (put credentials in credential_file)");
        }
    }
    Ok(())
}

impl MirrorEntry {
    /// `[mirror]` / `[[mirror]]` from mf.toml.
    pub fn load(root: &Root) -> Result<Vec<MirrorEntry>> {
        let Some(v) = crate::config::serve::optional_section(&root.config, "mirror")? else { return Ok(vec![]) };
        let entries = match v {
            toml::Value::Array(a) => a
                .into_iter()
                .enumerate()
                .map(|(i, v)| v.try_into::<MirrorEntry>().with_context(|| format!("{}: [[mirror]] #{}", root.config.display(), i + 1)))
                .collect::<Result<Vec<_>>>()?,
            toml::Value::Table(mut t) => {
                if t.contains_key("url") || t.contains_key("repo") {
                    vec![toml::Value::Table(t).try_into::<MirrorEntry>().with_context(|| format!("{}: [mirror]", root.config.display()))?]
                } else {
                    let mut out = vec![];
                    for (repo, v) in t.iter_mut() {
                        let tbl = v.as_table_mut().with_context(|| format!("{}: [mirror.{repo}] must be a table", root.config.display()))?;
                        tbl.entry("repo".to_string()).or_insert_with(|| toml::Value::String(repo.clone()));
                        out.push(v.clone().try_into::<MirrorEntry>().with_context(|| format!("{}: [mirror.{repo}]", root.config.display()))?);
                    }
                    out
                }
            }
            other => bail!("{}: [mirror] must be a table or a list of tables, not {}", root.config.display(), other.type_str()),
        };
        let mut seen = std::collections::HashSet::new();
        for e in &entries {
            e.validate().with_context(|| format!("{}: [mirror]", root.config.display()))?;
            if !seen.insert(e.id()) {
                bail!("{}: mirror {} -> {} is listed twice", root.config.display(), e.repo, e.url);
            }
        }
        Ok(entries)
    }
}

/// Whether a ref is one mf owns and may force on the mirror (server-written refs). Branches,
/// tags and Beads' refs are never forced: a diverged remote is reported, not overwritten.
pub fn mf_owns(refname: &str) -> bool {
    refname.starts_with("refs/mf/") || refname.starts_with("refs/notes/")
}

/// Simple glob: `*` matches any run of characters (including `/`).
fn wildcard(pattern: &str, s: &str) -> bool {
    let (p, s) = (pattern.as_bytes(), s.as_bytes());
    let (mut pi, mut si, mut star, mut mark) = (0usize, 0usize, None, 0usize);
    while si < s.len() {
        if pi < p.len() && (p[pi] == b'*') {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if pi < p.len() && p[pi] == s[si] {
            pi += 1;
            si += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Debug, Clone)]
enum RefPattern {
    Exact(String),
    Prefix(String),
    Glob(String),
}

fn expand_patterns(refs: &[String]) -> Result<Vec<RefPattern>> {
    let mut out = vec![];
    let mut push = |p: RefPattern| out.push(p);
    for raw in refs {
        let s = raw.trim();
        if s.is_empty() {
            bail!("mirror: empty ref in refs");
        }
        match s {
            "main" => push(RefPattern::Exact("refs/heads/main".into())),
            "branches" => push(RefPattern::Prefix("refs/heads/".into())),
            "tags" => push(RefPattern::Prefix("refs/tags/".into())),
            "notes" => {
                push(RefPattern::Prefix("refs/notes/".into()));
                push(RefPattern::Prefix("refs/mf/reviews/".into()));
            }
            "ci" => push(RefPattern::Prefix("refs/notes/ci".into())),
            "reviews" => push(RefPattern::Prefix("refs/mf/reviews/".into())),
            "audit" => push(RefPattern::Exact("refs/mf/audit".into())),
            "dolt" => push(RefPattern::Prefix("refs/dolt/".into())),
            _ if s.starts_with("refs/") => {
                if s.ends_with('/') {
                    push(RefPattern::Prefix(s.into()));
                } else if s.contains('*') {
                    push(RefPattern::Glob(s.into()));
                } else {
                    push(RefPattern::Exact(s.into()));
                }
            }
            _ if s.contains('*') => push(RefPattern::Glob(format!("refs/heads/{s}"))),
            _ => push(RefPattern::Exact(format!("refs/heads/{s}"))),
        }
    }
    Ok(out)
}

/// The refs among `all` the configured patterns select, sorted and deduplicated.
pub fn select_refs(refs: &[String], all: &[String]) -> Result<Vec<String>> {
    let patterns = expand_patterns(refs)?;
    let mut selected: Vec<String> = all
        .iter()
        .filter(|r| !r.starts_with(crate::archive::ARCHIVED_PREFIX))
        .filter(|r| {
            patterns.iter().any(|p| match p {
                RefPattern::Exact(e) => r.as_str() == e,
                RefPattern::Prefix(pre) => r.starts_with(pre),
                RefPattern::Glob(g) => wildcard(g, r),
            })
        })
        .cloned()
        .collect();
    selected.sort();
    selected.dedup();
    if selected.is_empty() {
        bail!("no refs match {:?}", refs);
    }
    Ok(selected)
}

/// The last attempt's outcome for one mirror, kept in mf.db meta as JSON.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MirrorStatus {
    pub repo: String,
    pub url: String,
    pub every_minutes: u64,
    pub refs: Vec<String>,
    /// RFC 3339 UTC of the last attempt, successful or not.
    pub last_attempt: Option<String>,
    pub last_success: Option<String>,
    pub last_error: Option<String>,
    /// Consecutive failed attempts (0 when the last attempt worked).
    pub failures: u64,
    /// Refs pushed by the last successful push.
    pub last_pushed: Vec<String>,
}

impl MirrorStatus {
    fn fresh(e: &MirrorEntry) -> MirrorStatus {
        MirrorStatus {
            repo: e.repo.clone(),
            url: e.url.clone(),
            every_minutes: e.every_minutes,
            refs: e.refs.clone(),
            last_attempt: None,
            last_success: None,
            last_error: None,
            failures: 0,
            last_pushed: vec![],
        }
    }
    pub fn text(&self) -> String {
        let mut out = format!("{} -> {} (every {}m; refs {})\n", self.repo, self.url, self.every_minutes, self.refs.join(", "));
        match (&self.last_attempt, &self.last_error) {
            (None, _) => out.push_str("  never pushed yet\n"),
            (Some(at), None) => out.push_str(&format!("  ok at {at}: pushed {} ref(s)\n", self.last_pushed.len())),
            (Some(at), Some(err)) => out.push_str(&format!("  FAILED at {at} ({} failure(s) in a row): {err}\n", self.failures)),
        }
        if let Some(ok) = &self.last_success {
            out.push_str(&format!("  last success: {ok}\n"));
        }
        out
    }
}

fn meta_key(e: &MirrorEntry) -> String {
    format!("mirror:{}", e.id())
}

fn load_status(db: &rusqlite::Connection, e: &MirrorEntry) -> Result<MirrorStatus> {
    let mut st = match crate::store::meta_get(db, &meta_key(e))? {
        Some(s) => serde_json::from_str::<MirrorStatus>(&s).with_context(|| format!("parsing mf.db meta {}", meta_key(e)))?,
        None => MirrorStatus::fresh(e),
    };
    st.repo = e.repo.clone();
    st.url = e.url.clone();
    st.every_minutes = e.every_minutes;
    st.refs = e.refs.clone();
    Ok(st)
}

fn save_status(db: &rusqlite::Connection, e: &MirrorEntry, st: &MirrorStatus) -> Result<()> {
    crate::store::meta_set(db, &meta_key(e), Some(&serde_json::to_string(st)?))
}

/// Whether this mirror is due at `now`: never attempted, or `every_minutes` since the last
/// attempt (a failed attempt counts, so it retries on the interval).
pub fn due(root: &Root, e: &MirrorEntry, now: chrono::DateTime<chrono::Utc>) -> Result<bool> {
    let c = crate::store::open(&root.dir)?;
    let st = load_status(&c, e)?;
    let Some(last) = st.last_attempt else { return Ok(true) };
    let Ok(t) = chrono::DateTime::parse_from_rfc3339(&last) else { return Ok(true) };
    Ok(now.signed_duration_since(t.with_timezone(&chrono::Utc)) >= chrono::Duration::minutes(e.every_minutes as i64))
}

/// Replace every occurrence of `secret` (and its URL-encoded form's exact token) in `s`.
fn redact(s: &str, secret: &str) -> String {
    if secret.is_empty() {
        s.to_string()
    } else {
        s.replace(secret, "***")
    }
}

/// The short-lived credential helper script: answers git's `get` from `MF_MIRROR_CREDENTIAL_FILE`
/// and `MF_MIRROR_USERNAME`; it contains no secret itself.
fn credential_helper(dir: &Path) -> Result<PathBuf> {
    let path = dir.join("git-credential-mf");
    std::fs::write(
        &path,
        b"#!/bin/sh\n[ \"$1\" = get ] || exit 0\nprintf 'username=%s\\n' \"${MF_MIRROR_USERNAME:-x-access-token}\"\nprintf 'password='\ntr -d '\\r\\n' < \"$MF_MIRROR_CREDENTIAL_FILE\"\nprintf '\\n'\n",
    )
    .with_context(|| format!("writing credential helper {}", path.display()))?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).with_context(|| format!("chmod {}", path.display()))?;
    Ok(path)
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

/// Runs a command in its own process group, with stdout/stderr captured, killing the whole
/// group after `timeout_seconds`. Returns `(status, stdout, stderr, timed_out)`. Reader threads
/// are detached if a killed child somehow kept a pipe open, so nothing can park forever.
fn run_bounded(mut cmd: Command, timeout_seconds: u64) -> Result<(std::process::ExitStatus, String, String, bool)> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::Instant;
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.process_group(0);
    let mut child = cmd.spawn()?;
    let pid = child.id() as i32;
    let mut out_pipe = child.stdout.take().expect("stdout piped");
    let mut err_pipe = child.stderr.take().expect("stderr piped");
    let (tx_out, rx_out) = mpsc::channel();
    let (tx_err, rx_err) = mpsc::channel();
    std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = out_pipe.read_to_end(&mut v);
        let _ = tx_out.send(v);
    });
    std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = err_pipe.read_to_end(&mut v);
        let _ = tx_err.send(v);
    });
    let deadline = Instant::now() + Duration::from_secs(timeout_seconds);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            Ok(None) => {
                timed_out = true;
                // The child is a process group leader (process_group(0)); signal the group.
                unsafe {
                    kill(-pid, 9);
                }
                let _ = child.kill();
                break child.wait()?;
            }
            Err(err) => return Err(err.into()),
        }
    };
    let out = rx_out.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
    let err = rx_err.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
    Ok((status, String::from_utf8_lossy(&out).into_owned(), String::from_utf8_lossy(&err).into_owned(), timed_out))
}

/// Reads `git push --porcelain` output: `<flag>\t<from>:<to>\t<summary>`. Successful flags
/// (`*` new, ` ` fast-forward, `=` up to date, `+` forced) name refs pushed; `!` is rejected and
/// refuses even if git exited zero.
fn parse_porcelain(text: &str) -> Result<Vec<String>> {
    let mut pushed = vec![];
    let mut rejected = vec![];
    for line in text.lines() {
        let mut f = line.splitn(3, '\t');
        let Some(flag) = f.next() else { continue };
        let Some(pair) = f.next() else { continue };
        match flag {
            "*" | " " | "=" | "+" => {
                if let Some((_, to)) = pair.split_once(':') {
                    pushed.push(to.to_string());
                }
            }
            "!" => rejected.push(line.to_string()),
            _ => {}
        }
    }
    if !rejected.is_empty() {
        bail!("git push was rejected: {}", rejected.join("; "));
    }
    Ok(pushed)
}

/// Runs `git push` for one entry and returns what it pushed. The secret (if any) is read from
/// its file, handed to git only through the helper, and scrubbed from any error.
fn push_entry(root: &Root, e: &MirrorEntry) -> Result<(Vec<String>, String)> {
    let repo = root.repo_path(&e.repo)?;
    if !repo.is_dir() {
        bail!("no repo {} on this server", e.repo);
    }
    // An archived repository goes nowhere (mf-lmtk).
    crate::archived_repo::refuse_write(&root.dir, &e.repo).map_err(|e| anyhow::anyhow!("{e}"))?;
    let all: Vec<String> = crate::git::refs(&repo)?.into_iter().map(|(r, _)| r).collect();
    let selected = select_refs(&e.refs, &all)?;
    let secret = match &e.credential_file {
        Some(p) => Some(
            std::fs::read_to_string(p)
                .with_context(|| format!("reading mirror credential file {}", p.display()))?
                .trim_end_matches(['\r', '\n'])
                .to_string(),
        ),
        None => None,
    };
    if secret.as_deref() == Some("") {
        bail!("mirror {}: credential file is empty", e.repo);
    }
    let helper_dir = match &secret {
        Some(_) => Some(tempfile::Builder::new().prefix(".mirror-cred-").tempdir_in(&root.dir).context("making a credential helper directory")?),
        None => None,
    };
    let helper = match (&helper_dir, &e.credential_file) {
        (Some(d), Some(file)) => Some((credential_helper(d.path())?, file.clone())),
        _ => None,
    };
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir").arg(&repo);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    // Bound git's own waits too: an HTTP remote that goes quiet, and an SSH handshake that
    // never completes. The process-group deadline below is the hard backstop.
    cmd.args(["-c", "http.lowSpeedLimit=1", "-c", &format!("http.lowSpeedTime={}", e.timeout_seconds)]);
    let is_ssh = e.url.starts_with("ssh://") || (!e.url.contains("://") && e.url.contains('@') && e.url.contains(':'));
    if is_ssh {
        let ssh = match std::env::var("GIT_SSH_COMMAND") {
            Ok(s) if !s.trim().is_empty() => format!("{s} -o ConnectTimeout={}", e.timeout_seconds),
            _ => format!("ssh -o BatchMode=yes -o ConnectTimeout={}", e.timeout_seconds),
        };
        cmd.env("GIT_SSH_COMMAND", ssh);
    }
    if let Some((helper_path, file)) = &helper {
        let script = shell_quote(&helper_path.to_string_lossy());
        cmd.arg("-c").arg("credential.helper=").arg("-c").arg(format!("credential.helper=!{script}"));
        cmd.env("MF_MIRROR_CREDENTIAL_FILE", file);
        cmd.env("MF_MIRROR_USERNAME", e.username.as_deref().unwrap_or("x-access-token"));
    }
    cmd.args(["push", "--porcelain", &e.url]);
    for r in &selected {
        let spec = if mf_owns(r) { format!("+{r}:{r}") } else { format!("{r}:{r}") };
        cmd.arg(spec);
    }
    let (status, stdout, stderr, timed_out) = run_bounded(cmd, e.timeout_seconds).with_context(|| format!("running git push for mirror {}", e.repo))?;
    let secret_str = secret.as_deref().unwrap_or("");
    let safe_url = redact(&e.url, secret_str);
    let combined = redact(&format!("{stdout}{stderr}"), secret_str);
    if timed_out {
        bail!("git push to {} timed out after {}s", safe_url, e.timeout_seconds);
    }
    if !status.success() {
        let said = combined.trim();
        bail!("git push to {} failed: {}", safe_url, if said.is_empty() { "git exited nonzero" } else { said });
    }
    let mut pushed = parse_porcelain(&combined)?;
    if pushed.is_empty() {
        pushed = selected.clone();
    }
    Ok((pushed, combined))
}

/// Pushes one mirror now, records the result in mf.db, logs it and tells the owner when a failure
/// streak starts (or ends). Returns the push's summary on success; an error names what failed.
pub fn run_once(root: &Root, e: &MirrorEntry) -> Result<String> {
    let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let db = crate::store::open(&root.dir)?;
    let mut st = load_status(&db, e)?;
    let previous_failures = st.failures;
    st.last_attempt = Some(at.clone());
    let result = push_entry(root, e);
    match result {
        Ok((pushed, _)) => {
            st.last_success = Some(at.clone());
            st.last_error = None;
            st.failures = 0;
            st.last_pushed = pushed.clone();
            save_status(&db, e, &st)?;
            let said = format!("mirror {}: pushed {} ref(s) to {} ({})", e.repo, pushed.len(), e.url, pushed.join(", "));
            eprintln!("mf {said}");
            if previous_failures > 0 {
                crate::notify::send(root, crate::notify::Event { kind: "mirror_ok", repo: &e.repo, git_ref: "", issue: None, message: format!("{said}\n") });
                crate::wake::tell_owner(root, "mirror_ok", serde_json::json!({ "kind": "mirror_ok", "repo": e.repo, "url": e.url, "at": at, "pushed": pushed }));
            }
            Ok(said)
        }
        Err(err) => {
            let said = format!("{err:#}");
            st.last_error = Some(said.clone());
            st.failures += 1;
            save_status(&db, e, &st)?;
            eprintln!("mf mirror {}: {said}", e.repo);
            if previous_failures == 0 {
                crate::notify::send(root, crate::notify::Event { kind: "mirror_failed", repo: &e.repo, git_ref: "", issue: None, message: format!("mirror {} -> {} failed at {at}: {said}\n", e.repo, e.url) });
                crate::wake::tell_owner(root, "mirror_failed", serde_json::json!({ "kind": "mirror_failed", "repo": e.repo, "url": e.url, "at": at, "error": said, "failures": st.failures }));
            }
            Err(err)
        }
    }
}

/// Runs every mirror that is due at `now`. Each result is one mirror's outcome; failures are
/// recorded (by `run_once`) and do not stop the others.
pub fn run_due(root: &Root, entries: &[MirrorEntry], now: chrono::DateTime<chrono::Utc>) -> Vec<(String, Result<String>)> {
    let mut out = vec![];
    for e in entries {
        match due(root, e, now) {
            Ok(true) => out.push((e.id(), run_once(root, e))),
            Ok(false) => {}
            Err(err) => out.push((e.id(), Err(err))),
        }
    }
    out
}

/// Each configured mirror with its last recorded outcome from mf.db.
pub fn status(root: &Root, entries: &[MirrorEntry]) -> Result<Vec<MirrorStatus>> {
    let db = crate::store::open(&root.dir)?;
    entries.iter().map(|e| load_status(&db, e)).collect()
}

/// Pushes configured `on_merge` mirrors right after a merge lands, off the merge's path. The
/// push serialises with the scheduled loop through `mirror.lock` in the data root.
pub fn after_merge(root: &Root, repo: &str) {
    let entries = match MirrorEntry::load(root) {
        Ok(e) => e,
        Err(err) => {
            eprintln!("mf mirror: reading config after merge: {err:#}");
            return;
        }
    };
    let todo: Vec<MirrorEntry> = entries.into_iter().filter(|e| e.repo == repo && e.on_merge).collect();
    if todo.is_empty() {
        return;
    }
    let root = root.clone();
    std::thread::spawn(move || {
        for e in todo {
            // Never park a thread on the lock: a slow push is bounded, and the schedule retries.
            match crate::store::try_with_file_lock(&root.dir.join(LOCK_FILE), || Ok(run_once(&root, &e))) {
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(err))) => eprintln!("mf mirror {}: push after merge failed: {err:#}", e.repo),
                Ok(None) => eprintln!("mf mirror {}: a push is already running; the schedule will retry", e.repo),
                Err(err) => eprintln!("mf mirror {}: locking {LOCK_FILE}: {err:#}", e.repo),
            }
        }
    });
}

/// mf serve's mirror thread: every TICK, push each due mirror (leader-only, serialised by the file
/// lock so a push after a merge and the schedule never overlap).
pub fn spawn(root: Root, entries: Vec<MirrorEntry>) {
    if entries.is_empty() {
        return;
    }
    std::thread::spawn(move || loop {
        std::thread::sleep(TICK);
        let root = root.clone();
        let entries = entries.clone();
        crate::serve_lock::as_leader(|| {
            match crate::store::try_with_file_lock(&root.dir.join(LOCK_FILE), || Ok(run_due(&root, &entries, chrono::Utc::now()))) {
                Ok(Some(results)) => {
                    for (_, res) in results {
                        if let Err(err) = res {
                            eprintln!("mf mirror: {err:#}");
                        }
                    }
                }
                Ok(None) => {} // a push is running: due stays due, and the next tick retries
                Err(err) => eprintln!("mf mirror: locking {LOCK_FILE}: {err:#}"),
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git").current_dir(cwd).args(args).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn repo_with_refs(root: &Root) -> PathBuf {
        let repo = root.repo_path("r").unwrap();
        git(root.dir.as_path(), &["init", "-q", "--bare", "-b", "main", repo.to_str().unwrap()]);
        let work = root.dir.join("work-r");
        git(root.dir.as_path(), &["init", "-q", "-b", "main", work.to_str().unwrap()]);
        std::fs::write(work.join("a.txt"), "one\n").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-q", "-m", "one"]);
        let sha = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["remote", "add", "origin", repo.to_str().unwrap()]);
        git(&work, &["push", "-q", "origin", "main"]);
        git(&work, &["tag", "-a", "v1", "-m", "v1"]);
        git(&work, &["push", "-q", "origin", "v1"]);
        // Server-written refs and a Beads ref, as mf serve keeps them.
        git(&repo, &["notes", "--ref", "refs/notes/ci", "add", "-m", "ci pass", &sha]);
        git(&repo, &["notes", "--ref", "refs/notes/ci-annotations", "add", "-m", "ann", &sha]);
        git(&repo, &["update-ref", "refs/mf/audit", &sha]);
        git(&repo, &["update-ref", "refs/dolt/data", &sha]);
        repo
    }

    fn remote_bare(dir: &Path) -> PathBuf {
        let p = dir.join("remote.git");
        git(dir, &["init", "-q", "--bare", "-b", "main", p.to_str().unwrap()]);
        p
    }

    fn entry(url: &str, refs: &[&str]) -> MirrorEntry {
        MirrorEntry {
            repo: "r".into(),
            url: url.into(),
            refs: refs.iter().map(|s| s.to_string()).collect(),
            every_minutes: 15,
            credential_file: None,
            username: None,
            on_merge: false,
            timeout_seconds: DEFAULT_PUSH_TIMEOUT_SECONDS,
        }
    }

    fn config(root: &Root, text: &str) {
        std::fs::write(&root.config, text).unwrap();
    }

    #[test]
    fn mirrors_push_selected_refs_through_the_schedule_and_record_each_result() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        repo_with_refs(&root);
        let remote = remote_bare(d.path());
        let e = entry(remote.to_str().unwrap(), &["main", "tags", "notes", "audit", "dolt"]);
        config(&root, &format!("[[mirror]]\nrepo = \"r\"\nurl = {:?}\nrefs = [\"main\", \"tags\", \"notes\", \"audit\", \"dolt\"]\nevery_minutes = 15\n", remote.to_str().unwrap()));
        assert_eq!(MirrorEntry::load(&root).unwrap().len(), 1);
        assert!(status(&root, std::slice::from_ref(&e)).unwrap()[0].last_attempt.is_none());

        let now = chrono::Utc::now();
        assert!(due(&root, &e, now).unwrap(), "never pushed: due");
        let results = run_due(&root, std::slice::from_ref(&e), now);
        assert_eq!(results.len(), 1);
        assert!(results[0].1.as_ref().unwrap().contains("pushed 6 ref(s)"), "{:?}", results[0].1);
        let pushed = crate::git::refs(&remote).unwrap();
        let names: Vec<&str> = pushed.iter().map(|(r, _)| r.as_str()).collect();
        for want in ["refs/heads/main", "refs/tags/v1", "refs/notes/ci", "refs/notes/ci-annotations", "refs/mf/audit", "refs/dolt/data"] {
            assert!(names.contains(&want), "{want} on remote: {names:?}");
        }
        // A new push on the repo does not reach the remote until the next interval; then it does.
        let work = root.dir.join("work-r");
        std::fs::write(work.join("a.txt"), "two\n").unwrap();
        git(&work, &["commit", "-q", "-am", "two"]);
        git(&work, &["push", "-q", "origin", "main"]);
        let main2 = git(&work, &["rev-parse", "HEAD"]);
        assert!(!due(&root, &e, now).unwrap(), "just attempted: not due yet");
        assert!(run_due(&root, std::slice::from_ref(&e), now).is_empty());
        let later = now + chrono::Duration::minutes(16);
        assert!(due(&root, &e, later).unwrap(), "an interval on: due");
        run_due(&root, std::slice::from_ref(&e), later);
        assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), main2, "new main pushed on the schedule");
        let st = &status(&root, std::slice::from_ref(&e)).unwrap()[0];
        assert!(st.failures == 0 && st.last_error.is_none() && st.last_pushed.len() == 6);
        assert!(st.text().contains("ok at") && st.text().contains("pushed 6 ref(s)"), "{}", st.text());
    }

    #[test]
    fn a_failed_push_is_reported_recorded_and_retried_then_recovers() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        repo_with_refs(&root);
        // The remote does not exist yet: the push fails. Creating it lets the next interval retry
        // succeed (the git hooks are disabled in this test environment, so no pre-receive hook).
        let remote = d.path().join("remote.git");
        let e = entry(remote.to_str().unwrap(), &["main", "tags"]);
        let now = chrono::Utc::now();
        let results = run_due(&root, std::slice::from_ref(&e), now);
        assert!(results[0].1.is_err(), "the hook refuses the push");
        let st = status(&root, std::slice::from_ref(&e)).unwrap().pop().unwrap();
        assert_eq!(st.failures, 1);
        assert!(st.last_error.as_deref().is_some_and(|er| er.contains("git push")), "{:?}", st.last_error);
        assert!(st.text().contains("FAILED") && st.text().contains("git push"), "{}", st.text());
        assert!(!due(&root, &e, now).unwrap(), "failed attempt still counts as this interval's");
        assert!(due(&root, &e, now + chrono::Duration::minutes(16)).unwrap(), "retried on the next interval");
        // The remote works now; the next attempt succeeds and clears the failure.
        remote_bare(d.path());
        let results = run_due(&root, std::slice::from_ref(&e), now + chrono::Duration::minutes(16));
        assert!(results[0].1.is_ok(), "{:?}", results[0].1);
        let pushed = crate::git::refs(&remote).unwrap();
        assert!(pushed.iter().any(|(r, _)| r == "refs/heads/main"), "main arrived after retry");
        let st = status(&root, &[e]).unwrap().pop().unwrap();
        assert_eq!(st.failures, 0);
        assert!(st.last_error.is_none() && st.last_success.is_some());
        assert!(st.text().contains("ok at"), "{}", st.text());
    }

    #[test]
    fn credentials_never_enter_the_url_config_log_or_status_and_a_branch_is_never_forced() {
        // URL userinfo is refused without echoing it.
        let err = check_url("https://user:secret-token@example.com/o/r.git").unwrap_err().to_string();
        assert!(err.contains("must not carry credentials") && !err.contains("secret-token"), "{err}");
        assert!(check_url("https://example.com/o/r.git").is_ok());
        assert!(check_url("git@github.com:o/r.git").is_ok(), "scp-style ssh has no URL credential");
        // A credential file's token is handed to git through the helper, not in the URL, and is
        // redacted if a remote echoes it.
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        repo_with_refs(&root);
        let remote = remote_bare(d.path());
        let token = d.path().join("token");
        std::fs::write(&token, "top-secret-token\n").unwrap();
        let helper_dir = tempfile::tempdir().unwrap();
        let helper = credential_helper(helper_dir.path()).unwrap();
        let script = std::fs::read_to_string(&helper).unwrap();
        assert!(!script.contains("top-secret-token"), "the helper script holds no secret: {script}");
        // git credential fill needs protocol/host on stdin; spawn with input instead.
        let mut child = Command::new("git")
            .args(["-c", "credential.helper=", "-c", &format!("credential.helper=!{}", shell_quote(&helper.to_string_lossy()))])
            .args(["credential", "fill"])
            .env("MF_MIRROR_CREDENTIAL_FILE", &token)
            .env("MF_MIRROR_USERNAME", "x-access-token")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child.stdin.take().unwrap().write_all(b"protocol=https\nhost=example.com\n\n").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let filled = String::from_utf8_lossy(&out.stdout);
        assert!(filled.contains("username=x-access-token") && filled.contains("password=top-secret-token"), "{filled}");
        drop(out);
        // A failed push whose error contains the token (a path named after it) is redacted from
        // the recorded error/log.
        let bad = d.path().join("top-secret-token.git");
        let e_bad = MirrorEntry { credential_file: Some(token.clone()), ..entry(bad.to_str().unwrap(), &["main"]) };
        let err = format!("{:#}", run_once(&root, &e_bad).unwrap_err());
        assert!(!err.contains("top-secret-token") && err.contains("***"), "{err}");
        let st = status(&root, std::slice::from_ref(&e_bad)).unwrap().pop().unwrap();
        assert!(st.last_error.as_deref().is_some_and(|er| !er.contains("top-secret-token") && er.contains("***")), "{:?}", st.last_error);
        assert_eq!(redact("a top-secret-token b", "top-secret-token"), "a *** b");
        // The remote branch diverged (a commit not on mf's main): mf's main is not force-pushed
        // over it; the push fails and remote keeps its commit.
        let remote_work = d.path().join("remote-work");
        git(d.path(), &["clone", "-q", remote.to_str().unwrap(), remote_work.to_str().unwrap()]);
        // Clone got no main because remote was empty; make a diverged main there.
        std::fs::write(remote_work.join("b.txt"), "remote\n").unwrap();
        git(&remote_work, &["checkout", "-q", "-b", "main"]);
        git(&remote_work, &["add", "."]);
        git(&remote_work, &["commit", "-q", "-m", "remote side"]);
        let remote_sha = git(&remote_work, &["rev-parse", "HEAD"]);
        git(&remote_work, &["push", "-q", "origin", "main"]);
        let e2 = entry(remote.to_str().unwrap(), &["main"]);
        let err = run_once(&root, &e2).unwrap_err().to_string();
        assert!(err.contains("failed"), "{err}");
        assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), remote_sha, "remote main is not force-pushed over");
    }

    #[test]
    fn an_on_merge_mirror_pushes_immediately_without_waiting_for_the_interval() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        repo_with_refs(&root);
        let remote = remote_bare(d.path());
        config(&root, &format!("[[mirror]]\nrepo = \"r\"\nurl = {:?}\nrefs = [\"main\"]\non_merge = true\n", remote.to_str().unwrap()));
        let es = MirrorEntry::load(&root).unwrap();
        assert!(es[0].on_merge);
        after_merge(&root, "r");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let st = loop {
            let st = status(&root, &es).unwrap().pop().unwrap();
            if crate::git::refs(&remote).unwrap().iter().any(|(r, _)| r == "refs/heads/main") && st.last_success.is_some() {
                break st;
            }
            assert!(std::time::Instant::now() < deadline, "after_merge never pushed main: {st:?}");
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert!(st.last_success.is_some() && st.last_error.is_none(), "{st:?}");
    }

    #[test]
    fn a_hanging_remote_is_killed_at_the_limit_and_another_mirror_still_pushes() {
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        repo_with_refs(&root);
        let good = remote_bare(d.path());
        // A remote that answers git's first request with a body it never finishes: one byte every
        // 100 ms. That is above git's own low-speed limit (http.lowSpeedLimit=1 byte/s for the
        // push's timeout_seconds), so git never gives up by itself and only run_bounded's kill at
        // 1 s ends the push. A remote that sent nothing raced the two: git's own 1 s low-speed abort
        // ("failed") against the kill ("timed out"), and git won on GitHub's runners (mf-200p). The
        // trickle stops after 30 s, so a push nobody kills fails then instead of hanging the test.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_server = stop.clone();
        let server = std::thread::spawn(move || {
            loop {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let stop = stop_server.clone();
                        std::thread::spawn(move || {
                            use std::io::{Read, Write};
                            let _ = s.set_nonblocking(false);
                            let _ = s.set_read_timeout(Some(std::time::Duration::from_millis(200)));
                            let _ = s.read(&mut [0u8; 4096]);
                            let head = "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-receive-pack-advertisement\r\nContent-Length: 100000\r\n\r\n";
                            if s.write_all(head.as_bytes()).is_err() {
                                return;
                            }
                            for _ in 0..300 {
                                if stop.load(Ordering::Relaxed) || s.write_all(b"0").is_err() {
                                    return;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(100));
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if stop_server.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        let bad = MirrorEntry { url: format!("http://127.0.0.1:{port}/r.git"), timeout_seconds: 1, ..entry(good.to_str().unwrap(), &["main"]) };
        let ok = entry(good.to_str().unwrap(), &["main"]);
        let now = chrono::Utc::now();
        let started = std::time::Instant::now();
        let results = run_due(&root, &[bad.clone(), ok.clone()], now);
        let elapsed = started.elapsed();
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
        assert_eq!(results.len(), 2);
        let err = format!("{:#}", results[0].1.as_ref().unwrap_err());
        // Only run_bounded's deadline says "timed out" (git giving up by itself, through the low-speed
        // limit, says "failed"): the push was killed by its limit.
        assert!(err.contains("timed out after 1s"), "{err}");
        // At its own 1s limit, not the default 300s (mf-9l7b): no wall-clock cap near the limit,
        // which a loaded machine exceeds (11.96s for both pushes in run 6027), only one far from
        // it. run_bounded_kills_the_group_at_the_limit checks the kill's timing on its own.
        let default = Duration::from_secs(DEFAULT_PUSH_TIMEOUT_SECONDS);
        assert!(elapsed >= Duration::from_secs(1) && elapsed < default / 2, "elapsed {elapsed:?}");
        assert!(results[1].1.is_ok(), "the second mirror still pushes after the timeout: {:?}", results[1].1);
        assert!(crate::git::refs(&good).unwrap().iter().any(|(r, _)| r == "refs/heads/main"), "second mirror got main");
        let st = status(&root, &[bad, ok]).unwrap();
        assert_eq!(st[0].failures, 1);
        assert!(st[0].last_error.as_deref().is_some_and(|e| e.contains("timed out")), "{:?}", st[0].last_error);
        assert_eq!(st[1].failures, 0);
    }

    #[test]
    fn run_bounded_kills_the_group_at_the_limit() {
        // mf-9l7b: the limit itself, with no git or network in it. A group whose processes would
        // run 60s is killed (SIGKILL) at 1s; the bound on the time is half of the 60s, so only a
        // missing kill fails it, not a loaded machine.
        use std::os::unix::process::ExitStatusExt;
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 60 & sleep 60"]);
        let started = std::time::Instant::now();
        let (status, _, _, timed_out) = run_bounded(cmd, 1).unwrap();
        let elapsed = started.elapsed();
        assert!(timed_out, "the limit was hit");
        assert_eq!(status.signal(), Some(9), "killed by the limit, not ended by itself: {status:?}");
        assert!(elapsed >= Duration::from_secs(1) && elapsed < Duration::from_secs(30), "elapsed {elapsed:?}");
    }

    #[test]
    fn after_merge_skips_a_held_lock_and_does_not_park() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        repo_with_refs(&root);
        let remote = remote_bare(d.path());
        config(&root, &format!("[[mirror]]\nrepo = \"r\"\nurl = {:?}\nrefs = [\"main\"]\non_merge = true\n", remote.to_str().unwrap()));
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(root.dir.join(LOCK_FILE)).unwrap();
        lock.lock().unwrap();
        after_merge(&root, "r");
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(crate::git::refs(&remote).unwrap().is_empty(), "no push while another holds the lock");
        lock.unlock().unwrap();
        drop(lock);
        after_merge(&root, "r");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if crate::git::refs(&remote).unwrap().iter().any(|(r, _)| r == "refs/heads/main") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "after_merge never pushed once the lock was free");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    #[test]
    fn porcelain_counts_forced_updates_and_refuses_rejected_refs() {
        let pushed = parse_porcelain("*\trefs/heads/main:refs/heads/main\t[new branch]\n+\trefs/notes/ci:refs/notes/ci\t(forced update)\n=\trefs/tags/v1:refs/tags/v1\t[up to date]\n").unwrap();
        assert_eq!(pushed, ["refs/heads/main", "refs/notes/ci", "refs/tags/v1"]);
        let err = format!("{:#}", parse_porcelain("!\trefs/heads/main:refs/heads/main\t[rejected] (non-fast-forward)\n").unwrap_err());
        assert!(err.contains("rejected") && err.contains("refs/heads/main"), "{err}");
    }

    #[test]
    fn a_forced_mf_owned_update_is_counted_in_last_pushed() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let repo = repo_with_refs(&root);
        let remote = remote_bare(d.path());
        let e = entry(remote.to_str().unwrap(), &["main", "notes", "audit"]);
        run_once(&root, &e).unwrap();
        let work = root.dir.join("work-r");
        std::fs::write(work.join("a.txt"), "two\n").unwrap();
        git(&work, &["commit", "-q", "-am", "two"]);
        git(&work, &["push", "-q", "origin", "main"]);
        let sha2 = git(&work, &["rev-parse", "HEAD"]);
        git(&repo, &["update-ref", "refs/mf/audit", &sha2]);
        git(&repo, &["notes", "--ref", "refs/notes/ci", "add", "-m", "second", &sha2]);
        let said = run_once(&root, &e).unwrap();
        let st = status(&root, &[e]).unwrap().pop().unwrap();
        for want in ["refs/heads/main", "refs/mf/audit", "refs/notes/ci"] {
            assert!(st.last_pushed.iter().any(|r| r == want), "{want} missing from last_pushed {:?}: {said}", st.last_pushed);
        }
        assert!(said.contains("refs/mf/audit"), "{said}");
    }

    #[test]
    fn config_loads_a_list_or_a_table_and_refuses_bad_mirrors() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        config(&root, "[[mirror]]\nrepo = \"r\"\nurl = \"/srv/remote.git\"\nrefs = [\"main\"]\nevery_minutes = 5\n");
        let es = MirrorEntry::load(&root).unwrap();
        assert_eq!((es.len(), es[0].repo.as_str(), es[0].every_minutes, es[0].refs.clone()), (1, "r", 5, vec!["main".to_string()]));
        config(&root, "[mirror.r]\nurl = \"https://example.com/r.git\"\nrefs = [\"main\", \"tags\"]\n");
        let es = MirrorEntry::load(&root).unwrap();
        assert_eq!((es.len(), es[0].repo.as_str(), es[0].every_minutes), (1, "r", DEFAULT_EVERY_MINUTES));
        config(&root, "[[mirror]]\nrepo = \"r\"\nurl = \"https://user:secret@example.com/r.git\"\n");
        let e = format!("{:#}", MirrorEntry::load(&root).unwrap_err());
        assert!(e.contains("must not carry credentials") && !e.contains("secret"), "{e}");
        config(&root, "[[mirror]]\nrepo = \"r\"\nurl = \"/srv/r.git\"\nevery_minutes = 0\n");
        assert!(format!("{:#}", MirrorEntry::load(&root).unwrap_err()).contains("every_minutes"));
        // A credential file is only for https: a token must never travel in the clear or to a
        // scheme that doesn't keep it in a helper response.
        for url in ["http://example.com/r.git", "ssh://example.com/r.git", "git://example.com/r.git", "/srv/r.git"] {
            config(&root, &format!("[[mirror]]\nrepo = \"r\"\nurl = {:?}\ncredential_file = \"/run/secrets/t\"\n", url));
            let e = format!("{:#}", MirrorEntry::load(&root).unwrap_err());
            assert!(e.contains("https://") && e.contains("credential_file"), "{url}: {e}");
        }
        config(&root, "[[mirror]]\nrepo = \"r\"\nurl = \"https://example.com/r.git\"\ncredential_file = \"/run/secrets/t\"\ntimeout_seconds = 30\n");
        let es = MirrorEntry::load(&root).unwrap();
        assert_eq!((es[0].timeout_seconds, es[0].credential_file.is_some()), (30, true));
        config(&root, "[[mirror]]\nrepo = \"r\"\nurl = \"/srv/r.git\"\ntimeout_seconds = 0\n");
        assert!(format!("{:#}", MirrorEntry::load(&root).unwrap_err()).contains("timeout_seconds"));
        // A branch push never carries `+`; mf-owned refs do.
        assert!(!mf_owns("refs/heads/main") && !mf_owns("refs/tags/v1") && !mf_owns("refs/dolt/data"));
        assert!(mf_owns("refs/mf/audit") && mf_owns("refs/notes/ci"));
        let sel = select_refs(&["main".into(), "refs/heads/agent/*".into()], &["refs/heads/main".into(), "refs/heads/agent/x".into(), "refs/tags/v1".into()]).unwrap();
        assert_eq!(sel, vec!["refs/heads/agent/x".to_string(), "refs/heads/main".to_string()]);
    }
}
