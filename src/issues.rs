//! mf writes to Beads issues (mf-tj0.7, mf-pvx.6): each merge to main on its branch's issue, and
//! a branch's CI when its state changes (Alex, 2026-12-04: bd serve can't edit a comment, so a
//! comment on its first red run, on a different set of failing jobs, and when it is green again).
//!
//! Through bd serve (wk-6ynry.11), repo `<repo>`'s issues at the internal name
//! `bd-<repo>.beads`, which mf's box links to through its gateway (`connect`; a standing link
//! grant lets it past containment). `[beads] url = "http://…"` in mf.toml names a bd serve
//! directly instead (tests). Best effort: a comment that can't be made is logged and nothing
//! else changes, a merge or a verdict least of all; while a link waits for an operator, mf asks
//! again only after an hour.

use crate::base::CiNote;
use crate::config::Root;
use anyhow::{Context, Result, bail};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Who signs mf's comments.
const AUTHOR: &str = "microforge";

/// How long a failed link waits at most, and how long a link waiting for an operator is left alone.
const BACKOFF: Duration = Duration::from_secs(3600);

/// A failed link's first retry wait; each further failure doubles it up to `BACKOFF`, and a
/// success resets it.
const RETRY_START: Duration = Duration::from_secs(5);

/// One repo's bd serve link: serialises its link attempts, and keeps the last working URL.
struct LinkSlot {
    state: Mutex<LinkState>,
    cv: Condvar,
}

/// Clears `linking` and wakes waiters if a link attempt panics (mf-vz3g review).
struct LinkFlag<'a>(&'a LinkSlot);

impl Drop for LinkFlag<'_> {
    fn drop(&mut self) {
        let mut st = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.linking {
            st.linking = false;
            self.0.cv.notify_all();
        }
    }
}

#[derive(Default)]
struct LinkState {
    /// The working URL. A failed link attempt never replaces it.
    url: Option<String>,
    /// True while one thread is linking this repo; other callers wait here.
    linking: bool,
    /// Consecutive failed link attempts since the last success.
    failures: u32,
    /// Before this instant another link attempt is not made.
    next_at: Option<Instant>,
}

/// Each repo's bd serve link. Held briefly while looking up a repo's slot; the per-repo slot is
/// locked while linking.
static LINKS: Mutex<Option<HashMap<String, Arc<LinkSlot>>>> = Mutex::new(None);

fn link_slot(repo: &str) -> Arc<LinkSlot> {
    let mut g = LINKS.lock().unwrap();
    g.get_or_insert_with(HashMap::new)
        .entry(repo.to_string())
        .or_insert_with(|| Arc::new(LinkSlot { state: Mutex::new(LinkState::default()), cv: Condvar::new() }))
        .clone()
}

/// How long a failed link's next attempt waits: a few seconds, doubling up to an hour.
fn retry_delay(failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(20);
    RETRY_START.saturating_mul(1u32 << shift).min(BACKOFF)
}

fn waits_for_operator(e: &anyhow::Error) -> bool {
    let s = format!("{e:#}");
    s.contains("waits for an operator") || s.contains("await_grant") || s.contains("request id")
}

#[cfg(test)]
#[derive(Clone)]
struct TestClock {
    now: Instant,
}

#[cfg(test)]
static TEST_CLOCK: Mutex<Option<TestClock>> = Mutex::new(None);

#[cfg(test)]
type TestLink = Arc<dyn Fn(&Root, &str) -> Result<String> + Send + Sync>;
#[cfg(test)]
static TEST_LINK: Mutex<Option<TestLink>> = Mutex::new(None);

fn clock_now() -> Instant {
    #[cfg(test)]
    if let Some(c) = TEST_CLOCK.lock().unwrap().clone() {
        return c.now;
    }
    Instant::now()
}

fn link_attempt(root: &Root, repo: &str) -> Result<String> {
    #[cfg(test)]
    {
        let hook = TEST_LINK.lock().unwrap().clone();
        if let Some(f) = hook {
            return f(root, repo);
        }
    }
    link(root, repo)
}

/// Drops a working link whose URL failed at the transport level, unless another thread already
/// replaced it. The next call links again.
fn invalidate_link(repo: &str, used: &str) {
    let slot = {
        let g = LINKS.lock().unwrap();
        g.as_ref().and_then(|m| m.get(repo)).cloned()
    };
    let Some(slot) = slot else { return };
    let mut st = slot.state.lock().unwrap();
    if st.url.as_deref() == Some(used) {
        st.url = None;
        st.failures = 0;
        st.next_at = None;
    }
}

/// How long until `repo` may try to link again, if it has failed and has no working URL.
fn link_retry_after(repo: &str) -> Option<Duration> {
    let slot = {
        let g = LINKS.lock().unwrap();
        g.as_ref().and_then(|m| m.get(repo)).cloned()
    }?;
    let st = slot.state.lock().unwrap();
    if st.url.is_some() {
        return None;
    }
    let now = clock_now();
    st.next_at.and_then(|next| (now < next).then(|| next.duration_since(now)))
}

/// `[beads]` in mf.toml: only `url`, a bd serve to use for every repo (tests).
fn configured_url(root: &Root) -> Option<String> {
    let v = crate::config::serve::optional_section(&root.config, "beads").ok().flatten()?;
    v.get("url").and_then(|u| u.as_str()).map(|u| u.trim_end_matches('/').to_string())
}

/// Whether Beads is in use, from the server's settings only: a configured `[beads] url` (a
/// shared bd serve, or tests), or `[ci.spawn] gateway` (mf runs as a wicket program, so a repo
/// can link its bd). A plain install with neither gets no Beads traffic and no log lines about
/// it. Settings that can't be read count as in use, as mf behaved before.
pub(crate) fn beads_in_use(root: &Root) -> bool {
    match crate::config::serve::optional_section(&root.config, "beads") {
        Ok(Some(v)) if v.get("url").is_some() => return true,
        Err(_) => return true,
        _ => {}
    }
    match crate::ci_settings::Settings::load(root) {
        Ok(s) => matches!(s.sandbox, crate::ci_settings::Sandbox::Spawn(_)),
        Err(_) => true,
    }
}

/// The base URL of `repo`'s bd serve: configured, or linked through mf's gateway.
///
/// One link attempt per repo at a time: another caller waits for its result. A failure never
/// replaces a working URL, backs off from `RETRY_START` up to `BACKOFF`, and a link waiting for
/// an operator waits the full hour.
fn base_url(root: &Root, repo: &str) -> Result<String> {
    if let Some(u) = configured_url(root) {
        return Ok(u);
    }
    let slot = link_slot(repo);
    let mut st = slot.state.lock().unwrap();
    loop {
        if let Some(url) = &st.url {
            return Ok(url.clone());
        }
        if st.linking {
            st = slot.cv.wait(st).unwrap();
            continue;
        }
        let now = clock_now();
        if let Some(next) = st.next_at
            && now < next
        {
            let left = next.duration_since(now);
            bail!("Beads for {repo} is left alone until its link can be made (retrying in {}s)", left.as_secs().max(1));
        }
        st.linking = true;
        drop(st);
        let _flag = LinkFlag(&slot);
        let linked = link_attempt(root, repo);
        let mut st = slot.state.lock().unwrap();
        st.linking = false;
        match linked {
            Ok(url) => {
                if st.url.is_none() {
                    st.url = Some(url);
                }
                st.failures = 0;
                st.next_at = None;
                let working = st.url.clone().expect("a working link is stored");
                slot.cv.notify_all();
                return Ok(working);
            }
            Err(e) => {
                // A working link is never replaced by a failed attempt.
                if let Some(working) = st.url.clone() {
                    slot.cv.notify_all();
                    return Ok(working);
                }
                st.failures = st.failures.saturating_add(1);
                let delay = if waits_for_operator(&e) { BACKOFF } else { retry_delay(st.failures) };
                st.next_at = Some(clock_now() + delay);
                slot.cv.notify_all();
                return Err(e);
            }
        }
    }
}

/// Links mf's box to `bd-<repo>.beads` through its gateway: the URL to reach it at.
fn link(root: &Root, repo: &str) -> Result<String> {
    let gateway = crate::ci_settings::gateway(root).context("mf has no wicket gateway ([ci.spawn] gateway): to reach Beads, set [ci.spawn] gateway, or [beads] url in mf.toml")?;
    let name = format!("bd-{repo}.beads");
    let said = crate::ci_spawn::call(&gateway, "connect", serde_json::json!({ "name": name }), Duration::from_secs(30))?;
    if said.contains("await_grant") || said.contains("request id") {
        bail!("the link to {name} waits for an operator: {said}");
    }
    let port = said.split("port ").nth(1).and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next()).and_then(|p| p.parse::<u16>().ok()).with_context(|| format!("connect {name} said no port: {said}"))?;
    Ok(format!("http://bd-{repo}.beads.wicket.internal:{port}"))
}

/// Runs `f` off the caller's path (a request, a CI worker) on the same data root:
/// linking to Beads and working out what to say may take seconds.
fn later(root: &Root, f: impl FnOnce(&Root) + Send + 'static) {
    let root = root.clone();
    std::thread::spawn(move || f(&root));
}

/// One failed call to bd serve: link/connection failures and 408/429/5xx are retried, a final
/// 4xx ends that notice, and a bad answer means the read could not be trusted.
#[derive(Debug)]
enum BdError {
    Link(anyhow::Error),
    Transport { method: String, path: String, error: anyhow::Error },
    Status { method: String, path: String, status: u16, body: String },
    BadResponse { what: String, why: String },
}

impl std::fmt::Display for BdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BdError::Link(e) => write!(f, "{e:#}"),
            BdError::Transport { method, path, error } => write!(f, "{method} {path}: {error:#}"),
            BdError::Status { method, path, status, body } => write!(f, "{method} {path}: HTTP {status}: {body}"),
            BdError::BadResponse { what, why } => write!(f, "{what}: unreadable answer: {why}"),
        }
    }
}

impl std::error::Error for BdError {}

