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
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Who signs mf's comments.
const AUTHOR: &str = "microforge";

/// How long after a failed link mf leaves a repo's Beads alone.
const BACKOFF: Duration = Duration::from_secs(3600);

/// Each repo's bd serve: its base URL once linked, or when mf may try again.
static LINKS: Mutex<Option<HashMap<String, Result<String, Instant>>>> = Mutex::new(None);

/// `[beads]` in mf.toml: only `url`, a bd serve to use for every repo (tests).
fn configured_url(root: &Root) -> Option<String> {
    let v = crate::config::serve::optional_section(&root.config, "beads").ok().flatten()?;
    v.get("url").and_then(|u| u.as_str()).map(|u| u.trim_end_matches('/').to_string())
}

/// The base URL of `repo`'s bd serve: configured, or linked through mf's gateway.
fn base_url(root: &Root, repo: &str) -> Result<String> {
    if let Some(u) = configured_url(root) {
        return Ok(u);
    }
    {
        let g = LINKS.lock().unwrap();
        match g.as_ref().and_then(|m| m.get(repo)) {
            Some(Ok(url)) => return Ok(url.clone()),
            Some(Err(until)) if Instant::now() < *until => bail!("Beads for {repo} is left alone until its link can be made (it failed within the hour)"),
            _ => {}
        }
    }
    let linked = link(root, repo);
    let mut g = LINKS.lock().unwrap();
    let m = g.get_or_insert_with(HashMap::new);
    match linked {
        Ok(url) => {
            m.insert(repo.to_string(), Ok(url.clone()));
            Ok(url)
        }
        Err(e) => {
            m.insert(repo.to_string(), Err(Instant::now() + BACKOFF));
            Err(e)
        }
    }
}

/// Links mf's box to `bd-<repo>.beads` through its gateway: the URL to reach it at.
fn link(root: &Root, repo: &str) -> Result<String> {
    let gateway = crate::ci_settings::gateway(root).context("mf has no wicket gateway ([ci.spawn] gateway), so no link to Beads")?;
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

/// One request to `repo`'s bd serve: its JSON answer.
/// Whether issue `id` on `repo`'s Beads is claimed (someone assigned, in progress) or done; None
/// when Beads can't say.
pub fn claimed(root: &Root, repo: &str, id: &str) -> Option<bool> {
    let v = bd(root, repo, "GET", &format!("/v0/beads/issues/{id}"), None).ok()?;
    let assignee = v["assignee"].as_str().is_some_and(|a| !a.is_empty());
    Some(assignee || matches!(v["status"].as_str(), Some("in_progress") | Some("closed")))
}

fn bd(root: &Root, repo: &str, method: &str, path: &str, body: Option<serde_json::Value>) -> Result<serde_json::Value> {
    let base = base_url(root, repo)?;
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(30)).try_proxy_from_env(false).build();
    let req = agent.request(method, &format!("{base}{path}"));
    let r = match body {
        Some(b) => req.send_json(b),
        None => req.call(),
    };
    match r {
        Ok(r) => Ok(r.into_json().unwrap_or(serde_json::Value::Null)),
        Err(ureq::Error::Status(code, r)) => bail!("{method} {path}: HTTP {code}: {}", r.into_string().unwrap_or_default()),
        Err(e) => {
            if let Some(m) = LINKS.lock().unwrap().as_mut() {
                m.remove(repo);
            }
            Err(e.into())
        }
    }
}

/// One issue from `repo`'s Beads, or None when it is not there (HTTP 404).
pub(crate) fn try_issue(root: &Root, repo: &str, id: &str) -> Result<Option<serde_json::Value>> {
    let base = base_url(root, repo)?;
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(30)).try_proxy_from_env(false).build();
    match agent.get(&format!("{base}/v0/beads/issues/{id}")).call() {
        Ok(r) => Ok(Some(r.into_json().unwrap_or(serde_json::Value::Null))),
        Err(ureq::Error::Status(404, _)) => Ok(None),
        Err(ureq::Error::Status(code, r)) => bail!("GET /v0/beads/issues/{id}: HTTP {code}: {}", r.into_string().unwrap_or_default()),
        Err(e) => {
            if let Some(m) = LINKS.lock().unwrap().as_mut() {
                m.remove(repo);
            }
            Err(e.into())
        }
    }
}

