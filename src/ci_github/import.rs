//! GitHub Actions runs mf did not start, kept as CI runs of mf's own (mf-wtcx).
//!
//! Every 15 minutes, for each repo of the server's `github.toml`, one small box reads GitHub
//! ([`super::import_poll`]), and mf writes what it hands back: the job logs, annotations and
//! artifact files under `logs/<repo>/` (so `mf ci log <run>` and `mf ci artifact` read them), a
//! note on `refs/notes/ci-github` (a list, one entry per run attempt on that commit) and a
//! `ci_runs` row with `source = "github"`.
//!
//! They are evidence only, by construction: nothing that judges a commit (the review gate, the
//! merge queue, main's red and green, quarantine, prior failures, usual job times, the jobs a
//! rerun keeps) reads that ref or those rows. A failed one on main or of a schedule tells the
//! repo's `main_watchers` once, and does nothing else.
//!
//! Every word of them is a stranger's: control characters are dropped and lengths capped, job and
//! file names are reduced to plain words before they name anything on disk, and the run's link is
//! built from the repo the server names, never taken from GitHub.

use super::import_poll::{self, Fetched, Reply, Request, safe_rel};
use super::{BOX_CPUS_RESERVE, BOX_EXTRA, BOX_MEMORY, BOX_MEMORY_RESERVE_MB, GITHUB_SECRET, GithubRepos, LIVE, ROOM_WAIT, off};
use crate::base::{CiNote, GITHUB_CI_NOTES, JobResult, RunCause, StepResult};
use crate::config::Root;
use anyhow::{Context, Result, bail};
use base64::Engine;
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;
use std::time::Duration;

/// How often a repo is polled.
pub const POLL_EVERY: i64 = 15 * 60;
/// After a box that failed, or a poll that did not reach its end.
const RETRY: i64 = 5 * 60;
/// How far back the first poll looks.
const FIRST: i64 = 86_400;
/// How far before the last complete poll a poll looks again: runs that were still going, and
/// re-runs of recent ones.
const AGAIN: i64 = 3 * 86_400;
/// A failure older than this when mf first sees it is not news.
const NEWS: i64 = 86_400;
/// How long after it finished a run is tried again when GitHub fails to give a part of it. Well
/// under `NEWS`: a run waited for is still news when it is kept.
const RETRY_FOR: i64 = 6 * 3600;
const TICK: Duration = Duration::from_secs(60);
const BOX_TIME: Duration = Duration::from_secs(10 * 60);
const BOX_NAME: &str = "mf-github-import";
/// The most of a box's reply mf reads.
const REPLY_MAX: u64 = 32 << 20;
/// The most run attempts one commit's note keeps (the newest).
const PER_COMMIT: usize = 100;
/// The most jobs of one run kept.
const JOBS_MAX: usize = 100;

/// One imported run: an ordinary CI note, and where it came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportedRun {
    #[serde(flatten)]
    pub note: CiNote,
    /// Always "github".
    pub source: String,
    /// The head repository beside `ref` when it isn't this repo (a fork's pull request), so a
    /// fork's `main` is never taken for ours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_repo: Option<String>,
    pub link: String,
    pub gh_run_id: u64,
    pub gh_run_attempt: u32,
    pub workflow: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_at: Option<String>,
    pub imported_at: String,
}

/// What mf remembers of one repo's import (mf.db meta `github-import:<repo>`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct State {
    pub github: String,
    /// Nothing created before this is imported.
    pub floor: i64,
    /// When the last complete poll began.
    #[serde(default)]
    pub last_ok: Option<i64>,
    #[serde(default)]
    pub next: i64,
    #[serde(default)]
    pub error: Option<String>,
}

fn state_key(repo: &str) -> String {
    format!("github-import:{repo}")
}

pub fn load_state(c: &Connection, repo: &str) -> Result<Option<State>> {
    Ok(crate::store::meta_get(c, &state_key(repo))?.and_then(|s| serde_json::from_str(&s).ok()))
}

fn save_state(c: &Connection, repo: &str, st: &State) -> Result<()> {
    crate::store::meta_set(c, &state_key(repo), Some(&serde_json::to_string(st)?))
}

/// A stranger's text: no control characters, `max` characters at most.
fn clean(v: &Value, max: usize) -> Option<String> {
    v.as_str().map(|s| s.chars().filter(|c| !c.is_control()).take(max).collect::<String>()).filter(|s| !s.is_empty())
}

/// A stranger's name as a plain word: it names log files and jobs.
fn word(s: &str, max: usize) -> String {
    s.chars().take(max).map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect()
}

