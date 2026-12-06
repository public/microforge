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
//! main has no owner: when a run on main fails, mf tells whoever queued the merge that made that
//! commit (each time), and the repo's `main_watchers` (`.mf/config.toml`) when main goes red and
//! when it's green again: kind `main_failed` or `main_green`, with `repo`, `sha`, `run`, `status`,
//! `summary` and the failed `jobs` (each `job` and `summary`).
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
pub fn main_finished(forge: &Forge, repo: &str, note: &crate::forge::CiNote) {
    let red = match note.status.as_str() {
        "pass" => false,
        "fail" | "error" => true,
        _ => return,
    };
    let Some(gateway) = gateway(forge) else { return };
    let Ok(c) = crate::store::open(&forge.root.dir) else { return };
    let key = format!("main-red:{repo}");
    let was_red = crate::store::meta_get(&c, &key).ok().flatten().is_some();
    let _ = crate::store::meta_set(&c, &key, red.then_some(note.sha.as_str()));
    let mut actors: Vec<String> = vec![];
    if red != was_red {
        if let Ok(repo_dir) = forge.repo(repo) {
            actors.extend(crate::repoconf::RepoConfig::load(&repo_dir).map(|c| c.main_watchers).unwrap_or_default());
        }
    }
    if red {
        if let Ok(Some((by, behalf))) = crate::store::queued_by(&c, repo, &note.sha[..12.min(note.sha.len())]) {
            actors.push(by);
            actors.extend(behalf);
        }
    }
    let mut to: Vec<String> = actors.iter().filter_map(|a| crate::store::identity(&c, a, WICKET).ok().flatten()).collect();
    to.sort();
    to.dedup();
    if to.is_empty() {
        return;
    }
    let failed: Vec<serde_json::Value> = note.jobs.iter().filter(|j| matches!(j.status.as_str(), "fail" | "error")).map(|j| serde_json::json!({ "job": j.job, "summary": j.summary })).collect();
    let body = serde_json::json!({
        "kind": if red { "main_failed" } else { "main_green" }, "repo": repo, "branch": "main", "sha": note.sha,
        "run": note.run, "status": note.status, "summary": note.summary, "jobs": failed,
    });
    for t in to {
        let (gateway, body) = (gateway.clone(), body.clone());
        let what = format!("{} on {repo}'s main for {t}", body["kind"].as_str().unwrap_or("?"));
        std::thread::spawn(move || match crate::ci_spawn::call(&gateway, "send_message", serde_json::json!({ "to": t, "body": body }), Duration::from_secs(30)) {
            Ok(said) => eprintln!("mf: told {what}: {}", said.lines().take(2).collect::<Vec<_>>().join(" ")),
            Err(e) => eprintln!("mf: telling {what}: {e:#}"),
        });
    }
}
