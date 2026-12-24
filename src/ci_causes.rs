//! Why each CI run that didn't pass didn't (mf-pg06.7, CI insights item 1): one cause per run,
//! decided once where the run ends and kept with its record, so the queue, the API, `mf ci` and
//! the page count alike.
//!
//! The causes: `fail` (a job of its own failed: its tests, its own timeout, its box ending of its
//! own doing), `flaky` (it failed, then a rerun of the same commit passed the jobs that failed),
//! `infra` (its box never started, died twice, timed out on start, had no room, mf's own setup, an
//! error of mf's: the kind and the resource kept), `conflict` (a queue candidate whose branch the
//! queue dropped for conflicting with main), `superseded` (a newer push, or main moved first).
//! A run whose record doesn't say which is `unknown`: counted, never guessed.
//!
//! Each job's end carries its own kind (`JobResult::cause`, mf-g2eq's structured cause), set where
//! the job is judged from what ended it (its exit, mf's types for infrastructure ends:
//! `ci_spawn::infra_kind`), never from its summary's words. A record from before that field reads
//! its summary instead (`job_kind`'s legacy path), and says `unknown` where the words don't settle
//! it (a box that "ended without a status" before mf-gdya was retried or not).
//!
//! The note is the record, but a rerun of the commit overwrites it, so the cause is also kept in
//! mf.db's `run_causes`, one row per run: an index of the notes, not an event store. `flaky` is
//! the one cause a later run settles: the rerun that passes marks the earlier failure flaky, at
//! its own end. Past runs are filled in from the CI notes' history (`backfill`), once per repo.

use crate::base::{CiNote, JobResult, MAIN, RunCause};
use crate::forge::Forge;
use anyhow::Result;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::path::Path;

pub const FAIL: &str = "fail";
pub const FLAKY: &str = "flaky";
pub const INFRA: &str = "infra";
pub const CONFLICT: &str = "conflict";
pub const SUPERSEDED: &str = "superseded";
pub const UNKNOWN: &str = "unknown";
/// Every cause, in the order the API lists them.
pub const CAUSES: [&str; 7] = [FAIL, FLAKY, INFRA, INTERRUPTED, CONFLICT, SUPERSEDED, UNKNOWN];

// A job's own ends.
pub const FAILED: &str = "failed";
pub const TIMEOUT: &str = "timeout";
pub const BOX_ENDED: &str = "box-ended";
// The infrastructure's: what `JobResult::infra` marks (mf-gdya review), no code of the branch's
// having run (`setup`, `never-started`, `start-timeout`, `no-room`) or boxes dying twice after one
// had started (`box-died`).
pub const SETUP: &str = "setup";
pub const BOX_DIED: &str = "box-died";
pub const NEVER_STARTED: &str = "never-started";
pub const START_TIMEOUT: &str = "start-timeout";
pub const NO_ROOM: &str = "no-room";
// A run the server stopped under (its jobs' kind, and a cause of its own, neither fail nor infra:
// coordinator, 2026-12-23), and an error mf has no type for (a missing LFS object, say), counted
// as the branch's failure, as the merge queue counts it.
pub const INTERRUPTED: &str = "interrupted";
pub const ERROR: &str = "error";

/// Whether a job kind is the infrastructure's, not the job's: exactly what `JobResult::infra` marks
/// (`ci_spawn::job_infra`), so the page says `infra` only where the merge queue runs it again.
pub fn is_infra(kind: &str) -> bool {
    matches!(kind, SETUP | BOX_DIED | NEVER_STARTED | START_TIMEOUT | NO_ROOM)
}

/// The kind of a job's end that is an error (mf's types say which; any other error is `error`,
/// counted as the branch's own).
pub fn error_kind(e: &anyhow::Error) -> &'static str {
    crate::ci_spawn::infra_kind(e).unwrap_or(ERROR)
}

/// How a job that didn't pass ended: its structured `cause`, else (a record from before it) what
/// its status and summary say, `unknown` where they don't settle it. None for a job that passed,
/// was skipped, or hasn't ended.
pub fn job_kind(j: &JobResult) -> Option<String> {
    if !matches!(j.status.as_str(), "fail" | "error") {
        return None;
    }
    if let Some(c) = &j.cause {
        return Some(c.clone());
    }
    if j.mf_setup == Some(true) {
        return Some(SETUP.into());
    }
    let Some(s) = j.summary.as_deref() else { return Some(UNKNOWN.into()) };
    Some(legacy_kind(&j.status, s).into())
}