/// Two display names can become the same word; never share their log or artifact path.
fn unique_word(names: &mut BTreeSet<String>, name: String, fallback: &str, id: u64) -> String {
    let base = if name.is_empty() { format!("{fallback}-{id}") } else { name };
    if names.insert(base.clone()) {
        return base;
    }
    let stem = format!("{base}-{id}");
    let mut name = stem.clone();
    let mut suffix = 1;
    while !names.insert(name.clone()) {
        name = format!("{stem}-{suffix}");
        suffix += 1;
    }
    name
}

fn ts(v: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(v.as_str()?).ok().map(|d| d.with_timezone(&Utc))
}

fn fmt(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Whole seconds from `a` to `b`; None when unknown, never a zero.
fn secs(a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>) -> Option<u64> {
    u64::try_from((b? - a?).num_seconds()).ok().filter(|s| *s > 0)
}

/// A conclusion of GitHub's as an mf status: cancelled and skipped are neither pass nor fail.
fn status_for(conclusion: Option<&str>) -> &'static str {
    match conclusion {
        Some("success") => "pass",
        Some("failure" | "timed_out") => "fail",
        Some("startup_failure") => "error",
        _ => "skipped",
    }
}

fn job_cause(conclusion: Option<&str>) -> Option<&'static str> {
    match conclusion {
        Some("failure") => Some("failed"),
        Some("timed_out") => Some("timeout"),
        Some("startup_failure") => Some("error"),
        _ => None,
    }
}

/// A run and its jobs as GitHub gave them, as mf keeps them. None for one without what every run
/// must have (an id, a commit, a start) or not finished. The second value: GitHub's job id of each
/// of the note's jobs.
fn convert(f: &Fetched, github: &str, run_no: u64, imported_at: &str) -> Option<(ImportedRun, Vec<u64>)> {
    let run = &f.run;
    let id = run["id"].as_u64()?;
    let attempt = u32::try_from(run["run_attempt"].as_u64().unwrap_or(1).max(1)).ok()?;
    let conclusion = clean(&run["conclusion"], 40)?;
    if run["status"].as_str() != Some("completed") {
        return None;
    }
    let sha = run["head_sha"].as_str().filter(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit()))?.to_ascii_lowercase();
    let created = ts(&run["created_at"]);
    let started = ts(&run["run_started_at"]).or(created)?;
    let branch = clean(&run["head_branch"], 200).unwrap_or_else(|| "unknown".into());
    let path = run["path"].as_str().unwrap_or("").split('@').next().unwrap_or("");
    let file = path.rsplit('/').next().unwrap_or("").trim_end_matches(".yml").trim_end_matches(".yaml");
    let mut stem = word(file, 60);
    if stem.is_empty() {
        stem = format!("run-{id}");
    }
    let mut jobs = vec![];
    let mut ids = vec![];
    let mut names = BTreeSet::new();
    let (mut first, mut last) = (None, None);
    for j in f.jobs.iter().take(JOBS_MAX) {
        let Some(jid) = j["id"].as_u64() else { continue };
        let conclusion = clean(&j["conclusion"], 40);
        let conclusion = conclusion.as_deref();
        let status = status_for(conclusion);
        let (queued, begun, ended) = (ts(&j["created_at"]), ts(&j["started_at"]), ts(&j["completed_at"]));
        if status != "skipped" {
            first = first.into_iter().chain(begun).min();
            last = last.max(ended);
        }
        let name = unique_word(&mut names, word(&clean(&j["name"], 80).unwrap_or_default(), 80), "job", jid);
        let labels = j["labels"].as_array().into_iter().flatten().filter_map(|l| clean(l, 60)).collect::<Vec<_>>().join(", ");
        let steps = j["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| {
                let status = match status_for(s["conclusion"].as_str()) {
                    "error" => "fail",
                    x => x,
                };
                Some(StepResult { name: clean(&s["name"], 200)?, status: status.into(), duration_s: secs(ts(&s["started_at"]), ts(&s["completed_at"])) })
            })
            .collect();
        jobs.push(JobResult {
            job: format!("{stem}/{name}"),
            runs_on: if labels.is_empty() { "github".into() } else { labels },
            status: status.into(),
            started: queued.or(begun).map(fmt),
            duration_s: secs(queued, ended),
            waited_s: secs(queued, begun),
            ran_s: secs(begun, ended),
            summary: conclusion.map(|c| format!("GitHub Actions: {c}")),
            run: None,
            attempt: Some(attempt),
            steps,
            box_started: begun.map(fmt),
            mf_setup: None,
            infra: None,
            warnings: vec![],
            live: None,
            node: None,
            warm: None,
            github: None,
            compile_s: None,
            test_s: None,
            cause: job_cause(conclusion).map(str::to_string),
            continue_on_error: Default::default(),
        });
        ids.push(jid);
    }
    let end = last.or_else(|| ts(&run["updated_at"]));
    let status = status_for(Some(&conclusion));
    let cause = |cause: &str, kind: &str| Some(RunCause { cause: cause.into(), kind: Some(kind.into()), resource: None });
    let cause = match conclusion.as_str() {
        "failure" => cause("fail", "failed"),
        "timed_out" => cause("fail", "box-ended"),
        "startup_failure" => cause("infra", "setup"),
        _ => None,
    };
    let head_repo = match clean(&run["head_repository"]["full_name"], 200) {
        Some(r) if r.eq_ignore_ascii_case(github) => None,
        Some(r) => Some(r),
        // Unsaid (a deleted fork): never taken for ours.
        None => Some("unknown".into()),
    };
    let event = clean(&run["event"], 40);
    let note = CiNote {
        status: status.into(),
        run: run_no,
        sha,
        git_ref: format!("refs/heads/{branch}"),
        started: fmt(started),
        duration_s: secs(Some(started), end),
        waited_s: secs(Some(started), first),
        ran_s: secs(first, end),
        summary: Some(format!("GitHub Actions: {conclusion}")),
        log: format!("mf ci log {run_no}"),
        pushed_by: (event.as_deref() == Some("schedule")).then(|| "schedule".to_string()),
        on_behalf_of: None,
        jobs,
        scheduled: vec![],
        worker: None,
        cause,
    };
    let run = ImportedRun {
        note,
        source: "github".into(),
        head_repo,
        link: format!("https://github.com/{github}/actions/runs/{id}/attempts/{attempt}"),
        gh_run_id: id,
        gh_run_attempt: attempt,
        workflow: stem,
        event,
        queued_at: created.map(fmt),
        imported_at: imported_at.into(),
    };
    Some((run, ids))
}

