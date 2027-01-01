//! History of CI runs, job attempts and kept files in mf.db (mf-ediz).
//!
//! `refs/notes/ci` keeps only the latest run of a commit, and logs expire. These tables are an
//! evidence-only record: gate, queue and status still judge only `refs/notes/ci`, and a failed
//! write here is logged, never allowed to fail or change a run's end. They are additive
//! (`CREATE TABLE IF NOT EXISTS`) so an older mf after a rollback ignores them, and they live in
//! mf.db so backups carry them.
//!
//! Note writes hand their note to one writer thread through a bounded queue under the forge's note
//! lock; the writer opens and writes mf.db after that lock is released. A full queue or failed
//! write is a hole that the resumable history backfill fills from `refs/notes/ci`.
//!
//! The tables are additive and never pruned. A kept file's `sha256` is always NULL today (mf has
//! not hashed it); backup finds a kept file by its `logs/<rel>.~<sha256 of the compressed
//! object>.zst` name without mf opening it.
//!
//! `run_causes` (mf-pg06.7) stays beside these tables: it is an index for cause statistics, one
//! row per run number, and `job_times` measures a job's usual pass time by job, without a run.

use crate::base::CiNote;
use crate::forge::Forge;
use anyhow::Result;
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, Instant};

/// Note-version commits applied per backfill transaction.
const BATCH_COMMITS: usize = 40;
/// How many note hand-overs may wait for the writer before writes become holes for resync.
const QUEUE_CAP: usize = 4096;
/// Files may be written a moment after the note's truncated end time (the run log often is).
const FILE_END_GRACE_S: i64 = 5;
/// How often mf serve runs the cheap resync after the startup backfill.
const RESYNC_EVERY_S: u64 = 3600;

fn progress_key(repo: &str) -> String {
    format!("ci_evidence_progress:{repo}")
}

fn short(s: &str) -> String {
    s.chars().take(12).collect()
}

#[cfg(test)]
pub(crate) mod test_hooks {
    use super::*;
    pub(crate) type BatchHook = Box<dyn FnMut(usize, &Connection) + Send>;
    pub(crate) static BEFORE_BATCH_TX: std::sync::Mutex<Option<BatchHook>> = std::sync::Mutex::new(None);
    pub(crate) fn before_batch_tx(batch_no: usize, c: &Connection) {
        let mut g = BEFORE_BATCH_TX.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = g.as_mut() {
            f(batch_no, c);
        }
    }
}

/// At most one CI evidence failure line an hour, with the number suppressed since the last
/// line; the first failure of an outage and the recovery are always said.
const WARN_EVERY: Duration = Duration::from_secs(3600);

#[derive(Default)]
struct WarningGate {
    last: Option<Instant>,
    suppressed: u64,
    failing: bool,
    /// Whether this outage had a failure line of its own; a hidden recovery after a suppressed
    /// failure (or a second recovery) says nothing.
    announced: bool,
}

impl WarningGate {
    fn failure(&mut self, now: Instant, msg: &str) -> Option<String> {
        self.failing = true;
        match self.last {
            None => {
                self.last = Some(now);
                self.suppressed = 0;
                self.announced = true;
                Some(msg.to_string())
            }
            Some(last) if now.saturating_duration_since(last) >= WARN_EVERY => {
                let n = self.suppressed;
                self.last = Some(now);
                self.suppressed = 0;
                self.announced = true;
                Some(if n == 0 { msg.to_string() } else { format!("{msg} ({n} more since the last CI evidence warning)") })
            }
            Some(_) => {
                self.suppressed += 1;
                None
            }
        }
    }

    /// The recovery line is said once for a failure line that was actually logged; `last` stays,
    /// so failures that alternate with successes keep the hourly limit across the recovery.
    fn working_again(&mut self, now: Instant) -> Option<String> {
        if !self.failing {
            return None;
        }
        self.failing = false;
        if !self.announced {
            return None;
        }
        let n = self.suppressed;
        self.announced = false;
        self.suppressed = 0;
        self.last = Some(now);
        Some(if n == 0 { "mf ci: recording CI evidence works again".to_string() } else { format!("mf ci: recording CI evidence works again ({n} warnings since the last one)") })
    }
}

static WARNINGS: Mutex<WarningGate> = Mutex::new(WarningGate { last: None, suppressed: 0, failing: false, announced: false });

fn warn_once(msg: String) {
    let line = WARNINGS.lock().unwrap_or_else(|e| e.into_inner()).failure(Instant::now(), &msg);
    if let Some(line) = line {
        eprintln!("{line}");
    }
}

fn warn_working() {
    let line = WARNINGS.lock().unwrap_or_else(|e| e.into_inner()).working_again(Instant::now());
    if let Some(line) = line {
        eprintln!("{line}");
    }
}

static SERVER_STARTED: OnceLock<DateTime<Utc>> = OnceLock::new();
fn server_started() -> DateTime<Utc> {
    *SERVER_STARTED.get_or_init(Utc::now)
}

pub fn setup(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS ci_runs (
            id              INTEGER PRIMARY KEY AUTOINCREMENT,
            repo            TEXT NOT NULL,
            source          TEXT NOT NULL,
            source_id       TEXT NOT NULL,
            run             INTEGER,
            commit_sha      TEXT NOT NULL,
            git_ref         TEXT,
            branch          TEXT,
            workflows       TEXT,
            trigger         TEXT,
            status          TEXT NOT NULL,
            summary         TEXT,
            log             TEXT,
            warnings        TEXT,
            cause           TEXT,
            cause_kind      TEXT,
            cause_resource  TEXT,
            queued_at       TEXT,
            started_at      TEXT,
            ended_at        TEXT,
            waited_s        INTEGER,
            ran_s           INTEGER,
            duration_s      INTEGER,
            gh_run_id       INTEGER,
            gh_run_attempt  INTEGER,
            link            TEXT,
            -- When mf wrote this row to mf.db (also for live rows, not only backfilled ones).
            imported_at     TEXT NOT NULL,
            version_at      INTEGER NOT NULL DEFAULT 0,
            -- live: recorded as the run happened; backfill: filled from refs/notes/ci's history.
            origin          TEXT NOT NULL DEFAULT 'live',
            UNIQUE (repo, source, source_id)
         );
         CREATE INDEX IF NOT EXISTS ci_runs_head ON ci_runs (repo, commit_sha, started_at, run);
         CREATE INDEX IF NOT EXISTS ci_runs_repo_started ON ci_runs (repo, started_at);
         CREATE INDEX IF NOT EXISTS ci_runs_branch ON ci_runs (repo, git_ref, started_at, run);
         CREATE INDEX IF NOT EXISTS ci_runs_gh ON ci_runs (repo, gh_run_id, gh_run_attempt);
         CREATE TABLE IF NOT EXISTS ci_job_attempts (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            run_id      INTEGER NOT NULL REFERENCES ci_runs(id) ON DELETE CASCADE,
            repo        TEXT NOT NULL,
            run         INTEGER NOT NULL,
            from_run    INTEGER,
            job         TEXT NOT NULL,
            attempt     INTEGER NOT NULL,
            status      TEXT NOT NULL,
            summary     TEXT,
            exit_code   INTEGER,
            cause       TEXT,
            queued_at   TEXT,
            started_at  TEXT,
            ended_at    TEXT,
            waited_s    INTEGER,
            ran_s       INTEGER,
            duration_s  INTEGER,
            place       TEXT,
            link        TEXT,
            UNIQUE (run_id, job, attempt)
         );
         CREATE INDEX IF NOT EXISTS ci_job_attempts_job_time ON ci_job_attempts (repo, job, started_at);
         CREATE INDEX IF NOT EXISTS ci_job_attempts_place ON ci_job_attempts (repo, place, started_at);
         CREATE TABLE IF NOT EXISTS ci_files (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            run_id      INTEGER NOT NULL REFERENCES ci_runs(id) ON DELETE CASCADE,
            job         TEXT,
            attempt     INTEGER,
            kind        TEXT NOT NULL,
            name        TEXT NOT NULL,
            rel         TEXT NOT NULL,
            size        INTEGER NOT NULL,
            mtime       INTEGER NOT NULL,
            sha256      TEXT,
            UNIQUE (run_id, rel)
         );
         CREATE INDEX IF NOT EXISTS ci_files_rel ON ci_files (rel);",
    )?;
    // An imported GitHub run of a fork's branch (mf-wtcx): NULL for every other row.
    crate::store::add_column(c, "ci_runs", "head_repo", "TEXT")?;
    Ok(())
}

