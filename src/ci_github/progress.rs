//! mf-91te: what GitHub says of a job's run while the job is there. The GitHub box sends GitHub's
//! run and jobs to mf's feed as they change; mf keeps them only if `ci_github_status::read` takes
//! them as of the commit and branch it pushed. They never change a verdict.

use super::{Allowed, Ask, GhRun, Github, Row, Said, Tell, key};
use crate::ci_github_status::{Identity, Sent, State, View, read};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Only what `read` reads: GitHub's own answers are many times the size mf takes.
fn trim(run: &Value, jobs: &Value) -> Value {
    let pick = |v: &Value, keys: &[&str]| Value::Object(keys.iter().filter_map(|k| Some((k.to_string(), v.get(*k)?.clone()))).collect::<Map<_, _>>());
    let mut r = pick(run, &["id", "run_attempt", "head_sha", "head_branch", "event", "path", "status", "conclusion"]);
    r["repository"] = pick(&run["repository"], &["full_name"]);
    // Two are enough to say the run isn't the wrapper's one job.
    let listed = jobs["jobs"].as_array().map(Vec::as_slice).unwrap_or_default();
    let j: Vec<Value> = listed.iter().take(2).map(|j| pick(j, &["run_id", "run_attempt", "head_sha", "name", "status", "conclusion", "created_at", "started_at", "completed_at"])).collect();
    json!({ "run": r, "jobs": { "jobs": j } })
}

/// The run's jobs, as GitHub lists them.
type Jobs<'a> = &'a (dyn Fn(u64) -> Result<Value> + Send + Sync);
type Post<'a> = &'a (dyn Fn(&Value) -> Result<()> + Send + Sync);

#[derive(Default)]
struct Told {
    /// The run's status, conclusion and attempt when last asked, and when.
    run: (String, Option<String>, u64),
    asked: Option<Instant>,
    /// What mf last took.
    body: Value,
    failed: bool,
}

/// How often an unchanged run's jobs are asked for again while no runner has the job, or after a
/// failed report: GitHub's allowance of calls is shared by every job.
pub(super) const ASK_AGAIN: Duration = Duration::from_secs(60);

/// The box's GitHub, telling mf what a look at the run finds. A report that fails is tried
/// again later, and no verdict waits on it.
pub(super) struct Reporting<'a> {
    gh: &'a dyn Github,
    /// The GitHub repo, `owner/name`, its runs are asked of.
    repo: &'a str,
    every: Duration,
    jobs: Jobs<'a>,
    post: Post<'a>,
    told: Mutex<Told>,
}

impl<'a> Reporting<'a> {
    pub(super) fn new(gh: &'a dyn Github, repo: &'a str, every: Duration, jobs: Jobs<'a>, post: Post<'a>) -> Self {
        Reporting { gh, repo, every, jobs, post, told: Default::default() }
    }

    pub(super) fn tell(&self, run: &GhRun) {
        let mut t = self.told.lock().unwrap_or_else(|e| e.into_inner());
        let now = (run.status.clone(), run.conclusion.clone(), run.run_attempt);
        // A change of the run is asked about at once. Otherwise: never again once mf knows a
        // runner has the job, and only now and then while none does.
        if t.run == now {
            let has_runner = !t.failed && matches!(t.body["jobs"]["jobs"][0]["status"].as_str(), Some("in_progress" | "completed"));
            if has_runner || t.asked.is_some_and(|at| at.elapsed() < self.every) {
                return;
            }
        }
        (t.run, t.asked) = (now, Some(Instant::now()));
        // The run as the box has just read it, from the repo it asked.
        let seen = json!({
            "id": run.id, "run_attempt": run.run_attempt, "head_sha": run.head_sha, "head_branch": run.head_branch,
            "event": run.event, "path": run.path, "status": run.status, "conclusion": run.conclusion,
            "repository": { "full_name": self.repo },
        });
        let sent = (self.jobs)(run.id).and_then(|j| {
            let body = trim(&seen, &j);
            if body != t.body {
                (self.post)(&body)?;
                t.body = body;
            }
            Ok(())
        });
        match sent {
            Ok(()) => t.failed = false,
            Err(e) => {
                if !std::mem::replace(&mut t.failed, true) {
                    eprintln!("mf ci github-box: telling mf of the run: {e:#}");
                }
            }
        }
    }
}