/// Writes an imported run's logs, annotations and artifact files, as a run of mf's keeps them.
fn write_files(root: &Root, repo: &str, run: &ImportedRun, ids: &[u64], f: &Fetched) -> Result<()> {
    let logs = root.logs_dir().join(repo);
    std::fs::create_dir_all(&logs)?;
    let at = |id: Option<u64>| id.and_then(|id| ids.iter().position(|i| *i == id));
    // The job an artifact's name mentions, or the first.
    let plain = |s: &str| s.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect::<String>();
    let names: Vec<String> = run.note.jobs.iter().map(|j| plain(j.job.split_once('/').map_or("", |x| x.1))).collect();
    // A run GitHub ran no job of (a broken workflow) has one log, the run's own.
    let slots: Vec<Option<&str>> = if run.note.jobs.is_empty() { vec![None] } else { run.note.jobs.iter().map(|j| Some(j.job.as_str())).collect() };
    for (i, job) in slots.into_iter().enumerate() {
        let log_path = crate::ci::log_file(&logs, run.note.run, job);
        let out = crate::ci::out_dir(&log_path);
        let mut log: String = f.logs.iter().filter(|l| at(Some(l.job_id)) == Some(i)).map(|l| l.text.as_str()).collect();
        let mut left: Vec<String> = f.skipped.iter().filter(|s| at(s.job_id).unwrap_or(0) == i).map(|s| s.text.clone()).collect();
        let mut artifact_names = BTreeSet::new();
        for a in &f.artifacts {
            let want = plain(&a.name);
            let owner = names.iter().position(|n| !n.is_empty() && want.contains(n.as_str())).unwrap_or(0);
            if owner != i {
                continue;
            }
            let name = unique_word(&mut artifact_names, word(&a.name, 100), "artifact", a.id);
            let dir = out.join("artifacts").join(name);
            if let Err(why) = write_artifact(&dir, &a.files) {
                let _ = std::fs::remove_dir_all(&dir);
                eprintln!("mf github import: {repo}: run {}: an artifact: {why:#}", run.note.run);
                left.push(format!("artifact {}: left out: it could not be saved", word(&a.name, 100)));
            }
        }
        let annotations: Vec<String> = f
            .annotations
            .iter()
            .filter(|a| at(Some(a.job_id)) == Some(i))
            .filter_map(|a| {
                let line = a.annotation.to_string();
                crate::ci::check_annotation(&line).ok().map(|_| line)
            })
            .take(crate::ci::ANNOTATIONS_MAX)
            .collect();
        if !annotations.is_empty() {
            std::fs::create_dir_all(&out)?;
            std::fs::write(out.join("annotations.jsonl"), annotations.join("\n") + "\n")?;
        }
        for line in &annotations {
            let a: Value = serde_json::from_str(line)?;
            let text = |k: &str| a[k].as_str().map(|s| s.replace('\n', " "));
            let place = text("file").map(|f| a["line"].as_u64().map_or(f.clone(), |l| format!("{f}:{l}")));
            left.push(["annotation".to_string()].into_iter().chain([text("level"), place, text("title"), text("message")].into_iter().flatten()).collect::<Vec<_>>().join(": "));
        }
        if job.is_none() {
            left.insert(0, "GitHub ran no job for this run".into());
        } else if log.is_empty() && left.is_empty() {
            left.push("GitHub gave no log for this job".into());
        }
        for why in left {
            if !log.is_empty() && !log.ends_with('\n') {
                log.push('\n');
            }
            log.push_str(&format!("microforge: GitHub import: {}\n", why.chars().filter(|c| !c.is_control()).take(500).collect::<String>()));
        }
        std::fs::write(&log_path, log)?;
    }
    Ok(())
}