fn ended(status: &str) -> bool {
    !matches!(status, "queued" | "running" | "pending")
}

fn unfinished(status: &str) -> bool {
    !ended(status)
}

fn nonempty(s: &str) -> Option<&str> {
    (!s.is_empty()).then_some(s)
}

fn parse_ts(s: Option<&str>) -> Option<DateTime<Utc>> {
    s.and_then(|s| DateTime::parse_from_rfc3339(s).ok()).map(|d| d.with_timezone(&Utc))
}

fn fmt_ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn end_dt(start: Option<&str>, secs: Option<u64>) -> Option<DateTime<Utc>> {
    let t = parse_ts(start)?;
    let secs = secs?;
    Some(t + chrono::Duration::seconds(secs as i64))
}

fn end_after(start: Option<&str>, secs: Option<u64>) -> Option<String> {
    end_dt(start, secs).map(fmt_ts)
}

/// What a job's summary says its exit was, when it says an actual `exit N`.
pub(crate) fn parse_exit(summary: Option<&str>) -> Option<i64> {
    let s = summary?;
    let bytes = s.as_bytes();
    let mut at = 0;
    while let Some(i) = s[at..].find("exit ") {
        let start = at + i;
        at = start + 5;
        if start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
            continue;
        }
        let rest = &s[start + 5..];
        let mut end = 0;
        if rest.starts_with('-') {
            end = 1;
        }
        while end < rest.len() && rest.as_bytes()[end].is_ascii_digit() {
            end += 1;
        }
        if end > 0 && (end > 1 || rest.as_bytes()[0].is_ascii_digit())
            && let Ok(n) = rest[..end].parse::<i64>()
        {
            return Some(n);
        }
    }
    None
}

fn workflows_json(note: &CiNote) -> Option<String> {
    let mut w = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for j in &note.jobs {
        if let Some(name) = j.job.split('/').next()
            && seen.insert(name.to_string())
        {
            w.push(name);
        }
    }
    if w.is_empty() { None } else { serde_json::to_string(&w).ok() }
}

/// A note alone knows schedule and merge-queue runs; a push and a manual rerun look alike.
fn trigger_of(note: &CiNote) -> Option<&'static str> {
    if note.pushed_by.as_deref() == Some("schedule") {
        Some("schedule")
    } else if note.pushed_by.as_deref() == Some("mf-queue") || note.git_ref.starts_with("refs/mf/queue/") {
        Some("merge_queue")
    } else {
        None
    }
}

fn warnings_json(note: &CiNote) -> Option<String> {
    let warnings: Vec<Value> = note
        .jobs
        .iter()
        .filter(|j| j.status == "pass")
        .flat_map(|j| {
            j.warnings
                .iter()
                .map(move |w| serde_json::json!({ "job": j.job, "kind": w.kind, "test": w.test, "file": w.file, "line": w.line, "retries": w.retries, "count": w.count }))
        })
        .collect();
    if warnings.is_empty() { None } else { serde_json::to_string(&warnings).ok() }
}

fn branch_of(git_ref: &str) -> &str {
    git_ref.strip_prefix("refs/heads/").unwrap_or(git_ref)
}

fn source_id(note: &CiNote) -> String {
    format!("{}:{}:{}", note.sha, note.run, nonempty(&note.started).unwrap_or(""))
}

fn same_started(a: Option<&str>, b: Option<&str>) -> bool {
    nonempty(a.unwrap_or("")) == nonempty(b.unwrap_or(""))
}

fn table_exists(c: &Connection, name: &str) -> bool {
    c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1", [name], |r| r.get::<_, i64>(0)).map(|n| n > 0).unwrap_or(false)
}

/// A GitHub job's row, if the GitHub table exists and has it: (GitHub run id, state).
fn github_job(c: &Connection, repo: &str, run: u64, job: &str, attempt: i64) -> Option<(Option<u64>, String)> {
    if !table_exists(c, "github_jobs") {
        return None;
    }
    c.query_row(
        "SELECT run_id, state FROM github_jobs WHERE repo = ?1 AND run = ?2 AND job = ?3 AND attempt = ?4",
        params![repo, run as i64, job, attempt],
        |r| Ok((r.get::<_, Option<i64>>(0)?.map(|v| v as u64), r.get::<_, String>(1)?)),
    )
    .optional()
    .ok()
    .flatten()
}

/// The GitHub page base for one repo's runs, loaded once per pass rather than once per job.
struct GithubRunLink {
    base: String,
    repo: String,
}

impl GithubRunLink {
    fn load(repo_path: &Path) -> Option<Self> {
        let setting = crate::ci_github::Setting::load(repo_path).ok().flatten()?;
        let base = std::env::var("MF_GITHUB_GIT").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "https://github.com".into());
        Some(Self { base, repo: setting.repo })
    }

    fn url(&self, run_id: u64) -> String {
        format!("{}/{}/actions/runs/{run_id}", self.base.trim_end_matches('/'), self.repo)
    }
}

/// The node a job attempt really ran on, from that attempt's start attempts' wicket end/state
/// fields (never wicket's spawn answer's first choice). With no start attempts at all, falls back
/// to the note's learned node.
type PlaceRow = (Option<String>, Option<i64>, Option<String>, Option<String>, i64);

