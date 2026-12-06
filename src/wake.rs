//! mf wakes agents instead of their polling `mf wait` (mf-7b2.4): on each branch's CI result,
//! review verdict and merge, mf tells the branch's owner (whoever pushed it last), wherever that
//! principal can be reached.
//!
//! A principal (an actor: an agent's name or a person) may be known to other providers by other
//! identities, linked with `mf identity add <actor> <provider> <subject>`. One provider delivers
//! today: `wicket`, whose subject is the agent's principal (`spiffe://…/z/<zone>/a/<agent>`). When
//! mf runs in a wicket box it sends that principal a wicket message through its gateway (the
//! `send_message` tool), which wakes a hibernated agent. Outside wicket, or for an owner with no
//! wicket identity, nothing is sent.
//!
//! Each message's body is a flat JSON object: `kind` (`ci`, `review` or `merged`), `repo`,
//! `branch`, `issue`, `work` (`<repo>#<issue>`), `sha`, and per kind `status`, `summary` and `run`
//! (ci), `verdict` and `by` (review), `by` (merged). Only branches naming an issue
//! (`agent/<issue>-…`) are told.
//!
//! main has no owner: when a run on main fails, mf tells everyone whose change could have done it,
//! the owner and queuer of each branch merged since main was last green, and the repo's
//! `main_watchers` (`.mf/config.toml`): kind `main_failed`, with `repo`, `sha`, `run`, `status`,
//! `summary`, the failed `jobs` (each `job` and `summary`), `last_green`, the `range` (each main
//! commit's `sha`, `branch`, `owner` and `queued_by`) and, when the repo files main's failures,
//! their Beads `issues`. Once per red streak each (a new failing commit's own people each time);
//! `main_green` to all of them when it recovers.
//!
//! Best effort, off the request path: a message that fails is logged.

use crate::forge::Forge;
use std::time::Duration;

/// The provider whose identities mf can message.
pub const WICKET: &str = "wicket";

/// The gateway to send through: mf's own (it runs in a wicket box), or `[wake] gateway` in
/// mf.toml (tests, and an mf beside a gateway it reaches some other way).
fn gateway(forge: &Forge) -> Option<String> {
    let configured = crate::config::optional_section(&forge.root.config, "wake").ok().flatten().and_then(|v| v.get("gateway").and_then(|g| g.as_str()).map(str::to_string));
    configured.or_else(|| crate::ci::gateway(forge))
}

pub fn event(forge: &Forge, kind: &str, repo: &str, full_ref: &str, sha: &str, fields: serde_json::Value) {
    let Some(issue) = crate::forge::issue_of(full_ref) else { return };
    let Some(gateway) = gateway(forge) else { return };
    let to = crate::store::open(&forge.root.dir).ok().and_then(|c| {
        let owner = crate::store::branch_owner(&c, repo, full_ref).ok().flatten()?;
        crate::store::identity(&c, &owner, WICKET).ok().flatten()
    });
    let Some(to) = to else { return };
    let mut body = serde_json::json!({
        "kind": kind, "repo": repo, "branch": full_ref.trim_start_matches("refs/heads/"), "issue": issue,
        "work": format!("{repo}#{issue}"), "sha": sha,
    });
    if let (Some(e), Some(f)) = (body.as_object_mut(), fields.as_object()) {
        for (k, v) in f {
            e.insert(k.clone(), v.clone());
        }
    }
    let what = format!("{kind} on {} for {to}", body["branch"].as_str().unwrap_or("?"));
    std::thread::spawn(move || {
        match crate::ci_spawn::call(&gateway, "send_message", serde_json::json!({ "to": to, "body": body }), Duration::from_secs(30)) {
            // Its first lines say where it went and its receipt (routed, or held and why).
            Ok(said) => eprintln!("mf: told {what}: {}", said.lines().take(2).collect::<Vec<_>>().join(" ")),
            Err(e) => eprintln!("mf: telling {what}: {e:#}"),
        }
    });
}