/// What a job's status and summary say of its end, for a record from before its `cause` (mf-pg06.7):
/// the one reading of those words, the merge queue's too (`legacy_not_started`, mf-gdya review).
pub fn legacy_kind(status: &str, s: &str) -> &'static str {
    match status {
        "error" if s.contains("infrastructure's sake twice") => BOX_DIED,
        "error" if s.contains("no node had room") => NO_ROOM,
        "error" if s.contains("gateway spawn") || s.contains("starting the job's box") || s.contains("not started") || s.contains("(exit 97)") => NEVER_STARTED,
        "error" if s.contains("never fetched its payload") => START_TIMEOUT,
        "error" if s.starts_with("interrupted") || s.starts_with("not run: the server stopped") => INTERRUPTED,
        "error" => ERROR,
        _ if s.starts_with("timed out after") => TIMEOUT,
        // Before mf-gdya a box that died twice of the infrastructure ended so too: unsettled.
        _ if s.starts_with("its box ended without a status") || s.starts_with("its box failed") => UNKNOWN,
        _ => FAILED,
    }
}

/// The cause of a run that ended as `note` says, as far as the note alone says it: None for a run
/// that passed or hasn't ended. `conflict`: the queue dropped its candidate's branch for
/// conflicting with main. Flaky is a later run's to settle (`keep`).
pub fn decide(note: &CiNote, conflict: bool) -> Option<RunCause> {
    let cause = |cause: &str, kind: Option<String>, resource: Option<String>| Some(RunCause { cause: cause.into(), kind, resource });
    match note.status.as_str() {
        "pass" | "queued" | "running" | "pending" => None,
        "superseded" if conflict => cause(CONFLICT, None, None),
        "superseded" => cause(SUPERSEDED, None, None),
        "fail" | "error" => {
            // A job kept from an earlier run is that run's.
            let bad: Vec<(&JobResult, String)> = note.jobs.iter().filter(|j| j.run.is_none_or(|r| r == note.run)).filter_map(|j| job_kind(j).map(|k| (j, k))).collect();
            if bad.is_empty() || bad.iter().any(|(_, k)| k == UNKNOWN) {
                return cause(UNKNOWN, None, None);
            }
            // A failure of its own beside an infrastructure error is a failure (mf-gdya); a run the
            // server stopped under is interrupted, whatever else errored on infrastructure.
            match bad.iter().find(|(_, k)| !is_infra(k) && k != INTERRUPTED) {
                Some((_, k)) => cause(FAIL, Some(k.clone()), None),
                None if bad.iter().any(|(_, k)| k == INTERRUPTED) => cause(INTERRUPTED, Some(INTERRUPTED.into()), None),
                None => {
                    let (j, k) = &bad[0];
                    cause(INFRA, Some(k.clone()), j.node.clone().or_else(|| Some(j.runs_on.clone()).filter(|r| !r.is_empty())))
                }
            }
        }
        _ => cause(UNKNOWN, None, None),
    }
}

/// Which runs a run is: main's, a merge queue candidate's, or a branch's.
fn class(note: &CiNote) -> &'static str {
    match (note.git_ref == MAIN, note.pushed_by.as_deref() == Some("mf-queue")) {
        (true, _) => "main",
        (false, true) => "queue",
        (false, false) => "branch",
    }
}

fn table(c: &Connection) -> Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS run_causes (
            repo TEXT NOT NULL, run INTEGER NOT NULL, sha TEXT NOT NULL, git_ref TEXT NOT NULL, class TEXT NOT NULL,
            cause TEXT NOT NULL, kind TEXT, resource TEXT, failed_jobs TEXT NOT NULL, day TEXT NOT NULL, at INTEGER NOT NULL,
            PRIMARY KEY (repo, run));
         CREATE INDEX IF NOT EXISTS run_causes_day ON run_causes (day);",
    )?;
    Ok(())
}