impl Github for Reporting<'_> {
    fn push(&self, repo: &Path, commit: &str, branch: &str) -> Result<()> {
        self.gh.push(repo, commit, branch)
    }
    fn runs(&self, branch: &str, sha: &str) -> Result<Vec<GhRun>> {
        let v = self.gh.runs(branch, sha)?;
        // Only when one run is this dispatch's: of two, mf could show the wrong one.
        let mut ours = v.iter().filter(|x| super::is_ours(x, branch, sha));
        if let (Some(x), None) = (ours.next(), ours.next()) {
            self.tell(x);
        }
        Ok(v)
    }
    fn run(&self, id: u64, limit: Duration) -> Result<GhRun> {
        let x = self.gh.run(id, limit)?;
        self.tell(&x);
        Ok(x)
    }
    fn report(&self, run: &GhRun) -> Result<String> {
        self.gh.report(run)
    }
    fn artifacts(&self, id: u64, name: &str, limit: Duration) -> Result<Value> {
        self.gh.artifacts(id, name, limit)
    }
    fn artifact_zip(&self, id: u64, limit: Duration) -> Result<Box<dyn Read>> {
        self.gh.artifact_zip(id, limit)
    }
    fn delete(&self, branch: &str) -> Result<()> {
        self.gh.delete(branch)
    }
    fn branches(&self, prefix: &str) -> Result<Vec<String>> {
        self.gh.branches(prefix)
    }
}

/// The box's send to mf's feed, briefly: the job's poll waits on it.
pub(super) fn post(feed: Option<&str>, body: &Value) -> Result<()> {
    let feed = feed.context("no MF_FEED")?;
    let mut c = std::process::Command::new("curl")
        .args(["-sSf", "--max-time", "5", "--noproxy", "*", "-H", "Expect:", "--data-binary", "@-", &format!("{feed}/progress")])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .context("running curl")?;
    c.stdin.take().context("curl's stdin")?.write_all(body.to_string().as_bytes())?;
    let status = c.wait()?;
    if !status.success() {
        bail!("curl {status}");
    }
    Ok(())
}

fn table(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS github_progress (
            repo    TEXT NOT NULL,
            run     INTEGER NOT NULL,
            job     TEXT NOT NULL,
            attempt INTEGER NOT NULL,
            git_ref TEXT NOT NULL,
            gh_repo TEXT NOT NULL,
            facts   TEXT NOT NULL,
            PRIMARY KEY (repo, run, job, attempt)
         );",
    )
}

const WHERE: &str = "repo = ?1 AND run = ?2 AND job = ?3 AND attempt = ?4";

/// Where the reports of `a`'s box go, dispatched as `row`: earlier ones of the same job are gone.
pub(super) fn sink(c: &Connection, a: &Ask, s: &Allowed, row: &Row, tell: Tell, timed: bool) -> crate::ci_spawn::Progress {
    let (repo, run, job, attempt) = key(a);
    if let Err(e) = table(c).and_then(|_| c.execute(&format!("DELETE FROM github_progress WHERE {WHERE}"), params![repo, run, job, attempt])) {
        eprintln!("mf ci: {repo}: clearing its GitHub progress: {e}");
    }
    let (db_root, git_ref, gh_repo, branch) = (a.db_root.to_path_buf(), a.git_ref.to_string(), s.repo.clone(), row.branch.clone());
    Arc::new(move |body| {
        let v = accept(&db_root, (&repo, run, &job, attempt), &git_ref, &gh_repo, &branch, body).map_err(|e| format!("{repo}: run {run} job {job}: {e:#}"))?;
        // A run that has ended says nothing here: the box's result does.
        let runs = match v.state {
            State::Queued => Some(false),
            State::Running => Some(true),
            _ => None,
        };
        tell(Said::There { runs, link: v.link, timed });
        Ok(())
    })
}