impl BdError {
    fn status(&self) -> Option<u16> {
        match self {
            BdError::Status { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// The problem's top-level `code` (the real bd serve's problem body carries it there).
    fn code(&self) -> Option<String> {
        let BdError::Status { body, .. } = self else { return None };
        let v: serde_json::Value = serde_json::from_str(body).ok()?;
        v.get("code").and_then(serde_json::Value::as_str).map(str::to_string)
    }

    fn is_not_assignee(&self) -> bool {
        self.status() == Some(409) && self.code().as_deref() == Some("not_assignee")
    }

    fn is_stale_revision(&self) -> bool {
        self.status() == Some(409) && self.code().as_deref() == Some("precondition_failed")
    }

    /// Only link/connection failures, 5xx, 408 and 429 are retried; other 4xx are final.
    fn is_transient(&self) -> bool {
        match self {
            BdError::Link(_) | BdError::Transport { .. } => true,
            BdError::Status { status, .. } => *status == 408 || *status == 429 || *status >= 500,
            BdError::BadResponse { .. } => false,
        }
    }

    fn detail(&self) -> String {
        match self {
            BdError::Status { status, body, .. } => {
                let v = serde_json::from_str::<serde_json::Value>(body).ok();
                let code = v.as_ref().and_then(|v| v.get("code")).and_then(|c| c.as_str());
                let said = v.as_ref().and_then(|v| v.get("detail")).and_then(|d| d.as_str()).filter(|d| !d.is_empty()).map(str::to_string).unwrap_or_else(|| body.trim().chars().take(300).collect());
                match code {
                    Some(c) => format!("HTTP {status} {c}: {said}"),
                    None => format!("HTTP {status}: {said}"),
                }
            }
            _ => self.to_string(),
        }
    }
}

/// One HTTP request to `repo`'s bd serve: its status and raw body. Transport failures drop the
/// working link (so it is linked again) and come back marked transient.
fn send_raw(root: &Root, repo: &str, method: &str, path: &str, body: Option<serde_json::Value>) -> std::result::Result<(u16, String), BdError> {
    let base = base_url(root, repo).map_err(BdError::Link)?;
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(30)).try_proxy_from_env(false).build();
    let req = agent.request(method, &format!("{base}{path}"));
    let r = match body {
        Some(b) => req.send_json(b),
        None => req.call(),
    };
    match r {
        Ok(r) => {
            let status = r.status();
            let text = r.into_string().map_err(|e| BdError::Transport { method: method.into(), path: path.into(), error: e.into() })?;
            Ok((status, text))
        }
        Err(ureq::Error::Status(status, r)) => Ok((status, r.into_string().unwrap_or_default())),
        Err(e) => {
            invalidate_link(repo, &base);
            Err(BdError::Transport { method: method.into(), path: path.into(), error: e.into() })
        }
    }
}

fn parse_json_answer(what: &str, text: &str) -> std::result::Result<serde_json::Value, BdError> {
    if text.trim().is_empty() {
        return Ok(serde_json::Value::Null);
    }
    serde_json::from_str(text).map_err(|e| BdError::BadResponse { what: what.to_string(), why: e.to_string() })
}

fn ok_body(method: &str, path: &str, status: u16, text: String) -> std::result::Result<String, BdError> {
    if (200..300).contains(&status) {
        Ok(text)
    } else {
        Err(BdError::Status { method: method.into(), path: path.into(), status, body: text })
    }
}

fn bd_raw(root: &Root, repo: &str, method: &str, path: &str, body: Option<serde_json::Value>) -> std::result::Result<serde_json::Value, BdError> {
    let (status, text) = send_raw(root, repo, method, path, body)?;
    let text = ok_body(method, path, status, text)?;
    parse_json_answer(&format!("{method} {path}"), &text)
}

fn try_issue_raw(root: &Root, repo: &str, id: &str) -> std::result::Result<Option<serde_json::Value>, BdError> {
    let path = format!("/v0/beads/issues/{id}");
    let (status, text) = send_raw(root, repo, "GET", &path, None)?;
    if status == 404 {
        return Ok(None);
    }
    let text = ok_body("GET", &path, status, text)?;
    Ok(Some(parse_json_answer(&format!("GET {path}"), &text)?))
}

/// Best-effort issue text for an automatic review. Use the same read path as the forge's
/// other Beads integrations, and never surface the unreadable answer as task text or a log.
pub(crate) fn reviewer_context(root: &Root, repo: &str, git_ref: &str) -> Option<String> {
    let id = crate::base::issue_of(git_ref)?;
    let issue = try_issue_raw(root, repo, &id).ok().flatten()?;
    let mut fields = ["title", "description", "acceptance_criteria", "design", "notes"].into_iter()
        .filter_map(|key| issue[key].as_str()).filter(|text| !text.is_empty()).peekable();
    fields.peek()?;
    Some(fields.flat_map(|field| field.chars().chain("\n\n".chars())).take(12_000).collect())
}

fn comment_raw(root: &Root, repo: &str, issue: &str, text: &str) -> std::result::Result<(), BdError> {
    let path = format!("/v0/beads/issues/{issue}/comments");
    let (status, body) = send_raw(root, repo, "POST", &path, Some(serde_json::json!({ "author": AUTHOR, "text": text })))?;
    ok_body("POST", &path, status, body)?;
    Ok(())
}

fn close_raw(root: &Root, repo: &str, id: &str, reason: &str, revision: &str, force: bool) -> std::result::Result<(), BdError> {
    let path = format!("/v0/beads/issues/{id}:close");
    let mut body = serde_json::json!({ "actor": AUTHOR, "reason": reason, "expected_version": revision });
    if force {
        body["force"] = serde_json::json!(true);
    }
    let (status, said) = send_raw(root, repo, "POST", &path, Some(body))?;
    ok_body("POST", &path, status, said)?;
    Ok(())
}

/// One request to `repo`'s bd serve: its JSON answer.
/// Whether issue `id` on `repo`'s Beads is claimed (someone assigned, in progress) or done; None
/// when Beads can't say.
pub fn claimed(root: &Root, repo: &str, id: &str) -> Option<bool> {
    let v = bd(root, repo, "GET", &format!("/v0/beads/issues/{id}"), None).ok()?;
    let assignee = v["assignee"].as_str().is_some_and(|a| !a.is_empty());
    Some(assignee || matches!(v["status"].as_str(), Some("in_progress") | Some("closed")))
}

fn bd(root: &Root, repo: &str, method: &str, path: &str, body: Option<serde_json::Value>) -> Result<serde_json::Value> {
    bd_raw(root, repo, method, path, body).map_err(anyhow::Error::new)
}

/// One issue from `repo`'s Beads, or None when it is not there (HTTP 404).
pub(crate) fn try_issue(root: &Root, repo: &str, id: &str) -> Result<Option<serde_json::Value>> {
    try_issue_raw(root, repo, id).map_err(anyhow::Error::new)
}

/// Makes an issue in `repo`'s Beads and returns its id.
pub(crate) fn create_issue(root: &Root, repo: &str, body: serde_json::Value) -> Result<String> {
    let made = bd(root, repo, "POST", "/v0/beads/issues", Some(body))?;
    Ok(made["id"].as_str().context("bd serve made an issue with no id")?.to_string())
}

/// Adds a comment to `issue` in `repo`'s Beads.
pub(crate) fn comment(root: &Root, repo: &str, issue: &str, text: String) -> Result<()> {
    comment_raw(root, repo, issue, &text).map_err(anyhow::Error::new)
}

/// A run on main is in (mf-pvx.7, opt-in from main's .mf/config.toml): each failing job is filed
/// as a bug keyed `ci:<workflow>/<job>` (its external ref), or commented on while that bug is
/// open (a closed one means a new bug); a job filed before that passes again gets one comment,
/// and its bug stays open: closing is its owner's.
pub fn main_finished(root: &Root, repo_name: &str, note: &CiNote) {
    if !matches!(note.status.as_str(), "pass" | "fail" | "error") {
        return;
    }
    let Ok(repo) = crate::base::repo(root, repo_name) else { return };
    if !crate::repoconf::RepoConfig::load_or_default(&repo).file_main_failures || !beads_in_use(root) {
        return;
    }
    let (repo_name, note) = (repo_name.to_string(), note.clone());
    later(root, move |root| {
        if let Err(e) = main_finished_now(root, &repo_name, &note) {
            eprintln!("mf: filing {repo_name}'s failures on main (run {}): {e:#}", note.run);
        }
    });
}

fn main_finished_now(root: &Root, repo: &str, note: &CiNote) -> Result<()> {
    let c = crate::store::open(&root.dir)?;
    let at = &note.sha[..12.min(note.sha.len())];
    for j in &note.jobs {
        let key = format!("ci:{}", j.job);
        let filed = crate::store::main_failure(&c, repo, &key)?;
        let open = |id: &str| bd(root, repo, "GET", &format!("/v0/beads/issues/{id}"), None).map(|v| v["status"].as_str() != Some("closed")).unwrap_or(false);
        match j.status.as_str() {
            "fail" | "error" => {
                let summary = j.summary.as_deref().unwrap_or("");
                let issue = match filed.filter(|(id, _)| open(id)) {
                    Some((id, _)) => id,
                    None => create_issue(root, repo, serde_json::json!({
                        "title": format!("CI fails on main: {}", j.job),
                        "issue_type": "bug",
                        "priority": 1,
                        "external_ref": key,
                        "actor": AUTHOR,
                        "description": format!("`{}` fails on main (first at `{at}`, run {}): {summary}\n\nFiled by microforge (mf-pvx.7); each later run of main comments here. A pass comments too, and closing is the owner's.", j.job, note.run),
                    }))?,
                };
                post(root, repo, &issue, format!("`{}` fails on main at `{at}` (run {}): {} {summary}\n\n`mf ci log {} --job {}` has its log.", j.job, note.run, j.status, note.run, j.job));
                crate::store::set_main_failure(&c, repo, &key, &issue, "fail")?;
            }
            "pass" => {
                if let Some((id, _)) = filed.filter(|(_, s)| s == "fail") {
                    post(root, repo, &id, format!("`{}` passes on main at `{at}` (run {}). This bug stays open: close it once you're sure.", j.job, note.run));
                    crate::store::set_main_failure(&c, repo, &key, &id, "pass")?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// A test's Beads key: classname and name, so same-named tests in different binaries keep
/// separate quarantine issues (mf-wqy.2 review).
fn test_issue_key(classname: Option<&str>, test: &str) -> String {
    match classname.filter(|c| !c.is_empty()) {
        Some(c) => format!("test:{c}::{test}"),
        None => format!("test:{test}"),
    }
}

/// Tests that failed on main (mf-wqy.2): file or comment on each test's Beads issue keyed
/// by its classname and name, record its id on the quarantine row, and tell the commit's people
/// (like a red main). Best effort, off the caller's path; a test that passed on main again gets
/// a comment and its quarantine is already lifted.
#[allow(clippy::too_many_arguments)]
pub fn main_tests_finished(
    root: &Root,
    repo_name: &str,
    sha: &str,
    run: u64,
    job: &str,
    failed: Vec<crate::ci::FailedTest>,
    new: Vec<(Option<String>, String)>,
    passed: Vec<(Option<String>, String)>,
) {
    if !beads_in_use(root) {
        return;
    }
    let (repo_name, sha, job) = (repo_name.to_string(), sha.to_string(), job.to_string());
    later(root, move |root| {
        let c = crate::store::open(&root.dir).ok();
        let new_set: std::collections::HashSet<String> = new.iter().map(|(cn, t)| test_issue_key(cn.as_deref(), t)).collect();
        let mut notify: Vec<(crate::ci::FailedTest, Option<String>)> = vec![];
        for f in &failed {
            let issue = file_test_failure(root, c.as_ref(), &repo_name, &sha, run, &job, f);
            if let Err(e) = &issue {
                eprintln!("mf: filing {repo_name}'s quarantined test {}: {e:#}", f.test);
            }
            if new_set.contains(&test_issue_key(f.classname.as_deref(), &f.test)) {
                notify.push((f.clone(), issue.ok()));
            }
        }
        for (classname, test) in &passed {
            if let Err(e) = comment_test_pass(root, c.as_ref(), &repo_name, &sha, run, &job, classname.as_deref(), test) {
                eprintln!("mf: commenting {repo_name}'s fixed test {test}: {e:#}");
            }
        }
        if !notify.is_empty() {
            crate::wake::tests_quarantined(root, &repo_name, &sha, run, &notify);
        }
    });
}

/// An owner marked a test quarantined (mf-wqy.2): file or comment on its Beads issue so it is
/// not forgotten. Best effort, off the request's path.
pub fn owner_quarantined(root: &Root, repo_name: &str, classname: Option<&str>, test: &str, reason: Option<&str>) {
    if !beads_in_use(root) {
        return;
    }
    let (repo_name, classname, test, reason) = (repo_name.to_string(), classname.map(str::to_string), test.to_string(), reason.map(str::to_string));
    later(root, move |root| {
        let c = crate::store::open(&root.dir).ok();
        let key = test_issue_key(classname.as_deref(), &test);
        let label = crate::ci::test_label(classname.as_deref(), &test);
        let filed = c.as_ref().and_then(|c| crate::store::main_failure(c, &repo_name, &key).ok().flatten());
        let res = match filed.filter(|(id, _)| issue_open(root, &repo_name, id)) {
            Some((id, _)) => {
                post(root, &repo_name, &id, format!("`{label}` marked quarantined by an owner{}.", reason.as_deref().map(|r| format!(": {r}")).unwrap_or_default()));
                Ok(id)
            }
            None => create_issue(root, &repo_name, serde_json::json!({
                "title": format!("Quarantined test: {label}"),
                "issue_type": "bug",
                "priority": 1,
                "external_ref": key,
                "actor": AUTHOR,
                "description": format!("An owner quarantined `{label}` (mf-wqy.2){}: it warns instead of failing main and merge-queue batches until it passes on main again or the quarantine is lifted. `mf ci tests` lists it.", reason.as_deref().map(|r| format!(": {r}")).unwrap_or_default()),
            })),
        };
        match res {
            Ok(issue) => {
                if let Some(c) = &c {
                    let _ = crate::store::set_main_failure(c, &repo_name, &key, &issue, "fail");
                    let _ = crate::store::quarantine_set_issue(c, &repo_name, classname.as_deref(), &test, &issue);
                }
            }
            Err(e) => eprintln!("mf: filing {repo_name}'s quarantined test {test}: {e:#}"),
        }
    });
}

fn issue_open(root: &Root, repo: &str, id: &str) -> bool {
    bd(root, repo, "GET", &format!("/v0/beads/issues/{id}"), None).map(|v| v["status"].as_str() != Some("closed")).unwrap_or(false)
}

fn file_test_failure(
    root: &Root,
    c: Option<&rusqlite::Connection>,
    repo: &str,
    sha: &str,
    run: u64,
    job: &str,
    f: &crate::ci::FailedTest,
) -> Result<String> {
    let at = &sha[..12.min(sha.len())];
    let key = test_issue_key(f.classname.as_deref(), &f.test);
    let label = crate::ci::test_label(f.classname.as_deref(), &f.test);
    let filed = match c {
        Some(c) => crate::store::main_failure(c, repo, &key)?,
        None => None,
    };
    let place = match (&f.file, f.line) {
        (Some(file), Some(line)) => format!(" at `{file}:{line}`"),
        (Some(file), None) => format!(" at `{file}`"),
        _ => String::new(),
    };
    let issue = match filed.filter(|(id, _)| issue_open(root, repo, id)) {
        Some((id, _)) => {
            post(root, repo, &id, format!("`{label}` fails on main at `{at}` (run {run}, job `{job}`{place}); still quarantined, so batches warn on it instead of failing."));
            id
        }
        None => create_issue(root, repo, serde_json::json!({
            "title": format!("Quarantined test fails on main: {label}"),
            "issue_type": "bug",
            "priority": 1,
            "external_ref": key,
            "actor": AUTHOR,
            "description": format!("`{label}` fails on main at `{at}` (run {run}, job `{job}`{place}).\n\nMicroforge quarantined it (mf-wqy.2): main and merge-queue batches warn on it instead of failing, so batches fail only on new failures. It is lifted automatically when the test passes on main again; `mf ci tests` lists quarantined and flaky tests. Closing is the owner's."),
        }))?,
    };
    if let Some(c) = c {
        crate::store::set_main_failure(c, repo, &key, &issue, "fail")?;
        crate::store::quarantine_set_issue(c, repo, f.classname.as_deref(), &f.test, &issue)?;
    }
    Ok(issue)
}

#[allow(clippy::too_many_arguments)]
fn comment_test_pass(
    root: &Root,
    c: Option<&rusqlite::Connection>,
    repo: &str,
    sha: &str,
    run: u64,
    job: &str,
    classname: Option<&str>,
    test: &str,
) -> Result<Option<String>> {
    let key = test_issue_key(classname, test);
    let label = crate::ci::test_label(classname, test);
    let filed = match c {
        Some(c) => crate::store::main_failure(c, repo, &key)?,
        None => None,
    };
    let Some((id, _)) = filed else { return Ok(None) };
    let at = &sha[..12.min(sha.len())];
    post(root, repo, &id, format!("`{label}` passes on main again at `{at}` (run {run}, job `{job}`); quarantine lifted. This bug stays open: close it once you're sure."));
    if let Some(c) = c {
        crate::store::set_main_failure(c, repo, &key, &id, "pass")?;
    }
    Ok(Some(id))
}

/// Adds a comment to `issue` in `repo`'s Beads; a failure is logged. Call it off the request path.
fn post(root: &Root, repo: &str, issue: &str, text: String) {
    if let Err(e) = comment(root, repo, issue, text) {
        eprintln!("mf: a comment on {repo}'s {issue}: {e:#}");
    }
}

/// The Beads issue a merge closes: the one its branch name names, else the first one its new
/// commits name (the same `<prefix>-<hash>` rule as the orphans report). None if neither names one.
pub(crate) fn merge_issue(root: &Root, repo_name: &str, full_ref: &str, sha: &str, previous_main: Option<&str>) -> Option<String> {
    if let Some(id) = crate::base::issue_of(full_ref) {
        return Some(id);
    }
    let repo = crate::base::repo(root, repo_name).ok()?;
    let range = match previous_main {
        Some(m) => format!("{m}..{sha}"),
        None => format!("{sha}^!"),
    };
    let out = std::process::Command::new("git").arg("--git-dir").arg(&repo).args(["log", "--reverse", "--format=%B", &range]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    crate::orphans::named_issues(&text).into_iter().next()
}

/// How many days an undelivered Beads notice is kept before it is dropped with one log line.
const OUTBOX_DAYS: i64 = 7;

/// How long the outbox worker waits when a row is pending without a link backoff (e.g. Beads
/// returned 5xx).
const OUTBOX_RETRY: Duration = Duration::from_secs(5);

/// How long the worker sleeps when the table is empty.
const OUTBOX_IDLE: Duration = Duration::from_secs(30);

/// Wakes the outbox worker (mf-vz3g), counting wakes so a merge cannot be missed between a drain
/// and the worker's wait.
static OUTBOX_WAKE: (Mutex<u64>, Condvar) = (Mutex::new(0), Condvar::new());

#[derive(Default)]
struct RepoWait {
    failures: u32,
    next_at: Option<Instant>,
}

/// The outbox worker's own memory: one backoff per repo and the ids of rows finished but not
/// yet deleted from mf.db.
#[derive(Default)]
struct OutboxState {
    repos: HashMap<String, RepoWait>,
    finished: HashSet<i64>,
    /// When the time was last asked for and not confirmed.
    unconfirmed: Option<std::time::Instant>,
}

fn wake_outbox() {
    let (m, cv) = &OUTBOX_WAKE;
    *m.lock().unwrap() += 1;
    cv.notify_all();
}

/// Records a merge event in mf.db, directly after main moved: what must not change by waiting is
/// all here — repo, ref, sha, previous main, by, time, issue id, and whether the branch named it.
/// A failure is one log line; the merge itself has already landed.
pub(crate) fn record_merge(root: &Root, repo_name: &str, full_ref: &str, sha: &str, by: &str, previous_main: Option<&str>, at: i64) {
    if !beads_in_use(root) {
        return;
    }
    let Some(issue) = merge_issue(root, repo_name, full_ref, sha, previous_main) else { return };
    let branch_named = crate::base::issue_of(full_ref).as_deref() == Some(issue.as_str());
    let stored = crate::store::open(&root.dir).and_then(|c| crate::store::outbox_merge(&c, repo_name, &issue, full_ref, sha, by, previous_main, branch_named, at));
    match stored {
        Ok(()) => wake_outbox(),
        Err(e) => eprintln!("mf: recording {repo_name}'s merge of {full_ref} for Beads: {e:#}"),
    }
}

/// Starts the one outbox worker (mf-vz3g): leader only, looks at the table at start, and wakes as
/// soon as a merge records a row.
pub fn spawn_outbox(root: Root) {
    std::thread::spawn(move || {
        let mut seen = *OUTBOX_WAKE.0.lock().unwrap();
        let mut state = OutboxState::default();
        loop {
            let mut wait = OUTBOX_IDLE;
            crate::serve_lock::as_leader(|| {
                wait = drain_outbox(&root, chrono::Utc::now().timestamp(), &mut state);
            });
            let (m, cv) = &OUTBOX_WAKE;
            let g = m.lock().unwrap();
            if *g != seen {
                seen = *g;
                continue;
            }
            let (g, _) = cv.wait_timeout(g, wait).unwrap();
            seen = *g;
        }
    });
}

/// The merge comment: what merged, at which commit and by whom, and which other branches need main.
fn merge_comment_text(root: &Root, repo_name: &str, full_ref: &str, sha: &str, by: &str) -> String {
    let branch = full_ref.trim_start_matches("refs/heads/");
    let mut text = format!("Merged `{branch}` into main at `{}` (by {by}).", &sha[..12.min(sha.len())]);
    let Ok(repo) = crate::base::repo(root, repo_name) else { return text };
    if let Ok(others) = crate::git::branches_not_merged(&repo, sha) {
        let others: Vec<(String, String)> = others.into_iter().filter(|(f, _)| f != full_ref && f != crate::base::MAIN).collect();
        if !others.is_empty() {
            let conflicting: Vec<String> = others
                .iter()
                .filter(|(_, s)| crate::git::merge_state(&repo, sha, s).is_ok_and(|m| !m.conflicts.is_empty()))
                .map(|(f, _)| format!("`{}`", f.trim_start_matches("refs/heads/")))
                .collect();
            text.push_str(&format!("\n\n{} other branch(es) need main now", others.len()));
            if conflicting.is_empty() {
                text.push_str(", none conflicting.");
            } else {
                text.push_str(&format!("; these conflict with it: {}.", conflicting.join(", ")));
            }
        }
    }
    text
}

/// One page of a list answer: an array of items and no `has_more`, or unreadable. More pages than
/// mf reads means the answer is not known to be free (mf-vz3g).
fn list_items(root: &Root, repo: &str, path: &str, what: &str) -> std::result::Result<Vec<serde_json::Value>, BdError> {
    let v = bd_raw(root, repo, "GET", path, None)?;
    let items = v
        .get("items")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .ok_or_else(|| BdError::BadResponse { what: what.to_string(), why: "no items array".into() })?;
    if v.get("has_more").and_then(serde_json::Value::as_bool) == Some(true) {
        return Err(BdError::BadResponse { what: what.to_string(), why: "more pages than mf read".into() });
    }
    Ok(items)
}

/// What the close checks found before calling close.
enum CloseCheck {
    Ready(String),
    Stop(CloseResult),
}

/// What trying to close a merged issue came to.
#[derive(Debug, PartialEq, Eq)]
enum CloseResult {
    Closed,
    Epic,
    AlreadyClosed,
    Missing,
    /// Leave the bead open, post one comment saying why, and end this close row.
    LeftOpen(String),
    /// Its revision moved: check again next round; not a failure of the repo.
    Stale,
    /// Link/connection/5xx/408/429: the repo waits with growing backoff.
    Transient(String),
}

fn read_error(what: &str, e: BdError) -> CloseResult {
    if e.is_transient() {
        CloseResult::Transient(format!("reading its {what}: {}", e.detail()))
    } else {
        CloseResult::LeftOpen(format!("mf couldn't read its {what}: {}", e.detail()))
    }
}

fn updated_at_after(issue: &serde_json::Value, merge_at: i64) -> std::result::Result<bool, String> {
    let Some(s) = issue.get("updated_at").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()) else { return Ok(false) };
    let t = chrono::DateTime::parse_from_rfc3339(s).map_err(|e| format!("its updated_at {s:?} is unreadable ({e})"))?;
    Ok(t.timestamp() > merge_at)
}

/// Runs every check just before closing: not an epic, not already closed, untouched since the
/// merge, revision readable, no open children, no open blockers (only `blocks` edges, not a
/// parent or related bead). Any list with more pages than read is not known to be free.
fn check_closable(root: &Root, repo: &str, id: &str, merge_at: i64) -> CloseCheck {
    let issue = match try_issue_raw(root, repo, id) {
        Ok(Some(v)) => v,
        Ok(None) => return CloseCheck::Stop(CloseResult::Missing),
        Err(e) => return CloseCheck::Stop(read_error("issue", e)),
    };
    let Some(status) = issue["status"].as_str() else {
        return CloseCheck::Stop(CloseResult::LeftOpen("its status is unreadable".into()));
    };
    if status == "closed" {
        return CloseCheck::Stop(CloseResult::AlreadyClosed);
    }
    if issue["issue_type"].as_str() == Some("epic") {
        return CloseCheck::Stop(CloseResult::Epic);
    }
    match updated_at_after(&issue, merge_at) {
        Ok(true) => return CloseCheck::Stop(CloseResult::LeftOpen("it was updated after the merge, so it may have been reopened or worked on since; mf left it open".into())),
        Ok(false) => {}
        Err(why) => return CloseCheck::Stop(CloseResult::LeftOpen(why)),
    }
    let Some(revision) = issue["revision"].as_str().filter(|r| !r.is_empty()) else {
        return CloseCheck::Stop(CloseResult::LeftOpen("its revision is unreadable, so mf can't guard the close".into()));
    };
    let children = match list_items(root, repo, &format!("/v0/beads/issues?parent={id}"), "children") {
        Ok(v) => v,
        Err(e) => return CloseCheck::Stop(read_error("children", e)),
    };
    let open_children: Vec<String> = children
        .iter()
        .filter(|c| c["status"].as_str().unwrap_or("open") != "closed")
        .map(|c| c["id"].as_str().unwrap_or("?").to_string())
        .collect();
    if !open_children.is_empty() {
        return CloseCheck::Stop(CloseResult::LeftOpen(format!("it has open child issue(s): {}", open_children.join(", "))));
    }
    let related = match list_items(root, repo, &format!("/v0/beads/issues/{id}/related?direction=out"), "blockers") {
        Ok(v) => v,
        Err(e) => return CloseCheck::Stop(read_error("blockers", e)),
    };
    let open_blockers: Vec<String> = related
        .iter()
        .filter(|d| d["dependency_type"].as_str() == Some("blocks") && d["status"].as_str().unwrap_or("open") != "closed")
        .map(|d| d["id"].as_str().unwrap_or("?").to_string())
        .collect();
    if !open_blockers.is_empty() {
        return CloseCheck::Stop(CloseResult::LeftOpen(format!("it has open blocker(s): {}", open_blockers.join(", "))));
    }
    CloseCheck::Ready(revision.to_string())
}

/// Close `id` for a merge: checks first, then closes without force; force only on exactly the
/// `not_assignee` 409 and only when the branch named the bead. Both closes carry the revision just
/// read as `expected_version`; a stale revision is retried, never forced.
fn close_merged_issue(root: &Root, repo: &str, id: &str, reason: &str, branch_named: bool, merge_at: i64) -> CloseResult {
    let revision = match check_closable(root, repo, id, merge_at) {
        CloseCheck::Ready(r) => r,
        CloseCheck::Stop(result) => return result,
    };
    let first = close_raw(root, repo, id, reason, &revision, false);
    match first {
        Ok(()) => CloseResult::Closed,
        Err(e) if e.is_stale_revision() => CloseResult::Stale,
        Err(e) if e.is_not_assignee() => {
            if !branch_named {
                return CloseResult::LeftOpen("it is assigned to another actor and only the commit message named it (not the branch name), so mf won't force-close it".into());
            }
            // Check everything again right before forcing: Beads' force overrides its own child
            // and blocker checks.
            let revision = match check_closable(root, repo, id, merge_at) {
                CloseCheck::Ready(r) => r,
                CloseCheck::Stop(result) => return result,
            };
            match close_raw(root, repo, id, reason, &revision, true) {
                Ok(()) => CloseResult::Closed,
                Err(e) if e.is_stale_revision() => CloseResult::Stale,
                Err(e) if e.is_transient() => CloseResult::Transient(format!("forced close: {}", e.detail())),
                Err(e) => CloseResult::LeftOpen(format!("Beads refused the forced close: {}", e.detail())),
            }
        }
        Err(e) if e.is_transient() => CloseResult::Transient(format!("close: {}", e.detail())),
        Err(e) => CloseResult::LeftOpen(format!("Beads refused to close it: {}", e.detail())),
    }
}

/// One place decides after each row: finished (and whether Beads answered), checked again next
/// round, or the repo waits after a temporary failure.
enum RowOutcome {
    Done { answered: bool },
    Retry { wait: Duration, answered: bool },
    Wait(String),
}

/// Processes one outbox row; deleting the row is the drain's job, in one place with its log.
fn process_outbox_row(root: &Root, c: &rusqlite::Connection, row: &crate::store::OutboxRow) -> RowOutcome {
    match row.kind.as_str() {
        "merge" => {
            let (Some(issue), Some(full_ref), Some(sha), Some(by)) = (row.issue.as_deref(), row.git_ref.as_deref(), row.sha.as_deref(), row.actor.as_deref()) else {
                eprintln!("mf: dropping malformed Beads merge row {} in {}", row.id, row.repo);
                return RowOutcome::Done { answered: false };
            };
            let text = merge_comment_text(root, &row.repo, full_ref, sha, by);
            let comment_key = format!("merge-comment:{issue}:{sha}");
            let close_key = format!("close:{issue}:{sha}");
            let reason = format!("Merged to main at {sha}.");
            if let Err(e) = crate::store::outbox_expand_merge(c, row.id, &row.repo, issue, sha, &comment_key, &text, &close_key, &reason, row.branch_named, row.at) {
                eprintln!("mf: expanding {}'s merge row {}: {e:#}", row.repo, row.id);
                return RowOutcome::Retry { wait: OUTBOX_RETRY, answered: false };
            }
            RowOutcome::Done { answered: false }
        }
        "comment" => {
            let (Some(issue), Some(text)) = (row.issue.as_deref(), row.text.as_deref()) else {
                eprintln!("mf: dropping malformed Beads comment row {} in {}", row.id, row.repo);
                return RowOutcome::Done { answered: false };
            };
            match comment_raw(root, &row.repo, issue, text) {
                Ok(()) => RowOutcome::Done { answered: true },
                Err(e) if e.is_transient() => RowOutcome::Wait(format!("comment: {}", e.detail())),
                Err(e) => {
                    // A final 4xx (or an untrustworthy answer) ends this row with one log line.
                    eprintln!("mf: dropping {repo}'s comment on {issue}: {}", e.detail(), repo = row.repo);
                    RowOutcome::Done { answered: true }
                }
            }
        }
        "close" => {
            let (Some(issue), Some(sha)) = (row.issue.as_deref(), row.sha.as_deref()) else {
                eprintln!("mf: dropping malformed Beads close row {} in {}", row.id, row.repo);
                return RowOutcome::Done { answered: false };
            };
            let reason = row.text.as_deref().unwrap_or("Merged to main.");
            match close_merged_issue(root, &row.repo, issue, reason, row.branch_named, row.at) {
                CloseResult::Closed | CloseResult::Epic | CloseResult::AlreadyClosed => {
                    RowOutcome::Done { answered: true }
                }
                CloseResult::Missing => {
                    eprintln!("mf: dropping {repo}'s close of {issue}: Beads has no such issue", repo = row.repo);
                    RowOutcome::Done { answered: true }
                }
                CloseResult::LeftOpen(why) => {
                    eprintln!("mf: leaving {repo}'s {issue} open after the merge: {why}", repo = row.repo);
                    let text = format!("Left `{issue}` open after merging at `{}`: {why}.", &sha[..12.min(sha.len())]);
                    if let Err(e) = crate::store::outbox_left_open(c, row.id, &row.repo, issue, sha, &text, row.at) {
                        eprintln!("mf: queueing {repo}'s left-open comment on {issue}: {e:#}", repo = row.repo);
                        return RowOutcome::Retry { wait: OUTBOX_RETRY, answered: true };
                    }
                    RowOutcome::Done { answered: true }
                }
                CloseResult::Stale => RowOutcome::Retry { wait: OUTBOX_RETRY, answered: true },
                CloseResult::Transient(why) => RowOutcome::Wait(why),
            }
        }
        other => {
            eprintln!("mf: dropping unknown Beads outbox row {} kind {other} in {}", row.id, row.repo);
            RowOutcome::Done { answered: false }
        }
    }
}

/// How long a time that couldn't be confirmed is not asked for again: the drain comes round every
/// few seconds, and asking can take as long.
const ASK_AGAIN: Duration = Duration::from_secs(300);

/// Rows older than this are dropped now; None keeps them all. A row goes for its age only on a
/// time confirmed in this call (clock.rs). Only the lack of one is remembered, so nothing
/// remembered ever drops a row.
fn outbox_cutoff(root: &Root, c: &rusqlite::Connection, now_secs: i64, state: &mut OutboxState) -> Option<i64> {
    match crate::store::outbox_has_older(c, now_secs - OUTBOX_DAYS * 86400) {
        Ok(true) => {}
        Ok(false) => return None,
        Err(e) => {
            eprintln!("mf: looking for old Beads outbox rows: {e:#}");
            return None;
        }
    }
    if state.unconfirmed.is_some_and(|at| at.elapsed() < ASK_AGAIN) {
        return None;
    }
    match crate::clock::confirm(root) {
        Ok(now) => {
            state.unconfirmed = None;
            Some(now.timestamp() - OUTBOX_DAYS * 86400)
        }
        Err(why) => {
            // Said once, until a time has been confirmed again.
            if state.unconfirmed.is_none() {
                eprintln!("mf: old Beads notices are kept: {why}");
            }
            state.unconfirmed = Some(std::time::Instant::now());
            None
        }
    }
}

/// Drains every due pending Beads notice once, returning how long until the next look. Expired
/// rows (older than seven days) are dropped with one log line each.
fn drain_outbox(root: &Root, now_secs: i64, state: &mut OutboxState) -> Duration {
    let c = match crate::store::open(&root.dir) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mf: opening mf.db for Beads outbox: {e:#}");
            return OUTBOX_RETRY;
        }
    };
    if let Some(cutoff) = outbox_cutoff(root, &c, now_secs, state) {
        match crate::store::outbox_expire(&c, cutoff) {
            Ok(expired) => {
                for r in expired {
                    eprintln!("mf: dropping {} for {repo}'s {} after {OUTBOX_DAYS} days in Beads outbox", r.kind, r.issue.as_deref().unwrap_or(&r.key), repo = r.repo);
                }
            }
            Err(e) => eprintln!("mf: expiring Beads outbox rows: {e:#}"),
        }
    }
    let mut visited = HashSet::new();
    let mut next: Option<Duration> = None;
    loop {
        let rows = match crate::store::outbox_rows(&c) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("mf: reading Beads outbox: {e:#}");
                return OUTBOX_RETRY;
            }
        };
        let Some(row) = rows.into_iter().find(|r| !visited.contains(&r.id)) else { break };
        visited.insert(row.id);
        let issue = row.issue.as_deref().unwrap_or(&row.key);
        if state.finished.contains(&row.id) {
            match crate::store::outbox_delete(&c, row.id) {
                Ok(()) => {
                    state.finished.remove(&row.id);
                }
                Err(e) => {
                    eprintln!("mf: deleting Beads outbox row {}: {e:#}", row.id);
                    next = Some(next.map_or(OUTBOX_RETRY, |n| n.min(OUTBOX_RETRY)));
                }
            }
            continue;
        }
        if let Some(wait) = repo_wait(state, &row.repo) {
            next = Some(next.map_or(wait, |n| n.min(wait)));
            continue;
        }
        match process_outbox_row(root, &c, &row) {
            RowOutcome::Done { answered } => {
                if answered {
                    outbox_ok(state, &row.repo, issue);
                }
                match crate::store::outbox_delete(&c, row.id) {
                    Ok(()) => {
                        state.finished.remove(&row.id);
                    }
                    Err(e) => {
                        eprintln!("mf: deleting Beads outbox row {}: {e:#}", row.id);
                        state.finished.insert(row.id);
                        next = Some(next.map_or(OUTBOX_RETRY, |n| n.min(OUTBOX_RETRY)));
                    }
                }
            }
            RowOutcome::Retry { wait, answered } => {
                if answered {
                    outbox_ok(state, &row.repo, issue);
                }
                next = Some(next.map_or(wait, |n| n.min(wait)));
            }
            RowOutcome::Wait(what) => {
                let wait = outbox_failed(state, &row.repo, issue, &what);
                next = Some(next.map_or(wait, |n| n.min(wait)));
            }
        }
    }
    match (crate::store::outbox_rows(&c), next) {
        (Ok(rows), _) if rows.is_empty() => OUTBOX_IDLE,
        (Ok(rows), next) => {
            let waiting = rows.iter().filter_map(|r| repo_wait(state, &r.repo)).min();
            match (waiting, next) {
                (Some(a), Some(b)) => a.min(b),
                (Some(a), None) => a,
                (None, Some(b)) => b,
                (None, None) => OUTBOX_RETRY,
            }
        }
        _ => next.unwrap_or(OUTBOX_RETRY),
    }
}

fn outbox_failed(state: &mut OutboxState, repo: &str, issue: &str, what: &str) -> Duration {
    let now = clock_now();
    let w = state.repos.entry(repo.to_string()).or_default();
    let first = w.failures == 0;
    w.failures = w.failures.saturating_add(1);
    let delay = retry_delay(w.failures);
    w.next_at = Some(now + delay);
    if first {
        eprintln!("mf: Beads for {repo}'s {issue} failed: {what} (waiting {}s)", delay.as_secs().max(1));
    }
    delay
}

fn outbox_ok(state: &mut OutboxState, repo: &str, issue: &str) {
    if state.repos.remove(repo).is_some() {
        eprintln!("mf: Beads for {repo} works again (on {issue})");
    }
}

fn outbox_wait(state: &OutboxState, repo: &str) -> Option<Duration> {
    let next = state.repos.get(repo)?.next_at?;
    let now = clock_now();
    (now < next).then(|| next.duration_since(now))
}

fn repo_wait(state: &OutboxState, repo: &str) -> Option<Duration> {
    match (outbox_wait(state, repo), link_retry_after(repo)) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Test-only: drain the outbox now, returning the next wait.
#[cfg(test)]
fn drain_outbox_for_test(root: &Root, state: &mut OutboxState) -> Duration {
    drain_outbox(root, chrono::Utc::now().timestamp(), state)
}

/// A branch's CI state as mf-pvx.6 compares it: `pass`, or the failing jobs.
fn state_of(note: &CiNote) -> Option<String> {
    match note.status.as_str() {
        "pass" => Some("pass".into()),
        "fail" | "error" => {
            let mut failed: Vec<&str> = note.jobs.iter().filter(|j| matches!(j.status.as_str(), "fail" | "error")).map(|j| j.job.as_str()).collect();
            failed.sort();
            Some(format!("fail:{}", failed.join(",")))
        }
        _ => None,
    }
}

/// A branch's run is in (mf-pvx.6): a comment on its issue only when its state changed since
/// the last one mf wrote: its first red run, a different set of failing jobs, green again.
pub fn ci_finished(root: &Root, repo_name: &str, full_ref: &str, note: &CiNote) {
    if !beads_in_use(root) {
        return;
    }
    let Some(issue) = crate::base::issue_of(full_ref) else { return };
    let Some(now) = state_of(note) else { return };
    let Ok(c) = crate::store::open(&root.dir) else { return };
    let before = crate::store::issue_ci_state(&c, repo_name, full_ref).ok().flatten();
    if before.as_deref() == Some(now.as_str()) {
        return;
    }
    if let Err(e) = crate::store::set_issue_ci_state(&c, repo_name, full_ref, &now) {
        eprintln!("mf: recording {repo_name} {full_ref}'s CI state: {e:#}");
        return;
    }
    let branch = full_ref.trim_start_matches("refs/heads/");
    let at = &note.sha[..12.min(note.sha.len())];
    let text = if now == "pass" {
        if before.is_none() {
            return; // green from the start: nothing to say
        }
        format!("CI passes again on `{branch}` at `{at}` (run {}).", note.run)
    } else {
        let mut t = format!("## CI failed on `{branch}` at `{at}` (run {})\n\n| job | result | summary |\n|---|---|---|\n", note.run);
        for j in note.jobs.iter().filter(|j| matches!(j.status.as_str(), "fail" | "error")) {
            let summary = j.summary.as_deref().unwrap_or("").replace('|', "\\|").replace('\n', " ");
            t.push_str(&format!("| `{}` | {} | {} |\n", j.job, j.status, summary));
        }
        if before.as_deref().is_some_and(|b| b.starts_with("fail:")) {
            t.push_str("\nA different set of jobs fails than in mf's last comment.\n");
        }
        t.push_str(&format!("\n`mf ci log {}` has the logs.", note.run));
        t
    };
    let repo_name = repo_name.to_string();
    later(root, move |root| post(root, &repo_name, &issue, text));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn failed_and_fixed_tests_file_and_update_their_own_beads_issue() {
        // mf-wqy.2: a failed test on main files an issue once and comments on later runs; a pass
        // on main comments that it passed again (and mf keeps the issue open for its owner).
        let f = crate::testfx::fx();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let calls: Arc<Mutex<Vec<(String, String, serde_json::Value)>>> = Arc::default();
        let seen = calls.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                let _ = std::io::Read::read_to_string(req.as_reader(), &mut body);
                let v: serde_json::Value = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                let (m, u) = (req.method().as_str().to_string(), req.url().to_string());
                seen.lock().unwrap().push((m, u.clone(), v));
                let answer = if u.starts_with("/v0/beads/issues?") || u.starts_with("/v0/beads/issues/is-") && req.method() == &tiny_http::Method::Get {
                    r#"{"id":"is-7","status":"open"}"#.to_string()
                } else if u == "/v0/beads/issues" {
                    r#"{"id":"is-7"}"#.to_string()
                } else {
                    "{}".to_string()
                };
                let _ = req.respond(tiny_http::Response::from_string(answer));
            }
        });
        std::fs::write(&f.forge.root.config, format!("[beads]\nurl = \"http://127.0.0.1:{port}\"\n")).unwrap();
        let sha = f.commit("main", Some("main"), "x");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::quarantine_add(&c, "r", None, "tests::slow", Some("src/lib.rs"), Some(8), "main", None, None, Some(3), Some("ci/test"), 100).unwrap();
        let failed = vec![crate::ci::FailedTest { test: "tests::slow".into(), classname: None, file: Some("src/lib.rs".into()), line: Some(8) }];
        main_tests_finished(&f.forge.root, "r", &sha, 3, "ci/test", failed.clone(), vec![(None, "tests::slow".into())], vec![]);
        let wait = |what: &str, ok: &dyn Fn() -> bool| {
            let until = Instant::now() + Duration::from_secs(20);
            while !ok() {
                assert!(Instant::now() < until, "never: {what}: {:?}", calls.lock().unwrap());
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        wait("the test's issue filed", &|| {
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            crate::store::quarantine_get(&c, "r", None, "tests::slow").ok().flatten().and_then(|q| q.issue) == Some("is-7".into())
        });
        let created = calls.lock().unwrap().iter().find(|(m, u, _)| m == "POST" && u == "/v0/beads/issues").cloned().unwrap();
        assert_eq!((created.2["external_ref"].as_str(), created.2["issue_type"].as_str()), (Some("test:tests::slow"), Some("bug")), "{}", created.2);
        assert!(created.2["description"].as_str().unwrap().contains("src/lib.rs:8"), "{}", created.2);
        // A second failing run comments on the same open issue, not a new bug.
        main_tests_finished(&f.forge.root, "r", &sha, 4, "ci/test", failed, vec![], vec![]);
        wait("the second failure commented", &|| calls.lock().unwrap().iter().filter(|(m, u, _)| m == "POST" && u == "/v0/beads/issues/is-7/comments").count() >= 1);
        assert_eq!(calls.lock().unwrap().iter().filter(|(m, u, _)| m == "POST" && u == "/v0/beads/issues").count(), 1);
        // Passing on main comments again and marks it passing in mf's record.
        main_tests_finished(&f.forge.root, "r", &sha, 5, "ci/test", vec![], vec![], vec![(None, "tests::slow".into())]);
        wait("the pass commented", &|| calls.lock().unwrap().iter().filter(|(m, u, _)| m == "POST" && u == "/v0/beads/issues/is-7/comments").count() >= 2);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(crate::store::main_failure(&c, "r", "test:tests::slow").unwrap().map(|(_, s)| s).as_deref(), Some("pass"));
        let last = calls.lock().unwrap().iter().rev().find(|(_, u, _)| u == "/v0/beads/issues/is-7/comments").unwrap().clone();

        assert!(last.2["text"].as_str().unwrap().contains("passes on main"), "{}", last.2);
    }

    // --- mf-vz3g: link backoff, force close checks, and the durable Beads outbox ---

    use crate::config::Root;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::MutexGuard;
    use std::time::Instant;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    struct TestHooks {
        _guard: MutexGuard<'static, ()>,
    }

    impl Drop for TestHooks {
        fn drop(&mut self) {
            *LINKS.lock().unwrap() = None;
            *TEST_CLOCK.lock().unwrap() = None;
            *TEST_LINK.lock().unwrap() = None;
        }
    }

    fn test_hooks() -> TestHooks {
        let guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        *LINKS.lock().unwrap() = None;
        *TEST_CLOCK.lock().unwrap() = Some(TestClock { now: Instant::now() });
        *TEST_LINK.lock().unwrap() = None;
        TestHooks { _guard: guard }
    }

    fn advance(d: Duration) {
        if let Some(c) = TEST_CLOCK.lock().unwrap().as_mut() {
            c.now += d;
        }
    }

    fn test_now() -> Instant {
        TEST_CLOCK.lock().unwrap().as_ref().expect("test clock").now
    }

    fn link_hook(f: impl Fn(&Root, &str) -> Result<String> + Send + Sync + 'static) {
        *TEST_LINK.lock().unwrap() = Some(Arc::new(f));
    }

    fn no_beads_config(root: &Root) {
        std::fs::write(&root.config, "").unwrap();
    }

    fn set_beads_url(root: &Root, url: &str) {
        std::fs::write(&root.config, format!("[beads]\nurl = \"{url}\"\n")).unwrap();
    }

    #[test]
    fn beads_in_use_comes_from_server_settings_without_looking_at_the_repo() {
        let f = crate::testfx::fx();
        let rows = || crate::store::outbox_rows(&crate::store::open(&f.forge.root.dir).unwrap()).unwrap().len();
        // A plain bwrap server with no [beads] url and no [ci.spawn] gateway: quiet.
        std::fs::write(&f.forge.root.config, "[ci]\nsandbox = \"bwrap\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/bin:/bin\"\nHOME = \"/tmp\"\n").unwrap();
        assert!(!beads_in_use(&f.forge.root));
        record_merge(&f.forge.root, "r", "refs/heads/agent/mf-9-work", SHA, "alex", None, merge_at());
        assert_eq!(rows(), 0, "no Beads, no outbox row");
        // [ci.spawn] gateway: Beads is in use, no metadata file needed.
        std::fs::write(&f.forge.root.config, "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"512m\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"http://gw/mcp\"\nfeed_port = 8471\nstart_timeout_s = 300\n").unwrap();
        assert!(beads_in_use(&f.forge.root));
        record_merge(&f.forge.root, "r", "refs/heads/agent/mf-9-work", SHA, "alex", None, merge_at());
        assert_eq!(rows(), 1, "gateway configured: outbox row as before");
        // [beads] url alone turns it on and the link error no longer mentions repo metadata.
        set_beads_url(&f.forge.root, "http://beads.example");
        assert!(beads_in_use(&f.forge.root));
        let e = format!("{:#}", link(&f.forge.root, "r").unwrap_err());
        assert!(e.contains("[beads] url") && e.contains("[ci.spawn] gateway") && !e.contains(".beads/metadata.json"), "{e}");
        // Unreadable settings count as in use, never as a plain install.
        std::fs::write(&f.forge.root.config, "[ci\n").unwrap();
        assert!(beads_in_use(&f.forge.root));
        record_merge(&f.forge.root, "r", "refs/heads/agent/mf-10-work", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "alex", None, merge_at());
        assert_eq!(rows(), 2, "unreadable settings behave as before");
    }

    #[test]
    fn a_failed_link_backs_off_from_seconds_to_an_hour_and_an_operator_wait_keeps_the_hour() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        no_beads_config(&f.forge.root);
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        link_hook(move |_root, _repo| {
            let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
            if n <= 2 {
                Err(anyhow::anyhow!("link refused ({n})"))
            } else {
                Ok("http://working.example".into())
            }
        });
        let repo = "backoff-repo";
        let e = base_url(&f.forge.root, repo).unwrap_err();
        assert!(e.to_string().contains("link refused"), "{e}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // First retry waits 5s: still refused before then, without calling link again.
        advance(Duration::from_secs(4));
        assert!(base_url(&f.forge.root, repo).is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        advance(Duration::from_secs(1));
        assert!(base_url(&f.forge.root, repo).is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 2, "the second failure");
        // Second wait doubled to 10s.
        advance(Duration::from_secs(9));
        assert!(base_url(&f.forge.root, repo).is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        advance(Duration::from_secs(1));
        assert_eq!(base_url(&f.forge.root, repo).unwrap(), "http://working.example");
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // Success reset the backoff: after the link is dropped, the next failure waits 5s again.
        invalidate_link(repo, "http://working.example");
        let op = Arc::new(AtomicUsize::new(0));
        let op_seen = op.clone();
        link_hook(move |_root, _repo| {
            op_seen.fetch_add(1, Ordering::SeqCst);
            Err(anyhow::anyhow!("the link to bd-x.beads waits for an operator: await_grant r-1"))
        });
        advance(Duration::from_secs(5));
        assert!(base_url(&f.forge.root, repo).is_err());
        assert_eq!(op.load(Ordering::SeqCst), 1);
        // An operator wait keeps the full hour, not the growing short wait.
        advance(Duration::from_secs(3599));
        assert!(base_url(&f.forge.root, repo).is_err());
        assert_eq!(op.load(Ordering::SeqCst), 1, "still left alone until the hour");
        advance(Duration::from_secs(1));
        assert!(base_url(&f.forge.root, repo).is_err());
        assert_eq!(op.load(Ordering::SeqCst), 2, "tried again after the hour");
    }

    #[test]
    fn a_failed_link_beside_a_working_one_leaves_the_working_one() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        no_beads_config(&f.forge.root);
        let calls = Arc::new(AtomicUsize::new(0));
        let second = Arc::new((Mutex::new(false), Condvar::new()));
        let (seen, second_hook) = (calls.clone(), second.clone());
        link_hook(move |_root, _repo| {
            let n = seen.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Wait briefly for a concurrent second link attempt (what the old unlocked code
                // did); if it comes, this one succeeds and the second fails, and the failure must
                // not replace the working URL.
                let (m, cv) = &*second_hook;
                let g = m.lock().unwrap();
                let (mut g, _) = cv.wait_timeout(g, Duration::from_millis(120)).unwrap();
                *g = true;
                std::thread::sleep(Duration::from_millis(60));
                Ok("http://working.example".into())
            } else {
                let (m, cv) = &*second_hook;
                *m.lock().unwrap() = true;
                cv.notify_all();
                std::thread::sleep(Duration::from_millis(120));
                Err(anyhow::anyhow!("this second link failed"))
            }
        });
        let root = f.forge.root.clone();
        let root2 = root.clone();
        let a = std::thread::spawn(move || base_url(&root, "concurrent-repo"));
        // Give the first thread time to enter link, then start the second.
        std::thread::sleep(Duration::from_millis(20));
        let b = std::thread::spawn(move || base_url(&root2, "concurrent-repo"));
        let ra = a.join().unwrap();
        let rb = b.join().unwrap();
        assert_eq!(ra.unwrap(), "http://working.example", "first link");
        assert_eq!(rb.unwrap(), "http://working.example", "the second caller waited for the working link");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "only one link attempt ran");
        assert_eq!(base_url(&f.forge.root, "concurrent-repo").unwrap(), "http://working.example");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[derive(Default)]
    struct FakeState {
        issues: HashMap<String, serde_json::Value>,
        children: HashMap<String, Vec<serde_json::Value>>,
        related: HashMap<String, Vec<serde_json::Value>>,
        comments: Vec<(String, serde_json::Value)>,
        closes: Vec<(String, serde_json::Value)>,
        related_bad: Option<(u16, String)>,
        children_bad: Option<(u16, String)>,
        related_has_more: bool,
        children_has_more: bool,
        comment_fail: Option<(u16, String)>,
        comment_fail_for: Option<String>,
        comment_attempts: Vec<String>,
        events: Vec<String>,
        close_409: Option<String>,
        reject_expected_version: Option<String>,
    }

    struct FakeBeads {
        url: String,
        state: Arc<Mutex<FakeState>>,
    }

    fn problem_body(status: u16, code: &str, detail: &str) -> String {
        serde_json::json!({
            "code": code, "detail": detail, "request_id": "test-request", "status": status,
            "title": match status { 404 => "Not Found", 409 => "Conflict", _ => "Error" },
        })
        .to_string()
    }

    const REV: &str = "-7014210327926622778";

    fn issue_json(id: &str, status: &str, issue_type: &str, assignee: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "title": id, "status": status, "issue_type": issue_type,
            "assignee": assignee, "updated_at": "2020-01-01T00:00:00Z", "revision": REV, "priority": 2,
        })
    }

    fn blocker(id: &str, status: &str, dep_type: &str) -> serde_json::Value {
        serde_json::json!({ "id": id, "title": id, "status": status, "issue_type": "task", "dependency_type": dep_type })
    }

    fn fake_beads() -> FakeBeads {
        let state: Arc<Mutex<FakeState>> = Arc::default();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let st = state.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                let _ = std::io::Read::read_to_string(req.as_reader(), &mut body);
                let body_v: serde_json::Value = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                let method = req.method().as_str().to_string();
                let path = req.url().to_string();
                let (status, answer) = {
                    let mut st = st.lock().unwrap();
                    match (method.as_str(), path.as_str()) {
                        ("GET", p) if p.starts_with("/v0/beads/issues?parent=") => {
                            let parent = p.split("parent=").nth(1).unwrap_or("").split('&').next().unwrap_or("");
                            if let Some((code, raw)) = st.children_bad.clone() {
                                (code, raw)
                            } else {
                                let items = st.children.get(parent).cloned().unwrap_or_default();
                                let mut v = serde_json::json!({ "items": items });
                                if st.children_has_more {
                                    v["has_more"] = serde_json::json!(true);
                                    v["next_cursor"] = serde_json::json!("more");
                                }
                                (200, v.to_string())
                            }
                        }
                        ("GET", p) if p.starts_with("/v0/beads/issues/") && p.contains("/related?direction=out") => {
                            let id = p.trim_start_matches("/v0/beads/issues/").split('/').next().unwrap_or("");
                            if let Some((code, raw)) = st.related_bad.clone() {
                                (code, raw)
                            } else {
                                let items = st.related.get(id).cloned().unwrap_or_default();
                                let mut v = serde_json::json!({ "items": items });
                                if st.related_has_more {
                                    v["has_more"] = serde_json::json!(true);
                                    v["next_cursor"] = serde_json::json!("more");
                                }
                                (200, v.to_string())
                            }
                        }
                        ("GET", p) if p.starts_with("/v0/beads/issues/") => {
                            let id = p.trim_start_matches("/v0/beads/issues/");
                            match st.issues.get(id) {
                                Some(v) => (200, v.to_string()),
                                None => (404, problem_body(404, "not_found", "no issue or wisp with that id")),
                            }
                        }
                        ("POST", p) if p.starts_with("/v0/beads/issues/") && p.ends_with("/comments") => {
                            let id = p.trim_start_matches("/v0/beads/issues/").trim_end_matches("/comments").to_string();
                            st.comment_attempts.push(id.clone());
                            st.events.push(format!("comment:{id}"));
                            let only = st.comment_fail_for.as_deref().is_none_or(|only| only == id);
                            if only {
                                if let Some((code, raw)) = st.comment_fail.clone() {
                                    (code, raw)
                                } else {
                                    st.comments.push((id, body_v.clone()));
                                    (200, "{}".into())
                                }
                            } else {
                                st.comments.push((id, body_v.clone()));
                                (200, "{}".into())
                            }
                        }
                        ("POST", p) if p.starts_with("/v0/beads/issues/") && p.ends_with(":close") => {
                            let id = p.trim_start_matches("/v0/beads/issues/").trim_end_matches(":close").to_string();
                            st.closes.push((id.clone(), body_v.clone()));
                            st.events.push(format!("close:{id}"));
                            if let Some(code) = st.close_409.clone() {
                                (409, problem_body(409, &code, "another refusal"))
                            } else if st.reject_expected_version.as_deref().is_some_and(|r| body_v["expected_version"].as_str() == Some(r)) {
                                (409, problem_body(409, "precondition_failed", "precondition failed"))
                            } else {
                                match st.issues.get_mut(&id) {
                                    None => (404, problem_body(404, "not_found", "no issue or wisp with that id")),
                                    Some(issue) => {
                                        let assignee = issue["assignee"].as_str().unwrap_or("");
                                        let actor = body_v["actor"].as_str().unwrap_or("");
                                        if !assignee.is_empty() && assignee != actor && body_v["force"].as_bool() != Some(true) {
                                            (409, problem_body(409, "not_assignee", "this issue is assigned to another actor; reclaim it, or close with force"))
                                        } else {
                                            issue["status"] = serde_json::json!("closed");
                                            issue["revision"] = serde_json::json!("11");
                                            (200, issue.to_string())
                                        }
                                    }
                                }
                            }
                        }
                        _ => (404, problem_body(404, "not_found", "no route")),
                    }
                };
                let resp = tiny_http::Response::from_string(answer)
                    .with_status_code(status)
                    .with_header(tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap());
                let _ = req.respond(resp);
            }
        });
        FakeBeads { url: format!("http://127.0.0.1:{port}"), state }
    }