/// Whether the queue dropped `note`'s branch for conflicting with main, its latest entry saying so.
fn conflicted(forge: &Forge, repo: &str, note: &CiNote) -> bool {
    if note.status != "superseded" || class(note) != "queue" {
        return false;
    }
    let q = match crate::merge_queue::load(forge) {
        Ok(q) => q,
        Err(e) => {
            eprintln!("mf ci: {repo}@{}: reading the queue for its run's cause: {e:#}", &note.sha[..12.min(note.sha.len())]);
            return false;
        }
    };
    q.iter().filter(|e| e.repo == repo && e.git_ref == note.git_ref).max_by_key(|e| e.id).is_some_and(|e| e.state == "dropped" && e.why.starts_with("conflicts with main"))
}

/// A run's end (mf-pg06.7): its cause decided, put on its note (which the caller then writes) and
/// kept in mf.db. A pass of jobs an earlier run of the same commit failed marks that run flaky.
/// Never fails the run's end: a record that can't be kept is logged.
pub fn decide_and_keep(forge: &Forge, repo: &str, note: &mut CiNote) {
    if matches!(note.status.as_str(), "queued" | "running" | "pending") {
        return;
    }
    note.cause = decide(note, conflicted(forge, repo, note));
    let kept = crate::store::open(&forge.root.dir).and_then(|c| keep(&c, repo, note, chrono::Utc::now()));
    if let Err(e) = kept {
        eprintln!("mf ci: {repo}@{}: keeping run {}'s cause: {e:#}", &note.sha[..12.min(note.sha.len())], note.run);
    }
}

/// The jobs of `note` that didn't pass in its own run, sorted.
fn failed_jobs(note: &CiNote) -> Vec<String> {
    let mut v: Vec<String> = note.jobs.iter().filter(|j| j.run.is_none_or(|r| r == note.run) && matches!(j.status.as_str(), "fail" | "error")).map(|j| j.job.clone()).collect();
    v.sort();
    v
}