fn write_artifact(dir: &Path, files: &[import_poll::File]) -> Result<()> {
    for f in files.iter().take(import_poll::ARTIFACT_FILES_MAX) {
        let parts = safe_rel(&f.path).context("an unsafe file name")?;
        let mut to = dir.to_path_buf();
        to.extend(parts);
        let bytes = base64::engine::general_purpose::STANDARD.decode(&f.data).context("not base64")?;
        std::fs::create_dir_all(to.parent().context("a file without a directory")?)?;
        std::fs::write(&to, bytes)?;
    }
    Ok(())
}

/// The imported runs on a commit, oldest first.
pub fn on_commit(repo: &Path, sha: &str) -> Result<Vec<ImportedRun>> {
    let Some(body) = crate::git::note_show(repo, GITHUB_CI_NOTES, sha)? else { return Ok(vec![]) };
    serde_json::from_str(&body).with_context(|| format!("{GITHUB_CI_NOTES} of {sha}"))
}

fn insert_rows(c: &Connection, repo: &str, r: &ImportedRun) -> Result<()> {
    let n = &r.note;
    let ended = |start: Option<&str>, secs: Option<u64>| Some(fmt(DateTime::parse_from_rfc3339(start?).ok()?.with_timezone(&Utc) + chrono::Duration::seconds(i64::try_from(secs?).ok()?)));
    let int = |v: Option<u64>| v.and_then(|v| i64::try_from(v).ok());
    crate::store::in_transaction(c, || {
        let cause = n.cause.as_ref();
        c.execute(
            "INSERT INTO ci_runs (repo, source, source_id, run, commit_sha, git_ref, branch, workflows, trigger, status,
                summary, log, cause, cause_kind, queued_at, started_at, ended_at, waited_s, ran_s, duration_s,
                gh_run_id, gh_run_attempt, link, imported_at, head_repo, version_at)
             VALUES (?1, 'github', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25)",
            params![
                repo,
                format!("{}:{}", r.gh_run_id, r.gh_run_attempt),
                int(Some(n.run)),
                n.sha,
                n.git_ref,
                n.git_ref.strip_prefix("refs/heads/"),
                serde_json::to_string(&[&r.workflow])?,
                r.event,
                n.status,
                n.summary,
                n.log,
                cause.map(|c| c.cause.as_str()),
                cause.and_then(|c| c.kind.as_deref()),
                r.queued_at,
                n.started,
                ended(Some(&n.started), n.duration_s),
                int(n.waited_s),
                int(n.ran_s),
                int(n.duration_s),
                int(Some(r.gh_run_id)),
                r.gh_run_attempt,
                r.link,
                r.imported_at,
                r.head_repo,
                Utc::now().timestamp_millis(),
            ],
        )?;
        let run_id = c.last_insert_rowid();
        for j in &n.jobs {
            c.execute(
                "INSERT INTO ci_job_attempts (run_id, repo, run, job, attempt, status, summary, cause, queued_at, started_at, ended_at, waited_s, ran_s, duration_s, place, link)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 'github', ?15)",
                params![run_id, repo, int(Some(n.run)), j.job, r.gh_run_attempt, j.status, j.summary, j.cause, j.started, j.box_started, ended(j.started.as_deref(), j.duration_s), int(j.waited_s), int(j.ran_s), int(j.duration_s), r.link],
            )?;
        }
        Ok(())
    })
}