/// Makes an issue in `repo`'s Beads and returns its id.
pub(crate) fn create_issue(root: &Root, repo: &str, body: serde_json::Value) -> Result<String> {
    let made = bd(root, repo, "POST", "/v0/beads/issues", Some(body))?;
    Ok(made["id"].as_str().context("bd serve made an issue with no id")?.to_string())
}

/// Adds a comment to `issue` in `repo`'s Beads.
pub(crate) fn comment(root: &Root, repo: &str, issue: &str, text: String) -> Result<()> {
    let base = base_url(root, repo)?;
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(30)).try_proxy_from_env(false).build();
    match agent.post(&format!("{base}/v0/beads/issues/{issue}/comments")).send_json(serde_json::json!({ "author": AUTHOR, "text": text })) {
        Ok(_) => Ok(()),
        Err(ureq::Error::Status(code, r)) => bail!("HTTP {code}: {}", r.into_string().unwrap_or_default()),
        Err(e) => {
            // The link may have gone with the Beads box's restart: link again next time.
            if let Some(m) = LINKS.lock().unwrap().as_mut() {
                m.remove(repo);
            }
            Err(e.into())
        }
    }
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
    if !crate::repoconf::RepoConfig::load(&repo).is_ok_and(|c| c.file_main_failures) {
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

/// A merge to main (mf-tj0.7): on its branch's issue, what merged, at which commit and by whom,
/// and which other branches now lag main (those that conflict named).
pub fn merged(root: &Root, repo_name: &str, full_ref: &str, sha: &str, by: &str, previous_main: Option<&str>) {
    let (repo_name, full_ref, sha, by, previous_main) = (repo_name.to_string(), full_ref.to_string(), sha.to_string(), by.to_string(), previous_main.map(str::to_string));
    later(root, move |root| merged_now(root, &repo_name, &full_ref, &sha, &by, previous_main.as_deref()));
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

/// Whether `id` has any child issue in Beads that is not closed.
fn has_open_children(root: &Root, repo: &str, id: &str) -> Result<bool> {
    let v = bd(root, repo, "GET", &format!("/v0/beads/issues?parent={id}"), None)?;
    Ok(v["items"].as_array().into_iter().flatten().any(|i| i["status"].as_str().unwrap_or("open") != "closed"))
}

/// Close `id` for a merge, unless it is an epic, already closed, or has open children. True if closed.
fn close_merged_issue(root: &Root, repo: &str, id: &str, reason: &str) -> Result<bool> {
    let Some(v) = try_issue(root, repo, id)? else { return Ok(false) };
    let Some(status) = v["status"].as_str() else { bail!("{id}: issue has no status") };
    if status == "closed" || v["issue_type"].as_str() == Some("epic") {
        return Ok(false);
    }
    if has_open_children(root, repo, id)? {
        return Ok(false);
    }
    bd(root, repo, "POST", &format!("/v0/beads/issues/{id}:close"), Some(serde_json::json!({ "actor": AUTHOR, "reason": reason })))?;
    Ok(true)
}

fn merged_now(root: &Root, repo_name: &str, full_ref: &str, sha: &str, by: &str, previous_main: Option<&str>) {
    let Ok(repo) = crate::base::repo(root, repo_name) else { return };
    let Some(issue) = merge_issue(root, repo_name, full_ref, sha, previous_main) else { return };
    let branch = full_ref.trim_start_matches("refs/heads/");
    let mut text = format!("Merged `{branch}` into main at `{}` (by {by}).", &sha[..12.min(sha.len())]);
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
    post(root, repo_name, &issue, text);
    close_after_merge(root, repo_name, full_ref, sha, previous_main);
}

fn close_after_merge(root: &Root, repo_name: &str, full_ref: &str, sha: &str, previous_main: Option<&str>) {
    let Some(id) = merge_issue(root, repo_name, full_ref, sha, previous_main) else { return };
    let reason = format!("Merged to main at {sha}.");
    match close_merged_issue(root, repo_name, &id, &reason) {
        Ok(_) => {}
        Err(e) => eprintln!("mf: closing {repo_name}'s {id} after {full_ref} merged: {e:#}"),
    }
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
}