fn box_place(c: &Connection, repo: &str, run: u64, job: &str, attempt: i64, note_node: Option<&str>) -> Option<String> {
    let mut st = c.prepare("SELECT fields, attempt, box_run, node, fetched FROM start_attempts WHERE repo = ?1 AND run = ?2 AND job = ?3 ORDER BY seq DESC").ok()?;
    let rows: Vec<PlaceRow> = st
        .query_map(params![repo, run as i64, job], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .ok()?
        .filter_map(|r| r.ok())
        .collect();
    let exact: Vec<&PlaceRow> = rows.iter().filter(|(_, a, _, _, _)| *a == Some(attempt)).collect();
    // Rows written before per-attempt records carry NULL attempt: they belong to their (run, job)
    // whatever attempt number the note gives, reruns included.
    let chosen: Vec<&PlaceRow> = if !exact.is_empty() {
        exact
    } else {
        rows.iter().filter(|(_, a, _, _, _)| a.is_none()).collect()
    };
    if chosen.is_empty() {
        // With no start-attempt record at all, an older note's learned node is all there is.
        if rows.is_empty() {
            return note_node.filter(|s| !s.is_empty()).map(str::to_string);
        }
        return None;
    }
    // The last start attempt that really was a box decides: a refusal (box_run NULL) is skipped,
    // but an earlier box's node is not borrowed when the last real box's node is unknown.
    let last_box = chosen.iter().find(|(_, _, box_run, _, _)| box_run.as_deref().is_some_and(|s| !s.is_empty()))?;
    let from_fields = last_box.0.as_deref().and_then(|fields| {
        let Value::Object(m) = serde_json::from_str::<Value>(fields).ok()? else { return None };
        m.get("node").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
    });
    if from_fields.is_some() {
        return from_fields;
    }
    // A box that fetched its payload ran on the attempt's node; an unfetched box's spawn answer
    // stays unshown.
    if last_box.4 != 0 { last_box.3.clone().filter(|s| !s.is_empty()) } else { None }
}

/// Where a job attempt ran and the link to its GitHub run, if any. `note_node` is only a fallback
/// for records with no start attempts; a spawn answer's first choice is never presented as a fact.
fn job_place(c: &Connection, repo: &str, github: Option<&GithubRunLink>, run: u64, job: &str, attempt: i64, note_node: Option<&str>) -> (Option<String>, Option<String>) {
    if let Some((gid, state)) = github_job(c, repo, run, job, attempt) {
        if state == "home" {
            // It went home from GitHub, so no GitHub run is its place; a box of ours ran it.
        } else if matches!(state.as_str(), "done" | "stopped") || (state == "pushed" && gid.is_some()) {
            return (Some("github".into()), gid.and_then(|g| github.as_ref().map(|gh| gh.url(g))));
        } else {
            // Another GitHub state is not evidence the job ran on a box of ours: never fall
            // through to a local box's node.
            return (None, None);
        }
    }
    if table_exists(c, "remote_jobs")
        && let Ok(Some(who)) = c
            .query_row(
                "SELECT claimed_by FROM remote_jobs WHERE repo = ?1 AND run = ?2 AND job = ?3 ORDER BY id DESC LIMIT 1",
                params![repo, run as i64, job],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
    {
        return (who.filter(|s| !s.is_empty()), None);
    }
    (box_place(c, repo, run, job, attempt, note_node), None)
}

struct NoteJob {
    root: PathBuf,
    repo_name: String,
    repo: PathBuf,
    note: CiNote,
    version_at: i64,
}

struct InterruptedJob {
    root: PathBuf,
    repo_name: String,
    sha: String,
    run: u64,
    version_at: i64,
}

enum Msg {
    Note(Box<NoteJob>),
    Interrupted(InterruptedJob),
    #[cfg(test)]
    Flush(SyncSender<()>),
}

static SENDER: std::sync::Mutex<Option<SyncSender<Msg>>> = std::sync::Mutex::new(None);

/// What the writer is handling now, so a bounded test flush can say what was still running.
#[cfg(test)]
static WRITER_BUSY: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn writer_busy() -> Option<String> {
    WRITER_BUSY.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn sender() -> Option<SyncSender<Msg>> {
    let mut g = SENDER.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        let (tx, rx) = sync_channel::<Msg>(QUEUE_CAP);
        let spawned = std::thread::Builder::new()
            .name("ci-evidence".into())
            .spawn(move || {
                while let Ok(msg) = rx.recv() {
                    #[cfg(test)]
                    {
                        let what = match &msg {
                            Msg::Note(j) => format!("writing the CI evidence note {}@{} in {}", j.repo_name, short(&j.note.sha), j.root.display()),
                            Msg::Interrupted(j) => format!("marking run {}@{} interrupted in {}", j.repo_name, short(&j.sha), j.root.display()),
                            Msg::Flush(_) => "answering a test flush".to_string(),
                        };
                        *WRITER_BUSY.lock().unwrap_or_else(|e| e.into_inner()) = Some(what);
                    }
                    match msg {
                        Msg::Note(j) => {
                            let what = format!("{}@{}", j.repo_name, short(&j.note.sha));
                            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| write_note_job(*j)));
                            match r {
                                Ok(Ok(())) => warn_working(),
                                Ok(Err(e)) => warn_once(format!("mf ci: {what}: recording run in mf.db: {e:#}")),
                                Err(_) => warn_once(format!("mf ci: {what}: recording run in mf.db panicked; the writer goes on")),
                            }
                        }
                        Msg::Interrupted(j) => {
                            let what = format!("{}@{}", j.repo_name, short(&j.sha));
                            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| write_interrupted_job(j)));
                            match r {
                                Ok(Ok(())) => warn_working(),
                                Ok(Err(e)) => warn_once(format!("mf ci: {what}: marking run interrupted in mf.db: {e:#}")),
                                Err(_) => warn_once(format!("mf ci: {what}: marking run interrupted panicked; the writer goes on")),
                            }
                        }
                        #[cfg(test)]
                        Msg::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                    #[cfg(test)]
                    {
                        *WRITER_BUSY.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    }
                }
            });
        match spawned {
            Ok(_) => *g = Some(tx),
            Err(e) => {
                warn_once(format!("mf ci: starting the CI evidence writer: {e}"));
                return None;
            }
        }
    }
    g.clone()
}

/// Hands a note to the evidence writer without waiting. Called under the forge's note lock; the
/// writer opens mf.db after the lock is released.
pub fn note_written(root: &Path, repo_name: &str, repo: &Path, note: &CiNote) {
    let Some(tx) = sender() else {
        warn_once(format!("mf ci: {repo_name}@{}: CI evidence writer unavailable; runs are holes for resync", short(&note.sha)));
        return;
    };
    let msg = Msg::Note(Box::new(NoteJob { root: root.to_path_buf(), repo_name: repo_name.to_string(), repo: repo.to_path_buf(), note: note.clone(), version_at: Utc::now().timestamp_millis() }));
    match tx.try_send(msg) {
        Ok(()) => {}
        Err(std::sync::mpsc::TrySendError::Full(_)) => warn_once(format!("mf ci: {repo_name}@{}: CI evidence queue full; runs are holes for resync", short(&note.sha))),
        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => warn_once(format!("mf ci: {repo_name}@{}: CI evidence writer is gone; runs are holes for resync", short(&note.sha))),
    }
}

/// Marks a run the restarted server put back in the spool as interrupted (status error, cause
/// interrupted, end time NULL), ordered after any queued note writes.
pub fn mark_interrupted(root: &Path, repo_name: &str, sha: &str, run: u64) {
    let Some(tx) = sender() else {
        warn_once(format!("mf ci: {repo_name}@{}: CI evidence writer unavailable; interrupted marks are holes for resync", short(sha)));
        return;
    };
    let msg = Msg::Interrupted(InterruptedJob { root: root.to_path_buf(), repo_name: repo_name.to_string(), sha: sha.to_string(), run, version_at: Utc::now().timestamp_millis() });
    match tx.try_send(msg) {
        Ok(()) => {}
        Err(std::sync::mpsc::TrySendError::Full(_)) => warn_once(format!("mf ci: {repo_name}@{}: CI evidence queue full; interrupted marks are holes for resync", short(sha))),
        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => warn_once(format!("mf ci: {repo_name}@{}: CI evidence writer is gone; interrupted marks are holes for resync", short(sha))),
    }
}

/// Waits until every note handed over so far has been written (for tests).
#[cfg(test)]
pub fn flush() {
    let tx = {
        let g = SENDER.lock().unwrap_or_else(|e| e.into_inner());
        g.clone()
    };
    if let Some(tx) = tx {
        let (ack, rx) = sync_channel(0);
        if tx.send(Msg::Flush(ack)).is_ok() {
            let _ = rx.recv();
        }
    }
}

