//! Read-only CI facts for coordinator notices. Do not use them to decide what runs or lands.

use crate::base::{CiNote, MAIN};
use crate::forge::Forge;
use crate::workflow::{self, Trigger};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;

pub(super) fn at_merge(forge: &Forge, repo_name: &str, repo: &Path, sha: &str, prior: Option<&CiNote>, queue: bool) -> Result<Value> {
    let files = crate::ci::workflow_files(repo, sha)?;
    let plan = workflow::plan_for(&files, "main", Trigger::Push)?;
    workflow::check_env_keys(&plan)?;
    if plan.is_empty() {
        return Ok(json!({ "state": "none" }));
    }
    let settings = crate::ci_settings::Settings::load(&forge.root)?;
    if matches!(settings.sandbox, crate::ci_settings::Sandbox::Off) {
        bail!("CI is off");
    }
    // These are planned checks, not a dispatch claim. If runner scope can change the set,
    // leave it unknown rather than predicting the result of the execution planner.
    for j in &plan {
        let profile = settings.profiles.get(&j.runs_on).context("unknown runner profile")?;
        let (stem, _) = j.id.split_once('/').context("workflow job without a stem")?;
        if profile.runner.as_ref().is_some_and(|r| !r.refs.iter().any(|r| r == MAIN) || !r.repos.iter().any(|r| r == repo_name) || !r.workflows.iter().any(|w| w == stem)) {
            bail!("runner scope does not cover the main push plan");
        }
    }
    if prior.is_some_and(|n| n.sha != sha || !n.scheduled.is_empty() || n.pushed_by.as_deref() == Some("schedule")) {
        bail!("the prior CI note is not for the landed commit's push checks");
    }
    // If a prior pass is a publisher, don't infer reuse when the main-before ref could
    // not be recorded (so the old publishing definition is unknown), or while files are held.
    if prior.is_some_and(|n| plan.iter().any(|p| p.publish.is_some() && n.jobs.iter().any(|j| j.job == p.id && j.status == "pass")))
        && (crate::git::resolve(repo, &crate::ci_publish::base_ref(sha))?.is_none() || !no_hold(forge, repo_name, sha)?)
    {
        bail!("cannot establish publishing reuse at merge time");
    }
    let job = crate::hooks::Job { repo: repo_name.into(), git_ref: MAIN.into(), sha: sha.into(), pushed_by: String::new(), on_behalf_of: None, scheduled: vec![], candidate: None };
    let kept = crate::ci::kept_jobs(forge, repo, &job, prior);
    if !kept.unread.is_empty() {
        bail!("cannot read publishing state");
    }
    let mut carried = BTreeSet::new();
    let mut pending = BTreeSet::new();
    for j in &plan {
        if kept.jobs.iter().any(|k| k.job == j.id) {
            carried.insert(j.id.as_str());
        } else if let Some((stem, _)) = j.id.split_once('/') {
            pending.insert(stem);
        }
    }
    if pending.is_empty() && !prior.is_some_and(|n| n.status == "pass") {
        bail!("no passing note establishes a settled plan");
    }
    let mut info = json!({ "state": if pending.is_empty() { "settled" } else { "outstanding" } });
    if !carried.is_empty() {
        info["carried_jobs"] = json!(carried);
        info["carry_source"] = json!(if queue && prior.is_some_and(|n| n.git_ref != MAIN) { "queue" } else { "prior" });
    }
    if !pending.is_empty() {
        info["outstanding_workflows"] = json!(pending);
    }
    Ok(info)
}

pub(super) fn main_result(note: &CiNote) -> bool {
    note.git_ref == MAIN && note.scheduled.is_empty() && !matches!(note.pushed_by.as_deref(), Some("schedule" | "mf-queue"))
        && matches!(note.status.as_str(), "pass" | "fail" | "error" | "timeout")
}

// Read the current note after release_held, not the terminal-looking copy passed into it.
pub(super) fn result(forge: &Forge, repo_name: &str, repo: &Path, sha: &str, run: u64) -> Result<Option<Value>> {
    if !no_hold(forge, repo_name, sha)? {
        return Ok(None);
    }
    let Some(note) = forge.ci_note(repo, sha).map_err(|e| anyhow::anyhow!("{e}"))? else { return Ok(None) };
    if note.sha != sha || note.run != run || !main_result(&note)
        || note.summary.as_deref().is_some_and(|s| s.contains(crate::ci_publish::PUBLISHING))
        || note.jobs.iter().any(|j| matches!(j.status.as_str(), "queued" | "running" | "pending")
            || crate::ci::handed_to_head(j) || j.summary.as_deref().is_some_and(|s| s.contains(crate::ci::SUPERSEDED)))
    {
        return Ok(None);
    }
    let files = crate::ci::workflow_files(repo, sha)?;
    let mut plan = workflow::plan_for(&files, "main", Trigger::Push)?;
    crate::ci_publish::publish_from_main_before(repo, sha, Trigger::Push, &mut plan);
    for j in &plan {
        if let Some(p) = &j.publish
            && note.jobs.iter().any(|r| r.job == j.id && r.status == "pass")
            && matches!(crate::ci_publish::stored(forge, repo_name, sha, &j.id, p), crate::ci_publish::Stored::Unfinished | crate::ci_publish::Stored::Unreadable(_))
        {
            return Ok(None);
        }
    }
    // A release can change the note before removing its hold, or a retry can replace it.
    if !no_hold(forge, repo_name, sha)? || forge.ci_note(repo, sha).map_err(|e| anyhow::anyhow!("{e}"))?.as_ref() != Some(&note) {
        return Ok(None);
    }
    let jobs: Vec<_> = note.jobs.iter().filter(|j| j.run.is_none() && matches!(j.status.as_str(), "pass" | "fail" | "error" | "timeout" | "skipped"))
        .map(|j| json!({ "job": j.job, "status": j.status })).collect();
    if jobs.is_empty() {
        return Ok(None);
    }
    Ok(Some(json!({ "state": "settled", "run": note.run, "status": note.status, "jobs": jobs })))
}

fn no_hold(forge: &Forge, repo_name: &str, sha: &str) -> Result<bool> {
    Ok(!crate::ci_publish::held_dir(forge, repo_name, sha).try_exists()?)
}