    fn merge_at() -> i64 {
        chrono::Utc::now().timestamp() - 3600
    }
    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    impl FakeBeads {
        fn add(&self, id: &str, issue: serde_json::Value) {
            self.state.lock().unwrap().issues.insert(id.to_string(), issue);
        }
        fn issue(&self, id: &str) -> serde_json::Value {
            self.state.lock().unwrap().issues.get(id).cloned().unwrap_or(serde_json::Value::Null)
        }
        fn comments(&self) -> Vec<(String, serde_json::Value)> {
            self.state.lock().unwrap().comments.clone()
        }
        fn closes(&self) -> Vec<(String, serde_json::Value)> {
            self.state.lock().unwrap().closes.clone()
        }
        fn comment_attempts(&self) -> Vec<String> {
            self.state.lock().unwrap().comment_attempts.clone()
        }
        fn events(&self) -> Vec<String> {
            self.state.lock().unwrap().events.clone()
        }
        fn related(&self, id: &str, items: Vec<serde_json::Value>) {
            self.state.lock().unwrap().related.insert(id.to_string(), items);
        }
        fn children(&self, id: &str, items: Vec<serde_json::Value>) {
            self.state.lock().unwrap().children.insert(id.to_string(), items);
        }
    }

    fn merge_named(root: &Root, repo: &str, issue: &str, sha: &str, state: &mut OutboxState) {
        let full_ref = format!("refs/heads/agent/{issue}-work");
        record_merge(root, repo, &full_ref, sha, "alex", Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"), merge_at());
        drain_outbox_for_test(root, state);
    }

    #[test]
    fn a_claimed_issue_with_no_blockers_is_force_closed_with_the_revision_checked() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        let bd = fake_beads();
        let mut state = OutboxState::default();
        set_beads_url(&f.forge.root, &bd.url);
        bd.add("mf-9", issue_json("mf-9", "in_progress", "feature", "someone"));
        merge_named(&f.forge.root, "r", "mf-9", SHA, &mut state);
        assert_eq!(bd.issue("mf-9")["status"], "closed");
        let closes = bd.closes();
        assert_eq!(closes.len(), 2, "close without force, then the forced close: {closes:?}");
        assert_eq!(closes[0].1["force"], serde_json::Value::Null, "first close is unforced: {}", closes[0].1);
        assert_eq!(closes[0].1["expected_version"], REV, "{}", closes[0].1);
        assert_eq!(closes[0].1["actor"], "microforge");
        assert_eq!(closes[0].1["reason"], format!("Merged to main at {SHA}."));
        assert_eq!(closes[1].1["force"], true, "{}", closes[1].1);
        assert_eq!(closes[1].1["expected_version"], REV, "{}", closes[1].1);
        assert_eq!(bd.comments().len(), 1, "only the merge comment, no left-open comment");
        assert!(bd.comments()[0].1["text"].as_str().unwrap().contains("Merged `agent/mf-9-work`"));
    }