/// As [`flush`], but bounded: gives up after `limit`, saying what the writer was still doing.
#[cfg(test)]
pub fn flush_within(limit: Duration) -> std::result::Result<(), String> {
    let deadline = Instant::now() + limit;
    let tx = {
        let g = SENDER.lock().unwrap_or_else(|e| e.into_inner());
        g.clone()
    };
    let Some(tx) = tx else {
        return Ok(());
    };
    let (ack, rx) = sync_channel(0);
    let mut flush = Some(Msg::Flush(ack));
    loop {
        match tx.try_send(flush.take().expect("a flush message")) {
            Ok(()) => break,
            Err(std::sync::mpsc::TrySendError::Full(msg)) => {
                flush = Some(msg);
                if Instant::now() >= deadline {
                    let what = writer_busy().unwrap_or_else(|| "working on an earlier message".to_string());
                    return Err(format!("its queue was full after {}s; it was {what}", limit.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return Ok(()),
        }
    }
    let left = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(left) {
        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Ok(()),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            let what = writer_busy().unwrap_or_else(|| "working on an earlier message".to_string());
            Err(format!("it did not answer a flush within {}s; it was {what}", limit.as_secs()))
        }
    }
}

fn write_note_job(j: NoteJob) -> Result<()> {
    let c = crate::store::open(&j.root)?;
    let queued: Option<String> = c.query_row("SELECT MIN(added) FROM spool WHERE repo = ?1 AND sha = ?2", params![j.repo_name, j.note.sha], |r| r.get(0))?;
    let github = GithubRunLink::load(&j.repo);
    let prepared = prepare_note(&c, &j.root, &j.repo_name, &j.note, queued.filter(|s| nonempty(s).is_some()), true, github.as_ref())?;
    crate::store::in_transaction(&c, || {
        apply_prepared(&c, &prepared, j.version_at, "live")?;
        Ok(())
    })
}

fn write_interrupted_job(j: InterruptedJob) -> Result<()> {
    let c = crate::store::open(&j.root)?;
    crate::store::in_transaction(&c, || {
        mark_run_interrupted_in(&c, &j.repo_name, &j.sha, j.run, j.version_at)?;
        Ok(())
    })
}

/// Ends a still-unfinished run row (and its unfinished job attempts) as interrupted, with NULL
/// ended_at because nobody knows when it stopped.
fn mark_run_interrupted_in(c: &Connection, repo: &str, sha: &str, run: u64, version_at: i64) -> Result<()> {
    let row: Option<(i64, i64)> = c
        .query_row(
            "SELECT id, version_at FROM ci_runs WHERE repo = ?1 AND commit_sha = ?2 AND run = ?3 AND source = 'mf' AND status IN ('queued', 'running', 'pending') ORDER BY id DESC LIMIT 1",
            params![repo, sha, run as i64],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((id, old_version)) = row else { return Ok(()) };
    if old_version > version_at {
        return Ok(());
    }
    mark_row_interrupted(c, id, version_at.max(old_version + 1))
}

fn mark_row_interrupted(c: &Connection, id: i64, version_at: i64) -> Result<()> {
    c.execute(
        "UPDATE ci_runs SET status = 'error', cause = 'interrupted', cause_kind = 'interrupted', cause_resource = NULL, ended_at = NULL, version_at = ?2 WHERE id = ?1",
        params![id, version_at],
    )?;
    c.execute(
        "UPDATE ci_job_attempts SET status = 'error', cause = 'interrupted', ended_at = NULL WHERE run_id = ?1 AND status IN ('queued', 'running', 'pending')",
        [id],
    )?;
    Ok(())
}

/// Interrupts an unfinished row only if it is still unfinished at the version seen when the
/// decision was made: a live note end written meanwhile must not be overwritten. Job attempts are
/// touched only for the row this update matched, and only while they are unfinished.
pub(crate) fn mark_row_interrupted_if_version(c: &Connection, id: i64, seen_version: i64) -> Result<bool> {
    let changed = c.execute(
        "UPDATE ci_runs SET status = 'error', cause = 'interrupted', cause_kind = 'interrupted', cause_resource = NULL,
            ended_at = NULL, version_at = version_at + 1
         WHERE id = ?1 AND status IN ('queued', 'running', 'pending') AND version_at = ?2",
        params![id, seen_version],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    c.execute(
        "UPDATE ci_job_attempts SET status = 'error', cause = 'interrupted', ended_at = NULL WHERE run_id = ?1 AND status IN ('queued', 'running', 'pending')",
        [id],
    )?;
    Ok(true)
}

struct PreparedJob {
    repo: String,
    run: i64,
    from_run: Option<i64>,
    job: String,
    attempt: i64,
    status: String,
    summary: Option<String>,
    exit_code: Option<i64>,
    cause: Option<String>,
    queued_at: Option<String>,
    started_at: Option<String>,
    ended_at: Option<String>,
    waited_s: Option<i64>,
    ran_s: Option<i64>,
    duration_s: Option<i64>,
    place: Option<String>,
    link: Option<String>,
}

struct PreparedFile {
    job: Option<String>,
    attempt: Option<i64>,
    kind: String,
    name: String,
    rel: String,
    size: i64,
    mtime: i64,
}

pub(crate) struct PreparedRun {
    repo: String,
    source_id: String,
    run: i64,
    commit_sha: String,
    git_ref: Option<String>,
    branch: Option<String>,
    workflows: Option<String>,
    trigger: Option<String>,
    status: String,
    summary: Option<String>,
    log: Option<String>,
    warnings: Option<String>,
    cause: Option<String>,
    cause_kind: Option<String>,
    cause_resource: Option<String>,
    queued_at: Option<String>,
    started_at: Option<String>,
    ended_at: Option<String>,
    waited_s: Option<i64>,
    ran_s: Option<i64>,
    duration_s: Option<i64>,
    jobs: Vec<PreparedJob>,
    files: Vec<PreparedFile>,
}

fn cause_of(note: &CiNote) -> Option<(String, Option<String>, Option<String>)> {
    if let Some(c) = &note.cause {
        return Some((c.cause.clone(), c.kind.clone(), c.resource.clone()));
    }
    if unfinished(&note.status) || note.status == "pass" {
        return None;
    }
    // Older notes have no `cause`: fill a known one (interrupted, say), but never invent
    // "unknown" where the note didn't say.
    crate::ci_causes::decide(note, false).filter(|c| c.cause != crate::ci_causes::UNKNOWN).map(|c| (c.cause, c.kind, c.resource))
}

fn prepare_note(c: &Connection, root: &Path, repo_name: &str, note: &CiNote, queued: Option<String>, files: bool, github: Option<&GithubRunLink>) -> Result<PreparedRun> {
    let started = nonempty(&note.started);
    let ended_at = end_after(started, note.duration_s);
    let workflows = workflows_json(note);
    let warnings = warnings_json(note);
    let log = nonempty(&note.log).map(str::to_string);
    let cause = cause_of(note);
    let run_cause = cause.as_ref().map(|c| c.0.clone());
    let cause_kind = cause.as_ref().and_then(|c| c.1.clone());
    let cause_resource = cause.as_ref().and_then(|c| c.2.clone());
    let mut jobs = Vec::with_capacity(note.jobs.len());
    for j in &note.jobs {
        let actual_run = j.run.unwrap_or(note.run);
        let from_run = (actual_run != note.run).then_some(actual_run as i64);
        let attempt = j.attempt.unwrap_or(1).max(1) as i64;
        let note_node = j.node.as_deref().filter(|s| !s.is_empty());
        let (place, link) = job_place(c, repo_name, github, actual_run, &j.job, attempt, note_node);
        let queued_at = j.started.as_deref().filter(|s| !s.is_empty()).map(str::to_string);
        let job_started = j.box_started.as_deref().filter(|s| !s.is_empty()).map(str::to_string);
        let job_ended = if ended(&j.status) { end_after(j.started.as_deref(), j.duration_s).or_else(|| end_after(job_started.as_deref(), j.ran_s)) } else { None };
        jobs.push(PreparedJob {
            repo: repo_name.to_string(),
            run: note.run as i64,
            from_run,
            job: j.job.clone(),
            attempt,
            status: j.status.clone(),
            summary: j.summary.clone(),
            exit_code: parse_exit(j.summary.as_deref()),
            cause: j.cause.clone(),
            queued_at,
            started_at: job_started,
            ended_at: job_ended,
            waited_s: j.waited_s.map(|v| v as i64),
            ran_s: j.ran_s.map(|v| v as i64),
            duration_s: j.duration_s.map(|v| v as i64),
            place,
            link,
        });
    }
    let kept = if files { kept_files(root, repo_name, note) } else { vec![] };
    Ok(PreparedRun {
        repo: repo_name.to_string(),
        source_id: source_id(note),
        run: note.run as i64,
        commit_sha: note.sha.clone(),
        git_ref: Some(note.git_ref.clone()).filter(|s| !s.is_empty()),
        branch: Some(branch_of(&note.git_ref).to_string()).filter(|s| !s.is_empty()),
        workflows,
        trigger: trigger_of(note).map(str::to_string),
        status: note.status.clone(),
        summary: note.summary.clone(),
        log,
        warnings,
        cause: run_cause,
        cause_kind,
        cause_resource,
        queued_at: queued.filter(|s| nonempty(s).is_some()),
        started_at: started.map(str::to_string),
        ended_at,
        waited_s: note.waited_s.map(|v| v as i64),
        ran_s: note.ran_s.map(|v| v as i64),
        duration_s: note.duration_s.map(|v| v as i64),
        jobs,
        files: kept,
    })
}

#[cfg(test)]
pub(crate) fn prepare_note_for_test(c: &Connection, root: &Path, repo_name: &str, repo_path: &Path, note: &CiNote, queued: Option<String>, files: bool) -> Result<PreparedRun> {
    let github = GithubRunLink::load(repo_path);
    prepare_note(c, root, repo_name, note, queued, files, github.as_ref())
}

#[cfg(test)]
pub(crate) fn apply_prepared_for_test(c: &Connection, p: &PreparedRun, version_at: i64, origin: &str) -> Result<Option<i64>> {
    apply_prepared(c, p, version_at, origin)
}

fn within(mtime: DateTime<Utc>, start: DateTime<Utc>, end: DateTime<Utc>) -> bool {
    mtime >= start - chrono::Duration::seconds(1) && mtime <= end + chrono::Duration::seconds(FILE_END_GRACE_S)
}

fn logs_rel(repo_name: &str, logs_repo: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(logs_repo).ok()?;
    Some(format!("{repo_name}/{}", rel.to_string_lossy()))
}

#[allow(clippy::too_many_arguments)]
fn file_entry(repo_name: &str, logs_repo: &Path, path: &Path, kind: &str, name: &str, job: Option<&str>, attempt: Option<i64>, start: DateTime<Utc>, end: DateTime<Utc>) -> Option<PreparedFile> {
    let (size, mtime) = file_stats(path)?;
    let at = DateTime::<Utc>::from_timestamp(mtime, 0)?;
    if !within(at, start, end) {
        return None;
    }
    let rel = logs_rel(repo_name, logs_repo, path)?;
    Some(PreparedFile { job: job.map(str::to_string), attempt, kind: kind.to_string(), name: name.to_string(), rel, size, mtime })
}

fn kept_files(root: &Path, repo_name: &str, note: &CiNote) -> Vec<PreparedFile> {
    let logs_repo = root.join("logs").join(repo_name);
    let run_start = parse_ts(nonempty(&note.started));
    let run_end = end_dt(nonempty(&note.started), note.duration_s);
    let run_window = run_start.zip(run_end);
    let mut out = vec![];
    if ended(&note.status)
        && let Some((s, e)) = run_window
    {
        let run_log = crate::ci::log_file(&logs_repo, note.run, None);
        if let Some(f) = file_entry(repo_name, &logs_repo, &run_log, "log", &format!("{}.log", note.run), None, None, s, e) {
            out.push(f);
        }
    }
    for j in &note.jobs {
        if !ended(&j.status) || j.run.is_some_and(|r| r != note.run) {
            continue;
        }
        let attempt = Some(j.attempt.unwrap_or(1).max(1) as i64);
        let job_start = parse_ts(j.started.as_deref()).or_else(|| parse_ts(j.box_started.as_deref()));
        let job_end = end_dt(j.started.as_deref(), j.duration_s).or_else(|| end_dt(j.box_started.as_deref(), j.ran_s)).or_else(|| if ended(&note.status) { run_end } else { None });
        let window = match (job_start, job_end) {
            (Some(s), Some(e)) => Some((s, e)),
            _ => if ended(&note.status) { run_window } else { None },
        };
        let Some((s, e)) = window else { continue };
        let log = crate::ci::log_file(&logs_repo, note.run, Some(&j.job));
        if let Some(name) = log.file_name().and_then(|n| n.to_str())
            && let Some(f) = file_entry(repo_name, &logs_repo, &log, "log", name, Some(&j.job), attempt, s, e)
        {
            out.push(f);
        }
        let out_dir = crate::ci::out_dir(&log);
        for (name, path) in walk_files(&out_dir) {
            let kind = if is_report(&name) { "report" } else { "artifact" };
            if let Some(f) = file_entry(repo_name, &logs_repo, &path, kind, &name, Some(&j.job), attempt, s, e) {
                out.push(f);
            }
        }
    }
    out
}

fn is_report(name: &str) -> bool {
    name == "summary.md" || name == "annotations.jsonl" || name.ends_with(".xml") || name.ends_with(".jsonl") || name.ends_with(".json")
}

fn walk_files(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file()
                && let Ok(rel) = p.strip_prefix(dir)
            {
                out.push((rel.to_string_lossy().to_string(), p));
            }
        }
    }
    out.sort();
    out
}

fn file_stats(path: &Path) -> Option<(i64, i64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
    Some((meta.len() as i64, mtime))
}

/// Inserts or updates one prepared note version. Caller holds a short write transaction; no
/// filesystem access or settings reads happen here.
fn apply_prepared(c: &Connection, p: &PreparedRun, version_at: i64, origin: &str) -> Result<Option<i64>> {
    let existing: Option<(i64, String, String, i64, Option<String>)> = c
        .query_row(
            "SELECT id, status, origin, version_at, cause FROM ci_runs WHERE repo = ?1 AND source = 'mf' AND source_id = ?2",
            params![p.repo, p.source_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let mut new_origin = origin;
    if let Some((_, old_status, old_origin, old_version, old_cause)) = &existing {
        let old_ended = ended(old_status);
        let incoming_ended = ended(&p.status);
        let guessed = old_status == "error" && old_cause.as_deref() == Some(crate::ci_causes::INTERRUPTED);
        let backfill_over_live = old_origin == "live" && origin == "backfill";
        let live_over_backfill = old_origin == "backfill" && origin == "live";
        let apply = if old_ended && !incoming_ended {
            // A guessed "interrupted" row is never replaced by an unfinished version either, but
            // an end below repairs it.
            false
        } else if !old_ended && incoming_ended {
            // An end beats an unfinished version of the same run whatever the timestamps say.
            true
        } else if old_ended {
            // Both ended: a guessed interruption may be corrected, live evidence wins over history,
            // and otherwise the newer version wins.
            guessed || live_over_backfill || (!backfill_over_live && version_at >= *old_version)
        } else {
            // Both unfinished: a live row is not replaced by older history, and otherwise newer wins.
            if backfill_over_live { version_at >= *old_version } else { live_over_backfill || version_at >= *old_version }
        };
        if !apply {
            return Ok(None);
        }
        if backfill_over_live {
            new_origin = "live";
        }
    }
    let id = match &existing {
        Some((id, _, _, _, _)) => {
            c.execute(
                "UPDATE ci_runs SET origin = ?2, run = ?3, commit_sha = ?4, git_ref = ?5, branch = ?6, workflows = ?7, trigger = ?8, status = ?9,
                    summary = ?10, log = ?11, warnings = ?12, cause = ?13, cause_kind = ?14, cause_resource = ?15,
                    queued_at = COALESCE(?16, queued_at), started_at = ?17, ended_at = COALESCE(?18, ended_at),
                    waited_s = ?19, ran_s = ?20, duration_s = ?21, version_at = ?22
                 WHERE id = ?1",
                params![
                    id,
                    new_origin,
                    p.run,
                    p.commit_sha,
                    p.git_ref,
                    p.branch,
                    p.workflows,
                    p.trigger,
                    p.status,
                    p.summary,
                    p.log,
                    p.warnings,
                    p.cause,
                    p.cause_kind,
                    p.cause_resource,
                    p.queued_at,
                    p.started_at,
                    p.ended_at,
                    p.waited_s,
                    p.ran_s,
                    p.duration_s,
                    version_at
                ],
            )?;
            *id
        }
        None => {
            c.execute(
                "INSERT INTO ci_runs (repo, source, source_id, run, commit_sha, git_ref, branch, workflows, trigger, status,
                    summary, log, warnings, cause, cause_kind, cause_resource, queued_at, started_at, ended_at,
                    waited_s, ran_s, duration_s, link, imported_at, version_at, origin)
                 VALUES (?1, 'mf', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, NULL, ?22, ?23, ?24)",
                params![
                    p.repo,
                    p.source_id,
                    p.run,
                    p.commit_sha,
                    p.git_ref,
                    p.branch,
                    p.workflows,
                    p.trigger,
                    p.status,
                    p.summary,
                    p.log,
                    p.warnings,
                    p.cause,
                    p.cause_kind,
                    p.cause_resource,
                    p.queued_at,
                    p.started_at,
                    p.ended_at,
                    p.waited_s,
                    p.ran_s,
                    p.duration_s,
                    fmt_ts(Utc::now()),
                    version_at,
                    new_origin
                ],
            )?;
            c.last_insert_rowid()
        }
    };

    // A newer run of the same commit replaces its note: any earlier unfinished run of it is over.
    // History must not interrupt a live row written in the same second as the history commit or
    // later: its synthetic end-of-second version is not newer than that live row.
    let stale: Vec<i64> = {
        let mut st = c.prepare(
            "SELECT id FROM ci_runs
             WHERE repo = ?1 AND commit_sha = ?2 AND source = 'mf' AND id != ?3
               AND status IN ('queued', 'running', 'pending') AND version_at <= ?4
               AND (?5 = 'live' OR origin != 'live' OR version_at / 1000 < ?4 / 1000)
             ORDER BY id",
        )?;
        st.query_map(params![p.repo, p.commit_sha, id, version_at, origin], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    for old in stale {
        mark_row_interrupted(c, old, version_at)?;
    }

    // Jobs are upserted, never deleted: earlier attempts survive later versions of the note. A job
    // kept from an earlier run is listed in this run with from_run set; the earlier run's own row
    // is left untouched.
    for j in &p.jobs {
        c.execute(
            "INSERT INTO ci_job_attempts (run_id, repo, run, from_run, job, attempt, status, summary, exit_code, cause, queued_at, started_at, ended_at, waited_s, ran_s, duration_s, place, link)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
             ON CONFLICT(run_id, job, attempt) DO UPDATE SET repo = excluded.repo, run = excluded.run, from_run = excluded.from_run,
                status = excluded.status, summary = excluded.summary, exit_code = excluded.exit_code, cause = excluded.cause,
                queued_at = excluded.queued_at, started_at = excluded.started_at, ended_at = excluded.ended_at,
                waited_s = excluded.waited_s, ran_s = excluded.ran_s, duration_s = excluded.duration_s,
                place = excluded.place, link = excluded.link",
            params![
                id,
                j.repo,
                j.run,
                j.from_run,
                j.job,
                j.attempt,
                j.status,
                j.summary,
                j.exit_code,
                j.cause,
                j.queued_at,
                j.started_at,
                j.ended_at,
                j.waited_s,
                j.ran_s,
                j.duration_s,
                j.place,
                j.link
            ],
        )?;
    }

    for f in &p.files {
        c.execute(
            "INSERT INTO ci_files (run_id, job, attempt, kind, name, rel, size, mtime, sha256)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)
             ON CONFLICT(run_id, rel) DO UPDATE SET job = excluded.job, attempt = excluded.attempt,
                kind = excluded.kind, name = excluded.name, size = excluded.size, mtime = excluded.mtime, sha256 = NULL",
            params![id, f.job, f.attempt, f.kind, f.name, f.rel, f.size, f.mtime],
        )?;
    }
    Ok(Some(id))
}

/// Fills runs from the CI notes' git history in resumable transactions. Returns how many note
/// versions were applied.
pub fn backfill(forge: &Forge, repo: &str, bare: &Path) -> Result<usize> {
    let c = crate::store::open(&forge.root.dir)?;
    let progress = c.query_row("SELECT value FROM meta WHERE key = ?1", [progress_key(repo)], |r| r.get::<_, String>(0)).optional()?;
    let mut from = progress.filter(|p| !p.trim().is_empty());
    if let Some(p) = from.clone()
        && !commit_exists(bare, &p)?
    {
        c.execute("DELETE FROM meta WHERE key = ?1", [progress_key(repo)])?;
        from = None;
        eprintln!("mf ci: {repo}: saved CI history commit {p} is missing; starting again");
    }
    // Any other error keeps the saved progress: the batches before it committed together with
    // their progress, so the next pass resumes from there instead of redoing the whole history.
    let n = scan_history(&c, &forge.root.dir, repo, bare, from.as_deref())?;
    mark_stale_interrupted(&c, &forge.root.dir, repo, bare)?;
    Ok(n)
}

fn commit_exists(bare: &Path, commit: &str) -> Result<bool> {
    let out = Command::new("git").arg("-C").arg(bare).args(["cat-file", "-e", &format!("{commit}^{{commit}}")]).output()?;
    Ok(out.status.success())
}

/// The cheap resync: looks at unfinished rows, and ends one only when the commit's latest note
/// no longer names that run unfinished (or names it requeued after the row was running), or when
/// a live worker is gone. An unreadable note or worker list leaves every row as it is.
fn mark_stale_interrupted(c: &Connection, root: &Path, repo: &str, bare: &Path) -> Result<()> {
    let rows: Vec<(i64, i64, String, i64, Option<String>)> = {
        let mut st = c.prepare("SELECT id, version_at, commit_sha, run, started_at FROM ci_runs WHERE repo = ?1 AND source = 'mf' AND status IN ('queued', 'running', 'pending') ORDER BY id")?;
        st.query_map(params![repo], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<rusqlite::Result<_>>()?
    };
    if rows.is_empty() {
        return Ok(());
    }
    let alive = match crate::ci_workers::alive_workers(c) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("mf ci: {repo}: resync: reading live workers: {e:#}; leaving unfinished runs as they are");
            return Ok(());
        }
    };
    let since = server_started();
    let github = GithubRunLink::load(bare);
    enum Action {
        Interrupt(i64, i64),
        Apply(Box<PreparedRun>, i64, String),
    }
    let mut actions = vec![];
    for (id, seen_version, sha, run, started_at) in rows {
        let body = match crate::git::note_show(bare, crate::base::CI_NOTES, &sha) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("mf ci: {repo}@{}: resync: reading latest note: {e:#}; leaving run {run} as it is", short(&sha));
                continue;
            }
        };
        let Some(body) = body else {
            // A missing note is not proof the run ended (it may be unreadable); leave it.
            continue;
        };
        let note = match serde_json::from_str::<CiNote>(&body) {
            Ok(n) => n,
            Err(e) => {
                eprintln!("mf ci: {repo}@{}: resync: unreadable CI note: {e}; leaving run {run} as it is", short(&sha));
                continue;
            }
        };
        let same_run = note.run as i64 == run && same_started(Some(&note.started), started_at.as_deref());
        if same_run && unfinished(&note.status) {
            let before = parse_ts(Some(&note.started)).is_none_or(|t| t < since);
            if crate::ci_workers::owner_gone(note.worker.as_deref(), before, &alive) {
                actions.push(Action::Interrupt(id, seen_version));
            }
            continue;
        }
        if same_run {
            let version = Utc::now().timestamp_millis();
            let origin: String = c.query_row("SELECT origin FROM ci_runs WHERE id = ?1", [id], |r| r.get(0)).unwrap_or_else(|_| "backfill".into());
            match prepare_note(c, root, repo, &note, None, true, github.as_ref()) {
                Ok(p) => actions.push(Action::Apply(Box::new(p), version, if origin == "live" { "live".into() } else { "backfill".into() })),
                Err(e) => eprintln!("mf ci: {repo}@{}: resync: preparing run {run}: {e:#}", short(&sha)),
            }
        } else {
            actions.push(Action::Interrupt(id, seen_version));
        }
    }
    if actions.is_empty() {
        return Ok(());
    }
    crate::store::in_transaction(c, || {
        for action in actions {
            match action {
                Action::Interrupt(id, seen_version) => {
                    mark_row_interrupted_if_version(c, id, seen_version)?;
                }
                Action::Apply(p, version, origin) => {
                    apply_prepared(c, &p, version, &origin)?;
                }
            }
        }
        Ok(())
    })
}

/// Catches up from refs/notes/ci's history (usually nothing) and then runs the cheap stale-run
/// resync. The history scan must be through the tip before resync may end anything.
pub fn resync(forge: &Forge, repo: &str, bare: &Path) -> Result<usize> {
    backfill(forge, repo, bare)
}

fn scan_history(c: &Connection, root: &Path, repo: &str, bare: &Path, from: Option<&str>) -> Result<usize> {
    let git = |args: &[&str]| Command::new("git").arg("-C").arg(bare).args(args).output();
    let have = git(&["rev-parse", "--verify", "--quiet", crate::base::CI_NOTES])?;
    if !have.status.success() {
        return Ok(0);
    }
    let tip = String::from_utf8_lossy(&have.stdout).trim().to_string();
    if let Some(p) = from
        && p == tip
    {
        return Ok(0);
    }
    let range = match from {
        Some(p) => format!("{p}..{}", crate::base::CI_NOTES),
        None => crate::base::CI_NOTES.to_string(),
    };
    let mut child = Command::new("git")
        .arg("-C")
        .arg(bare)
        .args(["log", "--reverse", "--topo-order", "--format=C%x1f%H%x1f%ct", "--raw", "-r", "--no-abbrev", "--diff-filter=AM", &range])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().expect("piped");
    let github = GithubRunLink::load(bare);
    let scan = (|| -> Result<usize> {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let mut batch: Vec<BackfillCommit> = Vec::new();
        let mut cur: Option<BackfillCommit> = None;
        let mut applied = 0;
        let mut batch_no = 0usize;
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            let l = line.trim_end_matches(['\r', '\n']);
            if let Some(rest) = l.strip_prefix("C\x1f") {
                if let Some(b) = cur.take() {
                    batch.push(b);
                    if batch.len() >= BATCH_COMMITS {
                        #[cfg(test)]
                        test_hooks::before_batch_tx(batch_no, c);
                        applied += flush_batch(c, root, repo, bare, &batch, batch_no, github.as_ref())?;
                        batch.clear();
                        batch_no += 1;
                    }
                }
                let mut parts = rest.split('\x1f');
                let commit = parts.next().unwrap_or("").to_string();
                let at = parts.next().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
                cur = Some(BackfillCommit { commit, at, blobs: vec![] });
            } else if l.starts_with(':')
                && let Some(b) = cur.as_mut()
                && let Some(blob) = l.split('\t').next().and_then(|m| m.split_whitespace().nth(3))
            {
                b.blobs.push(blob.to_string());
            }
        }
        if let Some(b) = cur.take() {
            batch.push(b);
        }
        if !batch.is_empty() {
            #[cfg(test)]
            test_hooks::before_batch_tx(batch_no, c);
            applied += flush_batch(c, root, repo, bare, &batch, batch_no, github.as_ref())?;
        }
        Ok(applied)
    })();
    if scan.is_err() {
        let _ = child.kill();
    }
    let status = child.wait();
    let mut err = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut err);
    }
    let applied = scan?;
    let status = status?;
    if !status.success() {
        anyhow::bail!("git log of {}: {}", crate::base::CI_NOTES, err.trim());
    }
    Ok(applied)
}