/// Keeps one fetched run attempt: files, note, then its row, which says mf has it. None when it
/// was there already or is not one to keep.
fn keep(root: &Root, c: &Connection, repo: &str, bare: &Path, github: &str, f: &Fetched, now: i64) -> Result<Option<ImportedRun>> {
    let (Some(id), attempt) = (f.run["id"].as_u64(), f.run["run_attempt"].as_u64().unwrap_or(1).max(1)) else { return Ok(None) };
    let have: Option<i64> = c.query_row("SELECT 1 FROM ci_runs WHERE repo = ?1 AND source = 'github' AND source_id = ?2", params![repo, format!("{id}:{attempt}")], |r| r.get(0)).optional()?;
    if have.is_some() {
        return Ok(None);
    }
    let Some(sha) = f.run["head_sha"].as_str().filter(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())) else { return Ok(None) };
    let sha = sha.to_ascii_lowercase();
    // A number it got before a stop between its note and its row.
    let before = on_commit(bare, &sha)?.into_iter().find(|r| r.gh_run_id == id && u64::from(r.gh_run_attempt) == attempt);
    let (run_no, imported_at) = match before {
        Some(r) => (r.note.run, r.imported_at),
        None => (crate::store::next_run(c)?, fmt(DateTime::from_timestamp(now, 0).context("the time")?)),
    };
    let Some((run, ids)) = convert(f, github, run_no, &imported_at) else { return Ok(None) };
    write_files(root, repo, &run, &ids, f)?;
    crate::git::note_update(bare, GITHUB_CI_NOTES, &sha, |old| {
        let mut all: Vec<ImportedRun> = old.and_then(|b| serde_json::from_str(&b).ok()).unwrap_or_default();
        all.retain(|r| (r.gh_run_id, r.gh_run_attempt) != (run.gh_run_id, run.gh_run_attempt));
        all.push(run.clone());
        let over = all.len().saturating_sub(PER_COMMIT);
        all.drain(..over);
        serde_json::to_string(&all).ok()
    })?;
    insert_rows(c, repo, &run)?;
    Ok(Some(run))
}

/// Whether a run new to mf is news for the repo's watchers: it failed, on our main or of a
/// schedule, lately. What ended before the import `began` is the past it brings in: never news,
/// however late it is kept.
fn news(r: &ImportedRun, began: i64, now: i64) -> bool {
    let n = &r.note;
    let ended = DateTime::parse_from_rfc3339(&n.started).map(|d| d.timestamp() + n.duration_s.unwrap_or(0) as i64).ok();
    matches!(n.status.as_str(), "fail" | "error")
        && r.head_repo.is_none()
        && (n.git_ref == crate::base::MAIN || r.event.as_deref() == Some("schedule"))
        && ended.is_some_and(|e| e > began && now - e <= NEWS)
}

/// What a poll asks its box.
fn request(c: &Connection, repo: &str, st: &State, now: i64) -> Result<Request> {
    let mut known = BTreeMap::new();
    let mut q = c.prepare("SELECT gh_run_id, MAX(gh_run_attempt) FROM ci_runs WHERE repo = ?1 AND source = 'github' AND gh_run_id IS NOT NULL GROUP BY gh_run_id")?;
    for row in q.query_map([repo], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
        let (id, attempt) = row?;
        known.insert(id as u64, attempt as u64);
    }
    // mf's own, by mf's records; `github_jobs` is made by the first GitHub job.
    let mut own = BTreeSet::new();
    let has_jobs: i64 = c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'github_jobs'", [], |r| r.get(0))?;
    let mut sql = vec!["SELECT gh_run_id FROM ci_runs WHERE repo = ?1 AND source = 'mf' AND gh_run_id IS NOT NULL"];
    if has_jobs > 0 {
        sql.push("SELECT run_id FROM github_jobs WHERE repo = ?1 AND run_id IS NOT NULL");
    }
    let mut q = c.prepare(&sql.join(" UNION "))?;
    for id in q.query_map([repo], |r| r.get::<_, i64>(0))? {
        own.insert(id? as u64);
    }
    let since = st.floor.max(st.last_ok.map_or(st.floor, |t| t - AGAIN));
    Ok(Request { repo: st.github.clone(), since, known, own, own_prefix: format!("mf/{repo}/"), retry_since: now - RETRY_FOR, max_calls: import_poll::POLL_CALLS })
}

