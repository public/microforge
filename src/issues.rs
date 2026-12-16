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

use crate::forge::{CiNote, Forge};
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
fn configured_url(forge: &Forge) -> Option<String> {
    let v = crate::config::serve::optional_section(&forge.root.config, "beads").ok().flatten()?;
    v.get("url").and_then(|u| u.as_str()).map(|u| u.trim_end_matches('/').to_string())
}

/// The base URL of `repo`'s bd serve: configured, or linked through mf's gateway.
fn base_url(forge: &Forge, repo: &str) -> Result<String> {
    if let Some(u) = configured_url(forge) {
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
    let linked = link(forge, repo);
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
fn link(forge: &Forge, repo: &str) -> Result<String> {
    let gateway = crate::ci::gateway(&forge.root).context("mf has no wicket gateway ([ci.spawn] gateway), so no link to Beads")?;
    let name = format!("bd-{repo}.beads");
    let said = crate::ci_spawn::call(&gateway, "connect", serde_json::json!({ "name": name }), Duration::from_secs(30))?;
    if said.contains("await_grant") || said.contains("request id") {
        bail!("the link to {name} waits for an operator: {said}");
    }
    let port = said.split("port ").nth(1).and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next()).and_then(|p| p.parse::<u16>().ok()).with_context(|| format!("connect {name} said no port: {said}"))?;
    Ok(format!("http://bd-{repo}.beads.wicket.internal:{port}"))
}

/// Runs `f` off the caller's path (a request, a CI worker) on a forge of the same data root:
/// linking to Beads and working out what to say may take seconds.
fn later(forge: &Forge, f: impl FnOnce(&Forge) + Send + 'static) {
    let root = forge.root.clone();
    std::thread::spawn(move || f(&Forge::new(root)));
}

/// One request to `repo`'s bd serve: its JSON answer.
/// Whether issue `id` on `repo`'s Beads is claimed (someone assigned, in progress) or done; None
/// when Beads can't say.
pub fn claimed(forge: &Forge, repo: &str, id: &str) -> Option<bool> {
    let v = bd(forge, repo, "GET", &format!("/v0/beads/issues/{id}"), None).ok()?;
    let assignee = v["assignee"].as_str().is_some_and(|a| !a.is_empty());
    Some(assignee || matches!(v["status"].as_str(), Some("in_progress") | Some("closed")))
}

fn bd(forge: &Forge, repo: &str, method: &str, path: &str, body: Option<serde_json::Value>) -> Result<serde_json::Value> {
    let base = base_url(forge, repo)?;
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
pub(crate) fn try_issue(forge: &Forge, repo: &str, id: &str) -> Result<Option<serde_json::Value>> {
    let base = base_url(forge, repo)?;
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
pub(crate) fn create_issue(forge: &Forge, repo: &str, body: serde_json::Value) -> Result<String> {
    let made = bd(forge, repo, "POST", "/v0/beads/issues", Some(body))?;
    Ok(made["id"].as_str().context("bd serve made an issue with no id")?.to_string())
}

/// Adds a comment to `issue` in `repo`'s Beads.
pub(crate) fn comment(forge: &Forge, repo: &str, issue: &str, text: String) -> Result<()> {
    let base = base_url(forge, repo)?;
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
pub fn main_finished(forge: &Forge, repo_name: &str, note: &CiNote) {
    if !matches!(note.status.as_str(), "pass" | "fail" | "error") {
        return;
    }
    let Ok(repo) = forge.repo(repo_name) else { return };
    if !crate::repoconf::RepoConfig::load(&repo).is_ok_and(|c| c.file_main_failures) {
        return;
    }
    let (repo_name, note) = (repo_name.to_string(), note.clone());
    later(forge, move |forge| {
        if let Err(e) = main_finished_now(forge, &repo_name, &note) {
            eprintln!("mf: filing {repo_name}'s failures on main (run {}): {e:#}", note.run);
        }
    });
}

fn main_finished_now(forge: &Forge, repo: &str, note: &CiNote) -> Result<()> {
    let c = crate::store::open(&forge.root.dir)?;
    let at = &note.sha[..12.min(note.sha.len())];
    for j in &note.jobs {
        let key = format!("ci:{}", j.job);
        let filed = crate::store::main_failure(&c, repo, &key)?;
        let open = |id: &str| bd(forge, repo, "GET", &format!("/v0/beads/issues/{id}"), None).map(|v| v["status"].as_str() != Some("closed")).unwrap_or(false);
        match j.status.as_str() {
            "fail" | "error" => {
                let summary = j.summary.as_deref().unwrap_or("");
                let issue = match filed.filter(|(id, _)| open(id)) {
                    Some((id, _)) => id,
                    None => create_issue(forge, repo, serde_json::json!({
                        "title": format!("CI fails on main: {}", j.job),
                        "issue_type": "bug",
                        "priority": 1,
                        "external_ref": key,
                        "actor": AUTHOR,
                        "description": format!("`{}` fails on main (first at `{at}`, run {}): {summary}\n\nFiled by microforge (mf-pvx.7); each later run of main comments here. A pass comments too, and closing is the owner's.", j.job, note.run),
                    }))?,
                };
                post(forge, repo, &issue, format!("`{}` fails on main at `{at}` (run {}): {} {summary}\n\n`mf ci log {} --job {}` has its log.", j.job, note.run, j.status, note.run, j.job));
                crate::store::set_main_failure(&c, repo, &key, &issue, "fail")?;
            }
            "pass" => {
                if let Some((id, _)) = filed.filter(|(_, s)| s == "fail") {
                    post(forge, repo, &id, format!("`{}` passes on main at `{at}` (run {}). This bug stays open: close it once you're sure.", j.job, note.run));
                    crate::store::set_main_failure(&c, repo, &key, &id, "pass")?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Adds a comment to `issue` in `repo`'s Beads; a failure is logged. Call it off the request path.
fn post(forge: &Forge, repo: &str, issue: &str, text: String) {
    if let Err(e) = comment(forge, repo, issue, text) {
        eprintln!("mf: a comment on {repo}'s {issue}: {e:#}");
    }
}

/// A merge to main (mf-tj0.7): on its branch's issue, what merged, at which commit and by whom,
/// and which other branches now lag main (those that conflict named).
pub fn merged(forge: &Forge, repo_name: &str, full_ref: &str, sha: &str, by: &str) {
    let Some(issue) = crate::forge::issue_of(full_ref) else { return };
    let (repo_name, full_ref, sha, by) = (repo_name.to_string(), full_ref.to_string(), sha.to_string(), by.to_string());
    later(forge, move |forge| merged_now(forge, &repo_name, &full_ref, &sha, &by, &issue));
}

fn merged_now(forge: &Forge, repo_name: &str, full_ref: &str, sha: &str, by: &str, issue: &str) {
    let Ok(repo) = forge.repo(repo_name) else { return };
    let branch = full_ref.trim_start_matches("refs/heads/");
    let mut text = format!("Merged `{branch}` into main at `{}` (by {by}).", &sha[..12.min(sha.len())]);
    if let Ok(others) = crate::git::branches_not_merged(&repo, sha) {
        let others: Vec<(String, String)> = others.into_iter().filter(|(f, _)| f != full_ref && f != crate::forge::MAIN).collect();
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
    post(forge, repo_name, issue, text);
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
pub fn ci_finished(forge: &Forge, repo_name: &str, full_ref: &str, note: &CiNote) {
    let Some(issue) = crate::forge::issue_of(full_ref) else { return };
    let Some(now) = state_of(note) else { return };
    let Ok(c) = crate::store::open(&forge.root.dir) else { return };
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
    later(forge, move |forge| post(forge, &repo_name, &issue, text));
}
