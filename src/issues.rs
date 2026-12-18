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