fn accept(db_root: &Path, (repo, run, job, attempt): (&str, i64, &str, i64), git_ref: &str, gh_repo: &str, branch: &str, body: &[u8]) -> Result<View> {
    let body: Value = serde_json::from_slice(body).context("not JSON")?;
    let c = super::db(db_root)?;
    table(&c)?;
    let v = view_of(&c, (repo, run, job, attempt), git_ref, gh_repo, Some(&body))?.context("no row")?;
    if v.link.is_none() {
        bail!("it names no run");
    }
    let facts = trim(&body["run"], &body["jobs"]);
    let id = facts["run"]["id"].as_u64().context("no run id")? as i64;
    // Only of the dispatch these reports are of. A report never binds the job's run: that is for
    // the box's result alone.
    let ours: i64 = c.query_row(&format!("SELECT COUNT(*) FROM github_jobs WHERE {WHERE} AND branch = ?5"), params![repo, run, job, attempt, branch], |r| r.get(0))?;
    if ours != 1 {
        bail!("run {id} is not of this dispatch");
    }
    c.execute("INSERT OR REPLACE INTO github_progress (repo, run, job, attempt, git_ref, gh_repo, facts) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)", params![repo, run, job, attempt, git_ref, gh_repo, facts.to_string()])?;
    Ok(v)
}

/// The job's row read with GitHub's `facts`. None without a row.
fn view_of(c: &Connection, (repo, run, job, attempt): (&str, i64, &str, i64), git_ref: &str, gh_repo: &str, facts: Option<&Value>) -> Result<Option<View>> {
    let row = c
        .query_row(&format!("SELECT sha, branch, commit_sha, run_id, pushed_at, why FROM github_jobs WHERE {WHERE}"), params![repo, run, job, attempt], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<i64>>(3)?, r.get::<_, i64>(4)?, r.get::<_, Option<String>>(5)?))
        })
        .optional()?;
    let Some((sha, branch, commit, run_id, dispatched, why)) = row else { return Ok(None) };
    // `pushed_at` of a box's row is when mf dispatched the job, before any push.
    let dispatched = chrono::DateTime::from_timestamp(dispatched, 0).map(|t| t.to_rfc3339());
    let sent = Sent {
        identity: Identity { repo: repo.into(), run: run as u64, job: job.into(), attempt: attempt as u64, git_ref: git_ref.into(), sha },
        gh_repo,
        branch: &branch,
        commit: &commit,
        gh_run_id: run_id.map(|i| i as u64),
        dispatched_at: dispatched.as_deref(),
        home: why.as_deref(),
    };
    read(&sent, facts.map(|f| &f["run"]), facts.map(|f| &f["jobs"])).map(Some).map_err(anyhow::Error::msg)
}

/// What is known of the job on GitHub. None for a job no GitHub box has reported on, or whose
/// reports name another run than its result did. It is what the box last said: it speaks for a job
/// only while mf still has it running, and after that mf's own result does.
#[cfg(test)]
pub(super) fn view(c: &Connection, repo: &str, run: u64, job: &str, attempt: u64) -> Result<Option<View>> {
    table(c)?;
    let k = (repo, run as i64, job, attempt as i64);
    let said = c
        .query_row(&format!("SELECT git_ref, gh_repo, facts FROM github_progress WHERE {WHERE}"), params![k.0, k.1, k.2, k.3], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
        .optional()?;
    let Some((git_ref, gh_repo, facts)) = said else { return Ok(None) };
    Ok(view_of(c, k, &git_ref, &gh_repo, Some(&serde_json::from_str(&facts)?)).ok().flatten())
}