/// A run on main concluded: tell who should know (module doc). Called for every concluded main run.
/// Red: everyone whose change could have done it (Alex, 2026-12-06: so they find an owner and fix it
/// together): the owner and queuer of every branch merged since main was last green, and the repo's
/// main_watchers, each once per red streak (a new failing commit's own queuer and owner each time),
/// with the failing jobs, the run, the range, and the Beads issues filed for it. Green again: all
/// of them, and the watchers.
pub fn main_finished(forge: &Forge, repo: &str, note: &crate::forge::CiNote) {
    let red = match note.status.as_str() {
        "pass" => false,
        "fail" | "error" => true,
        _ => return,
    };
    let Some(gateway) = gateway(forge) else { return };
    let Ok(c) = crate::store::open(&forge.root.dir) else { return };
    let (red_key, green_key, told_key) = (format!("main-red:{repo}"), format!("main-green:{repo}"), format!("main-told:{repo}"));
    let was_red = crate::store::meta_get(&c, &red_key).ok().flatten().is_some();
    let told: Vec<String> = crate::store::meta_get(&c, &told_key).ok().flatten().map(|s| s.split(',').filter(|x| !x.is_empty()).map(str::to_string).collect()).unwrap_or_default();
    let Ok(repo_dir) = forge.repo(repo) else { return };
    let config = crate::repoconf::RepoConfig::load(&repo_dir).unwrap_or_default();
    let ident = |a: &str| crate::store::identity(&c, a, WICKET).ok().flatten();
    let sha12 = |s: &str| s[..12.min(s.len())].to_string();
    if !red {
        let _ = crate::store::meta_set(&c, &green_key, Some(&note.sha));
        let _ = crate::store::meta_set(&c, &red_key, None);
        let _ = crate::store::meta_set(&c, &told_key, None);
        if !was_red {
            return;
        }
        let mut to = told;
        to.extend(config.main_watchers.iter().filter_map(|a| ident(a)));
        to.sort();
        to.dedup();
        let body = serde_json::json!({ "kind": "main_green", "repo": repo, "branch": "main", "sha": note.sha, "run": note.run, "status": note.status, "summary": note.summary });
        send_all(&gateway, repo, to, body, None);
        return;
    }
    let _ = crate::store::meta_set(&c, &red_key, Some(&note.sha));
    // The main commits since the last green one (or this one alone), each with its branch and owner.
    let last_green = crate::store::meta_get(&c, &green_key).ok().flatten();
    let range_arg = match &last_green {
        Some(g) => format!("{g}..{}", note.sha),
        None => format!("{}^!", note.sha),
    };
    let commits: Vec<String> = std::process::Command::new("git").arg("--git-dir").arg(&repo_dir).args(["rev-list", "--first-parent", "--reverse", "--max-count=50", &range_arg]).output().map(|o| String::from_utf8_lossy(&o.stdout).lines().map(str::to_string).collect()).unwrap_or_default();
    let mut range = vec![];
    let mut everyone: Vec<String> = config.main_watchers.clone();
    let mut this_ones: Vec<String> = vec![];
    for s in &commits {
        let (branch, by, behalf) = match crate::store::queued_by(&c, repo, &sha12(s)) {
            Ok(Some((r, by, behalf))) => (Some(r), Some(by), behalf),
            _ => (None, None, None),
        };
        let owner = branch.as_deref().and_then(|r| crate::store::branch_owner(&c, repo, r).ok().flatten());
        let people: Vec<String> = [owner.clone(), by.clone(), behalf.clone()].into_iter().flatten().collect();
        if s == &note.sha {
            this_ones.extend(people.iter().cloned());
        }
        everyone.extend(people);
        range.push(serde_json::json!({ "sha": s, "branch": branch.map(|r| r.trim_start_matches("refs/heads/").to_string()), "owner": owner, "queued_by": by }));
    }
    // Once per red streak each; the failing commit's own owner and queuer every time.
    let mut to: Vec<String> = everyone.iter().filter_map(|a| ident(a)).filter(|t| !told.contains(t)).collect();
    to.extend(this_ones.iter().filter_map(|a| ident(a)));
    to.sort();
    to.dedup();
    let mut now_told = told.clone();
    now_told.extend(to.iter().cloned());
    now_told.sort();
    now_told.dedup();
    let _ = crate::store::meta_set(&c, &told_key, Some(&now_told.join(",")));
    if to.is_empty() {
        return;
    }
    let failed: Vec<serde_json::Value> = note.jobs.iter().filter(|j| matches!(j.status.as_str(), "fail" | "error")).map(|j| serde_json::json!({ "job": j.job, "summary": j.summary })).collect();
    let body = serde_json::json!({
        "kind": "main_failed", "repo": repo, "branch": "main", "sha": note.sha, "run": note.run, "status": note.status,
        "summary": note.summary, "jobs": failed, "last_green": last_green, "range": range,
    });
    // The Beads issues filed for it, when the repo files main's failures (filed just after this).
    let issues_for: Option<Vec<String>> = config.file_main_failures.then(|| failed.iter().filter_map(|j| j["job"].as_str().map(|s| format!("ci:{s}"))).collect());
    send_all(&gateway, repo, to, body, issues_for.map(|keys| (forge.root.dir.clone(), keys)));
}

/// Sends `body` to each of `to` off this thread; with `issues`, it first waits (up to a minute) for
/// those main failure keys' Beads issues and adds them as `issues`.
fn send_all(gateway: &str, repo: &str, to: Vec<String>, mut body: serde_json::Value, issues: Option<(std::path::PathBuf, Vec<String>)>) {
    if to.is_empty() {
        return;
    }
    let (gateway, repo) = (gateway.to_string(), repo.to_string());
    std::thread::spawn(move || {
        if let Some((root, keys)) = issues {
            let t0 = std::time::Instant::now();
            let mut found = vec![];
            while t0.elapsed() < Duration::from_secs(if cfg!(test) { 2 } else { 60 }) {
                found = crate::store::open(&root).ok().map(|c| keys.iter().filter_map(|k| crate::store::main_failure(&c, &repo, k).ok().flatten().filter(|(_, st)| st == "fail").map(|(id, _)| serde_json::json!({ "job": k.trim_start_matches("ci:"), "issue": id }))).collect::<Vec<_>>()).unwrap_or_default();
                if found.len() == keys.len() {
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            body["issues"] = serde_json::Value::Array(found);
        }
        for t in to {
            let what = format!("{} on {repo}'s main for {t}", body["kind"].as_str().unwrap_or("?"));
            match crate::ci_spawn::call(&gateway, "send_message", serde_json::json!({ "to": t, "body": body.clone() }), Duration::from_secs(30)) {
                Ok(said) => eprintln!("mf: told {what}: {}", said.lines().take(2).collect::<Vec<_>>().join(" ")),
                Err(e) => eprintln!("mf: telling {what}: {e:#}"),
            }
        }
    });
}