/// Keeps `note`'s cause (the live one: it replaces a backfilled row), or for a pass marks flaky
/// the earlier failures of the same commit whose failed jobs it passed itself.
fn keep(c: &Connection, repo: &str, note: &CiNote, at: chrono::DateTime<chrono::Utc>) -> Result<()> {
    table(c)?;
    if note.status == "pass" {
        let passed: Vec<&str> = note.jobs.iter().filter(|j| j.status == "pass" && j.run.is_none_or(|r| r == note.run)).map(|j| j.job.as_str()).collect();
        let mut st = c.prepare("SELECT run, failed_jobs FROM run_causes WHERE repo = ?1 AND sha = ?2 AND cause = ?3 AND run < ?4")?;
        let rows: Vec<(i64, String)> = st.query_map(rusqlite::params![repo, note.sha, FAIL, note.run as i64], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        for (run, jobs) in rows {
            let jobs: Vec<String> = serde_json::from_str(&jobs).unwrap_or_default();
            if !jobs.is_empty() && jobs.iter().all(|j| passed.contains(&j.as_str())) {
                c.execute("UPDATE run_causes SET cause = ?1 WHERE repo = ?2 AND run = ?3", rusqlite::params![FLAKY, repo, run])?;
            }
        }
        return Ok(());
    }
    let Some(cause) = &note.cause else { return Ok(()) };
    c.execute(
        "INSERT OR REPLACE INTO run_causes (repo, run, sha, git_ref, class, cause, kind, resource, failed_jobs, day, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        rusqlite::params![repo, note.run as i64, note.sha, note.git_ref, class(note), cause.cause, cause.kind, cause.resource, serde_json::to_string(&failed_jobs(note))?, at.format("%Y-%m-%d").to_string(), at.timestamp()],
    )?;
    Ok(())
}

/// When a past run ended, as its note says: its start and its duration.
fn ended_at(note: &CiNote) -> Option<chrono::DateTime<chrono::Utc>> {
    let start = chrono::DateTime::parse_from_rfc3339(&note.started).ok()?.with_timezone(&chrono::Utc);
    Some(start + chrono::Duration::seconds(note.duration_s.unwrap_or(0) as i64))
}

/// Fills in the causes of `repo`'s past runs from every version of its CI notes git still has
/// (mf-pg06.7), once (mf.db's meta says so after): a run already kept is left as it is; one whose
/// record doesn't settle it is `unknown`; a failure a later version of the same commit's note
/// passed is flaky. Returns how many runs it filled in.
pub fn backfill(forge: &Forge, repo: &str, bare: &Path) -> Result<usize> {
    let c = crate::store::open(&forge.root.dir)?;
    table(&c)?;
    let key = format!("run_causes_backfilled:{repo}");
    // Claimed before the scan (rev-pg06.7: written only at the end, every concurrent or retried
    // GET started a scan of its own): one backfill per repo at a time, across threads and
    // processes. A claim older than BACKFILL_STALE_S (its server stopped mid-scan) is taken over.
    let now = chrono::Utc::now().timestamp();
    let claimed = c.execute("INSERT OR IGNORE INTO meta (key, value) VALUES (?1, ?2)", rusqlite::params![key, format!("running {now}")])? > 0
        || c.execute("UPDATE meta SET value = ?2 WHERE key = ?1 AND value LIKE 'running %' AND CAST(substr(value, 9) AS INTEGER) < ?3", rusqlite::params![key, format!("running {now}"), now - BACKFILL_STALE_S])? > 0;
    if !claimed {
        return Ok(0);
    }
    let filled = fill(&c, repo, bare);
    match &filled {
        Ok(_) => c.execute("UPDATE meta SET value = ?2 WHERE key = ?1", rusqlite::params![key, crate::base::now()])?,
        // Tried again by the next request.
        Err(_) => c.execute("DELETE FROM meta WHERE key = ?1", [&key])?,
    };
    filled
}

/// How long a backfill's claim holds before another may take it over (its server stopped mid-scan).
const BACKFILL_STALE_S: i64 = 3600;

fn fill(c: &rusqlite::Connection, repo: &str, bare: &Path) -> Result<usize> {
    let mut notes = note_versions(bare)?;
    notes.sort_by_key(|n| n.run);
    let mut n = 0;
    for note in &notes {
        if matches!(note.status.as_str(), "pass" | "queued" | "running" | "pending") {
            continue;
        }
        let Some(at) = ended_at(note) else { continue };
        let exists: bool = c.query_row("SELECT COUNT(*) FROM run_causes WHERE repo = ?1 AND run = ?2", rusqlite::params![repo, note.run as i64], |r| r.get::<_, i64>(0))? > 0;
        if exists {
            continue;
        }
        let mut cause = decide(note, false);
        if let Some(cause) = &mut cause
            && cause.cause == FAIL
        {
            let failed = failed_jobs(note);
            let later_pass = notes.iter().any(|m| m.sha == note.sha && m.run > note.run && m.status == "pass" && failed.iter().all(|f| m.jobs.iter().any(|j| &j.job == f && j.status == "pass" && j.run.is_none_or(|r| r > note.run))));
            if later_pass {
                cause.cause = FLAKY.into();
            }
        }
        let Some(cause) = cause else { continue };
        c.execute(
            "INSERT OR IGNORE INTO run_causes (repo, run, sha, git_ref, class, cause, kind, resource, failed_jobs, day, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            rusqlite::params![repo, note.run as i64, note.sha, note.git_ref, class(note), cause.cause, cause.kind, cause.resource, serde_json::to_string(&failed_jobs(note))?, at.format("%Y-%m-%d").to_string(), at.timestamp()],
        )?;
        n += 1;
    }
    Ok(n)
}

/// Every run's last note version git keeps in the CI notes' history: each blob ever under the
/// notes ref, read once, the last version of each run kept (a run's note is written as it goes).
fn note_versions(bare: &Path) -> Result<Vec<CiNote>> {
    use std::io::Write;
    let git = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(bare).args(args).output();
    let have = git(&["rev-parse", "--verify", "--quiet", crate::base::CI_NOTES])?;
    if !have.status.success() {
        return Ok(vec![]);
    }
    // Every blob ever added or changed under the notes ref, oldest first so a run's later version
    // replaces its earlier one: one `git log --raw` (rev-pg06.7: one diff-tree per notes commit
    // took minutes on 28,304 commits), then the blobs streamed through one cat-file.
    let log = git(&["log", "--reverse", "--format=", "--raw", "-r", "--no-abbrev", "--diff-filter=AM", crate::base::CI_NOTES])?;
    if !log.status.success() {
        anyhow::bail!("git log of {}: {}", crate::base::CI_NOTES, String::from_utf8_lossy(&log.stderr).trim());
    }
    let mut seen = std::collections::HashSet::new();
    let mut blobs: Vec<String> = vec![];
    for line in String::from_utf8_lossy(&log.stdout).lines() {
        // ":old new oldsha newsha status\tpath"
        if line.starts_with(':')
            && let Some(blob) = line.split('\t').next().and_then(|m| m.split_whitespace().nth(3))
            && seen.insert(blob.to_string())
        {
            blobs.push(blob.to_string());
        }
    }
    let mut child = std::process::Command::new("git").arg("-C").arg(bare).args(["cat-file", "--batch"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn()?;
    let mut stdin = child.stdin.take().expect("piped");
    let input = blobs.join("\n") + "\n";
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let mut out = std::io::BufReader::new(child.stdout.take().expect("piped"));
    let mut by_run: std::collections::BTreeMap<u64, CiNote> = Default::default();
    let mut header = String::new();
    loop {
        use std::io::{BufRead, Read};
        header.clear();
        if out.read_line(&mut header)? == 0 {
            break;
        }
        let Some(Ok(size)) = header.split_whitespace().nth(2).map(str::parse::<usize>) else { continue };
        let mut body = vec![0; size + 1];
        out.read_exact(&mut body)?;
        if let Ok(n) = serde_json::from_slice::<CiNote>(&body[..size]) {
            by_run.insert(n.run, n);
        }
    }
    let _ = writer.join();
    child.wait()?;
    Ok(by_run.into_values().collect())
}

/// The counts of runs that didn't pass, per day, repo and cause, each with its runs (mf-pg06.7;
/// the shape mf-pg06.4's metrics adopt): `[{day, repo, cause, count, runs: [{run, sha, ref, class,
/// kind, resource, url, log}]}]`, days oldest first. `since`/`until` are days (YYYY-MM-DD), both
/// inclusive.
pub fn counts(forge: &Forge, repos: &[String], since: Option<&str>, until: Option<&str>) -> Result<Value> {
    let c = crate::store::open(&forge.root.dir)?;
    table(&c)?;
    for r in repos {
        if let Ok(bare) = forge.repo(r)
            && let Err(e) = backfill(forge, r, &bare)
        {
            eprintln!("mf ci: {r}: filling in past runs' causes: {e:#}");
        }
    }
    let mut st = c.prepare("SELECT day, repo, cause, run, sha, git_ref, class, kind, resource FROM run_causes WHERE day >= ?1 AND day <= ?2 ORDER BY day, repo, run")?;
    let rows = st.query_map(rusqlite::params![since.unwrap_or("0000-00-00"), until.unwrap_or("9999-99-99")], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, String>(6)?, r.get::<_, Option<String>>(7)?, r.get::<_, Option<String>>(8)?))
    })?;
    let mut groups: std::collections::BTreeMap<(String, String, usize), Vec<Value>> = Default::default();
    for row in rows {
        let (day, repo, cause, run, sha, git_ref, class, kind, resource) = row?;
        if !repos.contains(&repo) {
            continue;
        }
        let order = CAUSES.iter().position(|c| *c == cause).unwrap_or(CAUSES.len());
        let branch = git_ref.trim_start_matches("refs/heads/").to_string();
        let url = format!("/ui/ci/{}/{}?sha={sha}", enc(&repo), enc(&branch));
        groups.entry((day, repo, order)).or_default().push(json!({ "run": run, "sha": sha, "ref": git_ref, "class": class, "cause": cause, "kind": kind, "resource": resource, "url": url, "log": format!("mf ci log {run}") }));
    }
    let out: Vec<Value> = groups
        .into_iter()
        .map(|((day, repo, _), runs)| {
            let cause = runs[0]["cause"].clone();
            json!({ "day": day, "repo": repo, "cause": cause, "count": runs.len(), "runs": runs })
        })
        .collect();
    Ok(Value::Array(out))
}

/// A path segment, percent-encoded as the page's links are.
fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

#[cfg(test)]
mod tests;