pub type RunBox<'a> = &'a dyn Fn(&Request) -> std::result::Result<Reply, String>;
pub type Tell<'a> = &'a dyn Fn(&str, &str, Value);

/// One repo's poll, when it is due.
pub fn tick(root: &Root, repo: &str, github: &str, now: i64, run_box: RunBox, tell: Tell) -> Result<()> {
    let bare = root.repo_path(repo)?;
    if !bare.is_dir() {
        return Ok(());
    }
    crate::archived_repo::refuse_write(&root.dir, repo).map_err(|e| anyhow::anyhow!("{e}"))?;
    crate::archived_repo::reset::disarm(root, repo)?;
    let c = crate::store::open(&root.dir)?;
    let mut st = load_state(&c, repo)?.filter(|s| s.github == github).unwrap_or_else(|| State { github: github.into(), floor: now - FIRST, ..State::default() });
    if now < st.next {
        return Ok(());
    }
    let req = request(&c, repo, &st, now)?;
    // Before the box: an mf that stops while it runs asks again later, not at once.
    st.next = now + RETRY;
    save_state(&c, repo, &st)?;
    let reply = match run_box(&req) {
        Ok(r) => r,
        Err(why) => {
            eprintln!("mf github import: {repo}: {why}");
            st.error = Some("Import failed; mf tries again on its own. The server's log says why.".into());
            return save_state(&c, repo, &st);
        }
    };
    let mut failed = false;
    for f in &reply.runs {
        match keep(root, &c, repo, &bare, github, f, now) {
            Ok(Some(run)) if news(&run, st.floor + FIRST, now) => {
                let jobs: Vec<&str> = run.note.jobs.iter().filter(|j| matches!(j.status.as_str(), "fail" | "error")).map(|j| j.job.as_str()).collect();
                let branch = run.note.git_ref.strip_prefix("refs/heads/").unwrap_or(&run.note.git_ref);
                tell(
                    "github_import_failed",
                    &format!("A GitHub Actions run of {github} failed on {branch}: run {} ({})", run.note.run, run.workflow),
                    json!({ "branch": branch, "sha": run.note.sha, "run": run.note.run, "status": run.note.status, "source": "github", "link": run.link, "scheduled": run.event.as_deref() == Some("schedule"), "jobs": jobs }),
                );
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("mf github import: {repo}: keeping a run: {e:#}");
                failed = true;
            }
        }
    }
    if let Some(why) = &reply.error {
        eprintln!("mf github import: {repo}: {why}");
    }
    st.error = if failed {
        Some("A finished run could not be saved; mf tries again on its own. The server's log says why.".into())
    } else {
        reply.error.as_ref().map(|_| "GitHub did not give everything; mf tries again on its own.".into())
    };
    if reply.complete && !failed {
        st.last_ok = Some(now);
        st.next = now + POLL_EVERY;
    } else if !reply.runs.is_empty() {
        st.next = now + RETRY;
    } else {
        st.next = now + POLL_EVERY;
    }
    if reply.rate_low {
        let reset = reply.rate.map_or(now, |r| r.reset);
        st.next = (reset + 5).clamp(now + POLL_EVERY, now + 3600);
        st.error = Some("Import is waiting: GitHub's hourly limit is nearly spent. It carries on after the limit resets.".into());
    }
    save_state(&c, repo, &st)
}