fn read_blobs(bare: &Path, blobs: &[String]) -> Result<Vec<Option<Vec<u8>>>> {
    if blobs.is_empty() {
        return Ok(vec![]);
    }
    let mut child = Command::new("git").arg("-C").arg(bare).args(["cat-file", "--batch"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let mut stdin = child.stdin.take().expect("piped");
    let input = blobs.join("\n") + "\n";
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let read = (|| -> Result<Vec<Option<Vec<u8>>>> {
        let mut out = BufReader::new(child.stdout.take().expect("piped"));
        let mut bodies = Vec::with_capacity(blobs.len());
        let mut header = String::new();
        for sha in blobs {
            header.clear();
            if out.read_line(&mut header)? == 0 {
                anyhow::bail!("git cat-file ended before answering {sha}");
            }
            let parts: Vec<&str> = header.split_whitespace().collect();
            if parts.get(1) == Some(&"missing") {
                eprintln!("mf ci: CI note history: git object {sha} is missing; skipping it");
                bodies.push(None);
                continue;
            }
            let Some(Ok(size)) = parts.get(2).map(|s| s.parse::<usize>()) else {
                anyhow::bail!("git cat-file's answer for {sha}: {}", header.trim());
            };
            let mut body = vec![0; size + 1];
            out.read_exact(&mut body)?;
            body.truncate(size);
            bodies.push(Some(body));
        }
        Ok(bodies)
    })();
    if read.is_err() {
        let _ = child.kill();
    }
    let status = child.wait();
    let written = writer.join();
    let bodies = read?;
    let status = status?;
    if let Ok(Err(e)) = written {
        return Err(e.into());
    }
    if !status.success() {
        anyhow::bail!("git cat-file --batch of CI note history failed: {status}");
    }
    Ok(bodies)
}

fn flush_batch(c: &Connection, root: &Path, repo: &str, bare: &Path, batch: &[impl BatchLike], _batch_no: usize, github: Option<&GithubRunLink>) -> Result<usize> {
    let all: Vec<(usize, String)> = batch
        .iter()
        .enumerate()
        .flat_map(|(i, b)| b.blobs().iter().map(move |blob| (i, blob.clone())))
        .collect();
    let shas: Vec<String> = all.iter().map(|(_, b)| b.clone()).collect();
    let bodies = read_blobs(bare, &shas)?;
    if bodies.len() != all.len() {
        anyhow::bail!("git cat-file returned {} blobs for {}", bodies.len(), all.len());
    }
    let notes: Vec<(usize, CiNote)> = all
        .iter()
        .zip(bodies)
        .filter_map(|((ci, sha), body)| {
            let body = body?;
            match serde_json::from_slice::<CiNote>(&body) {
                Ok(n) => Some((*ci, n)),
                Err(e) => {
                    eprintln!("mf ci: CI note history: note blob {sha} is unreadable: {e}; skipping it");
                    None
                }
            }
        })
        .collect();
    let last = batch.last().map(|b| (b.commit().to_string(), b.at())).ok_or_else(|| anyhow::anyhow!("empty note-history batch"))?;
    // Everything expensive (settings, start attempts, filesystem) is read before the transaction.
    let mut prepared = Vec::with_capacity(notes.len());
    for (ci, note) in &notes {
        let version = batch[*ci].at() * 1000 + 999;
        prepared.push((prepare_note(c, root, repo, note, None, true, github)?, version));
    }
    crate::store::in_transaction(c, || {
        let mut applied = 0;
        for (p, version) in &prepared {
            if apply_prepared(c, p, *version, "backfill")?.is_some() {
                applied += 1;
            }
        }
        c.execute("INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![progress_key(repo), last.0])?;
        Ok(applied)
    })
}

trait BatchLike {
    fn commit(&self) -> &str;
    fn at(&self) -> i64;
    fn blobs(&self) -> &[String];
}

#[derive(Debug)]
struct BackfillCommit {
    commit: String,
    at: i64,
    blobs: Vec<String>,
}
impl BatchLike for BackfillCommit {
    fn commit(&self) -> &str {
        &self.commit
    }
    fn at(&self) -> i64 {
        self.at
    }
    fn blobs(&self) -> &[String] {
        &self.blobs
    }
}

/// Starts the resumable history fill off the server's start path, for every repo, then keeps the
/// cheap stale-run resync going periodically.
pub fn spawn_backfill(forge: std::sync::Arc<Forge>) {
    let _ = SERVER_STARTED.set(Utc::now());
    std::thread::spawn(move || {
        let repos = match forge.live_repos() {
            Ok(v) => v,
            Err(e) => {
                eprintln!("mf ci: CI history backfill: listing repos: {e:?}");
                return;
            }
        };
        for name in &repos {
            let Ok(bare) = forge.repo(name) else { continue };
            if let Err(e) = backfill(&forge, name, &bare) {
                eprintln!("mf ci: {name}: filling CI run history: {e:#}");
            }
        }
        loop {
            std::thread::sleep(std::time::Duration::from_secs(RESYNC_EVERY_S));
            let names = match forge.live_repos() {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("mf ci: CI evidence resync: listing repos: {e:?}");
                    continue;
                }
            };
            for name in names {
                let Ok(bare) = forge.repo(&name) else { continue };
                // Backfill catches up notes whose live hand-over was a hole; it ends with resync.
                if let Err(e) = resync(&forge, &name, &bare) {
                    eprintln!("mf ci: {name}: resyncing CI runs: {e:#}");
                }
            }
        }
    });
}

/// One run row as the outcome reads it (all sources).
#[derive(Debug, Clone)]
pub struct HistoryRun {
    pub run: Option<u64>,
    pub commit: String,
    pub git_ref: Option<String>,
    pub workflows: Option<String>,
    pub trigger: Option<String>,
    pub status: String,
    pub summary: Option<String>,
    pub log: Option<String>,
    pub warnings: Option<String>,
    pub cause: Option<String>,
    pub cause_kind: Option<String>,
    pub cause_resource: Option<String>,
    pub queued_at: Option<String>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub waited_s: Option<u64>,
    pub ran_s: Option<u64>,
    pub duration_s: Option<u64>,
    pub source: String,
    pub link: Option<String>,
    pub imported_at: String,
    pub jobs: Vec<HistoryJob>,
}

/// One job attempt row as the outcome reads it.
#[derive(Debug, Clone)]
pub struct HistoryJob {
    pub run: u64,
    pub from_run: Option<u64>,
    pub job: String,
    pub attempt: u32,
    pub status: String,
    pub summary: Option<String>,
    pub exit_code: Option<i64>,
    pub cause: Option<String>,
    pub queued_at: Option<String>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub waited_s: Option<u64>,
    pub ran_s: Option<u64>,
    pub duration_s: Option<u64>,
    pub place: Option<String>,
    pub link: Option<String>,
}

/// Every branch ref the history table knows for this repo (including deleted branches).
pub fn history_branches(root: &Path, repo: &str) -> Result<Vec<String>> {
    let c = crate::store::open(root)?;
    let mut st = c.prepare("SELECT DISTINCT git_ref FROM ci_runs WHERE repo = ?1 AND git_ref IS NOT NULL AND head_repo IS NULL ORDER BY git_ref")?;
    let rows = st.query_map([repo], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The run history for some of a repo's branches, oldest first, with every job attempt. One
/// query per table rather than per branch or per run.
pub fn history_for_branches(root: &Path, repo: &str, refs: &[String]) -> Result<Vec<HistoryRun>> {
    if refs.is_empty() {
        return Ok(vec![]);
    }
    let c = crate::store::open(root)?;
    let marks = vec!["?"; refs.len()].join(", ");
    let mut vals: Vec<&str> = Vec::with_capacity(refs.len() + 1);
    vals.push(repo);
    vals.extend(refs.iter().map(String::as_str));
    let runs_sql = format!(
        "SELECT id, run, commit_sha, git_ref, workflows, trigger, status, summary, log, warnings,
            cause, cause_kind, cause_resource, queued_at, started_at, ended_at, waited_s, ran_s,
            duration_s, source, link, imported_at
         FROM ci_runs WHERE repo = ?1 AND head_repo IS NULL AND git_ref IN ({marks})
         ORDER BY COALESCE(started_at, '') ASC, COALESCE(run, 0) ASC, id ASC"
    );
    let mut st = c.prepare(&runs_sql)?;
    let mut ids = vec![];
    let mut runs = vec![];
    let rows = st.query_map(params_from_iter(vals.iter()), |r| {
        let u = |i: usize| -> rusqlite::Result<Option<u64>> { Ok(r.get::<_, Option<i64>>(i)?.map(|v| v.max(0) as u64)) };
        let id: i64 = r.get(0)?;
        Ok((id, HistoryRun {
            run: u(1)?,
            commit: r.get(2)?,
            git_ref: r.get(3)?,
            workflows: r.get(4)?,
            trigger: r.get(5)?,
            status: r.get(6)?,
            summary: r.get(7)?,
            log: r.get(8)?,
            warnings: r.get(9)?,
            cause: r.get(10)?,
            cause_kind: r.get(11)?,
            cause_resource: r.get(12)?,
            queued_at: r.get(13)?,
            started_at: r.get(14)?,
            ended_at: r.get(15)?,
            waited_s: u(16)?,
            ran_s: u(17)?,
            duration_s: u(18)?,
            source: r.get(19)?,
            link: r.get(20)?,
            imported_at: r.get(21)?,
            jobs: vec![],
        }))
    })?;
    for row in rows {
        let (id, run) = row?;
        ids.push(id);
        runs.push((id, run));
    }
    drop(st);
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let jobs_sql = format!(
        "SELECT run_id, run, from_run, job, attempt, status, summary, exit_code, cause, queued_at, started_at,
            ended_at, waited_s, ran_s, duration_s, place, link
         FROM ci_job_attempts
         WHERE run_id IN (SELECT id FROM ci_runs WHERE repo = ?1 AND git_ref IN ({marks}))
         ORDER BY job, attempt, id"
    );
    let mut jst = c.prepare(&jobs_sql)?;
    let by_id: std::collections::HashMap<i64, usize> = runs.iter().enumerate().map(|(i, (id, _))| (*id, i)).collect();
    let jrows = jst.query_map(params_from_iter(vals.iter()), |r| {
        let u = |i: usize| -> rusqlite::Result<Option<u64>> { Ok(r.get::<_, Option<i64>>(i)?.map(|v| v.max(0) as u64)) };
        Ok((r.get::<_, i64>(0)?, HistoryJob {
            run: u(1)?.unwrap_or(0),
            from_run: u(2)?,
            job: r.get(3)?,
            attempt: u(4)?.unwrap_or(1) as u32,
            status: r.get(5)?,
            summary: r.get(6)?,
            exit_code: r.get(7)?,
            cause: r.get(8)?,
            queued_at: r.get(9)?,
            started_at: r.get(10)?,
            ended_at: r.get(11)?,
            waited_s: u(12)?,
            ran_s: u(13)?,
            duration_s: u(14)?,
            place: r.get(15)?,
            link: r.get(16)?,
        }))
    })?;
    for j in jrows {
        let (id, job) = j?;
        if let Some(&i) = by_id.get(&id) {
            runs[i].1.jobs.push(job);
        }
    }
    Ok(runs.into_iter().map(|(_, r)| r).collect())
}


#[cfg(test)]
mod warning_tests {
    use super::*;

    #[test]
    fn evidence_warnings_are_first_then_hourly_with_count_and_one_recovery() {
        let mut g = WarningGate::default();
        let t0 = Instant::now();
        assert_eq!(g.failure(t0, "first"), Some("first".into()));
        assert_eq!(g.failure(t0 + Duration::from_secs(1), "second"), None);
        assert_eq!(g.failure(t0 + Duration::from_secs(2), "third"), None);
        assert_eq!(g.failure(t0 + Duration::from_secs(3599), "fourth"), None);
        assert_eq!(g.failure(t0 + Duration::from_secs(3600), "fifth"), Some("fifth (3 more since the last CI evidence warning)".into()));
        assert_eq!(g.failure(t0 + Duration::from_secs(3601), "sixth"), None);
        assert_eq!(g.working_again(t0 + Duration::from_secs(3601)), Some("mf ci: recording CI evidence works again (1 warnings since the last one)".into()));
        assert_eq!(g.working_again(t0 + Duration::from_secs(3601)), None, "recovery is said once");
        // The hourly limit is kept across the recovery: a failure 23 minutes later is counted,
        // and its recovery is not said (no failure line was logged for it).
        assert_eq!(g.failure(t0 + Duration::from_secs(5000), "later outage"), None);
        assert_eq!(g.working_again(t0 + Duration::from_secs(5001)), None);
        assert_eq!(g.failure(t0 + Duration::from_secs(7201), "next hour"), Some("next hour (1 more since the last CI evidence warning)".into()));
        assert_eq!(g.working_again(t0 + Duration::from_secs(7202)), Some("mf ci: recording CI evidence works again".into()));
    }

    #[test]
    fn failures_alternating_with_successes_keep_the_hourly_limit_across_recoveries() {
        let mut g = WarningGate::default();
        let t0 = Instant::now();
        assert_eq!(g.failure(t0, "first"), Some("first".into()));
        assert_eq!(g.working_again(t0 + Duration::from_secs(1)), Some("mf ci: recording CI evidence works again".into()));
        for i in 2..200u64 {
            assert_eq!(g.failure(t0 + Duration::from_secs(i), "again"), None, "failure {i} within the hour is counted, not logged");
            assert_eq!(g.working_again(t0 + Duration::from_secs(i) + Duration::from_millis(1)), None, "no recovery line for a counted failure");
        }
        assert_eq!(g.failure(t0 + Duration::from_secs(3602), "after an hour"), Some("after an hour (198 more since the last CI evidence warning)".into()));
        assert_eq!(g.working_again(t0 + Duration::from_secs(3603)), Some("mf ci: recording CI evidence works again".into()));
    }
}
