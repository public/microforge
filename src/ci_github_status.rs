//! mf-91te: what is true of a native mf job while GitHub runs it: its state, GitHub's own times and
//! the run's link. A pure read model, of what
//! the GitHub box reports (`ci_github::progress`). GitHub's JSON is untrusted, and a time
//! GitHub didn't give stays absent.

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use serde_json::Value;

/// The mf job a GitHub run is of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Identity {
    pub repo: String,
    pub run: u64,
    pub job: String,
    pub attempt: u64,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub sha: String,
}

/// What mf itself knows of the job: GitHub's answer is checked against it.
pub struct Sent<'a> {
    pub identity: Identity,
    /// The configured GitHub repo, `owner/name`.
    pub gh_repo: &'a str,
    /// The throwaway branch and commit mf pushed.
    pub branch: &'a str,
    pub commit: &'a str,
    /// GitHub's run, once mf has recorded it: no other run is then accepted.
    pub gh_run_id: Option<u64>,
    /// When mf started the job (RFC 3339, mf's clock).
    pub dispatched_at: Option<&'a str>,
    /// Why mf took the job home, if it has: mf's own fact, not a state of GitHub's run.
    pub home: Option<&'a str>,
}

/// What GitHub says of the run, and nothing mf concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// No run of it seen.
    Unseen,
    /// No GitHub runner has its job yet.
    Queued,
    Running,
    Pass,
    Fail,
    Timeout,
    /// The run ended with no verdict.
    NoVerdict,
    /// GitHub hasn't said enough to tell.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct View {
    #[serde(flatten)]
    pub identity: Identity,
    /// Always "github".
    pub runner: &'static str,
    pub state: State,
    /// "github" while the job is there with no runner: never a wait for one of mf's boxes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waits_for: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    /// From mf starting the job to GitHub's job starting: mf's wait for its GitHub box, the box's
    /// start, the push and GitHub's queue together, across the two clocks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waited_s: Option<u64>,
    /// GitHub's job, start to end.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ran_s: Option<u64>,
}

/// The wrapper's one job and its path in the pushed tree (`.mf/workflows/github/mf.yml`).
const JOB: &str = "job";
const WORKFLOW: &str = ".github/workflows/mf.yml";

fn repo_ok(s: &str) -> bool {
    let part = |p: &str| !p.is_empty() && p != "." && p != ".." && p.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    s.split_once('/').is_some_and(|(o, n)| part(o) && part(n))
}

fn time(s: Option<&str>) -> Option<DateTime<Utc>> {
    s.and_then(|s| DateTime::parse_from_rfc3339(s).ok()).map(|t| t.with_timezone(&Utc))
}

fn utc(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// None when either end is unknown, or they are out of order.
fn between(a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>) -> Option<u64> {
    u64::try_from((b? - a?).num_seconds()).ok()
}

/// The view of `sent`'s job from GitHub's `GET actions/runs/{id}` (`run`) and its `.../jobs`
/// (`jobs`). Err for an answer that isn't surely of what mf pushed: nothing of it is shown.
pub fn read(sent: &Sent, run: Option<&Value>, jobs: Option<&Value>) -> Result<View, String> {
    let mut v = View { identity: sent.identity.clone(), runner: "github", state: State::Unseen, waits_for: None, home: sent.home.map(str::to_string), link: None, queued_at: None, started_at: None, completed_at: None, waited_s: None, ran_s: None };
    let waits = |v: &View| (v.home.is_none() && matches!(v.state, State::Unseen | State::Queued)).then_some("github");
    let Some(run) = run else {
        v.waits_for = waits(&v);
        return Ok(v);
    };
    if !repo_ok(sent.gh_repo) {
        return Err("the configured GitHub repo isn't owner/name".into());
    }
    let id = run["id"].as_u64().filter(|i| *i > 0).ok_or("the run has no id")?;
    if sent.gh_run_id.is_some_and(|known| known != id) {
        return Err(format!("run {id} is not the one mf recorded"));
    }
    if !run["repository"]["full_name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(sent.gh_repo)) {
        return Err(format!("run {id} is not of the configured repo"));
    }
    let is = |x: &Value, field: &str, want: &str| x[field].as_str() == Some(want);
    if !(is(run, "head_sha", sent.commit) && is(run, "head_branch", sent.branch) && is(run, "event", "push") && is(run, "path", WORKFLOW)) {
        return Err(format!("run {id} is not of mf's push"));
    }
    let attempt = run["run_attempt"].as_u64().filter(|n| *n > 0).ok_or("the run has no attempt")?;
    v.link = Some(format!("https://github.com/{}/actions/runs/{id}/attempts/{attempt}", sent.gh_repo));

    let listed = jobs.and_then(|j| j["jobs"].as_array()).map(Vec::as_slice).unwrap_or_default();
    let job = match listed {
        [] => None,
        [j] if j["run_id"].as_u64() == Some(id) && j["run_attempt"].as_u64() == Some(attempt) && is(j, "head_sha", sent.commit) && is(j, "name", JOB) => Some(j),
        _ => return Err(format!("run {id}'s jobs aren't the wrapper's one job of attempt {attempt}")),
    };
    let job_status = job.and_then(|j| j["status"].as_str());
    let waiting = |s: Option<&str>| matches!(s, Some("queued" | "waiting" | "requested" | "pending"));
    let status = run["status"].as_str();
    v.state = match status {
        Some("completed") => match run["conclusion"].as_str() {
            Some("success") => State::Pass,
            Some("failure") => State::Fail,
            Some("timed_out") => State::Timeout,
            _ => State::NoVerdict,
        },
        // A run is "in_progress" before a runner has its job: only the job says which.
        _ if matches!(job_status, Some("in_progress" | "completed")) => State::Running,
        _ if waiting(job_status) || (job.is_none() && waiting(status)) => State::Queued,
        _ => State::Unknown,
    };
    v.waits_for = waits(&v);
    let Some(job) = job else { return Ok(v) };
    v.queued_at = time(job["created_at"].as_str()).map(utc);
    // GitHub stamps a queued job's started_at too: only a job a runner has counts.
    if !matches!(job_status, Some("in_progress" | "completed")) || job["conclusion"].as_str() == Some("skipped") {
        return Ok(v);
    }
    let started = time(job["started_at"].as_str());
    let ended = time(job["completed_at"].as_str()).filter(|_| job_status == Some("completed"));
    v.waited_s = between(time(sent.dispatched_at), started);
    v.ran_s = between(started, ended);
    v.started_at = started.map(utc);
    v.completed_at = ended.map(utc);
    Ok(v)
}