/// The newest `limit` imported runs of a repo and how the import stands.
pub fn recent(root: &Root, repo: &str, limit: usize) -> Result<Value> {
    let c = crate::store::open(&root.dir)?;
    let github = GithubRepos::load(root).ok().flatten().and_then(|r| r.get(repo).map(str::to_string));
    let st = load_state(&c, repo)?;
    let mut q = c.prepare(
        "SELECT id, run, commit_sha, git_ref, head_repo, workflows, trigger, status, summary, started_at, duration_s, waited_s, ran_s, link, imported_at
         FROM ci_runs WHERE repo = ?1 AND source = 'github' ORDER BY started_at DESC, run DESC LIMIT ?2",
    )?;
    let mut jq = c.prepare("SELECT job, status, started_at, waited_s, ran_s, duration_s FROM ci_job_attempts WHERE run_id = ?1 ORDER BY job")?;
    let set = |m: &mut serde_json::Map<String, Value>, k: &str, v: Value| {
        if !v.is_null() {
            m.insert(k.into(), v);
        }
    };
    let rows = q.query_map(params![repo, limit as i64], |r| {
        let mut m = serde_json::Map::new();
        set(&mut m, "source", json!("github"));
        set(&mut m, "run", json!(r.get::<_, Option<i64>>(1)?));
        set(&mut m, "sha", json!(r.get::<_, String>(2)?));
        set(&mut m, "ref", json!(r.get::<_, Option<String>>(3)?));
        set(&mut m, "head_repo", json!(r.get::<_, Option<String>>(4)?));
        set(&mut m, "workflow", json!(r.get::<_, Option<String>>(5)?.and_then(|w| serde_json::from_str::<Vec<String>>(&w).ok()).and_then(|w| w.into_iter().next())));
        set(&mut m, "event", json!(r.get::<_, Option<String>>(6)?));
        set(&mut m, "status", json!(r.get::<_, String>(7)?));
        set(&mut m, "summary", json!(r.get::<_, Option<String>>(8)?));
        set(&mut m, "started", json!(r.get::<_, Option<String>>(9)?));
        set(&mut m, "duration_s", json!(r.get::<_, Option<i64>>(10)?));
        set(&mut m, "waited_s", json!(r.get::<_, Option<i64>>(11)?));
        set(&mut m, "ran_s", json!(r.get::<_, Option<i64>>(12)?));
        set(&mut m, "link", json!(r.get::<_, Option<String>>(13)?));
        set(&mut m, "imported_at", json!(r.get::<_, String>(14)?));
        Ok((r.get::<_, i64>(0)?, m))
    })?;
    let mut runs = vec![];
    for row in rows {
        let (id, mut m) = row?;
        let jobs = jq
            .query_map([id], |r| {
                let mut m = serde_json::Map::new();
                set(&mut m, "job", json!(r.get::<_, String>(0)?));
                set(&mut m, "status", json!(r.get::<_, String>(1)?));
                set(&mut m, "started", json!(r.get::<_, Option<String>>(2)?));
                set(&mut m, "waited_s", json!(r.get::<_, Option<i64>>(3)?));
                set(&mut m, "ran_s", json!(r.get::<_, Option<i64>>(4)?));
                set(&mut m, "duration_s", json!(r.get::<_, Option<i64>>(5)?));
                Ok(Value::Object(m))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        m.insert("jobs".into(), jobs.into());
        runs.push(Value::Object(m));
    }
    let connection = super::push_main::shown(root, &c, repo, github.as_deref())?;
    Ok(json!({
        "connection": connection,
        "github": github.or_else(|| st.as_ref().map(|s| s.github.clone())),
        "last_ok": st.as_ref().and_then(|s| s.last_ok).and_then(|t| DateTime::from_timestamp(t, 0)).map(fmt),
        "error": st.as_ref().and_then(|s| s.error.clone()),
        "runs": runs,
    }))
}

/// The import box's zone: GitHub's API for the one repo, read only, and the logs' storage. No
/// github.com, so no push.
pub fn box_zone(repo: &str) -> Value {
    json!({
        "reach": [
            { "host": "api.github.com", "methods": ["GET"], "paths": [format!("/repos/{repo}/**")] },
            { "host": "*.blob.core.windows.net", "methods": ["GET"] },
        ],
        "inject": [
            { "host": "api.github.com", "header": "Authorization", "format": "Bearer {secret}", "secret": GITHUB_SECRET, "paths": [format!("/repos/{repo}/**")] },
        ],
    })
}

fn write_payload(dir: &Path) -> Result<()> {
    let me = std::env::current_exe().context("finding mf's own binary")?;
    std::fs::copy(&me, dir.join("mf")).with_context(|| format!("copying {}", me.display()))?;
    std::fs::set_permissions(dir.join("mf"), std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    let script = r#"set -u
if [ -z "${MF_GITHUB_CA_FILE:-}" ]; then
  for f in "${SSL_CERT_FILE:-}" /wicket/ca/ca.pem; do
    if [ -n "$f" ] && [ -r "$f" ]; then export MF_GITHUB_CA_FILE="$f"; break; fi
  done
fi
"$MF_BOX/mf" ci github-import-box --request "$MF_BOX/req.json" --out "$MF_BOX/result.json"
c=$?
if [ -f "$MF_BOX/result.json" ]; then
  for i in 1 2 3; do
    curl -sSf --max-time 30 --noproxy '*' -H 'Expect:' -T "$MF_BOX/result.json" "$MF_FEED/result" >/dev/null && exit "$c"
    if [ "$i" != 3 ]; then
      sleep "$i"
      MF_FEED=$(MF_FEED_TIMEOUT=5 bash "$MF_BOX/.mf-feed" || echo "$MF_FEED")
    fi
  done
  exit 1
fi
exit "$c"
"#;
    std::fs::write(dir.join("run.sh"), script)?;
    Ok(())
}

fn read_reply(path: &Path) -> Result<Reply> {
    let mut bytes = vec![];
    std::fs::File::open(path).context("no result")?.take(REPLY_MAX + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > REPLY_MAX {
        bail!("over {REPLY_MAX} bytes");
    }
    Ok(serde_json::from_slice(&bytes)?)
}

/// Polls in a box of its own, as a GitHub job runs in one.
fn in_box(r: &crate::ci_spawn::SpawnRunner, work: &Path, req: &Request) -> std::result::Result<Reply, String> {
    use crate::ci_spawn::{Child, Ended, Feed, Nodes};
    if let Some(why) = off(&req.repo) {
        return Err(format!("GitHub is off for this mf: {why}"));
    }
    let live = format!("import:{}", req.repo);
    {
        let mut l = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        if l.len() >= r.github_boxes {
            return Err(format!("{} GitHub boxes are running already ([ci.spawn] github_boxes)", r.github_boxes));
        }
        l.insert(live.clone());
    }
    let res = (|| {
        let tmp = std::fs::create_dir_all(work).and_then(|_| tempfile::Builder::new().prefix("mf-github-import-").tempdir_in(work)).map_err(|e| format!("making its box's directory: {e}"))?;
        let dir = tmp.path().join("box");
        std::fs::create_dir_all(&dir).map_err(|e| format!("making its box's directory: {e}"))?;
        std::fs::write(dir.join("req.json"), serde_json::to_vec(req).map_err(|e| e.to_string())?).map_err(|e| format!("writing its request: {e}"))?;
        write_payload(&dir).map_err(|e| format!("writing its box's payload: {e:#}"))?;
        let zone = box_zone(&req.repo);
        let child = Child { name: BOX_NAME, image: None, memory: BOX_MEMORY, cpus: 1, reach: &[], job_box: false, nodes: Nodes::default(), git: None, memory_reserve: Some(BOX_MEMORY_RESERVE_MB), cpus_reserve: Some(BOX_CPUS_RESERVE), warm: &[], zone: Some(&zone) };
        let (result, log) = (tmp.path().join("result.json"), tmp.path().join("box.log"));
        let end = Feed::shared(r.feed_port).and_then(|f| {
            f.offer_to_children(&r.gateway)?;
            crate::ci_spawn::run_bounded(r, f, &child, &dir, &log, BOX_TIME + BOX_EXTRA, Some(&result), None, ROOM_WAIT)
        });
        match end {
            Err(e) => Err(format!("its GitHub import box didn't run: {e:#}")),
            Ok(b) => match b.ended {
                Ended::Exited(0) => read_reply(&result).map_err(|e| format!("its GitHub import box's result: {e:#}")),
                Ended::Exited(n) => Err(format!("its GitHub import box exited {n}")),
                Ended::Box(why) => Err(format!("its GitHub import box ended: {why}")),
                Ended::TimedOut => Err("its GitHub import box ran past its time".into()),
            },
        }
    })();
    LIVE.lock().unwrap_or_else(|e| e.into_inner()).remove(&live);
    res
}

/// mf serve's loop: every [`TICK`], each listed repo, on the leader only.
pub fn spawn(root: Root) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(TICK);
            crate::serve_lock::as_leader(|| {
                let repos = match GithubRepos::load(&root) {
                    Ok(Some(r)) => r,
                    Ok(None) => return,
                    Err(e) => return eprintln!("mf: importing GitHub runs: {e:#}"),
                };
                for (repo, github) in repos.pairs() {
                    let run_box = |req: &Request| match crate::ci_settings::Settings::load(&root) {
                        Ok(cs) => match &cs.sandbox {
                            crate::ci_settings::Sandbox::Spawn(r) => in_box(r, &root.work_dir(), req),
                            _ => Err("mf's CI sandbox isn't \"spawn\": the GitHub box needs one".into()),
                        },
                        Err(e) => Err(format!("mf.toml's [ci]: {e:#}")),
                    };
                    let tell = |kind: &str, summary: &str, d: Value| crate::wake::tell_watchers(&root, repo, kind, summary, d);
                    if let Err(e) = tick(&root, repo, github, Utc::now().timestamp(), &run_box, &tell) {
                        eprintln!("mf: {repo}: importing GitHub runs: {e:#}");
                    }
                }
            });
        }
    });
}

#[cfg(test)]
mod tests;