    #[test]
    fn a_claimed_issue_with_an_open_blocker_stays_open_with_one_comment_why() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        let bd = fake_beads();
        let mut state = OutboxState::default();
        set_beads_url(&f.forge.root, &bd.url);
        bd.add("mf-9", issue_json("mf-9", "in_progress", "feature", "someone"));
        bd.related("mf-9", vec![blocker("mf-1", "open", "blocks"), blocker("mf-parent", "open", "parent-child"), blocker("mf-rel", "open", "related")]);
        merge_named(&f.forge.root, "r", "mf-9", SHA, &mut state);
        assert_eq!(bd.issue("mf-9")["status"], "in_progress", "not closed");
        assert!(bd.closes().is_empty(), "never even tried to close: {:?}", bd.closes());
        let comments = bd.comments();
        assert_eq!(comments.len(), 2, "the merge comment and one left-open comment: {comments:?}");
        assert!(comments.iter().any(|(_, c)| c["text"].as_str().unwrap().contains("open blocker(s): mf-1")), "{comments:?}");
        assert!(comments.iter().all(|(_, c)| !c["text"].as_str().unwrap().contains("parent-child")), "parent/related aren't blockers: {comments:?}");
    }

    #[test]
    fn blockers_or_children_that_cannot_be_read_leave_the_issue_open() {
        let _h = test_hooks();
        for (related_bad, children_bad, what) in [
            (Some((200, "not json".to_string())), None, "blockers"),
            (Some((200, serde_json::json!({"items": [], "has_more": true, "next_cursor": "x"}).to_string())), None, "blockers"),
            (None, Some((200, "not json".to_string())), "children"),
            (None, Some((200, serde_json::json!({"items": [], "has_more": true, "next_cursor": "x"}).to_string())), "children"),
        ] {
            let f = crate::testfx::fx();
            let bd = fake_beads();
        let mut state = OutboxState::default();
            set_beads_url(&f.forge.root, &bd.url);
            bd.add("mf-9", issue_json("mf-9", "open", "feature", ""));
            {
                let mut st = bd.state.lock().unwrap();
                st.related_bad = related_bad.clone();
                st.children_bad = children_bad.clone();
            }
            merge_named(&f.forge.root, "r", "mf-9", SHA, &mut state);
            assert_eq!(bd.issue("mf-9")["status"], "open", "{what} unreadable must not close");
            assert!(bd.closes().is_empty(), "{what}: no close attempt: {:?}", bd.closes());
            let comments = bd.comments();
            assert_eq!(comments.len(), 2, "{what}: merge comment + one why: {comments:?}");
            assert!(comments.iter().any(|(_, c)| c["text"].as_str().unwrap().contains(&format!("couldn't read its {what}"))), "{what}: {comments:?}");
        }
    }

    #[test]
    fn epics_and_issues_with_open_children_stay_open_without_a_comment_for_an_epic() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        let bd = fake_beads();
        let mut state = OutboxState::default();
        set_beads_url(&f.forge.root, &bd.url);
        bd.add("mf-20", issue_json("mf-20", "open", "epic", ""));
        bd.add("mf-21", issue_json("mf-21", "open", "feature", ""));
        bd.children("mf-21", vec![issue_json("mf-21.1", "open", "task", "")]);
        merge_named(&f.forge.root, "r", "mf-20", SHA, &mut state);
        assert_eq!(bd.issue("mf-20")["status"], "open");
        assert!(bd.closes().is_empty());
        assert_eq!(bd.comments().len(), 1, "just the merge comment: {:?}", bd.comments());
        merge_named(&f.forge.root, "r", "mf-21", SHA, &mut state);
        assert_eq!(bd.issue("mf-21")["status"], "open");
        assert!(bd.closes().is_empty());
        let comments = bd.comments();
        assert_eq!(comments.len(), 3, "merge comment for mf-21 + one why: {comments:?}");
        assert!(comments.iter().any(|(_, c)| c["text"].as_str().unwrap().contains("open child issue(s): mf-21.1")), "{comments:?}");
    }

    #[test]
    fn another_409_is_never_forced_and_is_commented_once() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        let bd = fake_beads();
        let mut state = OutboxState::default();
        set_beads_url(&f.forge.root, &bd.url);
        bd.add("mf-9", issue_json("mf-9", "in_progress", "feature", "someone"));
        bd.state.lock().unwrap().close_409 = Some("not_closable".into());
        merge_named(&f.forge.root, "r", "mf-9", SHA, &mut state);
        assert_eq!(bd.issue("mf-9")["status"], "in_progress");
        let closes = bd.closes();
        assert_eq!(closes.len(), 1, "force is only for not_assignee: {closes:?}");
        assert_eq!(closes[0].1["force"], serde_json::Value::Null);
        let comments = bd.comments();
        assert_eq!(comments.len(), 2, "{comments:?}");
        assert!(comments.iter().any(|(_, c)| c["text"].as_str().unwrap().contains("not_closable")), "{comments:?}");
    }

    #[test]
    fn an_issue_named_only_by_a_commit_message_is_not_force_closed() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        let bd = fake_beads();
        let mut state = OutboxState::default();
        set_beads_url(&f.forge.root, &bd.url);
        bd.add("mf-22", issue_json("mf-22", "in_progress", "feature", "someone"));
        let base = f.git(&["rev-parse", "main"]);
        f.git(&["checkout", "-q", "-B", "feature/plain", "main"]);
        std::fs::write(f.d.path().join("w/plain.txt"), "x").unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "work\n\nPart of mf-22."]);
        let sha = f.publish("feature/plain");
        record_merge(&f.forge.root, "r", "refs/heads/feature/plain", &sha, "alex", Some(&base), merge_at());
        drain_outbox_for_test(&f.forge.root, &mut state);
        assert_eq!(bd.issue("mf-22")["status"], "in_progress");
        let closes = bd.closes();
        assert_eq!(closes.len(), 1, "no forced close for a commit-message issue: {closes:?}");
        assert_eq!(closes[0].1["force"], serde_json::Value::Null);
        let comments = bd.comments();
        assert_eq!(comments.len(), 2, "{comments:?}");
        assert!(comments.iter().any(|(_, c)| c["text"].as_str().unwrap().contains("only the commit message named it")), "{comments:?}");
    }

    #[test]
    fn updated_at_after_the_merge_leaves_the_issue_open_with_one_comment() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        let bd = fake_beads();
        let mut state = OutboxState::default();
        set_beads_url(&f.forge.root, &bd.url);
        let mut issue = issue_json("mf-9", "open", "feature", "");
        issue["updated_at"] = serde_json::json!("2099-01-01T00:00:00Z"); // after merge_at()
        bd.add("mf-9", issue);
        merge_named(&f.forge.root, "r", "mf-9", SHA, &mut state);
        assert_eq!(bd.issue("mf-9")["status"], "open");
        assert!(bd.closes().is_empty(), "the merge's own comment doesn't trip this; no close attempted: {:?}", bd.closes());
        let comments = bd.comments();
        assert_eq!(comments.len(), 2, "{comments:?}");
        assert!(comments.iter().any(|(_, c)| c["text"].as_str().unwrap().contains("updated after the merge")), "{comments:?}");
    }

    #[test]
    fn a_stale_revision_is_checked_again_next_round_not_forced() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        let bd = fake_beads();
        let mut state = OutboxState::default();
        set_beads_url(&f.forge.root, &bd.url);
        bd.add("mf-9", issue_json("mf-9", "in_progress", "feature", "someone"));
        bd.state.lock().unwrap().reject_expected_version = Some(REV.into());
        merge_named(&f.forge.root, "r", "mf-9", SHA, &mut state);
        assert_eq!(bd.issue("mf-9")["status"], "in_progress");
        let closes = bd.closes();
        assert_eq!(closes.len(), 1, "stale revision does not force: {closes:?}");
        assert_eq!(closes[0].1["force"], serde_json::Value::Null);
        assert_eq!(closes[0].1["expected_version"], REV, "the negative revision string is passed through: {}", closes[0].1);
        // The close row remains, but it didn't become a left-open comment row.
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let rows = crate::store::outbox_rows(&c).unwrap();
        assert_eq!(rows.iter().map(|r| r.kind.as_str()).collect::<Vec<_>>(), ["close"], "{rows:?}");
        assert_eq!(bd.comments().len(), 1, "only the merge comment so far: {:?}", bd.comments());
    }

    #[test]
    fn a_link_fails_once_then_works_and_the_close_arrives_within_a_minute_without_sleeping() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        no_beads_config(&f.forge.root);
        let bd = fake_beads();
        let mut state = OutboxState::default();
        bd.add("mf-9", issue_json("mf-9", "in_progress", "feature", "someone"));
        let attempts = Arc::new(AtomicUsize::new(0));
        let (seen, url) = (attempts.clone(), bd.url.clone());
        link_hook(move |_root, _repo| {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(anyhow::anyhow!("link failed once"))
            } else {
                Ok(url.clone())
            }
        });
        record_merge(&f.forge.root, "r", "refs/heads/agent/mf-9-work", SHA, "alex", None, merge_at());
        let start = test_now();
        let wait = drain_outbox_for_test(&f.forge.root, &mut state);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(bd.closes().len(), 0);
        assert!(wait <= Duration::from_secs(60), "first wait is a few seconds: {wait:?}");
        advance(wait);
        let _ = drain_outbox_for_test(&f.forge.root, &mut state);
        let elapsed = test_now() - start;
        assert!(elapsed <= Duration::from_secs(60), "close arrived within a minute of simulated time: {elapsed:?}");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(bd.issue("mf-9")["status"], "closed");
        assert_eq!(bd.comments().len(), 1, "merge comment once: {:?}", bd.comments());
        assert_eq!(bd.closes().len(), 2, "unforced then forced close: {:?}", bd.closes());
    }

    #[test]
    fn one_repos_link_being_away_does_not_stop_another_repos_close() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        no_beads_config(&f.forge.root);
        let bd = fake_beads();
        let mut state = OutboxState::default();
        bd.add("mf-2", issue_json("mf-2", "open", "feature", ""));
        let url = bd.url.clone();
        link_hook(move |_root, repo| {
            if repo == "outbox-a" {
                Err(anyhow::anyhow!("link for repo A is away"))
            } else {
                Ok(url.clone())
            }
        });
        record_merge(&f.forge.root, "outbox-a", "refs/heads/agent/mf-1-a", SHA, "alex", None, merge_at());
        record_merge(&f.forge.root, "outbox-b", "refs/heads/agent/mf-2-b", SHA, "alex", None, merge_at());
        let wait = drain_outbox_for_test(&f.forge.root, &mut state);
        assert_eq!(bd.issue("mf-2")["status"], "closed", "repo B's close went through");
        assert_eq!(bd.closes().len(), 1);
        assert_eq!(bd.comments().len(), 1);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let rows = crate::store::outbox_rows(&c).unwrap();
        assert!(rows.iter().all(|r| r.repo == "outbox-a"), "repo A's rows remain for its retry: {rows:?}");
        assert!(!rows.is_empty());
        assert!(wait <= Duration::from_secs(60), "repo A's retry wait: {wait:?}");
    }

    #[test]
    fn two_issues_landing_at_one_commit_each_keep_their_merge_row() {
        let f = crate::testfx::fx();
        set_beads_url(&f.forge.root, "http://127.0.0.1:9");
        for branch in ["refs/heads/agent/mf-9-work", "refs/heads/agent/mf-8-work", "refs/heads/agent/mf-8-work"] {
            record_merge(&f.forge.root, "r", branch, SHA, "alex", None, merge_at());
        }
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let issues: Vec<_> = crate::store::outbox_rows(&c).unwrap().into_iter().filter_map(|r| r.issue).collect();
        assert_eq!(issues, ["mf-9", "mf-8"]);
    }

    #[test]
    fn a_merge_row_survives_a_stop_before_the_worker_and_posts_and_closes_once_on_start() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        let bd = fake_beads();
        let mut state = OutboxState::default();
        set_beads_url(&f.forge.root, &bd.url);
        bd.add("mf-9", issue_json("mf-9", "open", "feature", ""));
        // Stopped right after the merge row was written, before any worker ran.
        record_merge(&f.forge.root, "r", "refs/heads/agent/mf-9-work", SHA, "alex", None, merge_at());
        {
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            let rows = crate::store::outbox_rows(&c).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!((rows[0].kind.as_str(), rows[0].issue.as_deref(), rows[0].branch_named), ("merge", Some("mf-9"), true));
        }
        assert!(bd.comments().is_empty() && bd.closes().is_empty());
        // A fresh worker drains at start: one comment, one close.
        drain_outbox_for_test(&f.forge.root, &mut state);
        assert_eq!(bd.comments().len(), 1, "{:?}", bd.comments());
        assert_eq!(bd.closes().len(), 1, "{:?}", bd.closes());
        assert_eq!(bd.issue("mf-9")["status"], "closed");
        // Another drain adds nothing.
        drain_outbox_for_test(&f.forge.root, &mut state);
        assert_eq!(bd.comments().len(), 1);
        assert_eq!(bd.closes().len(), 1);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::outbox_rows(&c).unwrap().is_empty());
    }

    #[test]
    fn a_final_4xx_on_the_merge_comment_still_gives_the_close_its_turn() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        let bd = fake_beads();
        let mut state = OutboxState::default();
        set_beads_url(&f.forge.root, &bd.url);
        bd.add("mf-9", issue_json("mf-9", "open", "feature", ""));
        bd.state.lock().unwrap().comment_fail = Some((400, problem_body(400, "invalid_argument", "bad comment")));
        merge_named(&f.forge.root, "r", "mf-9", SHA, &mut state);
        assert!(bd.comments().is_empty());
        assert_eq!(bd.issue("mf-9")["status"], "closed", "the close still ran after the final comment refusal");
        assert_eq!(bd.closes().len(), 1);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::outbox_rows(&c).unwrap().is_empty(), "the final 4xx comment row ended");
    }

    #[test]
    fn expired_outbox_rows_are_dropped_and_newer_ones_kept() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        let bd = fake_beads();
        let mut state = OutboxState::default();
        // Rows go for their age only on a confirmed time (clock.rs).
        std::fs::write(&f.forge.root.config, format!("[beads]\nurl = \"{}\"\n[clock]\nurl = \"local\"\n", bd.url)).unwrap();
        bd.add("mf-9", issue_json("mf-9", "open", "feature", ""));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let old = chrono::Utc::now().timestamp() - (OUTBOX_DAYS + 1) * 86400;
        crate::store::outbox_comment(&c, "r", "old", "mf-9", "old text", None, old).unwrap();
        crate::store::outbox_comment(&c, "r", "fresh", "mf-9", "fresh text", Some(SHA), chrono::Utc::now().timestamp()).unwrap();
        drop(c);
        drain_outbox_for_test(&f.forge.root, &mut state);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::outbox_rows(&c).unwrap().is_empty(), "old expired, fresh delivered");
        let comments = bd.comments();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].1["text"], "fresh text");
    }

    #[test]
    fn old_outbox_rows_stay_unless_the_time_is_confirmed_in_this_look() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        let mut state = OutboxState::default();
        let now = chrono::Utc::now().timestamp();
        let clock = |url: &str| std::fs::write(&root.config, format!("[clock]\nurl = \"{url}\"\n")).unwrap();
        // A query that fails keeps them: no table to look in.
        clock("local");
        assert_eq!(outbox_cutoff(&root, &rusqlite::Connection::open_in_memory().unwrap(), now, &mut state), None);
        let c = crate::store::open(&root.dir).unwrap();
        crate::store::outbox_comment(&c, "r", "old", "mf-9", "old text", None, now - (OUTBOX_DAYS + 1) * 86400).unwrap();
        clock("http://127.0.0.1:1");
        assert_eq!(outbox_cutoff(&root, &c, now, &mut state), None, "no answer");
        // Not asked again for a while, whatever the source would say by now.
        clock("local");
        assert_eq!(outbox_cutoff(&root, &c, now, &mut state), None);
        state.unconfirmed = None;
        assert!(outbox_cutoff(&root, &c, now, &mut state).is_some());
    }

    #[test]
    fn a_panicking_link_attempt_releases_waiting_callers() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        no_beads_config(&f.forge.root);
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        link_hook(move |_root, _repo| {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("link attempt panicked");
            }
            Ok("http://after-panic.example".into())
        });
        let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| base_url(&f.forge.root, "panic-repo")));
        assert!(first.is_err(), "the panic came out");
        let root = f.forge.root.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            let _ = tx.send(base_url(&root, "panic-repo").map_err(|e| e.to_string()));
        });
        let got = rx.recv_timeout(Duration::from_secs(2)).expect("the next caller was left waiting after the panic");
        assert_eq!(got.unwrap(), "http://after-panic.example");
        t.join().unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_503_on_the_merge_comment_skips_the_close_that_round_then_posts_comment_then_close() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        let mut state = OutboxState::default();
        let bd = fake_beads();
        set_beads_url(&f.forge.root, &bd.url);
        bd.add("mf-9", issue_json("mf-9", "open", "feature", ""));
        bd.state.lock().unwrap().comment_fail = Some((503, problem_body(503, "unavailable", "busy")));
        record_merge(&f.forge.root, "r", "refs/heads/agent/mf-9-work", SHA, "alex", None, merge_at());
        let wait = drain_outbox_for_test(&f.forge.root, &mut state);
        assert_eq!(bd.comment_attempts(), vec!["mf-9".to_string()]);
        assert!(bd.closes().is_empty(), "the close row behind the failed comment waits for next round: {:?}", bd.closes());
        assert_eq!(wait, Duration::from_secs(5));
        bd.state.lock().unwrap().comment_fail = None;
        advance(wait);
        let _ = drain_outbox_for_test(&f.forge.root, &mut state);
        assert_eq!(bd.comment_attempts().len(), 2);
        assert_eq!(bd.comments().len(), 1);
        assert_eq!(bd.closes().len(), 1);
        assert_eq!(bd.events(), vec!["comment:mf-9", "comment:mf-9", "close:mf-9"], "comment goes first, then close");
        assert_eq!(bd.issue("mf-9")["status"], "closed");
    }

    #[test]
    fn a_failing_repos_later_rows_wait_while_another_repos_rows_go_through() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        let mut state = OutboxState::default();
        let bd = fake_beads();
        set_beads_url(&f.forge.root, &bd.url);
        bd.add("mf-1", issue_json("mf-1", "in_progress", "feature", ""));
        bd.add("mf-2", issue_json("mf-2", "open", "feature", ""));
        {
            let mut st = bd.state.lock().unwrap();
            st.comment_fail = Some((503, problem_body(503, "unavailable", "busy")));
            st.comment_fail_for = Some("mf-1".into());
        }
        record_merge(&f.forge.root, "outbox-a", "refs/heads/agent/mf-1-a", SHA, "alex", None, merge_at());
        record_merge(&f.forge.root, "outbox-b", "refs/heads/agent/mf-2-b", SHA, "alex", None, merge_at());
        let wait = drain_outbox_for_test(&f.forge.root, &mut state);
        assert_eq!(bd.comment_attempts(), vec!["mf-1", "mf-2"], "one request for repo A's two rows; repo B still went");
        assert_eq!(bd.comments().len(), 1);
        assert_eq!(bd.comments()[0].0, "mf-2");
        assert_eq!(bd.closes().len(), 1);
        assert_eq!(bd.closes()[0].0, "mf-2");
        assert_eq!(bd.issue("mf-2")["status"], "closed");
        assert_eq!(bd.issue("mf-1")["status"], "in_progress", "repo A's close row did not go in this round");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let rows = crate::store::outbox_rows(&c).unwrap();
        assert!(rows.iter().all(|r| r.repo == "outbox-a"));
        assert_eq!(rows.len(), 2);
        assert_eq!(wait, Duration::from_secs(5));
    }

    #[test]
    fn outbox_repo_wait_grows_and_resets_and_a_new_merge_does_not_shorten_it() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        let mut state = OutboxState::default();
        let bd = fake_beads();
        set_beads_url(&f.forge.root, &bd.url);
        for id in ["mf-9", "mf-10", "mf-11"] {
            bd.add(id, issue_json(id, "open", "feature", ""));
        }
        const SHA2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        const SHA3: &str = "cccccccccccccccccccccccccccccccccccccccc";
        bd.state.lock().unwrap().comment_fail = Some((503, problem_body(503, "unavailable", "busy")));
        record_merge(&f.forge.root, "r", "refs/heads/agent/mf-9-work", SHA, "alex", None, merge_at());
        assert_eq!(drain_outbox_for_test(&f.forge.root, &mut state), Duration::from_secs(5));
        assert_eq!(bd.comment_attempts().len(), 1);
        advance(Duration::from_secs(4));
        assert_eq!(drain_outbox_for_test(&f.forge.root, &mut state), Duration::from_secs(1));
        assert_eq!(bd.comment_attempts().len(), 1, "no request before the wait is up");
        // A merge wake during the wait does not shorten it.
        record_merge(&f.forge.root, "r", "refs/heads/agent/mf-10-work", SHA2, "alex", None, merge_at());
        assert_eq!(drain_outbox_for_test(&f.forge.root, &mut state), Duration::from_secs(1), "wake doesn't shorten the wait");
        assert_eq!(bd.comment_attempts().len(), 1);
        advance(Duration::from_secs(1));
        assert_eq!(drain_outbox_for_test(&f.forge.root, &mut state), Duration::from_secs(10), "second failure doubles to 10s");
        assert_eq!(bd.comment_attempts().len(), 2);
        bd.state.lock().unwrap().comment_fail = None;
        advance(Duration::from_secs(10));
        let _ = drain_outbox_for_test(&f.forge.root, &mut state);
        assert_eq!(bd.issue("mf-9")["status"], "closed");
        assert_eq!(bd.issue("mf-10")["status"], "closed");
        assert_eq!(bd.comments().len(), 2);
        assert_eq!(bd.closes().len(), 2);
        // Success reset the wait: the next failure starts at 5s again.
        bd.state.lock().unwrap().comment_fail = Some((503, problem_body(503, "unavailable", "busy")));
        record_merge(&f.forge.root, "r", "refs/heads/agent/mf-11-work", SHA3, "alex", None, merge_at());
        assert_eq!(drain_outbox_for_test(&f.forge.root, &mut state), Duration::from_secs(5));
        assert_eq!(bd.comment_attempts().len(), 5);
    }

    #[test]
    fn a_row_whose_delete_fails_is_never_posted_again_while_the_process_lives() {
        let _h = test_hooks();
        let f = crate::testfx::fx();
        let mut state = OutboxState::default();
        let bd = fake_beads();
        set_beads_url(&f.forge.root, &bd.url);
        bd.add("mf-9", issue_json("mf-9", "open", "feature", ""));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::outbox_comment(&c, "r", "key", "mf-9", "hello", Some(SHA), merge_at()).unwrap();
        c.execute_batch("CREATE TRIGGER no_outbox_delete BEFORE DELETE ON issue_outbox BEGIN SELECT RAISE(ABORT, 'disk full'); END;").unwrap();
        drop(c);
        let wait = drain_outbox_for_test(&f.forge.root, &mut state);
        assert_eq!(bd.comment_attempts(), vec!["mf-9".to_string()]);
        assert_eq!(bd.comments().len(), 1);
        assert_eq!(wait, Duration::from_secs(5));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(crate::store::outbox_rows(&c).unwrap().len(), 1, "the row could not be deleted");
        drop(c);
        advance(wait);
        let _ = drain_outbox_for_test(&f.forge.root, &mut state);
        assert_eq!(bd.comment_attempts(), vec!["mf-9".to_string()], "finished row only retries its delete, never posts again");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute_batch("DROP TRIGGER no_outbox_delete;").unwrap();
        drop(c);
        let _ = drain_outbox_for_test(&f.forge.root, &mut state);
        assert_eq!(bd.comment_attempts().len(), 1);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::outbox_rows(&c).unwrap().is_empty());
    }
}
