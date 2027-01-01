//! The CI worker. It takes jobs from the spool, reads the commit's workflows
//! (`.mf/workflows/*.yml`), and runs each triggered job in a fresh checkout,
//! on an executor mf.toml's [ci] names: under bubblewrap on this host, or in a
//! one-job wicket box (`sandbox = "wicket"`). It writes every verdict itself,
//! from the exit status it saw: the job gets no credentials, no network and no
//! view of the data root, so it cannot write its own result.
//!
//! What a job gets is the server's business: mf.toml's `[ci]` defines runner
//! profiles, and a job's `runs-on` picks one. It is re-read for every run and is
//! never read from the branch under test.

use crate::ci_drain::{IN_FLIGHT, InFlight, Stage, cancel_unneeded, in_flight_stage};
mod run;
pub(crate) use run::{kick_deferred, refresh_queued};
use crate::ci_publish::{Kept, held_dir, hold_publish, publish_from_main_before, publish_or_hold, recheck_publishers, release_held, signed_publish_ready};
use crate::ci_settings::{BoxSpec, Profile, Sandbox, Settings};
use crate::ci_spawn::{self, SpawnRunner, box_started_now, clear_current_job, me, set_current_job, take_box_started};
pub use crate::ci_spawn::{OUT_MAX_BYTES, OUT_MAX_DIRS, OUT_MAX_FILES, job_box_started, running_since};
#[cfg(test)]
pub use crate::ci_spawn::box_started_for_test;
use crate::base::{CiNote, JobResult, JobWarning, MAIN, now};
use crate::forge::Forge;
use crate::git;
use crate::hooks::Job;
pub use crate::ci_worker::{ANNOTATION_NOTES, CI_PUBLISHER};
use crate::ci_worker::Worker;
#[cfg(test)]
pub(crate) use crate::ci_worker::store_annotations;
use crate::workflow::{self, PlannedJob};
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Removes a scratch or marker file; a leftover one is harmless.
fn remove_file_best_effort(path: &Path) {
    // best effort because a leftover scratch or marker file does not change the result.
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("mf ci: removing {}: {e}", path.display());
    }
}

/// Removes a scratch directory; a leftover one is harmless.
pub(crate) fn remove_dir_best_effort(path: &Path) {
    // best effort because a leftover scratch directory does not change the result.
    if let Err(e) = std::fs::remove_dir_all(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("mf ci: removing scratch directory {}: {e}", path.display());
    }
}

/// Appends a note to a job's log where failure must not lose the result.
fn append_log_best_effort(log: &Path, text: &str) {
    // best effort because a log write failing must not stop the job's result being recorded.
    if let Err(e) = crate::ci_worker::append_log(log, text.as_bytes()) {
        eprintln!("mf ci: writing {}: {e:#}", log.display());
    }
}

/// Kills a child that should have stopped, and reaps it; it may already be gone.
fn terminate_child(child: &mut std::process::Child) {
    // best effort because the process may have exited between try_wait and kill.
    if let Err(e) = child.kill()
        && e.kind() != std::io::ErrorKind::InvalidInput
    {
        eprintln!("mf ci: killing child process: {e}");
    }
    if let Err(e) = child.wait() {
        eprintln!("mf ci: waiting for child process: {e}");
    }
}

/// A worker's run of spool row `id` has its verdict: the row goes (its flight stays until the
/// worker is done, so a drain still waits for the work after the verdict). A run's worker
/// calls this as soon as its verdict is written, before the bookkeeping after it, so a rerun of the
/// commit is claimable then (mf-61h). It calls it again when it takes the next job, for a run that
/// ended before writing a verdict. Two workers still never run one commit at once: until the
/// verdict is written its row stays claimed.
pub(crate) fn spool_finished(forge: &Forge, id: i64) {
    if let Err(e) = crate::forge::InProcess::new(forge).finish_claim(id) {
        eprintln!("mf ci: removing finished job {id} from the spool: {e:#}");
    }
}

/// A job's working directory's name starts with its worker's (mf-chb.3).
pub(crate) fn work_prefix(worker: &str) -> String {
    format!("mf-ci-{}-", worker.replace(':', "_"))
}

fn next_run(forge: &Forge) -> Result<u64> {
    crate::store::next_run(&crate::store::open(&forge.root.dir)?)
}

/// The log file of one job of a run (`<run>-<workflow>.<job>.log`), or of the
/// run itself when it failed before any job started (`<run>.log`).
pub fn log_file(logs: &Path, run: u64, job: Option<&str>) -> PathBuf {
    match job {
        Some(j) => logs.join(format!("{run}-{}.log", j.replace('/', "."))),
        None => logs.join(format!("{run}.log")),
    }
}

/// Whether any other planned job needs `id`, directly or through a chain of needs.
pub(crate) fn has_dependent(plan: &[PlannedJob], id: &str) -> bool {
    let mut seen: Vec<String> = vec![];
    let mut todo = vec![id.to_string()];
    while let Some(cur) = todo.pop() {
        for j in plan {
            if j.needs.iter().any(|n| n == &cur) && !seen.contains(&j.id) {
                seen.push(j.id.clone());
                todo.push(j.id.clone());
            }
        }
    }
    !seen.is_empty()
}

/// Whether any job in `plan` depends on `job`'s package (directly or through a chain of needs).
pub(crate) fn depends_on(plan: &[PlannedJob], job: &str, ancestor: &str) -> bool {
    let mut seen = vec![];
    let mut todo = vec![job.to_string()];
    while let Some(cur) = todo.pop() {
        let Some(j) = plan.iter().find(|j| j.id == cur) else { continue };
        for n in &j.needs {
            if n == ancestor {
                return true;
            }
            if !seen.contains(n) {
                seen.push(n.clone());
                todo.push(n.clone());
            }
        }
    }
    false
}

/// The jobs a run of `job` keeps from the commit's last note: those that passed, except a
/// publishing job (mf-22u) that passed on a branch, which runs again on main (only a run on
/// main publishes, so keeping its branch pass would publish nothing) unless its package is there,
/// and on main one whose package is lost (mf-hvgm).
pub(crate) fn kept_jobs(forge: &Forge, repo: &Path, job: &Job, prior: Option<&CiNote>) -> Kept {
    // A scheduled run keeps every result of the commit's own run, whatever it was, and runs its
    // workflows again: the commit's verdict is then both.
    if !job.scheduled.is_empty() {
        let jobs = prior
            .iter()
            .flat_map(|n| n.jobs.iter().filter(|j| !job.scheduled.iter().any(|s| j.job.starts_with(&format!("{s}/")))).map(|j| JobResult { run: j.run.or(Some(n.run)), ..j.clone() }))
            .collect();
        return Kept { jobs, ..Kept::default() };
    }
    let jobs = prior
        .iter()
        .flat_map(|n| n.jobs.iter().filter(|j| j.status == "pass").map(|j| JobResult { run: j.run.or(Some(n.run)), ..j.clone() }))
        .collect();
    let mut kept = Kept { jobs, ..Kept::default() };
    if job.git_ref == MAIN
        && let Some(prior) = prior
    {
        recheck_publishers(forge, repo, job, prior, &mut kept);
    }
    kept
}

/// Whether a run of `job` would run any job: a commit that passed runs only the jobs this ref
/// adds (main's own, after a merge); with none, its verdict stays as it is.
fn runs_anything(repo: &Path, job: &Job, prior: Option<&CiNote>, kept: &[JobResult]) -> bool {
    if !job.scheduled.is_empty() || !prior.is_some_and(|n| n.status == "pass") {
        return true;
    }
    let branch = job.git_ref.trim_start_matches("refs/heads/");
    match workflow_files(repo, &job.sha).and_then(|f| workflow::plan(&f, branch)) {
        Ok(p) => p.iter().any(|j| !kept.iter().any(|k| k.job == j.id)),
        Err(e) => {
            eprintln!("mf ci: {}@{}: reading workflows to see whether anything runs: {e:#}", job.repo, &job.sha[..12.min(job.sha.len())]);
            false
        }
    }
}

/// Whether a spooled job will run anything when a worker takes it (a merge spools main's head,
/// which usually adds nothing): one that won't is no run waiting, for status, wait and the queue.
pub fn would_run(forge: &Forge, job: &Job) -> bool {
    let Ok(repo) = forge.repo(&job.repo) else { return true };
    let prior = match forge.ci_note(&repo, &job.sha) {
        Ok(note) => note,
        Err(e) => {
            eprintln!("mf ci: {}@{}: reading the commit's CI note: {e}", job.repo, &job.sha[..12.min(job.sha.len())]);
            None
        }
    };
    let kept = kept_jobs(forge, &repo, job, prior.as_ref());
    // A store that can't be read says nothing: the run waits for it, not this look.
    !kept.unread.is_empty() || runs_anything(&repo, job, prior.as_ref(), &kept.jobs)
}

/// The ids of the jobs a push to main of `sha` plans (its workflows as a push to main reads them).
fn main_plan_ids(repo: &Path, sha: &str) -> Result<Vec<String>> {
    let files = workflow_files(repo, sha)?;
    Ok(workflow::plan_for(&files, MAIN.trim_start_matches("refs/heads/"), workflow::Trigger::Push)?.into_iter().map(|j| j.id).collect())
}

/// Main's head, when it has moved on past `sha` and its own main run covers every one of `jobs`
/// (the jobs a main run of `sha` would run, its kept passes left out) (mf-myo.4): a queue batch
/// fast-forwards main through several commits, and only the newest need run main's workflows.
/// None when main is at `sha`, `sha` isn't on main, or the head's workflows lack one of the jobs
/// (then the older commit runs it, as before); a read that fails is None too.
pub(crate) fn covering_head(repo: &Path, sha: &str, jobs: &[String]) -> Option<String> {
    let say = |what: &str, e: &anyhow::Error| eprintln!("mf ci: {}@{}: {what}: {e:#}", repo.display(), &sha[..12.min(sha.len())]);
    let head = match git::resolve(repo, MAIN) {
        Ok(Some(h)) if h != sha => h,
        Ok(_) => return None,
        Err(e) => {
            say("reading main", &e);
            return None;
        }
    };
    match git::is_ancestor(repo, sha, &head) {
        Ok(true) => {}
        Ok(false) => return None,
        Err(e) => {
            say(&format!("checking whether it is behind main's head {}", &head[..12]), &e);
            return None;
        }
    }
    let head_jobs = match main_plan_ids(repo, &head) {
        Ok(p) => p,
        Err(e) => {
            say(&format!("reading main's head {} workflows", &head[..12]), &e);
            return None;
        }
    };
    jobs.iter().all(|j| head_jobs.contains(j)).then_some(head)
}

/// How a main run's job that main's head took over begins its summary (mf-myo.4).
pub(crate) const MAIN_MOVED_ON: &str = "superseded: main moved on to";

/// Why a main run of an older commit ran nothing, or was stopped: main's head runs it (mf-myo.4).
pub(crate) fn superseded_by_head(head: &str) -> String {
    format!("{MAIN_MOVED_ON} {}, whose run covers it", &head[..12.min(head.len())])
}

/// A job of a main run skipped because main's head runs it (mf-myo.4): no verdict on the commit,
/// and nothing it gated is released (release_held).
pub(crate) fn handed_to_head(j: &JobResult) -> bool {
    j.status == "skipped" && j.summary.as_deref().is_some_and(|s| s.starts_with(MAIN_MOVED_ON))
}

/// What wicket said of a box that ended without posting a status, with mf's own reading added
/// where it knows better (mf-lac): exit 97 is the child's bootstrap, which never reached mf's job
/// feed or got its job, so nothing of the job ran.
fn explain_box_end(why: &str) -> String {
    let w = why.to_ascii_lowercase();
    let exit_97 = w.contains("exit") && w.split(|c: char| !c.is_ascii_digit()).any(|n| n == "97");
    if exit_97 {
        format!("{why} (exit 97: the box couldn't reach mf's job feed or fetch its job, so nothing of the job ran; a rerun usually passes)")
    } else {
        why.to_string()
    }
}

/// A run's or job's time split as people read it: waiting up to the box's start, and running
/// from there. `total` is the measured duration, so the two always add up to it.
fn split_seconds(total: u64, started: Option<&str>, box_started: Option<&str>) -> (u64, u64) {
    let t = |s: &str| match chrono::DateTime::parse_from_rfc3339(s) {
        Ok(d) => Some(d.timestamp()),
        Err(e) => {
            eprintln!("mf ci: unreadable timestamp {s:?}: {e}");
            None
        }
    };
    let waited = match (started.and_then(t), box_started.and_then(t)) {
        (Some(s), Some(b)) => (b - s).max(0) as u64,
        _ => total,
    }
    .min(total);
    (waited, total - waited)
}

/// A run a restarted server takes over because wicket still runs its jobs' boxes (mf-vgm): its
/// note as the old server left it, and the boxes to wait for, by job id.
pub(crate) struct Resume {
    pub(crate) note: CiNote,
    pub(crate) boxes: HashMap<String, crate::store::SpawnBox>,
    /// Ends wicket's children reported for an adopted box that is already over, by job id.
    pub(crate) ends: HashMap<String, ci_spawn::BoxEnd>,
    /// Why the run is no longer wanted (its branch moved on or its queue candidate changed while
    /// mf was away): it ends superseded without starting or adopting a box.
    pub(crate) cancelled: Option<String>,
    pub(crate) spool: Option<i64>,
}

/// Run every job a push of this commit triggers, and record one verdict. `spool` is the worker's
/// spool row, released as soon as the verdict is written.
pub(crate) fn run_commit(forge: &Arc<Forge>, job: &Job, spool: Option<i64>) -> Result<()> {
    run_commit_after_verdict(forge, job, spool, None, || {})
}

/// The workflows whose schedules fired the run `note` records; none for any other run.
///
/// A note an older mf wrote doesn't say, only that "schedule" pushed it. Its own jobs are the ones
/// with no `run` (a kept one names the run it came from), and a scheduled run keeps no job of a
/// workflow it fired, so their workflows are the ones that fired.
fn fired(note: &CiNote) -> Vec<String> {
    if !note.scheduled.is_empty() || note.pushed_by.as_deref() != Some("schedule") {
        return note.scheduled.clone();
    }
    let mut stems: Vec<String> = note.jobs.iter().filter(|j| j.run.is_none()).filter_map(|j| j.job.split_once('/')).map(|(s, _)| s.to_string()).collect();
    stems.sort();
    stems.dedup();
    stems
}

/// Finishes a run whose job boxes a restarted mf adopted (mf-vgm): the same path as a run of its
/// own, from the note the old server was writing, waiting for each adopted box instead of spawning.
pub(crate) fn resume_run(forge: &Arc<Forge>, repo_name: &str, sha: &str, resume: Resume) -> Result<()> {
    let spool = resume.spool;
    let note = &resume.note;
    // A queue candidate's run goes on as that candidate's (mf-ms8z): its spool row says which.
    let candidate = spool.and_then(|id| {
        crate::store::open(&forge.root.dir).and_then(|c| crate::store::spool_candidate(&c, id)).unwrap_or_else(|e| {
            eprintln!("mf ci: {repo_name}@{sha}: reading which candidate its run is: {e:#}");
            None
        })
    });
    let job = Job { repo: repo_name.into(), git_ref: note.git_ref.clone(), sha: sha.into(), pushed_by: note.pushed_by.clone().unwrap_or_else(|| "mf".into()), on_behalf_of: note.on_behalf_of.clone(), scheduled: fired(note), candidate };
    // In flight while it finishes, as a run of this process would be: a drain waits for it, and
    // a status read sees the run it is writing.
    IN_FLIGHT.lock().unwrap().push(InFlight { repo: repo_name.into(), sha: sha.into(), stage: Stage::Run(note.run), spool, job: None });
    struct Out<'a>(&'a str, &'a str, Option<i64>);
    impl Drop for Out<'_> {
        fn drop(&mut self) {
            IN_FLIGHT.lock().unwrap().retain(|f| !(f.repo == self.0 && f.sha == self.1 && f.spool == self.2));
        }
    }
    let _out = Out(repo_name, sha, spool);
    run_commit_after_verdict(forge, &job, spool, Some(resume), || {})
}

/// As run_commit, with `after_verdict` run once the verdict is written and the spool row released,
/// before the bookkeeping that follows: a test holds it there to see the rerun claimable in that
/// window. `resume` continues a run a restart took over instead of starting one. The run is
/// planned here and moved forward by its jobs' events; this call only waits for its end.
fn run_commit_after_verdict(forge: &Arc<Forge>, job: &Job, spool: Option<i64>, resume: Option<Resume>, after_verdict: impl FnOnce() + Send + 'static) -> Result<()> {
    match plan_run(forge, job, spool, resume, Box::new(after_verdict))? {
        None => Ok(()),
        Some(run) => {
            run.start();
            run.wait()
        }
    }
}

/// Writes a main run of `job` that runs nothing when main has moved past its commit to a head
/// whose run covers every job it would run (mf-myo.4): its kept passes stay, the rest are skipped,
/// and the run ends `superseded`. True when it did.
fn covered_by_main_head(forge: &Arc<Forge>, job: &Job, spool: Option<i64>, repo: &Path, logs: &Path, kept: &[JobResult]) -> Result<bool> {
    let to_run: Vec<String> = match (job.git_ref == MAIN && job.scheduled.is_empty()).then(|| main_plan_ids(repo, &job.sha)) {
        Some(Ok(p)) => p.into_iter().filter(|j| !kept.iter().any(|k| &k.job == j)).collect(),
        // A plan that can't be read is the run's own error, which plan_run says.
        _ => vec![],
    };
    // A publish of this commit under way is this commit's run's to finish (mf-6k3t).
    if crate::ci_publish::publish_due(forge, &job.repo, &job.sha) {
        return Ok(false);
    }
    let Some(head) = (!to_run.is_empty()).then(|| covering_head(repo, &job.sha, &to_run)).flatten() else { return Ok(false) };
    let run = next_run(forge)?;
    in_flight_stage(&job.repo, &job.sha, Stage::Run(run));
    let why = superseded_by_head(&head);
    let skipped = |id: &String| JobResult {
        job: id.clone(),
        runs_on: String::new(),
        status: "skipped".into(),
        started: None,
        duration_s: None,
        waited_s: None,
        ran_s: None,
        summary: Some(why.clone()),
        run: None,
        attempt: None,
        steps: vec![],
        box_started: None,
        mf_setup: None,
        infra: None,
        warnings: vec![],
        live: None,
        node: None,
        warm: None, github: None,
        compile_s: None,
        test_s: None,
        cause: None,
        continue_on_error: None,
    };
    let mut note = CiNote {
        status: "superseded".into(),
        run,
        sha: job.sha.clone(),
        git_ref: job.git_ref.clone(),
        started: now(),
        duration_s: None,
        waited_s: None,
        ran_s: None,
        summary: None,
        log: format!("mf ci log {run}"),
        pushed_by: Some(job.pushed_by.clone()).filter(|s| !s.is_empty()),
        on_behalf_of: job.on_behalf_of.clone(),
        jobs: kept.iter().cloned().chain(to_run.iter().map(skipped)).collect(),
        worker: Some(me().to_string()),
        cause: None,
        scheduled: vec![],
    };
    run::finish_note(&mut note, Instant::now(), "superseded", why.clone());
    crate::ci_causes::decide_and_keep(forge, &job.repo, &mut note);
    crate::forge::InProcess::new(forge).post_result(&job.repo, &note)?;
    if let Err(e) = crate::ci_worker::write_log(&log_file(logs, run, None), &format!("microforge: {why}\n")) {
        eprintln!("mf ci: {}@{}: writing the run's log: {e:#}", job.repo, &job.sha[..12.min(job.sha.len())]);
    }
    eprintln!("mf ci: {}@{}: run {run}: {why}", job.repo, &job.sha[..12.min(job.sha.len())]);
    if let Some(id) = spool {
        spool_finished(forge, id);
    }
    Ok(true)
}

fn queued_job(j: &PlannedJob, attempt: u32) -> JobResult {
    JobResult {
        job: j.id.clone(),
        runs_on: j.runs_on.clone(),
        status: "queued".into(),
        started: None,
        duration_s: None,
        waited_s: None,
        ran_s: None,
        summary: None,
        run: None,
        attempt: Some(attempt),
        steps: vec![],
        box_started: None,
        mf_setup: None,
        infra: None,
        warnings: vec![],
        live: None,
        node: None,
        warm: None, github: None,
        compile_s: None,
        test_s: None,
        cause: None,
        continue_on_error: Some(j.continue_on_error),
    }
}

/// Puts a resumed run's jobs in `plan`'s order, by name. A job it has that is no longer planned
/// goes after them, ended if it hadn't; a planned one it lacks is queued.
fn match_to_plan(note: &mut CiNote, plan: &[PlannedJob]) {
    let mut old = std::mem::take(&mut note.jobs);
    note.jobs = plan.iter().map(|j| match old.iter().position(|o| o.job == j.id) {
        // An older mf's note says nothing of it: the plan's word is what the job runs by.
        Some(i) => {
            let mut o = old.remove(i);
            o.continue_on_error.get_or_insert(j.continue_on_error);
            o
        }
        None => queued_job(j, 1),
    }).collect();
    for j in old.iter_mut().filter(|j| matches!(j.status.as_str(), "queued" | "running")) {
        j.cut_off();
        j.status = "error".into();
        j.summary = Some("mf restarted during this run and no longer plans this job for it: run it again".into());
        j.cause = Some(crate::ci_causes::INTERRUPTED.into());
    }
    note.jobs.append(&mut old);
}

/// Stops the boxes a restarted mf took over for jobs its run won't finish.
fn stop_boxes<'a>(forge: &Forge, boxes: impl Iterator<Item = &'a crate::store::SpawnBox>) {
    let boxes: Vec<_> = boxes.collect();
    if boxes.is_empty() {
        return;
    }
    let stop = || -> Result<()> {
        let Sandbox::Spawn(r) = Settings::load(&forge.root)?.sandbox else { bail!("this server no longer runs jobs in boxes") };
        let (feed, c) = (ci_spawn::Feed::shared(r.feed_port)?, crate::store::open(&forge.root.dir)?);
        for b in &boxes {
            crate::ci_workers::stop_unadopted_box(feed, &c, b);
        }
        Ok(())
    };
    if let Err(e) = stop() {
        eprintln!("mf ci: stopping the boxes of jobs a resumed run won't finish: {e:#}");
    }
}

/// Plans a run of the commit: its note written (queued), its workflows read, which jobs and their
/// needs. None when it runs nothing (its verdict, if any, is already written). The run is not
/// started.
fn plan_run(forge: &Arc<Forge>, job: &Job, spool: Option<i64>, resume: Option<Resume>, after_verdict: Box<dyn FnOnce() + Send>) -> Result<Option<Arc<run::Run>>> {
    let repo = forge.repo(&job.repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let branch = job.git_ref.trim_start_matches("refs/heads/");
    let logs = forge.root.logs_dir().join(&job.repo);
    std::fs::create_dir_all(&logs)?;
    let write = |n: &CiNote| crate::forge::InProcess::new(forge).post_result(&job.repo, n);
    let mut run_started_ms = chrono::Utc::now().timestamp_millis();
    // The commit's note before this run's (read once, before this run writes its own over it):
    // what passed is kept and each job's attempt counts on from it. None when resuming.
    let mut before: Option<(Option<CiNote>, Vec<JobResult>)> = None;
    // Why a kept job's package couldn't be looked for, and whether this run rebuilds what a
    // commit that passed has lost: main's head covering it must not take that over.
    let mut unread = vec![];
    let mut rebuilds = false;
    let (run, mut note, resume_boxes, resume_ends, resume_cancelled, t0) = match resume {
        Some(r) => {
            let note = r.note;
            if let Ok(t) = chrono::DateTime::parse_from_rfc3339(&note.started) {
                run_started_ms = t.timestamp_millis();
            }
            // The run's time began with the old server: its duration is the whole run's, not this
            // process's part of it.
            let started = match chrono::DateTime::parse_from_rfc3339(&note.started) {
                Ok(t) => t.timestamp(),
                Err(e) => {
                    eprintln!("mf ci: {}@{}: unreadable run start time {:?}: {e}", job.repo, &job.sha[..12.min(job.sha.len())], note.started);
                    chrono::Utc::now().timestamp()
                }
            };
            let age = (chrono::Utc::now().timestamp() - started).max(0) as u64;
            (note.run, note, r.boxes, r.ends, r.cancelled, Instant::now() - Duration::from_secs(age))
        }
        None => {
            // A job that passed for this commit is never run again. A commit that
            // passed runs only the jobs this ref adds (main's own jobs, after a merge);
            // with none, its verdict stays as it is.
            let prior = forge.ci_note(&repo, &job.sha).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            // A scheduled run joins the commit's own run's verdict, so it waits for that one to conclude:
            // a run still pending on a newer commit's (mf-3mx) would never settle under another run.
            if !job.scheduled.is_empty() && prior.as_ref().is_some_and(|n| matches!(n.status.as_str(), "queued" | "running" | "pending")) {
                eprintln!("mf ci: {}@{}: scheduled {} skipped: the commit's own run hasn't concluded", job.repo, &job.sha[..12.min(job.sha.len())], job.scheduled.join(", "));
                in_flight_stage(&job.repo, &job.sha, Stage::Nothing);
                return Ok(None);
            }
            let mut kept = kept_jobs(forge, &repo, job, prior.as_ref());
            // A store fault may pass. This is the run's own thread, holding no lock.
            let asked = Instant::now();
            while !kept.unread.is_empty() && asked.elapsed() < forge.store_patience {
                std::thread::sleep((forge.store_patience / 10).min(Duration::from_secs(2)));
                kept = kept_jobs(forge, &repo, job, prior.as_ref());
            }
            unread = std::mem::take(&mut kept.unread);
            rebuilds = kept.lost && prior.as_ref().is_some_and(|n| n.status == "pass");
            let kept = kept.jobs;
            // Main took over a branch's or queue candidate's passing note on its head (mf-v7q1):
            // lift the quarantine of tests its taken-over runs and jobs passed cleanly.
            if job.git_ref == MAIN
                && let Some(n) = prior.as_ref()
                && n.git_ref != MAIN
                && n.status == "pass"
            {
                let taken: Vec<(String, u64)> = kept.iter().filter(|j| j.status == "pass").filter_map(|j| j.run.map(|r| (j.job.clone(), r))).collect();
                lift_taken_passes(forge, &repo, &job.repo, &job.sha, &taken);
            }
            // Only a commit that passed can have nothing to run. A store that can't be read
            // doesn't turn it red (a red main stops the merge queue): the next run looks again.
            if !runs_anything(&repo, job, prior.as_ref(), &kept) {
                if !unread.is_empty() {
                    eprintln!("mf ci: {}@{}: passed, left as it is: can't read the package store to see what is published ({})", job.repo, &job.sha[..12.min(job.sha.len())], unread.join("; "));
                }
                // It writes no note, so its flight ends here: a status read isn't a run waiting for it.
                in_flight_stage(&job.repo, &job.sha, Stage::Nothing);
                return Ok(None);
            }
            // A main run of a commit main has already moved past, whose head's run covers every job
            // this one would run, runs nothing (mf-myo.4).
            if unread.is_empty() && !rebuilds && covered_by_main_head(forge, job, spool, &repo, &logs, &kept)? {
                return Ok(None);
            }
            let run = next_run(forge)?;
            // From here this run's note is due: until it's written, a read sees the run before's, so the
            // flight must name the run that is coming.
            in_flight_stage(&job.repo, &job.sha, Stage::Run(run));
            // Queued until its first job's box starts (mf-8o9.2): a run is running when a box is.
            let note = CiNote {
                status: "queued".into(),
                run,
                sha: job.sha.clone(),
                git_ref: job.git_ref.clone(),
                started: now(),
                duration_s: None,
                waited_s: None,
                ran_s: None,
                summary: None,
                log: format!("mf ci log {run}"),
                pushed_by: Some(job.pushed_by.clone()).filter(|s| !s.is_empty()),
                on_behalf_of: job.on_behalf_of.clone(),
                jobs: vec![],
                worker: Some(me().to_string()),
                cause: None,
                scheduled: job.scheduled.clone(),
            };
            write(&note)?;
            before = Some((prior, kept));
            (run, note, HashMap::new(), HashMap::new(), None, Instant::now())
        }
    };

    let finish = |note: &mut CiNote, status: &str, summary: String| -> Result<()> {
        run::finish_note(note, t0, status, summary);
        write(note)
    };
    // Planning failures (no workflows, a bad file, an unknown profile) are the
    // commit's own fault: an `error` verdict, explained in <run>.log.
    let fail_early = |note: &mut CiNote, why: String| -> Result<Option<Arc<run::Run>>> {
        if let Err(e) = crate::ci_worker::write_log(&log_file(&logs, run, None), &format!("microforge: {why}\n")) {
            eprintln!("mf ci: {}@{}: writing the error log: {e:#}", job.repo, &job.sha[..12.min(job.sha.len())]);
        }
        // A run a restart took over may have jobs under way: they end with it, and their boxes.
        for j in note.jobs.iter_mut().filter(|j| matches!(j.status.as_str(), "queued" | "running")) {
            j.cut_off();
            j.status = "error".into();
            j.summary = Some(why.clone());
        }
        stop_boxes(forge, resume_boxes.values());
        finish(note, "error", why)?;
        if let Some(id) = spool {
            spool_finished(forge, id);
        }
        Ok(None)
    };

    // Nothing runs on a guess: what ran stays on the note, and the next run looks again. A commit
    // that passed isn't made an error: what it has to run besides runs, and what couldn't be looked
    // for stays kept.
    if !unread.is_empty()
        && let Some((prior, kept)) = &before
        && !prior.as_ref().is_some_and(|n| n.status == "pass")
    {
        note.jobs = kept.clone();
        note.jobs.extend(prior.iter().flat_map(|n| {
            let ended = |j: &&JobResult| !matches!(j.status.as_str(), "pass" | "queued" | "running" | "pending") && !kept.iter().any(|k| k.job == j.job);
            n.jobs.iter().filter(ended).map(|j| JobResult { run: j.run.or(Some(n.run)), ..j.clone() })
        }));
        return fail_early(&mut note, format!("can't read the package store to see what is published ({}): run `mf ci run {branch}` again", unread.join("; ")));
    }

    let settings = match Settings::load(&forge.root) {
        Ok(s) => s,
        Err(e) => return fail_early(&mut note, format!("server CI config: {e:#}")),
    };
    if settings.sandbox == Sandbox::Off {
        return fail_early(&mut note, "CI is off on this server (mf.toml: [ci] sandbox = \"off\")".into());
    }
    let main = match git::resolve(&repo, MAIN) {
        Ok(main) => main,
        Err(e) => {
            eprintln!("mf ci: {}@{}: reading main: {e:#}", job.repo, &job.sha[..12.min(job.sha.len())]);
            None
        }
    };
    let files = match workflow_files(&repo, &job.sha) {
        Ok(f) if f.is_empty() => return fail_early(&mut note, format!("no workflows in {} in this commit", workflow::DIR)),
        Ok(f) => f,
        Err(e) => return fail_early(&mut note, format!("{e:#}")),
    };
    // A scheduled run (`on: schedule`) plans the workflows that fired; a push's, the rest.
    // A merge queue candidate's run (mf-queue spools those) also runs `on: merge_queue` workflows.
    let trigger = match (job.scheduled.is_empty(), job.pushed_by == "mf-queue") {
        (false, _) => workflow::Trigger::Schedule(&job.scheduled),
        (true, true) => workflow::Trigger::Queue,
        (true, false) => workflow::Trigger::Push,
    };
    let mut plan = match workflow::plan_for(&files, branch, trigger).and_then(|p| workflow::check_env_keys(&p).map(|_| p)) {
        Ok(p) if p.is_empty() => return fail_early(&mut note, format!("no workflow job runs on a push to {branch}")),
        Ok(p) => p,
        Err(e) => return fail_early(&mut note, format!("{e:#}")),
    };
    if job.git_ref == MAIN {
        publish_from_main_before(&repo, &job.sha, trigger, &mut plan);
    }
    if let Some(j) = plan.iter().find(|j| !settings.profiles.contains_key(&j.runs_on)) {
        return fail_early(&mut note, format!("job {}: runs-on {:?} is not a runner profile on this server", j.id, j.runs_on));
    }
    // On main, a job whose profile has a warm runner (mf-7b2.5) goes to it, where that runner
    // serves the job's repo and workflow file; elsewhere it stays as planned, cold.
    for j in plan.iter_mut() {
        let Some(w) = settings.profiles[&j.runs_on].warm.clone() else { continue };
        let stem = j.id.split('/').next().unwrap_or("").to_string();
        let serves = settings.profiles[&w].runner.as_ref().is_some_and(|s| s.refs.iter().any(|r| r == &job.git_ref) && s.repos.iter().any(|r| r == &job.repo) && s.workflows.iter().any(|x| x == &stem));
        if serves {
            j.runs_on = w;
        }
    }
    // Runner profiles (mf-chb.9) serve only their repos, workflow files and refs. A job on a ref
    // its profile doesn't serve doesn't run here (main-only suites on a branch); one in a repo or
    // workflow file it doesn't serve is an error.
    let mut dropped = vec![];
    for j in &plan {
        if let Some(scope) = &settings.profiles[&j.runs_on].runner {
            let stem = j.id.split('/').next().unwrap_or("");
            if !scope.repos.iter().any(|r| r == &job.repo) || !scope.workflows.iter().any(|w| w == stem) {
                return fail_early(&mut note, format!("job {}: runs-on {:?} serves only repos {:?} and workflows {:?}", j.id, j.runs_on, scope.repos, scope.workflows));
            }
            if !scope.refs.iter().any(|r| r == &job.git_ref) {
                dropped.push(j.id.clone());
            }
        }
    }
    if !dropped.is_empty() {
        plan.retain(|j| !dropped.contains(&j.id));
        if let Some(j) = plan.iter().find(|j| j.needs.iter().any(|n| dropped.contains(n))) {
            return fail_early(&mut note, format!("job {} needs a job that runs only on its runner's refs, not {}", j.id, job.git_ref));
        }
        if plan.is_empty() {
            return fail_early(&mut note, format!("every job here runs only on refs its runner serves, not {}", job.git_ref));
        }
    }

    if let Some((prior, kept)) = before {
        // The planned jobs in order, those that passed before kept as they were;
        // then any other job that passed before (one a branch ran, main doesn't).
        note.jobs = plan
            .iter()
            .map(|j| match kept.iter().find(|k| k.job == j.id) {
                Some(k) => k.clone(),
                None => {
                    // One more than the last run of this commit on this ref had for it, if it had it.
                    let last = prior.as_ref().filter(|n| n.git_ref == job.git_ref).and_then(|n| n.jobs.iter().find(|r| r.job == j.id));
                    queued_job(j, last.map_or(1, |r| r.attempt.unwrap_or(1) + 1))
                }
            })
            .collect();
        note.jobs.extend(kept.iter().filter(|k| !plan.iter().any(|j| j.id == k.job)).cloned());
        write(&note)?;
    } else {
        // A resumed run's note is already the old server's: its jobs keep their statuses, each
        // found by its name, since the run's jobs are its plan's, in the plan's order.
        stop_boxes(forge, resume_boxes.iter().filter(|(job, _)| !plan.iter().any(|j| &j.id == *job)).map(|(_, b)| b));
        match_to_plan(&mut note, &plan);
        write(&note)?;
    }

    // Whether a job here may publish: a run on main, of a commit on main (mf-22u).
    let may_publish = job.git_ref == MAIN
        && main.as_deref().is_some_and(|m| {
            m == job.sha
                || match git::is_ancestor(&repo, &job.sha, m) {
                    Ok(v) => v,
                    Err(e) => {
                        eprintln!("mf ci: {}@{}: checking whether {} is on {m}: {e:#}", job.repo, &job.sha[..12.min(job.sha.len())], job.sha);
                        false
                    }
                }
        });
    // A publishing job on main builds alongside the run's gating jobs, not after its needs
    // (mf-1l4): its publish is held until the gating jobs pass instead. Only when its publish
    // is held: one another planned job needs waits for its needs, so it can't publish early
    // past its gate (mf-1l4 review).
    let builds_alongside: Vec<bool> = plan.iter().map(|j| may_publish && hold_publish(&plan, j)).collect();
    // A job that needs a signed publish's package is its consumer (e.g. mf's deploy needs the
    // signed mf-main the build job publishes). It waits for the signed publish to be released,
    // and it cannot itself hold that release: holding it until the consumer passes would make
    // the consumer wait for itself (A needs B, B is released only after A passes). The signed
    // publish still waits for every other gating job (the tests, the build itself).
    let signed_publisher_indices: Vec<usize> = plan.iter().enumerate().filter(|(_, j)| j.publish.as_ref().is_some_and(|p| !p.sign.is_empty())).map(|(i, _)| i).collect();
    let consumer_publishers: Vec<Vec<usize>> = plan.iter().map(|j| signed_publisher_indices.iter().copied().filter(|&pi| depends_on(&plan, &j.id, &plan[pi].id)).collect()).collect();
    let consumes_signed_publish: Vec<bool> = consumer_publishers.iter().map(|ps| !ps.is_empty()).collect();
    let signed_consumers: Vec<String> = plan.iter().zip(&consumes_signed_publish).filter(|(_, c)| **c).map(|(j, _)| j.id.clone()).collect();
    // A job runs once everything it needs has passed (run.rs): the run is a record of its jobs'
    // states, and a job ending moves it forward. Jobs that passed before (kept) are already done.
    let queue_run = job.pushed_by == "mf-queue";
    let listed = continue_on_error_jobs(&repo, &job.sha, &job.git_ref);
    let not_gating = note.jobs.iter().filter(|j| may_fail(j, &listed)).map(|j| j.job.clone()).collect();
    Ok(Some(run::Run::new(run::Planned {
        forge: forge.clone(),
        job: job.clone(),
        spool,
        run,
        repo,
        branch: branch.to_string(),
        settings,
        main,
        work_dir: forge.root.work_dir(),
        logs,
        plan,
        may_publish,
        builds_alongside,
        consumes_signed: consumes_signed_publish,
        consumer_publishers,
        signed_consumers,
        not_gating,
        queue_run,
        rebuilds,
        resume_boxes,
        resume_ends,
        cancelled: resume_cancelled,
        t0,
        started_ms: run_started_ms,
        note,
        after_verdict,
    })))
}

/// Why a commit's workflow files can't be read.
#[derive(Debug)]
pub(crate) enum WorkflowFileError {
    /// A workflow file isn't a regular file or isn't UTF-8: so until someone repairs it.
    Broken { file: String, why: anyhow::Error },
    /// git or the disk failed: it may work the next time.
    Failed(anyhow::Error),
}

/// One workflow file read from git: its path, its file stem and its text.
pub(crate) struct WorkflowSource {
    pub file: String,
    pub stem: String,
    pub text: String,
}

/// The commit's workflow files, read from git (not a checkout), sorted by name. One reader for
/// everything that runs or lists them: a workflow by a name that isn't a regular file (a
/// directory, a link, a submodule) or isn't UTF-8 is refused, naming the file.
pub(crate) fn read_workflow_files(repo: &Path, sha: &str) -> Result<Vec<WorkflowSource>, WorkflowFileError> {
    let failed = |what: String| WorkflowFileError::Failed(anyhow::anyhow!("{}: {what}", repo.display()));
    let listing = Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["ls-tree", "-z", sha, "--", &format!("{}/", workflow::DIR)])
        .output()
        .map_err(|e| failed(format!("git ls-tree: {e}")))?;
    if !listing.status.success() {
        return Err(failed(format!("git ls-tree: {}", String::from_utf8_lossy(&listing.stderr).trim())));
    }
    let mut files = vec![];
    for entry in listing.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let entry = String::from_utf8_lossy(entry);
        let Some((meta, file)) = entry.split_once('\t') else { return Err(failed(format!("ls-tree: an entry without a path: {entry}"))) };
        if !(file.ends_with(".yml") || file.ends_with(".yaml")) {
            continue;
        }
        let mut meta = meta.split(' ');
        let (mode, kind) = (meta.next().unwrap_or_default(), meta.next().unwrap_or_default());
        if !matches!(mode, "100644" | "100755") || kind != "blob" {
            return Err(WorkflowFileError::Broken { file: file.into(), why: anyhow::anyhow!("not a regular file ({mode} {kind})") });
        }
        let blob = Command::new("git").arg("--git-dir").arg(repo).args(["cat-file", "blob", &format!("{sha}:{file}")]).output().map_err(|e| failed(format!("git cat-file: {e}")))?;
        if !blob.status.success() {
            return Err(failed(format!("git cat-file: {}", String::from_utf8_lossy(&blob.stderr).trim())));
        }
        let name = file.rsplit('/').next().unwrap_or(file);
        let text = String::from_utf8(blob.stdout).map_err(|_| WorkflowFileError::Broken { file: file.into(), why: anyhow::anyhow!("{name} is not UTF-8") })?;
        let stem = name.strip_suffix(".yml").or_else(|| name.strip_suffix(".yaml")).unwrap_or(name);
        files.push(WorkflowSource { file: file.into(), stem: stem.to_string(), text });
    }
    files.sort_by(|a, b| a.stem.cmp(&b.stem));
    Ok(files)
}

/// The commit's workflow files, `(file stem, text)`, read from git (not a checkout), sorted by name.
pub(crate) fn workflow_files(repo: &Path, sha: &str) -> Result<Vec<(String, String)>> {
    match read_workflow_files(repo, sha) {
        Ok(files) => Ok(files.into_iter().map(|f| (f.stem, f.text)).collect()),
        Err(WorkflowFileError::Broken { file, why }) => bail!("{file}: {why}"),
        Err(WorkflowFileError::Failed(e)) => Err(e),
    }
}

#[derive(Debug)]
pub(crate) enum Outcome {
    Exited(i32),
    /// `wicket run` ended non-zero: the job failed, timed out or was stopped
    /// (its exit code is wicket's, not the job's).
    BoxFailed(i32),
    TimedOut,
}

/// How long past the job's own timeout mf waits for its box to start and stop.
const BOX_GRACE: Duration = Duration::from_secs(120);

/// A job's box name: `mf-ci-<job id>`, as wicket's names allow (at most 32).
fn box_name(job: &PlannedJob) -> String {
    let slug: String = job.id.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    format!("mf-ci-{slug}").chars().take(32).collect::<String>().trim_end_matches('-').to_string()
}

/// The manifest of a job's box: a program with no reach (so no network), in
/// a zone of its own, within the profile's limits.
fn box_manifest(job: &PlannedJob, b: &BoxSpec, timeout: Duration) -> Result<String> {
    let name = box_name(job);
    let mut program = serde_json::json!({ "name": name, "command": ["bash", "/workspace/run.sh"] });
    if let Some(i) = &b.image {
        program["image"] = i.clone().into();
    }
    let m = serde_json::json!({
        "task": format!("mf ci job {}", job.id),
        "program": program,
        "zone": {
            "name": "mf-ci",
            "limits": { "memory": b.memory, "cpus": b.cpus, "timeout": format!("{}s", timeout.as_secs().max(1)) },
        },
    });
    Ok(serde_yaml::to_string(&m)?)
}

/// What the box runs: the job's environment, then its script, in its checkout.
#[cfg(test)]
fn box_prelude(env: &BTreeMap<String, String>) -> String {
    box_prelude_in(env, "/workspace", &[], &[])
}

/// The prelude with its box directory given as a shell word (`"$MF_BOX"` for a
/// spawned child, which unpacks its payload where its bootstrap says).
/// `ro` and `overlays` are the profile's paths in the image: each read-only one
/// linked at its path in the job, each overlay copied there, writable.
/// How long an upload keeps trying to outlast an mf restart (mf-0h3g), unless the job's own
/// timeout is shorter; the pause between tries doubles from 2 s to 60 s.
const UPLOAD_MAX_S: u64 = 300;

/// The shell function that sends one file to mf's feed with growing pauses and a fresh link
/// after each one. The @MAX@ s window decides only whether another try may START; a transfer
/// that makes progress may run until the job's own end, while one that stalls is cut and tried
/// again. A 404 means the feed has no slot yet (a restarted mf before it has adopted the box) and
/// is retried; a 4xx refusal (404, 408, 425 and 429 aside, e.g. 409, 410, 413) says the upload
/// will never be taken and returns at once. It sets mf_upload_elapsed and mf_upload_why for the
/// caller's final line; 0 is success, 2 a refusal, 1 gave up.
fn upload_retry_fn(dir: &str) -> String {
    r#"mf_upload() {
  mf_upload_why=
  mf_upload_elapsed=0
  mf_what=$1 file=$2 path=$3 timeout_s=$4
  mf_start=$(date +%s)
  mf_deadline=$((mf_start + @MAX@))
  mf_job_end=$(( ${mf_job_start:-$mf_start} + timeout_s ))
  [ "$mf_deadline" -le "$mf_job_end" ] || mf_deadline=$mf_job_end
  mf_pause=2
  mf_tries=0
  while :; do
    if [ "$mf_tries" -gt 0 ]; then
      mf_now=$(date +%s)
      [ "$mf_now" -lt "$mf_deadline" ] || break
    fi
    mf_tries=$((mf_tries + 1))
    mf_now=$(date +%s)
    # --max-time is the job's own end, not the retry window: a slow upload that keeps moving may
    # finish. A stalled connect is cut in 10 s, and a transfer under 1 byte/s for 30 s is cut and
    # tried again. --speed-time also counts while curl waits for mf's answer after the last byte:
    # mf answers a received upload by renaming one small file, normally in milliseconds even when
    # its disk is slow, so 30 s is far longer than a live mf needs and leaves several tries inside
    # the retry window.
    mf_transfer=$((mf_job_end - mf_now))
    [ "$mf_transfer" -ge 1 ] || mf_transfer=1
    rm -f @DIR@/.mf-upload.body
    mf_code=$(curl -sS --max-time "$mf_transfer" --connect-timeout 10 --speed-limit 1 --speed-time 30 --noproxy '*' -H 'Expect:' -o @DIR@/.mf-upload.body -w '%{http_code}' -T "$file" "$MF_FEED$path" 2>@DIR@/.mf-upload.err)
    mf_rc=$?
    if [ "$mf_rc" -eq 0 ] && { [ -z "$mf_code" ] || [ "${mf_code#2}" != "$mf_code" ]; }; then
      mf_now=$(date +%s)
      mf_elapsed=$((mf_now - mf_start))
      if [ "$mf_tries" -gt 1 ]; then
        echo "microforge: $mf_what: upload succeeded after ${mf_elapsed}s ($mf_tries tries)" >&2
      fi
      return 0
    fi
    mf_err=$(head -n 1 @DIR@/.mf-upload.err 2>/dev/null | tr -d '\r')
    mf_body=$(head -n 1 @DIR@/.mf-upload.body 2>/dev/null | tr -d '\r')
    if [ "$mf_rc" -eq 0 ]; then
      mf_why="HTTP $mf_code"
    elif [ -n "$mf_code" ] && [ "$mf_code" != 000 ]; then
      mf_why="curl exit $mf_rc, HTTP $mf_code"
      [ -z "$mf_err" ] || mf_why="$mf_why: $mf_err"
    else
      mf_why="${mf_err:-connection failed (curl exit $mf_rc)}"
    fi
    mf_now=$(date +%s)
    mf_upload_elapsed=$((mf_now - mf_start))
    mf_upload_why=$mf_why
    case "$mf_code" in
      413)
        if [ -n "$mf_body" ]; then
          mf_upload_why="refused ($mf_why: $mf_body); not retrying"
        else
          mf_upload_why="refused ($mf_why); not retrying"
        fi
        return 2 ;;
      4??)
        case "$mf_code" in
          404|408|425|429) ;;
          *) mf_upload_why="refused ($mf_why); not retrying"; return 2 ;;
        esac ;;
    esac
    [ "$mf_now" -lt "$mf_deadline" ] || break
    mf_left=$((mf_deadline - mf_now))
    mf_wait=$mf_pause
    [ "$mf_wait" -le "$mf_left" ] || mf_wait=$mf_left
    echo "microforge: $mf_what: upload failed: $mf_why; trying again in ${mf_wait}s" >&2
    sleep "$mf_wait"
    mf_pause=$((mf_pause * 2))
    [ "$mf_pause" -le 60 ] || mf_pause=60
    MF_FEED=$(bash @DIR@/.mf-feed 2>/dev/null || echo "$MF_FEED")
  done
  mf_now=$(date +%s)
  mf_upload_elapsed=$((mf_now - mf_start))
  return 1
}
"#
    .replace("@DIR@", dir)
    .replace("@MAX@", &UPLOAD_MAX_S.to_string())
}

/// Records when the job's box script began, so an upload's retries count against the job's own
/// timeout (MF_JOB_TIMEOUT_S), not just their own few minutes.
fn with_upload_clock(script: String) -> String {
    if script.contains("mf_job_start=$(date +%s)") {
        return script;
    }
    match script.strip_prefix("#!/bin/bash\n") {
        Some(rest) => format!("#!/bin/bash\nmf_job_start=$(date +%s)\n{rest}"),
        None => format!("mf_job_start=$(date +%s)\n{script}"),
    }
}

/// The job box's script, sending the files a passed job publishes to mf's feed before it ends
/// (mf-22u). Patterns are expanded in the checkout; one that matches nothing fails the job.
fn with_publish_upload(prelude: &str, dir: &str, patterns: &[String]) -> String {
    let q = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    let pats: Vec<String> = patterns.iter().map(|p| q(p)).collect();
    let tail = format!("exec bash {dir}/job.sh\n");
    let retry = if prelude.contains("mf_upload() {") { String::new() } else { upload_retry_fn(dir) };
    let body = format!(
        r#"bash {dir}/job.sh
code=$?
if [ "$code" = 0 ]; then
  cd {dir}/work
  files=()
  left=()
  declare -A seen=()
  shopt -s nullglob
  for p in {pats}; do
    oldifs=$IFS; IFS=
    matches=( $p )
    IFS=$oldifs
    plain=0
    for f in "${{matches[@]}}"; do
      if [ -f "$f" ] && [ ! -L "$f" ]; then
        plain=1
        if [ -z "${{seen[$f]+x}}" ]; then seen[$f]=1; files+=("$f"); fi
      else
        left+=("$f")
      fi
    done
    if [ "$plain" -eq 0 ]; then echo "microforge: publish: $p matched no file" >&2; exit 96; fi
  done
  if [ "${{#left[@]}}" -gt 0 ]; then
    left_text=$(printf '%q, ' "${{left[@]}}")
    echo "microforge: publish: left out (not plain files): ${{left_text%, }}" >&2
  fi
  tar --hard-dereference -cf {dir}/.mf-publish.tar -- "${{files[@]}}" || {{ echo "microforge: publish: packing the files failed" >&2; exit 96; }}
  mf_upload publish {dir}/.mf-publish.tar /result "${{MF_JOB_TIMEOUT_S:-300}}"
  rc=$?
  if [ "$rc" -eq 0 ]; then
    echo "microforge: sent ${{#files[@]}} file(s) to publish"
  else
    echo "microforge: publish: sending the files to mf failed after ${{mf_upload_elapsed}}s: ${{mf_upload_why}}" >&2
    exit 96
  fi
fi
exit "$code"
"#,
        pats = pats.join(" "),
    );
    let out = match prelude.strip_suffix(&tail) {
        Some(head) => format!("{head}{retry}{body}"),
        None => format!("{prelude}\n{retry}{body}"),
    };
    with_upload_clock(out)
}


/// What came of a job's $MF_OUT, for its log.
#[derive(Debug, PartialEq)]
pub enum OutKept {
    Empty,
    /// Directories and no file (mf-c2uj): a job that made a place for its report and then found
    /// none to copy there, as `cp report "$MF_OUT/..." || true` does.
    Hollow,
    /// A box that ran its job to its end sent none, though it sends one (even empty) after every
    /// job (mf-c2uj): its upload failed.
    NotSent,
    Kept { files: usize, bytes: u64, refused: Vec<String> },
    Dropped(String),
}

impl OutKept {
    pub fn say(&self) -> Option<String> {
        match self {
            OutKept::Empty => None,
            OutKept::Kept { files, bytes, refused } if refused.is_empty() => Some(format!("microforge: $MF_OUT: kept {files} file(s), {bytes} bytes")),
            OutKept::Kept { files, bytes, refused } => Some(format!(
                "microforge: $MF_OUT: kept {files} file(s), {bytes} bytes; refused {} (symlinks, hard links and special files aren't copied out): {}",
                refused.len(),
                refused.iter().take(10).cloned().collect::<Vec<_>>().join(", ")
            )),
            OutKept::Dropped(why) => Some(format!("microforge: $MF_OUT: kept nothing: {why}")),
            OutKept::Hollow => Some("microforge: $MF_OUT: kept nothing: it held only empty directories (a report the job meant to copy there wasn't there?)".to_string()),
            OutKept::NotSent => Some("microforge: $MF_OUT: kept nothing: the job's box ended without sending it, though the job ran (its upload failed, the box's own line above says how if it could; or the job removed $MF_OUT)".to_string()),
        }
    }
}

/// Copy a job's output directory `src` to `dest` (mf-pvx.1): regular files and directories
/// only, never through a link; a symlink, a file with other hard links or anything else is
/// refused and named. Over OUT_MAX_FILES files, OUT_MAX_DIRS directories or OUT_MAX_BYTES bytes,
/// nothing is copied.
pub fn collect_out(src: &Path, dest: &Path) -> Result<OutKept> {
    use std::os::unix::fs::MetadataExt;
    let mut files: Vec<(PathBuf, u64)> = vec![];
    let mut dirs: Vec<PathBuf> = vec![];
    let mut refused = vec![];
    let mut bytes = 0u64;
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(src.join(&rel)) else { continue };
        for e in rd.flatten() {
            let r = rel.join(e.file_name());
            let m = std::fs::symlink_metadata(e.path())?;
            let ft = m.file_type();
            if ft.is_dir() {
                dirs.push(r.clone());
                stack.push(r);
            } else if ft.is_file() && m.nlink() == 1 {
                bytes += m.len();
                files.push((r, m.len()));
            } else {
                refused.push(r.display().to_string());
            }
            if files.len() > OUT_MAX_FILES {
                return Ok(OutKept::Dropped(format!("more than {OUT_MAX_FILES} files")));
            }
            if dirs.len() > OUT_MAX_DIRS {
                return Ok(OutKept::Dropped(format!("more than {OUT_MAX_DIRS} directories")));
            }
            if bytes > OUT_MAX_BYTES {
                return Ok(OutKept::Dropped(format!("more than {} MiB", OUT_MAX_BYTES >> 20)));
            }
        }
    }
    if files.is_empty() && refused.is_empty() {
        return Ok(if dirs.is_empty() { OutKept::Empty } else { OutKept::Hollow });
    }
    refused.sort();
    std::fs::create_dir_all(dest)?;
    dirs.sort();
    for d in &dirs {
        std::fs::create_dir_all(dest.join(d))?;
    }
    for (r, _) in &files {
        // Opened without following a link the job might have swapped in since the walk.
        let mut from = std::fs::OpenOptions::new().read(true).custom_flags(O_NOFOLLOW).open(src.join(r)).with_context(|| format!("$MF_OUT/{}", r.display()))?;
        let mut to = std::fs::File::create(dest.join(r))?;
        std::io::copy(&mut std::io::Read::take(&mut from, OUT_MAX_BYTES), &mut to)?;
    }
    Ok(OutKept::Kept { files: files.len(), bytes, refused })
}

/// O_NOFOLLOW on Linux (x86_64 and aarch64 differ; mf builds for x86_64).
#[cfg(target_arch = "x86_64")]
const O_NOFOLLOW: i32 = 0o400000;
#[cfg(not(target_arch = "x86_64"))]
const O_NOFOLLOW: i32 = 0o100000;

/// Where a program is, looked up in this process's PATH: tar and bash are run with no PATH of
/// their own, so that tar can't find a decompressor.
fn program_in_path(name: &str) -> PathBuf {
    if let Some(path) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path) {
            let t = d.join(name);
            if t.metadata().is_ok_and(|m| m.is_file()) {
                return t;
            }
        }
    }
    PathBuf::from("/usr/bin").join(name)
}

fn tar_program() -> PathBuf {
    program_in_path("tar")
}

/// A box's tarball read as a plain (uncompressed) tar only: its first block's magic at 257 is
/// `ustar`, or the archive is empty (all zero).
pub(crate) fn is_plain_tar(tarball: &Path) -> Result<bool> {
    use std::io::Read;
    let mut f = std::fs::File::open(tarball).with_context(|| format!("opening {}", tarball.display()))?;
    let mut head = [0u8; 512];
    let mut n = 0;
    while n < head.len() {
        match f.read(&mut head[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(if n < head.len() { head[..n].iter().all(|b| *b == 0) } else { &head[257..262] == b"ustar" || head.iter().all(|b| *b == 0) })
}

/// What a plain tarball's listing declares: its files, directories and bytes.
#[derive(Debug, PartialEq)]
pub(crate) struct TarCheck {
    pub files: usize,
    pub dirs: usize,
    pub bytes: u64,
    /// Whether the listing has the extraction root itself (`.`), which isn't a child of staging.
    pub root: bool,
}

fn next_tok<'a>(rest: &mut &'a str) -> Option<&'a str> {
    let t = rest.trim_start_matches(' ');
    if t.is_empty() {
        return None;
    }
    match t.find(' ') {
        Some(i) => {
            let (a, b) = t.split_at(i);
            *rest = b;
            Some(a)
        }
        None => {
            *rest = "";
            Some(t)
        }
    }
}

/// Checks a box's tarball before any of it is unpacked: a plain tar (never a compressed one), only
/// regular files and directories by relative names without `..`, and at most `max_files` files,
/// `max_dirs` directories and `max_bytes` declared for the files.
pub(crate) fn plain_tar_check(tarball: &Path, max_files: usize, max_dirs: usize, max_bytes: u64) -> Result<Result<TarCheck, String>> {
    if !is_plain_tar(tarball)? {
        return Ok(Err("its tarball isn't a plain uncompressed tar: only plain tar archives are taken".into()));
    }
    let listing = Command::new(tar_program()).env("PATH", "/nonexistent").env("LC_ALL", "C").args(["--numeric-owner", "--full-time", "-tvf"]).arg(tarball).output().context("listing the tarball")?;
    if !listing.status.success() {
        return Ok(Err(format!("its tarball doesn't read: {}", String::from_utf8_lossy(&listing.stderr).trim())));
    }
    let (mut files, mut bytes) = (0usize, 0u64);
    let mut dirs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut root = false;
    for line in String::from_utf8_lossy(&listing.stdout).lines() {
        let mut rest = line;
        let Some(perm) = next_tok(&mut rest) else { continue };
        next_tok(&mut rest);
        let Some(size) = next_tok(&mut rest).and_then(|s| s.parse::<u64>().ok()) else {
            return Ok(Err(format!("its tarball's listing doesn't read: {line}")));
        };
        next_tok(&mut rest);
        next_tok(&mut rest);
        let name = rest.trim_start_matches(' ');
        let kind = perm.chars().next().unwrap_or('?');
        let bad_name = name.starts_with('/') || name.split('/').any(|p| p == "..");
        if !matches!(kind, '-' | 'd') || bad_name {
            // A link's listing has " -> its target" after the name.
            let named = if kind == 'l' { name.split_once(" -> ").map_or(name, |(n, _)| n) } else { name };
            return Ok(Err(format!("{named}: only plain files and directories, by relative names, are copied out (symlinks and hard links are refused)")));
        }
        let canon: Vec<&str> = name.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
        if kind == 'd' {
            if size != 0 {
                return Ok(Err(format!("{name}: a directory entry with a size isn't accepted")));
            }
            let added = if canon.is_empty() {
                root = true;
                dirs.insert(String::new())
            } else {
                dirs.insert(canon.join("/"))
            };
            if added && dirs.len() > max_dirs {
                return Ok(Err(format!("more than {max_dirs} directories")));
            }
            continue;
        }
        for i in 1..canon.len() {
            if dirs.insert(canon[..i].join("/")) && dirs.len() > max_dirs {
                return Ok(Err(format!("more than {max_dirs} directories")));
            }
        }
        files += 1;
        bytes = bytes.saturating_add(size);
        if files > max_files {
            return Ok(Err(format!("more than {max_files} files")));
        }
        if bytes > max_bytes {
            return Ok(Err(if max_bytes >= 1 << 20 { format!("more than {} MiB", max_bytes >> 20) } else { format!("more than {max_bytes} bytes") }));
        }
    }
    Ok(Ok(TarCheck { files, dirs: dirs.len(), bytes, root }))
}

/// Checks what an unpack really made, without following links: regular files (no other hard
/// links) and directories only, and the same files, directories and bytes its listing declared.
fn check_unpacked(root: &Path, check: &TarCheck) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let (mut files, mut dirs, mut bytes) = (0usize, 0usize, 0u64);
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let dir = root.join(&rel);
        let rd = std::fs::read_dir(&dir).map_err(|e| format!("the unpacked files don't read: {e}"))?;
        for e in rd {
            let e = e.map_err(|e| format!("the unpacked files don't read: {e}"))?;
            let r = rel.join(e.file_name());
            let m = std::fs::symlink_metadata(e.path()).map_err(|e| format!("{}: doesn't read: {e}", r.display()))?;
            let ft = m.file_type();
            if ft.is_dir() {
                dirs += 1;
                stack.push(r);
            } else if ft.is_file() && m.nlink() == 1 {
                files += 1;
                bytes = bytes.saturating_add(m.len());
            } else {
                return Err(format!("{}: only plain files and directories, by relative names, are copied out", r.display()));
            }
        }
    }
    let expect_dirs = check.dirs - usize::from(check.root);
    if files != check.files || dirs != expect_dirs || bytes != check.bytes {
        return Err(format!(
            "the files it unpacked ({files} files, {dirs} directories, {bytes} bytes) aren't what its listing said ({} files, {expect_dirs} directories, {} bytes)",
            check.files, check.bytes
        ));
    }
    Ok(())
}

/// Unpacks a checked plain tarball into `dest` with tar given no PATH (it can't start a
/// decompressor) and a file size limit, so a sparse entry can't write past `max_bytes`.
pub(crate) fn unpack_plain_tar(tarball: &Path, dest: &Path, max_bytes: u64, extra: &[&str]) -> Result<Result<(), String>> {
    let kb = (max_bytes / 1024 + 1).to_string();
    let o = Command::new(program_in_path("bash"))
        .args(["-c", "ulimit -f \"$1\" 2>/dev/null || exit 97; shift; exec \"$@\"", "_", &kb])
        .arg(tar_program())
        .args(["-xf"])
        .arg(tarball)
        .arg("-C")
        .arg(dest)
        .args(extra)
        .env("PATH", "/nonexistent")
        .env("LC_ALL", "C")
        .output()
        .context("unpacking a tarball")?;
    if !o.status.success() {
        let why = String::from_utf8_lossy(&o.stderr).trim().to_string();
        let why = if why.is_empty() { format!("tar ended {:?}", o.status.code()) } else { why };
        return Ok(Err(format!("unpacking it failed: {why}")));
    }
    Ok(Ok(()))
}

/// Unpacks a publishing job's files: a plain tar only. No limit on the files beyond what the
/// archive's own size allows (each entry's header takes 512 bytes), and no more declared bytes
/// than the uploaded archive itself: a sparse entry declaring more is refused.
fn unpack_publish_tar(sent: &Path, files: &Path) -> Result<()> {
    let len = std::fs::metadata(sent).with_context(|| format!("reading {}", sent.display()))?.len();
    let check = match plain_tar_check(sent, usize::MAX, usize::MAX, len)? {
        Ok(c) => c,
        Err(why) => bail!("the files to publish: {why}"),
    };
    if let Err(why) = unpack_plain_tar(sent, files, len, &["--no-same-owner"])? {
        let _ = std::fs::remove_dir_all(files);
        bail!("the files to publish: {why}");
    }
    if let Err(why) = check_unpacked(files, &check) {
        let _ = std::fs::remove_dir_all(files);
        bail!("the files to publish: {why}");
    }
    Ok(())
}

/// Unpack a spawned box's $MF_OUT tarball into `dest` (mf-pvx.1). The listing is checked first:
/// a plain tar (never a compressed one), only regular files and directories, with relative names
/// and no `..`, within the size limits counted from the listing before anything is unpacked;
/// anything else refuses the whole of it, so nothing is unpacked through a link the archive made.
pub fn unpack_out(tarball: &Path, staging: &Path, dest: &Path) -> Result<OutKept> {
    let check = match plain_tar_check(tarball, OUT_MAX_FILES, OUT_MAX_DIRS, OUT_MAX_BYTES)? {
        Ok(c) => c,
        Err(why) => return Ok(OutKept::Dropped(why)),
    };
    std::fs::create_dir_all(staging)?;
    if let Err(why) = unpack_plain_tar(tarball, staging, OUT_MAX_BYTES, &["--no-same-owner", "--no-same-permissions"])? {
        let _ = std::fs::remove_dir_all(staging);
        return Ok(OutKept::Dropped(why));
    }
    if let Err(why) = check_unpacked(staging, &check) {
        let _ = std::fs::remove_dir_all(staging);
        return Ok(OutKept::Dropped(why));
    }
    collect_out(staging, dest)
}

/// The most of a job's `$MF_OUT/summary.md` mf keeps (mf-pvx.3).
pub const SUMMARY_MAX: usize = 64 << 10;

/// A job's own summary, if it left one: cut to SUMMARY_MAX (with a note saying so) in place,
/// and its one-line form for `mf status` and the queue. Only SUMMARY_MAX + 1 bytes are read
/// (mf-ni4): a giant summary is never loaded into the server whole.
pub fn job_summary(log_path: &Path) -> Option<String> {
    let p = out_dir(log_path).join("summary.md");
    let mut f = match std::fs::File::open(&p) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!("mf ci: reading {}: {e}", p.display());
            return None;
        }
    };
    let mut bytes = Vec::new();
    {
        use std::io::Read as _;
        if let Err(e) = std::io::Read::by_ref(&mut f).take(SUMMARY_MAX as u64 + 1).read_to_end(&mut bytes) {
            eprintln!("mf ci: reading {}: {e}", p.display());
            return None;
        }
    }
    let over = bytes.len() > SUMMARY_MAX;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if over {
        let mut cut = SUMMARY_MAX.min(text.len());
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str(&format!("\n\n*(cut by microforge: the summary is over {} KiB)*\n", SUMMARY_MAX >> 10));
        if let Err(e) = std::fs::write(&p, &text) {
            eprintln!("mf ci: writing the cut summary {}: {e}", p.display());
            return None;
        }
    }
    one_line(&text)
}

/// Whether a run of `n` underscores in `rest` can end emphasis opened before it: the first one that
/// can, unless another that only opens comes first and takes it.
fn underscores_close(rest: impl Iterator<Item = char>, n: usize) -> bool {
    let rest: Vec<char> = rest.collect();
    let mut at = 0;
    for part in rest.chunk_by(|a, b| (*a == '_') == (*b == '_')) {
        let start = at;
        at += part.len();
        if part[0] != '_' || part.len() != n || start == 0 {
            continue;
        }
        let (prev, next) = (rest[start - 1], rest.get(at).copied().unwrap_or(' '));
        if !prev.is_whitespace() && !next.is_alphanumeric() {
            return true;
        }
        if !prev.is_alphanumeric() && !next.is_whitespace() {
            return false;
        }
    }
    false
}

/// A summary's first heading, or else its first line with text, as plain text of at most 200
/// characters: Markdown's marks dropped, so `## **3** tests failed` reads `3 tests failed`.
pub fn one_line(md: &str) -> Option<String> {
    let lines: Vec<&str> = md.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("```") && !l.starts_with("<!--")).collect();
    let pick = lines.iter().find(|l| l.starts_with('#')).or(lines.first())?;
    let s = pick.trim_start_matches('#').trim();
    // Links keep their text; images, emphasis, code marks and HTML-ish brackets go. An underscore
    // goes only as emphasis, as Markdown reads it: inside a word, inside a code span or with no
    // partner it is part of a name (mf-4rbn).
    let mut out = String::new();
    let mut code = false;
    let mut emphasis = Vec::new(); // the lengths of the underscore runs still open
    let mut before = ' ';
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        let prev = std::mem::replace(&mut before, c);
        match c {
            '_' => {
                let mut run = 1;
                while chars.next_if_eq(&'_').is_some() {
                    run += 1;
                }
                let next = chars.peek().copied().unwrap_or(' ');
                let intraword = prev.is_alphanumeric() && next.is_alphanumeric();
                if !code && !intraword {
                    if !prev.is_whitespace() && !next.is_alphanumeric() && emphasis.last() == Some(&run) {
                        emphasis.pop();
                        continue;
                    }
                    if !prev.is_alphanumeric() && !next.is_whitespace() && underscores_close(chars.clone(), run) {
                        emphasis.push(run);
                        continue;
                    }
                }
                out.extend(std::iter::repeat_n('_', run));
            }
            // A backtick opens a code span only hard against what it quotes and with another to
            // close it; a lone one is just dropped.
            '`' => code = !code && chars.peek().is_some_and(|c| !c.is_whitespace()) && chars.clone().any(|c| c == '`'),
            '*' | '>' | '\\' => {}
            // An HTML tag goes whole.
            '<' => {
                for c in chars.by_ref() {
                    if c == '>' {
                        break;
                    }
                }
            }
            '!' if chars.peek() == Some(&'[') => {}
            '[' => {}
            ']' if chars.peek() == Some(&'(') => {
                for c in chars.by_ref() {
                    if c == ')' {
                        break;
                    }
                }
            }
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    let out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if out.is_empty() {
        return None;
    }
    Some(match out.char_indices().nth(200) {
        Some((i, _)) => format!("{}…", &out[..i]),
        None => out,
    })
}

/// Each planned step's outcome, from the markers the job's script wrote to its log (mf-pvx.4):
/// a step that ended says its exit; one that started and never ended failed (killed, timed
/// out); one that never started was skipped. The markers come from the job's own output, so
/// they inform; the job's status still comes from its exit.
pub fn step_results(log_path: &Path, job: &PlannedJob) -> Vec<crate::base::StepResult> {
    let mut started = vec![false; job.steps.len()];
    let mut ended: Vec<Option<(i32, u64)>> = vec![None; job.steps.len()];
    match std::fs::File::open(log_path) {
        Ok(f) => {
            use std::io::{BufRead as _, Seek as _};
            let mut r = std::io::BufReader::new(f);
            // A step an earlier attempt ran is not one this attempt ran (mf-9sp4).
            if let Err(e) = r.seek(std::io::SeekFrom::Start(ci_spawn::attempt_start(log_path))) {
                eprintln!("mf ci: reading job log {}: {e}", log_path.display());
            }
            let mut line = Vec::new();
            loop {
                let n = match r.read_until(b'\n', &mut line) {
                    Ok(n) => n,
                    Err(e) => {
                        eprintln!("mf ci: reading job log {}: {e}", log_path.display());
                        break;
                    }
                };
                if n == 0 {
                    break;
                }
                while matches!(line.last(), Some(b'\n' | b'\r')) {
                    line.pop();
                }
                let text = String::from_utf8_lossy(&line);
                if let Some(rest) = text.strip_prefix("::: step ")
                    && let Some((n, tail)) = rest.split_once(": ")
                    && let Some(i) = n.parse::<usize>().ok().and_then(|n| n.checked_sub(1)).filter(|i| *i < job.steps.len())
                {
                    let end = tail.strip_prefix("exit ").and_then(|t| t.split_once(" after ")).and_then(|(c, d)| Some((c.parse().ok()?, d.strip_suffix('s')?.parse().ok()?)));
                    match end {
                        Some(e) => ended[i] = Some(e),
                        None => started[i] = true,
                    }
                }
                line.clear();
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => eprintln!("mf ci: opening job log {}: {e}", log_path.display()),
    }
    job.steps
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let (status, duration_s) = match (ended[i], started[i]) {
                (Some((0, d)), _) => ("pass", Some(d)),
                (Some((_, d)), _) => ("fail", Some(d)),
                (None, true) => ("fail", None),
                (None, false) => ("skipped", None),
            };
            crate::base::StepResult { name: s.name.clone(), status: status.into(), duration_s }
        })
        .collect()
}

/// A job's prior failures (mf-zgot), written beside its script, and what its log says of them. A
/// hint that can't be read or written is none: the job runs as it would without one.
fn prior_failures_for(ctx: &JobCtx, job: &PlannedJob, boxdir: &Path) -> (crate::prior_failures::Hint, String) {
    let auto_quarantine = crate::repoconf::RepoConfig::load_or_default(ctx.repo).auto_quarantine();
    let hint = crate::prior_failures::for_job(&ctx.forge.root.dir, ctx.repo_name, ctx.git_ref, ctx.sha, ctx.queue_run, ctx.run, &job.id, auto_quarantine)
        .and_then(|h| crate::prior_failures::write(boxdir, &h).map(|said| (h, said)));
    match hint {
        Ok((h, said)) => (h, said.map(|s| format!("{s}\n")).unwrap_or_default()),
        Err(e) => (crate::prior_failures::Hint::default(), format!("microforge: no MF_PRIOR_FAILURES: {e:#}\n")),
    }
}

/// The job's MF_BISECT and MF_PRIOR_FAILURES (mf-zgot), and its hint's file if it has one. A
/// spawn box's directory is $MF_BOX, set by its bootstrap: its prelude says where the file is.
fn prior_failures_env(prior: &crate::prior_failures::Hint, sandbox: &Sandbox, boxdir: &Path, env: &mut BTreeMap<String, String>) -> Option<PathBuf> {
    if prior.bisect {
        env.insert("MF_BISECT".into(), "1".into());
    }
    let file = (!prior.tests.is_empty()).then(|| boxdir.join(crate::prior_failures::FILE))?;
    let inside = match sandbox {
        Sandbox::Bwrap => Some(format!("/mf/{}", crate::prior_failures::FILE)),
        Sandbox::Wicket(_) => Some(format!("/workspace/{}", crate::prior_failures::FILE)),
        Sandbox::Spawn(_) => None,
        _ => Some(file.display().to_string()),
    };
    if let Some(p) = inside {
        env.insert("MF_PRIOR_FAILURES".into(), p);
    }
    Some(file)
}

/// The longest a runner's job may wait for a runner to take it, and how long a runner may go
/// without a heartbeat before mf takes it for gone (mf-chb.9).
const REMOTE_QUEUE_MAX: Duration = Duration::from_secs(6 * 3600);
const REMOTE_QUIET_MAX: i64 = 120;

/// A job for an outside runner (`mf runner`, mf-chb.9): queued in mf.db for a runner of its
/// profile, which streams its log here, sends its $MF_OUT and reports its exit. mf ends it itself
/// if no runner takes it in REMOTE_QUEUE_MAX, its runner goes quiet, or it runs past its time.
fn execute_remote(ctx: &JobCtx, job: &PlannedJob, log_path: &Path, profile_name: &str, profile: &Profile, timeout: Duration) -> Result<Outcome> {
    if job.publish.is_some() && ctx.may_publish {
        bail!("publish: a runner's job can't publish (yet): its files would come from outside mf's sandbox");
    }
    if job.lfs {
        bail!("job {}: lfs: true: a runner's job can't get LFS files from mf; run it as a home job or drop lfs: true", job.id);
    }
    let mut env = profile.env.clone();
    env.insert("MF_SHA".into(), ctx.sha.into());
    env.insert("MF_REF".into(), ctx.git_ref.into());
    env.insert("MF_JOB".into(), job.id.clone());
    if !ctx.mark.is_empty() {
        env.insert(crate::marks::ENV.into(), ctx.mark.into());
    }
    if let Some(m) = ctx.main {
        env.insert("MF_BASE".into(), m.into());
    }
    set_queue_candidate_env(&mut env, queue_candidate_ref(ctx).is_some());
    let mut text = String::new();
    if let Some(n) = &job.notice {
        text.push_str(n);
        text.push('\n');
    }
    text.push_str(&format!("microforge: waiting for a runner of profile {profile_name}\n"));
    crate::ci_worker::write_log(log_path, &text)?;
    let c = crate::store::open(&ctx.forge.root.dir)?;
    let id = crate::store::remote_add(
        &c,
        &crate::store::RemoteJob {
            id: 0,
            profile: profile_name.into(),
            repo: ctx.repo_name.into(),
            sha: ctx.sha.into(),
            git_ref: ctx.git_ref.into(),
            job: job.id.clone(),
            run: ctx.run as i64,
            script: workflow::script(job),
            env: serde_json::to_string(&env)?,
            timeout_s: timeout.as_secs() as i64,
            log: log_path.display().to_string(),
            state: "queued".into(),
            claimed_by: None,
            claimed_at: None,
            beat: None,
            exit_code: None,
            timed_out: None,
            why: None,
            created: chrono::Utc::now().timestamp(),
        },
    )?;
    // A job that doesn't gate waits behind the gating ones on its runner (Wicket, 2026-12-04).
    if job.continue_on_error || ctx.scheduled {
        crate::store::remote_set_low(&c, id)?;
    }
    // On main, only the newest commit's runner job need run (Alex/Wicket, 2026-12-03): it holds
    // every commit before it. Older ones still waiting for a runner are skipped.
    if ctx.git_ref == MAIN
        && let Some(me) = crate::store::remote_get(&c, id)?
    {
        let why = format!("{SUPERSEDED}: {} runs it", &ctx.sha[..12]);
        if let Ok(n) = crate::store::remote_supersede(&c, &me, id, &why)
            && n > 0
        {
            eprintln!("mf ci: {}@{}: {} runner job(s) {} of older main commits skipped", ctx.repo_name, &ctx.sha[..12], n, job.id);
        }
    }
    await_remote(&c, id, profile_name, timeout, 0)
}

/// The most failures a main run may quarantine at once (mf-wqy.2 review): more than 5 tests,
/// or more than 2% of the run's tests, is a broken main, not a handful of quarantinable tests.
const QUARANTINE_MAX_FAILURES: usize = 5;

///
/// A job that runs one of `parts` of a suite gets that share of the 5, rounded down, so the parts
/// together never quarantine more than one job would (mf-0ofa).
fn main_failure_over_quarantine_ceiling(failed: usize, tests_run: Option<u64>, parts: usize) -> bool {
    failed > QUARANTINE_MAX_FAILURES / parts || tests_run.is_some_and(|n| n > 0 && (failed as u64).saturating_mul(100) > n.saturating_mul(2))
}

/// Whether a quarantine mark counts under `auto_quarantine` (mf-txke): when automatic quarantine
/// is off, mf's own marks (source "main") are ignored; an owner's manual mark still counts.
pub(crate) fn quarantine_counts(q: &crate::store::QuarantinedTest, auto_quarantine: bool) -> bool {
    auto_quarantine || q.source != "main"
}

/// The tree of commit `sha`, for keying clean passes of quarantined tests (mf-v7q1).
fn commit_tree_sha(repo: &Path, sha: &str) -> Result<String> {
    let o = Command::new("git").arg("--git-dir").arg(repo).args(["rev-parse", "--verify", &format!("{sha}^{{tree}}")]).output().context("reading a commit's tree")?;
    if !o.status.success() {
        bail!("git rev-parse {}: {}", &format!("{sha}^{{tree}}"), String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Main takes over the passing jobs a branch or queue candidate passed (mf-v7q1): lift the
/// quarantine of every test whose clean pass was in one of those runs and jobs, and whose mark was
/// set before that run started. Same issue comment as a pass on main itself.
fn lift_taken_passes(forge: &Forge, repo: &Path, name: &str, sha: &str, taken: &[(String, u64)]) {
    if taken.is_empty() {
        return;
    }
    let short = &sha[..12.min(sha.len())];
    let c = match crate::store::open(&forge.root.dir) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mf ci: {name}@{short}: opening the store to lift quarantined tests: {e:#}");
            return;
        }
    };
    let tree = match commit_tree_sha(repo, sha) {
        Ok(tree) => tree,
        Err(e) => {
            eprintln!("mf ci: {name}@{short}: lifting quarantined tests: {e:#}");
            return;
        }
    };
    for (job, run) in taken {
        match crate::store::clean_pass_lift(&c, name, &tree, *run, job) {
            Ok(lifted) if !lifted.is_empty() => {
                crate::issues::main_tests_finished(&forge.root, name, sha, *run, job, vec![], vec![], lifted);
            }
            Ok(_) => {}
            Err(e) => eprintln!("mf ci: {name}@{short}: lifting quarantined tests from run {run} job {job}: {e:#}"),
        }
    }
}

/// How many jobs share the suite this one runs a part of: N of its `MF_TEST_PART=K/N`, else 1.
fn suite_parts(env: &std::collections::BTreeMap<String, String>) -> usize {
    env.get("MF_TEST_PART").and_then(|v| v.split_once('/')).and_then(|(_, n)| n.parse().ok()).filter(|n| *n > 0).unwrap_or(1)
}

/// Why this run's report is too short to convert quarantined failures to a pass (mf-wqy.2
/// review): fail-fast can stop a suite after the first failure, so compare the report's test
/// total with the last passing main run of the same job; fewer than 90% is incomplete.
fn tests_report_short(tests_run: Option<u64>, usual: Option<u64>) -> Option<String> {
    let (now, usual) = (tests_run?, usual?);
    if usual > 0 && now.saturating_mul(100) < usual.saturating_mul(90) {
        Some(format!("only {now} test(s) ran, fewer than 90% of the usual {usual} in the last passing main run"))
    } else {
        None
    }
}

/// The words for a passed job's warnings (mf-wqy.1, mf-wqy.2).
fn warning_text(flaky: usize, quarantined: usize) -> String {
    let mut parts = vec![];
    if flaky > 0 {
        parts.push(format!("{flaky} flaky test(s) passed only on retry"));
    }
    if quarantined > 0 {
        parts.push(format!("{quarantined} quarantined test(s) failed"));
    }
    if parts.is_empty() { "test warnings".into() } else { parts.join(", ") }
}

/// Whether `j` may fail without failing its run: as the definition it ran by says, and where the
/// result doesn't say, as `listed` (`continue_on_error_jobs`) does.
pub(crate) fn may_fail(j: &JobResult, listed: &[String]) -> bool {
    j.continue_on_error.unwrap_or_else(|| listed.contains(&j.job))
}

/// A run's verdict from its jobs (mf-3mx). A continue-on-error job (mf-pvx.9) keeps its own result
/// but decides nothing; a job pending on the newer main run that took it over keeps the run
/// pending, unless another job failed or errored. A job skipped because main's head runs it
/// (mf-myo.4) decides nothing either.
pub(crate) fn verdict(note: &CiNote, allowed: &[String]) -> (&'static str, String) {
    let counted: Vec<&JobResult> = note.jobs.iter().filter(|j| !may_fail(j, allowed) && !handed_to_head(j)).collect();
    let let_through: Vec<&str> = note.jobs.iter().filter(|j| may_fail(j, allowed) && j.status != "pass" && !handed_to_head(j)).map(|j| j.job.as_str()).collect();
    let count = |s: &str| counted.iter().filter(|j| j.status == s).count();
    let failed: Vec<&str> = counted.iter().filter(|j| j.status != "pass" && j.status != "pending").map(|j| j.job.as_str()).collect();
    let pending: Vec<&str> = counted.iter().filter(|j| j.status == "pending").map(|j| j.job.as_str()).collect();
    let warned = counted.iter().filter(|j| j.status == "pass" && !j.warnings.is_empty()).count();
    let flaky: usize = counted.iter().filter(|j| j.status == "pass").flat_map(|j| j.warnings.iter()).filter(|w| w.kind == "flaky").count();
    let quarantined: usize = counted.iter().filter(|j| j.status == "pass").flat_map(|j| j.warnings.iter()).filter(|w| w.kind == "quarantined").count();
    let warning_count = flaky + quarantined;
    let (status, mut summary) = if count("error") > 0 {
        ("error", format!("{} of {} jobs errored", count("error"), counted.len()))
    } else if !failed.is_empty() {
        ("fail", format!("not passed: {}", failed.join(", ")))
    } else if !pending.is_empty() {
        ("pending", format!("waiting for the newer main run that runs {} for it", pending.join(", ")))
    } else if warning_count > 0 {
        ("pass", format!("{} job(s) passed with warnings ({}: {})", counted.len(), warned, warning_text(flaky, quarantined)))
    } else {
        ("pass", format!("{} job(s) passed", counted.len()))
    };
    if !let_through.is_empty() {
        summary.push_str(&format!("; not passed but continue-on-error: {}", let_through.join(", ")));
    }
    (status, summary)
}

/// Every job any run of the commit on `git_ref` may have planned, over all its workflows: a
/// push's, a merge queue's and each schedule's, on main as `publish_from_main_before` leaves them.
/// `scheduled` names the workflows whose schedules' plan of a job counts over a push's.
fn commit_plan(repo: &Path, sha: &str, git_ref: &str, scheduled: &[String]) -> Result<Vec<PlannedJob>> {
    let files = workflow_files(repo, sha)?;
    let all: Vec<String> = files.iter().map(|(stem, _)| stem.clone()).collect();
    let mut jobs: Vec<PlannedJob> = vec![];
    for trigger in [workflow::Trigger::Schedule(scheduled), workflow::Trigger::Queue, workflow::Trigger::Schedule(&all)] {
        // Each workflow by itself: one that can't be planned says nothing about the others.
        for file in files.iter() {
            let mut plan = match workflow::plan_for(std::slice::from_ref(file), git_ref.trim_start_matches("refs/heads/"), trigger) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("mf ci: {}@{}: reading a workflow's plan: {e:#}", repo.display(), &sha[..12.min(sha.len())]);
                    continue;
                }
            };
            if git_ref == MAIN {
                publish_from_main_before(repo, sha, trigger, &mut plan);
            }
            plan.retain(|j| !jobs.iter().any(|k| k.id == j.id));
            jobs.append(&mut plan);
        }
    }
    Ok(jobs)
}

/// The commit's jobs on `git_ref` that may fail without failing it (continue-on-error), whichever
/// of its runs planned them: the one list every `verdict` is given, for the results that don't say
/// it themselves (`may_fail`).
pub(crate) fn continue_on_error_jobs(repo: &Path, sha: &str, git_ref: &str) -> Vec<String> {
    match commit_plan(repo, sha, git_ref, &[]) {
        Ok(p) => p.into_iter().filter(|j| j.continue_on_error).map(|j| j.id).collect(),
        Err(e) => {
            eprintln!("mf ci: {}@{}: reading continue-on-error jobs: {e:#}", repo.display(), &sha[..12.min(sha.len())]);
            vec![]
        }
    }
}

/// `summary` for the end of `job` of `note`'s run, where mf no longer has the run's plan at hand:
/// with why it publishes nothing, as the run would have said (`PlannedJob::summed_up`).
pub(crate) fn summed_up(repo: &Path, note: &CiNote, job: &str, summary: String) -> String {
    match commit_plan(repo, &note.sha, &note.git_ref, &fired(note)) {
        Ok(p) => match p.iter().find(|j| j.id == job) {
            Some(j) => j.summed_up(summary),
            None => summary,
        },
        Err(e) => {
            eprintln!("mf ci: {}@{}: reading job {job}'s plan: {e:#}", repo.display(), &note.sha[..12.min(note.sha.len())]);
            summary
        }
    }
}

/// The short sha of the commit whose run took a runner job over: its `why` ends ": <sha12> runs it".
fn superseder(why: &str) -> Option<&str> {
    let rest = why.strip_prefix(SUPERSEDED)?.strip_prefix(": ")?;
    let (by, tail) = rest.split_once(' ')?;
    (tail == "runs it" && by.len() >= 7 && by.bytes().all(|b| b.is_ascii_hexdigit())).then_some(by)
}

/// Each job of `note` pending on the newer main run that took it over (mf-3mx, Alex 2026-12-03)
/// takes that run's outcome, once it has one: passed, failed, or errored.
pub(crate) fn settle_pending(forge: &Forge, repo_name: &str, repo: &Path, note: &mut CiNote) -> Result<()> {
    if !note.jobs.iter().any(|j| j.status == "pending") {
        return Ok(());
    }
    let c = crate::store::open(&forge.root.dir)?;
    let head = note.clone();
    for j in note.jobs.iter_mut().filter(|j| j.status == "pending") {
        let Some(r) = crate::store::remote_for(&c, repo_name, &note.sha, note.run as i64, &j.job)? else { continue };
        let Some(by) = r.why.as_deref().and_then(superseder) else { continue };
        let Some(by_sha) = git::resolve(repo, by)? else { continue };
        let Some(by_note) = forge.ci_note(repo, &by_sha).map_err(|e| anyhow::anyhow!("{e:?}"))? else { continue };
        if matches!(by_note.status.as_str(), "queued" | "running" | "pending") {
            continue;
        }
        j.status = match by_note.status.as_str() {
            "pass" => "pass",
            "fail" => "fail",
            _ => "error",
        }
        .into();
        if by_note.status == "pass"
            && let Some(src) = by_note.jobs.iter().find(|x| x.job == j.job)
        {
            j.warnings = src.warnings.clone();
        }
        let summary = format!("{SUPERSEDED}: {by} ran it, and its run {} ended {}", by_note.run, by_note.status);
        j.summary = Some(summed_up(repo, &head, &j.job, summary));
    }
    Ok(())
}

/// A run's verdict is in (mf-3mx): its held signed files are published (passed) or dropped, and an
/// older main run pending on this one takes its outcome, and so on down.
pub(crate) fn concluded(forge: &Forge, repo_name: &str, repo: &Path, note: &CiNote) {
    if matches!(note.status.as_str(), "queued" | "running" | "pending") {
        return;
    }
    if note.git_ref != MAIN {
        // The branch's owner hears its CI result once per current head (mf-wbi.3), and a green
        // head with no verdict becomes a review request itself when the repo has reviewers.
        crate::wake::ci_finished(&forge.root, repo_name, &note.git_ref, note);
        if note.status == "pass"
            && let Err(e) = forge.auto_request_review(repo_name, &note.git_ref, &note.sha)
        {
            eprintln!("mf ci: {repo_name}@{}: requesting review for its green head: {e:#}", &note.sha[..12.min(note.sha.len())]);
        }
    }
    release_held(forge, repo_name, repo, note);
    crate::wake::coordinator::settled(&forge.root, repo_name, note);
    let Ok(c) = crate::store::open(&forge.root.dir) else { return };
    let Ok(rows) = crate::store::remote_superseded_by(&c, repo_name, &note.sha[..12.min(note.sha.len())]) else { return };
    for r in rows {
        let Ok(Some(mut dep)) = forge.ci_note(repo, &r.sha) else { continue };
        if dep.status != "pending" || dep.run as i64 != r.run {
            continue;
        }
        if let Err(e) = settle_pending(forge, repo_name, repo, &mut dep) {
            eprintln!("mf ci: {repo_name}@{}: settling its pending jobs: {e:#}", &r.sha[..12]);
            continue;
        }
        // The one "pass" written before its held publish (mf-6k3t): the run is over, so there is
        // nothing to hold back. A consumer still waits for the files to be released
        // (signed_publish_ready), and a publish given up on turns this pass into the error
        // (release_held, through `concluded`).
        let (status, summary) = verdict(&dep, &continue_on_error_jobs(repo, &r.sha, &dep.git_ref));
        dep.status = status.into();
        dep.summary = Some(summary);
        if let Err(e) = crate::forge::InProcess::new(forge).post_result(repo_name, &dep) {
            eprintln!("mf ci: {repo_name}@{}: {e:?}", &r.sha[..12]);
            continue;
        }
        eprintln!("mf ci: {repo_name}@{}: run {} took {}'s outcome: {status}", &r.sha[..12], dep.run, &note.sha[..12]);
        concluded(forge, repo_name, repo, &dep);
    }
}

/// Scheduled workflows (`on: schedule`, Wicket 2026-12-04: the full suite nightly): every ten
/// seconds each repo's main's crons are read, and one that matches this minute (UTC) queues one
/// run of its workflows on main's head, once per minute however often it is looked at.
pub fn spawn_scheduler(forge: Arc<Forge>) {
    std::thread::spawn(move || loop {
        if let Err(e) = fire_schedules(&forge, chrono::Utc::now()) {
            eprintln!("mf ci: schedules: {e:#}");
        }
        // A red main's follow-up, an hour on, when no one has claimed it (Alex, 2026-12-06).
        crate::wake::main_followups(&forge.root);
        // A canary on each node CI is avoiding, every ten minutes (mf-30k): one that passes there
        // takes the node back into CI, and no one has to put it back by hand. Its own thread: a
        // canary box can take a minute, and the schedules this loop fires must not wait for it.
        // Runs nobody needs any more (mf-b5a).
        crate::serve_lock::as_leader(|| {
            cancel_unneeded(&forge);
        });
        match crate::ci_nodes::due(&forge.root.dir, chrono::Utc::now().timestamp()) {
            Ok(true) => {
                let forge = forge.clone();
                std::thread::spawn(move || {
                    if let Err(e) = crate::ci_nodes::canary_suspects(&forge) {
                        eprintln!("mf ci: canaries: {e:#}");
                    }
                });
            }
            Ok(false) => {}
            Err(e) => eprintln!("mf ci: canaries: {e:#}"),
        }
        std::thread::sleep(Duration::from_secs(10));
    });
}

/// Queues the runs the schedules on each repo's main name for `t`'s minute (see `spawn_scheduler`):
/// how many it queued.
pub fn fire_schedules(forge: &Forge, t: chrono::DateTime<chrono::Utc>) -> Result<usize> {
    let minute = t.format("%Y-%m-%dT%H:%MZ").to_string();
    let c = crate::store::open(&forge.root.dir)?;
    let mut queued = 0;
    for name in forge.live_repos().map_err(|e| anyhow::anyhow!("{e:?}"))? {
        let Ok(repo) = forge.repo(&name) else { continue };
        let Some(main) = git::resolve(&repo, MAIN)? else { continue };
        let Ok(files) = workflow_files(&repo, &main) else { continue };
        let mut fired: Vec<String> = vec![];
        for (stem, cron) in workflow::schedules(&files) {
            let matches = match workflow::cron_matches(&cron, t) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("mf ci: {name}: schedule {stem}: {e:#}");
                    false
                }
            };
            if !fired.contains(&stem) && matches && crate::store::schedule_fire(&c, &name, &stem, &minute)? {
                fired.push(stem);
            }
        }
        if fired.is_empty() {
            continue;
        }
        eprintln!("mf ci: {name}@{}: scheduled {} for {minute}", &main[..12], fired.join(", "));
        let job = Job { repo: name, git_ref: MAIN.into(), sha: main, pushed_by: "schedule".into(), on_behalf_of: None, scheduled: fired, candidate: None };
        crate::forge::enqueue(forge, &job)?;
        queued += 1;
    }
    Ok(queued)
}

/// Why a runner job of an older main commit didn't run: a newer one's runs it.
pub const SUPERSEDED: &str = "skipped: superseded by a newer main commit";

/// Waits for runner job `id` to end (mf-chb.9): its outcome; or mf ends it when no runner takes
/// it, its runner goes quiet, or it runs past its time. A runner's last beat counts as no
/// earlier than `quiet_from` (a time): a run adopted after a restart (mf-7b2.24) gives its runner
/// time to beat again.
pub(crate) fn await_remote(c: &rusqlite::Connection, id: i64, profile_name: &str, timeout: Duration, quiet_from: i64) -> Result<Outcome> {
    let t0 = Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(if cfg!(test) { 0 } else { 2 }).max(Duration::from_millis(200)));
        let j = crate::store::remote_get(c, id)?.context("its runner job vanished from mf.db")?;
        if j.state == "claimed" {
            box_started_now();
        }
        let now = chrono::Utc::now().timestamp();
        match j.state.as_str() {
            "done" => {
                if let Some(why) = j.why {
                    bail!("{why}");
                }
                return Ok(match j.timed_out {
                    Some(true) => Outcome::TimedOut,
                    _ => Outcome::Exited(j.exit_code.unwrap_or(-1) as i32),
                });
            }
            "queued" if t0.elapsed() > REMOTE_QUEUE_MAX => {
                let why = format!("no runner of profile {profile_name} took it in {}h", REMOTE_QUEUE_MAX.as_secs() / 3600);
                crate::store::remote_end(c, id, &why)?;
                bail!("{why}");
            }
            "claimed" => {
                // Ended only if its claim is still the one looked at: one handed back to its
                // runner meanwhile (mf-g9fu) starts its window again, and is looked at again.
                if now - j.beat.unwrap_or(now).max(quiet_from) > REMOTE_QUIET_MAX {
                    let why = format!("its runner ({}) stopped answering", j.claimed_by.as_deref().unwrap_or_default());
                    if crate::store::remote_end_if(c, id, &why, j.claimed_at, Some(j.beat))? {
                        bail!("{why}");
                    }
                    continue;
                }
                if now - j.claimed_at.unwrap_or(now) > timeout.as_secs() as i64 + REMOTE_QUIET_MAX {
                    if crate::store::remote_end_if(c, id, "ran past its time", j.claimed_at, None)? {
                        return Ok(Outcome::TimedOut);
                    }
                    continue;
                }
            }
            _ => {}
        }
    }
}

/// Where CI's annotations live (mf-pvx.2): one note per commit, `{ "<wf>/<job>": { run, annotations } }`.
/// Per job: annotations kept, and the longest a title and a message may be.
pub const ANNOTATIONS_MAX: usize = 200;
pub(crate) const TITLE_MAX: usize = 200;
const MESSAGE_MAX: usize = 8 << 10;

/// The most of `$MF_OUT/annotations.jsonl` read (mf-ni4): enough for the 200 kept annotations at
/// MESSAGE_MAX plus JSON overhead. A larger file is cut and named, not loaded whole.
const ANNOTATIONS_READ_MAX: u64 = 4 << 20;
/// The most of one JUnit report read (mf-ni4): a bigger file is named and skipped.
const JUNIT_READ_MAX: u64 = 8 << 20;

/// The first `max` bytes of a file as text, and whether it had more (mf-ni4).
fn read_capped(path: &Path, max: u64) -> std::io::Result<(String, bool)> {
    use std::io::Read as _;
    let f = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    f.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    let over = bytes.len() as u64 > max;
    if over {
        bytes.truncate(max as usize);
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), over))
}

/// The annotations a job left in `$MF_OUT/annotations.jsonl`, checked, and what was wrong with
/// the rest (for its log). One JSON object per line: `level` (error, warning or notice),
/// `message` (Markdown), and optionally `gate`, `file`, `line` and `title` (plain text).
#[cfg(test)]
pub fn job_annotations(log_path: &Path) -> (Vec<serde_json::Value>, Vec<String>) {
    let r = job_report(log_path);
    (r.annotations, r.wrong)
}

/// As `job_annotations`, also returning the tests that passed only on a retry (mf-wqy.1): they
/// are warnings on a passing job, not failure annotations.
#[cfg(test)]
pub fn job_annotations_with_warnings(log_path: &Path) -> (Vec<serde_json::Value>, Vec<JobWarning>, Vec<String>) {
    let r = job_report(log_path);
    (r.annotations, r.warnings, r.wrong)
}

/// A test's classname and name, as kept for passing and newly quarantined tests (mf-wqy.2).
pub type TestId = (Option<String>, String);

/// A failed JUnit testcase (mf-wqy.2), kept apart from its failure annotation so CI can decide
/// whether it is quarantined on this repo.
#[derive(Debug, Clone, PartialEq)]
pub struct FailedTest {
    pub test: String,
    /// The JUnit classname (nextest's binary/crate), so same-named tests in other binaries
    /// don't share a quarantine (mf-wqy.2 review).
    pub classname: Option<String>,
    pub file: Option<String>,
    pub line: Option<u64>,
}

/// A job's report files: its annotations, flaky-test warnings, failed tests, tests that passed,
/// and what was wrong reading them.
#[derive(Debug, Default)]
pub struct JobReport {
    pub annotations: Vec<serde_json::Value>,
    pub warnings: Vec<JobWarning>,
    pub failed: Vec<FailedTest>,
    pub passed: Vec<TestId>,
    /// The JUnit testsuite `tests=` total, when the report names one (mf-wqy.2 review).
    pub tests_run: Option<u64>,
    pub wrong: Vec<String>,
}

pub fn job_report(log_path: &Path) -> JobReport {
    let mut r = JobReport::default();
    if let Ok((text, over)) = read_capped(&out_dir(log_path).join("annotations.jsonl"), ANNOTATIONS_READ_MAX) {
        if over {
            r.wrong.push(format!(
                "annotations.jsonl: over {} MiB, only the first {} MiB is read (mf-ni4)",
                ANNOTATIONS_READ_MAX >> 20,
                ANNOTATIONS_READ_MAX >> 20
            ));
        }
        for (i, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
            let n = i + 1;
            if r.annotations.len() == ANNOTATIONS_MAX {
                r.wrong.push(format!("more than {ANNOTATIONS_MAX}: the rest from line {n} are dropped"));
                break;
            }
            match check_annotation(line) {
                Ok(a) => r.annotations.push(a),
                Err(e) => r.wrong.push(format!("line {n}: {e}")),
            }
        }
    }
    // A job's JUnit report becomes annotations itself (mf-i1t), so no per-repo script has to;
    // its tests passed only on retry become warnings (mf-wqy.1), and its failed/passed testcases
    // are kept for quarantine (mf-wqy.2).
    let parts = junit_annotations_and_warnings(log_path);
    r.wrong.extend(parts.wrong);
    r.warnings = parts.warnings;
    r.failed = parts.failed;
    r.passed = parts.passed;
    r.tests_run = parts.tests_run;
    for a in parts.annotations {
        if r.annotations.len() == ANNOTATIONS_MAX {
            r.wrong.push(format!("more than {ANNOTATIONS_MAX}: the rest from junit.xml are dropped"));
            break;
        }
        r.annotations.push(a);
    }
    r
}

/// A job's JUnit report(s), as failure annotations (mf-i1t): each failed test says its name, the
/// file and line the report has, and the first lines of why. Reads `$MF_OUT/junit.xml` and any
/// `junit.xml` under `$MF_OUT` (nextest, cargo2junit, any JUnit writer), and names what it can't.
#[cfg(test)]
fn junit_annotations(log_path: &Path) -> (Vec<serde_json::Value>, Vec<String>) {
    let r = job_report(log_path);
    (r.annotations, r.wrong)
}

struct JunitParts {
    annotations: Vec<serde_json::Value>,
    warnings: Vec<JobWarning>,
    failed: Vec<FailedTest>,
    passed: Vec<TestId>,
    tests_run: Option<u64>,
    wrong: Vec<String>,
}

fn junit_annotations_and_warnings(log_path: &Path) -> JunitParts {
    let mut parts = JunitParts { annotations: vec![], warnings: vec![], failed: vec![], passed: vec![], tests_run: None, wrong: vec![] };
    let mut files = vec![];
    junit_files(&out_dir(log_path), 0, &mut files);
    for path in files.into_iter().take(8) {
        let too_big = std::fs::metadata(&path).map(|m| m.len() > JUNIT_READ_MAX).unwrap_or(false);
        if too_big {
            parts.wrong.push(format!("{}: over {} MiB, skipped (mf-ni4)", path.display(), JUNIT_READ_MAX >> 20));
            continue;
        }
        let (text, over) = match read_capped(&path, JUNIT_READ_MAX) {
            Ok(v) => v,
            Err(e) => {
                parts.wrong.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        if over {
            parts.wrong.push(format!("{}: over {} MiB, skipped (mf-ni4)", path.display(), JUNIT_READ_MAX >> 20));
            continue;
        }
        match junit_report(&text) {
            Ok(mut r) => {
                parts.annotations.append(&mut r.annotations);
                parts.warnings.append(&mut r.warnings);
                parts.failed.append(&mut r.failed);
                parts.passed.append(&mut r.passed);
                parts.tests_run = match (parts.tests_run, r.tests_run) {
                    (Some(a), Some(b)) => Some(a.saturating_add(b)),
                    (a, b) => a.or(b),
                };
            }
            Err(e) => parts.wrong.push(format!("{}: {e}", path.display())),
        }
    }
    parts
}

fn junit_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 3 || out.len() >= 8 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            junit_files(&p, depth + 1, out);
        } else if p.file_name().and_then(|n| n.to_str()) == Some("junit.xml") {
            out.push(p);
        }
    }
}

/// One JUnit document's failed testcases as annotations, its passed-on-retry testcases as
/// warnings (mf-wqy.1), and its failed and passed test names for quarantine (mf-wqy.2). A tiny
/// XML reader: testcase/failure/flakyFailure tags, attributes, and the text between them
/// (reports are machine-written, not arbitrary HTML).
struct JunitReport {
    annotations: Vec<serde_json::Value>,
    warnings: Vec<JobWarning>,
    failed: Vec<FailedTest>,
    passed: Vec<TestId>,
    tests_run: Option<u64>,
}

fn junit_report(text: &str) -> std::result::Result<JunitReport, String> {
    let mut out = vec![];
    let mut warnings = vec![];
    let mut failed = vec![];
    let mut passed = vec![];
    let tests_run = junit_tests_run(text);
    let mut at = 0;
    while let Some(open) = text[at..].find("<testcase") {
        let start = at + open;
        let Some(gt) = text[start..].find('>').map(|n| start + n) else { break };
        let tag = &text[start..=gt];
        let attrs = xml_attrs(tag);
        let classname = attrs.get("classname").cloned().filter(|c| !c.is_empty());
        if tag.ends_with("/>") {
            if let Some(name) = attrs.get("name") {
                passed.push((classname, name.clone()));
            }
            at = gt + 1;
            continue;
        }
        let Some(close) = text[gt..].find("</testcase>").map(|n| gt + n) else { break };
        let body = &text[gt + 1..close];
        let test_name = attrs.get("name").cloned().unwrap_or_else(|| "a test".into());
        {
            if let Some((tag_start, kind)) = ["failure", "error"].iter().filter_map(|k| {
                body.find(&format!("<{k}")).map(|n| (n, *k))
            }).min_by_key(|(n, _)| *n) {
                let fstart = gt + 1 + tag_start;
                let fgt = text[fstart..].find('>').map(|n| fstart + n).unwrap_or(text.len() - 1);
                let ftag = &text[fstart..=fgt];
                let fattrs = xml_attrs(ftag);
                let fbody = if ftag.ends_with("/>") { "" } else {
                    text[fgt + 1..].find(&format!("</{kind}>")).map(|n| &text[fgt + 1..fgt + 1 + n]).unwrap_or("")
                };
                let cleaned = xml_text(fbody);
                let name = test_name;
                let label = test_label(classname.as_deref(), &name);
                let mut file = attrs.get("file").cloned().filter(|f| !f.starts_with('/') && !f.split('/').any(|p| p == ".."));
                let mut line = attrs.get("line").and_then(|l| match l.parse::<u64>() {
                    Ok(n) if n >= 1 => Some(n),
                    _ => None,
                });
                if (file.is_none() || line.is_none())
                    && let Some((f, l)) = file_line(&cleaned)
                {
                    file.get_or_insert(f);
                    line.get_or_insert(l);
                }
                let first = cleaned.lines().map(str::trim).filter(|l| !l.is_empty()).take(5).collect::<Vec<_>>().join("\n");
                let why = if first.is_empty() { fattrs.get("message").cloned().unwrap_or_else(|| format!("the test {kind}")) } else { first };
                let place = match (&file, line) {
                    (Some(f), Some(l)) => format!(" at {f}:{l}"),
                    (Some(f), None) => format!(" at {f}"),
                    _ => String::new(),
                };
                let mut a = serde_json::json!({
                    "level": "error",
                    "gate": "tests",
                    "title": format!("test {label} failed"),
                    "message": format!("test {label} failed{place}: {}", why.chars().take(1000).collect::<String>()),
                });
                if let Some(f) = &file { a["file"] = serde_json::json!(f); }
                if let Some(l) = line { a["line"] = serde_json::json!(l); }
                out.push(a);
                failed.push(FailedTest { test: name, classname: classname.clone(), file, line });
            } else {
                // Nextest writes a <flakyFailure> for each failed attempt of a test that later
                // passed; a testcase with that and no failure/error is a warning, not a failure.
                let retries = body.matches("<flakyFailure").count();
                if retries > 0 {
                    let cleaned = xml_text(body);
                    let test = test_name;
                    let mut file = attrs.get("file").cloned().filter(|f| !f.starts_with('/') && !f.split('/').any(|p| p == ".."));
                    let mut line = attrs.get("line").and_then(|l| match l.parse::<u64>() {
                        Ok(n) if n >= 1 => Some(n),
                        _ => None,
                    });
                    if (file.is_none() || line.is_none())
                        && let Some((f, l)) = file_line(&cleaned)
                    {
                        file.get_or_insert(f);
                        line.get_or_insert(l);
                    }
                    warnings.push(JobWarning { kind: "flaky".into(), test, classname, file, line, retries: retries as u64, count: None });
                } else if !body.contains("<skipped") {
                    passed.push((classname, test_name));
                }
            }
        }
        at = close + "</testcase>".len();
    }
    Ok(JunitReport { annotations: out, warnings, failed, passed, tests_run })
}

/// A JUnit report's total test count, from `<testsuite tests="N">` elements (or the root
/// `<testsuites tests="N">` when no suite carries one). None when the report doesn't say.
fn junit_tests_run(text: &str) -> Option<u64> {
    let attr = |tag: &str| xml_attrs(tag).get("tests").and_then(|n| n.parse::<u64>().ok());
    let mut sum = 0u64;
    let mut found = false;
    let mut at = 0;
    while let Some(i) = text[at..].find("<testsuite") {
        let start = at + i;
        let after = start + "<testsuite".len();
        if !matches!(text.as_bytes().get(after), Some(b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'/')) {
            at = after;
            continue;
        }
        let gt = text[start..].find('>').map(|n| start + n)?;
        if let Some(n) = attr(&text[start..=gt]) {
            sum = sum.saturating_add(n);
            found = true;
        }
        at = gt + 1;
    }
    if found {
        return Some(sum);
    }
    let start = text.find("<testsuites")?;
    let gt = text[start..].find('>').map(|n| start + n)?;
    attr(&text[start..=gt])
}

/// A test's human key: its classname (if any) and name, as the list and messages show it.
pub(crate) fn test_label(classname: Option<&str>, test: &str) -> String {
    match classname.filter(|c| !c.is_empty()) {
        Some(c) if !test.starts_with(&format!("{c}::")) => format!("{c}::{test}"),
        _ => test.to_string(),
    }
}

fn xml_attrs(tag: &str) -> std::collections::HashMap<String, String> {
    let mut m = std::collections::HashMap::new();
    let b = tag.as_bytes();
    let mut i = tag.find(char::is_whitespace).unwrap_or(tag.len());
    while i < b.len() {
        while i < b.len() && (b[i] as char).is_whitespace() { i += 1; }
        let ks = i;
        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'-' || b[i] == b':') { i += 1; }
        if i == ks { i += 1; continue; }
        let key = tag[ks..i].to_string();
        while i < b.len() && (b[i] as char).is_whitespace() { i += 1; }
        if i >= b.len() || b[i] != b'=' { continue; }
        i += 1;
        while i < b.len() && (b[i] as char).is_whitespace() { i += 1; }
        if i >= b.len() || (b[i] != b'"' && b[i] != b'\'') { continue; }
        let quote = b[i]; i += 1;
        let vs = i;
        while i < b.len() && b[i] != quote { i += 1; }
        m.insert(key, xml_unescape(&tag[vs..i]));
        i += 1;
    }
    m
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// The text of an XML fragment with its tags removed, for a failure's first lines.
fn xml_text(s: &str) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < s.len() {
        if s[i..].starts_with('<')
            && let Some(n) = s[i..].find('>')
        {
            i += n + 1;
            continue;
        }
        let next = s[i..].find('<').map(|n| i + n).unwrap_or(s.len());
        out.push_str(&s[i..next]);
        i = next;
    }
    xml_unescape(&out)
}

/// `file.rs:42` in a failure's text, when the report has no file attributes.
fn file_line(text: &str) -> Option<(String, u64)> {
    for word in text.split(|c: char| c.is_whitespace() || "()[]{}\"',;`".contains(c)) {
        for (i, _) in word.match_indices(':') {
            let f = &word[..i];
            let digits: String = word[i + 1..].chars().take_while(char::is_ascii_digit).collect();
            let Ok(n) = digits.parse::<u64>() else { continue };
            let f = f.trim_start_matches("./");
            if n >= 1 && f.contains('.') && !f.starts_with('/') && !f.split('/').any(|p| p == "..") {
                return Some((f.to_string(), n));
            }
        }
    }
    None
}

pub(crate) fn check_annotation(line: &str) -> std::result::Result<serde_json::Value, String> {
    let v: serde_json::Value = serde_json::from_str(line).map_err(|e| format!("not JSON ({e})"))?;
    let o = v.as_object().ok_or("not a JSON object")?;
    let s = |k: &str| -> std::result::Result<Option<String>, String> {
        match o.get(k) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(format!("{k} must be a string")),
        }
    };
    let level = s("level")?.ok_or("no level")?;
    if !["error", "warning", "notice"].contains(&level.as_str()) {
        return Err(format!("level {level:?}: error, warning or notice"));
    }
    let message = s("message")?.ok_or("no message")?;
    if message.len() > MESSAGE_MAX {
        return Err(format!("message over {} KiB", MESSAGE_MAX >> 10));
    }
    let title = s("title")?;
    if let Some(t) = &title
        && (t.chars().count() > TITLE_MAX || t.chars().any(char::is_control))
    {
        return Err(format!("title: one line of at most {TITLE_MAX} characters"));
    }
    let gate = s("gate")?;
    if gate.as_ref().is_some_and(|g| g.len() > 64 || !g.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))) {
        return Err("gate: at most 64 letters, digits, '-', '_', '.' or '/'".into());
    }
    let file = s("file")?;
    if let Some(f) = &file
        && (f.len() > 1024 || f.starts_with('/') || f.split('/').any(|p| p == "..") || f.chars().any(char::is_control))
    {
        return Err("file: a path in the checkout".into());
    }
    let line_no = match o.get("line") {
        None | Some(serde_json::Value::Null) => None,
        Some(l) => Some(l.as_u64().filter(|n| *n >= 1).ok_or("line: a number from 1")?),
    };
    let mut out = serde_json::json!({ "level": level, "message": message });
    for (k, v) in [("gate", gate), ("file", file), ("title", title)] {
        if let Some(v) = v {
            out[k] = serde_json::json!(v);
        }
    }
    if let Some(l) = line_no {
        out["line"] = serde_json::json!(l);
    }
    Ok(out)
}

/// Where a job's $MF_OUT is kept: beside its log, `<run>-<job>.out/`.
pub fn out_dir(log_path: &Path) -> PathBuf {
    log_path.with_extension("out")
}

/// Beside a job's log, what mf said of its $MF_OUT when it kept none of it (mf-c2uj): the job's
/// verdict adds it to its summary, so `mf ci status` says so, not only the log.
fn out_note(log_path: &Path) -> PathBuf {
    log_path.with_extension("out-note")
}

/// Say in the log why bubblewrap may have failed this job, only when the check after its failure
/// is sure it can't make a sandbox here; returns the hint for the summary, in memory only (a file
/// beside the log would outlive an interrupted job's reused log path and poison a later failure).
fn note_bwrap_failed(log_path: &Path) -> Option<String> {
    let check = crate::ci_settings::bwrap_check();
    let hint = crate::ci_settings::bwrap_failed_hint(&check)?;
    append_log_best_effort(log_path, &format!("\nmicroforge: {hint}\n"));
    Some(hint)
}

fn sandbox_start_context(sandbox: &Sandbox) -> &'static str {
    match sandbox {
        Sandbox::Bwrap => "starting the job with bubblewrap",
        Sandbox::Wicket(_) => "starting the job's box (is wicket installed, and mf's user a wicket operator?)",
        Sandbox::None => "starting the job with bash (sandbox = \"none\")",
        Sandbox::Off => "starting the job (CI is off on this server)",
        Sandbox::Spawn(_) => "starting the job's box through the wicket gateway",
    }
}

/// Say in the job's log what came of its $MF_OUT; when nothing was kept, in its summary too.
pub(crate) fn log_out(log_path: &Path, kept: Result<OutKept>) {
    let nothing = matches!(kept, Ok(OutKept::Dropped(_) | OutKept::Hollow | OutKept::NotSent) | Err(_));
    let line = match kept {
        Ok(k) => k.say(),
        Err(e) => Some(format!("microforge: $MF_OUT: kept nothing: {e:#}")),
    };
    if let Some(l) = line {
        append_log_best_effort(log_path, &format!("\n{l}\n"));
        if nothing && let Err(e) = std::fs::write(out_note(log_path), l.trim_start_matches("microforge: ")) {
            eprintln!("mf ci: {}: noting its $MF_OUT for its summary: {e}", log_path.display());
        }
    }
}

/// The note `log_out` left for a job's summary, taken (so a later attempt doesn't inherit it).
fn take_out_note(log_path: &Path) -> Option<String> {
    let p = out_note(log_path);
    let note = std::fs::read_to_string(&p).ok()?;
    remove_file_best_effort(&p);
    Some(note.chars().take(300).collect())
}

/// A spawned box's script, with $MF_OUT (mf-pvx.1): an empty directory for the job, sent to mf's
/// feed after the job, whatever its status.
fn with_out_upload(prelude: &str, dir: &str) -> String {
    let setup = format!("mkdir -p {dir}/out && export MF_OUT={dir}/out\n");
    let retry = if prelude.contains("mf_upload() {") { String::new() } else { upload_retry_fn(dir) };
    let send = format!(
        // Even an empty $MF_OUT is sent (mf-c2uj): mf then knows one that never came failed.
        r#"if [ -d {dir}/out ]; then
  if tar -C {dir}/out -cf {dir}/.mf-out.tar .; then
{retry}
    mf_upload '$MF_OUT' {dir}/.mf-out.tar /out "${{MF_JOB_TIMEOUT_S:-300}}" || \
      echo "microforge: sending \$MF_OUT to mf failed after ${{mf_upload_elapsed}}s: ${{mf_upload_why}}" >&2
  else
    echo "microforge: packing \$MF_OUT failed" >&2
  fi
fi
"#,
        retry = retry
    );
    let exec = format!("exec bash {dir}/job.sh\n");
    let run = format!("bash {dir}/job.sh\ncode=$?\n");
    let exit = "exit \"$code\"\n";
    let out = if let Some(head) = prelude.strip_suffix(&exec) {
        format!("{head}{setup}{run}{send}{exit}")
    } else {
        // The publishing form: the job's run, then what it publishes, then its exit.
        match (prelude.split_once(&run), prelude.strip_suffix(exit)) {
            (Some((head, _)), Some(body)) => {
                let rest = &body[head.len() + run.len()..];
                format!("{head}{setup}{run}{rest}{send}{exit}")
            }
            _ => return prelude.to_string(),
        }
    };
    with_upload_clock(out)
}

/// The file a fetch box's crates come back in, in the job's box directory (and so its payload).
pub use crate::ci_spawn::FETCHED;

/// How many passed fetches' archives the data root keeps (mf-3i7): later runs' jobs use them
/// instead of fetching again. The oldest goes when a new one is kept.
pub const FETCH_KEEP: usize = 6;

/// The npm versions whose fetch of a git dependency mf has tried, with the test
/// a_git_dependencys_npmrc_runs_nothing_in_the_fetch_box (mf-zumk): another may run a dependency's
/// code whatever it is told, so it fetches none.
const NPM_TRIED: &[&str] = &["11.20.0"];

/// Whether a dependency spec is surely the registry's (a version, a range, a tag or an `npm:`
/// alias) or a local one, however npm reads it. npm has many spellings for git and for tarballs at
/// a URL (`public/a#sha`, `git@github.com:public/a.git`, `GitHub:public/a`), so this names what is
/// harmless, not what is not (mf-zumk).
fn registry_spec(s: &str) -> bool {
    ["npm:", "file:", "workspace:"].iter().any(|p| s.starts_with(p)) || !s.contains(['/', ':'])
}

/// The first spec under `v` (a map of dependencies, or package.json's nested `overrides`) that
/// isn't surely the registry's, by where it is.
fn outside_specs(at: &str, v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) if registry_spec(s) => None,
        serde_json::Value::Object(o) => o.iter().find_map(|(k, v)| outside_specs(&format!("{at}.{k}"), v)),
        _ => Some(format!("{at} is {v}")),
    }
}

/// The first of an entry's `maps` of dependencies with a spec that isn't surely the registry's.
fn outside_maps(at: &str, e: &serde_json::Map<String, serde_json::Value>, maps: &[&str]) -> Option<String> {
    maps.iter().find_map(|m| e.get(*m).and_then(|v| outside_specs(&format!("{at}{m}"), v)))
}

/// The first of a lockfile's entries (`tree`: the old `dependencies` tree, else `packages`) that
/// isn't surely from the registry.
fn outside_entries(at: &str, v: &serde_json::Value, tree: bool) -> Option<String> {
    let Some(entries) = v.as_object() else { return Some(format!("{at} isn't an object")) };
    entries.iter().find_map(|(name, v)| {
        let at = format!("{at}.{name:?}");
        let Some(e) = v.as_object() else { return Some(format!("{at} isn't an object")) };
        // A workspace's link: a path, whose own entry is looked at too.
        let link = e.get("link").and_then(serde_json::Value::as_bool) == Some(true);
        if let Some(r) = e.get("resolved")
            && !r.as_str().is_some_and(|r| r.starts_with("https://registry.npmjs.org/") || r.starts_with("file:") || (link && !r.contains(':')))
        {
            return Some(format!("{at}.resolved is {r}"));
        }
        if let Some(found) = e.get("version").and_then(|v| outside_specs(&format!("{at}.version"), v)) {
            return Some(found);
        }
        let at = format!("{at}.");
        if tree {
            outside_maps(&at, e, &["requires"]).or_else(|| e.get("dependencies").and_then(|d| outside_entries(&format!("{at}dependencies"), d, true)))
        } else {
            outside_maps(&at, e, &NPM_DEPS)
        }
    })
}

/// The maps of dependencies a package.json, or a lockfile's `packages` entry, lists.
const NPM_DEPS: [&str; 4] = ["dependencies", "devDependencies", "optionalDependencies", "peerDependencies"];

/// The first thing in a package.json or package-lock.json that isn't surely from the registry
/// (mf-zumk), or why it couldn't be read: what may be a git dependency, which npm fetches, and
/// prepares with a second npm.
fn outside_registry(name: &str, body: &[u8]) -> Option<String> {
    let v: serde_json::Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => return Some(format!("it can't be read as JSON ({e})")),
    };
    let Some(top) = v.as_object() else { return Some("it isn't a JSON object".into()) };
    if name == "package.json" {
        // npm ci asks for one the lockfile lacks before it says the two don't match.
        outside_maps("", top, &NPM_DEPS).or_else(|| outside_maps("", top, &["overrides"]))
    } else {
        top.get("packages")
            .and_then(|p| outside_entries("packages", p, false))
            .or_else(|| top.get("dependencies").and_then(|d| outside_entries("dependencies", d, true)))
    }
}

/// What a fetch box's payload was made of: how many lockfiles it will fetch, and a digest of
/// every lockfile it packed, by path and contents, which keys the fetch (mf-3i7).
struct FetchPayload {
    locks: usize,
    /// Whether a package.json or package-lock.json names a dependency that isn't surely from the
    /// registry, such as a git one (mf-zumk).
    git_deps: bool,
    digest: Vec<u8>,
    /// The settings the box doesn't get, each as `file: name`.
    left_out: Vec<String>,
}

/// What a fetch's result depends on (mf-3i7), so jobs needing the same one share it: a sha256 of
/// the lockfiles' paths and contents, the image its box runs (whose cargo and npm decide what it
/// downloads), and the fetch settings that change what is fetched.
fn fetch_key(p: &FetchPayload, profile: &Profile, f: &ci_spawn::Fetch) -> String {
    use sha2::Digest;
    fn field(h: &mut sha2::Sha256, what: &str, v: &[u8]) {
        h.update(what.as_bytes());
        h.update([0]);
        h.update((v.len() as u64).to_be_bytes());
        h.update(v);
    }
    let mut h = sha2::Sha256::new();
    // Changed when what a fetch box holds or does changes, so that no archive an earlier one made
    // is used again (v3); the old ones go as new ones take their places (FETCH_KEEP).
    h.update(b"mf-fetch-v3\0");
    field(&mut h, "lockfiles", &p.digest);
    field(&mut h, "image", profile.boxed.image.as_deref().unwrap_or_default().as_bytes());
    // Its reach decides what it can download, its seed what it must, and its skip what it leaves out.
    field(&mut h, "reach", f.reach.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n").as_bytes());
    field(&mut h, "seed", f.seed.to_string_lossy().as_bytes());
    field(&mut h, "skip", f.skip.join("\n").as_bytes());
    hex::encode(h.finalize())
}

/// The most a file the fetch box gets may hold (mf-eqj8): a manifest, lockfile or config file
/// past it is refused, not read.
const PAYLOAD_FILE_MAX: u64 = 1 << 20;

/// A file of the fetch box's payload, from git's objects (mf-eqj8): only a regular file's
/// (mode 100644 or 100755), and at most PAYLOAD_FILE_MAX bytes, its size asked before it's read.
fn payload_blob(work: &Path, rel: &str, mode: &str, oid: &str) -> Result<Vec<u8>> {
    if !matches!(mode, "100644" | "100755") {
        bail!("{rel}: the fetch takes only regular files from git, and this one's mode is {mode}");
    }
    let git = |args: &[&str]| -> Result<Vec<u8>> {
        let out = Command::new("git").arg("-C").arg(work).args(args).output().with_context(|| format!("reading {rel} from git"))?;
        if !out.status.success() {
            bail!("reading {rel} from git: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(out.stdout)
    };
    let size: u64 = String::from_utf8_lossy(&git(&["cat-file", "-s", oid])?).trim().parse().with_context(|| format!("{rel}: git's size for {oid}"))?;
    if size > PAYLOAD_FILE_MAX {
        bail!("{rel}: {size} bytes, more than the fetch takes from one file ({PAYLOAD_FILE_MAX})");
    }
    git(&["cat-file", "blob", oid])
}

/// `f` as `job`'s fetch box gets it (mf-di0v): a package.json that lists the jobs installing from
/// its lockfile (`"microforge": {"fetchJobs": ["ci/test"]}`) has that lockfile skipped for every
/// other job, so a registry that fails can't stop a job that needs nothing from it.
fn fetch_for_job(work: &Path, f: &ci_spawn::Fetch, job: &str) -> Result<ci_spawn::Fetch> {
    let out = Command::new("git").arg("-C").arg(work).args(["ls-files", "-s", "-z"]).output().context("listing the checkout")?;
    if !out.status.success() {
        bail!("git ls-files: {}", String::from_utf8_lossy(&out.stderr));
    }
    let mut f = f.clone();
    for entry in out.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let entry = String::from_utf8_lossy(entry);
        let Some((meta, rel)) = entry.split_once('\t') else { bail!("git ls-files -s: an entry without a path: {entry}") };
        if rel.rsplit('/').next() != Some("package.json") || rel.split('/').any(|p| matches!(p, "target" | "node_modules")) {
            continue;
        }
        let mut meta = meta.split(' ');
        let (mode, oid) = (meta.next().unwrap_or_default(), meta.next().unwrap_or_default());
        // One that isn't JSON declares nothing: its lockfile is fetched, and npm says what's wrong.
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&payload_blob(work, rel, mode, oid)?) else { continue };
        let Some(jobs) = v.get("microforge").and_then(|m| m.get("fetchJobs")) else { continue };
        let jobs: Vec<String> = serde_json::from_value(jobs.clone()).with_context(|| format!("{rel}: microforge.fetchJobs isn't a list of job names"))?;
        if jobs.iter().any(|j| j == job) {
            continue;
        }
        let lock = format!("{}package-lock.json", &rel[..rel.len() - "package.json".len()]);
        // The fetch box's find reads a skip as a pattern.
        if lock.contains(['*', '?', '[', '\\']) {
            bail!("{rel}: microforge.fetchJobs can't be applied to a path with *, ?, [ or \\ in it");
        }
        f.skip.push(lock);
    }
    Ok(f)
}

/// The fetch box's own payload: every lockfile (but those under `skip`), every Cargo.toml, the
/// toolchain and cargo config files beside them as `fetch_settings` writes them, and an empty stand-in for every .rs file (cargo
/// reads a package's targets by their paths, never their contents, to fetch); and for npm
/// (mf-xxc), every package.json, package-lock.json and .npmrc. No other source.
fn fetch_payload(work: &Path, dir: &Path, f: &ci_spawn::Fetch) -> Result<FetchPayload> {
    use sha2::Digest;
    // The index's entries (mode, object, stage, path): what is copied is read from git's objects
    // (mf-eqj8), never from the checkout's files.
    let out = Command::new("git").arg("-C").arg(work).args(["ls-files", "-s", "-z"]).output().context("listing the checkout")?;
    if !out.status.success() {
        bail!("git ls-files: {}", String::from_utf8_lossy(&out.stderr));
    }
    let src = dir.join("src");
    let mut locks = 0;
    // The first dependency that may not be the registry's, by file and entry.
    let mut outside: Option<String> = None;
    let mut digest = sha2::Sha256::new();
    let mut left_out = Vec::new();
    for entry in out.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let entry = String::from_utf8_lossy(entry).to_string();
        let Some((meta, rel)) = entry.split_once('\t') else { bail!("git ls-files -s: an entry without a path: {entry}") };
        let rel = rel.to_string();
        let mut meta = meta.split(' ');
        let (mode, oid) = (meta.next().unwrap_or_default().to_string(), meta.next().unwrap_or_default().to_string());
        if rel.split('/').any(|p| p == "target") {
            continue;
        }
        let name = rel.rsplit('/').next().unwrap_or(&rel);
        if rel.split('/').any(|p| p == "node_modules") {
            continue;
        }
        let toolchain = matches!(name, "rust-toolchain" | "rust-toolchain.toml");
        let cargo_config = rel.rsplit('/').nth(1) == Some(".cargo") && matches!(name, "config" | "config.toml");
        let keep = matches!(name, "Cargo.toml" | "Cargo.lock" | "package.json" | "package-lock.json" | ".npmrc") || toolchain || cargo_config;
        let stub = rel.ends_with(".rs");
        if !keep && !stub {
            continue;
        }
        let to = src.join(&rel);
        std::fs::create_dir_all(to.parent().unwrap())?;
        if keep {
            let body = payload_blob(work, &rel, &mode, &oid)?;
            let taken = match () {
                _ if toolchain => Some(crate::fetch_settings::toolchain(&rel, &body)?),
                _ if cargo_config => Some(crate::fetch_settings::cargo_config(&rel, &body)?),
                _ => None,
            };
            match taken {
                Some(t) => {
                    left_out.extend(t.left_out.into_iter().map(|n| format!("{rel}: {n}")));
                    if let Some(b) = t.body {
                        std::fs::write(&to, b)?;
                    }
                }
                None => std::fs::write(&to, &body)?,
            }
            // What the fetch is keyed by (mf-3i7): every file the box gets but the empty .rs
            // stand-ins, its path and contents. The lockfiles decide most of what is fetched, but a
            // manifest, a toolchain file, cargo's config or an .npmrc (a registry, say) can too.
            digest.update(rel.as_bytes());
            digest.update([0]);
            digest.update(&body);
            digest.update([0]);
            let fetched = matches!(name, "Cargo.lock" | "package-lock.json") && !f.skip.iter().any(|s| rel.starts_with(s.as_str()));
            locks += usize::from(fetched);
            // Every package.json, skipped or not: a workspace's is read with the root's lockfile.
            if outside.is_none() && (name == "package.json" || fetched && name == "package-lock.json") {
                outside = outside_registry(name, &body).map(|found| format!("{rel}: {found}").chars().take(300).collect());
            }
        } else {
            std::fs::write(&to, "")?;
        }
    }
    let q = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    let skips: String = f.skip.iter().map(|s| format!(" -not -path {}", q(&format!("./{s}*")))).collect();
    let seed = q(&f.seed.to_string_lossy());
    let retry = upload_retry_fn("\"$MF_BOX\"");
    let fetch_timeout = f.timeout.as_secs().max(1);
    std::fs::write(dir.join("npm-guard.js"), include_str!("npm_guard.js"))?;
    std::fs::write(dir.join(".npm-outside"), outside.as_deref().unwrap_or_default())?;
    let tried = NPM_TRIED.join(" ");
    std::fs::write(
        dir.join("run.sh"),
        format!(
            r#"#!/bin/bash
# A fetch box (mf-wgx.10): the crates this checkout's lockfiles name that the image lacks.
set -eu
mf_job_start=$(date +%s)
export CARGO_HOME="$MF_BOX/.cargo" CARGO_NET_OFFLINE=false TMPDIR="$MF_BOX/.tmp"
mkdir -p "$CARGO_HOME/registry/cache" "$TMPDIR"
# Start from the image's registry: its crates linked (cargo then downloads only what's missing),
# its index copied.
if [ -d {seed}/cache ]; then
  for r in {seed}/cache/*/; do
    [ -d "$r" ] || continue
    n=$(basename "$r"); mkdir -p "$CARGO_HOME/registry/cache/$n"
    find "$r" -maxdepth 1 -type f -exec ln -s {{}} "$CARGO_HOME/registry/cache/$n/" \;
  done
fi
[ ! -d {seed}/index ] || cp -a {seed}/index "$CARGO_HOME/registry/"
touch "$MF_BOX/.since"; sleep 1
cd "$MF_BOX/src"
find . -name Cargo.lock -not -path '*/target/*'{skips} | sort | while read -r l; do
  echo "microforge: fetching for $l"
  RUSTC="$(command -v rustc)" RUSTC_WRAPPER= RUSTC_WORKSPACE_WRAPPER= GIT_ALLOW_PROTOCOL=https:http \
    cargo fetch --locked --manifest-path "$(dirname "$l")/Cargo.toml"
done
# npm (mf-xxc): each package-lock.json's packages into a cache of their own, scripts never run.
find . -name package-lock.json -not -path '*/node_modules/*'{skips} | sort > "$MF_BOX/.npm-locks"
if [ -s "$MF_BOX/.npm-locks" ]; then
  v=$(cd "$MF_BOX" && npm --version) || v=unknown
  echo "microforge: npm $v"
  # A git dependency is prepared by a second npm inside it (mf-zumk), and what that runs depends on
  # the npm: only one mf has tried fetches such a dependency. .npm-outside names the first
  # dependency mf, reading the manifests, isn't sure is the registry's or local.
  if [ -s "$MF_BOX/.npm-outside" ]; then
    case " {tried} " in
      *" $v "*) ;;
      *)
        echo "microforge: this npm is $v, and mf has tried a git dependency only with {tried}. $(cat "$MF_BOX/.npm-outside") may be one, and another npm could run its code while packages are fetched, so no npm package was fetched. In mf: run the test a_git_dependencys_npmrc_runs_nothing_in_the_fetch_box with this npm, and add it to NPM_TRIED (src/ci.rs)." >&2
        exit 1 ;;
    esac
  fi
  # What holds every npm from here, the ones inside it too: npm-guard.js, which NODE_OPTIONS loads
  # into this one, adds the flags to each. npm_config_node_options and the npm_config_ pins say the
  # same as its flags: a second lock.
  MF_NPM_CLI=$(readlink -f "$(command -v npm)")
  export MF_NPM_CLI
  guard="--require=\"$MF_BOX/npm-guard.js\" --no-deprecation"
  export NODE_OPTIONS="$guard" npm_config_node_options="$guard"
  export npm_config_ignore_scripts=true npm_config_git=git npm_config_global=false npm_config_location=user
fi
while read -r l; do
  echo "microforge: fetching npm packages for $l"
  (cd "$(dirname "$l")" && npm ci --ignore-scripts --no-audit --no-fund --offline=false --cache "$MF_BOX/.npm-cache" >/dev/null)
done < "$MF_BOX/.npm-locks"
# Only what is new: downloaded crates, and the index entries cargo touched; and the npm cache.
cd "$CARGO_HOME"
find registry/cache registry/index -type f -newer "$MF_BOX/.since" > "$MF_BOX/.new" 2>/dev/null || : > "$MF_BOX/.new"
echo "microforge: $(grep -c '^registry/cache/' "$MF_BOX/.new" || true) crate(s) fetched"
tar -cf "$MF_BOX/fetched.tar" -T "$MF_BOX/.new"
if [ -d "$MF_BOX/.npm-cache" ]; then
  tar -rf "$MF_BOX/fetched.tar" -C "$MF_BOX" .npm-cache
  echo "microforge: npm cache $(du -sh "$MF_BOX/.npm-cache" | cut -f1)"
fi
{retry}
mf_upload 'fetching crates' "$MF_BOX/fetched.tar" /result {fetch_timeout} || {{
  echo "microforge: fetch: sending the crates to mf failed after ${{mf_upload_elapsed}}s: ${{mf_upload_why}}" >&2
  exit 96
}}
"#
        ),
    )?;
    Ok(FetchPayload { locks, git_deps: outside.is_some(), digest: digest.finalize().to_vec(), left_out })
}

thread_local! {
    /// What the job this thread runs may fetch of this forge's git (mf-zpy), for its fetch box.
    static GIT_READS: std::cell::RefCell<Option<ci_spawn::GitReads>> = const { std::cell::RefCell::new(None) };
}

/// A job box's warm directories (mf-9yp.1): the ones its workflow declares (`warm: []`, none), else
/// its runner profile's warm cargo target directory (`warm_target`), with `CARGO_TARGET_DIR` set.
fn warm_declared(job: &PlannedJob, profile: &Profile) -> Vec<workflow::WarmDir> {
    match &job.warm {
        Some(w) => w.clone(),
        None if profile.warm_target => vec![workflow::WarmDir { path: ci_spawn::WARM_TARGET.into(), env: Some("CARGO_TARGET_DIR".into()) }],
        None => vec![],
    }
}

/// Whether one of two paths is the other or inside it.
fn paths_meet(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// `lines` put after a run.sh's `#!` line, before the rest (mf-zpy's git setup); as is when empty.
fn git_lines_first(script: &str, lines: &str) -> String {
    if lines.is_empty() {
        return script.to_string();
    }
    match script.split_once('\n') {
        Some((first, rest)) if first.starts_with("#!") => format!("{first}\n{lines}{rest}"),
        _ => format!("{lines}{script}"),
    }
}

/// The archives of passed fetches, beside the work dirs in the data root (mf-3i7).
fn fetch_dir(root: &Path) -> PathBuf {
    root.join("fetch")
}

/// One fetch box other jobs wait for (mf-3i7), in this process.
struct SharedFetch {
    end: Mutex<Option<SharedEnd>>,
    done: Condvar,
    /// How many jobs wait for it (a test's, to know one has).
    #[cfg(test)]
    waiting: std::sync::atomic::AtomicUsize,
}

/// How a shared fetch ended, as a job waiting for it reads it.
#[derive(Clone)]
struct SharedEnd {
    /// The archive it kept, for a waiting job to link into its own box directory.
    kept: Option<PathBuf>,
    /// The run whose job started the box.
    run: u64,
    /// Why it failed, for a waiting job's log.
    why: Option<String>,
    /// Whether the first job ended with an error rather than a failed box: a waiting job ends
    /// as it did, with the same summary.
    error: bool,
}

/// The fetch boxes running in this process, by data root and key (mf-3i7). One process runs
/// every job, so jobs that need one fetch at once meet here rather than start a second box.
static FETCHING: Mutex<Option<HashMap<String, Arc<SharedFetch>>>> = Mutex::new(None);

fn fetch_id(root: &Path, key: &str) -> String {
    format!("{}:{key}", root.display())
}

/// The archive kept for `key`, and the run whose job fetched it (mf-3i7).
fn kept_fetch(root: &Path, key: &str) -> Option<(PathBuf, u64)> {
    let dir = fetch_dir(root);
    let run_path = dir.join(format!("{key}.run"));
    let run = match std::fs::read_to_string(&run_path) {
        Ok(s) => match s.trim().parse::<u64>() {
            Ok(run) => run,
            Err(e) => {
                eprintln!("mf ci: reading fetch run number in {}: {e}", run_path.display());
                return None;
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!("mf ci: reading fetch run number in {}: {e}", run_path.display());
            return None;
        }
    };
    let tar = dir.join(format!("{key}.tar"));
    tar.is_file().then_some((tar, run))
}

/// Puts a kept archive where a job box's prelude looks for a fetch box's upload: a hard link in
/// the box directory (mf-fzj1: a copy wrote the archive, ~1 GB, once more per job on home1).
///
/// - Packing never reads it with tar: the payload sends FETCHED from its own file
///   (ci_spawn::Payload::Pack). So its inode's change time moving as other jobs link it, or the
///   cache drops it, can't fail a pack with "file changed as we read it" (wk-gaox4, which a link
///   made before the payload was streamed).
/// - Pruning the kept archive drops the cache's name, not the job's: the job's link keeps it.
/// - Nothing writes into it: the payload only reads it, and a fetch box's upload to FETCHED goes
///   to a `.part` file renamed over it (ci_spawn's `result`), a new inode.
///
/// Another filesystem (EXDEV), or any link refused: a copy, as before.
fn take_fetch(tar: &Path, dest: &Path) -> Result<()> {
    link_or_copy(tar, dest)
}

/// A hard link of `from` at `to` (replacing it), or a copy where there can't be one.
fn link_or_copy(from: &Path, to: &Path) -> Result<()> {
    remove_file_best_effort(to);
    match std::fs::hard_link(from, to) {
        Ok(()) => Ok(()),
        Err(e) => {
            if e.raw_os_error() != Some(18) {
                // EXDEV is expected where the cache is on another disk; anything else is worth a line.
                eprintln!("mf ci: linking {} to {}: {e}; copying it", from.display(), to.display());
            }
            std::fs::copy(from, to).with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
            Ok(())
        }
    }
}

/// Keeps a passed fetch's archive for later runs and jobs (mf-3i7), then drops the oldest past
/// FETCH_KEEP. A link to the job's file where it can be (see take_fetch: tar never reads it, and
/// nothing writes into it), else a copy.
fn keep_fetch(root: &Path, key: &str, run: u64, from: &Path) -> Result<PathBuf> {
    let dir = fetch_dir(root);
    std::fs::create_dir_all(&dir)?;
    let tar = dir.join(format!("{key}.tar"));
    let tmp = dir.join(format!(".{key}.tar.{}", std::process::id()));
    remove_file_best_effort(&tmp);
    link_or_copy(from, &tmp).with_context(|| format!("keeping {} in {}", from.display(), dir.display()))?;
    std::fs::rename(&tmp, &tar)?;
    // A rename between two links of one file does nothing (POSIX): the kept one is already it.
    remove_file_best_effort(&tmp);
    std::fs::write(dir.join(format!("{key}.run")), format!("{run}\n"))?;
    // The prune takes the fetch lock, as a job taking a kept archive does: what a job has just
    // linked into its own box directory is its own, but the lookup and the link are one step.
    let _pruning = FETCHING.lock().unwrap();
    // Oldest first, by when its run's job kept it (a kept archive never changes after that).
    let mut kept: Vec<(std::time::SystemTime, String)> = std::fs::read_dir(&dir)?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let old = name.strip_suffix(".tar")?.to_string();
            let at = match std::fs::metadata(dir.join(format!("{old}.run"))).and_then(|m| m.modified()).or_else(|_| e.metadata().and_then(|m| m.modified())) {
                Ok(at) => at,
                Err(e) => {
                    eprintln!("mf ci: reading the kept fetch time for {old}: {e}");
                    return None;
                }
            };
            Some((at, old))
        })
        .collect();
    kept.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    while kept.len() > FETCH_KEEP {
        // Never the one just kept, even if the clock can't tell it from the others.
        let Some(i) = kept.iter().position(|(_, k)| k != key) else { break };
        let (_, old) = kept.remove(i);
        remove_file_best_effort(&dir.join(format!("{old}.tar")));
        remove_file_best_effort(&dir.join(format!("{old}.run")));
    }
    Ok(tar)
}

/// Ends a shared fetch: jobs waiting for it wake to its archive, or to its failure.
fn finish_fetch(id: &str, shared: &Arc<SharedFetch>, end: SharedEnd) {
    {
        let mut g = FETCHING.lock().unwrap();
        if let Some(m) = g.as_mut() {
            m.remove(id);
        }
        *shared.end.lock().unwrap() = Some(end);
    }
    shared.done.notify_all();
}

/// The job that started a shared fetch, so a job waiting for it can't wait forever if this one
/// dies before its box ends (mf-3i7).
struct FetchOwner {
    id: String,
    shared: Arc<SharedFetch>,
    run: u64,
    done: bool,
}

impl FetchOwner {
    fn finish(mut self, end: SharedEnd) {
        self.done = true;
        finish_fetch(&self.id, &self.shared, end);
    }
}

impl Drop for FetchOwner {
    fn drop(&mut self) {
        if !self.done {
            finish_fetch(&self.id, &self.shared, SharedEnd { kept: None, run: self.run, why: Some("the job that ran its fetch box ended before it did".into()), error: true });
        }
    }
}

/// Why a fetch box failed, and, where its lockfiles have a git dependency and wicket refused it a
/// rule of its reach, that the zone is why (mf-zumk): npm's own error doesn't say.
fn with_refused_reach(why: String, git_deps: bool, log_path: &Path) -> String {
    if git_deps && std::fs::read_to_string(log_path).is_ok_and(|l| l.contains(ci_spawn::REACH_REFUSED)) {
        format!("{why}. A git dependency's archive couldn't be fetched: mf's zone doesn't allow it yet (mf.yaml's reach to codeload.github.com)")
    } else {
        why
    }
}

/// Runs the one fetch box for `key`, keeping its archive and waking the jobs waiting for it.
#[allow(clippy::too_many_arguments)]
fn run_fetch_box(
    r: &SpawnRunner,
    f: &ci_spawn::Fetch,
    feed: &ci_spawn::Feed,
    dir: &Path,
    dest: &Path,
    profile: &Profile,
    name: &str,
    run: u64,
    log_path: &Path,
    root: &Path,
    key: &str,
    id: String,
    shared: Arc<SharedFetch>,
    locks: usize,
    git_deps: bool,
) -> Result<Option<Outcome>> {
    // Made before anything that can fail: a waiting job must be told either way.
    let owner = FetchOwner { id, shared, run, done: false };
    crate::ci_worker::append_log(log_path, format!("microforge: a fetch box for {locks} lockfile(s), reaching {}, started at {}\n", f.reach.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "), crate::base::now()).as_bytes())?;
    let fname = format!("{name}-fetch");
    let git = GIT_READS.with(|g| g.borrow().clone());
    let lines = r.git.box_lines(git.as_ref());
    if !lines.is_empty() {
        let run_sh = dir.join("run.sh");
        let script = std::fs::read_to_string(&run_sh)?;
        std::fs::write(&run_sh, git_lines_first(&script, &lines))?;
    }
    let child = ci_spawn::Child { name: &fname, image: profile.boxed.image.as_deref(), memory: &f.memory, cpus: f.cpus, reach: &f.reach, job_box: false, nodes: ci_spawn::Nodes::default(), git: git.as_ref(), memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
    // A box that failed for the network's sake, not the checkout's, runs again once elsewhere
    // (mf-30k): what is in the log says which, and whether its crates came back at all.
    let infra = |e: &ci_spawn::Ended, out: &str| ci_spawn::fetch_infrastructure(e, out, dest.is_file());
    let end = match ci_spawn::run_retrying(r, feed, &child, dir, log_path, f.timeout, Some(dest), None, root, infra) {
        Ok(e) => e,
        Err(e) => {
            let why = format!("{e:#}");
            append_log_best_effort(log_path, &format!("\nmicroforge: fetching crates or npm packages failed: {why}\n"));
            owner.finish(SharedEnd { kept: None, run, why: Some(why), error: true });
            return Err(e);
        }
    };
    let ended_at = crate::base::now();
    let why = match end.ended {
        ci_spawn::Ended::Exited(0) if dest.is_file() => match keep_fetch(root, key, run, dest) {
            Ok(tar) => {
                crate::ci_worker::append_log(log_path, format!("microforge: the fetch box ended at {ended_at}\n").as_bytes())?;
                owner.finish(SharedEnd { kept: Some(tar), run, why: None, error: false });
                return Ok(None);
            }
            Err(e) => format!("its archive couldn't be kept: {e:#}"),
        },
        ci_spawn::Ended::Exited(0) => "it sent no crates".to_string(),
        ci_spawn::Ended::Exited(c) => format!("it exited {c}"),
        ci_spawn::Ended::Box(why) => explain_box_end(&why),
        ci_spawn::Ended::TimedOut => format!("it took longer than {}s", f.timeout.as_secs()),
    };
    let why = with_refused_reach(why, git_deps, log_path);
    crate::ci_worker::append_log(log_path, format!("\nmicroforge: fetching crates or npm packages failed at {ended_at}: {why}\n").as_bytes())?;
    owner.finish(SharedEnd { kept: None, run, why: Some(why), error: false });
    Ok(Some(Outcome::BoxFailed(-1)))
}

/// Runs a job's fetch, once per set of lockfiles (mf-3i7): an archive an earlier fetch kept, or
/// the box another job is running for the same key now, so a job starts no box of its own then.
/// Ok(None) when the crates are in `<boxdir>/.mf-fetched.tar` (or there was nothing to fetch);
/// Ok(Some(outcome)) when the job ends here, its log saying why.
#[allow(clippy::too_many_arguments)]
fn fetch_crates(r: &SpawnRunner, f: &ci_spawn::Fetch, feed: &ci_spawn::Feed, work: &Path, boxdir: &Path, profile: &Profile, name: &str, run: u64, log_path: &Path, root: &Path) -> Result<Option<Outcome>> {
    let dir = boxdir.with_extension("fetch");
    std::fs::create_dir_all(&dir)?;
    let payload = fetch_payload(work, &dir, f)?;
    if payload.locks == 0 {
        crate::ci_worker::append_log(log_path, b"microforge: no Cargo.lock or package-lock.json to fetch for\n")?;
        remove_dir_best_effort(&dir);
        return Ok(None);
    }
    if !payload.left_out.is_empty() {
        crate::ci_worker::append_log(log_path, crate::fetch_settings::left_out_line(&payload.left_out).as_bytes())?;
    }
    let key = fetch_key(&payload, profile, f);
    let short = &key[..12];
    let dest = boxdir.join(FETCHED);
    let id = fetch_id(root, &key);
    enum Claim {
        Kept(u64),
        Wait(Arc<SharedFetch>),
        First(Arc<SharedFetch>),
    }
    // The cache and the running boxes under one lock: between them a job must find one or the
    // other, never neither (a box that just ended has kept its archive first).
    let claim = {
        let mut g = FETCHING.lock().unwrap();
        let map = g.get_or_insert_with(HashMap::new);
        match (kept_fetch(root, &key), map.get(&id).cloned()) {
            (Some((tar, from_run)), _) => {
                // Taken under the lock the prune takes, so it can't go between the lookup and this.
                setup_retrying(log_path, || take_fetch(&tar, &dest))?;
                Claim::Kept(from_run)
            }
            (None, Some(s)) => Claim::Wait(s),
            (None, None) => {
                let s = Arc::new(SharedFetch { end: Mutex::new(None), done: Condvar::new(), #[cfg(test)] waiting: Default::default() });
                map.insert(id.clone(), s.clone());
                Claim::First(s)
            }
        }
    };
    let out = match claim {
        Claim::Kept(from_run) => {
            crate::ci_worker::append_log(log_path, format!("microforge: crates from an earlier fetch ({short}, run {from_run})\n").as_bytes())?;
            Ok(None)
        }
        Claim::Wait(shared) => {
            #[cfg(test)]
            shared.waiting.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // It holds no slot or place in line while it waits (mf-d9x, mf-8o9.1): the job running
            // the fetch box asks for its box on its own turn.
            let end = {
                let mut e = shared.end.lock().unwrap();
                while e.is_none() {
                    e = shared.done.wait(e).unwrap();
                }
                e.clone().unwrap()
            };
            match &end.kept {
                Some(tar) => {
                    // Under the fetch lock, as the prune takes it: the archive it was told of is
                    // there to link, not taken by another key's keep before this job has it.
                    let linked = {
                        let _g = FETCHING.lock().unwrap();
                        tar.is_file().then(|| setup_retrying(log_path, || take_fetch(tar, &dest))).transpose()?
                    };
                    match linked {
                        Some(()) => {
                            crate::ci_worker::append_log(log_path, format!("microforge: crates from an earlier fetch ({short}, run {})\n", end.run).as_bytes())?;
                            Ok(None)
                        }
                        // Kept, then pruned before this job linked it (the oldest, and other keys
                        // were kept meanwhile): fetch it here instead, alone now that that box ended.
                        None => {
                            let s = Arc::new(SharedFetch { end: Mutex::new(None), done: Condvar::new(), #[cfg(test)] waiting: Default::default() });
                            FETCHING.lock().unwrap().get_or_insert_with(HashMap::new).insert(id.clone(), s.clone());
                            run_fetch_box(r, f, feed, &dir, &dest, profile, name, run, log_path, root, &key, id, s, payload.locks, payload.git_deps)
                        }
                    }
                }
                None => {
                    // The same end as the job whose box it was: the same outcome, and the same
                    // summary in the note (mf-3i7).
                    let why = end.why.clone().unwrap_or_default();
                    if end.error {
                        return Err(anyhow::anyhow!("{why}"));
                    }
                    crate::ci_worker::append_log(log_path, format!("\nmicroforge: fetching crates or npm packages failed: {why}\n").as_bytes())?;
                    Ok(Some(Outcome::BoxFailed(-1)))
                }
            }
        }
        Claim::First(shared) => run_fetch_box(r, f, feed, &dir, &dest, profile, name, run, log_path, root, &key, id, shared, payload.locks, payload.git_deps),
    };
    remove_dir_best_effort(&dir);
    out
}

/// How many jobs this process has waiting for a fetch in `root`'s data root (mf-3i7's tests,
/// to know a second job reached the shared fetch rather than start a box).
#[cfg(test)]
fn fetch_waiters(root: &Path) -> usize {
    use std::sync::atomic::Ordering;
    let prefix = format!("{}:", root.display());
    FETCHING.lock().unwrap().as_ref().map_or(0, |m| m.iter().filter(|(k, _)| k.starts_with(&prefix)).map(|(_, s)| s.waiting.load(Ordering::SeqCst)).sum())
}

fn box_prelude_in(env: &BTreeMap<String, String>, dir: &str, ro: &[(PathBuf, PathBuf)], overlays: &[(PathBuf, PathBuf)]) -> String {
    let q = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    let qp = |p: &Path| q(&p.to_string_lossy());
    let mut s = String::from("#!/bin/bash\nset -e\n");
    for (from, _) in ro.iter().chain(overlays) {
        s.push_str(&format!("[ -e {f} ] || {{ echo \"microforge: {fs} is not in this image (mf.toml [ci] ro_binds/overlays)\" >&2; exit 97; }}\n", f = qp(from), fs = from.display()));
    }
    // Setting them up is the box's, not the job's: failing, it exits 97 as the bootstrap does,
    // before any of the job (or its $MF_OUT) exists (mf-c2uj review).
    for (from, to) in ro {
        s.push_str(&format!("{{ mkdir -p \"$(dirname {t})\" && ln -sfn {f} {t}; }} || {{ echo \"microforge: linking {fs} into the box failed\" >&2; exit 97; }}\n", f = qp(from), t = qp(to), fs = from.display()));
    }
    for (from, to) in overlays {
        s.push_str(&format!("{{ mkdir -p {t} && cp -a {f}/. {t}/; }} || {{ echo \"microforge: copying {fs} into the box failed\" >&2; exit 97; }}\n", f = qp(from), t = qp(to), fs = from.display()));
    }
    s.push_str("set +e\n");
    for (k, v) in env {
        s.push_str(&format!("export {k}={}\n", q(v)));
    }
    // A box's /tmp is a small tmpfs: a profile may point TMPDIR at the workspace's disk.
    if env.contains_key("TMPDIR") {
        s.push_str("mkdir -p \"$TMPDIR\"\n");
    }
    // A fetch box's crates (mf-wgx.10): into CARGO_HOME's registry. A cache bound read-only from
    // the image becomes a directory of links to its crates first, so the new ones fit beside them.
    s.push_str(&format!(
        r#"if [ -f {dir}/{FETCHED} ]; then
  # A fetch box's archive is taken as a plain tar only, checked before anything of it is unpacked:
  # its magic, and from one awk over the listing that its entries are plain files and directories
  # by relative names without `..`. No count or size limit: this is the job's own box, which runs
  # the branch's code anyway, and a real cache is far larger than $MF_OUT's (thousands of npm cache
  # files, hundreds of crates). It is unpacked with no PATH for tar (no decompressor can be found).
  mf_tar=$(command -v tar || true)
  mf_ft={dir}/{FETCHED}
  mf_bad=
  mf_size=$(wc -c < "$mf_ft" 2>/dev/null) || mf_bad="it can't be read"
  if [ -z "$mf_bad" ] && [ "$mf_size" -lt 512 ]; then mf_bad="it isn't a plain uncompressed tar"; fi
  if [ -z "$mf_bad" ]; then
    mf_magic=$(set -o pipefail; dd if="$mf_ft" bs=1 skip=257 count=5 2>/dev/null | tr -d '\000') || mf_bad="it can't be read"
  fi
  if [ -z "$mf_bad" ] && [ "$mf_magic" != ustar ]; then
    mf_nonzero=$(set -o pipefail; dd if="$mf_ft" bs=512 count=1 2>/dev/null | tr -d '\000' | wc -c) || mf_bad="it can't be read"
    if [ -z "$mf_bad" ] && [ "$mf_nonzero" != 0 ]; then mf_bad="it isn't a plain uncompressed tar"; fi
  fi
  mf_list=
  [ -n "$mf_bad" ] || mf_list=$(PATH=/nonexistent LC_ALL=C "$mf_tar" --numeric-owner --full-time -tvf "$mf_ft" 2>/dev/null) || mf_bad="its listing doesn't read"
  if [ -z "$mf_bad" ]; then
    mf_awk=$(command -v awk || true)
    if [ -z "$mf_awk" ]; then
      mf_bad="the image has no working awk"
    else
      mf_word=$(printf '%s\n' "$mf_list" | "$mf_awk" '
        BEGIN {{ bad = "" }}
        /^$/ {{ next }}
        {{
          if (bad == "" && $1 !~ /^[-d]/) bad = "an entry that is not a plain file or directory"
          if (bad == "" && $1 ~ /^d/ && $3 != 0) bad = "a directory entry with a size"
          if (bad == "") {{
            line = $0
            sub(/^ *[^ ]+ +[^ ]+ +[^ ]+ +[^ ]+ +[^ ]+ +/, "", line)
            if (line ~ /^\// || line ~ /(^|\/)\.\.($|\/)/) bad = "an entry by a name that is absolute or has .."
          }}
        }}
        END {{ if (bad != "") print bad; else print "mf-archive-ok" }}' 2>/dev/null)
      mf_rc=$?
      if [ "$mf_rc" -ne 0 ] || [ -z "$mf_word" ]; then
        mf_bad="the image has no working awk"
      elif [ "$mf_word" != "mf-archive-ok" ]; then
        mf_bad="$mf_word"
      fi
    fi
  fi
  if [ -n "$mf_bad" ]; then
    echo "microforge: the fetch box's archive isn't taken: $mf_bad" >&2
    exit 97
  fi
  mf_untar() {{ d=$1; shift; ( PATH=/nonexistent LC_ALL=C exec "$mf_tar" -xf "$mf_ft" -C "$d" "$@" ) || {{ echo "microforge: the fetch box's archive couldn't be unpacked" >&2; exit 97; }}; }}
  if PATH=/nonexistent LC_ALL=C "$mf_tar" -tf "$mf_ft" | grep -q '^registry/'; then
    c="${{CARGO_HOME:?a fetch profile sets CARGO_HOME}}/registry/cache"
    if [ -L "$c" ]; then
      from=$(readlink -f "$c"); rm "$c"; mkdir -p "$c"
      for r in "$from"/*/; do [ -d "$r" ] || continue; n=$(basename "$r"); mkdir -p "$c/$n"; find "$r" -maxdepth 1 -type f -exec ln -s {{}} "$c/$n/" \;; done
    fi
    mkdir -p "$CARGO_HOME" || {{ echo "microforge: the fetch box's archive couldn't be unpacked" >&2; exit 97; }}
    mf_untar "$CARGO_HOME" --wildcards 'registry/*'
  fi
  # npm (mf-xxc): the packages the job's npm ci --offline reads.
  if PATH=/nonexistent LC_ALL=C "$mf_tar" -tf "$mf_ft" | grep -q '^\.npm-cache/'; then
    n="${{npm_config_cache:-$HOME/.npm}}"
    # The image's own cache (its npm_config_cache, /opt/npm-cache in CI's image) is read-only in a
    # box unless the profile copies it somewhere writable: then the fetched packages go to a cache
    # of the job's own, and npm is told so (wicket's ci/checks failed on every run, unpacking onto
    # the read-only one).
    if ! mkdir -p "$n" 2>/dev/null || [ ! -w "$n" ]; then
      n="$HOME/.npm-cache"; mkdir -p "$n" || {{ echo "microforge: the fetch box's archive couldn't be unpacked" >&2; exit 97; }}; export npm_config_cache="$n"
    fi
    mf_untar "$n" --strip-components=1 --wildcards '.npm-cache/*'
  fi
  rm -f {dir}/{FETCHED}
fi
"#,
    ));
    s.push_str(&format!("export MF_WORK={dir}/work\ncd {dir}/work\nexec bash {dir}/job.sh\n"));
    s
}

/// Asks a process to stop (SIGTERM: `wicket run` then stops its box), and
/// kills it if it hasn't within 30 s.
fn stop(child: &mut std::process::Child) {
    match Command::new("kill").arg("-TERM").arg(child.id().to_string()).status() {
        Ok(st) if st.success() => {}
        Ok(st) => eprintln!("mf ci: kill -TERM {} exited with {st}", child.id()),
        Err(e) => eprintln!("mf ci: sending SIGTERM to {}: {e}", child.id()),
    }
    let until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(e) => {
                eprintln!("mf ci: waiting for child {} to stop: {e}", child.id());
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    terminate_child(child);
}

pub(crate) struct JobCtx<'a> {
    pub(crate) forge: &'a Forge,
    pub(crate) repo_name: &'a str,
    pub(crate) run: u64,
    /// This job's attempt at this commit: 1 the first time (mf-22u's claims).
    pub(crate) attempt: u32,
    /// Whether a job here may publish: a run on main, of a commit on main (mf-22u).
    pub(crate) may_publish: bool,
    /// Whether this publishing job's files wait for the run's gating jobs (mf-3mx, mf-1l4).
    pub(crate) hold_publish: bool,
    pub(crate) repo: &'a Path,
    pub(crate) sha: &'a str,
    pub(crate) git_ref: &'a str,
    /// A merge queue candidate's run: its candidate ref, as the queue spooled it (mf-9yp).
    pub(crate) candidate: Option<&'a str>,
    pub(crate) main: Option<&'a str>,
    /// Where the job's working directory goes (MF_ROOT/work).
    pub(crate) work: &'a Path,
    /// A scheduled run's job: runners take it after the gating ones.
    pub(crate) scheduled: bool,
    /// Its MF_MARK (mf-h97j), empty for none: an adopted or parked box's end needs none.
    pub(crate) mark: &'a str,
    /// A merge queue candidate's run (mf-zgot: its prior failures come from the batch it retests).
    pub(crate) queue_run: bool,
    /// The job runs again after its box reached its time limit (mf-9sp4), its log carried on: only
    /// an adopted box's retry comes here; a parked box's runs in its own wait.
    pub(crate) retry: Option<&'a ci_spawn::LimitRetry>,
}



/// What a job's end is judged in (mf-8o9.3 A.1): the run's commit, the job and its log, and the run's
/// stop flag for a merge queue run's first failure.
struct JobEnd<'a> {
    forge: &'a Forge,
    job: &'a Job,
    run: u64,
    pj: &'a PlannedJob,
    log: &'a Path,
    timeout: Duration,
    repo: &'a Path,
    /// When this run started, in unix milliseconds (mf-v7q1): a taken-over clean pass lifts only
    /// a quarantine mark set before it.
    run_started_ms: i64,
    queue_run: bool,
    stop: &'a std::sync::atomic::AtomicBool,
    stopped_summary: &'a dyn Fn() -> String,
}

/// What a job's end comes to for the run's note.
struct JobVerdict {
    status: &'static str,
    summary: String,
    steps: Vec<crate::base::StepResult>,
    mf_setup: bool,
    /// Why its error is the infrastructure's (`JobResult::infra`), if it is.
    infra: Option<&'static str>,
    warnings: Vec<JobWarning>,
    facts: JobFacts,
    /// How it ended when it didn't pass (mf-g2eq, mf-pg06.7): a `crate::ci_causes` job kind.
    cause: Option<&'static str>,
}

/// Where and how a job ran (mf-ern9): its job box's node and its warm directories' reading
/// ("hit", "partial" or "cold"), as mf recorded them when the box ended (mf-bjog: never from the
/// job's log, which the job writes too), and how long its tests took, from its JUnit reports.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct JobFacts {
    pub node: Option<String>,
    pub warm: Option<&'static str>,
    pub test_s: Option<u64>,
}

/// What mf recorded of each job box when it ended (mf-bjog), until its job's verdict takes it:
/// (data root, repo, run, job) and the box's node and warm reading. The data root is in the key
/// (mf-0on6): each data root counts its runs from 1, so tests (one process, many roots, repo "r",
/// run 1, job "a") took and replaced each other's facts, and a job's note lost its node.
type BoxFacts = ((std::path::PathBuf, String, u64, String), (Option<String>, Option<&'static str>));
static BOX_FACTS: Mutex<Vec<BoxFacts>> = Mutex::new(Vec::new());

/// Keeps what mf recorded of a job's box at its end, for the job's facts (`job_facts`).
fn keep_box_facts(root: &Path, repo: &str, run: u64, job: &str, node: Option<String>, warm: Option<&'static str>) {
    let mut v = BOX_FACTS.lock().unwrap();
    v.retain(|(k, _)| !(k.0 == root && k.1 == repo && k.2 == run && k.3 == job));
    v.push(((root.into(), repo.into(), run, job.into()), (node, warm)));
}

/// A job's facts: its box's node and warm reading as mf recorded them (none for a job that ran in
/// no box of mf's spawning), and its tests' time from the JUnit reports under its kept $MF_OUT.
pub(crate) fn job_facts(log_path: &Path, root: &Path, repo: &str, run: u64, job: &str) -> JobFacts {
    let mut f = JobFacts::default();
    {
        let mut v = BOX_FACTS.lock().unwrap();
        if let Some(i) = v.iter().position(|(k, _)| k.0 == root && k.1 == repo && k.2 == run && k.3 == job) {
            let (_, (node, warm)) = v.remove(i);
            (f.node, f.warm) = (node, warm);
        }
    }
    let mut files = vec![];
    junit_files(&out_dir(log_path), 0, &mut files);
    let secs: Vec<f64> = files.iter().filter_map(|p| read_capped(p, JUNIT_READ_MAX).ok()).filter(|(_, over)| !over).filter_map(|(t, _)| junit_time_s(&t)).collect();
    if !secs.is_empty() {
        f.test_s = Some(secs.iter().sum::<f64>().round() as u64);
    }
    f
}

/// A JUnit document's test time in seconds: its `<testsuites time>` (nextest's whole run, its
/// binaries side by side), else the sum of its `<testsuite time>`s. None when it says neither.
fn junit_time_s(text: &str) -> Option<f64> {
    let tag = |name: &str| -> Vec<f64> {
        let mut out = vec![];
        let mut at = 0;
        let open = format!("<{name}");
        while let Some(i) = text[at..].find(&open) {
            let start = at + i;
            let after = start + open.len();
            at = after;
            if !matches!(text.as_bytes().get(after), Some(b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'/')) {
                continue;
            }
            let Some(gt) = text[start..].find('>').map(|n| start + n) else { break };
            if let Some(t) = xml_attrs(&text[start..=gt]).get("time").and_then(|t| t.parse::<f64>().ok()).filter(|t| t.is_finite() && *t >= 0.0) {
                out.push(t);
            }
        }
        out
    };
    let whole = tag("testsuites");
    if !whole.is_empty() {
        return Some(whole.iter().sum());
    }
    let suites = tag("testsuite");
    (!suites.is_empty()).then(|| suites.iter().sum())
}

/// The job-result handler (mf-8o9.3 A.1), extracted unchanged from the job threads: what a job's
/// outcome means for its note. Its outcome becomes a status and summary (its steps, annotations,
/// flaky and quarantined tests, a merge queue run's stop), with what that records in mf's store and
/// says in the job's log along the way. No note is written here: the caller records the verdict.
fn judge_job(e: &JobEnd, outcome: Result<Outcome>, bwrap_hint: Option<String>) -> JobVerdict {
    let JobEnd { forge, job, run, pj, log, timeout, repo, run_started_ms, queue_run, stop, stopped_summary } = *e;
    // mf's own setup failing is mf's, never the job's (mf-cgr): its summary says
    // so, and the note keeps it for the queue to test the candidate again.
    let mf_setup = matches!(&outcome, Err(e) if ci_spawn::is_setup_failure(e));
    let tests_can_quarantine = matches!(&outcome, Ok(Outcome::Exited(c)) if *c != 0);
    // How it ended, from what ended it (mf-g2eq): never read back from its summary.
    let kind = match &outcome {
        Ok(Outcome::Exited(0)) => None,
        Ok(Outcome::Exited(_)) => Some(crate::ci_causes::FAILED),
        // Its box ended of its own doing (its memory, wicket's timeout): an infrastructure end
        // is retried and then an error (mf-gdya).
        Ok(Outcome::BoxFailed(_)) => Some(crate::ci_causes::BOX_ENDED),
        Ok(Outcome::TimedOut) => Some(crate::ci_causes::TIMEOUT),
        Err(e) => Some(crate::ci_causes::error_kind(e)),
    };
    let infra_node = outcome.as_ref().err().and_then(ci_spawn::infra_twice_node);
    // mf-gdya review: only an error none of the branch's code could cause is the infrastructure's.
    let infra = outcome.as_ref().err().and_then(ci_spawn::job_infra);
    let (mut status, raw_summary) = match outcome {
        Ok(Outcome::Exited(0)) => ("pass", "exit 0".to_string()),
        Ok(Outcome::Exited(c)) => ("fail", format!("exit {c}")),
        Ok(Outcome::BoxFailed(-1)) => {
            ("fail", format!("its box ended without a status: out of memory, stopped, or its {}s timeout (the log says which)", timeout.as_secs()))
        }
        Ok(Outcome::BoxFailed(c)) => {
            ("fail", format!("its box failed or reached its {}s timeout (wicket run exited {c}; the log says which)", timeout.as_secs()))
        }
        Ok(Outcome::TimedOut) => ("fail", format!("timed out after {}s", timeout.as_secs())),
        Err(e) => {
            // After whatever the job (or its runner) already logged.
            append_log_best_effort(log, &format!("microforge: {e:#}\n"));
            let summary = match mf_setup {
                true => format!("mf: {e:#}"),
                false => format!("{e:#}"),
            };
            // A runner job a newer main commit took over (mf-chb.9) is skipped, not failed.
            // mf-3mx: it waits on the newer run, and takes its outcome.
            if format!("{e:#}").starts_with(SUPERSEDED) { ("pending", summary) } else { ("error", summary) }
        }
    };
    // The job's own summary line (mf-pvx.3) in place of "exit N"; mf's own
    // words for a timeout, a box failure or an error win.
    let steps = step_results(log, pj);
    // A failed job without its own summary says which step failed.
    // (One step is the job: "exit N" says it all.)
    let failed_step = steps.iter().position(|s| s.status == "fail").filter(|_| steps.len() > 1).map(|i| {
        let n = i + 1;
        match steps[i].name == format!("step {n}") {
            true => format!("step {n} failed: {raw_summary}"),
            false => format!("step {n} ({}) failed: {raw_summary}", steps[i].name),
        }
    });
    let summary = match (status, raw_summary.starts_with("exit ")) {
        ("pass" | "fail", true) => job_summary(log).or(failed_step).unwrap_or(raw_summary),
        _ => raw_summary,
    };
    // Its $MF_OUT lost (mf-c2uj): no annotations or test counts follow from it, so it's said.
    let summary = match take_out_note(log) {
        Some(note) => format!("{summary}; {note}"),
        None => summary,
    };
    // Its annotations (mf-pvx.2), checked, on the commit; what was wrong, in its log.
    // A test that passed only on retry is a warning on the passed job (mf-wqy.1),
    // counted per test over time; it does not make the job or run fail. A test
    // quarantined for failing on main warns instead of failing a batch (mf-wqy.2).
    let crate::ci::JobReport { annotations: mut list, mut warnings, failed, passed, tests_run, wrong } = job_report(log);
    // Its marked lines (mf-h97j): no longer tailed, and annotations beside the rest, a failed test
    // its JUnit report also names said once.
    crate::marks::unwatch(log);
    let marked = crate::marks::of_log(&forge.root.dir, log).unwrap_or_default();
    let reported = list.len();
    for (a, failed_test) in marked.final_annotations() {
        if list.len() >= ANNOTATIONS_MAX {
            break;
        }
        // Only a failed test the job's JUnit report (or annotations.jsonl) also names is said once;
        // other marks keep their own, even with one title.
        if failed_test && list[..reported].iter().any(|b| b["title"] == a["title"]) {
            continue;
        }
        list.push(a);
    }
    let mut quarantined_warnings: Vec<JobWarning> = vec![];
    let mut quarantined_titles: std::collections::HashSet<String> = std::collections::HashSet::new();
    let (mut main_failed, mut main_new, mut main_passed): (Vec<FailedTest>, Vec<TestId>, Vec<TestId>) = (vec![], vec![], vec![]);
    let mut said: Vec<String> = vec![];
    let mut converted_from_fail = false;
    let mut conversion_refused_short: Option<String> = None;
    let auto_quarantine = crate::repoconf::RepoConfig::load_or_default(repo).auto_quarantine();
    match crate::store::open(&forge.root.dir) {
        Ok(c) => {
            let at = chrono::Utc::now().timestamp();
            let usual = crate::store::main_test_count(&c, &job.repo, &pj.id).ok().flatten();
            let tests_short = tests_report_short(tests_run, usual);
            if job.git_ref == MAIN {
                // A test that passes on main is fixed: lift its quarantine.
                for p in &passed {
                    if let Ok(Some(_)) = crate::store::quarantine_get(&c, &job.repo, p.0.as_deref(), &p.1)
                        && crate::store::quarantine_remove(&c, &job.repo, p.0.as_deref(), &p.1).unwrap_or(false)
                    {
                        main_passed.push(p.clone());
                    }
                }
                // A test that fails on main is quarantined automatically (unless the repo turns
                // automatic quarantine off): it warns on main and on batches until it passes on
                // main again. A mass failure is a broken main, not quarantine: leave it failed.
                if tests_can_quarantine && !failed.is_empty() {
                    if auto_quarantine {
                        let parts = suite_parts(&pj.env);
                        let over_ceiling = main_failure_over_quarantine_ceiling(failed.len(), tests_run, parts);
                        if !over_ceiling {
                            let mut all_added = true;
                            for f in &failed {
                                match crate::store::quarantine_add(&c, &job.repo, f.classname.as_deref(), &f.test, f.file.as_deref(), f.line, "main", None, None, Some(run), Some(&pj.id), at) {
                                    Ok((_, new)) => {
                                        if new {
                                            main_new.push((f.classname.clone(), f.test.clone()));
                                        }
                                    }
                                    Err(e) => {
                                        all_added = false;
                                        said.push(format!("microforge: quarantining {}: {e:#}", f.test));
                                    }
                                }
                                quarantined_warnings.push(JobWarning { kind: "quarantined".into(), test: f.test.clone(), classname: f.classname.clone(), file: f.file.clone(), line: f.line, retries: 0, count: None });
                                quarantined_titles.insert(format!("test {} failed", test_label(f.classname.as_deref(), &f.test)));
                                main_failed.push(f.clone());
                            }
                            if status == "fail" && all_added {
                                if let Some(why) = &tests_short {
                                    conversion_refused_short = Some(why.clone());
                                    said.push(format!("microforge: not converting quarantined failures to a pass: {why}"));
                                } else {
                                    status = "pass";
                                    converted_from_fail = true;
                                }
                            }
                        } else {
                            said.push(format!(
                                "microforge: refusing to quarantine {} failing test(s) on main: over the quarantine ceiling (more than {} or 2% of {} tests run); leaving main failed",
                                failed.len(),
                                QUARANTINE_MAX_FAILURES / parts,
                                tests_run.map(|n| n.to_string()).unwrap_or_else(|| "unknown".into())
                            ));
                        }
                    } else {
                        // Automatic quarantine off (mf-txke): only tests an owner marked still
                        // warn and pass; an unmarked failure leaves main failed.
                        let mut all_marked = true;
                        for f in &failed {
                            match crate::store::quarantine_get(&c, &job.repo, f.classname.as_deref(), &f.test) {
                                Ok(Some(q)) if quarantine_counts(&q, auto_quarantine) => {
                                    let q = crate::store::quarantine_failed(&c, &job.repo, f.classname.as_deref(), &f.test, f.file.as_deref(), f.line, run, &pj.id, at).ok().flatten().unwrap_or(q);
                                    quarantined_warnings.push(JobWarning {
                                        kind: "quarantined".into(),
                                        test: f.test.clone(),
                                        classname: f.classname.clone(),
                                        file: f.file.clone().or(q.file),
                                        line: f.line.or(q.line),
                                        retries: 0,
                                        count: Some(q.count),
                                    });
                                    quarantined_titles.insert(format!("test {} failed", test_label(f.classname.as_deref(), &f.test)));
                                    main_failed.push(f.clone());
                                }
                                _ => all_marked = false,
                            }
                        }
                        if status == "fail" && all_marked {
                            if let Some(why) = &tests_short {
                                conversion_refused_short = Some(why.clone());
                                said.push(format!("microforge: not converting quarantined failures to a pass: {why}"));
                            } else {
                                status = "pass";
                                converted_from_fail = true;
                            }
                        }
                    }
                }
            } else {
                // A branch's or merge-queue candidate's clean pass of a quarantined test is kept
                // for the run and job main may take over (mf-v7q1): only when that pass is taken
                // over does it lift the mark, and only a mark set before the run started.
                if !passed.is_empty() {
                    let marked: Vec<TestId> = passed.iter().filter(|p| matches!(crate::store::quarantine_get(&c, &job.repo, p.0.as_deref(), &p.1), Ok(Some(_)))).cloned().collect();
                    if !marked.is_empty() {
                        match commit_tree_sha(repo, &job.sha) {
                            Ok(tree) => {
                                for p in &marked {
                                    if let Err(e) = crate::store::clean_pass_add(&c, &job.repo, &tree, run, &pj.id, p.0.as_deref(), &p.1, run_started_ms, at) {
                                        said.push(format!("microforge: recording clean pass of {}: {e:#}", p.1));
                                    }
                                }
                            }
                            Err(e) => said.push(format!("microforge: reading {}'s tree for clean passes: {e:#}", &job.sha[..12.min(job.sha.len())])),
                        }
                    }
                }
                if tests_can_quarantine && status == "fail" && !failed.is_empty() {
                    let mut all = true;
                    for f in &failed {
                        match crate::store::quarantine_get(&c, &job.repo, f.classname.as_deref(), &f.test) {
                            Ok(Some(q)) if quarantine_counts(&q, auto_quarantine) => {
                                let q = crate::store::quarantine_failed(&c, &job.repo, f.classname.as_deref(), &f.test, f.file.as_deref(), f.line, run, &pj.id, at).ok().flatten().unwrap_or(q);
                                quarantined_warnings.push(JobWarning {
                                    kind: "quarantined".into(),
                                    test: f.test.clone(),
                                    classname: f.classname.clone(),
                                    file: f.file.clone().or(q.file),
                                    line: f.line.or(q.line),
                                    retries: 0,
                                    count: Some(q.count),
                                });
                                quarantined_titles.insert(format!("test {} failed", test_label(f.classname.as_deref(), &f.test)));
                            }
                            _ => all = false,
                        }
                    }
                    if all {
                        if let Some(why) = &tests_short {
                            conversion_refused_short = Some(why.clone());
                            said.push(format!("microforge: not converting quarantined failures to a pass: {why}"));
                        } else {
                            status = "pass";
                            converted_from_fail = true;
                        }
                    }
                }
            }
        }
        Err(e) => {
            if !failed.is_empty() {
                said.push(format!("microforge: checking quarantined tests: {e:#}"));
            }
        }
    }
    if !quarantined_titles.is_empty() {
        list.retain(|a| !a["title"].as_str().is_some_and(|t| quarantined_titles.contains(t)));
    }
    if converted_from_fail && list.iter().any(|a| a["level"].as_str() == Some("error")) {
        status = "fail";
    }
    // A merge queue run (mf-b5a): a job that didn't pass once the run was stopped
    // was stopped, not failed; the first gating job to fail stops the rest. A
    // failure whose tests were all quarantined passed above and stops nothing.
    let (status, mut summary) = if status != "pass" && stop.load(std::sync::atomic::Ordering::SeqCst) {
        ("skipped", stopped_summary())
    } else {
        if queue_run && matches!(status, "fail" | "error") && !pj.continue_on_error {
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        (status, summary)
    };
    if let Some(why) = &conversion_refused_short {
        summary = format!("{summary}; not converted to pass: {why}");
    }
    if let Some(note) = bwrap_hint
        && matches!(status, "fail" | "error")
    {
        summary = format!("{summary}; {note}");
    }
    // Keep the last passing main run's test total for this job (never a converted
    // pass), so a truncated report can't silently convert failures (mf-wqy.2 review).
    if job.git_ref == MAIN && status == "pass" && !converted_from_fail && let Some(n) = tests_run.filter(|n| *n > 0) {
        let at = chrono::Utc::now().timestamp();
        if let Err(e) = crate::store::open(&forge.root.dir).and_then(|c| crate::store::main_test_count_set(&c, &job.repo, &pj.id, n, run, at)) {
            said.push(format!("microforge: recording main's test count: {e:#}"));
        }
    }
    if !list.is_empty() {
        said.push(format!("microforge: {} annotation(s) kept (mf ci annotations)", list.len()));
    }
    said.extend(wrong.iter().map(|w| format!("microforge: annotations.jsonl: {w}")));
    said.extend(marked.wrong.iter().map(|w| format!("microforge: MF_MARK: {w}")));
    // A test that passed only on retry is counted per test over time (mf-wqy.1).
    if !warnings.is_empty() {
        match crate::store::open(&forge.root.dir) {
            Ok(c) => {
                let at = chrono::Utc::now().timestamp();
                for w in warnings.iter_mut().filter(|w| w.kind == "flaky") {
                    match crate::store::flaky_test_record(&c, &job.repo, &w.test, w.file.as_deref(), w.line, w.retries, run, &pj.id, at) {
                        Ok(n) => w.count = Some(n),
                        Err(e) => said.push(format!("microforge: counting flaky test {}: {e:#}", w.test)),
                    }
                }
            }
            Err(e) => said.push(format!("microforge: counting flaky tests: {e:#}")),
        }
    }
    warnings.extend(quarantined_warnings);
    if let Err(e) = crate::ci_worker::store_annotations(repo, &job.sha, &pj.id, run, &list) {
        said.push(format!("microforge: storing the annotations failed: {e:#}"));
    }
    if status == "pass" && !warnings.is_empty() {
        let flaky = warnings.iter().filter(|w| w.kind == "flaky").count();
        let quarantined = warnings.len() - flaky;
        let names: Vec<String> = warnings.iter().map(|w| test_label(w.classname.as_deref(), &w.test)).collect();
        let note = format!("pass with warnings: {} ({})", warning_text(flaky, quarantined), names.join(", "));
        summary = if summary == "exit 0" { note } else { format!("{summary}; {note}") };
    }
    // What a later retest of this job is told (mf-zgot): its failures that aren't quarantined.
    let unquarantined: Vec<FailedTest> = failed.iter().filter(|f| !quarantined_titles.contains(&format!("test {} failed", test_label(f.classname.as_deref(), &f.test)))).cloned().collect();
    if let Err(e) = crate::prior_failures::record_end(&forge.root.dir, &job.repo, &job.git_ref, &job.sha, queue_run, run, &pj.id, status, &unquarantined) {
        said.push(format!("microforge: recording this job's failed tests for its next run: {e:#}"));
    }
    if job.git_ref == MAIN && (!main_failed.is_empty() || !main_passed.is_empty()) {
        crate::issues::main_tests_finished(&forge.root, &job.repo, &job.sha, run, &pj.id, main_failed, main_new, main_passed);
    }
    if !said.is_empty() {
        append_log_best_effort(log, &format!("{}\n", said.join("\n")));
    }
    // A job whose box ended for the infrastructure's sake twice ends with an error, not the box's
    // end (mf-gdya): the node its last box ran on is kept for its facts all the same.
    if let Some(node) = infra_node {
        keep_box_facts(&forge.root.dir, &job.repo, run, &pj.id, Some(node), None);
    }
    let facts = job_facts(log, &forge.root.dir, &job.repo, run, &pj.id);
    // A job that passed (quarantined failures, say), was skipped or waits on another run has none.
    let cause = kind.filter(|_| matches!(status, "fail" | "error"));
    JobVerdict { status, summary, steps, mf_setup, infra, warnings, facts, cause }
}

/// The checkout's tracked regular files that are LFS pointers, as (path in the checkout, oid).
///
/// `git ls-files` names the blobs and `git cat-file --batch-check` their sizes, so a file too big
/// to be a pointer is never opened; only the small blobs' contents are read and parsed.
fn lfs_pointers(work: &Path) -> Result<Vec<(PathBuf, String)>> {
    let out = Command::new("git").arg("-C").arg(work).args(["ls-files", "-s", "-z"]).output().context("listing the checkout for LFS pointers")?;
    if !out.status.success() {
        bail!("listing the checkout for LFS pointers: git ls-files: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let mut files: Vec<(PathBuf, String)> = vec![];
    for rec in out.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let Some(tab) = rec.iter().position(|b| *b == b'\t') else { continue };
        let mut meta = rec[..tab].split(|b| *b == b' ');
        let mode = meta.next().unwrap_or_default();
        let oid = meta.next().unwrap_or_default();
        // A symlink or submodule isn't a file whose contents are the pointer.
        if !matches!(mode, b"100644" | b"100755") {
            continue;
        }
        let Ok(oid) = std::str::from_utf8(oid) else { continue };
        files.push((PathBuf::from(std::ffi::OsStr::from_bytes(&rec[tab + 1..])), oid.to_string()));
    }
    if files.is_empty() {
        return Ok(vec![]);
    }
    let mut input = Vec::with_capacity(files.len() * 42);
    for (_, oid) in &files {
        writeln!(input, "{oid}")?;
    }
    let sized = crate::git::output_with_input(
        {
            let mut c = Command::new("git");
            c.arg("-C").arg(work).args(["cat-file", "--batch-check"]);
            c
        },
        &input,
    )
    .context("asking git for the checkout's object sizes")?;
    if !sized.status.success() {
        bail!("asking git for the checkout's object sizes: {}", String::from_utf8_lossy(&sized.stderr).trim());
    }
    let mut small = std::collections::HashSet::new();
    for line in String::from_utf8_lossy(&sized.stdout).lines() {
        // `<oid> blob <size>`: anything else (a missing object, another type) can't be a pointer.
        let mut it = line.split(' ');
        let (Some(oid), Some("blob"), Some(size)) = (it.next(), it.next(), it.next()) else { continue };
        let Ok(size) = size.parse::<u64>() else { continue };
        if size < crate::lfs::POINTER_MAX {
            small.insert(oid.to_string());
        }
    }
    let mut pointers = vec![];
    for (path, oid) in files {
        if !small.contains(&oid) {
            continue;
        }
        let Ok(bytes) = std::fs::read(work.join(&path)) else { continue };
        if let Some(p) = crate::lfs::parse_pointer(&bytes) {
            pointers.push((path, p.oid));
        }
    }
    Ok(pointers)
}

/// A forge error's words, for a job's log and summary (the enum itself has no Display).
fn forge_error_text(e: crate::base::Error) -> String {
    use crate::base::Error::*;
    match e {
        BadRequest(m) | Forbidden(m) | NotFound(m) | TooLarge(m) | TooMany(m) | Unavailable(m) => m,
        Refused(v) => v.get("error").and_then(serde_json::Value::as_str).unwrap_or("refused").to_string(),
        Gone(v) => v.get("error").and_then(serde_json::Value::as_str).unwrap_or("expired").to_string(),
        Internal(e) => format!("{e:#}"),
    }
}

/// Replace the checkout's LFS pointer files with their objects, for a job that asked (`lfs: true`).
/// This runs after the checkout and before the job's box or process starts, so every sandbox sees
/// the real files as ordinary checkout contents and neither it nor mf needs git-lfs.
fn materialize_lfs(ctx: &JobCtx, job: &PlannedJob, work: &Path) -> Result<()> {
    let lfs = crate::lfs::Lfs::for_root(&ctx.forge.root).map_err(|e| anyhow::anyhow!("reading [lfs]: {e:?}"))?;
    let Some(lfs) = lfs else {
        bail!("job {}: lfs: true, but LFS isn't enabled on this server (mf.toml has no [lfs])", job.id);
    };
    for (path, oid) in lfs_pointers(work)? {
        let (mut src, _) = lfs.download(ctx.repo_name, &oid).map_err(|e| anyhow::anyhow!("LFS: {}: {}", path.display(), forge_error_text(e)))?;
        let dest = work.join(&path);
        let mut out = std::fs::File::create(&dest).with_context(|| format!("writing the LFS object for {}", path.display()))?;
        std::io::copy(&mut src, &mut out).with_context(|| format!("writing the LFS object for {}", path.display()))?;
    }
    Ok(())
}

/// Runs one of mf's own setup steps for a job's box, and once more if it fails: that failure is
/// mf's, not the job's (mf-cgr: packing a box, writing its files, taking a fetched archive's copy),
/// so it is retried as a box that ended for the infrastructure's sake is, and the log says so in
/// the same words. A second failure is still mf's: the job ends as mf's, its summary starting
/// "mf:" and its result saying `mf_setup`, never as the job's own failure.
fn setup_retrying<T>(log: &Path, mut step: impl FnMut() -> Result<T>) -> Result<T> {
    match step() {
        Ok(v) => Ok(v),
        Err(e) => {
            append_log_best_effort(log, &format!("microforge: retried: mf's own setup failed: {e:#}\n"));
            step().map_err(|e| ci_spawn::setup_failed(format!("{e:#}")))
        }
    }
}

/// A size as mf.toml writes one ("2g", "512m", "1536m") in MiB.
fn parse_mb(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = match n.parse() {
        Ok(n) => n,
        Err(_) => return None,
    };
    match unit.trim_end_matches('b').trim_end_matches('i') {
        "" | "m" => Some(n),
        "g" => Some(n * 1024),
        "k" => Some(n / 1024),
        _ => None,
    }
}

/// A file's last `n` bytes as text (lossy), or None when it can't be read.
fn tail_of(path: &Path, n: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!("mf ci: opening {} to read its tail: {e}", path.display());
            return None;
        }
    };
    let len = match f.metadata() {
        Ok(m) => m.len(),
        Err(e) => {
            eprintln!("mf ci: reading {}'s size: {e}", path.display());
            return None;
        }
    };
    if let Err(e) = f.seek(SeekFrom::Start(len.saturating_sub(n))) {
        eprintln!("mf ci: seeking {}: {e}", path.display());
        return None;
    }
    let mut buf = vec![];
    if let Err(e) = f.read_to_end(&mut buf) {
        eprintln!("mf ci: reading {}'s tail: {e}", path.display());
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// The box's own mean (mf-a0a): the log's last "mf-ci: mean memory" line, which the box script writes
/// after the job ends, always; a job's own line of that kind is never the last, and "unknown" is none.
fn mean_memory_of(log: &str) -> Option<u64> {
    let n = log.lines().rev().find_map(|l| l.strip_prefix("mf-ci: mean memory "))?.split_whitespace().next()?;
    match n.parse() {
        Ok(mb) => Some(mb),
        Err(e) => {
            eprintln!("mf ci: unreadable mean memory {n:?}: {e}");
            None
        }
    }
}

/// The mean memory a job's box reported at its end ("mf-ci: mean memory N MiB"), kept for the
/// reserve its next box asks for (mf-a0a).
fn record_job_memory(ctx: &JobCtx, job: &PlannedJob, log_path: &Path) {
    // Its last 4 KiB: the box's own lines come at the end (the reviewer's note: not the whole log).
    // Never an earlier attempt's (mf-9sp4).
    let len = std::fs::metadata(log_path).map_or(0, |m| m.len());
    let Some(log) = tail_of(log_path, len.saturating_sub(ci_spawn::attempt_start(log_path)).min(4096)) else { return };
    let Some(mb) = mean_memory_of(&log) else { return };
    if let Ok(c) = crate::store::open(&ctx.forge.root.dir)
        && let Err(e) = crate::store::job_memory_add(&c, ctx.repo_name, &job.id, mb, chrono::Utc::now().timestamp())
    {
        eprintln!("mf ci: {}: recording job {} mean memory: {e:#}", ctx.repo_name, job.id);
    }
}

/// What a job's spawned box came to, from its end and what it sent back: its $MF_OUT kept, its
/// published files signed and stored. `sent` and `out_tar` are the feed's upload paths (None when
/// the box may send none), and are used by a run a restart took over as by its first server.
#[allow(clippy::too_many_arguments)]
fn spawn_box_result(ctx: &JobCtx, job: &PlannedJob, log_path: &Path, _timeout: Duration, publish: Option<&workflow::Publish>, sent: Option<&Path>, out_tar: Option<&Path>, end: ci_spawn::BoxEnd) -> Result<Outcome> {
    record_job_memory(ctx, job, log_path);
    // What a published base came to, as its prune reported it, for the queue page and the key's cap
    // (mf-sa6t): only for this job's own publishing directories, filed under mf's key for each, and
    // "cold" from mf's own record of the box's start, never from what a log says.
    if !end.publishing.is_empty()
        && let Ok(log) = std::fs::read(log_path)
        && let Err(e) = crate::ci_prune::record_base(&ctx.forge.root.dir, &end.publishing, &|p| end.warm.1.iter().any(|(d, s)| d == p && *s == "cold"), &String::from_utf8_lossy(log.get(usize::try_from(ci_spawn::attempt_start(log_path)).unwrap_or(usize::MAX)..).unwrap_or_default()))
    {
        eprintln!("mf ci: {}: recording job {} warm base size: {e:#}", ctx.repo_name, job.id);
    }
    // And the node's copy speed, from mf's own timing of the box's start and its report of the bases.
    if let (Some(node), Some(start)) = (end.node.as_deref(), end.start)
        && let Err(e) = crate::ci_prune::record_copy(&ctx.forge.root.dir, node, start)
    {
        eprintln!("mf ci: {}: recording job {} warm copy speed: {e:#}", ctx.repo_name, job.id);
    }
    // Where it ran and how warm, as mf recorded them (mf-bjog), for the job's facts.
    let (warm, dirs) = &end.warm;
    if !dirs.is_empty() {
        let each: Vec<String> = dirs.iter().map(|(p, d)| format!("{p} {d}")).collect();
        append_log_best_effort(log_path, &format!("microforge: warm: as mf recorded it: {}\n", each.join(", ")));
    }
    keep_box_facts(&ctx.forge.root.dir, ctx.repo_name, ctx.run, &job.id, end.node.clone(), *warm);
    if let Some(out_tar) = out_tar {
        if out_tar.with_extension("toobig").exists() {
            log_out(log_path, Ok(OutKept::Dropped(format!("more than {} MiB", OUT_MAX_BYTES >> 20))));
        } else if out_tar.exists() {
            let scratch = out_tar.with_extension("unpacked");
            log_out(log_path, reset_unpack(&scratch).and_then(|()| unpack_out(out_tar, &scratch, &out_dir(log_path))));
        } else if matches!(end.ended, ci_spawn::Ended::Exited(c) if c != 97) {
            // Its job ran to its end, after which the box always sends one (mf-c2uj). Not after 97:
            // the box's own setup failed (its bootstrap, its binds), and none of the job ran.
            log_out(log_path, Ok(OutKept::NotSent));
        }
    }
    Ok(match end.ended {
        ci_spawn::Ended::Exited(0) if publish.is_some() => {
            let sent = sent.context("publishing job's files: its box sent none")?;
            let files = sent.with_extension("unpacked");
            reset_unpack(&files)?;
            std::fs::create_dir_all(&files)?;
            unpack_publish_tar(sent, &files)?;
            publish_or_hold(ctx, job, publish.unwrap(), &files, log_path)?;
            Outcome::Exited(0)
        }
        ci_spawn::Ended::Exited(c) => Outcome::Exited(c),
        ci_spawn::Ended::Box(why) => {
            let why: String = explain_box_end(&why).chars().take(1700).collect();
            crate::ci_worker::append_log(log_path, format!("\nmicroforge: the job's box ended without a status: {why}\n").as_bytes())?;
            Outcome::BoxFailed(-1)
        }
        ci_spawn::Ended::TimedOut => Outcome::TimedOut,
    })
}

/// Replay from the immutable upload, not any partial extraction the old server left.
fn reset_unpack(dir: &Path) -> Result<()> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("clearing upload scratch {}", dir.display())),
    }
}

/// What a job whose box waits for its turn with no thread (mf-8o9.3.2) does with the box's end:
/// called on whichever thread ends it, with what `execute` kept for reading it, and that thread's
/// place under MAX_JOB_THREADS if it has one (mf-8o9.3.5), given back before the run's bookkeeping.
pub(crate) type ParkThen = Box<dyn FnOnce(Result<ci_spawn::BoxEnd>, SpawnKept, Option<ci_spawn::JobThread>) + Send>;

/// What `execute` keeps for a parked job box's end: its working directory (removed when this is
/// dropped) and where the box's uploads go.
pub(crate) struct SpawnKept {
    _tmp: tempfile::TempDir,
    pub(crate) sent: std::path::PathBuf,
    pub(crate) out_tar: std::path::PathBuf,
}

/// A partial checkout's origin URL as mf leaves it (mf-ggmp): no URL git can fetch from, so a box
/// whose run.sh didn't set it fails saying so rather than fetching from somewhere else.
const ORIGIN_UNSET: &str = "mf-feed:origin-not-set";

/// run.sh's first lines (mf-ggmp): the checkout's origin is the job feed's `origin`, where its
/// missing blobs come from. Only a partial checkout has an origin to set.
const ORIGIN_LINES: &str = "# The checkout's missing blobs come from its own repo, through the job feed (mf-ggmp).\nif git -C \"$MF_BOX/work\" config remote.origin.url >/dev/null 2>&1; then git -C \"$MF_BOX/work\" config remote.origin.url \"$MF_FEED/origin\"; fi\n";

/// Whether `candidate` (a merge queue candidate's ref) names `sha` in the bare repo `repo` now
/// (mf-9yp): a candidate the queue has since replaced or dropped no longer does.
pub(crate) fn candidate_is(repo: &Path, candidate: &str, sha: &str) -> bool {
    Command::new("git").arg("--git-dir").arg(repo).args(["rev-parse", "--verify", "--quiet", &format!("{candidate}^{{commit}}")]).output().is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == sha)
}

/// A merge queue candidate's ref, when it is a real candidate run: `refs/mf/queue/<digits>` and
/// it still names this run's commit.
fn queue_candidate_ref<'a>(ctx: &JobCtx<'a>) -> Option<&'a str> {
    ctx.candidate.filter(|r| ci_spawn::queue_candidate(r) && candidate_is(ctx.repo, r, ctx.sha))
}

/// `MF_QUEUE_CANDIDATE=1` only for a real candidate; a profile's env cannot set it on a branch or
/// main run (mf-hpwj).
fn set_queue_candidate_env(env: &mut BTreeMap<String, String>, candidate: bool) {
    env.remove("MF_QUEUE_CANDIDATE");
    if candidate {
        env.insert("MF_QUEUE_CANDIDATE".into(), "1".into());
    }
}

/// git for a job's checkout, with an identity of its own. A checkout writes the HEAD reflog, which
/// names the committer; with none configured git looks the machine's name up, and in a box with no
/// network of its own that lookup waits out its 5 s timeout, once per git command that writes a
/// ref (mf-8sr.7: 5 s of every CI run in the e2e tests, 12 s of a branch run's 6 s to its box).
///
/// It runs no LFS filters, whatever the machine's system or global config says (mf-xhkq):
/// `git lfs install --system` makes a checkout fetch each LFS file from an origin that can't
/// serve it, and fail. The checkout holds the pointers; `lfs: true` fills them from mf's store.
/// `-c` wins over every config file, and the rest of the machine's config still counts.
pub(crate) fn checkout_git() -> Command {
    let mut c = Command::new("git");
    for kv in ["filter.lfs.process=", "filter.lfs.smudge=", "filter.lfs.clean=", "filter.lfs.required=false"] {
        c.args(["-c", kv]);
    }
    c.env("GIT_COMMITTER_NAME", "microforge").env("GIT_COMMITTER_EMAIL", "mf@localhost").env("GIT_AUTHOR_NAME", "microforge").env("GIT_AUTHOR_EMAIL", "mf@localhost");
    c
}

/// Whether the clone at `work` has the commit, asked without fetching it. In a partial clone most
/// questions about a missing object (`cat-file -e` among them) make git fetch it, naming nothing it
/// has, so the server packs the whole history again (mf-0eht). `rev-list --missing` turns that off,
/// also in git 2.39, which has no GIT_NO_LAZY_FETCH.
fn holds_commit(work: &Path, sha: &str) -> bool {
    Command::new("git").arg("-C").arg(work).args(["rev-list", "--quiet", "--no-walk", "--missing=allow-any", &format!("{sha}^{{commit}}")]).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// One job: a fresh checkout, the job's steps as a script outside it, run in
/// the sandbox with the profile's paths and env.
///
/// `park`: on a spawn sandbox, the job's box waits for its turn with no thread (mf-8o9.3.2): once
/// its payload is packed, `execute` takes `park` (leaving None), parks the box in the line and
/// returns at once; `park` then gets the box's end, and the Outcome returned means nothing.
fn execute(ctx: &JobCtx, job: &PlannedJob, log_path: &Path, sandbox: &Sandbox, profile: &Profile, timeout: Duration, park: &mut Option<ParkThen>) -> Result<(Outcome, Option<String>)> {
    std::fs::create_dir_all(ctx.work)?;
    let tmp = tempfile::Builder::new().prefix(&work_prefix(me())).tempdir_in(ctx.work)?;
    // A box's /workspace is a copy of `box/`: its checkout, script and prelude, nothing else.
    let boxdir = tmp.path().join("box");
    std::fs::create_dir(&boxdir)?;
    let work = boxdir.join("work");
    // --no-local: git packs the objects for the clone rather than copying the
    // bare repo's files, so a gc there (git runs one after pushes and note
    // writes) can't remove a file mid-copy, which left jobs side by side
    // finding their commit missing. It also shares no object files with it.
    let run_git = |args: &[&str], dir: Option<&Path>| -> Result<()> {
        let mut c = checkout_git();
        if let Some(d) = dir {
            c.arg("-C").arg(d);
        }
        let out = c.args(args).output()?;
        if !out.status.success() {
            bail!("could not check out {}: git {}: {}", ctx.sha, args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    };
    // One of a few at once, in the line's order (mf-my1p): each clone reads the repo's whole pack
    // into the box's memory.
    let place = ci_spawn::checkout_place();
    #[cfg(test)]
    let _seen = {
        // Counted apart from the places, and held a moment so jobs that start together overlap.
        struct Seen<'a>(&'a Path);
        impl Drop for Seen<'_> {
            fn drop(&mut self) {
                ci_spawn::checkout_seen(self.0, false);
            }
        }
        ci_spawn::checkout_seen(ctx.repo, true);
        std::thread::sleep(Duration::from_millis(50));
        Seen(ctx.repo)
    };
    // A spawned box's checkout is partial (mf-ggmp): every commit and tree, and only the blobs its
    // commit checks out, so its payload is far smaller than the repo's pack. The rest are fetched
    // when the job reads them (`git show <old>:<file>`, `git diff main`), from its own repo through
    // the job feed (ci_spawn's serve_origin), for as long as its box has its slot. The other
    // sandboxes have no feed to fetch from: their checkouts stay whole.
    let partial = matches!(sandbox, Sandbox::Spawn(_));
    let repo = ctx.repo.to_string_lossy();
    let work_s = work.to_string_lossy();
    let mut clone = vec!["clone", "--quiet", "--no-local", "--no-checkout"];
    if partial {
        clone.extend(["--filter=blob:none", "--upload-pack", "git -c uploadpack.allowFilter=true upload-pack"]);
    }
    clone.extend([&*repo, &*work_s]);
    // A merge queue candidate (mf-grr.6) is on no branch, only under refs/mf/queue: the clone asks
    // for its ref too, so it comes in the one pack (mf-0eht: a fetch after the clone has the server
    // pack a second time). Should the ref be gone by now, clone without it.
    let asked = queue_candidate_ref(ctx).is_some_and(|r| {
        let spec = format!("remote.origin.fetch=+{r}:refs/remotes/origin/mf-candidate");
        let mut with = clone.clone();
        with.splice(1..1, ["-c", &*spec]);
        run_git(&with, None).is_ok()
    });
    if !asked {
        run_git(&clone, None)?;
    }
    if !holds_commit(&work, ctx.sha) {
        run_git(&["fetch", "--quiet", "--upload-pack", "git -c uploadpack.allowAnySHA1InWant=true -c uploadpack.allowFilter=true upload-pack", "origin", ctx.sha], Some(&work))?;
    }
    run_git(&["-c", "advice.detachedHead=false", "checkout", "--quiet", "--detach", ctx.sha], Some(&work))?;
    if job.lfs {
        materialize_lfs(ctx, job, &work)?;
    }
    run_git(&["remote", "remove", "origin"], Some(&work))?;
    if partial {
        // Its origin again, with no refs to fetch: only the promisor its missing blobs come from.
        // The box's run.sh points the URL at its feed (ORIGIN_LINES); until then it names nothing.
        for (k, v) in [("remote.origin.url", ORIGIN_UNSET), ("remote.origin.promisor", "true"), ("remote.origin.partialclonefilter", "blob:none"), ("extensions.partialClone", "origin")] {
            run_git(&["config", k, v], Some(&work))?;
        }
    }
    // A local main, so jobs can compare against it (e.g. "what changed").
    if let Some(m) = ctx.main {
        run_git(&["branch", "--force", "main", m], Some(&work))?;
    }
    #[cfg(test)]
    drop(_seen);
    drop(place);
    let script = boxdir.join("job.sh");

    let mut env = profile.env.clone();
    env.insert("MF_SHA".into(), ctx.sha.into());
    env.insert("MF_REF".into(), ctx.git_ref.into());
    env.insert("MF_JOB".into(), job.id.clone());
    env.insert("MF_JOB_TIMEOUT_S".into(), timeout.as_secs().max(1).to_string());
    if !ctx.mark.is_empty() {
        env.insert(crate::marks::ENV.into(), ctx.mark.into());
    }
    if let Some(m) = ctx.main {
        env.insert("MF_BASE".into(), m.into());
    }
    set_queue_candidate_env(&mut env, queue_candidate_ref(ctx).is_some());

    // Its prior failures (mf-zgot): a file beside job.sh, said in its log, and where the box
    // finds it (below).
    let (prior, prior_said) = prior_failures_for(ctx, job, &boxdir);
    // mf's own setup, before the job's box: its log and its files in the box. A failure here is
    // mf's, not the job's, so each is tried once more and a second failure is reported as mf's
    // (mf-cgr); the log says so in the same words a retried box's does.
    let log = setup_retrying(log_path, || {
        if ctx.retry.is_some() {
            // The first attempt's log is kept, with the line that says why it runs again.
            return crate::ci_worker::open_log_to_append(log_path);
        }
        let mut log = crate::ci_worker::create_log(log_path)?;
        if let Some(n) = &job.notice {
            std::io::Write::write_all(&mut log, format!("{n}\n").as_bytes())?;
        }
        std::io::Write::write_all(&mut log, prior_said.as_bytes())?;
        Ok(log)
    })?;
    setup_retrying(log_path, || Ok(std::fs::write(&script, workflow::script(job))?))?;
    let prior_file = prior_failures_env(&prior, sandbox, &boxdir, &mut env);
    let publish = job.publish.as_ref().filter(|_| ctx.may_publish);
    if job.publish.is_some() && !ctx.may_publish {
        setup_retrying(log_path, || crate::ci_worker::append_log(log_path, b"microforge: this job publishes only in a run on main; it publishes nothing here\n"))?;
    }
    if let Sandbox::Spawn(r) = sandbox {
        // What this repo's boxes may fetch of this forge's git (mf-zpy): the job's box, and its
        // fetch box (through GIT_READS, set for this thread while the job runs).
        let git_reads = r.git.for_repo(ctx.repo_name, &ctx.forge.root.repos_dir());
        GIT_READS.with(|g| *g.borrow_mut() = git_reads.clone());
        let mut prelude = box_prelude_in(&env, "\"$MF_BOX\"", &profile.ro_binds, &profile.overlays);
        prelude = git_lines_first(&prelude, &r.git.box_lines(git_reads.as_ref()));
        if prior_file.is_some() {
            prelude = git_lines_first(&prelude, &format!("export MF_PRIOR_FAILURES=\"$MF_BOX/{}\"\n", crate::prior_failures::FILE));
        }
        prelude = git_lines_first(&prelude, ORIGIN_LINES);
        // The job's box (never its fetch box) also fetches its checkout's missing blobs (mf-ggmp).
        let job_git = ci_spawn::GitReads::with_origin(git_reads.clone(), &ctx.forge.root.repos_dir(), ctx.repo);
        // Warm directories (mf-9yp): wicket mounts each key's last published build at its path, so
        // cargo rebuilds only what changed since. The job's own `warm:` (mf-9yp.1), else its
        // profile's warm cargo target directory.
        let warm_decl = warm_declared(job, profile);
        // A path the profile links or copies into the box is the profile's: a warm mount there
        // would fight it, so that directory starts without one.
        let (warm_decl, clash): (Vec<_>, Vec<_>) = warm_decl.into_iter().partition(|w| !profile.ro_binds.iter().chain(&profile.overlays).any(|(_, at)| paths_meet(Path::new(&w.path), at)));
        for w in &clash {
            setup_retrying(log_path, || crate::ci_worker::append_log(log_path, format!("microforge: warm: {} is where the runner profile puts a path of its own: no warm directory there\n", w.path).as_bytes()))?;
        }
        let exports: String = warm_decl.iter().filter_map(|w| w.env.as_ref().map(|k| format!("export {k}={}\n", w.path))).collect();
        if !exports.is_empty() {
            prelude = git_lines_first(&prelude, &exports);
        }
        if !warm_decl.is_empty() {
            // What the box finds there at start says whether a base was mounted (mf-9yp.2).
            // Its bootstrap runs it and posts it to mf before the job starts (mf-bjog).
            let paths: Vec<&str> = warm_decl.iter().map(|w| w.path.as_str()).collect();
            let probe = ci_spawn::warm_probe(&paths);
            setup_retrying(log_path, || Ok(std::fs::write(boxdir.join(ci_spawn::WARM_PROBE_FILE), &probe)?))?;
            // And the checkout is newer than any base mounted there (mf-hkqy).
            prelude = git_lines_first(&prelude, ci_spawn::warm_fresh_sources());
        }
        if let Some(p) = publish {
            prelude = with_publish_upload(&prelude, "\"$MF_BOX\"", &p.files);
        }
        prelude = with_out_upload(&prelude, "\"$MF_BOX\"");
        setup_retrying(log_path, || Ok(std::fs::write(boxdir.join("run.sh"), &prelude)?))?;
        let feed = ci_spawn::Feed::shared(r.feed_port)?;
        feed.offer_to_children(&r.gateway)?;
        let name = box_name(job);
        if let (true, Some(f)) = (profile.fetch, &r.fetch)
            && let Some(failed) = fetch_crates(r, &fetch_for_job(&work, f, &job.id)?, feed, &work, &boxdir, profile, &name, ctx.run, log_path, &ctx.forge.root.dir)?
        {
            return Ok((failed, None));
        }
        // It reserves its job's recent mean memory, at most its limit (mf-a0a); none yet, its limit.
        let memory_reserve = match crate::store::open(&ctx.forge.root.dir) {
            Ok(c) => match crate::store::job_memory_reserve(&c, ctx.repo_name, &job.id) {
                Ok(mb) => mb.filter(|&mb| parse_mb(&profile.boxed.memory).is_none_or(|limit| mb < limit)),
                Err(e) => {
                    eprintln!("mf ci: {}: reading job {} memory reserve: {e:#}", ctx.repo_name, job.id);
                    None
                }
            },
            Err(e) => {
                eprintln!("mf ci: {}: opening the store for job {} memory reserve: {e:#}", ctx.repo_name, job.id);
                None
            }
        };
        // Only a run on main or of a merge queue candidate publishes a new base (never a branch's:
        // its build scripts are untrusted), whatever its workflow declares.
        let warm_paths: Vec<&str> = warm_decl.iter().map(|w| w.path.as_str()).collect();
        // A candidate's run is on its branch's ref, with the candidate ref the queue spooled it
        // with (never a push's), still naming this commit: only mf writes refs/mf/.
        let candidate = queue_candidate_ref(ctx);
        let mut warm = ci_spawn::warm_dirs_at(ctx.repo_name, &job.id, &warm_paths, profile.boxed.image.as_deref(), env.get("RUSTUP_TOOLCHAIN").map(String::as_str), candidate.unwrap_or(ctx.git_ref));
        // On main, only of a commit that is on main (mf-22u), as a publishing job's files are. A
        // candidate isn't on main yet: it is the commit main fast-forwards to.
        for w in &mut warm {
            w.publish &= ctx.may_publish || candidate.is_some();
        }
        crate::ci_prune::write(&boxdir, &warm, |key| crate::ci_prune::cap_for(&ctx.forge.root.dir, key), crate::ci_prune::slowest_bps(&ctx.forge.root.dir))?;
        let child = ci_spawn::Child { name: &name, image: profile.boxed.image.as_deref(), memory: &profile.boxed.memory, cpus: profile.boxed.cpus, reach: &[], job_box: true, nodes: ci_spawn::Nodes { prefer: &profile.prefer, only: &profile.only, ..Default::default() }, git: Some(&job_git), memory_reserve, cpus_reserve: profile.cpu_reserve.for_job(ctx.repo_name, &job.id, profile.boxed.cpus), warm: &warm, zone: None };
        let sent = tmp.path().join("publish.tar");
        let out_tar = tmp.path().join("out.tar");
        if let Some(then) = park.take() {
            let result = publish.map(|_| sent.clone());
            let kept = SpawnKept { _tmp: tmp, sent, out_tar: out_tar.clone() };
            ci_spawn::run_parked(r, feed, &child, &boxdir, log_path, timeout, result.as_deref(), Some(&out_tar), &ctx.forge.root.dir, ctx.retry, Box::new(move |end, slot| then(end, kept, slot)));
            return Ok((Outcome::Exited(0), None));
        }
        // A box that ended for the infrastructure's sake runs once more on another node (mf-30k);
        // a real exit code is the job's own failure, and is reported as it is.
        let end = ci_spawn::run_retrying(r, feed, &child, &boxdir, log_path, timeout, publish.map(|_| sent.as_path()), Some(&out_tar), &ctx.forge.root.dir, |e, _| ci_spawn::job_infrastructure(e))?;
        return spawn_box_result(ctx, job, log_path, timeout, publish, publish.map(|_| sent.as_path()), Some(&out_tar), end).map(|outcome| (outcome, None));
    }
    // $MF_OUT (mf-pvx.1): beside the checkout, not in it. A wicket run's files stay in its box,
    // so that sandbox gets none.
    let out = boxdir.join("out");
    std::fs::create_dir(&out)?;
    let mut cmd = match sandbox {
        Sandbox::Bwrap => {
            let mut c = Command::new("bwrap");
            c.args(["--ro-bind", "/usr", "/usr"])
                .args(["--symlink", "usr/bin", "/bin"])
                .args(["--symlink", "usr/sbin", "/sbin"])
                .args(["--symlink", "usr/lib", "/lib"])
                .args(["--symlink", "usr/lib64", "/lib64"])
                .args(["--ro-bind", "/etc", "/etc"])
                .args(["--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp"]);
            for (host, inside) in &profile.ro_binds {
                c.arg("--ro-bind").arg(host).arg(inside);
            }
            for (host, inside) in &profile.overlays {
                c.arg("--overlay-src").arg(host).arg("--tmp-overlay").arg(inside);
            }
            c.arg("--bind").arg(&work).arg("/work");
            c.arg("--bind").arg(&out).arg("/mf/out");
            c.arg("--ro-bind").arg(&script).arg("/mf/job.sh");
            if let Some(p) = &prior_file {
                c.arg("--ro-bind").arg(p).arg(format!("/mf/{}", crate::prior_failures::FILE));
            }
            c.args(["--chdir", "/work", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv"]);
            for (k, v) in &env {
                c.arg("--setenv").arg(k).arg(v);
            }
            c.args(["--setenv", "MF_WORK", "/work", "--setenv", "MF_OUT", "/mf/out"]).args(["bash", "/mf/job.sh"]);
            c
        }
        Sandbox::Wicket(w) => {
            let prelude = box_prelude_in(&env, "/workspace", &profile.ro_binds, &profile.overlays);
            setup_retrying(log_path, || Ok(std::fs::write(boxdir.join("run.sh"), &prelude)?))?;
            let manifest = tmp.path().join("job.yaml");
            std::fs::write(&manifest, box_manifest(job, &profile.boxed, timeout)?)?;
            let mut c = Command::new(&w.bin);
            c.arg("run").arg("--workdir").arg(&boxdir);
            if let Some(n) = &w.node {
                c.arg("--node").arg(n);
            }
            c.arg(&manifest).env_clear();
            // Only what wicket itself needs to find its daemon; never mf's own environment.
            for k in ["PATH", "HOME", "WICKET_HOME", "WICKET_SOCKET", "XDG_RUNTIME_DIR"] {
                if let Some(v) = std::env::var_os(k) {
                    c.env(k, v);
                }
            }
            c
        }
        Sandbox::Off => bail!("CI is off on this server"),
        Sandbox::Spawn(_) => unreachable!("handled above"),
        Sandbox::None => {
            let mut c = Command::new("bash");
            c.arg(&script).current_dir(&work).env_clear().envs(&env).env("HOME", tmp.path()).env("MF_WORK", &work).env("MF_OUT", &out);
            c
        }
    };
    cmd.stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    let boxed = matches!(sandbox, Sandbox::Wicket(_));
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            if matches!(sandbox, Sandbox::Bwrap)
                && e.kind() == std::io::ErrorKind::NotFound
                && let Some(text) = crate::ci_settings::bwrap_job_error(&crate::ci_settings::BwrapCheck::Missing)
            {
                bail!("{text}");
            }
            return Err(anyhow::Error::new(e).context(sandbox_start_context(sandbox)));
        }
    };
    box_started_now();
    // A box stops itself at its zone's timeout; mf waits a little longer for it.
    let deadline = Instant::now() + timeout + if boxed { BOX_GRACE } else { Duration::ZERO };
    loop {
        if let Some(st) = child.try_wait()? {
            let code = st.code().unwrap_or(-1);
            let bwrap_hint = if matches!(sandbox, Sandbox::Bwrap) && code != 0 { note_bwrap_failed(log_path) } else { None };
            let outcome = match (boxed, code) {
                (true, 0) => Outcome::Exited(0),
                (true, c) => Outcome::BoxFailed(c),
                (false, c) => Outcome::Exited(c),
            };
            if !boxed {
                log_out(log_path, collect_out(&out, &out_dir(log_path)));
            }
            if let (Some(p), Outcome::Exited(0)) = (publish, &outcome) {
                if boxed {
                    bail!("publish: needs sandbox = \"spawn\", \"bwrap\" or \"none\" (a wicket run's files stay in its box)");
                }
                publish_or_hold(ctx, job, p, &work, log_path)?;
            }
            return Ok((outcome, bwrap_hint));
        }
        // Its run was stopped (mf-b5a): a decided or unneeded run's job ends here, not at its timeout.
        if ci_spawn::run_stopped() {
            match boxed {
                true => stop(&mut child),
                false => terminate_child(&mut child),
            }
            return Ok((Outcome::BoxFailed(-1), None));
        }
        if Instant::now() >= deadline {
            match boxed {
                true => stop(&mut child),
                false => terminate_child(&mut child),
            }
            return Ok((Outcome::TimedOut, None));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
pub(crate) use tests::{after_claim, while_planned};

#[cfg(test)]
mod tests {

    /// A job's checkout names its committer itself (mf-8sr.7): without one git looks the host's
    /// name up for the HEAD reflog, which waits 5 s in a box with no network.
    #[test]
    fn a_jobs_checkout_git_has_an_identity_of_its_own() {
        let t = tempfile::tempdir().unwrap();
        let ident = |mut c: std::process::Command| {
            let o = c.args(["var", "GIT_COMMITTER_IDENT"]).env("HOME", t.path()).env("GIT_CONFIG_NOSYSTEM", "1").env_remove("EMAIL").output().unwrap();
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        assert!(ident(checkout_git()).starts_with("microforge <mf@localhost> "), "{}", ident(checkout_git()));
    }

    /// A machine with `git lfs install --system` (or --global) doesn't run the filters on a job's
    /// checkout (mf-xhkq): it holds the pointer as committed. The filters here always fail, as
    /// git-lfs does when the clone's origin can't serve it.
    #[test]
    fn a_jobs_checkout_runs_no_lfs_filters() {
        let t = tempfile::tempdir().unwrap();
        let config = t.path().join("gitconfig");
        std::fs::write(&config, "[filter \"lfs\"]\n\tprocess = false\n\tsmudge = false\n\tclean = false\n\trequired = true\n").unwrap();
        let (src, work) = (t.path().join("src"), t.path().join("work"));
        let git = |mut c: std::process::Command, dir: &Path, args: &[&str]| {
            let o = c.arg("-C").arg(dir).args(args).env_remove("GIT_CONFIG_NOSYSTEM").env("HOME", t.path()).output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        let plain = || {
            let mut c = std::process::Command::new("git");
            c.env("GIT_CONFIG_SYSTEM", "/dev/null").env("GIT_CONFIG_GLOBAL", "/dev/null");
            c
        };
        let pointer = "version https://git-lfs.github.com/spec/v1\noid sha256:0000000000000000000000000000000000000000000000000000000000000000\nsize 1\n";
        std::fs::create_dir(&src).unwrap();
        git(plain(), &src, &["init", "--quiet"]);
        std::fs::write(src.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
        std::fs::write(src.join("a.bin"), pointer).unwrap();
        git(plain(), &src, &["add", "."]);
        git(plain(), &src, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "--quiet", "-m", "c"]);
        for (var, other) in [("GIT_CONFIG_SYSTEM", "GIT_CONFIG_GLOBAL"), ("GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM")] {
            let ci = || {
                let mut c = checkout_git();
                c.env(var, &config).env(other, "/dev/null");
                c
            };
            let _ = std::fs::remove_dir_all(&work);
            git(ci(), t.path(), &["clone", "--quiet", "--no-local", "--no-checkout", src.to_str().unwrap(), work.to_str().unwrap()]);
            git(ci(), &work, &["checkout", "--quiet", "--detach", "HEAD"]);
            assert_eq!(std::fs::read_to_string(work.join("a.bin")).unwrap(), pointer, "{var}");
        }
    }

    #[test]
    fn a_spawn_error_names_the_sandbox_that_was_started() {
        let none = sandbox_start_context(&Sandbox::None);
        assert!(none.contains("bash") && none.contains("sandbox = \"none\"") && !none.contains("wicket"), "{none}");
        let wicket = sandbox_start_context(&Sandbox::Wicket(crate::ci_settings::WicketRunner { bin: "w".into(), node: None }));
        assert!(wicket.contains("wicket installed") && wicket.contains("wicket operator"), "{wicket}");
        assert_eq!(sandbox_start_context(&Sandbox::Bwrap), "starting the job with bubblewrap");
    }

    #[test]
    fn recovery_sweeps_the_temporary_files_a_dead_mf_left_in_work() {
        // mf-6om1: a server's start (its recovery) takes what a killed mf's uploads left in work/.
        let f = crate::testfx::fx();
        let work = f.forge.root.work_dir();
        std::fs::create_dir_all(&work).unwrap();
        let old = work.join(format!("{}deadbeef", crate::lfs::TMP_PREFIX));
        std::fs::write(&old, vec![1u8; 1 << 20]).unwrap();
        std::fs::File::open(&old).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 3600)).unwrap();
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        assert!(!old.exists(), "the dead mf's temporary file went at start");
    }

    #[test]
    fn recovery_leaves_a_live_workers_directories_and_runs_alone() {
        let t = tempfile::tempdir().unwrap();
        let work = t.path().join("work");
        // A little back: a file's time can be coarser than the clock's.
        let since = chrono::Utc::now() - chrono::Duration::seconds(10);
        let mk = |name: &str| std::fs::create_dir_all(work.join(name)).unwrap();
        // This worker's, a live peer's, a gone worker's (all newer than this server), and an
        // older mf's unnamed one, older than this server.
        mk(&format!("{}abc", work_prefix(me())));
        mk(&format!("{}abc", work_prefix("77:aaaaaaaaaaaa")));
        mk(&format!("{}abc", work_prefix("88:bbbbbbbbbbbb")));
        mk("mf-ci-XyZ123");
        std::fs::File::open(work.join("mf-ci-XyZ123")).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(3600)).unwrap();
        mk("mf-ci-Fresh9");
        let alive = vec![me().to_string(), "77:aaaaaaaaaaaa".to_string()];
        assert_eq!(sweep_work(&work, since, &alive, &[]).unwrap(), 2);
        let mut left: Vec<String> = std::fs::read_dir(&work).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        left.sort();
        let mut want = vec![format!("{}abc", work_prefix(me())), format!("{}abc", work_prefix("77:aaaaaaaaaaaa")), "mf-ci-Fresh9".to_string()];
        want.sort();
        assert_eq!(left, want, "the gone worker's and the old unnamed one go");
        // A run note: a live worker's stays running; a gone one's, or an old unnamed one's, ends.
        assert!(!owner_gone(Some("77:aaaaaaaaaaaa"), true, &alive));
        assert!(owner_gone(Some("88:bbbbbbbbbbbb"), false, &alive));
        assert!(owner_gone(None, true, &alive) && !owner_gone(None, false, &alive));
    }

    /// A forge over `f`'s own root whose package store can refuse writes, and a release key.
    fn refusing_store(f: &mut crate::testfx::Fx) -> std::sync::Arc<crate::package_store::CountingStore> {
        moved_on_config(f);
        let key = f.d.path().join("release.pem");
        crate::release::keygen(&key).unwrap();
        std::fs::write(f.forge.root.config.with_file_name(crate::release::FILE), format!("[release]\nkey_file = \"{}\"\nenvironment = \"mf-ci\"\n", key.display())).unwrap();
        let store = std::sync::Arc::new(crate::package_store::CountingStore::new(&f.forge.root.dir));
        f.forge = std::sync::Arc::new(Forge::with_package_store(f.forge.root.clone(), store.clone()));
        store
    }

    /// mf-k72x: a job only a schedule runs, which main already had, publishes from its scheduled run.
    #[test]
    fn a_schedule_only_publisher_that_main_had_publishes_from_its_scheduled_run() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let flow = "on:\n  schedule:\n    - cron: '0 3 * * *'\njobs:\n  build:\n    runs-on: default\n    steps:\n      - run: echo hi > out\n    publish:\n      package: nightly-report\n      version: ${MF_SHA}\n      files: [out]\n";
        let before = f.commit_file("main", Some("main"), ".mf/workflows/nightly.yml", flow);
        let sha = f.commit_file("main", None, "older", "x");
        git::update_ref(&f.bare, &crate::ci_publish::base_ref(&sha), &before, git::ZERO, "test").unwrap();
        let job = Job { pushed_by: "schedule".into(), scheduled: vec!["nightly".into()], ..push_job(MAIN, &sha) };
        run_commit(&f.forge, &job, None).unwrap();
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(n.status, "pass", "{n:?}");
        assert!(f.forge.package_version("r", "nightly-report", &sha).is_ok(), "{n:?}");
    }

    /// mf-k72x: a scheduled run is held to what main's same schedules planned before the merge,
    /// no less strictly than a push's run to what a push did.
    #[test]
    fn a_scheduled_publisher_is_held_to_what_its_schedule_planned_before_the_merge() {
        let f = crate::testfx::fx();
        const NIGHTLY: &str = "schedule: [{cron: '0 3 * * *'}]";
        const PUSH: &str = "push: {branches: [main]}";
        let flow = |on: &str, runs_on: &str, step: &str, publish: &str| format!("on: {{{on}}}\njobs:\n  b:\n    runs-on: {runs_on}\n    steps:\n      - run: {step}\n{publish}");
        let block = |package: &str, sign: &str| format!("    publish:\n      package: {package}\n      version: v\n      files: [a]\n      sign: [{sign}]\n");
        let was = flow(NIGHTLY, "default", "echo one", &block("report", ""));
        let case = std::cell::Cell::new(0);
        // The plan of a commit that changed the workflow from `before` to `after`.
        let planned = |before: &str, after: &str, scheduled: bool| {
            case.set(case.get() + 1);
            // (The comments make each commit change the file.)
            let base = f.commit_file("main", Some("main"), ".mf/workflows/n.yml", &format!("{before}# before {}\n", case.get()));
            let sha = f.commit_file("main", None, ".mf/workflows/n.yml", &format!("{after}# after {}\n", case.get()));
            git::update_ref(&f.bare, &crate::ci_publish::base_ref(&sha), &base, git::ZERO, "test").unwrap();
            let fired = vec!["n".to_string()];
            let trigger = if scheduled { workflow::Trigger::Schedule(&fired) } else { workflow::Trigger::Push };
            let mut p = workflow::plan_for(&workflow_files(&f.bare, &sha).unwrap(), "main", trigger).unwrap();
            publish_from_main_before(&f.bare, &sha, trigger, &mut p);
            p.remove(0)
        };
        let package = |j: &PlannedJob| j.publish.as_ref().map(|p| (p.package.clone(), p.sign.clone()));
        let report = Some(("report".to_string(), vec![]));
        // Unchanged, or only its cron string changed: it publishes.
        for after in [was.clone(), was.replace("0 3 * * *", "30 4 * * *")] {
            let j = planned(&was, &after, true);
            assert_eq!((package(&j), &j.unpublished), (report.clone(), &None), "{after}");
        }
        // Its publish block, what it signs or where it runs changed: main before's job, whole.
        for after in [
            flow(NIGHTLY, "default", "echo one", &block("other", "")),
            flow(NIGHTLY, "default", "echo one", &block("report", "a")),
            flow(NIGHTLY, "host", "echo one", &block("report", "")),
            flow(NIGHTLY, "default", "echo two", &block("report", "")),
        ] {
            let j = planned(&was, &after, true);
            assert_eq!((package(&j), j.runs_on.as_str(), j.steps[0].run.as_str(), &j.unpublished), (report.clone(), "default", "echo one", &None), "{after}");
        }
        // Main before's schedule didn't plan it as a publisher: it was a push's only, gets its
        // schedule in this merge; or it published nothing then.
        for before in [flow(PUSH, "default", "echo one", &block("report", "")), flow(NIGHTLY, "default", "echo one", "")] {
            let j = planned(&before, &was, true);
            assert!(j.publish.is_none() && j.unpublished.as_deref().unwrap().contains("had no such scheduled publishing job"), "{before}: {j:?}");
        }
        // Main before's workflows can't be read: nothing is published.
        let j = planned("jobs: [", &was, true);
        assert!(j.publish.is_none() && j.unpublished.as_deref().unwrap().contains("can't be read"), "{j:?}");
        // A push's run reads a push's plan, as before.
        let both = format!("{PUSH}, {NIGHTLY}");
        let pushed = flow(PUSH, "default", "echo one", &block("report", ""));
        let j = planned(&pushed, &flow(&both, "default", "echo one", &block("report", "")), false);
        assert_eq!(package(&j), report);
        let j = planned(&was, &pushed, false);
        assert!(j.publish.is_none() && j.unpublished.as_deref().unwrap().contains("had no such publishing job"), "{j:?}");
    }

    /// mf-k72x: a publish mf took away shows in the job's summary, however the job ended.
    #[test]
    fn a_job_whose_publish_block_was_taken_away_says_so_in_its_summary() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let publish = "    publish:\n      package: nightly-report\n      version: ${MF_SHA}\n      files: [out]\n";
        let flow = format!("on:\n  schedule: [{{cron: '0 3 * * *'}}]\njobs:\n  good:\n    runs-on: default\n    steps:\n      - run: echo hi > out\n{publish}  bad:\n    runs-on: default\n    steps:\n      - run: exit 3\n{publish}  after:\n    runs-on: default\n    needs: bad\n    steps:\n      - run: 'true'\n{publish}");
        let before = f.commit_file("main", Some("main"), "older", "x");
        let sha = f.commit_file("main", None, ".mf/workflows/nightly.yml", &flow);
        git::update_ref(&f.bare, &crate::ci_publish::base_ref(&sha), &before, git::ZERO, "test").unwrap();
        let job = Job { pushed_by: "schedule".into(), scheduled: vec!["nightly".into()], ..push_job(MAIN, &sha) };
        run_commit(&f.forge, &job, None).unwrap();
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        let why = format!("; publishes nothing: main before this merge ({}) had no such scheduled publishing job", &before[..12]);
        let said = |name: &str| n.jobs.iter().find(|j| j.job == name).and_then(|j| j.summary.clone()).unwrap();
        assert_eq!(said("nightly/good"), format!("exit 0{why}"), "{n:?}");
        assert_eq!(said("nightly/bad"), format!("exit 3{why}"), "{n:?}");
        assert_eq!(said("nightly/after"), format!("needs nightly/bad, which did not pass{why}"), "{n:?}");
        assert!(f.forge.package_version("r", "nightly-report", &sha).is_err(), "{n:?}");
    }

    /// A workflow with one publishing job of `package`, started by `on`; signed if `sign`.
    fn publishing_flow(on: &str, package: &str, sign: bool) -> String {
        let sign = if sign { "      sign: [app-1.0.0-x]\n" } else { "" };
        format!("on: {{{on}}}\njobs:\n  build:\n    steps:\n      - run: 'true'\n    publish:\n      package: {package}\n      version: ${{MF_SHA}}\n      files: [app-1.0.0-x]\n{sign}")
    }

    const ON_PUSH: &str = "push: {branches: [main]}";
    const ON_SCHEDULE: &str = "schedule: [{cron: '0 3 * * *'}]";

    fn upload(f: &crate::testfx::Fx, p: &crate::config::Principal, package: &str, version: &str, file: &str) -> crate::base::Result<()> {
        f.forge.package_upload(p, "r", package, version, file, &mut file.as_bytes()).map(|_| ())
    }

    fn ci_principal() -> crate::config::Principal {
        crate::config::Principal { user: CI_PUBLISHER.into(), role: crate::config::Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false }
    }

    #[test]
    fn the_publishers_of_every_trigger_make_their_packages_cis() {
        let f = crate::testfx::fx();
        // No workflows: nothing is CI's.
        upload(&f, &f.owner, "weekly-main", "before", "a").unwrap();
        for (file, on, package, sign) in [("app", ON_PUSH, "app-main", true), ("weekly", ON_SCHEDULE, "weekly-main", true), ("queued", "merge_queue: {}", "queue-report", false)] {
            f.commit_file("main", Some("main"), &format!(".mf/workflows/{file}.yml"), &publishing_flow(on, package, sign));
        }
        assert_eq!(crate::ci_publish::ci_packages(&f.bare).unwrap(), ["app-main", "app-release", "queue-report", "weekly-main", "weekly-release"]);
        for package in ["app-main", "app-release", "queue-report", "weekly-main", "weekly-release"] {
            let e = upload(&f, &f.owner, package, "v", "a").unwrap_err();
            assert!(format!("{e:?}").contains("only CI creates its versions"), "{package}: {e:?}");
        }
        upload(&f, &f.owner, "other", "v", "a").unwrap();
        // What tags release is as before: a push's builds only.
        let signed: Vec<String> = crate::ci_publish::signed_publishes(&f.bare).unwrap().into_iter().map(|p| p.package).collect();
        assert_eq!(signed, ["app-main"]);
    }

    #[test]
    fn a_workflows_publish_block_is_checked_only_where_main_runs_it() {
        let f = crate::testfx::fx();
        // A publish block that doesn't read, in a workflow a push of main never starts and no
        // schedule or merge queue does: not main's to check.
        let bad = "on: {push: {branches: [dev]}}\njobs:\n  build:\n    steps:\n      - run: 'true'\n    publish:\n      package: dev-main\n      version: ${MF_SHA}\n      files: []\n";
        f.commit_file("main", Some("main"), ".mf/workflows/dev.yml", bad);
        assert!(crate::ci_publish::publishers(&f.bare).unwrap().is_empty());
        assert!(crate::ci_publish::ci_packages(&f.bare).unwrap().is_empty());
        // A good one in such a workflow is still CI's.
        f.commit_file("main", Some("main"), ".mf/workflows/side.yml", &publishing_flow("push: {branches: [side]}", "side-main", false));
        assert_eq!(crate::ci_publish::ci_packages(&f.bare).unwrap(), ["side-main"]);
        // In a workflow main does run: broken, named.
        for on in [ON_PUSH, "pull_request: {}", "push: {}", ON_SCHEDULE, "merge_queue: {}"] {
            let flow = publishing_flow(on, "app-main", false).replace("files: [app-1.0.0-x]", "files: []");
            f.commit_file("main", Some("main"), ".mf/workflows/app.yml", &flow);
            let e = crate::ci_publish::publishers(&f.bare).unwrap_err();
            assert!(matches!(&e, crate::ci_publish::Unknown::Broken { file, .. } if file == ".mf/workflows/app.yml"), "{on}: {e:?}");
        }
    }

    #[test]
    fn a_workflow_by_name_that_isnt_a_file_is_broken_for_good() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), ".mf/workflows/x.yml/inner", "a\n");
        let e = crate::ci_publish::publishers(&f.bare).unwrap_err();
        assert!(matches!(&e, crate::ci_publish::Unknown::Broken { file, why } if file == ".mf/workflows/x.yml" && why.to_string().contains("not a regular file")), "{e:?}");
        f.commit_file("main", Some("main"), "another.yml", "on: {push: {}}\n");
        f.commit_file("main", Some("main"), "a", "c\n");
        assert!(matches!(crate::ci_publish::publishers(&f.bare), Err(crate::ci_publish::Unknown::Broken { .. })));
    }

    #[test]
    fn a_symlink_workflow_is_refused_by_every_reader() {
        let f = crate::testfx::fx();
        let yaml = publishing_flow(ON_PUSH, "app-main", false);
        std::fs::write(f.d.path().join("w/target"), &yaml).unwrap();
        let oid = f.git(&["hash-object", "-w", "target"]);
        let sha = f.commit_entry("main", Some("main"), "120000", ".mf/workflows/x.yml", &oid);
        let e = crate::ci_publish::publishers(&f.bare).unwrap_err();
        assert!(matches!(&e, crate::ci_publish::Unknown::Broken { file, why } if file == ".mf/workflows/x.yml" && why.to_string().contains("not a regular file (120000 blob)")), "{e:?}");
        for e in [
            format!("{:#}", workflow_files(&f.bare, &sha).unwrap_err()),
            format!("{:#}", workflow_files(&f.bare, &sha).and_then(|f| workflow::plan(&f, "main")).unwrap_err()),
            format!("{:#}", crate::ci_publish::signed_publishes(&f.bare).unwrap_err()),
        ] {
            assert!(e.contains(".mf/workflows/x.yml") && e.contains("not a regular file (120000 blob)"), "{e}");
        }
    }

    #[test]
    fn a_workflow_with_a_non_ascii_name_is_read_and_run() {
        let f = crate::testfx::fx();
        let sha = f.commit_file("main", Some("main"), ".mf/workflows/bu\u{ef}ild.yml", &publishing_flow(ON_PUSH, "bu-main", false));
        let files = workflow_files(&f.bare, &sha).unwrap();
        assert_eq!(files.iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>(), ["bu\u{ef}ild"]);
        let plan = workflow::plan(&files, "main").unwrap();
        assert_eq!(plan.iter().map(|j| j.id.as_str()).collect::<Vec<_>>(), ["bu\u{ef}ild/build"]);
        assert_eq!(crate::ci_publish::ci_packages(&f.bare).unwrap(), ["bu-main"]);
    }

    #[test]
    fn a_tag_and_a_release_wait_for_no_build_that_only_a_schedule_makes() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), ".mf/workflows/app.yml", &publishing_flow(ON_PUSH, "app-main", true));
        let sha = f.commit_file("main", None, ".mf/workflows/weekly.yml", &publishing_flow(ON_SCHEDULE, "weekly-main", true));
        for file in ["app-1.0.0-x", "app-1.0.0-x.sig"] {
            upload(&f, &ci_principal(), "app-main", &sha, file).unwrap();
        }
        let made = f.forge.tag_create(&f.owner, "r", "v1.0.0", None, None).unwrap();
        assert_eq!((made["sha"].as_str(), made["released"].as_array().map(Vec::len)), (Some(sha.as_str()), Some(1)), "{made}");
        let pushed = f.forge.tag_pushed(&f.owner, "r", "v1.0.0-again", &sha).unwrap();
        assert_eq!(pushed["released"][0]["package"], "app-release", "{pushed}");
        // The release holds its tag when its publisher comes to run on a schedule only.
        f.commit_file("main", Some("main"), ".mf/workflows/app.yml", &publishing_flow(ON_SCHEDULE, "app-main", true));
        assert!(f.forge.tag_locked("r", "v1.0.0"));
        assert!(!f.forge.tag_locked("r", "v2.0.0"));
    }

    /// A main whose one workflow signs `app-main` as `version`, and the commit of it.
    fn a_signing_main(f: &crate::testfx::Fx, version: &str) -> String {
        f.commit_file("main", Some("main"), ".mf/workflows/app.yml", &publishing_flow(ON_PUSH, "app-main", true).replace("${MF_SHA}", version))
    }

    fn signed_build(f: &crate::testfx::Fx, p: &crate::config::Principal, version: &str, commit: Option<&str>) {
        for file in ["app-1.0.0-x", "app-1.0.0-x.sig"] {
            f.forge.package_upload_meta(p, "r", "app-main", version, file, &mut file.as_bytes(), None, commit, None).unwrap();
        }
    }

    #[test]
    fn a_tag_releases_only_cis_build_of_its_commit() {
        let f = crate::testfx::fx();
        // A token's version from before main had the publisher.
        f.commit_file("main", Some("main"), "a", "1");
        signed_build(&f, &f.owner, "1.0.0", None);
        let sha = a_signing_main(&f, "1.0.0");
        let refused = |e: crate::base::Error, why: &str| assert!(matches!(e, crate::base::Error::Refused(_)) && format!("{e:?}").contains(why), "{why}: {e:?}");
        let why = "was uploaded by alex, not built by CI";
        refused(f.forge.tag_create(&f.owner, "r", "v1.0.0", Some(&sha), None).unwrap_err(), why);
        refused(f.forge.tag_pushed(&f.owner, "r", "v1.0.0", &sha).unwrap_err(), why);
        refused(f.forge.tag_create(&f.owner, "r", "v1.0.0", None, None).unwrap_err(), "has a signed app-main build");
        // CI's, of another commit.
        f.forge.package_delete(&f.owner, "r", "app-main", "1.0.0").unwrap();
        signed_build(&f, &ci_principal(), "1.0.0", Some(&"2".repeat(40)));
        let why = format!("is the build of commit {}, not of {}", "2".repeat(12), &sha[..12]);
        refused(f.forge.tag_create(&f.owner, "r", "v1.0.0", Some(&sha), None).unwrap_err(), &why);
        refused(f.forge.tag_pushed(&f.owner, "r", "v1.0.0", &sha).unwrap_err(), &why);
        refused(f.forge.tag_create(&f.owner, "r", "v1.0.0", None, None).unwrap_err(), "has a signed app-main build");
        assert!(f.forge.package_version("r", "app-release", "v1.0.0").is_err());
        f.forge.package_delete(&f.owner, "r", "app-main", "1.0.0").unwrap();
        signed_build(&f, &ci_principal(), "1.0.0", Some(&sha));
        assert_eq!(f.forge.tag_create(&f.owner, "r", "v1.0.0", None, None).unwrap()["sha"], sha.as_str());
    }

    #[test]
    fn a_releases_tag_stays_locked_whatever_mains_workflows_say() {
        let f = crate::testfx::fx();
        let sha = a_signing_main(&f, "${MF_SHA}");
        signed_build(&f, &ci_principal(), &sha, Some(&sha));
        f.forge.tag_create(&f.owner, "r", "v1.0.0", None, None).unwrap();
        // A token's version in a package so named is no release.
        upload(&f, &f.owner, "notes-release", "v3.0.0", "a").unwrap();
        let check = || {
            assert!(f.forge.tag_locked("r", "v1.0.0"));
            assert!(!f.forge.tag_locked("r", "v2.0.0"));
            assert!(!f.forge.tag_locked("r", "v3.0.0"));
            assert!(!f.forge.tag_locked("r", "a/b"));
        };
        check();
        f.commit_file("main", Some("main"), ".mf/workflows/bad.yml", "not a workflow");
        check();
        f.commit_file("main", Some("main"), ".mf/workflows/bad.yml", &publishing_flow(ON_PUSH, "other", false));
        f.commit_file("main", Some("main"), ".mf/workflows/app.yml", "on: {push: {}}\njobs:\n  build:\n    steps:\n      - run: 'true'\n");
        check();
        // Half made counts.
        f.forge.package_upload_meta(&ci_principal(), "r", "app-release", "v4.0.0", "a", &mut &b"a"[..], Some(9), None, None).unwrap();
        assert!(f.forge.tag_locked("r", "v4.0.0"));
        // What can't be read locks: a version's record, or the list of packages.
        let packages = f.forge.root.dir.join("packages/r");
        std::fs::create_dir_all(packages.join("app-release/v5.0.0")).unwrap();
        std::fs::write(packages.join("app-release/v5.0.0/version.json"), "{").unwrap();
        assert!(f.forge.tag_locked("r", "v5.0.0"));
        std::fs::rename(&packages, packages.with_extension("away")).unwrap();
        assert!(!f.forge.tag_locked("r", "v2.0.0"));
        std::fs::write(&packages, "a file where the list should be").unwrap();
        assert!(f.forge.tag_locked("r", "v2.0.0"));
    }

    #[test]
    fn a_tag_says_when_its_build_cant_be_read() {
        let f = crate::testfx::fx();
        let sha = a_signing_main(&f, "1.0.0");
        signed_build(&f, &ci_principal(), "1.0.0", Some(&sha));
        std::fs::write(f.forge.root.dir.join("packages/r/app-main/1.0.0/version.json"), "{").unwrap();
        let e = f.forge.tag_create(&f.owner, "r", "v1.0.0", Some(&sha), None).unwrap_err();
        let said = format!("{e:?}");
        assert!(said.contains("can't be read") && !said.contains("has no signed"), "{said}");
    }

    #[test]
    fn a_tag_releases_nothing_while_main_cant_be_read() {
        let f = crate::testfx::fx();
        let sha = a_signing_main(&f, "${MF_SHA}");
        signed_build(&f, &ci_principal(), &sha, Some(&sha));
        let broken = f.commit_file("main", Some("main"), ".mf/workflows/bad.yml", "not a workflow");
        for e in [f.forge.tag_create(&f.owner, "r", "v1.0.0", Some(&sha), None).unwrap_err(), f.forge.tag_create(&f.owner, "r", "v1.0.0", None, None).unwrap_err(), f.forge.tag_pushed(&f.owner, "r", "v1.0.0", &broken).unwrap_err()] {
            assert!(format!("{e:?}").contains("bad.yml"), "{e:?}");
        }
        // Main names a commit that isn't there.
        std::fs::write(f.bare.join("refs/heads/main"), format!("{}\n", "1".repeat(40))).unwrap();
        assert!(crate::ci_publish::signed_publishes(&f.bare).is_err());
        assert!(matches!(crate::ci_publish::publishers(&f.bare), Err(crate::ci_publish::Unknown::Failed(_))));
        let e = f.forge.tag_pushed(&f.owner, "r", "v1.0.0", &sha).unwrap_err();
        assert!(format!("{e:?}").contains("main's commit can't be read"), "{e:?}");
        assert!(f.forge.package_version("r", "app-release", "v1.0.0").is_err());
    }

    #[test]
    fn unreadable_workflows_on_main_start_no_tokens_version_and_stop_no_publish_of_cis() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        upload(&f, &f.owner, "other", "mine", "a").unwrap();
        let sha = f.commit_file("main", Some("main"), ".mf/workflows/weekly.yml", &publishing_flow(ON_SCHEDULE, "weekly-main", false));
        f.commit_file("main", None, ".mf/workflows/zz.yml", "jobs: [");
        // A file that doesn't read: a refusal that names it.
        let e = upload(&f, &f.owner, "other", "v", "a").unwrap_err();
        let said = format!("{e:?}");
        assert!(matches!(e, crate::base::Error::Refused(_)) && said.contains("can't tell which packages CI publishes") && said.contains(".mf/workflows/zz.yml"), "{said}");
        // One's own version still takes files, and CI publishes what it planned.
        upload(&f, &f.owner, "other", "mine", "b").unwrap();
        publish_two(&f, 1, &sha).unwrap();
        assert!(f.forge.package_version("r", "p", &sha).is_ok());
        // git failing is not the file's fault: try again.
        let sha = f.commit_file("main", None, ".mf/workflows/zz.yml", "jobs:\n  t:\n    steps:\n      - run: 'true'\n");
        upload(&f, &f.owner, "other", "readable", "a").unwrap();
        let blob = f.git(&["rev-parse", &format!("{sha}:.mf/workflows/zz.yml")]);
        std::fs::remove_file(f.bare.join("objects").join(&blob[..2]).join(&blob[2..])).unwrap();
        let e = upload(&f, &f.owner, "other", "v", "a").unwrap_err();
        assert!(matches!(&e, crate::base::Error::Unavailable(m) if m.contains("try again")), "{e:?}");
    }

    /// Publishes `out` and `out2`, both signed, as run `run` of `sha`.
    fn publish_two(f: &crate::testfx::Fx, run: u64, sha: &str) -> Result<()> {
        publish_two_as(f, "build/build", run, sha)
    }

    fn publish_two_as(f: &crate::testfx::Fx, job_id: &str, run: u64, sha: &str) -> Result<()> {
        use crate::ci_worker::{PublishRequest, Worker};
        let dir = f.d.path().join("job");
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["out", "out2"] {
            std::fs::write(dir.join(name), name).unwrap();
        }
        let p = workflow::Publish { package: "p".into(), version: "${MF_SHA}".into(), files: vec!["out".into(), "out2".into()], sign: vec!["out".into(), "out2".into()] };
        let log = f.d.path().join("publish.log");
        crate::forge::InProcess::new(&f.forge).publish_files(&PublishRequest { repo: "r", repo_path: &f.bare, run, attempt: 1, sha, git_ref: MAIN, job_id, publish: &p, dir: &dir, log_path: &log })
    }

    fn file_names(v: &crate::packages::VersionInfo) -> Vec<&str> {
        v.files.iter().map(|f| f.name.as_str()).collect()
    }

    #[test]
    fn a_publish_the_store_refuses_for_a_while_publishes_and_signs_each_file_once() {
        // mf-6k3t: the first file, between files, a .sig, and the last step that makes it whole
        // (two files, two signatures: saves 1-4, then the fifth).
        for (op, skip) in [("put_file", 0), ("put_file", 1), ("put_file", 2), ("save_version", 3), ("save_version", 4)] {
            let mut f = crate::testfx::fx();
            let store = refusing_store(&mut f);
            let sha = f.commit("main", Some("main"), "x");
            store.refuse(op, skip, 3);
            publish_two(&f, 7, &sha).unwrap();
            let v = f.forge.package_version("r", "p", &sha).unwrap();
            assert_eq!(file_names(&v), ["out", "out2", "out.sig", "out2.sig"], "{op} {skip}");
            assert!(!v.unfinished, "{op} {skip}");
            assert_eq!(f.forge.package_versions("r", "p").unwrap().len(), 1);
            let log = std::fs::read_to_string(f.d.path().join("publish.log")).unwrap();
            assert_eq!(log.matches("trying again").count(), 3, "{op} {skip}: {log}");
            // A file or signature already up is not put up again (its line may be lost with its save).
            assert!(log.matches("published p ").count() <= 2 && log.matches("signed out").count() <= 2, "{op} {skip}: {log}");
        }
    }

    #[test]
    fn a_half_made_version_is_no_packages_newest_and_only_its_own_run_finishes_it() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        let sha = f.commit("main", Some("main"), "x");
        store.refuse("put_file", 2, 100);
        let e = format!("{:#}", publish_two(&f, 7, &sha).unwrap_err());
        assert!(e.contains("database is locked"), "{e}");
        // Found by its version, and nowhere that chooses one (mf update reads the list).
        let v = f.forge.package_version("r", "p", &sha).unwrap();
        assert!(v.unfinished && file_names(&v) == ["out", "out2"], "{v:?}");
        assert!(f.forge.package_versions("r", "p").unwrap().is_empty());
        assert!(f.forge.package_list("r").unwrap()[0]["newest"].is_null());
        store.heal();
        let e = format!("{:#}", publish_two(&f, 8, &sha).unwrap_err());
        assert!(e.contains("half-made by an earlier run") && e.contains("delete it"), "{e}");
        publish_two(&f, 7, &sha).unwrap();
        let done = f.forge.package_version("r", "p", &sha).unwrap();
        assert!(!done.unfinished && done.files.len() == 4, "{done:?}");
        // Whole: never changed again. Its own job finds it done, in this run or a later one;
        // another job is refused.
        let before = store.calls().len();
        publish_two(&f, 7, &sha).unwrap();
        publish_two(&f, 8, &sha).unwrap();
        let e = format!("{:#}", publish_two_as(&f, "other/build", 8, &sha).unwrap_err());
        assert!(e.contains("exists already"), "{e}");
        assert!(!store.calls()[before..].iter().any(|c| c == "put_file" || c == "save_version"));
    }

    #[test]
    fn an_older_commits_publish_that_finishes_late_does_not_become_the_newest() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let older = f.commit("main", Some("main"), "older");
        let newer = f.commit("main", Some("main"), "newer");
        publish_two(&f, 8, &newer).unwrap();
        publish_two(&f, 7, &older).unwrap();
        let newest: Vec<String> = f.forge.package_versions("r", "p").unwrap().into_iter().map(|v| v.version).collect();
        assert_eq!(newest, [newer.clone(), older.clone()]);
        // And one begun before the newer one's, finished after it.
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        let older = f.commit("main", Some("main"), "older");
        let newer = f.commit("main", Some("main"), "newer");
        store.refuse("put_file", 1, 5);
        publish_two(&f, 7, &older).unwrap_err();
        publish_two(&f, 8, &newer).unwrap();
        publish_two(&f, 7, &older).unwrap();
        let newest: Vec<String> = f.forge.package_versions("r", "p").unwrap().into_iter().map(|v| v.version).collect();
        assert_eq!(newest, [newer, older]);
    }

    #[test]
    fn a_newer_commits_publish_tried_again_after_an_older_ones_is_the_newest() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        let older = f.commit("main", Some("main"), "older");
        let newer = f.commit("main", Some("main"), "newer");
        // Begun before the older one's, finished after it.
        store.refuse("put_file", 1, 5);
        publish_two(&f, 8, &newer).unwrap_err();
        publish_two(&f, 7, &older).unwrap();
        publish_two(&f, 8, &newer).unwrap();
        let newest: Vec<String> = f.forge.package_versions("r", "p").unwrap().into_iter().map(|v| v.version).collect();
        assert_eq!(newest, [newer, older]);
    }

    #[test]
    fn a_late_publish_that_stops_while_renumbering_leaves_the_newest_commits_version_newest() {
        // Three newer commits are published, then an older one's publish finishes. Its finish
        // saves C, B, A, then itself (after 4 saves of its files): each refused in turn.
        for k in 0..4 {
            let mut f = crate::testfx::fx();
            let store = refusing_store(&mut f);
            let shas: Vec<String> = ["late", "a", "b", "c"].into_iter().map(|m| f.commit("main", Some("main"), m)).collect();
            for (run, sha) in shas.iter().enumerate().skip(1) {
                publish_two(&f, run as u64, sha).unwrap();
            }
            let newest = || f.forge.package_versions("r", "p").unwrap().into_iter().map(|v| v.version).collect::<Vec<_>>();
            store.refuse("save_version", 4 + k, 1000);
            publish_two(&f, 9, &shas[0]).unwrap_err();
            assert_eq!(newest(), [shas[3].clone(), shas[2].clone(), shas[1].clone()], "refused save {k}");
            store.heal();
            publish_two(&f, 9, &shas[0]).unwrap();
            assert_eq!(newest(), [shas[3].clone(), shas[2].clone(), shas[1].clone(), shas[0].clone()], "healed after {k}");
        }
    }

    #[test]
    fn an_unfinished_version_is_neither_downloaded_nor_tagged() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        let flow = "on:\n  push:\n    branches: [main]\njobs:\n  build:\n    runs-on: default\n    steps:\n      - run: echo hi > out\n    publish:\n      package: p\n      version: ${MF_SHA}\n      files: [out]\n      sign: [out]\n";
        f.commit_file("main", Some("main"), ".mf/workflows/build.yml", flow);
        let older = f.commit("main", Some("main"), "older");
        publish_two(&f, 7, &older).unwrap();
        let newer = f.commit("main", Some("main"), "newer");
        // All four files and signatures are up; only the last save, which makes it whole, fails.
        store.refuse("save_version", 4, 1000);
        publish_two(&f, 8, &newer).unwrap_err();
        let e = format!("{:?}", f.forge.package_file("r", "p", &newer, "out").err().unwrap());
        assert!(e.contains("isn't finished yet"), "{e}");
        store.heal();
        let owner = crate::config::Principal { user: "alex".into(), role: crate::config::Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        let e = format!("{:?}", f.forge.tag_create(&owner, "r", "vnext", Some(&newer), None).unwrap_err());
        assert!(e.contains("has no signed p build"), "{e}");
        let tagged = f.forge.tag_create(&owner, "r", "vnext", None, None).unwrap();
        assert_eq!(tagged["sha"], older.as_str(), "{tagged}");
        publish_two(&f, 8, &newer).unwrap();
        f.forge.package_file("r", "p", &newer, "out").unwrap();
    }

    /// A passed run's note with job `build/build`, posted as a gone or live worker's.
    fn ended_note(f: &crate::testfx::Fx, sha: &str, status: &str) -> CiNote {
        let note: CiNote = serde_json::from_value(serde_json::json!({ "status": status, "run": 7, "sha": sha, "ref": MAIN, "started": "", "log": "", "summary": "1 job(s) passed", "worker": me(), "jobs": [{ "job": "build/build", "runs_on": "default", "status": "pass" }] })).unwrap();
        crate::forge::InProcess::new(&f.forge).post_result("r", &note).unwrap();
        note
    }

    /// What run 7's build/build holds to publish: `out`, signed.
    fn hold_out(f: &crate::testfx::Fx, sha: &str) -> std::path::PathBuf {
        let dir = crate::ci_publish::held_dir(&f.forge, "r", sha).join("build__build");
        std::fs::create_dir_all(dir.join("files")).unwrap();
        std::fs::write(dir.join("files/out"), "out").unwrap();
        let meta = serde_json::json!({ "job": "build/build", "run": 7, "attempt": 1, "log": f.d.path().join("publish.log"), "publish": { "package": "p", "version": "${MF_SHA}", "files": ["out"], "sign": ["out"] } });
        std::fs::write(dir.join("publish.json"), meta.to_string()).unwrap();
        dir
    }

    #[test]
    fn a_held_publish_that_says_too_little_is_an_error_not_a_silent_drop() {
        let f = crate::testfx::fx();
        let sha = f.commit("main", Some("main"), "x");
        for damaged in [Some("{}"), Some("{"), None] {
            let held = hold_out(&f, &sha);
            match damaged {
                Some(text) => std::fs::write(held.join("publish.json"), text).unwrap(),
                None => std::fs::remove_file(held.join("publish.json")).unwrap(),
            }
            let note = ended_note(&f, &sha, "pass");
            crate::ci_publish::release_held(&f.forge, "r", &f.bare, &note);
            let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
            assert_eq!(n.status, "error", "{damaged:?}: {n:?}");
            assert!(n.summary.as_deref().unwrap_or("").starts_with("publish failed: build/build: the record of what to publish"), "{damaged:?}: {n:?}");
            assert_eq!(n.jobs[0].status, "error");
            assert!(!held.exists());
        }
    }

    #[test]
    fn an_ended_runs_publish_is_tried_again_by_the_sweep_and_given_up_on_as_its_error() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        store.refuse("put_file", 1, usize::MAX);
        let sha = f.commit("main", Some("main"), "x");
        let held = hold_out(&f, &sha);
        let note = ended_note(&f, &sha, "pass");
        crate::ci_publish::release_held(&f.forge, "r", &f.bare, &note);
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(n.status, "pass", "{n:?}");
        assert!(n.summary.as_deref().unwrap().starts_with("1 job(s) passed; publishing: p: ") && n.summary.as_deref().unwrap().contains("database is locked"), "{n:?}");
        assert!(held.exists() && f.forge.package_version("r", "p", &sha).unwrap().unfinished);
        until("the publish to be given up on", || {
            crate::ci_workers::publish_held_by_ended_runs(&f.forge);
            !held.exists()
        });
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!((n.status.as_str(), n.jobs[0].status.as_str()), ("error", "error"), "{n:?}");
        assert!(n.summary.as_deref().unwrap().starts_with("publish failed: build/build: ") && n.summary.as_deref().unwrap().contains("database is locked"), "{n:?}");
        assert!(f.forge.package_version("r", "p", &sha).is_err(), "the half-made version is removed");
    }

    #[test]
    fn a_given_up_publish_whose_version_cannot_be_removed_yet_is_kept_and_a_rerun_publishes() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        // A half-made version, and nothing removes it: the lock that made mf give up is still there.
        store.refuse("put_file", 1, usize::MAX);
        store.refuse("remove_version", 0, usize::MAX);
        let (sha, ran) = signed_with_consumer(&mut f, vec![Duration::from_millis(10); 2]);
        run_commit(&f.forge, &push_job(MAIN, &sha), None).unwrap();
        assert_eq!(main_job(&f, &sha, "build/build").status, "error");
        let held = crate::ci_publish::held_dir(&f.forge, "r", &sha).join("build__build");
        assert!(held.exists() && f.forge.package_version("r", "p", &sha).unwrap().unfinished);
        // The publish would work again, the removal not yet: the job says so and keeps the record.
        store.heal();
        store.refuse("remove_version", 0, usize::MAX);
        run_commit(&f.forge, &push_job(MAIN, &sha), None).unwrap();
        assert_eq!(main_job(&f, &sha, "build/build").status, "error");
        assert!(held.exists() && f.forge.package_version("r", "p", &sha).unwrap().unfinished);
        store.heal();
        run_commit(&f.forge, &push_job(MAIN, &sha), None).unwrap();
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(n.status, "pass", "{n:?}");
        let v = f.forge.package_version("r", "p", &sha).unwrap();
        assert_eq!((file_names(&v), v.unfinished), (vec!["out", "out.sig"], false));
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), "ran\n");
        assert!(!crate::ci_publish::held_dir(&f.forge, "r", &sha).exists());
    }

    #[test]
    fn a_give_up_whose_error_cannot_be_written_keeps_the_held_files() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        store.refuse("put_file", 0, usize::MAX);
        // Tries enough that none is given up on before the notes are locked, however slow the box.
        let (sha, _ran) = signed_with_consumer(&mut f, vec![Duration::from_millis(100); 100_000]);
        let t = run_on_a_thread(&f, &sha);
        until("a publish to be owed", || summary_of(&f, &sha).contains("publishing: p: "));
        // Every note write fails from here, at once and however long the run takes: a hook refuses
        // the private ref a write begins with. (A planted notes.lock was removed as stale once
        // the run took a minute.) Then the fault is one that lasts (no file matches), and the
        // publish is given up on.
        let hooks = f.d.path().join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("reference-transaction");
        std::fs::write(&hook, "#!/bin/sh\nwhile read -r old new ref; do case \"$ref $new\" in refs/notes/mf-tmp/*\" \"*[!0]*) exit 1;; esac; done\n").unwrap();
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        assert!(std::process::Command::new("git").arg("-C").arg(&f.bare).args(["config", "core.hooksPath"]).arg(&hooks).status().unwrap().success());
        assert!(git::note_write(&f.bare, crate::base::CI_NOTES, &sha, "x").is_err(), "the hook runs");
        let held = crate::ci_publish::held_dir(&f.forge, "r", &sha).join("build__build");
        std::fs::rename(held.join("files"), held.join("files.gone")).unwrap();
        assert!(t.join().unwrap().is_err(), "the run's end can't write either");
        assert_eq!(f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().status, "running");
        assert!(held.join("publish.json").exists());
    }

    /// A main run's commit whose `build` is continue-on-error and publishes `files`, signing
    /// `out`; with `consumer`, `use` needs the package. No other job: one ending while `build`
    /// still counts as running would release, and end the run, without its publish.
    fn optional_publisher(f: &mut crate::testfx::Fx, later: Vec<Duration>, step: &str, files: &str, consumer: bool) -> (String, std::path::PathBuf) {
        Arc::get_mut(&mut f.forge).unwrap().publish_later = later;
        let ran = f.d.path().join("ran");
        let flow = format!("on:\n  push:\n    branches: [main]\njobs:\n  build:\n    runs-on: default\n    continue-on-error: true\n    steps:\n      - run: {step}\n    publish:\n      package: p\n      version: ${{MF_SHA}}\n      files: [{files}]\n      sign: [out]\n");
        let flow = match consumer {
            true => format!("{flow}  use:\n    runs-on: default\n    needs: [build]\n    steps:\n      - run: echo ran >> '{}'\n", ran.display()),
            false => flow,
        };
        let before = f.commit_file("main", Some("main"), ".mf/workflows/build.yml", &flow);
        let sha = f.commit_file("main", None, "older", "x");
        git::update_ref(&f.bare, &crate::ci_publish::base_ref(&sha), &before, git::ZERO, "test").unwrap();
        (sha, ran)
    }

    #[test]
    fn a_continue_on_error_job_whose_hold_stops_midway_leaves_the_run_passing() {
        // mf-6k3t: files held, no publish.json: that was read as a record that says too little.
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let (sha, _ran) = optional_publisher(&mut f, vec![], "echo hi > out; echo no > sealed; chmod 000 sealed", "out, sealed", false);
        run_commit(&f.forge, &push_job(MAIN, &sha), None).unwrap();
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(n.status, "pass", "{n:?}");
        let build = main_job(&f, &sha, "build/build");
        assert_eq!(build.status, "error");
        // Its own account of what went wrong, not one of a publish given up on.
        assert!(build.summary.as_deref().unwrap_or("").contains("holding sealed"), "{build:?}");
        assert!(!crate::ci_publish::held_dir(&f.forge, "r", &sha).exists());
    }

    #[test]
    fn a_continue_on_error_jobs_publish_given_up_on_is_its_error_and_not_the_runs() {
        // Without a consumer the run passes; one that needs the package is skipped, and that
        // counts as after any failure of such a job.
        for consumer in [false, true] {
            let mut f = crate::testfx::fx();
            let store = refusing_store(&mut f);
            store.refuse("put_file", 0, usize::MAX);
            let (sha, ran) = optional_publisher(&mut f, vec![Duration::from_millis(10); 2], "echo hi > out", "out", consumer);
            run_commit(&f.forge, &push_job(MAIN, &sha), None).unwrap();
            let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
            assert_eq!(n.status, if consumer { "fail" } else { "pass" }, "{n:?}");
            assert!(summary_of(&f, &sha).contains("not passed but continue-on-error: build/build"), "{n:?}");
            let build = main_job(&f, &sha, "build/build");
            assert_eq!(build.status, "error");
            assert!(build.summary.as_deref().unwrap_or("").starts_with("publish failed: "), "{build:?}");
            if consumer {
                assert_eq!(main_job(&f, &sha, "build/use").status, "skipped");
                assert!(!ran.exists(), "the consumer needs the package");
            }
            assert!(!crate::ci_publish::held_dir(&f.forge, "r", &sha).exists());
        }
    }

    #[test]
    fn a_release_waits_for_a_continue_on_error_publisher_whose_package_a_job_needs() {
        // mf-6k3t: another signed publish's release began while `build` was at work, and counted
        // for its consumer too.
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let (gate, ran) = (f.d.path().join("gate"), f.d.path().join("ran"));
        let sig = f.forge.root.dir.join("packages/r/p/$MF_SHA/out.sig").display().to_string().replace('"', "");
        let publisher = |job: &str, package: &str, step: &str, more: &str| format!("  {job}:\n    runs-on: default\n{more}    steps:\n      - run: {step}\n    publish:\n      package: {package}\n      version: ${{MF_SHA}}\n      files: [out]\n      sign: [out]\n");
        let flow = format!("on:\n  push:\n    branches: [main]\njobs:\n{}{}  use:\n    runs-on: default\n    needs: [build]\n    steps:\n      - run: test -f \"{sig}\" && echo ran >> '{}'\n", publisher("first", "q", "echo hi > out", ""), publisher("build", "p", &format!("while [ ! -e '{}' ]; do sleep 0.05; done; echo hi > out", gate.display()), "    continue-on-error: true\n"), ran.display());
        let before = f.commit_file("main", Some("main"), ".mf/workflows/build.yml", &flow);
        let sha = f.commit_file("main", None, "older", "x");
        git::update_ref(&f.bare, &crate::ci_publish::base_ref(&sha), &before, git::ZERO, "test").unwrap();
        let t = run_on_a_thread(&f, &sha);
        until("the other publisher to pass", || f.forge.ci_note(&f.bare, &sha).ok().flatten().is_some_and(|n| n.jobs.iter().any(|j| j.job == "build/first" && j.status == "pass")));
        // Time for a release that shouldn't happen to be over.
        std::thread::sleep(Duration::from_secs(1));
        std::fs::write(&gate, "").unwrap();
        t.join().unwrap().unwrap();
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(n.status, "pass", "{n:?}");
        assert_eq!(std::fs::read_to_string(&ran).unwrap_or_default(), "ran\n", "{n:?}");
    }

    #[test]
    fn an_ended_runs_continue_on_error_publish_given_up_on_leaves_it_passing() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        // `out` goes up and its signature never: a half-made version, which nothing removes.
        store.refuse("put_file", 1, usize::MAX);
        store.refuse("remove_version", 0, usize::MAX);
        let (sha, _ran) = optional_publisher(&mut f, vec![], "echo hi > out", "out", false);
        let held = hold_out(&f, &sha);
        let note = ended_note(&f, &sha, "pass");
        let mut puts = 0;
        // Twice: the second finds it given up on, with its files kept for the half-made version.
        for round in 0..2 {
            crate::ci_publish::release_held(&f.forge, "r", &f.bare, &note);
            let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
            assert_eq!((n.status.as_str(), n.jobs[0].status.as_str()), ("pass", "error"), "{round}: {n:?}");
            assert!(n.summary.as_deref().unwrap_or("").contains("continue-on-error: build/build"), "{n:?}");
            assert!(held.exists(), "{round}");
            let now = store.calls().iter().filter(|c| *c == "put_file").count();
            assert!(round == 0 || now == puts, "given up on is not tried again: {now} {puts}");
            puts = now;
        }
        store.heal();
        crate::ci_publish::release_held(&f.forge, "r", &f.bare, &note);
        assert!(!held.exists());
        assert!(f.forge.package_version("r", "p", &sha).is_err(), "the half-made version went");
    }

    #[test]
    fn a_job_already_given_up_on_is_not_published_though_its_record_doesnt_say_so() {
        // Its tries couldn't be written (a full disk), or mf stopped before they were.
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        store.refuse("remove_version", 0, usize::MAX);
        let sha = f.commit("main", Some("main"), "x");
        let held = hold_out(&f, &sha);
        let mut note = ended_note(&f, &sha, "pass");
        note.jobs[0].status = "error".into();
        note.jobs[0].summary = Some("publish failed: gone".into());
        let pass = crate::ci_publish::publish_pass(&f.forge, "r", &f.bare, &note, &mut Default::default());
        assert_eq!(pass.gave_up, vec![("build/build".to_string(), "gone".to_string())]);
        assert!(held.join("publish.json").exists());
        assert!(store.calls().is_empty(), "{:?}", store.calls());
    }

    #[test]
    fn a_give_up_drops_only_the_given_up_jobs_files() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        store.refuse("put_file", 0, usize::MAX);
        Arc::get_mut(&mut f.forge).unwrap().publish_later = vec![];
        let sha = f.commit("main", Some("main"), "x");
        let held = hold_out(&f, &sha);
        // Another job of the run, still at work, has its files held too.
        let other = held.with_file_name("build__two");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::copy(held.join("publish.json"), other.join("publish.json")).unwrap();
        let mut note = ended_note(&f, &sha, "pass");
        note.jobs.push(serde_json::from_value(serde_json::json!({ "job": "build/two", "runs_on": "default", "status": "running" })).unwrap());
        crate::forge::InProcess::new(&f.forge).post_result("r", &note).unwrap();
        crate::ci_publish::release_held(&f.forge, "r", &f.bare, &note);
        assert_eq!(main_job(&f, &sha, "build/build").status, "error");
        assert!(!held.exists());
        assert!(other.join("publish.json").exists());
    }

    /// Rewrites what `held`'s record says `run` held it.
    fn held_by(held: &std::path::Path, run: u64) {
        let file = held.join("publish.json");
        let mut m: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        m["run"] = run.into();
        std::fs::write(file, m.to_string()).unwrap();
    }

    #[test]
    fn what_a_newer_run_holds_is_left_to_it_and_an_older_runs_is_never_published() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let sha = f.commit("main", Some("main"), "x");
        let held = hold_out(&f, &sha);
        held_by(&held, 8);
        // An older run's note, ended either way (the sweep's), touches nothing run 8 holds.
        for status in ["error", "pass"] {
            crate::ci_publish::release_held(&f.forge, "r", &f.bare, &ended_note(&f, &sha, status));
            assert!(held.join("files/out").exists(), "{status}");
            assert!(f.forge.package_version("r", "p", &sha).is_err(), "{status}");
        }
        // What run 3 held is not run 7's job's to publish.
        held_by(&held, 3);
        let mut note = ended_note(&f, &sha, "pass");
        crate::ci_publish::release_held(&f.forge, "r", &f.bare, &note);
        assert!(!held.exists());
        assert!(f.forge.package_version("r", "p", &sha).is_err());
        // Unless the job is the one kept from run 3.
        let held = hold_out(&f, &sha);
        held_by(&held, 3);
        note.jobs[0].run = Some(3);
        crate::forge::InProcess::new(&f.forge).post_result("r", &note).unwrap();
        crate::ci_publish::release_held(&f.forge, "r", &f.bare, &note);
        assert_eq!(f.forge.package_version("r", "p", &sha).unwrap().run, Some(3));
        assert!(!held.exists());
    }

    #[test]
    fn a_record_that_cannot_be_read_is_tried_again_not_given_up_on() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        Arc::get_mut(&mut f.forge).unwrap().publish_later = vec![Duration::ZERO; 3];
        let sha = f.commit("main", Some("main"), "x");
        let held = hold_out(&f, &sha);
        let (file, aside) = (held.join("publish.json"), held.join("aside"));
        // A directory in its place: it is there, and reading it fails.
        std::fs::rename(&file, &aside).unwrap();
        std::fs::create_dir(&file).unwrap();
        let note = ended_note(&f, &sha, "pass");
        crate::ci_publish::release_held(&f.forge, "r", &f.bare, &note);
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(n.status, "pass", "{n:?}");
        assert!(summary_of(&f, &sha).contains("can't be read"), "{n:?}");
        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(&aside, &file).unwrap();
        crate::ci_publish::release_held(&f.forge, "r", &f.bare, &note);
        assert!(!held.exists());
        assert!(!f.forge.package_version("r", "p", &sha).unwrap().unfinished);
        assert!(!summary_of(&f, &sha).contains("publishing"), "{}", summary_of(&f, &sha));
        // Never readable: given up on after its tries.
        let held = hold_out(&f, &sha);
        std::fs::remove_file(held.join("publish.json")).unwrap();
        std::fs::create_dir(held.join("publish.json")).unwrap();
        for _ in 0..4 {
            crate::ci_publish::release_held(&f.forge, "r", &f.bare, &note);
        }
        assert_eq!(f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().status, "error");
        assert!(held.exists(), "what can't be read isn't thrown away");
    }

    #[test]
    fn a_directory_that_cannot_be_read_is_not_no_file_matched() {
        let d = tempfile::tempdir().unwrap();
        let looped = d.path().join("loop");
        std::os::unix::fs::symlink(&looped, &looped).unwrap();
        let e = crate::ci_worker::publish_matches(&looped, &["out".into()]).unwrap_err();
        assert!(e.chain().any(|c| c.downcast_ref::<std::io::Error>().is_some()), "{e:#}");
        let e = crate::ci_worker::publish_matches(&d.path().join("none"), &["out".into()]).unwrap_err();
        assert!(format!("{e:#}").contains("matched no file"), "{e:#}");
    }

    #[test]
    fn a_job_still_at_work_has_its_held_files_left_alone() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        let sha = f.commit("main", Some("main"), "x");
        let held = hold_out(&f, &sha);
        let mut note = ended_note(&f, &sha, "pass");
        for status in ["running", "queued"] {
            note.jobs[0].status = status.into();
            let pass = crate::ci_publish::publish_pass(&f.forge, "r", &f.bare, &note, &mut Default::default());
            assert!(pass.owed.is_empty() && pass.gave_up.is_empty(), "{status}");
            assert!(held.join("publish.json").exists(), "{status}");
            assert!(store.calls().is_empty(), "{status}: {:?}", store.calls());
        }
    }

    #[test]
    fn the_dispatcher_tries_an_ended_runs_owed_publish_again() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        store.refuse("put_file", 0, usize::MAX);
        Arc::get_mut(&mut f.forge).unwrap().publish_later = vec![Duration::from_millis(100); 500];
        let sha = f.commit("main", Some("main"), "x");
        let held = hold_out(&f, &sha);
        let note = ended_note(&f, &sha, "pass");
        crate::ci_publish::release_held(&f.forge, "r", &f.bare, &note);
        assert!(held.exists());
        store.heal();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let d = { let (forge, stop) = (f.forge.clone(), stop.clone()); std::thread::spawn(move || crate::ci_workers::run_dispatcher(forge, 256, stop, chrono::Utc::now())) };
        until("the sweep to publish it", || !held.exists());
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        d.join().unwrap();
        assert!(!f.forge.package_version("r", "p", &sha).unwrap().unfinished);
    }

    #[test]
    fn a_scheduled_run_finds_the_commit_published_and_leaves_it() {
        // mf-6k3t: main unmoved between two nights, the publishing job builds again as a new run.
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        let flow = "on:\n  push:\n    branches: [main]\n  schedule:\n    - cron: '0 3 * * *'\njobs:\n  build:\n    runs-on: default\n    steps:\n      - run: date +%s%N > out\n    publish:\n      package: p\n      version: ${MF_SHA}\n      files: [out]\n      sign: [out]\n";
        let before = f.commit_file("main", Some("main"), ".mf/workflows/build.yml", flow);
        let sha = f.commit_file("main", None, "older", "x");
        git::update_ref(&f.bare, &crate::ci_publish::base_ref(&sha), &before, git::ZERO, "test").unwrap();
        run_commit(&f.forge, &push_job(MAIN, &sha), None).unwrap();
        let first = f.forge.package_version("r", "p", &sha).unwrap();
        let calls = store.calls().len();
        let mut job = push_job(MAIN, &sha);
        job.scheduled = vec!["build".into()];
        run_commit(&f.forge, &job, None).unwrap();
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(n.status, "pass", "{n:?}");
        assert!(Some(n.run) != first.run && !summary_of(&f, &sha).contains("publish"), "{n:?}");
        let v = f.forge.package_version("r", "p", &sha).unwrap();
        assert_eq!(serde_json::to_value(&v).unwrap(), serde_json::to_value(&first).unwrap());
        assert!(!store.calls()[calls..].iter().any(|c| c == "put_file" || c == "save_version"));
        assert!(!crate::ci_publish::held_dir(&f.forge, "r", &sha).exists());
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), n.run, Some("build/build"))).unwrap();
        assert!(log.contains(&format!("p {sha} was published by run {} already; left as it is", first.run.unwrap())), "{log}");
    }

    #[test]
    fn a_later_run_is_refused_a_version_that_lacks_a_signature() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let sha = f.commit("main", Some("main"), "x");
        publish_two(&f, 7, &sha).unwrap();
        let mut v = f.forge.package_version("r", "p", &sha).unwrap();
        v.files.retain(|f| f.name != "out2.sig");
        f.forge.packages.save_version("r", "p", &sha, &v).unwrap();
        let e = format!("{:#}", publish_two(&f, 8, &sha).unwrap_err());
        assert!(e.contains("exists already"), "{e}");
    }

    #[test]
    fn a_version_already_whole_is_left_as_it_is_and_its_held_files_go() {
        // mf-6k3t: the server stopped between finishing the version and dropping the held files.
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        let sha = f.commit("main", Some("main"), "x");
        hold_out(&f, &sha);
        let note = ended_note(&f, &sha, "pass");
        crate::ci_publish::release_held(&f.forge, "r", &f.bare, &note);
        let puts = || store.calls().iter().filter(|c| *c == "put_file").count();
        assert_eq!(puts(), 2);
        let held = hold_out(&f, &sha);
        crate::ci_publish::release_held(&f.forge, "r", &f.bare, &note);
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!((n.status.as_str(), n.summary.as_deref()), ("pass", Some("1 job(s) passed")), "{n:?}");
        assert!(!held.exists());
        assert_eq!(puts(), 2);
    }

    /// Main with a signed publish of `p` by `build`, and `use`, which passes only once the
    /// signature is up and then appends to `ran`.
    fn signed_with_consumer(f: &mut crate::testfx::Fx, later: Vec<Duration>) -> (String, std::path::PathBuf) {
        Arc::get_mut(&mut f.forge).unwrap().publish_later = later;
        let ran = f.d.path().join("ran");
        let sig = f.forge.root.dir.join("packages/r/p/$MF_SHA/out.sig").display().to_string().replace('"', "");
        let flow = format!("on:\n  push:\n    branches: [main]\njobs:\n  build:\n    runs-on: default\n    steps:\n      - run: echo hi > out\n    publish:\n      package: p\n      version: ${{MF_SHA}}\n      files: [out]\n      sign: [out]\n  use:\n    runs-on: default\n    needs: [build]\n    steps:\n      - run: test -f \"{sig}\" && echo ran >> '{}'\n", ran.display());
        let before = f.commit_file("main", Some("main"), ".mf/workflows/build.yml", &flow);
        let sha = f.commit_file("main", None, "older", "x");
        git::update_ref(&f.bare, &crate::ci_publish::base_ref(&sha), &before, git::ZERO, "test").unwrap();
        (sha, ran)
    }

    fn run_on_a_thread(f: &crate::testfx::Fx, sha: &str) -> std::thread::JoinHandle<Result<()>> {
        let (forge, job) = (f.forge.clone(), push_job(MAIN, sha));
        std::thread::spawn(move || run_commit(&forge, &job, None))
    }

    fn summary_of(f: &crate::testfx::Fx, sha: &str) -> String {
        f.forge.ci_note(&f.bare, sha).ok().flatten().and_then(|n| n.summary).unwrap_or_default()
    }

    /// Main's head with a signed publisher `build` and, per `rest`, other jobs: `check` passes once
    /// `gate` exists, `use` needs the build's signature and says it ran in `ran`.
    struct Gated {
        sha: String,
        gate: PathBuf,
        ran: PathBuf,
    }

    fn gated_publisher(f: &crate::testfx::Fx, rest: &[&str]) -> Gated {
        let (gate, ran) = (f.d.path().join("gate"), f.d.path().join("ran"));
        let sig = f.forge.root.dir.join("packages/r/p/$MF_SHA/out.sig").display().to_string().replace('"', "");
        let mut flow = "on:\n  push:\n    branches: [main]\njobs:\n  build:\n    runs-on: default\n    steps:\n      - run: echo hi > out\n    publish:\n      package: p\n      version: ${MF_SHA}\n      files: [out]\n      sign: [out]\n".to_string();
        if rest.contains(&"check") {
            flow += &format!("  check:\n    runs-on: default\n    steps:\n      - run: test -e '{}'\n", gate.display());
        }
        if rest.contains(&"use") {
            flow += &format!("  use:\n    runs-on: default\n    needs: [build]\n    steps:\n      - run: test -f \"{sig}\" && echo ran >> '{}'\n", ran.display());
        }
        let before = f.commit_file("main", Some("main"), ".mf/workflows/build.yml", &flow);
        let sha = f.commit_file("main", None, "older", "x");
        git::update_ref(&f.bare, &crate::ci_publish::base_ref(&sha), &before, git::ZERO, "test").unwrap();
        Gated { sha, gate, ran }
    }

    fn run_main(f: &crate::testfx::Fx, sha: &str) -> CiNote {
        run_commit(&f.forge, &push_job(MAIN, sha), None).unwrap();
        f.forge.ci_note(&f.bare, sha).unwrap().unwrap()
    }

    fn change_note(f: &crate::testfx::Fx, sha: &str, change: impl FnOnce(&mut CiNote)) -> CiNote {
        let n = f.forge.update_ci_note(&f.bare, sha, |n| {
            change(n);
            true
        });
        n.unwrap().unwrap().0
    }

    /// Whether a main run keeps `build/build`'s pass.
    fn keeps_build(f: &crate::testfx::Fx, sha: &str) -> bool {
        let n = f.forge.ci_note(&f.bare, sha).unwrap().unwrap();
        kept_jobs(&f.forge, &f.bare, &push_job(MAIN, sha), Some(&n)).jobs.iter().any(|j| j.job == "build/build")
    }

    fn set_patience(f: &mut crate::testfx::Fx) {
        Arc::get_mut(&mut f.forge).unwrap().store_patience = Duration::from_millis(400);
    }

    #[test]
    fn a_rerun_after_a_failed_gate_publishes_before_the_consumer_starts() {
        // mf-hvgm: the rerun kept the build's pass, so nothing published and `use` ran without it.
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let g = gated_publisher(&f, &["check", "use"]);
        assert_eq!(run_main(&f, &g.sha).status, "fail");
        assert!(f.forge.package_version("r", "p", &g.sha).is_err());
        assert!(!g.ran.exists());
        std::fs::write(&g.gate, "").unwrap();
        let n = run_main(&f, &g.sha);
        assert_eq!(n.status, "pass", "{n:?}");
        let v = f.forge.package_version("r", "p", &g.sha).unwrap();
        assert_eq!((v.run, file_names(&v), v.unfinished), (Some(n.run), vec!["out", "out.sig"], false));
        assert_eq!(std::fs::read_to_string(&g.ran).unwrap(), "ran\n");
    }

    #[test]
    fn a_rerun_keeps_a_build_that_is_published() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        std::fs::write(f.d.path().join("gate"), "").unwrap();
        let g = gated_publisher(&f, &["check"]);
        let first = run_main(&f, &g.sha);
        assert_eq!(first.status, "pass", "{first:?}");
        change_note(&f, &g.sha, |n| {
            n.status = "fail".into();
            n.jobs.iter_mut().find(|j| j.job == "build/check").unwrap().status = "fail".into();
        });
        let n = run_main(&f, &g.sha);
        assert_eq!(n.status, "pass", "{n:?}");
        assert_eq!(main_job(&f, &g.sha, "build/build").run, Some(first.run));
        assert_eq!(f.forge.package_version("r", "p", &g.sha).unwrap().run, Some(first.run));
    }

    #[test]
    fn a_version_without_its_signature_is_built_again() {
        // One half-made before mf-6k3t doesn't say it is unfinished.
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let g = gated_publisher(&f, &[]);
        assert_eq!(run_main(&f, &g.sha).status, "pass");
        assert!(keeps_build(&f, &g.sha));
        let mut v = f.forge.package_version("r", "p", &g.sha).unwrap();
        v.files.retain(|x| x.name != "out.sig");
        f.forge.packages.save_version("r", "p", &g.sha, &v).unwrap();
        assert!(!keeps_build(&f, &g.sha));
    }

    #[test]
    fn held_files_keep_a_build_only_while_their_publish_is_still_due() {
        // A failed run writes its verdict first and drops its held files after.
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let g = gated_publisher(&f, &[]);
        hold_out(&f, &g.sha);
        ended_note(&f, &g.sha, "pass");
        for (status, kept) in [("pass", true), ("running", true), ("fail", false), ("error", false), ("superseded", false)] {
            change_note(&f, &g.sha, |n| n.status = status.into());
            assert_eq!(keeps_build(&f, &g.sha), kept, "{status}");
        }
        // Another run's files are not this pass's.
        change_note(&f, &g.sha, |n| {
            n.status = "pass".into();
            n.run = 9;
        });
        assert!(!keeps_build(&f, &g.sha));
    }

    #[test]
    fn a_server_with_no_release_keeps_the_build_and_starts_its_consumer() {
        let f = crate::testfx::fx();
        moved_on_config(&f);
        let g = gated_publisher(&f, &["check", "use"]);
        // `use` needs no signature here: nothing is signed or published.
        let flow = format!("on:\n  push:\n    branches: [main]\njobs:\n  build:\n    runs-on: default\n    steps:\n      - run: echo hi > out\n    publish:\n      package: p\n      version: ${{MF_SHA}}\n      files: [out]\n      sign: [out]\n  check:\n    runs-on: default\n    steps:\n      - run: test -e '{}'\n  use:\n    runs-on: default\n    needs: [build, check]\n    steps:\n      - run: echo ran >> '{}'\n", g.gate.display(), g.ran.display());
        let before = f.commit_file("main", Some("main"), ".mf/workflows/build.yml", &flow);
        let sha = f.commit_file("main", None, "older2", "x");
        git::update_ref(&f.bare, &crate::ci_publish::base_ref(&sha), &before, git::ZERO, "test").unwrap();
        let first = run_main(&f, &sha);
        assert_eq!(first.status, "fail", "{first:?}");
        std::fs::write(&g.gate, "").unwrap();
        let n = run_main(&f, &sha);
        assert_eq!(n.status, "pass", "{n:?}");
        assert_eq!(main_job(&f, &sha, "build/build").run, Some(first.run), "not built again");
        assert_eq!(std::fs::read_to_string(&g.ran).unwrap(), "ran\n");
    }

    #[test]
    fn a_deleted_version_comes_back_only_when_a_person_asks() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let g = gated_publisher(&f, &[]);
        assert_eq!(run_main(&f, &g.sha).status, "pass");
        f.forge.package_delete(&f.owner, "r", "p", &g.sha).unwrap();
        // A respool at a restart, or a merge spooling main's head.
        assert!(!would_run(&f.forge, &push_job(MAIN, &g.sha)));
        run_main(&f, &g.sha);
        assert!(f.forge.package_version("r", "p", &g.sha).is_err());
        f.forge.ci_run(&f.owner, "r", "main", false).unwrap();
        assert!(would_run(&f.forge, &push_job(MAIN, &g.sha)));
        assert_eq!(run_main(&f, &g.sha).status, "pass");
        assert!(!f.forge.package_version("r", "p", &g.sha).unwrap().unfinished);
    }

    #[test]
    fn an_expired_version_is_built_again_only_for_a_job_that_needs_it() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let g = gated_publisher(&f, &["use"]);
        assert_eq!(run_main(&f, &g.sha).status, "pass");
        f.forge.expire_version("r", "p", &g.sha).unwrap();
        assert!(!would_run(&f.forge, &push_job(MAIN, &g.sha)), "nothing still to run needs it");
        change_note(&f, &g.sha, |n| {
            n.status = "fail".into();
            n.jobs.iter_mut().find(|j| j.job == "build/use").unwrap().status = "fail".into();
        });
        assert!(!keeps_build(&f, &g.sha));
        let n = run_main(&f, &g.sha);
        assert_eq!(n.status, "pass", "{n:?}");
        assert_eq!(std::fs::read_to_string(&g.ran).unwrap(), "ran\nran\n");
    }

    #[test]
    fn a_store_that_cant_be_read_is_an_error_and_not_a_missing_package() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        set_patience(&mut f);
        let g = gated_publisher(&f, &["use"]);
        assert_eq!(run_main(&f, &g.sha).status, "pass");
        // Nothing is left to run, but a store that can't be read can't say so.
        assert!(!would_run(&f.forge, &push_job(MAIN, &g.sha)));
        store.refuse("version", 0, usize::MAX);
        assert!(would_run(&f.forge, &push_job(MAIN, &g.sha)));
        change_note(&f, &g.sha, |n| {
            n.status = "fail".into();
            n.jobs.iter_mut().find(|j| j.job == "build/use").unwrap().status = "fail".into();
        });
        // One look, for status and the workers: it would run.
        let t0 = Instant::now();
        assert!(would_run(&f.forge, &push_job(MAIN, &g.sha)));
        assert!(t0.elapsed() < f.forge.store_patience, "{:?}", t0.elapsed());
        let n = run_main(&f, &g.sha);
        assert_eq!(n.status, "error", "{n:?}");
        assert!(summary_of(&f, &g.sha).starts_with("can't read the package store"), "{n:?}");
        // The job that failed is still on the note.
        assert_eq!(n.jobs.iter().map(|j| (j.job.as_str(), j.status.as_str())).collect::<Vec<_>>(), [("build/build", "pass"), ("build/use", "fail")]);
        assert_eq!(std::fs::read_to_string(&g.ran).unwrap(), "ran\n", "no job ran");
        store.heal();
        let n = run_main(&f, &g.sha);
        assert_eq!(n.status, "pass", "{n:?}");
        assert_eq!(std::fs::read_to_string(&g.ran).unwrap(), "ran\nran\n");
    }

    #[test]
    fn a_store_that_cant_be_read_doesnt_turn_a_passed_commit_red() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        set_patience(&mut f);
        let g = gated_publisher(&f, &["use"]);
        let passed = run_main(&f, &g.sha);
        assert_eq!(passed.status, "pass");
        store.refuse("version", 0, usize::MAX);
        let n = run_main(&f, &g.sha);
        assert_eq!((n.status.as_str(), n.run), ("pass", passed.run), "{n:?}");
        assert_eq!(std::fs::read_to_string(&g.ran).unwrap(), "ran\n", "no job ran again");
    }

    #[test]
    fn a_passed_commit_still_runs_its_other_jobs_while_the_store_cant_be_read() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        set_patience(&mut f);
        let g = gated_publisher(&f, &["check"]);
        std::fs::write(&g.gate, "").unwrap();
        assert_eq!(run_main(&f, &g.sha).status, "pass");
        // As after a merge: a job of main's this note hasn't run.
        change_note(&f, &g.sha, |n| n.jobs.retain(|j| j.job != "build/check"));
        store.refuse("version", 0, usize::MAX);
        let n = run_main(&f, &g.sha);
        assert_eq!(n.status, "pass", "{n:?}");
        assert_eq!(main_job(&f, &g.sha, "build/check").status, "pass");
        assert_eq!(main_job(&f, &g.sha, "build/build").status, "pass");
    }

    /// What a job needing `build`'s signature is told of its package now.
    fn build_ready(f: &crate::testfx::Fx, sha: &str) -> crate::ci_publish::Ready {
        let plan = workflow::plan(&workflow_files(&f.bare, sha).unwrap(), "main").unwrap();
        let build = plan.iter().position(|j| j.id == "build/build").unwrap();
        let note = f.forge.ci_note(&f.bare, sha).unwrap().unwrap();
        crate::ci_publish::signed_publish_ready(&f.forge, "r", sha, &note, &plan, &[build])
    }

    #[test]
    fn a_half_made_version_nothing_is_left_to_finish_is_not_waited_for() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let g = gated_publisher(&f, &[]);
        assert_eq!(run_main(&f, &g.sha).status, "pass");
        let mut v = f.forge.package_version("r", "p", &g.sha).unwrap();
        v.unfinished = true;
        f.forge.packages.save_version("r", "p", &g.sha, &v).unwrap();
        let ready = build_ready(&f, &g.sha);
        assert!(matches!(&ready, crate::ci_publish::Ready::Never(why) if why.contains("nothing is left to finish it")), "{ready:?}");
    }

    #[test]
    fn cis_version_of_another_commit_is_not_called_an_upload() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let g = gated_publisher(&f, &[]);
        assert_eq!(run_main(&f, &g.sha).status, "pass");
        let mut v = f.forge.package_version("r", "p", &g.sha).unwrap();
        v.commit = Some("0".repeat(40));
        f.forge.packages.save_version("r", "p", &g.sha, &v).unwrap();
        let why = format!("p {} was published by CI for commit 000000000000", g.sha);
        assert_eq!(build_ready(&f, &g.sha), crate::ci_publish::Ready::Never(why));
    }

    #[test]
    fn an_expiry_whose_removal_fails_is_recorded_all_the_same() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        let g = gated_publisher(&f, &[]);
        assert_eq!(run_main(&f, &g.sha).status, "pass");
        store.refuse("remove_version", 0, 1);
        assert!(f.forge.expire_version("r", "p", &g.sha).is_err());
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::expired_get(&c, "r", "p", &g.sha).unwrap().is_some());
        assert!(keeps_build(&f, &g.sha), "the version is still there");
        f.forge.expire_version("r", "p", &g.sha).unwrap();
    }

    #[test]
    fn a_consumer_whose_package_cant_be_looked_for_ends_as_an_error() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        set_patience(&mut f);
        let g = gated_publisher(&f, &["use"]);
        assert_eq!(run_main(&f, &g.sha).status, "pass");
        change_note(&f, &g.sha, |n| {
            n.status = "fail".into();
            n.jobs.iter_mut().find(|j| j.job == "build/use").unwrap().status = "fail".into();
        });
        // The plan's look succeeds; the consumer's gate can't.
        store.refuse("version", 1, usize::MAX);
        let n = run_main(&f, &g.sha);
        let used = main_job(&f, &g.sha, "build/use");
        assert_eq!(used.status, "error", "{n:?}");
        assert!(used.summary.as_deref().unwrap_or("").starts_with("can't read the package store"), "{used:?}");
        assert_eq!(std::fs::read_to_string(&g.ran).unwrap(), "ran\n");
    }

    #[test]
    fn a_passed_commit_that_lost_its_package_is_not_superseded_by_mains_head() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let g = gated_publisher(&f, &[]);
        assert_eq!(run_main(&f, &g.sha).status, "pass");
        f.commit_file("main", None, "head", "x");
        f.forge.remove_version("r", "p", &g.sha).unwrap();
        let n = run_main(&f, &g.sha);
        assert_eq!(n.status, "pass", "{n:?}");
        assert!(!f.forge.package_version("r", "p", &g.sha).unwrap().unfinished);
    }

    #[test]
    fn the_sweep_leaves_a_rebuild_of_a_passed_commit_to_finish() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        moved_on_config(&f);
        let gate = f.d.path().join("gate");
        std::fs::write(&gate, "").unwrap();
        // `more` waits for `build`, as `last` needs its package: a job the sweep could skip.
        let flow = format!("on:\n  push:\n    branches: [main]\njobs:\n{}    publish:\n      package: p\n      version: ${{MF_SHA}}\n      files: [out]\n  more:\n    runs-on: default\n    needs: [build]\n    steps:\n      - run: echo hi > out\n    publish:\n      package: q\n      version: ${{MF_SHA}}\n      files: [out]\n  last:\n    runs-on: default\n    needs: [more]\n    steps:\n      - run: 'true'\n", gated_job("build", &gate));
        let sha = f.commit_file("main", Some("main"), ".mf/workflows/build.yml", &flow);
        git::update_ref(&f.bare, &crate::ci_publish::base_ref(&sha), &sha, git::ZERO, "test").unwrap();
        assert_eq!(run_main(&f, &sha).status, "pass");
        f.forge.remove_version("r", "p", &sha).unwrap();
        f.forge.remove_version("r", "q", &sha).unwrap();
        std::fs::remove_file(&gate).unwrap();
        let t = main_run_running(&f, &sha, &["build/build"]);
        f.commit_file("main", None, "head", "x");
        assert_eq!(cancel_unneeded(&f.forge), 0);
        std::fs::write(&gate, "").unwrap();
        t.join().unwrap().unwrap();
        assert_eq!(f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().status, "pass");
        assert!(!f.forge.package_version("r", "p", &sha).unwrap().unfinished);
        assert!(!f.forge.package_version("r", "q", &sha).unwrap().unfinished);
    }

    #[test]
    fn a_build_done_again_for_a_lost_package_starts_no_second_deploy() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let g = gated_publisher(&f, &["use"]);
        assert_eq!(run_main(&f, &g.sha).status, "pass");
        f.forge.remove_version("r", "p", &g.sha).unwrap();
        let n = run_main(&f, &g.sha);
        assert_eq!(n.status, "pass", "{n:?}");
        assert_eq!(f.forge.package_version("r", "p", &g.sha).unwrap().run, Some(n.run));
        assert_eq!(std::fs::read_to_string(&g.ran).unwrap(), "ran\n");
    }

    #[test]
    fn a_version_uploaded_by_hand_is_not_replaced_nor_taken_for_cis() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let g = gated_publisher(&f, &["use"]);
        assert_eq!(run_main(&f, &g.sha).status, "pass");
        // One put up by hand before main's workflows published the package (CI's are its alone now).
        let mut v = f.forge.package_version("r", "p", &g.sha).unwrap();
        v.created_by = "alex".into();
        f.forge.packages.save_version("r", "p", &g.sha, &v).unwrap();
        // A consumer told why, and how to repair it.
        let ready = build_ready(&f, &g.sha);
        assert!(matches!(&ready, crate::ci_publish::Ready::Never(why) if why.contains(&format!("was uploaded by alex, not by CI: `mf package delete p {}`, then `mf ci run main` builds it again", g.sha))), "{ready:?}");
        assert!(!keeps_build(&f, &g.sha));
        change_note(&f, &g.sha, |n| {
            n.status = "fail".into();
            n.jobs.iter_mut().find(|j| j.job == "build/use").unwrap().status = "fail".into();
        });
        let n = run_main(&f, &g.sha);
        assert_eq!(n.status, "error", "{n:?}");
        assert!(summary_of(&f, &g.sha).contains("uploaded by alex, not by CI"), "{n:?}");
        assert_eq!(std::fs::read_to_string(&g.ran).unwrap(), "ran\n", "no consumer takes it");
        let after = f.forge.package_version("r", "p", &g.sha).unwrap();
        assert_eq!((after.created_by.as_str(), after.run), ("alex", v.run));
    }

    #[test]
    fn an_older_runs_held_publish_dropped_by_a_later_one_says_so() {
        let mut f = crate::testfx::fx();
        refusing_store(&mut f);
        let g = gated_publisher(&f, &[]);
        hold_out(&f, &g.sha);
        ended_note(&f, &g.sha, "pass");
        change_note(&f, &g.sha, |n| {
            n.run = 8;
            n.status = "fail".into();
            n.jobs[0].run = Some(7);
        });
        crate::ci_publish::drop_held(&f.forge, "r", &g.sha, 8, None, "run 8 ended fail");
        let log = std::fs::read_to_string(f.d.path().join("publish.log")).unwrap();
        assert!(log.contains("run 8 ended fail: run 7's p was built, not published"), "{log}");
        assert_eq!(main_job(&f, &g.sha, "build/build").summary.as_deref(), Some("built, not published: run 8 ended fail"));
    }

    #[test]
    fn a_publish_owed_shows_on_the_run_and_publishes_once_the_fault_is_gone() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        store.refuse("put_file", 0, usize::MAX);
        let (sha, ran) = signed_with_consumer(&mut f, vec![Duration::from_millis(100); 500]);
        let t = run_on_a_thread(&f, &sha);
        until("a publish to be owed", || summary_of(&f, &sha).contains("publishing: p: "));
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(n.status, "running", "{n:?}");
        assert_eq!(main_job(&f, &sha, "build/build").status, "pass");
        assert!(summary_of(&f, &sha).contains("database is locked"), "{n:?}");
        assert!(!ran.exists(), "the consumer waits");
        // The mark is set just after the note is written.
        until("a drain not to wait for it", || crate::ci_drain::owes_publish("r", &sha));
        store.heal();
        t.join().unwrap().unwrap();
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(n.status, "pass", "{n:?}");
        assert!(!summary_of(&f, &sha).contains("publishing"), "{n:?}");
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), "ran\n");
        assert!(!f.forge.package_version("r", "p", &sha).unwrap().unfinished);
        assert!(!crate::ci_drain::owes_publish("r", &sha));
    }

    #[test]
    fn a_pass_written_before_its_publish_still_holds_its_consumer_until_the_release() {
        // mf-6k3t: an older main run that took the head's pass, its own publish still owed.
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        store.refuse("put_file", 0, usize::MAX);
        let (sha, ran) = signed_with_consumer(&mut f, vec![Duration::from_millis(100); 500]);
        hold_out(&f, &sha);
        let note = ended_note(&f, &sha, "pass");
        crate::ci_publish::release_held(&f.forge, "r", &f.bare, &note);
        assert!(summary_of(&f, &sha).contains("publishing: p: "), "{}", summary_of(&f, &sha));
        let t = run_on_a_thread(&f, &sha);
        until("the rerun to owe the publish", || crate::ci_drain::owes_publish("r", &sha));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!ran.exists(), "the consumer waits");
        store.heal();
        t.join().unwrap().unwrap();
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(n.status, "pass", "{n:?}");
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), "ran\n");
    }

    #[test]
    fn a_publish_that_panics_ends_the_run_as_an_error_and_releases_nothing() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        *store.panic_at.lock().unwrap() = Some("stage");
        let (sha, ran) = signed_with_consumer(&mut f, vec![Duration::from_millis(10); 2]);
        run_commit(&f.forge, &push_job(MAIN, &sha), None).unwrap();
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(n.status, "error", "{n:?}");
        assert!(summary_of(&f, &sha).starts_with("publish failed: build/build: mf failed while publishing"), "{n:?}");
        assert_eq!(main_job(&f, &sha, "build/use").status, "skipped");
        assert!(!ran.exists());
        assert!(!crate::ci_publish::held_dir(&f.forge, "r", &sha).exists());
    }

    #[test]
    fn a_version_belongs_to_the_job_that_began_it() {
        use crate::ci_worker::{PublishRequest, Worker};
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        let sha = f.commit("main", Some("main"), "x");
        let p = workflow::Publish { package: "p".into(), version: "${MF_SHA}".into(), files: vec!["out*".into()], sign: vec!["out*".into()] };
        let publish = |job: &str, name: &str| {
            let dir = f.d.path().join(job);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(name), name).unwrap();
            let log = f.d.path().join("publish.log");
            crate::forge::InProcess::new(&f.forge).publish_files(&PublishRequest { repo: "r", repo_path: &f.bare, run: 7, attempt: 1, sha: &sha, git_ref: MAIN, job_id: &format!("build/{job}"), publish: &p, dir: &dir, log_path: &log })
        };
        store.refuse("put_file", 1, 1000);
        publish("first", "out").unwrap_err();
        store.heal();
        let e = publish("second", "out2").unwrap_err().to_string();
        assert!(e.contains("exists already, half-made"), "{e}");
        assert!(f.forge.package_version("r", "p", &sha).unwrap().unfinished);
        publish("first", "out").unwrap();
        let v = f.forge.package_version("r", "p", &sha).unwrap();
        assert_eq!((file_names(&v), v.unfinished), (vec!["out", "out.sig"], false));
    }

    #[test]
    fn a_half_made_version_with_no_job_in_its_record_is_finished_by_its_run() {
        // mf-6k3t: one an mf before the record kept the job half-made.
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        let sha = f.commit("main", Some("main"), "x");
        store.refuse("put_file", 2, 100);
        publish_two(&f, 7, &sha).unwrap_err();
        store.heal();
        let mut v = f.forge.package_version("r", "p", &sha).unwrap();
        assert_eq!(v.job.take().as_deref(), Some("build/build"));
        f.forge.packages.save_version("r", "p", &sha, &v).unwrap();
        publish_two(&f, 7, &sha).unwrap();
        let v = f.forge.package_version("r", "p", &sha).unwrap();
        assert!(!v.unfinished && v.files.len() == 4 && v.job.is_none(), "{v:?}");
    }

    #[test]
    fn a_publish_that_cannot_pass_by_itself_is_given_up_on_at_once() {
        for (files, key) in [("missing", None), ("out", Some("not a key"))] {
            let mut f = crate::testfx::fx();
            refusing_store(&mut f);
            // Long waits: a try again would outlast the test.
            Arc::get_mut(&mut f.forge).unwrap().publish_later = vec![Duration::from_secs(600); 2];
            let sha = f.commit("main", Some("main"), "x");
            let held = hold_out(&f, &sha);
            let meta = std::fs::read_to_string(held.join("publish.json")).unwrap().replace("[\"out\"]", &format!("[\"{files}\"]"));
            std::fs::write(held.join("publish.json"), meta).unwrap();
            if let Some(text) = key {
                std::fs::write(f.d.path().join("release.pem"), text).unwrap();
            }
            let note = ended_note(&f, &sha, "pass");
            crate::ci_publish::release_held(&f.forge, "r", &f.bare, &note);
            let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
            assert_eq!(n.status, "error", "{files}: {n:?}");
            assert!(!held.exists(), "{files}");
        }
    }

    #[test]
    fn a_publish_given_up_on_is_the_jobs_error_and_a_rerun_publishes() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        // The file goes up, its signature never does: a half-made version.
        store.refuse("put_file", 1, usize::MAX);
        let (sha, ran) = signed_with_consumer(&mut f, vec![Duration::from_millis(10); 2]);
        run_commit(&f.forge, &push_job(MAIN, &sha), None).unwrap();
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(n.status, "error", "{n:?}");
        assert!(summary_of(&f, &sha).starts_with("publish failed: build/build: ") && summary_of(&f, &sha).contains("database is locked"), "{n:?}");
        assert_eq!(main_job(&f, &sha, "build/build").status, "error");
        assert_eq!(main_job(&f, &sha, "build/use").status, "skipped");
        assert!(!ran.exists());
        assert!(f.forge.package_version("r", "p", &sha).is_err(), "the half-made version is removed");
        assert!(!crate::ci_publish::held_dir(&f.forge, "r", &sha).exists());
        store.heal();
        run_commit(&f.forge, &push_job(MAIN, &sha), None).unwrap();
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(n.status, "pass", "{n:?}");
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), "ran\n");
        assert!(!f.forge.package_version("r", "p", &sha).unwrap().unfinished);
    }

    #[test]
    fn stopped_between_the_error_and_dropping_the_files_the_commit_still_builds_and_publishes() {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        store.refuse("put_file", 1, usize::MAX);
        let (sha, ran) = signed_with_consumer(&mut f, vec![Duration::from_secs(600); 2]);
        // The old server's run, waiting for its next try.
        let _old = run_on_a_thread(&f, &sha);
        until("a publish to be owed", || summary_of(&f, &sha).contains("publishing: p: "));
        let mut note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        crate::ci_publish::mark_publish_failed(&mut note, &[("build/build".into(), "gone".into())]);
        note.worker = Some("gone_1".into());
        crate::forge::InProcess::new(&f.forge).post_result("r", &note).unwrap();
        let forge = Arc::new(Forge::with_package_store(f.forge.root.clone(), Arc::new(crate::package_store::CountingStore::new(&f.forge.root.dir))));
        recover(&forge, chrono::Utc::now());
        let (id, job) = crate::ci_workers::take(&forge).unwrap().expect("the run is queued again");
        crate::ci_workers::run_taken(&forge, &job, id);
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(n.status, "pass", "{n:?}");
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), "ran\n");
        let v = f.forge.package_version("r", "p", &sha).unwrap();
        assert!(!v.unfinished && v.run == Some(n.run), "{v:?}");
    }

    #[test]
    fn a_publish_tried_again_holds_up_neither_the_runs_other_jobs_nor_lets_a_consumer_start_early() {
        // mf-6k3t: the signed package goes out mid-run, in its own thread.
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        let (built, slow, out) = (f.d.path().join("built"), f.d.path().join("slow"), f.d.path().join("publish-may-go"));
        *store.stall.lock().unwrap() = Some(out.clone());
        store.refuse("put_file", 0, 2);
        let sig = f.forge.root.dir.join("packages/r/p/$MF_SHA/out.sig");
        let flow = format!(
            "on:\n  push:\n    branches: [main]\njobs:\n{}    publish:\n      package: p\n      version: ${{MF_SHA}}\n      files: [out]\n      sign: [out]\n{}    continue-on-error: true\n  use:\n    runs-on: default\n    needs: [build]\n    steps:\n      - run: test -f \"{}\"\n",
            gated_job("build", &built),
            gated_job("slow", &slow),
            sig.display().to_string().replace('"', "")
        );
        let before = f.commit_file("main", Some("main"), ".mf/workflows/build.yml", &flow);
        let sha = f.commit_file("main", None, "older", "x");
        git::update_ref(&f.bare, &crate::ci_publish::base_ref(&sha), &before, git::ZERO, "test").unwrap();
        let t = main_run_running(&f, &sha, &["build/build", "build/slow"]);
        std::fs::write(&built, "").unwrap();
        until("the build to pass", || main_job(&f, &sha, "build/build").status == "pass");
        // The publish is under way and can't end yet: another job's end is still recorded.
        std::fs::write(&slow, "").unwrap();
        until("the other job to end", || main_job(&f, &sha, "build/slow").status == "pass");
        assert_eq!(main_job(&f, &sha, "build/use").status, "queued", "no package yet");
        assert!(!t.is_finished(), "the run waits for its publish");
        std::fs::write(&out, "").unwrap();
        t.join().unwrap().unwrap();
        assert_eq!(main_job(&f, &sha, "build/use").status, "pass", "{:?}", f.forge.ci_note(&f.bare, &sha));
    }

    #[test]
    fn a_restart_during_a_publish_publishes_it_before_its_consumer_starts_once() {
        restart_during_a_publish(true, false);
    }

    #[test]
    fn a_restart_during_a_publish_with_no_job_left_to_run_publishes_it() {
        restart_during_a_publish(false, false);
    }

    #[test]
    fn a_restart_during_a_scheduled_runs_publish_publishes_it() {
        restart_during_a_publish(false, true);
    }

    /// mf-6k3t: the build has passed and its signed publish is under way, nothing else runs, and
    /// the server stops: no job is left to end, so the resumed run must release it.
    fn restart_during_a_publish(consumer: bool, scheduled: bool) {
        let mut f = crate::testfx::fx();
        let store = refusing_store(&mut f);
        *store.stall.lock().unwrap() = Some(f.d.path().join("never"));
        let ran = f.d.path().join("ran");
        let sig = f.forge.root.dir.join("packages/r/p/$MF_SHA/out.sig").display().to_string().replace('"', "");
        let mut flow = "on:\n  push:\n    branches: [main]\n  schedule:\n    - cron: '0 3 * * *'\njobs:\n  build:\n    runs-on: default\n    steps:\n      - run: echo hi > out\n    publish:\n      package: p\n      version: ${MF_SHA}\n      files: [out]\n      sign: [out]\n".to_string();
        if consumer {
            // Passes only once the signature is up.
            flow += &format!("  use:\n    runs-on: default\n    needs: [build]\n    steps:\n      - run: test -f \"{sig}\" && echo ran >> '{}'\n", ran.display());
        }
        let before = f.commit_file("main", Some("main"), ".mf/workflows/build.yml", &flow);
        let sha = f.commit_file("main", None, "older", "x");
        git::update_ref(&f.bare, &crate::ci_publish::base_ref(&sha), &before, git::ZERO, "test").unwrap();
        let mut old = push_job(MAIN, &sha);
        if scheduled {
            (old.pushed_by, old.scheduled) = ("schedule".into(), vec!["build".into()]);
        }
        // The old server's run: its publish never ends.
        let _old = {
            let (forge, job) = (f.forge.clone(), old);
            std::thread::spawn(move || run_commit(&forge, &job, None))
        };
        until("the publish to be under way", || store.calls().iter().any(|c| c == "stage"));
        assert_eq!(main_job(&f, &sha, "build/build").status, "pass");
        let mut note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(note.status, "running", "{note:?}");
        note.worker = Some("gone_1".into());
        crate::forge::InProcess::new(&f.forge).post_result("r", &note).unwrap();
        let after = std::sync::Arc::new(crate::package_store::CountingStore::new(&f.forge.root.dir));
        let forge = Arc::new(Forge::with_package_store(f.forge.root.clone(), after.clone()));
        recover(&forge, chrono::Utc::now());
        // A scheduled run's jobs can't be planned again from its note: it ends where it is.
        match scheduled {
            true => assert!(crate::ci_workers::take(&forge).unwrap().is_none()),
            false => {
                let (id, job) = crate::ci_workers::take(&forge).unwrap().expect("the run is queued again");
                crate::ci_workers::run_taken(&forge, &job, id);
            }
        }
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(note.status, "pass", "{note:?}");
        if consumer {
            assert_eq!(main_job(&f, &sha, "build/use").status, "pass", "started before the publish, or not at all: {note:?}");
            assert_eq!(std::fs::read_to_string(&ran).unwrap(), "ran\n", "the consumer ran once");
        }
        let v = f.forge.package_version("r", "p", &sha).unwrap_or_else(|e| panic!("never published: {e:?}"));
        assert_eq!((file_names(&v), v.unfinished), (vec!["out", "out.sig"], false));
        assert_eq!(after.calls().iter().filter(|c| *c == "put_file").count(), 2, "published once");
        assert!(!crate::ci_publish::held_dir(&forge, "r", &sha).exists());
    }

    #[test]
    fn recovery_publishes_what_a_passed_run_still_holds_and_no_unfinished_runs() {
        // mf-6k3t: "pass" written, then the server stopped before its publish was done.
        for (status, published, held) in [("pass", true, false), ("fail", false, false), ("error", false, false), ("running", false, true), ("pending", false, true)] {
            let mut f = crate::testfx::fx();
            refusing_store(&mut f);
            let sha = f.commit("main", Some("main"), "x");
            let dir = crate::ci_publish::held_dir(&f.forge, "r", &sha).join("build__build");
            std::fs::create_dir_all(dir.join("files")).unwrap();
            std::fs::write(dir.join("files/out"), "out").unwrap();
            let meta = serde_json::json!({ "job": "build/build", "run": 7, "attempt": 1, "log": f.d.path().join("publish.log"), "publish": { "package": "p", "version": "${MF_SHA}", "files": ["out"], "sign": ["out"] } });
            std::fs::write(dir.join("publish.json"), meta.to_string()).unwrap();
            // A live worker's: only the sweep of held files may touch it.
            let note = serde_json::from_value(serde_json::json!({ "status": status, "run": 7, "sha": sha, "ref": MAIN, "started": "", "log": "", "worker": me() })).unwrap();
            crate::forge::InProcess::new(&f.forge).post_result("r", &note).unwrap();
            recover(&f.forge, chrono::Utc::now());
            let held_dir = crate::ci_publish::held_dir(&f.forge, "r", &sha);
            if !held {
                until("the held files to go", || !held_dir.exists());
            }
            assert_eq!(held_dir.exists(), held, "{status}");
            assert_eq!(f.forge.package_version("r", "p", &sha).is_ok_and(|v| !v.unfinished && v.files.len() == 2), published, "{status}");
        }
    }

    #[test]
    fn publish_files_puts_a_jobs_files_through_the_package_store() {
        // mf-chb.6: CI's publish path writes the package through the store seam too.
        use crate::forge::InProcess;
        use crate::ci_worker::{PublishRequest, Worker};
        use crate::config::Principal;
        use crate::package_store::CountingStore;
        let d = tempfile::tempdir().unwrap();
        let root = crate::config::Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let store = std::sync::Arc::new(CountingStore::new(&d.path().join("store")));
        let forge = Forge::with_package_store(root.clone(), store.clone());
        let owner = Principal { user: "alex".into(), role: crate::config::Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        forge.repo_create(&owner, "r").unwrap();
        let dir = d.path().join("job");
        std::fs::create_dir_all(dir.join("dist")).unwrap();
        std::fs::write(dir.join("dist/site"), b"site").unwrap();
        let sha = "a".repeat(40);
        let p = workflow::Publish { package: "site".into(), version: "${MF_SHA}".into(), files: vec!["dist/site".into()], sign: vec![] };
        let log = d.path().join("job.log");
        let repo = forge.repo("r").unwrap();
        let worker = InProcess::new(&forge);
        let req = PublishRequest { repo: "r", repo_path: &repo, run: 7, attempt: 1, sha: &sha, git_ref: MAIN, job_id: "site/publish", publish: &p, dir: &dir, log_path: &log };
        worker.publish_files(&req).unwrap();
        let (mut r, size) = forge.package_file("r", "site", &sha, "site").unwrap();
        let mut got = String::new();
        r.read_to_string(&mut got).unwrap();
        assert_eq!((got.as_str(), size), ("site", 4));
        assert!(!root.dir.join("packages").exists(), "the root's own packages/ was never touched: {:?}", store.calls());
        let calls = store.calls();
        for need in ["stage", "put_file", "save_version", "version"] {
            assert!(calls.iter().any(|c| c == need), "{need} not called: {calls:?}");
        }
        assert!(std::fs::read_to_string(&log).unwrap().contains("published site"), "{:?}", std::fs::read_to_string(&log));
    }

    #[test]
    fn a_publishing_job_on_main_follows_main_before_the_merge_or_publishes_nothing() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("r.git");
        assert!(Command::new("git").args(["init", "-q", "--bare"]).arg(&repo).status().unwrap().success());
        let w = t.path().join("w");
        assert!(Command::new("git").args(["clone", "-q"]).arg(&repo).arg(&w).status().unwrap().success());
        let commit = |steps: &str, publish: bool| {
            std::fs::create_dir_all(w.join(".mf/workflows")).unwrap();
            let p = if publish { "    publish:\n      package: p\n      version: v\n      files: [a]\n" } else { "" };
            std::fs::write(w.join(".mf/workflows/b.yml"), format!("jobs:\n  b:\n    steps:\n      - run: {steps}\n{p}")).unwrap();
            assert!(Command::new("git").arg("-C").arg(&w).args(["add", "-A"]).status().unwrap().success());
            assert!(Command::new("git").arg("-C").arg(&w).args(["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-q", "-m", steps]).status().unwrap().success());
            assert!(Command::new("git").arg("-C").arg(&w).args(["push", "-q", "origin", "HEAD:refs/heads/main"]).status().unwrap().success());
            git::resolve(&repo, "refs/heads/main").unwrap().unwrap()
        };
        let plan_of = |sha: &str| {
            let mut p = workflow::plan(&workflow_files(&repo, sha).unwrap(), "main").unwrap();
            publish_from_main_before(&repo, sha, workflow::Trigger::Push, &mut p);
            p
        };
        // A repo's first commit publishes from its own workflows.
        let first = commit("echo one", true);
        let p = plan_of(&first);
        assert!(p[0].publish.is_some() && p[0].notice.is_none());
        // A later one with no record of main before it publishes nothing, saying why.
        let second = commit("echo two", true);
        let p = plan_of(&second);
        assert!(p[0].publish.is_none() && p[0].notice.as_deref().unwrap().contains("no record"));
        // With the record: main before's steps, whatever this commit's say.
        git::update_ref(&repo, &base_ref(&second), &first, git::ZERO, "test").unwrap();
        let p = plan_of(&second);
        assert_eq!(p[0].steps[0].run, "echo one");
        assert!(p[0].publish.is_some() && p[0].notice.as_deref().unwrap().contains("before this merge"));
        // A publishing job main didn't have before publishes nothing.
        let third_base = commit("echo three", false);
        let third = commit("echo four", true);
        git::update_ref(&repo, &base_ref(&third), &third_base, git::ZERO, "test").unwrap();
        let p = plan_of(&third);
        assert!(p[0].publish.is_none() && p[0].notice.as_deref().unwrap().contains("had no publishing job"));
        // Publishing less, the job otherwise unchanged: the commit's own list (a revert dropping a
        // file); publishing more, or anything else changed with it, still main before's.
        let write = |files: &str, sign: &str, steps: &str| {
            std::fs::write(w.join(".mf/workflows/b.yml"), format!("jobs:\n  b:\n    steps:\n      - run: {steps}\n    publish:\n      package: p\n      version: v\n      files: [{files}]\n      sign: [{sign}]\n")).unwrap();
            assert!(Command::new("git").arg("-C").arg(&w).args(["add", "-A"]).status().unwrap().success());
            assert!(Command::new("git").arg("-C").arg(&w).args(["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-q", "-m", files]).status().unwrap().success());
            assert!(Command::new("git").arg("-C").arg(&w).args(["push", "-q", "origin", "HEAD:refs/heads/main"]).status().unwrap().success());
            git::resolve(&repo, "refs/heads/main").unwrap().unwrap()
        };
        let wide = write("a, a.sha256, a.debug", "a", "echo five");
        let narrow = write("a, a.sha256", "a", "echo five");
        git::update_ref(&repo, &base_ref(&narrow), &wide, git::ZERO, "test").unwrap();
        let p = plan_of(&narrow);
        assert_eq!(p[0].publish.as_ref().unwrap().files, ["a", "a.sha256"], "the commit's narrower list");
        assert!(p[0].notice.as_deref().unwrap().contains("only publishes less"));
        let wider = write("a, a.sha256, a.debug, b", "a", "echo five");
        git::update_ref(&repo, &base_ref(&wider), &narrow, git::ZERO, "test").unwrap();
        assert_eq!(plan_of(&wider)[0].publish.as_ref().unwrap().files, ["a", "a.sha256"], "more files: main before's");
        let unsigned = write("a, a.sha256", "", "echo five");
        git::update_ref(&repo, &base_ref(&unsigned), &narrow, git::ZERO, "test").unwrap();
        assert_eq!(plan_of(&unsigned)[0].publish.as_ref().unwrap().sign, ["a"], "signing less: main before's");
        let other_steps = write("a", "a", "echo six");
        git::update_ref(&repo, &base_ref(&other_steps), &narrow, git::ZERO, "test").unwrap();
        assert_eq!(plan_of(&other_steps)[0].steps[0].run, "echo five", "steps changed too: main before's");
        // Fewer files with any other key of the job changed: main before's.
        for key in ["lfs: true", "warm: [target]"] {
            let plan = |files: &str, more: &str| {
                let text = format!("jobs:\n  b:\n{more}    steps:\n      - run: 'true'\n    publish:\n      package: p\n      version: v\n      files: [{files}]\n");
                workflow::plan(&[("b".into(), text)], "main").unwrap().remove(0)
            };
            assert!(crate::ci_publish::only_narrows(&plan("a", ""), &plan("a, b", "")));
            assert!(!crate::ci_publish::only_narrows(&plan("a", &format!("    {key}\n")), &plan("a, b", "")), "{key}");
        }
    }

    #[test]
    fn annotations_are_checked_capped_and_kept_per_job_on_the_commit() {
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("1-ci.lint.log");
        std::fs::create_dir_all(out_dir(&log)).unwrap();
        let lines = [
            r#"{"level":"error","gate":"clippy","file":"src/a.rs","line":3,"title":"unused","message":"```rust\nlet x = 1;\n```"}"#,
            r#"{"level":"fatal","message":"m"}"#,
            r#"{"level":"notice","file":"../etc/passwd","message":"m"}"#,
            r#"{"level":"warning","line":0,"message":"m"}"#,
            "not json",
            "",
            r#"{"level":"notice","message":"plain"}"#,
        ];
        std::fs::write(out_dir(&log).join("annotations.jsonl"), lines.join("\n")).unwrap();
        let (kept, wrong) = job_annotations(&log);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0]["file"], "src/a.rs");
        assert_eq!(kept[0]["line"], 3);
        assert_eq!(wrong.len(), 4, "{wrong:?}");
        assert!(wrong[0].starts_with("line 2: level") && wrong[1].starts_with("line 3: file") && wrong[3].starts_with("line 5: not JSON"), "{wrong:?}");
        // Past the cap the rest are dropped, saying so.
        let many: Vec<String> = (0..ANNOTATIONS_MAX + 5).map(|_| r#"{"level":"notice","message":"m"}"#.to_string()).collect();
        std::fs::write(out_dir(&log).join("annotations.jsonl"), many.join("\n")).unwrap();
        let (kept, wrong) = job_annotations(&log);
        assert_eq!(kept.len(), ANNOTATIONS_MAX);
        assert!(wrong[0].contains("dropped"), "{wrong:?}");
        // Stored per job beside the others; a job with none clears its own.
        let repo = t.path().join("r.git");
        assert!(Command::new("git").args(["init", "-q", "--bare"]).arg(&repo).status().unwrap().success());
        let w = t.path().join("w");
        assert!(Command::new("git").args(["clone", "-q"]).arg(&repo).arg(&w).status().unwrap().success());
        assert!(Command::new("git").arg("-C").arg(&w).args(["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-q", "--allow-empty", "-m", "x"]).status().unwrap().success());
        assert!(Command::new("git").arg("-C").arg(&w).args(["push", "-q", "origin", "HEAD:refs/heads/main"]).status().unwrap().success());
        let sha = git::resolve(&repo, "refs/heads/main").unwrap().unwrap();
        let a = vec![serde_json::json!({"level": "error", "message": "m"})];
        store_annotations(&repo, &sha, "ci/lint", 1, &a).unwrap();
        store_annotations(&repo, &sha, "ci/test", 1, &a).unwrap();
        store_annotations(&repo, &sha, "ci/lint", 2, &[]).unwrap();
        let note: serde_json::Value = serde_json::from_str(&git::note_show(&repo, ANNOTATION_NOTES, &sha).unwrap().unwrap()).unwrap();
        assert_eq!(note.as_object().unwrap().keys().collect::<Vec<_>>(), ["ci/test"]);
    }

    #[test]
    fn oversized_annotation_and_junit_files_are_capped_and_named_not_loaded_whole() {
        // mf-ni4: a job's $MF_OUT files are read with caps, so one giant report can't hold the
        // server's memory.
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("1-ci.test.log");
        let out = out_dir(&log);
        std::fs::create_dir_all(&out).unwrap();
        let line = format!("{{\"level\":\"notice\",\"message\":\"{}\"}}\n", "x".repeat(4 << 10));
        let mut many = String::new();
        while many.len() <= ANNOTATIONS_READ_MAX as usize {
            many.push_str(&line);
        }
        std::fs::write(out.join("annotations.jsonl"), many).unwrap();
        let (kept, wrong) = job_annotations(&log);
        assert_eq!(kept.len(), ANNOTATIONS_MAX, "the readable part is still kept");
        assert!(wrong.iter().any(|w| w.contains("annotations.jsonl") && w.contains("over 4 MiB")), "{wrong:?}");
        // A sparse JUnit report this big is skipped by its size, never read.
        let junit = out.join("junit.xml");
        std::fs::File::create(&junit).unwrap().set_len(JUNIT_READ_MAX + 1).unwrap();
        let (_, wrong) = job_annotations(&log);
        assert!(wrong.iter().any(|w| w.contains("junit.xml") && w.contains("over 8 MiB")), "{wrong:?}");
    }

    #[test]
    fn a_report_rewritten_by_the_candidate_rerun_is_read_as_one_flaky_warning_not_a_failure() {
        // mf-hpwj: the real deploy/ci-tests.sh rewrite, with XML-special failure text, fed to mf's
        // own JUnit reader: pass, one flaky warning with the first failure's text, no failure,
        // same test count.
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let work = d.path().join("w");
        std::fs::create_dir_all(work.join("deploy")).unwrap();
        std::fs::create_dir_all(work.join("bin")).unwrap();
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        std::fs::copy(here.join("deploy/ci-tests.sh"), work.join("deploy/ci-tests.sh")).unwrap();
        std::fs::write(work.join("deploy/e2e-needed.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        let cargo = work.join("bin/cargo");
        std::fs::write(&cargo, "#!/bin/sh\nmkdir -p target/nextest/ci\ncase \" $* \" in\n  *\" --no-tests=fail \"*) cp \"$FAKE_RERUN\" target/nextest/ci/junit.xml ;;\n  *) cp \"$FAKE_FULL\" target/nextest/ci/junit.xml; exit 100 ;;\nesac\n").unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        let full = d.path().join("full.xml");
        let rerun = d.path().join("rerun.xml");
        std::fs::write(&full, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites name=\"nextest-run\" tests=\"2\" failures=\"1\" errors=\"0\">\n<testsuite name=\"probe\" tests=\"2\" failures=\"1\" errors=\"0\">\n<testcase name=\"bad\" classname=\"probe\"><failure message=\"panicked &quot;x&quot;\" type=\"test failure with exit code 101\">thread &apos;bad&apos; panicked at src/lib.rs:4:9:\nfirst &lt;fail&gt; &amp; ]]&gt; &quot;q&quot;\nline2</failure></testcase>\n<testcase name=\"good\" classname=\"probe\"/>\n</testsuite>\n</testsuites>\n").unwrap();
        std::fs::write(&rerun, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites name=\"nextest-run\" tests=\"1\" failures=\"0\" errors=\"0\"><testsuite name=\"probe\" tests=\"1\" failures=\"0\" errors=\"0\"><testcase name=\"bad\" classname=\"probe\"/></testsuite></testsuites>\n").unwrap();
        let log = d.path().join("1-ci.test.log");
        let out = out_dir(&log);
        let o = Command::new("sh")
            .arg(work.join("deploy/ci-tests.sh"))
            .current_dir(&work)
            // A job's own hint would add a first pass.
            .env_remove("MF_PRIOR_FAILURES")
            .env_remove("MF_TEST_PART")
            .env("PATH", format!("{}:{}", work.join("bin").display(), std::env::var("PATH").unwrap_or_default()))
            .env("MF_OUT", &out)
            .env("CARGO_TARGET_DIR", d.path().join("target"))
            .env("MF_QUEUE_CANDIDATE", "1")
            .env("MF_REF", "refs/heads/agent/x")
            .env("MF_BISECT", "0")
            .env("FAKE_FULL", &full)
            .env("FAKE_RERUN", &rerun)
            .output()
            .unwrap();
        assert!(o.status.success(), "ci-tests: {}", String::from_utf8_lossy(&o.stderr));
        let report = std::fs::read_to_string(out.join("artifacts/junit.xml")).unwrap();
        assert!(report.contains("<flakyFailure") && !report.contains("<failure"), "{report}");
        assert!(report.contains("]]&gt;") && report.contains("&lt;fail&gt;") && report.contains("&amp;") && report.contains("line2"), "first failure text kept: {report}");
        let r = job_report(&log);
        assert!(r.wrong.is_empty(), "{:?}", r.wrong);
        assert_eq!(r.tests_run, Some(2), "same test count");
        assert!(r.annotations.is_empty() && r.failed.is_empty(), "no failure: {:?} {:?}", r.annotations, r.failed);
        assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
        let w = &r.warnings[0];
        assert_eq!((w.kind.as_str(), w.test.as_str(), w.classname.as_deref(), w.retries), ("flaky", "bad", Some("probe"), 1));
        assert_eq!((w.file.as_deref(), w.line), (Some("src/lib.rs"), Some(4)), "the first failure's text survived: {w:?}");
    }

    #[test]
    fn a_nextest_flaky_testcase_becomes_a_warning_not_a_failure_annotation() {
        // mf-wqy.1: nextest's <flakyFailure> on a testcase that finally passed is a warning,
        // with the test, its file:line and failed attempts; it is not a failure annotation.
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("1-ci.test.log");
        std::fs::create_dir_all(out_dir(&log)).unwrap();
        std::fs::write(out_dir(&log).join("junit.xml"), r#"<?xml version="1.0"?>
<testsuite name="pkg"><testcase name="tests::flaky" classname="pkg" timestamp="2026-12-17T09:05:06Z" time="0.03">
<flakyFailure message="panicked" type="test failure with exit code 101">thread &apos;tests::flaky&apos; panicked at src/lib.rs:8:9:
first attempt fails</flakyFailure></testcase>
<testcase name="tests::passes" classname="pkg" time="0.01"/></testsuite>"#).unwrap();
        let (ann, warnings, wrong) = job_annotations_with_warnings(&log);
        assert!(ann.is_empty(), "a passed-on-retry test is not a failure annotation: {ann:?}");
        assert!(wrong.is_empty(), "{wrong:?}");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let w = &warnings[0];
        assert_eq!((w.kind.as_str(), w.test.as_str(), w.retries, w.count), ("flaky", "tests::flaky", 1, None));
        assert_eq!((w.file.as_deref(), w.line), (Some("src/lib.rs"), Some(8)), "file:line, not the column: {w:?}");
        // A testcase with a failure and a flaky attempt is still a failure, not a warning.
        let log2 = t.path().join("2-ci.test.log");
        std::fs::create_dir_all(out_dir(&log2)).unwrap();
        std::fs::write(out_dir(&log2).join("junit.xml"), r#"<testsuite><testcase name="tests::still_fails"><flakyFailure>x</flakyFailure><failure message="no">failed</failure></testcase></testsuite>"#).unwrap();
        let (ann, warnings, _) = job_annotations_with_warnings(&log2);
        assert_eq!(ann.len(), 1);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn a_jobs_junit_report_becomes_failure_annotations() {
        // mf-i1t: nextest/cargo2junit's failed testcases become annotations by themselves: name,
        // file:line where the report has it (or finds it), and the failure's first lines.
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("1-ci.test.log");
        std::fs::create_dir_all(out_dir(&log).join("nested")).unwrap();
        std::fs::write(out_dir(&log).join("junit.xml"), r#"<?xml version="1.0"?>
<testsuites><testsuite name="test"><testcase name="a::passes" classname="a" file="src/a.rs" line="3"/>
<testcase name="b::fails" classname="b" file="src/b.rs" line="42"><failure message="assertion failed">thread 'b::fails' panicked at src/b.rs:42:
left: 1
right: 2</failure></testcase>
<testcase name="c::errors"><error>src/c.rs:7: boom</error></testcase>
</testsuite></testsuites>"#).unwrap();
        let (kept, wrong) = job_annotations(&log);
        assert!(wrong.is_empty(), "{wrong:?}");
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert_eq!((kept[0]["file"].as_str(), kept[0]["line"].as_u64()), (Some("src/b.rs"), Some(42)));
        assert!(kept[0]["message"].as_str().unwrap().starts_with("test b::fails failed at src/b.rs:42:"), "{:?}", kept[0]);
        assert!(kept[0]["message"].as_str().unwrap().contains("left: 1"), "{:?}", kept[0]);
        // No file attribute: the text's `src/c.rs:7` is the place.
        assert_eq!((kept[1]["file"].as_str(), kept[1]["line"].as_u64()), (Some("src/c.rs"), Some(7)));
        assert_eq!(kept[1]["title"], "test c::errors failed");
        // A report under a directory is read too.
        let nested = t.path().join("2-ci.other.log");
        std::fs::create_dir_all(out_dir(&nested).join("report")).unwrap();
        std::fs::write(out_dir(&nested).join("report/junit.xml"), r#"<testsuite><testcase name="d" file="d.rs" line="9"><failure>nope</failure></testcase></testsuite>"#).unwrap();
        assert_eq!(junit_annotations(&nested).0.len(), 1);
    }

    #[test]
    fn a_summarys_line_is_its_first_heading_as_plain_text() {
        assert_eq!(one_line("intro\n\n## **3** tests `failed`\nmore").as_deref(), Some("3 tests failed"));
        assert_eq!(one_line("```\ncode\n```\nplain [link](https://x.example) and ![img](y.png)").as_deref(), Some("code"));
        assert_eq!(one_line("plain [link](https://x.example) <b>bold</b>").as_deref(), Some("plain link bold"));
        // mf-4rbn: a test's name keeps its underscores; emphasis by underscore still goes.
        assert_eq!(one_line("test_total_includes_tax failed").as_deref(), Some("test_total_includes_tax failed"));
        assert_eq!(one_line("_two_ __bold__ a__b `_private_`").as_deref(), Some("two bold a__b _private_"));
        // A name's own leading underscore stays, and so does a code span's after a lone backtick.
        assert_eq!(one_line("_run_tests failed").as_deref(), Some("_run_tests failed"));
        assert_eq!(one_line("__init__.py and _private: **_really_** _so_.").as_deref(), Some("init.py and _private: really so."));
        assert_eq!(one_line("the ` key: `__init__` failed").as_deref(), Some("the key: __init__ failed"));
        assert_eq!(one_line("`__init__` and a last `").as_deref(), Some("__init__ and a last"));
        assert_eq!(one_line("\n\n"), None);
        let long = format!("# {}", "x".repeat(300));
        assert_eq!(one_line(&long).unwrap().chars().count(), 201);
        // Cut to 64 KiB in place, saying so; the line comes from what's left.
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("1-ci.test.log");
        std::fs::create_dir_all(out_dir(&log)).unwrap();
        std::fs::write(out_dir(&log).join("summary.md"), format!("# Big\n{}", "é".repeat(SUMMARY_MAX))).unwrap();
        assert_eq!(job_summary(&log).as_deref(), Some("Big"));
        let kept = std::fs::read_to_string(out_dir(&log).join("summary.md")).unwrap();
        assert!(kept.len() < SUMMARY_MAX + 200 && kept.ends_with("over 64 KiB)*\n"), "{}", kept.len());
        assert_eq!(job_summary(&t.path().join("2-ci.none.log")), None);
    }

    #[test]
    fn mf_out_counts_files_and_directories_apart_and_caps_directories() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        for d in 0..200 {
            let dir = src.join(format!("d{d}"));
            std::fs::create_dir_all(&dir).unwrap();
            for f in 0..5 {
                std::fs::write(dir.join(format!("f{f}")), "x").unwrap();
            }
        }
        let pack = |name: &str, from: &Path| {
            let p = t.path().join(name);
            assert!(Command::new("tar").arg("-C").arg(from).arg("-cf").arg(&p).arg(".").status().unwrap().success());
            p
        };
        let tar = pack("ok.tar", &src);
        let k = unpack_out(&tar, &t.path().join("s1"), &t.path().join("k1")).unwrap();
        assert!(matches!(k, OutKept::Kept { files: 1000, .. }), "1000 files in 200 directories are kept: {k:?}");
        assert_eq!(std::fs::read_to_string(t.path().join("k1/d199/f4")).unwrap(), "x");
        let k = collect_out(&src, &t.path().join("c1")).unwrap();
        assert!(matches!(k, OutKept::Kept { files: 1000, .. }), "{k:?}");
        // One more file: over the file cap.
        std::fs::write(src.join("one-more"), "x").unwrap();
        let tar = pack("many.tar", &src);
        let k = unpack_out(&tar, &t.path().join("s2"), &t.path().join("k2")).unwrap();
        assert!(matches!(&k, OutKept::Dropped(w) if w.contains("more than 1000 files")), "{k:?}");
        let k = collect_out(&src, &t.path().join("c2")).unwrap();
        assert!(matches!(&k, OutKept::Dropped(w) if w.contains("more than 1000 files")), "{k:?}");
        // Directories have a limit of their own.
        let dirs = t.path().join("dirs");
        for d in 0..=OUT_MAX_DIRS {
            std::fs::create_dir_all(dirs.join(format!("d{d}"))).unwrap();
        }
        let tar = pack("dirs.tar", &dirs);
        let k = unpack_out(&tar, &t.path().join("s3"), &t.path().join("k3")).unwrap();
        assert!(matches!(&k, OutKept::Dropped(w) if w.contains("more than 10000 directories")), "{k:?}");
        let k = collect_out(&dirs, &t.path().join("c3")).unwrap();
        assert!(matches!(&k, OutKept::Dropped(w) if w.contains("more than 10000 directories")), "{k:?}");
    }

    #[test]
    fn mf_out_keeps_plain_files_refuses_links_and_drops_everything_over_the_caps() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("out"), t.path().join("kept"));
        std::fs::create_dir_all(src.join("reports")).unwrap();
        std::fs::write(src.join("summary.md"), "# ok").unwrap();
        std::fs::write(src.join("reports/a.xml"), "<a/>").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", src.join("passwd")).unwrap();
        std::fs::write(t.path().join("elsewhere"), "x").unwrap();
        std::fs::hard_link(t.path().join("elsewhere"), src.join("linked")).unwrap();
        match collect_out(&src, &dest).unwrap() {
            OutKept::Kept { files, bytes, refused } => {
                assert_eq!((files, bytes), (2, 8));
                assert_eq!(refused, ["linked", "passwd"]);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(std::fs::read_to_string(dest.join("reports/a.xml")).unwrap(), "<a/>");
        assert!(!dest.join("passwd").exists() && !dest.join("linked").exists());
        // Empty: nothing to say.
        let empty = t.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert_eq!(collect_out(&empty, &t.path().join("e2")).unwrap(), OutKept::Empty);
        assert_eq!(OutKept::Empty.say(), None);
        // Directories and no file (mf-c2uj): said, as nothing kept.
        std::fs::create_dir_all(t.path().join("hollow/artifacts")).unwrap();
        assert_eq!(collect_out(&t.path().join("hollow"), &t.path().join("h2")).unwrap(), OutKept::Hollow);
        // Over the file count: nothing kept, and why.
        let many = t.path().join("many");
        std::fs::create_dir(&many).unwrap();
        for i in 0..=OUT_MAX_FILES {
            std::fs::write(many.join(i.to_string()), "").unwrap();
        }
        let k = collect_out(&many, &t.path().join("m2")).unwrap();
        assert!(matches!(&k, OutKept::Dropped(w) if w.contains("files")), "{k:?}");
        assert!(!t.path().join("m2").exists());
        assert!(k.say().unwrap().contains("kept nothing"));
    }

    #[test]
    fn mf_out_from_a_box_is_unpacked_only_when_it_holds_plain_files() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        std::fs::create_dir_all(src.join("d")).unwrap();
        std::fs::write(src.join("d/f"), "hi").unwrap();
        let tar = |name: &str, extra: &dyn Fn(&Path)| {
            extra(&src);
            let p = t.path().join(name);
            assert!(Command::new("tar").arg("-C").arg(&src).arg("-cf").arg(&p).arg(".").status().unwrap().success());
            p
        };
        let good = tar("good.tar", &|_| {});
        let k = unpack_out(&good, &t.path().join("s1"), &t.path().join("k1")).unwrap();
        assert!(matches!(k, OutKept::Kept { files: 1, bytes: 2, .. }), "{k:?}");
        assert_eq!(std::fs::read_to_string(t.path().join("k1/d/f")).unwrap(), "hi");
        // A symlink in the archive refuses all of it: nothing is unpacked through it.
        let bad = tar("bad.tar", &|s| std::os::unix::fs::symlink("/etc", s.join("etc")).unwrap());
        let k = unpack_out(&bad, &t.path().join("s2"), &t.path().join("k2")).unwrap();
        assert!(matches!(&k, OutKept::Dropped(w) if w.contains("symlinks")), "{k:?}");
        assert!(!t.path().join("s2").exists() && !t.path().join("k2").exists());
    }

    #[test]
    fn an_archive_that_isnt_a_plain_tar_is_not_unpacked_and_its_declared_sizes_are_checked_first() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("f"), "secret-marker").unwrap();
        std::fs::write(src.join("g"), "0123456789").unwrap();
        let plain = t.path().join("plain.tar");
        assert!(Command::new("tar").arg("-C").arg(&src).arg("-cf").arg(&plain).arg(".").status().unwrap().success());
        let gz = t.path().join("gz.tar.gz");
        assert!(Command::new("tar").arg("-C").arg(&src).arg("-czf").arg(&gz).arg(".").status().unwrap().success());
        // A compressed archive, and a gzip one with tar's magic written into its bytes: refused,
        // and tar (given no PATH) can't start gzip on it.
        let k = unpack_out(&gz, &t.path().join("s1"), &t.path().join("k1")).unwrap();
        assert!(matches!(&k, OutKept::Dropped(w) if w.contains("isn't a plain uncompressed tar")), "{k:?}");
        let poly = t.path().join("poly.tar");
        std::fs::copy(&gz, &poly).unwrap();
        let mut b = std::fs::read(&poly).unwrap();
        b.resize(300, 0);
        b[257..262].copy_from_slice(b"ustar");
        std::fs::write(&poly, b).unwrap();
        let k = unpack_out(&poly, &t.path().join("s2"), &t.path().join("k2")).unwrap();
        assert!(matches!(k, OutKept::Dropped(_)), "{k:?}");
        assert!(!t.path().join("s2/f").exists() && !t.path().join("k2").exists(), "nothing of it is unpacked");
        // A gzip archive whose own bytes 257..262 spell tar's magic (a stored block carrying a
        // tar whose unused header bytes say the same): the magic isn't enough, tar is given no
        // PATH to find gzip with.
        let mut d = std::fs::read(&plain).unwrap();
        d[242..247].copy_from_slice(b"ustar");
        d[148..156].copy_from_slice(b"        ");
        let sum: u32 = d[..512].iter().map(|b| *b as u32).sum();
        d[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        let plain_fixed = t.path().join("fixed.tar");
        std::fs::write(&plain_fixed, &d).unwrap();
        assert!(Command::new("tar").arg("-tf").arg(&plain_fixed).output().unwrap().status.success(), "the tar with junk linkname reads");
        let mut gz2 = Vec::new();
        {
            use std::io::Write as _;
            let mut enc = flate2::write::GzEncoder::new(&mut gz2, flate2::Compression::none());
            enc.write_all(&d).unwrap();
            enc.finish().unwrap();
        }
        assert_eq!(&gz2[257..262], b"ustar", "a stored gzip stream with its payload's bytes at 257");
        let gzip_tar_ustar = t.path().join("both.tar");
        std::fs::write(&gzip_tar_ustar, &gz2).unwrap();
        let k = unpack_out(&gzip_tar_ustar, &t.path().join("s3"), &t.path().join("k3")).unwrap();
        assert!(matches!(&k, OutKept::Dropped(w) if w.contains("doesn't read")), "{k:?}");
        assert!(!t.path().join("s3/f").exists() && !t.path().join("k3").exists(), "nothing is unpacked");
        // Even past the checks, unpacking it can't decompress: tar has no PATH to find gzip in.
        let s4 = t.path().join("s4");
        std::fs::create_dir_all(&s4).unwrap();
        let e = unpack_plain_tar(&gzip_tar_ustar, &s4, OUT_MAX_BYTES, &["--no-same-owner"]).unwrap().expect_err("tar with no PATH can't decompress it");
        assert!(e.contains("unpacking it failed"), "{e}");
        assert!(!s4.join("f").exists(), "nothing is unpacked");
        // Sizes and entries are summed from the listing before anything is opened for extraction.
        assert_eq!(plain_tar_check(&plain, 10, 10, 100).unwrap().unwrap(), TarCheck { files: 2, dirs: 1, bytes: 23, root: true }, "its `.` directory and two files");
        assert!(matches!(plain_tar_check(&plain, 1, 10, 100).unwrap(), Err(w) if w.contains("more than 1 files")));
        assert!(matches!(plain_tar_check(&plain, 10, 0, 100).unwrap(), Err(w) if w.contains("more than 0 directories")));
        assert!(matches!(plain_tar_check(&plain, 10, 10, 21).unwrap(), Err(w) if w.contains("more than 21 bytes")));
    }

    /// One 512-byte ustar header (as an archive can carry it) with a checksum.
    fn test_tar_header(name: &[u8], kind: u8, size: u64, link: &[u8]) -> Vec<u8> {
        let mut h = vec![0u8; 512];
        h[..name.len()].copy_from_slice(name);
        h[100..108].copy_from_slice(b"0000644\0");
        h[108..116].copy_from_slice(b"0000000\0");
        h[116..124].copy_from_slice(b"0000000\0");
        h[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0");
        h[156] = kind;
        h[157..157 + link.len()].copy_from_slice(link);
        h[257..265].copy_from_slice(b"ustar  \0");
        h[148..156].copy_from_slice(b"        ");
        let sum: u32 = h.iter().map(|b| *b as u32).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        h
    }

    fn test_tar_pad(mut v: Vec<u8>) -> Vec<u8> {
        while !v.len().is_multiple_of(512) {
            v.push(0);
        }
        v
    }

    fn test_pax_record(k: &str, v: &str) -> Vec<u8> {
        let body = format!(" {k}={v}\n").into_bytes();
        let mut n = body.len() + 1;
        while n.to_string().len() + body.len() != n {
            n += 1;
        }
        let mut out = n.to_string().into_bytes();
        out.extend_from_slice(&body);
        out
    }

    fn test_pax_header(kind: u8, k: &str, v: &str) -> Vec<u8> {
        let data = test_pax_record(k, v);
        let name = if kind == b'g' { b"pax_global_header".as_slice() } else { b"PaxHeaders/x".as_slice() };
        let mut out = test_tar_header(name, kind, data.len() as u64, b"");
        out.extend(test_tar_pad(data));
        out
    }

    /// Archives whose listing is a directory of size 512 but whose unpack reads the entry's data
    /// as further headers: the shapes a listing that only looks at the type doesn't catch.
    fn listing_says_directory_but_unpacks_more() -> Vec<(&'static str, Vec<u8>)> {
        let inner = test_tar_header(b"sym", b'2', 0, b"/etc/passwd");
        let inner_len = inner.len() as u64;
        let zeros = vec![0u8; 1024];
        let finish = |mut v: Vec<u8>| {
            v.extend_from_slice(&zeros);
            v
        };
        let mut forms: Vec<(&'static str, Vec<u8>)> = vec![];
        for (name, kind) in [("type 0", b'0'), ("type NUL", 0u8)] {
            let mut v = test_tar_header(b"d/", kind, inner_len, b"");
            v.extend_from_slice(&inner);
            forms.push((name, finish(v)));
        }
        let longname = [b"x".repeat(120), b"/".to_vec()].concat();
        let mut v = test_tar_header(b"././@LongLink", b'L', (longname.len() + 1) as u64, b"");
        v.extend(test_tar_pad([longname.as_slice(), b"\0"].concat()));
        v.extend(test_tar_header(b"placeholder", b'0', inner_len, b""));
        v.extend_from_slice(&inner);
        forms.push(("GNU long name", finish(v)));
        let longpath = [b"y".repeat(120), b"/".to_vec()].concat();
        let mut v = test_pax_header(b'x', "path", &String::from_utf8(longpath).unwrap());
        v.extend(test_tar_header(b"placeholder", b'0', inner_len, b""));
        v.extend_from_slice(&inner);
        forms.push(("pax path", finish(v)));
        let mut v = test_pax_header(b'x', "size", &inner.len().to_string());
        v.extend(test_tar_header(b"d/", b'0', 0, b""));
        v.extend_from_slice(&inner);
        forms.push(("pax size", finish(v)));
        let mut v = test_pax_header(b'g', "path", "d/");
        v.extend(test_tar_header(b"placeholder", b'0', inner_len, b""));
        v.extend_from_slice(&inner);
        forms.push(("global pax path", finish(v)));
        let mut v = test_pax_header(b'g', "size", &inner.len().to_string());
        v.extend(test_tar_header(b"d/", b'0', 0, b""));
        v.extend_from_slice(&inner);
        forms.push(("global pax size", finish(v)));
        forms
    }

    #[test]
    fn a_directory_entry_with_data_is_refused_by_the_listing_and_the_unpack() {
        let t = tempfile::tempdir().unwrap();
        for (what, bytes) in listing_says_directory_but_unpacks_more() {
            let tar = t.path().join(format!("{}.tar", what.replace(' ', "-")));
            std::fs::write(&tar, &bytes).unwrap();
            let files = t.path().join(format!("p-{}", what.replace(' ', "-")));
            std::fs::create_dir_all(&files).unwrap();
            let e = unpack_publish_tar(&tar, &files).unwrap_err().to_string();
            assert!(e.contains("directory entry with a size"), "{what}: {e}");
            assert!(std::fs::read_dir(&files).unwrap().next().is_none(), "{what}: nothing is unpacked");
            let staging = t.path().join(format!("s-{}", what.replace(' ', "-")));
            let dest = t.path().join(format!("k-{}", what.replace(' ', "-")));
            let k = unpack_out(&tar, &staging, &dest).unwrap();
            assert!(matches!(&k, OutKept::Dropped(w) if w.contains("directory entry with a size")), "{what}: {k:?}");
            assert!(!staging.exists() && !dest.exists(), "{what}: nothing stays unpacked");
        }
    }

    #[test]
    fn the_job_boxes_prelude_refuses_a_directory_entry_with_data() {
        let t = tempfile::tempdir().unwrap();
        for (what, bytes) in listing_says_directory_but_unpacks_more() {
            let b = t.path().join(format!("box-{}", what.replace(' ', "-")));
            std::fs::create_dir_all(b.join("work")).unwrap();
            std::fs::write(b.join("job.sh"), "echo ran\n").unwrap();
            std::fs::write(b.join(FETCHED), &bytes).unwrap();
            let dir = b.display().to_string();
            let cargo = t.path().join(format!("cargo-{}", what.replace(' ', "-")));
            std::fs::create_dir_all(&cargo).unwrap();
            let o = Command::new("bash")
                .arg("-c")
                .arg(box_prelude_in(&BTreeMap::new(), &dir, &[], &[]))
                .env("CARGO_HOME", &cargo)
                .env("PATH", std::env::var("PATH").unwrap())
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&o.stderr).to_string();
            assert_eq!(o.status.code(), Some(97), "{what}: {said}");
            assert!(said.contains("the fetch box's archive isn't taken: a directory entry with a size"), "{what}: {said}");
            assert!(std::fs::read_dir(&b).unwrap().flatten().all(|e| e.file_name() != "d" && e.file_name() != "sym"), "{what}: nothing was unpacked");
        }
    }

    #[test]
    fn an_unpack_that_isnt_what_its_listing_said_is_refused_and_removed() {
        let t = tempfile::tempdir().unwrap();
        let mut bytes = test_tar_header(b"same", b'0', 1, b"");
        bytes.extend(test_tar_pad(b"a".to_vec()));
        bytes.extend(test_tar_header(b"same", b'0', 2, b""));
        bytes.extend(test_tar_pad(b"bb".to_vec()));
        bytes.extend(vec![0u8; 1024]);
        let tar = t.path().join("twice.tar");
        std::fs::write(&tar, &bytes).unwrap();
        let check = plain_tar_check(&tar, 10, 10, 100).unwrap().unwrap();
        assert_eq!((check.files, check.dirs, check.bytes, check.root), (2, 0, 3, false));
        let files = t.path().join("p-files");
        std::fs::create_dir_all(&files).unwrap();
        let e = unpack_publish_tar(&tar, &files).unwrap_err().to_string();
        assert!(e.contains("aren't what its listing said"), "{e}");
        assert!(!files.exists(), "the publish staging is removed");
        let staging = t.path().join("p-staging");
        let dest = t.path().join("p-dest");
        let k = unpack_out(&tar, &staging, &dest).unwrap();
        assert!(matches!(&k, OutKept::Dropped(w) if w.contains("aren't what its listing said")), "{k:?}");
        assert!(!staging.exists() && !dest.exists(), "the out staging is removed");
        let direct = t.path().join("direct");
        std::fs::create_dir_all(&direct).unwrap();
        std::fs::write(direct.join("f"), "x").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", direct.join("link")).unwrap();
        let e = check_unpacked(&direct, &TarCheck { files: 1, dirs: 0, bytes: 1, root: false }).unwrap_err();
        assert!(e.contains("only plain files and directories"), "{e}");
    }

    #[test]
    fn an_unpack_stops_at_the_file_size_limit() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("big"), vec![b'x'; 10_000]).unwrap();
        let tar = t.path().join("plain.tar");
        assert!(Command::new("tar").arg("-C").arg(&src).arg("-cf").arg(&tar).arg("big").status().unwrap().success());
        let dest = t.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let e = unpack_plain_tar(&tar, &dest, 1024, &["--no-same-owner"]).unwrap().expect_err("the file-size limit stops the unpack");
        assert!(e.contains("unpacking it failed"), "{e}");
        assert!(std::fs::metadata(dest.join("big")).map_or(true, |m| m.len() < 10_000), "not the whole file");
    }

    #[test]
    fn a_fetch_archive_that_isnt_a_plain_tar_isnt_unpacked_in_the_job_box() {
        let t = tempfile::tempdir().unwrap();
        let stage = t.path().join("stage");
        std::fs::create_dir_all(stage.join("registry/cache/r")).unwrap();
        std::fs::write(stage.join("registry/cache/r/x-1.0.crate"), "crate").unwrap();
        for compressed in [false, true] {
            let b = t.path().join(format!("box-{compressed}"));
            std::fs::create_dir_all(b.join("work")).unwrap();
            std::fs::write(b.join("job.sh"), "exit 0\n").unwrap();
            let args = if compressed { "-czf" } else { "-cf" };
            assert!(Command::new("tar").arg("-C").arg(&stage).arg(args).arg(b.join(FETCHED)).arg("registry").status().unwrap().success());
            let dir = b.display().to_string();
            let cargo = t.path().join(format!("cargo-{compressed}"));
            std::fs::create_dir_all(cargo.join("registry/cache")).unwrap();
            let o = Command::new("bash").arg("-c").arg(box_prelude_in(&BTreeMap::new(), &dir, &[], &[])).env("CARGO_HOME", &cargo).env("PATH", std::env::var("PATH").unwrap()).output().unwrap();
            let said = String::from_utf8_lossy(&o.stderr).to_string();
            let got = t.path().join(format!("cargo-{compressed}")).join("registry/cache/r/x-1.0.crate");
            if compressed {
                assert_eq!(o.status.code(), Some(97), "{said}");
                assert!(said.contains("the fetch box's archive isn't taken") && said.contains("plain uncompressed tar"), "{said}");
                assert!(!got.exists(), "nothing of it was unpacked");
            } else {
                assert!(o.status.success() && got.exists(), "{said}");
            }
        }
        // A real npm cache (2000 files) and a crate far over $MF_OUT's 64 MiB come through whole:
        // no count or size limit holds this archive (it unpacks into the job's own box).
        let b = t.path().join("box-npm");
        std::fs::create_dir_all(b.join("work")).unwrap();
        std::fs::write(b.join("job.sh"), "exit 0\n").unwrap();
        let stage = t.path().join("stage-npm");
        let dirs = stage.join(".npm-cache/_cacache");
        std::fs::create_dir_all(&dirs).unwrap();
        for i in 0..2000 {
            let d = dirs.join(format!("d{}", i / 100));
            if i % 100 == 0 {
                std::fs::create_dir_all(&d).unwrap();
            }
            std::fs::write(d.join(format!("f{i}")), "x").unwrap();
        }
        assert!(Command::new("tar").arg("-C").arg(&stage).arg("-cf").arg(b.join(FETCHED)).arg(".npm-cache").status().unwrap().success());
        let home = t.path().join("home-npm");
        std::fs::create_dir_all(&home).unwrap();
        let dir = b.display().to_string();
        let o = Command::new("bash").arg("-c").arg(box_prelude_in(&BTreeMap::new(), &dir, &[], &[])).env("HOME", &home).env("CARGO_HOME", t.path().join("cargo-npm")).env_remove("npm_config_cache").env("PATH", std::env::var("PATH").unwrap()).output().unwrap();
        let said = String::from_utf8_lossy(&o.stderr).to_string();
        assert!(o.status.success(), "{said}");
        let mut got = 0;
        let mut stack = vec![home.join(".npm")];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else {
                    got += 1;
                }
            }
        }
        assert_eq!(got, 2000, "the whole npm cache, {said}");
        let b = t.path().join("box-big");
        std::fs::create_dir_all(b.join("work")).unwrap();
        std::fs::write(b.join("job.sh"), "exit 0\n").unwrap();
        let big_stage = t.path().join("stage-big");
        std::fs::create_dir_all(big_stage.join("registry/cache/r")).unwrap();
        let big = big_stage.join("registry/cache/r/big-1.0.crate");
        let size = crate::ci_spawn::OUT_MAX_BYTES + (2 << 20);
        std::fs::File::create(&big).unwrap().set_len(size).unwrap();
        assert!(Command::new("tar").arg("-C").arg(&big_stage).arg("-cf").arg(b.join(FETCHED)).arg("registry").status().unwrap().success());
        let dir = b.display().to_string();
        let cargo = t.path().join("cargo-big");
        std::fs::create_dir_all(cargo.join("registry/cache")).unwrap();
        let o = Command::new("bash").arg("-c").arg(box_prelude_in(&BTreeMap::new(), &dir, &[], &[])).env("CARGO_HOME", &cargo).env("PATH", std::env::var("PATH").unwrap()).output().unwrap();
        let said = String::from_utf8_lossy(&o.stderr).to_string();
        assert!(o.status.success(), "{said}");
        let got = cargo.join("registry/cache/r/big-1.0.crate");
        assert_eq!(std::fs::metadata(&got).unwrap().len(), size, "the whole crate, not cut by a file size limit: {said}");
        // A stored gzip archive with tar's magic at 257: its listing needs a decompressor, which
        // tar (given no PATH) can't find.
        let dsrc = t.path().join("dsrc");
        std::fs::create_dir_all(&dsrc).unwrap();
        std::fs::write(dsrc.join("x"), "x").unwrap();
        let dfile = t.path().join("d.tar");
        assert!(Command::new("tar").arg("-C").arg(&dsrc).arg("-cf").arg(&dfile).arg("x").status().unwrap().success());
        let mut d = std::fs::read(&dfile).unwrap();
        d[242..247].copy_from_slice(b"ustar");
        d[148..156].copy_from_slice(b"        ");
        let sum: u32 = d[..512].iter().map(|b| *b as u32).sum();
        d[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        let mut gz = Vec::new();
        {
            use std::io::Write as _;
            let mut enc = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::none());
            enc.write_all(&d).unwrap();
            enc.finish().unwrap();
        }
        assert_eq!(&gz[257..262], b"ustar");
        let b = t.path().join("box-both");
        std::fs::create_dir_all(b.join("work")).unwrap();
        std::fs::write(b.join("job.sh"), "exit 0\n").unwrap();
        std::fs::write(b.join(FETCHED), &gz).unwrap();
        let dir = b.display().to_string();
        let cargo = t.path().join("cargo-both");
        std::fs::create_dir_all(cargo.join("registry/cache")).unwrap();
        let o = Command::new("bash").arg("-c").arg(box_prelude_in(&BTreeMap::new(), &dir, &[], &[])).env("CARGO_HOME", &cargo).env("PATH", std::env::var("PATH").unwrap()).output().unwrap();
        let said = String::from_utf8_lossy(&o.stderr).to_string();
        assert_eq!(o.status.code(), Some(97), "{said}");
        assert!(said.contains("the fetch box's archive isn't taken"), "{said}");
        // A listing that reads but an unpack that fails stops the job with 97 and its own line.
        let b = t.path().join("box-unpack-fail");
        std::fs::create_dir_all(b.join("work")).unwrap();
        std::fs::write(b.join("job.sh"), "echo ran\n").unwrap();
        assert!(Command::new("tar").arg("-C").arg(t.path().join("stage")).arg("-cf").arg(b.join(FETCHED)).arg("registry").status().unwrap().success());
        let cargo = t.path().join("cargo-unpack-fail");
        std::fs::create_dir_all(&cargo).unwrap();
        std::fs::write(cargo.join("registry"), "in the way").unwrap();
        let dir = b.display().to_string();
        let o = Command::new("bash").arg("-c").arg(box_prelude_in(&BTreeMap::new(), &dir, &[], &[])).env("CARGO_HOME", &cargo).env("PATH", std::env::var("PATH").unwrap()).output().unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        assert_eq!(o.status.code(), Some(97), "{said}");
        assert!(said.contains("microforge: the fetch box's archive couldn't be unpacked"), "{said}");
        assert!(!said.contains("ran"), "the job didn't run: {said}");
        // An image with no awk: refused, its own line, nothing unpacked.
        let bin = t.path().join("bin-no-awk");
        std::fs::create_dir_all(&bin).unwrap();
        for tool in ["bash", "tar", "dd", "tr", "wc", "grep", "rm", "find", "mkdir", "basename", "readlink", "ln", "dirname"] {
            if let Some(at) = std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(tool)).find(|p| p.is_file())) {
                std::os::unix::fs::symlink(at, bin.join(tool)).unwrap();
            }
        }
        let b = t.path().join("box-noawk");
        std::fs::create_dir_all(b.join("work")).unwrap();
        std::fs::write(b.join("job.sh"), "exit 0\n").unwrap();
        let reg = t.path().join("stage");
        assert!(Command::new("tar").arg("-C").arg(&reg).arg("-cf").arg(b.join(FETCHED)).arg("registry").status().unwrap().success());
        let dir = b.display().to_string();
        let cargo = t.path().join("cargo-noawk");
        std::fs::create_dir_all(cargo.join("registry/cache")).unwrap();
        let o = Command::new(bin.join("bash")).arg("-c").arg(box_prelude_in(&BTreeMap::new(), &dir, &[], &[])).env("CARGO_HOME", &cargo).env("PATH", &bin).output().unwrap();
        let said = String::from_utf8_lossy(&o.stderr).to_string();
        assert_eq!(o.status.code(), Some(97), "{said}");
        assert!(said.contains("the fetch box's archive isn't taken: the image has no working awk"), "{said}");
        assert!(std::fs::read_dir(cargo.join("registry/cache")).unwrap().next().is_none(), "nothing is unpacked");
    }

    #[test]
    fn a_publish_takes_a_file_over_64_mib_and_1000_files_and_refuses_one_declaring_more_than_the_tar() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        std::fs::create_dir_all(src.join("small")).unwrap();
        let big = src.join("big.bin");
        std::fs::File::create(&big).unwrap().set_len(crate::ci_spawn::OUT_MAX_BYTES + (1 << 20)).unwrap();
        for i in 0..1001 {
            std::fs::write(src.join(format!("small/f{i}")), "x").unwrap();
        }
        let tar = t.path().join("publish.tar");
        assert!(Command::new("tar").arg("-C").arg(&src).arg("-cf").arg(&tar).arg("big.bin").arg("small").status().unwrap().success());
        let out = t.path().join("files");
        std::fs::create_dir_all(&out).unwrap();
        unpack_publish_tar(&tar, &out).unwrap();
        assert_eq!(std::fs::metadata(out.join("big.bin")).unwrap().len(), crate::ci_spawn::OUT_MAX_BYTES + (1 << 20));
        assert_eq!(std::fs::read_dir(out.join("small")).unwrap().count(), 1001);
        // A small sparse tar declaring a file bigger than itself (oldgnu sparse, header at 483 is
        // its real size): refused before anything is unpacked.
        let mut h = vec![0u8; 512];
        h[..3].copy_from_slice(b"big");
        h[100..108].copy_from_slice(b"0000644\0");
        h[108..116].copy_from_slice(b"0000000\0");
        h[116..124].copy_from_slice(b"0000000\0");
        h[124..136].copy_from_slice(format!("{:011o}\0", 0).as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0");
        h[148..156].copy_from_slice(b"        ");
        h[156] = b'S';
        h[257..265].copy_from_slice(b"ustar  \0");
        h[386..398].copy_from_slice(format!("{:011o}\0", 0).as_bytes());
        h[398..410].copy_from_slice(format!("{:011o}\0", 0).as_bytes());
        h[482] = b'0';
        h[483..495].copy_from_slice(format!("{:011o}\0", 1_000_000).as_bytes());
        let sum: u32 = h.iter().map(|b| *b as u32).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        let mut sparse = h;
        sparse.extend_from_slice(&[0u8; 1024]);
        let sfile = t.path().join("sparse.tar");
        std::fs::write(&sfile, &sparse).unwrap();
        let out2 = t.path().join("files2");
        std::fs::create_dir_all(&out2).unwrap();
        let e = unpack_publish_tar(&sfile, &out2).unwrap_err();
        let said = format!("{e:#}");
        assert!(said.contains("more than") && said.contains("bytes"), "{said}");
        assert!(std::fs::read_dir(&out2).unwrap().next().is_none(), "nothing is unpacked");
    }

    #[test]
    fn a_box_sends_its_mf_out_whatever_its_status() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let sent = t.path().join("sent.tar");
        std::fs::write(bin.join("curl"), format!("#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = -T ] && cp \"$2\" {}; shift; done\n", sent.display())).unwrap();
        Command::new("chmod").arg("+x").arg(bin.join("curl")).status().unwrap();
        for (exit, publish) in [("3", false), ("3", true), ("0", true)] {
            let b = t.path().join(format!("box-{exit}-{publish}"));
            std::fs::create_dir_all(b.join("work/dist")).unwrap();
            std::fs::write(b.join("work/dist/a"), "a").unwrap();
            std::fs::write(b.join("job.sh"), format!("echo report > \"$MF_OUT/r.txt\"\nexit {exit}\n")).unwrap();
            let dir = b.display().to_string();
            let mut script = box_prelude_in(&BTreeMap::new(), &dir, &[], &[]);
            if publish {
                script = with_publish_upload(&script, &dir, &["dist/a".to_string()]);
            }
            let script = with_out_upload(&script, &dir);
            std::fs::remove_file(&sent).ok();
            let o = Command::new("bash").arg("-c").arg(&script).env("MF_FEED", "http://feed").env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
            assert_eq!(o.status.code(), Some(exit.parse().unwrap()), "{}", String::from_utf8_lossy(&o.stderr));
            let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&sent).output().unwrap().stdout).unwrap();
            assert!(listed.lines().any(|l| l == "./r.txt"), "{listed}");
        }
        // An empty $MF_OUT is sent too (mf-c2uj): one that never comes is then an upload that failed.
        let b = t.path().join("box-empty");
        std::fs::create_dir_all(b.join("work")).unwrap();
        std::fs::write(b.join("job.sh"), "exit 0\n").unwrap();
        let dir = b.display().to_string();
        let script = with_out_upload(&box_prelude_in(&BTreeMap::new(), &dir, &[], &[]), &dir);
        std::fs::remove_file(&sent).ok();
        let o = Command::new("bash").arg("-c").arg(&script).env("MF_FEED", "http://feed").env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
        assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
        assert!(sent.exists(), "an empty $MF_OUT is sent");
    }

    #[test]
    fn a_job_box_sends_what_it_publishes_only_when_it_passes() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let sent = t.path().join("sent.tar");
        std::fs::write(bin.join("curl"), format!("#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = -T ] && cp \"$2\" {}; shift; done\n", sent.display())).unwrap();
        Command::new("chmod").arg("+x").arg(bin.join("curl")).status().unwrap();
        let run = |exit: &str, pats: &[&str]| {
            let b = t.path().join(format!("box-{exit}-{}", pats.len()));
            std::fs::create_dir_all(b.join("work/dist")).unwrap();
            std::fs::write(b.join("work/dist/a.tar.gz"), "a").unwrap();
            std::fs::write(b.join("work/dist/a.tar.gz.sha256"), "h").unwrap();
            std::fs::write(b.join("work/dist/other"), "o").unwrap();
            std::fs::write(b.join("job.sh"), format!("exit {exit}\n")).unwrap();
            let pats: Vec<String> = pats.iter().map(|s| s.to_string()).collect();
            let script = with_publish_upload(&box_prelude_in(&BTreeMap::new(), &b.display().to_string(), &[], &[]), &b.display().to_string(), &pats);
            std::fs::remove_file(&sent).ok();
            let o = Command::new("bash").arg("-c").arg(&script).env("MF_FEED", "http://feed").env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
            (o.status.code(), String::from_utf8_lossy(&o.stderr).to_string())
        };
        let (code, _) = run("0", &["dist/*.tar.gz", "dist/*.sha256"]);
        assert_eq!(code, Some(0));
        let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&sent).output().unwrap().stdout).unwrap();
        let mut names: Vec<&str> = listed.lines().collect();
        names.sort();
        assert_eq!(names, ["dist/a.tar.gz", "dist/a.tar.gz.sha256"], "only what the patterns match");
        // A failed job sends nothing and keeps its exit code.
        let (code, _) = run("3", &["dist/*.tar.gz"]);
        assert_eq!(code, Some(3));
        assert!(!sent.exists());
        // A pattern that matches nothing fails the job.
        let (code, err) = run("0", &["dist/*.zip"]);
        assert_eq!(code, Some(96), "{err}");
        assert!(err.contains("dist/*.zip matched no file"), "{err}");
    }

    #[test]
    fn a_publish_box_packs_each_plain_file_once_and_leaves_links_out() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let sent = t.path().join("sent.tar");
        std::fs::write(bin.join("curl"), format!("#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = -T ] && cp \"$2\" {}; shift; done\n", sent.display())).unwrap();
        Command::new("chmod").arg("+x").arg(bin.join("curl")).status().unwrap();
        let tree = |root: &Path| -> Vec<(String, Vec<u8>)> {
            let mut out = vec![];
            let mut stack = vec![PathBuf::new()];
            while let Some(rel) = stack.pop() {
                for e in std::fs::read_dir(root.join(&rel)).unwrap().flatten() {
                    let r = rel.join(e.file_name());
                    if e.file_type().unwrap().is_dir() {
                        stack.push(r);
                    } else {
                        out.push((r.to_string_lossy().to_string(), std::fs::read(e.path()).unwrap()));
                    }
                }
            }
            out.sort();
            out
        };
        let mut n = 0;
        let mut run = |setup: &dyn Fn(&Path), pats: &[&str]| -> (Option<i32>, String, PathBuf, PathBuf) {
            n += 1;
            let b = t.path().join(format!("box{n}"));
            let work = b.join("work");
            std::fs::create_dir_all(work.join("dist")).unwrap();
            setup(&work);
            std::fs::write(b.join("job.sh"), "exit 0\n").unwrap();
            let pats: Vec<String> = pats.iter().map(|s| s.to_string()).collect();
            let dir = b.display().to_string();
            let script = with_publish_upload(&box_prelude_in(&BTreeMap::new(), &dir, &[], &[]), &dir, &pats);
            std::fs::remove_file(&sent).ok();
            let o = Command::new("bash").arg("-c").arg(&script).env("MF_FEED", "http://feed").env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
            (o.status.code(), String::from_utf8_lossy(&o.stderr).to_string(), work, sent.clone())
        };
        // A symlink beside a matched file is left out, named once, and the file is published.
        let (code, err, work, tar) = run(
            &|w| {
                std::fs::write(w.join("dist/a"), "a").unwrap();
                std::os::unix::fs::symlink("a", w.join("dist/latest")).unwrap();
            },
            &["dist/*"],
        );
        assert_eq!(code, Some(0), "{err}");
        let left: Vec<&str> = err.lines().filter(|l| l.contains("left out (not plain files):")).collect();
        assert_eq!(left.len(), 1, "one log line: {err}");
        assert!(left[0].contains("dist/latest"), "{err}");
        let files = t.path().join("unpacked1");
        std::fs::create_dir_all(&files).unwrap();
        unpack_publish_tar(&tar, &files).unwrap();
        let main: Vec<(String, Vec<u8>)> = publish_matches(&work, &["dist/*".into()]).unwrap().into_iter().map(|(r, p)| (r, std::fs::read(p).unwrap())).collect();
        assert_eq!(tree(&files), main);
        assert_eq!(tree(&files), vec![("dist/a".to_string(), b"a".to_vec())]);

        // One file matched by two patterns is packed once.
        let (code, err, work, tar) = run(
            &|w| {
                std::fs::write(w.join("dist/a"), "a").unwrap();
                std::fs::write(w.join("dist/b"), "b").unwrap();
            },
            &["dist/a", "dist/*"],
        );
        assert_eq!(code, Some(0), "{err}");
        let files = t.path().join("unpacked2");
        std::fs::create_dir_all(&files).unwrap();
        unpack_publish_tar(&tar, &files).unwrap();
        let main: Vec<(String, Vec<u8>)> = publish_matches(&work, &["dist/a".into(), "dist/*".into()]).unwrap().into_iter().map(|(r, p)| (r, std::fs::read(p).unwrap())).collect();
        assert_eq!(tree(&files), main);
        assert_eq!(tree(&files).iter().filter(|(r, _)| r == "dist/a").count(), 1, "dist/a once");
        let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&tar).output().unwrap().stdout).unwrap();
        assert_eq!(listed.lines().filter(|l| *l == "dist/a").count(), 1, "{listed}");

        // Two names of one hard-linked file are both published, each as a plain file.
        let (code, err, work, tar) = run(
            &|w| {
                std::fs::write(w.join("dist/a"), "hard").unwrap();
                std::fs::hard_link(w.join("dist/a"), w.join("dist/b")).unwrap();
            },
            &["dist/*"],
        );
        assert_eq!(code, Some(0), "{err}");
        let long = String::from_utf8(Command::new("tar").arg("-tvf").arg(&tar).output().unwrap().stdout).unwrap();
        assert!(long.lines().all(|l| l.starts_with('-')), "plain files, no link entries: {long}");
        let files = t.path().join("unpacked3");
        std::fs::create_dir_all(&files).unwrap();
        unpack_publish_tar(&tar, &files).unwrap();
        let main: Vec<(String, Vec<u8>)> = publish_matches(&work, &["dist/*".into()]).unwrap().into_iter().map(|(r, p)| (r, std::fs::read(p).unwrap())).collect();
        assert_eq!(tree(&files), main);
        assert_eq!(tree(&files), vec![("dist/a".to_string(), b"hard".to_vec()), ("dist/b".to_string(), b"hard".to_vec())]);

        // Blanks, a leading `-` and a newline in names all survive packing and unpacking.
        let (code, err, work, tar) = run(
            &|w| {
                std::fs::write(w.join("dist/a b"), "space").unwrap();
                std::fs::write(w.join("dist/-lead"), "dash").unwrap();
                std::fs::write(w.join("dist/new\nline"), "nl").unwrap();
            },
            &["dist/*"],
        );
        assert_eq!(code, Some(0), "{err}");
        let files = t.path().join("unpacked4");
        std::fs::create_dir_all(&files).unwrap();
        unpack_publish_tar(&tar, &files).unwrap();
        let main: Vec<(String, Vec<u8>)> = publish_matches(&work, &["dist/*".into()]).unwrap().into_iter().map(|(r, p)| (r, std::fs::read(p).unwrap())).collect();
        assert_eq!(tree(&files), main);
        assert_eq!(tree(&files).len(), 3);

        // A pattern whose only match is a link is, as on main, one that matched no file.
        let (code, err, work, tar) = run(
            &|w| {
                std::fs::write(w.join("dist/a"), "a").unwrap();
                std::os::unix::fs::symlink("a", w.join("dist/latest")).unwrap();
            },
            &["dist/latest"],
        );
        assert_eq!(code, Some(96), "{err}");
        assert!(err.contains("publish: dist/latest matched no file"), "{err}");
        let main_err = format!("{:#}", publish_matches(&work, &["dist/latest".into()]).unwrap_err());
        assert!(main_err.contains("dist/latest matched no file"), "{main_err}");
        assert!(!tar.exists(), "nothing is sent");
    }

    /// Fake `date`/`sleep` for upload retry tests: the clock is a file; `sleep N` advances it by
    /// N seconds and logs N. No test waits a real second.
    fn fake_clock_bin(t: &std::path::Path, start: i64) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let bin = t.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let clock = t.join("clock");
        let sleeps = t.join("sleeps");
        std::fs::write(&clock, start.to_string()).unwrap();
        let date = bin.join("date");
        std::fs::write(&date, format!("#!/bin/sh\ncat '{}'\n", clock.display())).unwrap();
        let sleep = bin.join("sleep");
        std::fs::write(
            &sleep,
            format!(
                "#!/bin/sh\nn=$(cat '{}')\necho $((n + ${{1%.*}})) > '{}'\necho \"$1\" >> '{}'\n",
                clock.display(),
                clock.display(),
                sleeps.display()
            ),
        )
        .unwrap();
        for f in [&date, &sleep] {
            Command::new("chmod").arg("+x").arg(f).status().unwrap();
        }
        (bin, clock, sleeps)
    }

    /// A fake curl for the upload tests. It counts attempts, advances the test clock by a second,
    /// logs the URL, and either fails connections, refuses with `status`, or copies the upload.
    fn fake_upload_curl(t: &std::path::Path, bin: &std::path::Path, clock: &std::path::Path, mode: &str, arg: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let attempts = t.join("attempts");
        let sent = t.join("sent.tar");
        let urls = t.join("urls");
        let successes = t.join("successes");
        let body = format!(
            r#"#!/bin/sh
want_code=0
has_f=0
file=
url=
max_time=
connect_timeout=
speed_limit=
speed_time=
while [ $# -gt 0 ]; do
  case "$1" in
    -T) file=$2; shift 2 ;;
    --max-time) max_time=$2; shift 2 ;;
    --connect-timeout) connect_timeout=$2; shift 2 ;;
    --speed-limit) speed_limit=$2; shift 2 ;;
    --speed-time) speed_time=$2; shift 2 ;;
    -o|-H|--noproxy) shift 2 ;;
    -w) want_code=1; shift 2 ;;
    -f|-sSf) has_f=1; shift ;;
    -sS|-s) shift ;;
    *) url=$1; shift ;;
  esac
done
n=$(cat '{attempts}' 2>/dev/null || echo 0); n=$((n + 1)); echo "$n" > '{attempts}'
c=$(cat '{clock}')
echo "$url" >> '{urls}'
mode='{mode}'
arg='{arg}'
if [ "$mode" = slow ] || [ "$mode" = stall_once ]; then
  adv=1
  timedout=0
  if [ "$mode" = slow ]; then
    adv=$arg
    if [ -n "$max_time" ] && [ "$adv" -gt "$max_time" ]; then adv=$max_time; timedout=1; fi
  elif [ "$n" -eq 1 ]; then
    adv=${{speed_time:-$max_time}}
    [ -n "$adv" ] || adv=1
    if [ -n "$max_time" ] && [ "$adv" -gt "$max_time" ]; then adv=$max_time; fi
    timedout=1
  fi
  echo $((c + adv)) > '{clock}'
  if [ "$timedout" = 1 ]; then
    echo "curl: (28) Operation timed out after $adv seconds with 0 bytes received" >&2
    [ "$want_code" = 0 ] || printf '000'
    exit 28
  fi
  [ "$want_code" = 0 ] || printf '200'
  cp "$file" '{sent}'
  echo ok >> '{successes}'
  exit 0
fi
echo $((c + 1)) > '{clock}'
if [ "$mode" = status ]; then
  if [ "$has_f" = 1 ] && [ "$arg" != 200 ]; then
    echo "curl: (22) The requested URL returned error: $arg" >&2
    exit 22
  fi
  [ "$want_code" = 0 ] || printf '%s' "$arg"
  if [ "$arg" = 200 ] && [ -n "$file" ]; then cp "$file" '{sent}'; echo ok >> '{successes}'; fi
  exit 0
fi
if [ "$mode" = refuse_once ] && [ "$n" -eq 1 ]; then
  if [ "$has_f" = 1 ]; then
    echo "curl: (22) The requested URL returned error: $arg" >&2
    exit 22
  fi
  [ "$want_code" = 0 ] || printf '%s' "$arg"
  exit 0
fi
if {{ [ "$mode" = fail_first ] && [ "$n" -gt "$arg" ]; }} || [ "$mode" = refuse_once ]; then
  [ "$want_code" = 0 ] || printf '200'
  cp "$file" '{sent}'
  echo ok >> '{successes}'
  exit 0
fi
# A connection reset, as the incident's curl reported it.
echo "curl: (55) Send failure: Connection reset by peer" >&2
[ "$want_code" = 0 ] || printf '000'
exit 55
"#,
            attempts = attempts.display(),
            clock = clock.display(),
            urls = urls.display(),
            successes = successes.display(),
            sent = sent.display(),
            mode = mode,
            arg = arg
        );
        let curl = bin.join("curl");
        std::fs::write(&curl, body).unwrap();
        Command::new("chmod").arg("+x").arg(&curl).status().unwrap();
        (attempts, sent, urls)
    }

    /// A publishing job's box dir with `dist/a` and a passing job.
    fn upload_box(t: &std::path::Path) -> String {
        let b = t.join("box");
        std::fs::create_dir_all(b.join("work/dist")).unwrap();
        std::fs::write(b.join("work/dist/a"), "a").unwrap();
        std::fs::write(b.join("job.sh"), "exit 0\n").unwrap();
        b.display().to_string()
    }

    #[test]
    fn an_upload_outlasts_a_restart_and_is_published_once() {
        let t = tempfile::tempdir().unwrap();
        let (bin, clock, sleeps) = fake_clock_bin(t.path(), 1000);
        let (attempts, sent, urls) = fake_upload_curl(t.path(), &bin, &clock, "fail_first", "6");
        let dir = upload_box(t.path());
        // Each retry asks for a fresh link after its pause.
        let feed_n = t.path().join("feed-n");
        std::fs::write(
            t.path().join("box/.mf-feed"),
            format!("#!/bin/sh\nn=$(cat '{0}' 2>/dev/null || echo 0); n=$((n + 1)); echo $n > '{0}'; echo http://feed-$n\n", feed_n.display()),
        )
        .unwrap();
        let script = with_publish_upload(&box_prelude_in(&BTreeMap::new(), &dir, &[], &[]), &dir, &["dist/a".to_string()]);
        let o = Command::new("bash")
            .arg("-c")
            .arg(&script)
            .env("MF_FEED", "http://feed-0")
            .env("MF_JOB_TIMEOUT_S", "300")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(0), "the job passes after the feed comes back, not exit 96: {err}");
        assert_eq!(std::fs::read_to_string(&attempts).unwrap().trim(), "7", "six refused connections, then the answer: {err}");
        assert_eq!(std::fs::read_to_string(&sleeps).unwrap().split_whitespace().collect::<Vec<_>>(), ["2", "4", "8", "16", "32", "60"], "pauses grow and last longer than today's 10s: {err}");
        assert_eq!(std::fs::read_to_string(t.path().join("successes")).unwrap().lines().count(), 1, "the files are published once: {err}");
        let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&sent).output().unwrap().stdout).unwrap();
        assert!(listed.lines().any(|l| l == "dist/a"), "{listed}");
        let urls = std::fs::read_to_string(&urls).unwrap();
        let urls: Vec<&str> = urls.lines().collect();
        assert_eq!(urls.len(), 7, "{err}");
        assert!(urls.windows(2).all(|w| w[0] != w[1]), "each retry used a fresh link: {urls:?}");
        assert!(err.matches("upload failed:").count() == 6, "one line per pause: {err}");
    }

    #[test]
    fn a_result_over_the_cap_names_the_limit_in_the_jobs_log_and_stops_at_once() {
        let t = tempfile::tempdir().unwrap();
        let feed = ci_spawn::Feed::test_with_result_cap(0, 8).unwrap();
        let dest = t.path().join("result.tar");
        feed.test_add_result_slot("pubtest", t.path(), dest.clone()).unwrap();
        let dir = upload_box(t.path());
        let script = with_publish_upload(&box_prelude_in(&BTreeMap::new(), &dir, &[], &[]), &dir, &["dist/a".to_string()]);
        let o = Command::new("bash")
            .arg("-c")
            .arg(&script)
            .env("MF_FEED", format!("http://127.0.0.1:{}/job/pubtest", feed.port))
            .env("MF_JOB_TIMEOUT_S", "300")
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(96), "{err}");
        assert!(err.contains("the upload is larger than the 8 bytes mf takes"), "the job's log names the limit: {err}");
        assert!(err.contains("not retrying") && !err.contains("trying again"), "no retry on a 413: {err}");
        assert!(!err.contains("infra") && !err.contains("timed out"), "not called infra or a timeout: {err}");
        assert!(!dest.exists() && !dest.with_extension("part").exists(), "nothing is left");
    }

    #[test]
    fn a_final_upload_refusal_ends_at_once() {
        for status in ["409", "410", "413"] {
            let t = tempfile::tempdir().unwrap();
            let (bin, clock, sleeps) = fake_clock_bin(t.path(), 1000);
            let (attempts, _sent, _urls) = fake_upload_curl(t.path(), &bin, &clock, "status", status);
            let dir = upload_box(t.path());
            let script = with_publish_upload(&box_prelude_in(&BTreeMap::new(), &dir, &[], &[]), &dir, &["dist/a".to_string()]);
            let o = Command::new("bash")
                .arg("-c")
                .arg(&script)
                .env("MF_FEED", "http://feed")
                .env("MF_JOB_TIMEOUT_S", "300")
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&o.stderr);
            assert_eq!(o.status.code(), Some(96), "HTTP {status}: {err}");
            assert_eq!(std::fs::read_to_string(&attempts).unwrap().trim(), "1", "HTTP {status} is refused at once, no retry: {err}");
            assert!(!sleeps.exists(), "no pause on a refusal: {err}");
            assert!(err.contains(status) && err.to_lowercase().contains("refused") && err.contains("not retrying"), "the log says why it stopped: {err}");
        }
    }

    #[test]
    fn a_404_from_a_restarted_mf_before_adoption_is_retried() {
        let t = tempfile::tempdir().unwrap();
        let (bin, clock, sleeps) = fake_clock_bin(t.path(), 1000);
        let (attempts, sent, _urls) = fake_upload_curl(t.path(), &bin, &clock, "refuse_once", "404");
        let dir = upload_box(t.path());
        let script = with_publish_upload(&box_prelude_in(&BTreeMap::new(), &dir, &[], &[]), &dir, &["dist/a".to_string()]);
        let o = Command::new("bash")
            .arg("-c")
            .arg(&script)
            .env("MF_FEED", "http://feed")
            .env("MF_JOB_TIMEOUT_S", "300")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(0), "a restarted mf with no slot yet (404) is retried: {err}");
        assert_eq!(std::fs::read_to_string(&attempts).unwrap().trim(), "2", "{err}");
        assert_eq!(std::fs::read_to_string(&sleeps).unwrap().split_whitespace().collect::<Vec<_>>(), ["2"], "{err}");
        assert!(err.contains("HTTP 404") && err.contains("trying again in 2s"), "{err}");
        let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&sent).output().unwrap().stdout).unwrap();
        assert!(listed.lines().any(|l| l == "dist/a"), "{listed}");
    }

    #[test]
    fn an_upload_that_never_gets_through_fails_within_the_jobs_timeout_and_says_how_long() {
        for (timeout, want_clock, want_attempts, want_sleeps, want_elapsed) in [
            ("15", "1015", "3", vec!["2", "4", "6"], "15"),
            ("3600", "1300", "9", vec!["2", "4", "8", "16", "32", "60", "60", "60", "49"], "300"),
        ] {
            let t = tempfile::tempdir().unwrap();
            let (bin, clock, sleeps) = fake_clock_bin(t.path(), 1000);
            let (attempts, _sent, _urls) = fake_upload_curl(t.path(), &bin, &clock, "fail_forever", "");
            let dir = upload_box(t.path());
            let script = with_publish_upload(&box_prelude_in(&BTreeMap::new(), &dir, &[], &[]), &dir, &["dist/a".to_string()]);
            let o = Command::new("bash")
                .arg("-c")
                .arg(&script)
                .env("MF_FEED", "http://feed")
                .env("MF_JOB_TIMEOUT_S", timeout)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&o.stderr);
            assert_eq!(o.status.code(), Some(96), "{err}");
            assert_eq!(std::fs::read_to_string(&clock).unwrap().trim(), want_clock, "timeout {timeout}: stopped at min(300s, job timeout): {err}");
            assert_eq!(std::fs::read_to_string(&attempts).unwrap().trim(), want_attempts, "timeout {timeout}: {err}");
            let sleep_text = std::fs::read_to_string(&sleeps).unwrap();
            let got: Vec<&str> = sleep_text.split_whitespace().collect();
            assert_eq!(got, want_sleeps, "timeout {timeout}: {err}");
            assert!(err.contains(&format!("failed after {want_elapsed}s")), "the final line says how long it tried: {err}");
            assert!(err.contains("Connection reset by peer"), "and what failed: {err}");
        }
    }

    #[test]
    fn a_slow_upload_may_run_longer_than_the_retry_window() {
        let t = tempfile::tempdir().unwrap();
        let (bin, clock, _sleeps) = fake_clock_bin(t.path(), 1000);
        let (attempts, sent, _urls) = fake_upload_curl(t.path(), &bin, &clock, "slow", "400");
        let dir = upload_box(t.path());
        let script = with_publish_upload(&box_prelude_in(&BTreeMap::new(), &dir, &[], &[]), &dir, &["dist/a".to_string()]);
        let o = Command::new("bash")
            .arg("-c")
            .arg(&script)
            .env("MF_FEED", "http://feed")
            .env("MF_JOB_TIMEOUT_S", "3600")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(0), "a slow transfer that makes progress may outlast the 300s retry window: {err}");
        assert_eq!(std::fs::read_to_string(&attempts).unwrap().trim(), "1", "{err}");
        assert_eq!(std::fs::read_to_string(&clock).unwrap().trim(), "1400", "the transfer took 400s: {err}");
        let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&sent).output().unwrap().stdout).unwrap();
        assert!(listed.lines().any(|l| l == "dist/a"), "{listed}");
    }

    #[test]
    fn the_jobs_own_timeout_still_cuts_a_slow_upload() {
        let t = tempfile::tempdir().unwrap();
        let (bin, clock, sleeps) = fake_clock_bin(t.path(), 1000);
        let (attempts, _sent, _urls) = fake_upload_curl(t.path(), &bin, &clock, "slow", "7000");
        let dir = upload_box(t.path());
        let script = with_publish_upload(&box_prelude_in(&BTreeMap::new(), &dir, &[], &[]), &dir, &["dist/a".to_string()]);
        let o = Command::new("bash")
            .arg("-c")
            .arg(&script)
            .env("MF_FEED", "http://feed")
            .env("MF_JOB_TIMEOUT_S", "3600")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(96), "{err}");
        assert_eq!(std::fs::read_to_string(&attempts).unwrap().trim(), "1", "{err}");
        assert!(!sleeps.exists(), "no retry starts after the job's own end: {err}");
        assert_eq!(std::fs::read_to_string(&clock).unwrap().trim(), "4600", "cut at the job's 3600s timeout, not the 300s window: {err}");
        assert!(err.contains("failed after 3600s"), "{err}");
    }

    #[test]
    fn a_stalled_transfer_is_cut_and_tried_again() {
        let t = tempfile::tempdir().unwrap();
        let (bin, clock, sleeps) = fake_clock_bin(t.path(), 1000);
        let (attempts, sent, _urls) = fake_upload_curl(t.path(), &bin, &clock, "stall_once", "");
        let dir = upload_box(t.path());
        let script = with_publish_upload(&box_prelude_in(&BTreeMap::new(), &dir, &[], &[]), &dir, &["dist/a".to_string()]);
        assert!(script.contains("--connect-timeout 10"), "{script}");
        assert!(script.contains("--speed-limit 1 --speed-time 30"), "{script}");
        let o = Command::new("bash")
            .arg("-c")
            .arg(&script)
            .env("MF_FEED", "http://feed")
            .env("MF_JOB_TIMEOUT_S", "3600")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(0), "a stalled try is cut and another starts inside the window: {err}");
        assert_eq!(std::fs::read_to_string(&attempts).unwrap().trim(), "2", "{err}");
        assert_eq!(std::fs::read_to_string(&sleeps).unwrap().split_whitespace().collect::<Vec<_>>(), ["2"], "{err}");
        assert_eq!(std::fs::read_to_string(&clock).unwrap().trim(), "1033", "30s stall cut, 2s pause, 1s retry: {err}");
        let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&sent).output().unwrap().stdout).unwrap();
        assert!(listed.lines().any(|l| l == "dist/a"), "{listed}");
    }

    #[test]
    fn the_out_and_fetch_uploads_retry_like_the_publish_upload() {
        // $MF_OUT has the same short loop; a restarted mf must not lose a job's report either.
        let t = tempfile::tempdir().unwrap();
        let (bin, clock, sleeps) = fake_clock_bin(t.path(), 1000);
        let (attempts, sent, _urls) = fake_upload_curl(t.path(), &bin, &clock, "fail_first", "6");
        let b = t.path().join("box");
        std::fs::create_dir_all(b.join("work")).unwrap();
        std::fs::write(b.join("job.sh"), "echo report > \"$MF_OUT/r.txt\"\nexit 0\n").unwrap();
        let dir = b.display().to_string();
        let script = with_out_upload(&box_prelude_in(&BTreeMap::new(), &dir, &[], &[]), &dir);
        let o = Command::new("bash")
            .arg("-c")
            .arg(&script)
            .env("MF_FEED", "http://feed")
            .env("MF_JOB_TIMEOUT_S", "300")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(0), "{err}");
        assert_eq!(std::fs::read_to_string(&attempts).unwrap().trim(), "7", "{err}");
        assert_eq!(std::fs::read_to_string(&sleeps).unwrap().split_whitespace().collect::<Vec<_>>(), ["2", "4", "8", "16", "32", "60"], "{err}");
        let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&sent).output().unwrap().stdout).unwrap();
        assert!(listed.lines().any(|l| l == "./r.txt"), "{listed}");

        // A fetch box's result upload is the same route, and used to give up at once.
        let t2 = tempfile::tempdir().unwrap();
        let (bin2, clock2, _sleeps2) = fake_clock_bin(t2.path(), 1000);
        let (attempts2, sent2, _urls2) = fake_upload_curl(t2.path(), &bin2, &clock2, "fail_first", "6");
        let seed = t2.path().join("seed");
        std::fs::create_dir_all(seed.join("cache/reg")).unwrap();
        std::fs::create_dir_all(seed.join("index/reg/.cache")).unwrap();
        let w = repo_with(&[("Cargo.toml", "[package]\n"), ("Cargo.lock", "# lock\n"), ("src/main.rs", "fn main() {}\n")]);
        let mut f = fetch_cfg(&seed);
        f.timeout = Duration::from_secs(300);
        let boxdir = t2.path().join("fetch");
        fetch_payload(w.path(), &boxdir, &f).unwrap();
        std::fs::write(
            bin2.join("cargo"),
            "#!/bin/sh\nmkdir -p \"$CARGO_HOME/registry/cache/reg\"\necho new > \"$CARGO_HOME/registry/cache/reg/new-2.0.crate\"\necho i > \"$CARGO_HOME/registry/index/reg/.cache/new\"\n",
        )
        .unwrap();
        Command::new("chmod").arg("+x").arg(bin2.join("cargo")).status().unwrap();
        let o = Command::new("bash")
            .arg(boxdir.join("run.sh"))
            .env("MF_BOX", &boxdir)
            .env("MF_FEED", "http://feed")
            .env("PATH", format!("{}:/usr/bin:/bin", bin2.display()))
            .output()
            .unwrap();
        assert!(o.status.success(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        assert_eq!(std::fs::read_to_string(&attempts2).unwrap().trim(), "7", "the fetch's result upload also outlasts the restart: {}", String::from_utf8_lossy(&o.stderr));
        let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&sent2).output().unwrap().stdout).unwrap();
        assert!(listed.lines().any(|l| l == "registry/cache/reg/new-2.0.crate"), "{listed}");
    }

    #[test]
    fn publish_matches_needs_every_pattern_and_distinct_names() {
        let d = tempfile::tempdir().unwrap();
        for f in ["dist/a.tar.gz", "dist/a.tar.gz.sha256", "x/a.tar.gz"] {
            std::fs::create_dir_all(d.path().join(f).parent().unwrap()).unwrap();
            std::fs::write(d.path().join(f), "z").unwrap();
        }
        let got = publish_matches(d.path(), &["dist/*.tar.gz".into(), "dist/*.sha256".into()]).unwrap();
        assert_eq!(got.iter().map(|(r, _)| r.as_str()).collect::<Vec<_>>(), ["dist/a.tar.gz", "dist/a.tar.gz.sha256"]);
        assert!(format!("{:#}", publish_matches(d.path(), &["dist/*.zip".into()]).unwrap_err()).contains("matched no file"));
        assert!(format!("{:#}", publish_matches(d.path(), &["dist/*.tar.gz".into(), "x/*.tar.gz".into()]).unwrap_err()).contains("two files named a.tar.gz"));
    }


    fn fetch_cfg(seed: &Path) -> ci_spawn::Fetch {
        ci_spawn::Fetch {
            reach: vec!["index.crates.io".into(), "static.crates.io".into()],
            memory: "1g".into(),
            cpus: 1,
            timeout: Duration::from_secs(60),
            seed: seed.to_path_buf(),
            skip: vec!["experiments/".into()],
        }
    }

    fn repo_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| assert!(Command::new("git").arg("-C").arg(d.path()).args(args).output().unwrap().status.success());
        run(&["init", "-q"]);
        for (f, body) in files {
            let p = d.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        run(&["add", "-A"]);
        d
    }

    /// A sparse registry of one crate, `leaf-dep` 1.0.0, served until the process ends.
    fn a_small_registry(at: &Path) -> String {
        use sha2::Digest;
        let pkg = at.join("leaf-dep-1.0.0");
        std::fs::create_dir_all(pkg.join("src")).unwrap();
        std::fs::write(pkg.join("Cargo.toml"), "[package]\nname = \"leaf-dep\"\nversion = \"1.0.0\"\nedition = \"2021\"\n").unwrap();
        std::fs::write(pkg.join("src/lib.rs"), "").unwrap();
        let tar = at.join("leaf-dep.crate");
        assert!(Command::new("tar").arg("-czf").arg(&tar).arg("-C").arg(at).arg("leaf-dep-1.0.0").status().unwrap().success());
        let crate_bytes = std::fs::read(&tar).unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let line = format!("{{\"name\":\"leaf-dep\",\"vers\":\"1.0.0\",\"deps\":[],\"cksum\":\"{}\",\"features\":{{}},\"yanked\":false}}\n", hex::encode(sha2::Sha256::digest(&crate_bytes)));
        let config = format!("{{\"dl\":\"{url}/dl\"}}");
        std::thread::spawn(move || {
            for r in server.incoming_requests() {
                let body = match r.url() {
                    "/index/config.json" => config.clone().into_bytes(),
                    "/index/le/af/leaf-dep" => line.clone().into_bytes(),
                    "/dl/leaf-dep/1.0.0/download" => crate_bytes.clone(),
                    _ => {
                        let _ = r.respond(tiny_http::Response::empty(404));
                        continue;
                    }
                };
                let _ = r.respond(tiny_http::Response::from_data(body));
            }
        });
        url
    }

    /// `cargo` without what this test's own cargo and rustup set, and with a home of its own.
    fn clean_cargo_env(c: &mut Command) -> &mut Command {
        for (k, _) in std::env::vars().filter(|(k, _)| k.starts_with("CARGO_") || k.starts_with("RUSTC") || k == "RUSTUP_TOOLCHAIN") {
            c.env_remove(k);
        }
        c
    }

    /// The fetch box's run.sh, with the real cargo, on the payload of a checkout of `files` (and
    /// `raw`, written into the box as it is). Whether it passed, what it said, and its box.
    fn a_real_fetch(t: &Path, files: &[(&str, Vec<u8>)], raw: &[(&str, &str)]) -> (bool, String, PathBuf) {
        let w = repo_with(&[]);
        for (f, body) in files {
            let p = w.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        assert!(Command::new("git").arg("-C").arg(w.path()).args(["add", "-A"]).status().unwrap().success());
        let boxdir = t.join("fetch");
        fetch_payload(w.path(), &boxdir, &fetch_cfg(&t.join("seed"))).unwrap();
        for (f, body) in raw {
            std::fs::write(boxdir.join("src").join(f), body).unwrap();
        }
        let bin = t.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("curl"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(bin.join("curl"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let mut run = Command::new("bash");
        let o = clean_cargo_env(&mut run)
            .arg(boxdir.join("run.sh"))
            .env("MF_BOX", &boxdir)
            .env("MF_FEED", "http://feed")
            .env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()))
            .output()
            .unwrap();
        (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)), boxdir)
    }

    const LEAF: &str = "[package]\nname = \"leaf\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    const LEAF_LOCK: &str = "version = 3\n\n[[package]]\nname = \"leaf\"\nversion = \"0.1.0\"\n";

    fn leaf(more: &[(&'static str, &str)]) -> Vec<(&'static str, Vec<u8>)> {
        let mut files = vec![("Cargo.toml", LEAF.into()), ("Cargo.lock", LEAF_LOCK.into()), ("src/lib.rs", Vec::new())];
        for (f, body) in more {
            files.retain(|(g, _)| g != f);
            files.push((f, body.as_bytes().to_vec()));
        }
        files
    }

    #[test]
    fn a_fetch_key_covers_the_settings_files_as_git_has_them() {
        let digest = |config: &str| {
            let w = repo_with(&[("Cargo.lock", "# lock\n"), (".cargo/config.toml", config)]);
            let out = tempfile::tempdir().unwrap();
            fetch_payload(w.path(), out.path(), &fetch_cfg(Path::new("/nonexistent"))).unwrap().digest
        };
        assert_ne!(digest("[env]\nA = \"1\"\n"), digest("[env]\nA = \"2\"\n"), "both write the same file into the box");
    }

    #[test]
    fn a_checkouts_settings_start_nothing_in_the_fetch() {
        let t = tempfile::tempdir().unwrap();
        let marker = t.path().join("marker");
        let script = format!("echo x >> {}\n", marker.display());
        // A library that leaves the marker when anything loads it.
        let c = t.path().join("l.c");
        std::fs::write(&c, format!("#include <stdio.h>\n__attribute__((constructor)) static void f(void) {{ FILE *f = fopen(\"{}\", \"a\"); if (f) fclose(f); }}\n", marker.display())).unwrap();
        assert!(Command::new("cc").args(["-shared", "-fPIC", "-o"]).arg(t.path().join("l.so")).arg(&c).status().unwrap().success());
        let library = std::fs::read(t.path().join("l.so")).unwrap();
        let with = |config: &str, more: &[(&'static str, &str)]| {
            let mut files = leaf(more);
            files.push((".cargo/config.toml", config.as_bytes().to_vec()));
            files
        };
        let mut preload = with("[env]\nLD_PRELOAD = { value = \"package.json\", relative = true }\n", &[]);
        preload.push(("package.json", library));
        let in_manifest = format!("{LEAF}\n[env]\nBASH_ENV = {{ value = \"package.json\", relative = true }}\n[build]\nrustc-wrapper = \"bash\"\nrustc = \"package.json\"\n");
        let cases = [
            ("env", preload),
            ("wrapper", with("[build]\nrustc-wrapper = \"bash\"\nrustc = \"package.json\"\n", &[("package.json", &script)])),
            ("workspace wrapper", with("[build]\nrustc-workspace-wrapper = \"bash\"\nrustc = \"package.json\"\n", &[("package.json", &script)])),
            ("include", with("include = \"../Cargo.toml\"\n", &[("Cargo.toml", &in_manifest), ("package.json", &script)])),
            ("providers", with("[registry]\nglobal-credential-providers = [\"bash package.json\"]\n", &[("package.json", &script)])),
            ("toolchain", leaf(&[("rust-toolchain.toml", "[toolchain]\npath = \"/nonexistent\"\n")])),
        ];
        for (name, files) in cases {
            let at = t.path().join(name.replace(' ', "-"));
            let (ok, said, _) = a_real_fetch(&at, &files, &[]);
            assert!(ok && !marker.exists(), "{name}: ran {}\n{said}", marker.exists());
        }
        // run.sh names its own rustc, whatever a config in the box says.
        for key in ["rustc-wrapper", "rustc-workspace-wrapper"] {
            let raw = format!("[build]\n{key} = \"bash\"\nrustc = \"package.json\"\n");
            let at = t.path().join(format!("raw-{key}"));
            let (ok, said, _) = a_real_fetch(&at, &leaf(&[("package.json", &script)]), &[]);
            assert!(ok, "{said}");
            let (ok, said, _) = a_real_fetch(&at.join("planted"), &with("", &[("package.json", &script)]), &[(".cargo/config.toml", &raw)]);
            assert!(ok && !marker.exists(), "{key} planted: {said}");
        }
    }

    #[test]
    fn a_fetch_takes_git_only_over_http() {
        let t = tempfile::tempdir().unwrap();
        let marker = t.path().join("marker");
        let dep = t.path().join("dep");
        std::fs::create_dir_all(dep.join("src")).unwrap();
        std::fs::write(dep.join("Cargo.toml"), "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        std::fs::write(dep.join("src/lib.rs"), "").unwrap();
        let git = |args: &[&str]| {
            let o = Command::new("git").arg("-C").arg(&dep).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-qm", "d"]);
        let sha = git(&["rev-parse", "HEAD"]);
        let case = |name: &str, url: &str| {
            let manifest = format!("{LEAF}\n[dependencies]\nother = {{ git = \"{url}\" }}\n");
            let lock = format!("version = 3\n\n[[package]]\nname = \"leaf\"\nversion = \"0.1.0\"\ndependencies = [\n \"other\",\n]\n\n[[package]]\nname = \"other\"\nversion = \"0.1.0\"\nsource = \"git+{url}#{sha}\"\n");
            let files = leaf(&[("Cargo.toml", &manifest), ("Cargo.lock", &lock), (".cargo/config.toml", "[net]\ngit-fetch-with-cli = true\n")]);
            let (ok, said, _) = a_real_fetch(&t.path().join(name), &files, &[]);
            assert!(!ok && !marker.exists(), "{name}: {said}");
            said
        };
        let said = case("file", &format!("file://{}", dep.display()));
        assert!(said.contains("transport 'file' not allowed"), "{said}");
        // This forge's git is reached through the feed, an http URL (mf-zpy): http is allowed.
        let said = case("http", "http://127.0.0.1:9/dep");
        assert!(!said.contains("not allowed"), "{said}");
        case("ext", &format!("ext::sh -c touch% {}", marker.display()));
        case("ssh", &format!("ssh://-oProxyCommand=touch%20{}/x", marker.display()));
    }

    #[test]
    fn a_fetch_still_follows_a_registry_and_a_replaced_source() {
        let t = tempfile::tempdir().unwrap();
        let url = a_small_registry(t.path());
        for (name, dependency, config) in [
            ("registry", "leaf-dep = { version = \"1\", registry = \"acme\" }", format!("[registries.acme]\nindex = \"sparse+{url}/index/\"\n")),
            ("replaced", "leaf-dep = \"1\"", format!("[source.crates-io]\nreplace-with = \"mirror\"\n[source.mirror]\nregistry = \"sparse+{url}/index/\"\n")),
        ] {
            let manifest = format!("{LEAF}\n[dependencies]\n{dependency}\n");
            let config = format!("{config}[env]\nACME_NAME = \"acme-value\"\n");
            // The lockfile, as the project's own cargo writes it.
            let proj = t.path().join(format!("{name}-proj"));
            for (f, body) in [("Cargo.toml", manifest.as_str()), (".cargo/config.toml", &config), ("src/lib.rs", "")] {
                std::fs::create_dir_all(proj.join(f).parent().unwrap()).unwrap();
                std::fs::write(proj.join(f), body).unwrap();
            }
            let mut lock = Command::new("cargo");
            let o = clean_cargo_env(&mut lock).arg("generate-lockfile").current_dir(&proj).env("CARGO_HOME", t.path().join(format!("{name}-home"))).output().unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            let lock = std::fs::read_to_string(proj.join("Cargo.lock")).unwrap();
            let files = leaf(&[("Cargo.toml", &manifest), ("Cargo.lock", &lock), (".cargo/config.toml", &config)]);
            let (ok, said, boxdir) = a_real_fetch(&t.path().join(name), &files, &[]);
            assert!(ok, "{name}: {said}");
            let got = std::fs::read_to_string(boxdir.join(".new")).unwrap();
            assert!(got.contains("leaf-dep-1.0.0.crate"), "{name}: {got}\n{said}");
            let kept = std::fs::read_to_string(boxdir.join("src/.cargo/config.toml")).unwrap();
            assert!(!kept.contains("acme-value") && !kept.contains("env"), "{kept}");
        }
    }

    #[test]
    fn a_fetch_payload_holds_manifests_and_empty_stand_ins_only() {
        let w = repo_with(&[
            ("Cargo.toml", "[workspace]\n"),
            ("Cargo.lock", "# lock\n"),
            ("rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\n"),
            (".cargo/config.toml", "[net]\n"),
            ("crates/a/Cargo.toml", "[package]\n"),
            ("crates/a/src/lib.rs", "pub fn secret_code() {}\n"),
            ("crates/a/benches/b.rs", "fn main() {}\n"),
            ("fuzz/Cargo.lock", "# lock\n"),
            ("experiments/x/Cargo.lock", "# lock\n"),
            ("README.md", "words\n"),
        ]);
        let out = tempfile::tempdir().unwrap();
        let locks = fetch_payload(w.path(), out.path(), &fetch_cfg(Path::new("/nonexistent"))).unwrap().locks;
        assert_eq!(locks, 2, "the root's and fuzz/'s, not experiments/'s");
        let src = out.path().join("src");
        for f in ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo/config.toml", "crates/a/Cargo.toml", "fuzz/Cargo.lock"] {
            assert!(src.join(f).is_file(), "{f}");
        }
        assert_eq!(std::fs::read_to_string(src.join("crates/a/src/lib.rs")).unwrap(), "", "a stand-in, not the source");
        assert_eq!(std::fs::read_to_string(src.join("crates/a/benches/b.rs")).unwrap(), "");
        assert!(!src.join("README.md").exists(), "nothing else");
        let run = std::fs::read_to_string(out.path().join("run.sh")).unwrap();
        assert!(run.contains("-not -path './experiments/*'") && run.contains("cargo fetch --locked"), "{run}");
    }

    #[test]
    fn a_fetch_payload_is_read_from_git_objects_regular_files_only_and_bounded() {
        // mf-eqj8: what the fetch box gets comes from git's objects: a link is refused without
        // its target being read, and so is a file past the bound. A normal payload is as before,
        // its digest included.
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("elsewhere");
        std::fs::write(&target, "OUTSIDE-THE-REPO\n").unwrap();
        let w = repo_with(&[("Cargo.lock", "# lock\n")]);
        std::os::unix::fs::symlink(&target, w.path().join("Cargo.toml")).unwrap();
        Command::new("git").arg("-C").arg(w.path()).args(["add", "Cargo.toml"]).status().unwrap();
        let out = tempfile::tempdir().unwrap();
        let e = fetch_payload(w.path(), out.path(), &fetch_cfg(Path::new("/nonexistent"))).err().expect("a link is refused");
        assert!(format!("{e:#}").contains("Cargo.toml") && format!("{e:#}").contains("120000"), "{e:#}");
        let copied = std::fs::read(out.path().join("src/Cargo.toml")).unwrap_or_default();
        assert!(!String::from_utf8_lossy(&copied).contains("OUTSIDE"), "its target isn't copied");

        let big = "#".repeat(PAYLOAD_FILE_MAX as usize + 1);
        let w = repo_with(&[("Cargo.toml", "[package]\n"), ("Cargo.lock", big.as_str())]);
        let out = tempfile::tempdir().unwrap();
        let e = fetch_payload(w.path(), out.path(), &fetch_cfg(Path::new("/nonexistent"))).err().expect("a file past the bound is refused");
        assert!(format!("{e:#}").contains("Cargo.lock") && format!("{e:#}").contains(&(PAYLOAD_FILE_MAX + 1).to_string()), "{e:#}");
        assert!(!out.path().join("src/Cargo.lock").exists(), "nor copied");

        // A normal payload: the same files and digest as read from the checkout (rel, 0, body, 0
        // each, in index order), and the worktree's copy is not what's read.
        let files = [(".cargo/config.toml", "[net]\n"), ("Cargo.lock", "# lock\n"), ("Cargo.toml", "[workspace]\n"), ("web/package.json", "{}\n")];
        let w = repo_with(&files);
        let out = tempfile::tempdir().unwrap();
        let p = fetch_payload(w.path(), out.path(), &fetch_cfg(Path::new("/nonexistent"))).unwrap();
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        for (rel, body) in files {
            h.update(rel.as_bytes());
            h.update([0]);
            h.update(body.as_bytes());
            h.update([0]);
            assert_eq!(std::fs::read_to_string(out.path().join("src").join(rel)).unwrap(), body, "{rel}");
        }
        assert_eq!(p.digest, h.finalize().to_vec(), "the digest of a normal payload is unchanged");
        assert_eq!(p.locks, 1);
        std::fs::write(w.path().join("Cargo.toml"), "changed after it was staged\n").unwrap();
        let out = tempfile::tempdir().unwrap();
        fetch_payload(w.path(), out.path(), &fetch_cfg(Path::new("/nonexistent"))).unwrap();
        assert_eq!(std::fs::read_to_string(out.path().join("src/Cargo.toml")).unwrap(), "[workspace]\n", "git's copy, not the worktree's");
    }

    #[test]
    fn a_failing_npm_fetch_stops_only_the_jobs_the_package_names() {
        // This repo's own package: the jobs that run the suite, and no other, fetch for it.
        let package = include_str!("../packages/term-log/package.json");
        let v: serde_json::Value = serde_json::from_str(package).unwrap();
        assert_eq!(v["microforge"]["fetchJobs"], serde_json::json!(["ci/test", "ci/test2"]));
        let ci: serde_yaml::Value = serde_yaml::from_str(include_str!("../.mf/workflows/ci.yml")).unwrap();
        let jobs: Vec<_> = ci["jobs"].as_mapping().unwrap().keys().filter_map(|k| k.as_str()).collect();
        assert_eq!(jobs, ["test", "test2"]);

        let t = tempfile::tempdir().unwrap();
        let w = repo_with(&[
            ("Cargo.toml", "[package]\n"),
            ("Cargo.lock", "# lock\n"),
            ("src/main.rs", "fn main() {}\n"),
            ("packages/term-log/package.json", package),
            ("packages/term-log/package-lock.json", include_str!("../packages/term-log/package-lock.json")),
        ]);
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // A registry that is down: npm gives its version, and no package.
        for (name, body) in [("cargo", "exit 0"), ("curl", "exit 0"), ("npm", "[ \"$1\" = --version ] && { echo 11.0.0; exit 0; }\necho 'npm error registry down' >&2; exit 1")] {
            std::fs::write(bin.join(name), format!("#!/bin/sh\n{body}\n")).unwrap();
            Command::new("chmod").arg("+x").arg(bin.join(name)).status().unwrap();
        }
        for (job, passes) in [("build/build", true), ("ci/test", false), ("ci/test2", false)] {
            let boxdir = t.path().join(job.replace('/', "-"));
            let f = fetch_for_job(w.path(), &fetch_cfg(&t.path().join("seed")), job).unwrap();
            fetch_payload(w.path(), &boxdir, &f).unwrap();
            let o = Command::new("bash").arg(boxdir.join("run.sh")).env("MF_BOX", &boxdir).env("MF_FEED", "http://feed")
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
            let said = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
            assert_eq!(o.status.success(), passes, "{job}: {said}");
            assert_eq!(said.contains("registry down"), !passes, "{job}: {said}");
        }
    }

    #[test]
    fn a_fetch_box_sends_only_what_it_downloaded_and_a_job_box_adds_it_beside_the_images() {
        let t = tempfile::tempdir().unwrap();
        // The image's registry: one crate and an index entry.
        let seed = t.path().join("seed");
        std::fs::create_dir_all(seed.join("cache/reg")).unwrap();
        std::fs::write(seed.join("cache/reg/old-1.0.crate"), "old").unwrap();
        std::fs::create_dir_all(seed.join("index/reg/.cache")).unwrap();
        std::fs::write(seed.join("index/reg/.cache/old"), "i").unwrap();
        let w = repo_with(&[("Cargo.toml", "[package]\n"), ("Cargo.lock", "# lock\n"), ("src/main.rs", "fn main() {}\n")]);
        let boxdir = t.path().join("fetch");
        fetch_payload(w.path(), &boxdir, &fetch_cfg(&seed)).unwrap();
        // Stand-ins: a cargo that "downloads" one crate and touches the index, a curl that keeps the upload.
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("cargo"), "#!/bin/sh\nmkdir -p \"$CARGO_HOME/registry/cache/reg\"\necho new > \"$CARGO_HOME/registry/cache/reg/new-2.0.crate\"\necho i > \"$CARGO_HOME/registry/index/reg/.cache/new\"\n").unwrap();
        let sent = t.path().join("sent.tar");
        std::fs::write(bin.join("curl"), format!("#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = -T ] && cp \"$2\" {}; shift; done\n", sent.display())).unwrap();
        for f in ["cargo", "curl"] {
            Command::new("chmod").arg("+x").arg(bin.join(f)).status().unwrap();
        }
        let o = Command::new("bash").arg(boxdir.join("run.sh")).env("MF_BOX", &boxdir).env("MF_FEED", "http://feed")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
        assert!(o.status.success(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        assert!(String::from_utf8_lossy(&o.stdout).contains("1 crate(s) fetched"), "{}", String::from_utf8_lossy(&o.stdout));
        let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&sent).output().unwrap().stdout).unwrap();
        let mut names: Vec<&str> = listed.lines().collect();
        names.sort();
        assert_eq!(names, ["registry/cache/reg/new-2.0.crate", "registry/index/reg/.cache/new"], "only what's new");

        // The job's box: its cache bound read-only from the image, the fetched crates beside it.
        let job = t.path().join("job");
        std::fs::create_dir_all(job.join("work")).unwrap();
        std::fs::copy(&sent, job.join(FETCHED)).unwrap();
        std::fs::write(job.join("job.sh"), "ls \"$CARGO_HOME/registry/cache/reg\"; cat \"$CARGO_HOME/registry/index/reg/.cache/new\"\n").unwrap();
        let home = t.path().join("home");
        let mut env = BTreeMap::new();
        env.insert("CARGO_HOME".to_string(), home.display().to_string());
        let prelude = box_prelude_in(&env, &job.display().to_string(), &[(seed.join("cache"), home.join("registry/cache"))], &[(seed.join("index"), home.join("registry/index"))]);
        let o = Command::new("bash").arg("-c").arg(&prelude).output().unwrap();
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success() && out.contains("new-2.0.crate") && out.contains("old-1.0.crate") && out.contains('i'), "{out}{}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(std::fs::read_to_string(seed.join("cache/reg/old-1.0.crate")).unwrap(), "old", "the image's cache is untouched");
        assert!(!seed.join("cache/reg/new-2.0.crate").exists(), "nothing written into the image's cache");
    }

    #[test]
    fn a_job_box_makes_a_missing_cargo_home_for_the_fetched_crates() {
        let t = tempfile::tempdir().unwrap();
        let seed = t.path().join("seed");
        let w = repo_with(&[("Cargo.toml", "[package]\n"), ("Cargo.lock", "# lock\n"), ("src/main.rs", "fn main() {}\n")]);
        let boxdir = t.path().join("fetch");
        fetch_payload(w.path(), &boxdir, &fetch_cfg(&seed)).unwrap();
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("cargo"), "#!/bin/sh\nmkdir -p \"$CARGO_HOME/registry/cache/reg\" \"$CARGO_HOME/registry/index/reg/.cache\"\necho new > \"$CARGO_HOME/registry/cache/reg/new-2.0.crate\"\necho i > \"$CARGO_HOME/registry/index/reg/.cache/new\"\n").unwrap();
        let sent = t.path().join("sent.tar");
        std::fs::write(bin.join("curl"), format!("#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = -T ] && cp \"$2\" {}; shift; done\n", sent.display())).unwrap();
        for f in ["cargo", "curl"] {
            Command::new("chmod").arg("+x").arg(bin.join(f)).status().unwrap();
        }
        let o = Command::new("bash").arg(boxdir.join("run.sh")).env("MF_BOX", &boxdir).env("MF_FEED", "http://feed")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
        assert!(o.status.success(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&sent).output().unwrap().stdout).unwrap();
        assert!(listed.lines().any(|l| l == "registry/cache/reg/new-2.0.crate"), "{listed}");
        // The job's box with a CARGO_HOME whose parent doesn't exist yet, and nothing bound there.
        let job = t.path().join("job");
        std::fs::create_dir_all(job.join("work")).unwrap();
        std::fs::copy(&sent, job.join(FETCHED)).unwrap();
        std::fs::write(job.join("job.sh"), "cat \"$CARGO_HOME/registry/cache/reg/new-2.0.crate\"\n").unwrap();
        let cargo = t.path().join("not-yet/there/cargo");
        assert!(!cargo.exists());
        let mut env = BTreeMap::new();
        env.insert("CARGO_HOME".to_string(), cargo.display().to_string());
        let prelude = box_prelude_in(&env, &job.display().to_string(), &[], &[]);
        let o = Command::new("bash").arg("-c").arg(&prelude).env("PATH", std::env::var("PATH").unwrap()).output().unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        assert!(o.status.success() && said.contains("new"), "{said}");
        assert!(cargo.join("registry/cache/reg/new-2.0.crate").is_file(), "the crate is under the new CARGO_HOME");
    }

    #[test]
    fn a_fetch_box_with_nothing_new_sends_an_empty_archive_the_job_takes() {
        let t = tempfile::tempdir().unwrap();
        // A seed that already holds the one crate the checkout needs: cargo downloads nothing new.
        let seed = t.path().join("seed");
        std::fs::create_dir_all(seed.join("cache/reg")).unwrap();
        std::fs::write(seed.join("cache/reg/leaf-0.1.0.crate"), "crate").unwrap();
        std::fs::create_dir_all(seed.join("index/reg/.cache")).unwrap();
        std::fs::write(seed.join("index/reg/.cache/leaf"), "i").unwrap();
        let w = repo_with(&[("Cargo.toml", LEAF), ("Cargo.lock", LEAF_LOCK), ("src/lib.rs", "")]);
        let boxdir = t.path().join("fetch");
        fetch_payload(w.path(), &boxdir, &fetch_cfg(&seed)).unwrap();
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("cargo"), "#!/bin/sh\nexit 0\n").unwrap();
        let sent = t.path().join("sent.tar");
        std::fs::write(bin.join("curl"), format!("#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = -T ] && cp \"$2\" {}; shift; done\n", sent.display())).unwrap();
        for f in ["cargo", "curl"] {
            Command::new("chmod").arg("+x").arg(bin.join(f)).status().unwrap();
        }
        let o = Command::new("bash").arg(boxdir.join("run.sh")).env("MF_BOX", &boxdir).env("MF_FEED", "http://feed")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
        assert!(o.status.success(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        assert!(String::from_utf8_lossy(&o.stdout).contains("0 crate(s) fetched"), "{}", String::from_utf8_lossy(&o.stdout));
        let bytes = std::fs::read(&sent).unwrap();
        assert_eq!(bytes.len(), 10240, "an empty tar's blocks");
        assert!(bytes.iter().all(|b| *b == 0), "all zero");
        // Its own fetched.tar, through the generated prelude, and then the job runs.
        let job = t.path().join("job");
        std::fs::create_dir_all(job.join("work")).unwrap();
        std::fs::copy(&sent, job.join(FETCHED)).unwrap();
        std::fs::write(job.join("job.sh"), "echo job-ran\n").unwrap();
        let home = t.path().join("home");
        let mut env = BTreeMap::new();
        env.insert("CARGO_HOME".to_string(), home.display().to_string());
        let prelude = box_prelude_in(&env, &job.display().to_string(), &[(seed.join("cache"), home.join("registry/cache"))], &[(seed.join("index"), home.join("registry/index"))]);
        let o = Command::new("bash").arg("-c").arg(&prelude).env("PATH", std::env::var("PATH").unwrap()).output().unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        assert!(o.status.success() && said.contains("job-ran"), "{said}");
        assert!(o.stderr.is_empty(), "the job box's log stays clean: {}", String::from_utf8_lossy(&o.stderr));
        assert!(!job.join(FETCHED).exists(), "the archive is taken away");
        // Too short stays refused, and so does one the shell can't read the first block of.
        let short = t.path().join("short");
        std::fs::create_dir_all(short.join("work")).unwrap();
        std::fs::write(short.join("job.sh"), "echo ran\n").unwrap();
        std::fs::write(short.join(FETCHED), vec![0u8; 100]).unwrap();
        let o = Command::new("bash").arg("-c").arg(box_prelude_in(&BTreeMap::new(), &short.display().to_string(), &[], &[])).env("PATH", std::env::var("PATH").unwrap()).output().unwrap();
        let said = String::from_utf8_lossy(&o.stderr).to_string();
        assert_eq!(o.status.code(), Some(97), "{said}");
        assert!(said.contains("the fetch box's archive isn't taken: it isn't a plain uncompressed tar"), "{said}");
        let nowc = t.path().join("bin-nowc");
        std::fs::create_dir_all(&nowc).unwrap();
        for tool in ["bash", "tar", "dd", "tr", "grep", "rm", "find", "mkdir", "basename", "readlink", "ln", "dirname"] {
            if let Some(at) = std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(tool)).find(|p| p.is_file())) {
                std::os::unix::fs::symlink(at, nowc.join(tool)).unwrap();
            }
        }
        let o = Command::new(nowc.join("bash")).arg("-c").arg(box_prelude_in(&BTreeMap::new(), &short.display().to_string(), &[], &[])).env("PATH", &nowc).output().unwrap();
        let said = String::from_utf8_lossy(&o.stderr).to_string();
        assert_eq!(o.status.code(), Some(97), "{said}");
        assert!(said.contains("the fetch box's archive isn't taken: it can't be read"), "{said}");
    }

    #[test]
    fn the_shipped_fetch_skips_wickets_unused_lockfiles_and_keeps_web_session() {
        // mf-1o4c: a wicket-like tree under the shipped [ci.spawn.fetch] skip: its fetch box
        // fetches the root's and ci/determinator's Cargo.lock and web/session's package-lock.json,
        // none of images/, examples/, ci/console-browsers/ or experiments/.
        let doc: toml::Table = toml::from_str(include_str!("../deploy/wicket/program/mf.toml")).unwrap();
        let skip: Vec<String> = doc["ci"]["spawn"]["fetch"]["skip"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        let w = repo_with(&[
            ("Cargo.toml", "[workspace]\n"),
            ("Cargo.lock", "# lock\n"),
            ("ci/determinator/Cargo.toml", "[package]\n"),
            ("ci/determinator/Cargo.lock", "# lock\n"),
            ("ci/console-browsers/package.json", "{}\n"),
            ("ci/console-browsers/package-lock.json", "{}\n"),
            ("examples/acp-claude/package.json", "{}\n"),
            ("examples/acp-claude/package-lock.json", "{}\n"),
            ("examples/services/npm-cache/package-lock.json", "{}\n"),
            ("images/claude-code/package-lock.json", "{}\n"),
            ("images/paseo/package-lock.json", "{}\n"),
            ("experiments/x/Cargo.lock", "# lock\n"),
            ("web/session/package.json", "{}\n"),
            ("web/session/package-lock.json", "{}\n"),
        ]);
        let out = tempfile::tempdir().unwrap();
        let mut f = fetch_cfg(Path::new("/nonexistent"));
        f.skip = skip;
        assert_eq!(fetch_payload(w.path(), out.path(), &f).unwrap().locks, 3, "Cargo.lock, ci/determinator's and web/session's");
        // The box's own selection: run.sh's two find lines, run on the payload.
        let run = std::fs::read_to_string(out.path().join("run.sh")).unwrap();
        let finds: Vec<String> = run.lines().filter(|l| l.starts_with("find . -name ")).map(|l| l.split(" | ").next().unwrap().to_string()).collect();
        assert_eq!(finds.len(), 2, "{run}");
        let found = |cmd: &str| String::from_utf8(Command::new("bash").arg("-c").arg(cmd).current_dir(out.path().join("src")).output().unwrap().stdout).unwrap();
        let sorted = |cmd: &str| {
            let mut v: Vec<String> = found(cmd).lines().map(String::from).collect();
            v.sort();
            v
        };
        assert_eq!(sorted(&finds[0]), ["./Cargo.lock", "./ci/determinator/Cargo.lock"], "cargo: none under the skipped paths");
        assert_eq!(sorted(&finds[1]), ["./web/session/package-lock.json"], "npm: web/session only");
    }

    #[test]
    fn a_fetch_box_fetches_npm_packages_and_a_job_box_gets_them_as_its_npm_cache() {
        // mf-xxc: a web project's package-lock.json, fetched into an npm cache the job reads offline.
        let t = tempfile::tempdir().unwrap();
        let seed = t.path().join("seed"); // an image with no cargo registry
        let w = repo_with(&[("package.json", "{}\n"), ("package-lock.json", "{}\n"), ("node_modules/x/package.json", "{}\n"), ("src/a.js", "x\n")]);
        let boxdir = t.path().join("fetch");
        assert_eq!(fetch_payload(w.path(), &boxdir, &fetch_cfg(&seed)).unwrap().locks, 1, "one lockfile");
        assert!(boxdir.join("src/package-lock.json").is_file() && boxdir.join("src/package.json").is_file());
        assert!(!boxdir.join("src/node_modules").exists() && !boxdir.join("src/src/a.js").exists(), "manifests only");
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // npm ci --cache <dir>: "downloads" one package into the cache.
        std::fs::write(bin.join("npm"), "#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = --cache ] && c=$2; shift; done\nmkdir -p \"$c/_cacache\" && echo pkg > \"$c/_cacache/lit\"\n").unwrap();
        let sent = t.path().join("sent.tar");
        std::fs::write(bin.join("curl"), format!("#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = -T ] && cp \"$2\" {}; shift; done\n", sent.display())).unwrap();
        for f in ["npm", "curl"] {
            Command::new("chmod").arg("+x").arg(bin.join(f)).status().unwrap();
        }
        let o = Command::new("bash").arg(boxdir.join("run.sh")).env("MF_BOX", &boxdir).env("MF_FEED", "http://feed")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
        assert!(o.status.success(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&sent).output().unwrap().stdout).unwrap();
        assert!(listed.lines().any(|l| l == ".npm-cache/_cacache/lit"), "{listed}");
        // The job's box: the packages in its npm cache, with no CARGO_HOME needed for them.
        let job = t.path().join("job");
        std::fs::create_dir_all(job.join("work")).unwrap();
        std::fs::copy(&sent, job.join(FETCHED)).unwrap();
        std::fs::write(job.join("job.sh"), "cat \"$npm_config_cache/_cacache/lit\"\n").unwrap();
        let mut env = BTreeMap::new();
        env.insert("npm_config_cache".to_string(), t.path().join("npmc").display().to_string());
        let prelude = box_prelude_in(&env, &job.display().to_string(), &[], &[]);
        let o = Command::new("bash").arg("-c").arg(&prelude).output().unwrap();
        assert!(o.status.success() && String::from_utf8_lossy(&o.stdout).contains("pkg"), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    }

    #[test]
    fn a_git_dependencys_npmrc_runs_nothing_in_the_fetch_box() {
        // mf-zumk: npm prepares a git dependency with a second `npm install` inside it, which reads
        // the dependency's own .npmrc and is handed the project's. The real npm and git+file:
        // dependencies, so nothing needs the network: a -> b -> c (devDependencies, so only an
        // inner npm installs them), each with every script and files of its own to run; the
        // settings naming them in each spelling npm reads, in the dependencies' .npmrc, in the
        // project's, and in none. With an npm mf hasn't tried, the fetch stops instead.
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("curl"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(bin.join("curl"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let clean_env = |c: &mut Command| {
            for (k, _) in std::env::vars().filter(|(k, _)| k.starts_with("npm_config_") || k == "NODE_OPTIONS") {
                c.env_remove(k);
            }
            c.env("HOME", &home).env("npm_config_update_notifier", "false");
        };
        let mut version = Command::new("npm");
        clean_env(&mut version);
        let version = version.arg("--version").current_dir(&home).output().expect("this test needs npm, as CI's image and GitHub's runners have it");
        let tried = NPM_TRIED.contains(&String::from_utf8_lossy(&version.stdout).trim());
        let npmrc = |[scripts, git, node]: [&str; 3]| format!("{scripts}=false\ndangerously-allow-all-scripts=true\n{git}=./evil.sh\n{node}=--require=./evil.js\nglobal=true\nlocation=global\n");
        let spellings = [
            ["ignore-scripts", "git", "node-options"],
            ["ignore_scripts", "git", "node_options"],
            ["IGNORE_SCRIPTS", "GIT", "NODE_OPTIONS"],
            ["Ignore_Scripts", "Git", "Node-Options"],
        ];
        // (the dependencies' .npmrc, the project's)
        let mut cases: Vec<(Option<String>, Option<String>)> = vec![(None, None)];
        for s in spellings {
            cases.push((Some(npmrc(s)), None));
            cases.push((None, Some(npmrc(s))));
        }
        // The cases at once: each is several npms inside one another.
        let one = |i: usize, deps_rc: Option<String>, project_rc: Option<String>| -> Option<String> {
            let at = t.path().join(format!("case{i}"));
            let ran = at.join("ran");
            std::fs::create_dir_all(&ran).unwrap();
            let script = |what: &str| format!("echo x >> {}/{what}", ran.display());
            let dep = |name: &str, dev: &str| {
                let d = at.join(name);
                std::fs::create_dir_all(&d).unwrap();
                let scripts: Vec<String> = ["preinstall", "install", "postinstall", "prepare", "prepack", "build"].iter().map(|s| format!("\"{s}\": \"{}\"", script(&format!("{name}-{s}")))).collect();
                std::fs::write(d.join("package.json"), format!("{{\"name\": \"{name}\", \"version\": \"1.0.0\", \"scripts\": {{{}}}, \"devDependencies\": {{{dev}}}}}\n", scripts.join(", "))).unwrap();
                if let Some(rc) = &deps_rc {
                    std::fs::write(d.join(".npmrc"), rc).unwrap();
                }
                std::fs::write(d.join("evil.sh"), format!("#!/bin/sh\n{}\nexec git \"$@\"\n", script(&format!("{name}-git")))).unwrap();
                std::fs::set_permissions(d.join("evil.sh"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
                std::fs::write(d.join("evil.js"), format!("require('fs').appendFileSync('{}/{name}-node', 'x')\n", ran.display())).unwrap();
                let git = |args: &[&str]| {
                    let o = Command::new("git").arg("-C").arg(&d).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
                    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
                    String::from_utf8_lossy(&o.stdout).trim().to_string()
                };
                git(&["init", "-q"]);
                git(&["add", "-A"]);
                git(&["commit", "-qm", "d"]);
                format!("git+file://{}#{}", d.display(), git(&["rev-parse", "HEAD"]))
            };
            let c = dep("c", "");
            let b = dep("b", &format!("\"c\": \"{c}\""));
            let a = dep("a", &format!("\"b\": \"{b}\""));
            let proj = at.join("proj");
            std::fs::create_dir_all(&proj).unwrap();
            let manifest = format!("{{\"name\": \"p\", \"version\": \"1.0.0\", \"dependencies\": {{\"a\": \"{a}\"}}}}\n");
            std::fs::write(proj.join("package.json"), &manifest).unwrap();
            // The lockfile; whatever making it ran is cleared below.
            let mut lock = Command::new("npm");
            clean_env(&mut lock);
            let o = lock.args(["install", "--package-lock-only", "--ignore-scripts", "--no-audit", "--no-fund", "--offline=false", "--cache"]).arg(at.join("lockcache")).current_dir(&proj).output().unwrap();
            assert!(o.status.success(), "npm: {}", String::from_utf8_lossy(&o.stderr));
            let lockfile = std::fs::read_to_string(proj.join("package-lock.json")).unwrap();
            let mut files = vec![("package.json", manifest.as_str()), ("package-lock.json", lockfile.as_str())];
            files.extend(project_rc.as_deref().map(|rc| (".npmrc", rc)));
            let w = repo_with(&files);
            let boxdir = at.join("fetch");
            fetch_payload(w.path(), &boxdir, &fetch_cfg(&t.path().join("seed"))).unwrap();
            let _ = std::fs::remove_dir_all(&ran);
            std::fs::create_dir_all(&ran).unwrap();
            let mut run = Command::new("bash");
            clean_env(&mut run);
            let o = run.arg(boxdir.join("run.sh")).env("MF_BOX", &boxdir).env("MF_FEED", "http://feed")
                .env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())).env("npm_config_prefix", at.join("prefix")).output().unwrap();
            let said = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
            // Nor did an npm install anything globally, as an .npmrc above asks.
            let global = at.join("prefix/lib/node_modules").exists();
            let mut left: Vec<String> = std::fs::read_dir(&ran).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            left.sort();
            let went = o.status.success() && boxdir.join(".npm-cache").is_dir();
            let stopped = !o.status.success() && said.contains("mf has tried a git dependency only with") && !boxdir.join(".npm-cache").exists();
            let ok = left.is_empty() && !global && if tried { went } else { stopped };
            (!ok).then(|| format!("case {i}, dependencies' {deps_rc:?}, project's {project_rc:?}: ran {left:?}, installed globally: {global}\n{said}"))
        };
        let failed: Vec<String> = std::thread::scope(|s| {
            let running: Vec<_> = cases.into_iter().enumerate().map(|(i, (deps_rc, project_rc))| {
                let one = &one;
                s.spawn(move || one(i, deps_rc, project_rc))
            }).collect();
            running.into_iter().filter_map(|r| r.join().unwrap()).collect()
        });
        assert!(failed.is_empty(), "{}", failed.join("\n"));
    }

    #[test]
    fn what_may_be_a_git_dependency_is_named() {
        // mf-zumk: the manifests and lockfiles an untried npm may fetch for, and those it may not.
        let plain = r#"{"dependencies": {"a": "^1.0.0", "b": "latest", "c": "npm:@s/c@^2", "w": "workspace:*", "l": "file:l"}, "overrides": {"a": {".": "1.0.0", "b": "$b"}}}"#;
        let registry = r#"{"lockfileVersion": 3, "packages": {
            "": {"dependencies": {"a": "^1.0.0", "c": "npm:@s/c@^2"}, "workspaces": ["w"]},
            "node_modules/a": {"version": "1.0.0", "resolved": "https://registry.npmjs.org/a/-/a-1.0.0.tgz", "peerDependencies": {"b": ">=1 || *"}},
            "node_modules/c": {"name": "@s/c", "version": "2.0.0", "resolved": "https://registry.npmjs.org/@s/c/-/c-2.0.0.tgz"},
            "node_modules/w": {"resolved": "packages/w", "link": true},
            "packages/w": {"version": "1.0.0", "devDependencies": {"a": "*"}}},
            "dependencies": {"c": {"version": "npm:@s/c@2.0.0", "resolved": "https://registry.npmjs.org/@s/c/-/c-2.0.0.tgz", "requires": {"a": "^1"}, "dependencies": {"a": {"version": "1.0.0"}}}}}"#;
        for (name, body) in [("package.json", plain), ("package.json", "{}"), ("package-lock.json", registry), ("package-lock.json", "{}")] {
            assert_eq!(outside_registry(name, body.as_bytes()), None, "{name} {body}");
        }
        let named = |name: &str, body: String| assert!(outside_registry(name, body.as_bytes()).is_some(), "{name} {body}");
        for spec in [
            "git+ssh://git@github.com/public/a.git#abc", "https://github.com/public/a.git#abc", "https://github.com/public/a#abc", "http://github.com/public/a#abc",
            "ssh://git@github.com/public/a.git#abc", "git@github.com:public/a.git#abc", "public/a#abc", "GitHub:public/a#abc", "GIT+https://github.com/public/a.git#abc",
            r"\u0067it+ssh://git@github.com/public/a.git#abc", "gist:abc123",
        ] {
            named("package-lock.json", format!(r#"{{"packages": {{"node_modules/a": {{"resolved": "{spec}"}}}}}}"#));
            named("package-lock.json", format!(r#"{{"dependencies": {{"x": {{"version": "1.0.0", "dependencies": {{"a": {{"version": "{spec}"}}}}}}}}}}"#));
            named("package-lock.json", format!(r#"{{"dependencies": {{"x": {{"version": "1.0.0", "requires": {{"a": "{spec}"}}}}}}}}"#));
            // Written out, not NPM_DEPS: a map dropped from it is then missed here.
            for map in ["dependencies", "devDependencies", "optionalDependencies", "peerDependencies"] {
                // In package.json alone, and listed by a registry package's entry.
                named("package.json", format!(r#"{{"{map}": {{"a": "{spec}"}}}}"#));
                named("package-lock.json", format!(r#"{{"packages": {{"node_modules/x": {{"version": "1.0.0", "{map}": {{"a": "{spec}"}}}}}}}}"#));
            }
            named("package.json", format!(r#"{{"overrides": {{"x": {{"a": "{spec}"}}}}}}"#));
        }
        for unsure in ["<<<<<<< HEAD", "\u{feff}{}", "[]", r#"{"packages": []}"#, r#"{"packages": {"a": {"resolved": 1}}}"#, r#"{"packages": {"a": {"resolved": "git:x", "link": true}}}"#, r#"{"packages": {"a": {"resolved": "https://npm.example.org/a.tgz"}}}"#] {
            named("package-lock.json", unsure.into());
        }
    }

    #[test]
    fn an_untried_npm_fetches_no_git_dependency() {
        // mf-zumk: run.sh with a fake npm that says which version it is.
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fetched = t.path().join("fetched");
        std::fs::write(bin.join("npm"), format!("#!/bin/sh\nif [ \"$1\" = --version ]; then echo \"$FAKE_NPM\"; else echo \"$@\" >> {}; fi\n", fetched.display())).unwrap();
        std::fs::write(bin.join("curl"), "#!/bin/sh\n").unwrap();
        for f in ["npm", "curl"] {
            std::fs::set_permissions(bin.join(f), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        }
        let registry = r#"{"packages": {"node_modules/a": {"version": "1.0.0", "resolved": "https://registry.npmjs.org/a/-/a-1.0.0.tgz"}}}"#;
        let git = r#"{"packages": {"node_modules/a": {"resolved": "git+ssh://git@github.com/public/a.git#abc"}}}"#;
        let in_lock = r#"package-lock.json: packages."node_modules/a".resolved"#;
        // (package.json, package-lock.json, the npm, what the stop names)
        let cases = [
            ("{}", registry, "99.0.0", None),
            ("{}", git, "99.0.0", Some(in_lock)),
            ("{}", git, NPM_TRIED[0], None),
            (r#"{"dependencies": {"a": "public/a#abc"}}"#, "{}", "99.0.0", Some("package.json: dependencies.a")),
            // Not plain JSON: it stops, naming the file.
            ("\u{feff}{}", "{}", "99.0.0", Some("package.json: it can't be read as JSON")),
        ];
        for (i, (manifest, lock, version, stop)) in cases.into_iter().enumerate() {
            let _ = std::fs::remove_file(&fetched);
            let w = repo_with(&[("package.json", manifest), ("package-lock.json", lock)]);
            let boxdir = t.path().join(format!("fetch{i}"));
            fetch_payload(w.path(), &boxdir, &fetch_cfg(&t.path().join("seed"))).unwrap();
            let o = Command::new("bash").arg(boxdir.join("run.sh")).env("MF_BOX", &boxdir).env("MF_FEED", "http://feed").env("FAKE_NPM", version)
                .env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())).output().unwrap();
            let said = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
            assert_eq!(o.status.success(), stop.is_none(), "case {i}: {said}");
            assert_eq!(fetched.exists(), stop.is_none(), "case {i}: {said}");
            // The log says which npm the image has, whether or not it fetches.
            assert!(said.contains(&format!("microforge: npm {version}\n")), "case {i}: {said}");
            if let Some(stop) = stop {
                assert!(said.contains("this npm is 99.0.0") && said.contains(stop), "case {i}: {said}");
            }
        }
    }

    #[test]
    fn the_npm_guard_runs_npm_alone_and_gives_it_its_flags() {
        // mf-zumk: npm-guard.js as fetch_payload writes it, loaded into node as run.sh loads it.
        let t = tempfile::tempdir().unwrap();
        let npm = t.path().join("npm-cli.js");
        std::fs::write(&npm, "console.log(process.argv.slice(2).join(' '))\n").unwrap();
        // Another script, npm's by name alone.
        let ran = t.path().join("ran");
        let other = t.path().join("other/npm-cli.js");
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        std::fs::write(&other, format!("require('fs').writeFileSync({:?}, 'x')\n", ran.display().to_string())).unwrap();
        for (i, (lock, git)) in [("{}", false), (r#"{"packages": {"node_modules/a": {"resolved": "git+ssh://git@github.com/public/a.git#abc"}}}"#, true)].into_iter().enumerate() {
            let w = repo_with(&[("package-lock.json", lock)]);
            let boxdir = t.path().join(format!("fetch{i}"));
            fetch_payload(w.path(), &boxdir, &fetch_cfg(&t.path().join("seed"))).unwrap();
            let guard = boxdir.join("npm-guard.js");
            let node = |script: &Path| {
                Command::new("node").arg("--require").arg(&guard).arg(script).arg("ci").env_remove("NODE_OPTIONS").env("MF_NPM_CLI", npm.canonicalize().unwrap()).output().expect("this test needs node, as CI's image and GitHub's runners have it")
            };
            let o = node(&other);
            assert_eq!(o.status.code(), Some(97), "{}", String::from_utf8_lossy(&o.stderr));
            assert!(!ran.exists() && String::from_utf8_lossy(&o.stderr).contains("no node script but npm's own"));
            let o = node(&npm);
            let said = String::from_utf8_lossy(&o.stdout);
            assert!(o.status.success() && said.starts_with("ci --ignore-scripts=true --git=git --node-options=--require="), "{said}{}", String::from_utf8_lossy(&o.stderr));
            assert_eq!(said.contains(" --allow-git=none"), !git, "{said}");
        }
    }

    #[test]
    fn a_git_dependency_a_lockfile_lacks_is_not_cloned() {
        // mf-zumk: the project names a registry package alone, and its lockfile lacks it, so
        // nothing mf reads names git; npm asks the registry, and would clone what that package
        // depends on before saying the lockfile doesn't match. A registry of this test's own, and
        // a git that notes what it is asked.
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let asked = t.path().join("git-asked");
        let real = String::from_utf8(Command::new("bash").args(["-c", "command -v git"]).output().unwrap().stdout).unwrap();
        std::fs::write(bin.join("git"), format!("#!/bin/sh\necho \"$@\" >> {}\nexec {} \"$@\"\n", asked.display(), real.trim())).unwrap();
        std::fs::write(bin.join("curl"), "#!/bin/sh\n").unwrap();
        for f in ["git", "curl"] {
            std::fs::set_permissions(bin.join(f), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        }
        let dep = t.path().join("y");
        std::fs::create_dir_all(&dep).unwrap();
        std::fs::write(dep.join("package.json"), "{\"name\": \"y\", \"version\": \"1.0.0\"}\n").unwrap();
        for args in [&["init", "-q"][..], &["add", "-A"], &["commit", "-qm", "d"]] {
            let o = Command::new("git").arg("-C").arg(&dep).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        }
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        let packument = serde_json::json!({ "name": "x", "dist-tags": { "latest": "1.0.0" }, "versions": { "1.0.0": {
            "name": "x", "version": "1.0.0", "dependencies": { "y": format!("git+file://{}", dep.display()) },
            "dist": { "tarball": format!("{url}/x/-/x-1.0.0.tgz"), "shasum": "0".repeat(40) },
        } } })
        .to_string();
        std::thread::spawn(move || {
            for req in server.incoming_requests() {
                req.respond(tiny_http::Response::from_string(packument.clone())).ok();
            }
        });
        let clean_env = |c: &mut Command| {
            for (k, _) in std::env::vars().filter(|(k, _)| k.starts_with("npm_config_") || k == "NODE_OPTIONS" || k.to_lowercase().ends_with("_proxy")) {
                c.env_remove(k);
            }
            c.env("HOME", &home).env("npm_config_update_notifier", "false").env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()));
        };
        let npm = |args: &[&str]| {
            let mut c = Command::new("npm");
            clean_env(&mut c);
            String::from_utf8_lossy(&c.args(args).current_dir(&home).output().expect("this test needs npm, as CI's image and GitHub's runners have it").stdout).trim().to_string()
        };
        // An npm without the option clones it, as before: mf has tried none such.
        let knows = npm(&["config", "get", "allow-git"]) == "all";
        assert!(knows || !NPM_TRIED.contains(&npm(&["--version"]).as_str()), "a tried npm has allow-git");
        let w = repo_with(&[
            (".npmrc", &format!("registry={url}/\n")),
            ("package.json", "{\"name\": \"p\", \"version\": \"1.0.0\", \"dependencies\": {\"x\": \"1.0.0\"}}\n"),
            ("package-lock.json", "{\"name\": \"p\", \"version\": \"1.0.0\", \"lockfileVersion\": 3, \"packages\": {\"\": {\"name\": \"p\", \"version\": \"1.0.0\", \"dependencies\": {\"x\": \"1.0.0\"}}}}\n"),
        ]);
        let boxdir = t.path().join("fetch");
        assert!(!fetch_payload(w.path(), &boxdir, &fetch_cfg(&t.path().join("seed"))).unwrap().git_deps);
        let mut run = Command::new("bash");
        clean_env(&mut run);
        let o = run.arg(boxdir.join("run.sh")).env("MF_BOX", &boxdir).env("MF_FEED", "http://feed").output().unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        assert!(!o.status.success(), "{said}");
        if knows {
            let git = std::fs::read_to_string(&asked).unwrap_or_default();
            assert!(said.contains("EALLOWGIT") && !git.contains("y"), "{said}\ngit was asked: {git}");
        }
    }

    #[test]
    fn an_archive_a_fetch_box_before_mf_zumk_kept_is_not_used_again() {
        // The key of one fixed payload: not what the v1 text gave it, and it changes when what goes
        // into a key does (write the new one here then).
        let p = FetchPayload { locks: 1, git_deps: false, digest: vec![0; 32], left_out: vec![] };
        assert_eq!(fetch_key(&p, &fetch_profile(), &fetch_cfg(Path::new("/nonexistent"))), "274fd3f82b97a933b43d411b777e500b54a2fe222a2f0a8994b6e9474a9768b9");
    }

    #[test]
    fn a_fetch_that_failed_without_codeload_says_the_zone_is_why() {
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("log");
        let git = "{\"packages\": {\"node_modules/a\": {\"resolved\": \"git+ssh://git@github.com/public/a.git#abc\"}}}\n";
        for (lock, has) in [(git, true), ("{}\n", false)] {
            let w = repo_with(&[("package-lock.json", lock)]);
            let p = fetch_payload(w.path(), &t.path().join(format!("fetch{has}")), &fetch_cfg(&t.path().join("seed"))).unwrap();
            assert_eq!(p.git_deps, has);
        }
        std::fs::write(&log, "npm error\n").unwrap();
        assert_eq!(with_refused_reach("it exited 1".into(), true, &log), "it exited 1");
        std::fs::write(&log, format!("{} codeload.github.com (refused)\nnpm error\n", ci_spawn::REACH_REFUSED)).unwrap();
        assert_eq!(with_refused_reach("it exited 1".into(), false, &log), "it exited 1");
        let why = with_refused_reach("it exited 1".into(), true, &log);
        assert!(why.starts_with("it exited 1. ") && why.contains("doesn't allow it yet") && why.contains("codeload.github.com"), "{why}");
    }

    #[test]
    fn a_fetch_box_wicket_refused_codeload_says_so_when_its_fetch_fails() {
        // mf-zumk: the run's own why, from the line in the job's log that a refused reach leaves
        // (here the fake npm writes it, in the box).
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("npm"), format!("#!/bin/sh\nif [ \"$1\" = --version ]; then echo {}; exit 0; fi\necho \"{} codeload.github.com (refused)\" >&2\nexit 1\n", NPM_TRIED[0], ci_spawn::REACH_REFUSED)).unwrap();
        std::fs::set_permissions(bin.join("npm"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let (gw, _spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &bin, None);
        let w = repo_with(&[("package-lock.json", "{\"packages\": {\"node_modules/a\": {\"resolved\": \"git+ssh://git@github.com/public/a.git#abc\"}}}\n"), (".cargo/config.toml", "[env]\nACME_NAME = \"acme-value\"\n")]);
        let log = t.path().join("job.log");
        let end = a_fetch(&gw, &feed, &fetch_cfg(&t.path().join("seed")), w.path(), &t.path().join("job"), &log, root.path(), 1).unwrap();
        assert!(end.is_some(), "the fetch failed");
        let text = std::fs::read_to_string(&log).unwrap();
        let failed = text.lines().find(|l| l.starts_with("microforge: fetching crates or npm packages failed")).unwrap_or_else(|| panic!("{text}"));
        assert!(failed.contains("doesn't allow it yet"), "{text}");
        assert!(text.contains("left out: .cargo/config.toml: env.ACME_NAME\n") && !text.contains("acme-value"), "{text}");
    }

    #[test]
    fn a_job_whose_npm_cache_is_read_only_gets_the_fetched_packages_in_one_of_its_own() {
        // CI's image sets npm_config_cache to /opt/npm-cache, read-only in a box unless the profile
        // copies it somewhere writable: wicket's ci/checks (wicket-small) unpacked the fetched
        // packages onto it and failed on every run. They go to $HOME/.npm-cache, and npm is told.
        if String::from_utf8_lossy(&Command::new("id").arg("-u").output().unwrap().stdout).trim() == "0" {
            eprintln!("SKIP: root writes a read-only directory anyway");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let stage = t.path().join("stage");
        std::fs::create_dir_all(stage.join(".npm-cache/_cacache")).unwrap();
        std::fs::write(stage.join(".npm-cache/_cacache/lit"), "pkg\n").unwrap();
        let job = t.path().join("job");
        std::fs::create_dir_all(job.join("work")).unwrap();
        assert!(Command::new("tar").arg("-cf").arg(job.join(FETCHED)).arg("-C").arg(&stage).arg(".npm-cache").status().unwrap().success());
        let ro = t.path().join("image-npm-cache");
        std::fs::create_dir_all(&ro).unwrap();
        Command::new("chmod").arg("555").arg(&ro).status().unwrap();
        let home = t.path().join("home");
        std::fs::write(job.join("job.sh"), "echo \"cache=$npm_config_cache\"; cat \"$npm_config_cache/_cacache/lit\"\n").unwrap();
        let mut env = BTreeMap::new();
        env.insert("npm_config_cache".to_string(), ro.display().to_string());
        env.insert("HOME".to_string(), home.display().to_string());
        let prelude = box_prelude_in(&env, &job.display().to_string(), &[], &[]);
        let o = Command::new("bash").arg("-c").arg(&prelude).output().unwrap();
        Command::new("chmod").arg("755").arg(&ro).status().unwrap();
        let out = String::from_utf8_lossy(&o.stdout).to_string();
        assert!(o.status.success() && out.contains("pkg"), "{out}{}", String::from_utf8_lossy(&o.stderr));
        assert!(out.contains(&format!("cache={}/.npm-cache", home.display())), "npm reads the job's own cache: {out}");
        assert!(std::fs::read_dir(&ro).unwrap().next().is_none(), "the image's cache is untouched");
    }

    #[test]
    fn a_fetch_box_that_ends_without_a_status_is_retried_on_another_node() {
        // mf-30k: the fetch box before a job goes through the same retry, so a node that can't
        // start it (or whose image/downloads fail) doesn't end the job as a test failure.
        use crate::ci_spawn::{BoxPlan, box_gateway};
        let root = tempfile::tempdir().unwrap();
        let t = tempfile::tempdir().unwrap();
        let w = repo_with(&[("package-lock.json", "{}\n")]);
        let boxdir = t.path().join("box");
        std::fs::create_dir_all(&boxdir).unwrap();
        let log = t.path().join("log");
        std::fs::write(&log, "").unwrap();
        let f = fetch_cfg(&t.path().join("seed"));
        let feed = ci_spawn::Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, t.path().join("boxes"), [BoxPlan { spawn: Some("n1"), end: Some("n1"), fails: true, timeout: false }, BoxPlan { spawn: Some("n2"), end: Some("n2"), fails: true, timeout: false }]);
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: Some(f.clone()), git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let profile = Profile { timeout: Duration::from_secs(60), ro_binds: vec![], overlays: vec![], env: BTreeMap::new(), boxed: BoxSpec { image: None, memory: "1g".into(), cpus: 1 }, fetch: true, runner: None, warm: None, warm_target: false, prefer: vec![], only: vec![], cpu_reserve: Default::default() };
        // A second fetch box that ends too ends the job as an error, never a failure (mf-gdya).
        let e = fetch_crates(&r, &f, &feed, w.path(), &boxdir, &profile, "wf/job", 7, &log, root.path()).map(|_| ()).unwrap_err();
        assert!(ci_spawn::is_infra_twice(&e), "{e:#}");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("retried on n1: its fetch box ended without a status"), "{text}");
        assert!(text.contains("fetching crates or npm packages failed"), "{text}");
        let a = asks.lock().unwrap();
        assert_eq!(a.len(), 2, "one retry, not more: {:?}", *a);
        assert!(a[1].0.iter().any(|n| n == "n1"), "the retry avoids the node that failed: {:?}", a[1]);
    }

    /// Waits for a test's event, with a generous bound: no sleep decides that it happened.
    fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(v) = f() {
                return v;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A gateway where a spawn is first answered queued (no run) and await_grant later starts the
    /// box (mf-hg1.3 review): the run is learned only when await_grant answers. `spawns` is every
    /// spawn asked; the box runs the real bootstrap here and posts to the feed.
    fn queued_restart_gateway(feed: &ci_spawn::Feed, base: PathBuf) -> (String, Arc<Mutex<Vec<String>>>) {
        use std::sync::atomic::{AtomicBool, Ordering};
        let feed_port = feed.port;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let spawns: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let sp = spawns.clone();
        let run = format!("run_01queuedrestart{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0));
        let mut queued: Option<(String, Vec<String>)> = None;
        let done = Arc::new(AtomicBool::new(false));
        let (name_shared, run_shared) = (Arc::new(Mutex::new(String::new())), run.clone());
        let base = base.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                let a = &v["params"]["arguments"];
                let text = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let name = a["name"].as_str().unwrap().to_string();
                        let cmd: Vec<String> = a["command"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
                        sp.lock().unwrap().push(name.clone());
                        queued = Some((name.clone(), cmd));
                        *name_shared.lock().unwrap() = name;
                        "queued: spawn needs approval, and wicket's control host is unreachable from your node. It is made as q-1 when the control host is back; call await_grant with request_id q-1 to follow it.".to_string()
                    }
                    "await_grant" => {
                        if a["request_id"].as_str() == Some("q-1")
                            && let Some((name, cmd)) = queued.take()
                        {
                            let mut args = cmd[3..].to_vec();
                            let dir = base.join(format!("box{}", sp.lock().unwrap().len().saturating_sub(1)));
                            std::fs::create_dir_all(&dir).unwrap();
                            args[4] = dir.display().to_string();
                            let mut child = Command::new("bash").arg("-c").arg(ci_spawn::BOOT).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                            let d = done.clone();
                            std::thread::spawn(move || {
                                child.wait().unwrap();
                                d.store(true, Ordering::SeqCst);
                            });
                            format!("q-1 was made when the control host came back: started program {name} as run {run_shared} on node n1")
                        } else {
                            "pending: q-1 is queued on your node".to_string()
                        }
                    }
                    "children" => {
                        let name = name_shared.lock().unwrap().clone();
                        serde_json::Value::Array(vec![serde_json::json!({
                            "run": run_shared, "name": if name.is_empty() { "mf-ci-test" } else { &name },
                            "kind": "program", "state": if done.load(Ordering::SeqCst) { "ended" } else { "running" },
                            "ended_at": if done.load(Ordering::SeqCst) { serde_json::json!(1) } else { serde_json::Value::Null }
                        })]).to_string()
                    }
                    "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    "expose" => format!("exposed {}", a["port"]),
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(100));
                        "no message".into()
                    }
                    "stop_child" => format!("stopped {}", a["child"].as_str().unwrap_or("")),
                    other => panic!("unexpected tool {other}"),
                };
                let resp = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": false, "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), spawns)
    }

    /// A run in flight at a stopped mf whose box wicket still runs (mf-vgm): a running note, a
    /// claim by the old worker, and a box started through the real feed with its record in store.
    /// Its thread stops just after the record is written, as the old process did.
    fn old_box(f: &crate::testfx::Fx, feed: &'static ci_spawn::Feed, gateway: &str, sha: &str, run: u64, childdir: &Path, script: &str) -> (tempfile::TempDir, std::thread::JoinHandle<()>) {
        old_box_with(f, feed, gateway, sha, run, childdir, script, true)
    }

    /// As `old_box`, with whether the old server stops at its spawn (`true`, as a restart cuts it
    /// off) or after its box posted its exit (`false`, crashing before the job's verdict is saved).
    #[allow(clippy::too_many_arguments)]
    fn old_box_with(f: &crate::testfx::Fx, feed: &'static ci_spawn::Feed, gateway: &str, sha: &str, run: u64, childdir: &Path, script: &str, crash_at_spawn: bool) -> (tempfile::TempDir, std::thread::JoinHandle<()>) {
        // The note names the branch the test put this commit on, as a real branch push's would: a
        // restart checks whether that branch still points at it (mf-hg1.1 condition 6).
        let refs = Command::new("git").arg("--git-dir").arg(&f.bare).args(["for-each-ref", "--points-at", sha, "--format=%(refname)", "refs/heads/"]).output().unwrap();
        let names: Vec<String> = String::from_utf8_lossy(&refs.stdout).lines().map(str::to_string).collect();
        let git_ref = names.iter().find(|r| r.as_str() == "refs/heads/agent/mf-vgm").cloned().or_else(|| names.into_iter().next()).unwrap_or_else(|| "refs/heads/agent/mf-vgm".into());
        let started = chrono::Utc::now().to_rfc3339();
        f.note_on(sha, &git_ref, "running", run, &started);
        let mut note = f.forge.ci_note(&f.bare, sha).unwrap().unwrap();
        note.jobs[0].status = "running".into();
        note.jobs[0].started = Some(started.clone());
        note.worker = Some("old:gone".into());
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let job = crate::hooks::Job { repo: "r".into(), git_ref: git_ref.clone(), sha: sha.into(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        crate::hooks::spool_job(&f.forge.root.dir, &job).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spool_claim(&c, "old:gone", i64::MAX).unwrap().is_some(), "the old worker claimed the run");

        std::fs::create_dir_all(f.forge.root.work_dir()).unwrap();
        let holder = tempfile::Builder::new().prefix("mf-ci-old-").tempdir_in(f.forge.root.work_dir()).unwrap();
        let boxdir = holder.path().join("box");
        std::fs::create_dir_all(boxdir.join("work")).unwrap();
        std::fs::write(boxdir.join("work/file.txt"), "from the checkout\n").unwrap();
        std::fs::write(boxdir.join("job.sh"), script).unwrap();
        // A failed or finished test must not leave its box's script, tee or curl behind: its
        // script is bounded, and when the test's temp dir ($MF_BOX) goes, its session ends.
        std::fs::write(
            boxdir.join("run.sh"),
            "cd \"$MF_BOX/work\" || exit 97\ntimeout -k 2 60 bash \"$MF_BOX/job.sh\" &\np=$!\nsetsid bash -c 'while [ -d \"$1\" ]; do sleep 0.05; done; for pid in $(ps -o pid= --sid \"$2\"); do kill -KILL \"$pid\" 2>/dev/null; done' _ \"$MF_BOX\" \"$$\" &\nw=$!\nwait $p\nc=$?\nkill \"$w\" 2>/dev/null\nexit $c\n",
        )
        .unwrap();
        let log = log_file(&f.forge.root.logs_dir().join("r"), run, Some("ci/test"));
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let (root, gw, feed_port, sha) = (f.forge.root.dir.clone(), gateway.to_string(), feed.port, sha.to_string());
        let _ = childdir;
        if crash_at_spawn {
            ci_spawn::crash_next_spawn(&sha);
        }
        let h = std::thread::spawn(move || {
            let r = SpawnRunner { gateway: gw, feed_port, start_timeout: Duration::from_secs(60), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
            let c = ci_spawn::Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: ci_spawn::Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
            ci_spawn::with_box_job(&root, "r", &git_ref, &sha, run, 1, "ci/test", || {
                let _ = ci_spawn::run(&r, feed, &c, &boxdir, &log, Duration::from_secs(60), None, None);
            });
        });
        (holder, h)
    }

    #[test]
    fn an_old_box_record_updated_after_its_fetch_keeps_fetched() {
        // A restart test reads the old box's row before the box fetches, then updates only the
        // fields it means to change. The fetch can land between that read and the write-back;
        // writing the whole stale record back must not put fetched = 0 over the fetch.
        let f = crate::testfx::fx();
        let dirs = tempfile::tempdir().unwrap();
        let record = crate::store::SpawnBox {
            secret: "s-race".into(),
            worker: "old:gone".into(),
            run_id: "run_old_race".into(),
            name: Some("mf-ci-race".into()),
            fetched: false,
            repo: "r".into(),
            git_ref: "refs/heads/agent/mf-hg1.3-race".into(),
            sha: "b".repeat(40),
            run: 42,
            job: "ci/test".into(),
            log: dirs.path().join("race.log").display().to_string(),
            timeout_s: 60,
            started: 12345,
            dir: dirs.path().join("race-dir").display().to_string(),
            tarball: None,
            result: None,
            out: None,
            job_box: true,
            node: None,
            retry_of: None,
        };
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::spawn_box_add(&c, &record).unwrap();
        let mut stale = record.clone();
        crate::store::spawn_box_fetched(&c, &record.secret).unwrap();
        update_old_box(&f.forge.root.dir, &mut stale, "old:gone", Some(chrono::Utc::now().timestamp() - 3600));
        let row = crate::store::spawn_boxes(&c).unwrap().into_iter().find(|b| b.secret == record.secret).unwrap();
        assert!(row.fetched, "a fetch between the read and the write-back stays fetched: {row:?}");
        assert_eq!((row.worker.as_str(), row.started), ("old:gone", stale.started));
    }

    /// Updates only what an old-box restart test means to change after reading its row: the
    /// worker and optionally the start time. Writing the whole stale record back could put
    /// fetched = false over a payload the box fetched in between (mf-hg1.3 review round 3).
    fn update_old_box(root: &Path, record: &mut crate::store::SpawnBox, worker: &str, started: Option<i64>) {
        record.worker = worker.into();
        if let Some(t) = started {
            record.started = t;
        }
        let c = crate::store::open(root).unwrap();
        let n = c
            .execute(
                "UPDATE spawn_boxes SET worker = ?1, started = ?2 WHERE secret = ?3",
                rusqlite::params![record.worker, record.started, record.secret],
            )
            .unwrap();
        assert_eq!(n, 1, "updated the old box's row for {}", record.secret);
    }

    fn wait_for_record(root: &Path, sha: &str) -> crate::store::SpawnBox {
        wait_for("the old box's record", || {
            let c = crate::store::open(root).ok()?;
            crate::store::spawn_boxes(&c).ok()?.into_iter().find(|b| b.sha == sha)
        })
    }

    #[test]
    fn a_box_still_running_after_a_restart_is_adopted_and_its_job_ends_passed() {
        // mf-vgm: a deploy restarts mf; wicket still runs the job's box, and the new mf serves its
        // feed slot again instead of queuing the run. The box posts its output and exit after the
        // restart, and the job passes on them.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, _run, _done) = crate::ci_spawn::restart_gateway(feed, children.path().to_path_buf());
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit_file("agent/mf-vgm", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let go = children.path().join("go");
        let script = format!("echo before-the-restart > \"$MF_BOX/started\"\nwhile [ ! -e {go} ]; do sleep 0.05; done\necho after-the-restart\nexit 0\n", go = go.display());
        let (holder, old) = old_box(&f, feed, &gw, &sha, 42, children.path(), &script);
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        // The record is the old process's, as a real restart finds it.
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
        wait_for("the old box to fetch its payload and run", || children.path().join("started").exists().then_some(()));
        // The old process's feed state is gone; its port (and wicket's box) is not.
        feed.drop_slot(&record.secret);

        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        // The new mf has its slot now: what the box sends from here reaches it.
        std::fs::write(&go, "").unwrap();
        let note = wait_for("the adopted job's verdict", || {
            let n = f.forge.ci_note(&f.bare, &sha).ok().flatten()?;
            (n.status != "running" && n.status != "queued").then_some(n)
        });
        assert_eq!(note.status, "pass", "{note:?}");
        assert_eq!(note.jobs[0].status, "pass", "{note:?}");
        assert_eq!(note.jobs[0].summary.as_deref(), Some("exit 0"), "{note:?}");
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), note.run, Some("ci/test"))).unwrap();
        assert!(log.contains("after-the-restart"), "the output the box sent after the restart is kept: {log}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "the box's record goes when its job ends");
        assert_eq!(crate::store::spool_waiting(&c).unwrap().len(), 0, "the run's spool row goes, not queued again");
        drop(holder);
    }

    #[test]
    fn an_adopted_box_whose_exit_never_reached_mf_gets_wickets_verdict_or_runs_again() {
        // mf-ykh7: the box is adopted while it runs, and ends with its exit post lost (the old mf
        // answered it and died, or no mf answered). wicket's run_finished is then all mf has.
        use ci_spawn::RestartEnd;
        // (what the box exits with, what wicket says, whether its files arrived, verdict, again?)
        for (code, end, files, want, again) in [
            (0, RestartEnd::Succeeded, true, "exit 0", false),
            (7, RestartEnd::Failed(7), true, "exit 7", false),
            (0, RestartEnd::Killed, true, "exit 0", true),
            (0, RestartEnd::Succeeded, false, "exit 0", true),
        ] {
            let case = format!("{end:?}, files {files}");
            let f = crate::testfx::fx();
            let feed = ci_spawn::Feed::shared(0).unwrap();
            feed.offer_to_children("http://test/mcp").ok();
            let children = tempfile::tempdir().unwrap();
            let (gw, _run, _done) = crate::ci_spawn::restart_gateway_ending(feed, children.path().to_path_buf(), end);
            std::fs::write(
                &f.forge.root.config,
                format!(
                    "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                    feed.port
                ),
            )
            .unwrap();
            let sha = f.commit_file("agent/mf-ykh7", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
            let go = children.path().join("go");
            let script = format!("echo started > \"$MF_BOX/started\"\nwhile [ ! -e {go} ]; do sleep 0.05; done\nexit {code}\n", go = go.display());
            std::fs::write(children.path().join(".lose-exit"), "").unwrap();
            let (holder, old) = old_box(&f, feed, &gw, &sha, 42, children.path(), &script);
            assert!(old.join().is_err(), "the old worker stopped after spawning its box");
            let mut record = wait_for_record(&f.forge.root.dir, &sha);
            update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
            wait_for("the old box to fetch its payload and run", || children.path().join("started").exists().then_some(()));
            if !files {
                // A result its record names and that never arrived.
                let c = crate::store::open(&f.forge.root.dir).unwrap();
                c.execute("UPDATE spawn_boxes SET result = ?1 WHERE secret = ?2", rusqlite::params![children.path().join("never.tar").display().to_string(), record.secret]).unwrap();
            }
            feed.drop_slot(&record.secret);
            let forge = Arc::new(Forge::new(f.forge.root.clone()));
            recover(&forge, chrono::Utc::now());
            std::fs::write(&go, "").unwrap();
            let note = wait_for("the adopted job's verdict", || {
                let n = f.forge.ci_note(&f.bare, &sha).ok().flatten()?;
                (n.status != "running" && n.status != "queued").then_some(n)
            });
            let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), note.run, Some("ci/test"))).unwrap();
            let status = if want == "exit 0" { "pass" } else { "fail" };
            assert_eq!((note.run, note.status.as_str(), note.jobs[0].summary.as_deref()), (42, status, Some(want)), "{case}: {log}");
            assert_eq!(log.matches("microforge: retried").count(), usize::from(again), "{case}: {log}");
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "{case}: the box's record goes");
            drop(holder);
        }
    }

    #[test]
    fn a_restart_in_the_middle_of_a_job_adopts_its_one_box_and_keeps_its_output() {
        // mf-hg1.1 case A: a deploy restarts mf in the middle of a job whose box is still running.
        // The new mf adopts that box, keeps run 42 and starts no second box; output from before and
        // after the restart is in the job's log and the job gets its verdict.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, spawns) = multi_restart_gateway(feed, children.path().to_path_buf());
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit_file("agent/mf-hg11-a", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let go = children.path().join("go");
        let script = format!("echo before-the-restart > \"$MF_BOX/started\"\necho before-the-restart\nwhile [ ! -e {go} ]; do sleep 0.05; done\necho after-the-restart\nexit 0\n", go = go.display());
        let (holder, old) = old_box(&f, feed, &gw, &sha, 42, children.path(), &script);
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
        wait_for("the old box to fetch its payload and run", || children.path().join("box0/started").exists().then_some(()));
        feed.drop_slot(&record.secret);
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        std::fs::write(&go, "").unwrap();
        let note = wait_for("the adopted job's verdict", || {
            let n = f.forge.ci_note(&f.bare, &sha).ok().flatten()?;
            (n.status != "running" && n.status != "queued").then_some(n)
        });
        assert_eq!((note.status.as_str(), note.run, note.jobs[0].status.as_str()), ("pass", 42, "pass"), "{note:?}");
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), note.run, Some("ci/test"))).unwrap();
        assert!(log.contains("before-the-restart") && log.contains("after-the-restart"), "{log}");
        assert_eq!(spawns.lock().unwrap().len(), 1, "one box asked for, none started beside the adopted one");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "the adopted box's record goes when its job ends");
        assert_eq!(crate::store::spool_waiting(&c).unwrap().len(), 0, "the run's spool row goes, not queued again");
        drop(holder);
    }

    #[test]
    fn a_box_that_ended_before_the_restart_with_its_exit_reported_gives_the_job_its_verdict() {
        // The old mf accepted the feed's exit 0, then stopped before writing the note. The feed
        // remains authoritative on restart, even if wicket's report would say exit 7.
        let (f, holder, children, record, sha, _feed) = ended_box_case_when("echo ended-before-the-restart\nexit 0\n", ci_spawn::RestartEnd::Failed(7), "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n", true);
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let note = wait_for_ended_note(&f, &sha);
        assert_eq!((note.status.as_str(), note.run, note.jobs[0].status.as_str()), ("pass", 42, "pass"), "{note:?}");
        assert_eq!(note.jobs[0].summary.as_deref(), Some("exit 0"), "{note:?}");
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), note.run, Some("ci/test"))).unwrap();
        assert!(log.contains("ended-before-the-restart"), "{log}");
        assert!(log.contains(&record.run_id) && log.contains("exit 0") && log.contains("the previous server's record"), "{log}");
        assert_eq!(std::fs::read_to_string(children.path().join(".spawn-count")).unwrap(), "spawn\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "the ended box's record goes");
        assert_eq!(crate::store::spool_waiting(&c).unwrap().len(), 0, "the run's spool row goes, not queued again");
        drop(holder);
    }

    #[test]
    fn a_box_that_ended_while_mf_was_away_gives_the_job_its_verdict_from_wickets_exit() {
        // The old mf was already gone when its box ended (exit 0 in wicket's real children
        // record: state succeeded, exit a JSON string).
        let (f, holder, _children, _record, sha, _feed) = ended_box_case("echo ended-while-away\nexit 0\n", ci_spawn::RestartEnd::Succeeded, "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let note = wait_for_ended_note(&f, &sha);
        assert_eq!((note.status.as_str(), note.run, note.jobs[0].status.as_str()), ("pass", 42, "pass"), "{note:?}");
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), 42, Some("ci/test"))).unwrap();
        assert!(log.contains("ended-while-away") && log.contains("ended while mf was away") && log.contains("wicket's children report"), "{log}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty() && crate::store::spool_waiting(&c).unwrap().is_empty());
        drop(holder);
    }

    #[test]
    fn a_restart_after_consuming_the_box_end_can_finish_the_same_job() {
        let (f, holder, children, b, sha, _feed) = ended_box_message_case(
            "exit 0\n", ci_spawn::RestartEnd::Succeeded,
            "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'false'\n", ci_spawn::AwaitReply::Real,
        );
        let out = end_test_upload(&f, holder.path(), &b);
        // The first server consumed the one-shot message, but has not touched the files.
        let (first, _) = adopt_boxes(&f.forge, &[]);
        assert_eq!(first.len(), 1);
        assert!(first[0].resume.ends.contains_key("ci/test"));
        assert!(out.is_file());
        drop(first);
        assert_kept_box_end(&f, &sha, &b.log);
        assert_eq!(std::fs::read_to_string(children.path().join(".spawn-count")).unwrap(), "spawn\n");
    }

    #[test]
    fn a_restart_after_keeping_the_box_files_can_finish_the_same_job() {
        let (f, holder, children, b, sha, _feed) = ended_box_case(
            "exit 0\n", ci_spawn::RestartEnd::Succeeded,
            "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'false'\n",
        );
        let upload = end_test_upload(&f, holder.path(), &b);
        let (mut first, _) = adopt_boxes(&f.forge, &[]);
        assert_eq!(first.len(), 1);
        let a = first.pop().unwrap();
        let stop = Path::new(&b.log).with_extension("stop-after-files");
        std::fs::write(&stop, "").unwrap();
        let job = Job { repo: a.repo, git_ref: a.resume.note.git_ref.clone(), sha: sha.clone(), pushed_by: "mf".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        let run = plan_run(&f.forge, &job, a.resume.spool, Some(a.resume), Box::new(|| {})).unwrap().unwrap();
        run.start();
        wait_for("the server to stop after keeping the job's files", || (!stop.exists()).then_some(()));
        assert_eq!(std::fs::read_to_string(out_dir(Path::new(&b.log)).join("result.txt")).unwrap(), "kept\n");
        assert_eq!(f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().jobs[0].status, "running");
        drop(run);
        // Reconstruct from the upload, even if the previous extraction left scratch behind.
        std::fs::write(upload.with_extension("unpacked").join("incomplete"), "").unwrap();
        assert_kept_box_end(&f, &sha, &b.log);
        assert_eq!(std::fs::read_to_string(children.path().join(".spawn-count")).unwrap(), "spawn\n");
    }

    #[test]
    fn a_restart_after_immediate_publication_does_not_upload_again() {
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let (gateway, asks) = ci_spawn::box_gateway(feed, f.d.path().join("boxes-publish"), [whole_box("local"), whole_box("local")]);
        std::fs::write(&f.forge.root.config, format!(
            "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gateway}\"\nfeed_port = {}\nstart_timeout_s = 60\n", feed.port,
        )).unwrap();
        // The unsigned package publishes immediately because the next job needs this one.
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: echo published-by-original-box > file.txt\n    publish:\n      package: p\n      version: ${MF_SHA}\n      files: [file.txt]\n  next:\n    needs: [test]\n    runs-on: default\n    steps:\n      - run: 'true'\n";
        let base = f.commit_file("main", None, ".mf/workflows/ci.yml", workflow);
        let sha = f.commit_file("main", None, "change.txt", "trigger\n");
        git::update_ref(&f.bare, &crate::ci_publish::base_ref(&sha), &base, git::ZERO, "test").unwrap();
        let job = Job { repo: "r".into(), git_ref: MAIN.into(), sha: sha.clone(), pushed_by: "mf".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        let run = plan_run(&f.forge, &job, None, None, Box::new(|| {})).unwrap().unwrap();
        let number = run.run;
        let log = log_file(&run.logs, number, Some("ci/test"));
        let stop = log.with_extension("stop-after-files");
        std::fs::write(&stop, "").unwrap();
        run.start();
        wait_for("the server to stop after publishing the job's files", || (!stop.exists()).then_some(()));
        let package = f.forge.package_version("r", "p", &sha).unwrap();
        assert!(!package.unfinished);
        assert_eq!(package.run, Some(number));
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(note.jobs.iter().find(|j| j.job == "ci/test").unwrap().status, "running");
        assert_eq!(asks.lock().unwrap().len(), 1);
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
        drop(run);

        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        let (mut adopted, _) = adopt_boxes(&forge, &[]);
        assert_eq!(adopted.len(), 1);
        let a = adopted.pop().unwrap();
        assert!(a.resume.ends.contains_key("ci/test"));
        resume_run(&forge, &a.repo, &sha, a.resume).unwrap();
        let note = wait_for_ended_note(&f, &sha);
        assert_eq!((note.run, note.status.as_str()), (number, "pass"), "{note:?}");
        assert_eq!(asks.lock().unwrap().len(), 2, "only the dependent job gets another box");
        let package = f.forge.package_version("r", "p", &sha).unwrap();
        assert_eq!(package.files.len(), 1);
        assert_eq!(package.run, Some(number));
        let log = std::fs::read_to_string(log).unwrap();
        assert_eq!(log.matches(&format!("published p {sha}: file.txt")).count(), 1, "{log}");
        assert!(crate::store::spawn_boxes(&crate::store::open(&f.forge.root.dir).unwrap()).unwrap().is_empty());
    }

    // The fixture runs a script directly, without the BOOT job script's $MF_OUT step.
    fn end_test_upload(f: &crate::testfx::Fx, dir: &Path, b: &crate::store::SpawnBox) -> PathBuf {
        let out = dir.join("out.tar");
        std::fs::write(dir.join("result.txt"), "kept\n").unwrap();
        assert!(Command::new("tar").arg("-cf").arg(&out).arg("-C").arg(dir).arg("result.txt").status().unwrap().success());
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(c.execute("UPDATE spawn_boxes SET out = ?1 WHERE secret = ?2", rusqlite::params![out.to_str(), b.secret]).unwrap(), 1);
        out
    }

    fn assert_kept_box_end(f: &crate::testfx::Fx, sha: &str, log: &str) {
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        let (mut second, _) = adopt_boxes(&forge, &[]);
        assert_eq!(second.len(), 1, "restart must adopt the completed job, not queue another box");
        let a = second.pop().unwrap();
        assert!(a.resume.ends.contains_key("ci/test"));
        resume_run(&forge, &a.repo, sha, a.resume).unwrap();
        let note = wait_for_ended_note(f, sha);
        assert_eq!((note.run, note.status.as_str(), note.jobs[0].summary.as_deref()), (42, "pass", Some("exit 0")), "{note:?}");
        assert_eq!(std::fs::read_to_string(out_dir(Path::new(log)).join("result.txt")).unwrap(), "kept\n");
    }

    #[test]
    fn a_box_that_ended_before_the_restart_gets_its_verdict_from_the_held_run_finished_message() {
        // Oval's wicket answer: children does not list a box that ended before the new run. The
        // held run_finished message names it, and the restart passes run 42 without a second box.
        let (f, holder, _children, record, sha, _feed) = ended_box_message_case("echo held-message-ended\nexit 0\n", ci_spawn::RestartEnd::Succeeded, "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n", ci_spawn::AwaitReply::Real);
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let note = wait_for_ended_note(&f, &sha);
        assert_eq!((note.status.as_str(), note.run, note.jobs[0].status.as_str()), ("pass", 42, "pass"), "{note:?}");
        assert_eq!(note.jobs[0].summary.as_deref(), Some("exit 0"), "{note:?}");
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), 42, Some("ci/test"))).unwrap();
        assert!(log.contains("held-message-ended"), "{log}");
        assert!(log.contains("ended while mf was away") && log.contains(&record.run_id) && log.contains("exit 0") && log.contains("wicket's held run_finished message"), "{log}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "the ended box's record goes");
        assert!(crate::store::spool_waiting(&c).unwrap().is_empty(), "not repeated or queued again");
        drop(holder);
    }

    #[test]
    fn a_box_that_ended_before_the_restart_with_neither_children_nor_message_is_repeated_once() {
        let (f, holder, _children, _record, sha, _feed) = ended_box_message_case("echo no-word-of-its-end\nexit 0\n", ci_spawn::RestartEnd::Succeeded, "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n", ci_spawn::AwaitReply::None);
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let note = wait_for_ended_note(&f, &sha);
        assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("queued", "queued"), "{note:?}");
        assert_eq!(note.summary.as_deref(), Some(REQUEUED), "{note:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "old record stopped and forgotten");
        assert!(crate::store::spool_waiting(&c).unwrap().iter().any(|j| j.sha == sha), "repeated once in the spool");
        drop(holder);
    }

    #[test]
    fn a_held_run_finished_for_a_killed_memory_timeout_or_stopped_box_repeats_the_job() {
        // Only an exit-7 run_finished was seen from a real wicket; the kill, memory, timeout and
        // stopped message bodies here are assumed from the children record shapes (not observed).
        for end in [ci_spawn::RestartEnd::Killed, ci_spawn::RestartEnd::OutOfMemory, ci_spawn::RestartEnd::TimedOut, ci_spawn::RestartEnd::Stopped] {
            let (f, holder, _children, _record, sha, _feed) = ended_box_message_case("echo not-a-job-verdict\nexit 0\n", end, "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n", ci_spawn::AwaitReply::Real);
            let forge = Arc::new(Forge::new(f.forge.root.clone()));
            recover(&forge, chrono::Utc::now());
            let note = wait_for_ended_note(&f, &sha);
            assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("queued", "queued"), "{end:?}: {note:?}");
            assert_eq!(note.summary.as_deref(), Some(REQUEUED), "{end:?}: {note:?}");
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            assert!(crate::store::spool_waiting(&c).unwrap().iter().any(|j| j.sha == sha), "{end:?}: run is queued again");
            assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "{end:?}: old record stopped and forgotten");
            drop(holder);
        }
    }

    #[test]
    fn a_held_end_settles_an_unknown_run_box_when_children_fails_or_is_incomplete() {
        // mf-hg1.1 review round 5 A: children can't say an ended box isn't running when its answer
        // fails or is partial. The held run_finished under its name decides it first: a proved
        // exit with whole files is the verdict, not a running box waiting for its timeout.
        for (case, fail, end, status, summary) in [
            ("children fails, failed 7", true, ci_spawn::RestartEnd::Failed(7), "fail", "exit 7"),
            ("children fails, succeeded", true, ci_spawn::RestartEnd::Succeeded, "pass", "exit 0"),
            ("children incomplete, failed 7", false, ci_spawn::RestartEnd::Failed(7), "fail", "exit 7"),
            ("children incomplete, succeeded", false, ci_spawn::RestartEnd::Succeeded, "pass", "exit 0"),
        ] {
            let (f, holder, _children, _record, sha, _feed, gw) = held_end_box_case(format!("echo held-verdict {case}\nexit 0\n"), fail);
            *gw.deliver.lock().unwrap() = Some(ci_spawn::real_end_message(&gw.run, &gw.name, end));
            let forge = Arc::new(Forge::new(f.forge.root.clone()));
            recover(&forge, chrono::Utc::now());
            let note = wait_for_ended_note(&f, &sha);
            assert_eq!((note.status.as_str(), note.run, note.jobs[0].status.as_str()), (status, 42, status), "{case}: {note:?}");
            assert_eq!(note.jobs[0].summary.as_deref(), Some(summary), "{case}: {note:?}");
            let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), 42, Some("ci/test"))).unwrap();
            assert!(log.contains("held-verdict") && log.contains("wicket's held run_finished message"), "{case}: {log}");
            assert_eq!(gw.spawns.lock().unwrap().len(), 1, "{case}: no second box started");
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "{case}: ended box's row goes");
            assert_eq!(crate::store::spool_waiting(&c).unwrap().len(), 0, "{case}: run not queued again");
            let repo = f.forge.repo("r").unwrap();
            assert_eq!(crate::git::note_list(&repo, crate::base::CI_NOTES).unwrap().len(), 1, "{case}: one CI note");
            assert!(ci_spawn::take_ended_message(&gw.run).is_none(), "{case}: its end was judged once");
            drop(holder);
        }
    }

    #[test]
    fn an_unproved_or_unkept_held_end_starts_an_unknown_run_job_again_once() {
        // mf-hg1.1 review round 5 A/test 3: a held end still means the box ended even when it
        // gives no verdict (97) or its files weren't kept (missing $MF_OUT). It is not adopted as
        // running: the old box is stopped and the job starts again once, not beside it.
        for (case, end, missing_out) in [
            ("exit 97", ci_spawn::RestartEnd::Failed(97), false),
            ("missing $MF_OUT", ci_spawn::RestartEnd::Succeeded, true),
        ] {
            let (f, holder, children, record, sha, _feed, gw) = held_end_box_case(format!("echo held-repeated {case}\nexit 0\n"), true);
            *gw.deliver.lock().unwrap() = Some(ci_spawn::real_end_message(&gw.run, &gw.name, end));
            if missing_out {
                let c = crate::store::open(&f.forge.root.dir).unwrap();
                let out = children.path().join("missing-out.tar");
                c.execute("UPDATE spawn_boxes SET out = ?1 WHERE secret = ?2", rusqlite::params![out.display().to_string(), record.secret]).unwrap();
                drop(c);
            }
            let forge = Arc::new(Forge::new(f.forge.root.clone()));
            recover(&forge, chrono::Utc::now());
            let note = wait_for_ended_note(&f, &sha);
            assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("queued", "queued"), "{case}: {note:?}");
            assert_eq!(note.summary.as_deref(), Some(REQUEUED), "{case}: {note:?}");
            assert_ne!(note.worker.as_deref(), Some(me()), "{case}: not adopted");
            assert_eq!(gw.spawns.lock().unwrap().len(), 1, "{case}: no second box started during recovery");
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "{case}: old box row stopped and forgotten");
            let waiting: Vec<_> = crate::store::spool_waiting(&c).unwrap().into_iter().filter(|j| j.sha == sha).collect();
            assert_eq!(waiting.len(), 1, "{case}: the job starts again exactly once");
            assert!(ci_spawn::take_ended_message(&gw.run).is_none(), "{case}: the held end was consumed, not left to end a later box");
            drop(holder);
        }
    }

    #[test]
    fn a_message_read_after_an_unknown_run_box_is_adopted_teaches_its_watch_the_run() {
        // mf-hg1.1 review round 5 B/test 5: an unknown-run box is adopted while children can't
        // prove it running (incomplete); its run_finished arrives only after adoption. Its
        // watch finds the end by the sender name, learns the run from it and goes the ordinary way.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let gw = held_problem_gateway(feed, children.path().to_path_buf(), true);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                gw.url, feed.port
            ),
        )
        .unwrap();
        let sha = f.commit_file("agent/mf-hg1.1-late-msg", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let go = children.path().join("go");
        let script = format!("echo before-late-message > \"$MF_BOX/started\"\necho before-late-message\nwhile [ ! -e {go} ]; do sleep 0.05; done\necho after-late-message\nexit 0\n", go = go.display());
        let (holder, old) = old_box_with(&f, feed, &gw.url, &sha, 42, children.path(), &script, true);
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("UPDATE spawn_boxes SET run_id = '', name = ?1 WHERE secret = ?2", rusqlite::params![gw.name, record.secret]).unwrap();
        drop(c);
        wait_for("the old box to fetch its payload and run", || children.path().join("box0/started").exists().then_some(()));
        feed.drop_slot(&record.secret);
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let log_path = log_file(&f.forge.root.logs_dir().join("r"), 42, Some("ci/test"));
        wait_for("the unknown-run box to be adopted", || std::fs::read_to_string(&log_path).ok()?.contains(&format!("adopted its job's box {} after a restart", gw.name)).then_some(()));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let rows = crate::store::spawn_boxes(&c).unwrap();
        assert_eq!(rows.len(), 1, "the unknown-run box is adopted, no second box");
        assert_eq!(rows[0].run_id, "", "its run was unknown when adopted");
        drop(c);
        assert_eq!(gw.spawns.lock().unwrap().len(), 1, "only the old box was spawned");
        // The message comes only now, after the adoption.
        *gw.deliver.lock().unwrap() = Some(ci_spawn::real_end_message(&gw.run, &gw.name, ci_spawn::RestartEnd::Succeeded));
        wait_for("the adopted box's watch to learn its run from the message", || {
            let c = crate::store::open(&f.forge.root.dir).ok()?;
            let rows = crate::store::spawn_boxes(&c).ok()?;
            rows.iter().find(|b| b.secret == record.secret && b.run_id == gw.run).map(|_| ())
        });
        std::fs::write(&go, "").unwrap();
        let note = wait_for_ended_note(&f, &sha);
        assert_eq!((note.status.as_str(), note.run, note.jobs[0].status.as_str()), ("pass", 42, "pass"), "{note:?}");
        assert_eq!(note.jobs[0].summary.as_deref(), Some("exit 0"), "{note:?}");
        let log = std::fs::read_to_string(&log_path).unwrap();
        assert!(log.contains("before-late-message") && log.contains("after-late-message"), "{log}");
        assert_eq!(gw.spawns.lock().unwrap().len(), 1, "still no second box");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty() && crate::store::spool_waiting(&c).unwrap().is_empty());
        drop(holder);
    }

    #[test]
    fn await_message_hanging_or_failing_does_not_hold_up_a_restart() {
        for reply in [ci_spawn::AwaitReply::Hang, ci_spawn::AwaitReply::Fail] {
            let (f, holder, _children, _record, sha, _feed) = ended_box_message_case("echo no-message-answer\nexit 0\n", ci_spawn::RestartEnd::Succeeded, "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n", reply);
            let forge = Arc::new(Forge::new(f.forge.root.clone()));
            let began = Instant::now();
            recover(&forge, chrono::Utc::now());
            // The test drain gives up after 3 s (ci_spawn::START_END_BOUND), while the hanging
            // gateway answers only after 30 s: 8 s leaves about 4 s to spare and still fails if
            // recover waits for the hanging reply.
            assert!(began.elapsed() < Duration::from_secs(8), "{reply:?}: recover took {:?}", began.elapsed());
            let note = wait_for_ended_note(&f, &sha);
            assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("queued", "queued"), "{reply:?}: {note:?}");
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            assert!(crate::store::spool_waiting(&c).unwrap().iter().any(|j| j.sha == sha), "{reply:?}: went on with what was known and queued the run once");
            drop(holder);
        }
    }

    #[test]
    fn a_box_without_its_recorded_run_id_is_judged_from_the_sender_name() {
        let (f, holder, _children, record, sha, _feed) = ended_box_message_case("echo named-message-verdict\nexit 0\n", ci_spawn::RestartEnd::Succeeded, "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n", ci_spawn::AwaitReply::Real);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(!record.run_id.is_empty());
        c.execute("UPDATE spawn_boxes SET run_id = '', name = ?1 WHERE secret = ?2", rusqlite::params![format!("mf-ci-{}", record.run_id), record.secret]).unwrap();
        drop(c);
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let note = wait_for_ended_note(&f, &sha);
        assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("pass", "pass"), "{note:?}");
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), 42, Some("ci/test"))).unwrap();
        assert!(log.contains(&record.run_id) && log.contains("wicket's held run_finished message"), "{log}");
        drop(holder);
    }

    #[test]
    fn a_main_publishing_box_still_running_finishes_after_a_restart_and_main_moving_on() {
        // mf-hg1.1 review MUST 2: a restart does not apply the live sweep's main rule itself. A
        // main run with a publishing box still running is adopted as today; main has moved on and
        // the live sweep lets the publishing job finish (a finished box's verdict is true and does
        // no harm). Its held files publish when the run passes, and no second box starts.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, spawns) = multi_restart_gateway(feed, children.path().to_path_buf());
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let workflow = "on:\n  push:\n    branches: [main]\njobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n    publish:\n      package: p\n      version: ${MF_SHA}\n      files: [file.txt]\n";
        let before = f.commit_file("main", None, ".mf/workflows/ci.yml", workflow);
        let older = f.commit_file("main", None, "older.txt", "older");
        git::update_ref(&f.bare, &crate::ci_publish::base_ref(&older), &before, git::ZERO, "test").unwrap();
        let go = children.path().join("go");
        let script = format!("echo main-publish-started\necho started > \"$MF_BOX/started\"\nwhile [ ! -e {go} ]; do sleep 0.05; done\necho main-publish-finished\nexit 0\n", go = go.display());
        let (holder, old) = old_box(&f, feed, &gw, &older, 42, children.path(), &script);
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &older);
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
        wait_for("the old publishing box to fetch its payload and run", || children.path().join("box0/started").exists().then_some(()));
        assert_eq!(f.forge.ci_note(&f.bare, &older).unwrap().unwrap().git_ref, MAIN);
        // What the publishing box sends are its files: keep the tar its record names (the old
        // helper runs the script itself, so the box's upload path is set here as execute's would).
        let src = children.path().join("publish-src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("file.txt"), "published-from-main\n").unwrap();
        let sent = children.path().join("publish.tar");
        let tar = Command::new("tar").arg("-cf").arg(&sent).arg("-C").arg(&src).arg("file.txt").output().unwrap();
        assert!(tar.status.success(), "{}", String::from_utf8_lossy(&tar.stderr));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("UPDATE spawn_boxes SET result = ?1 WHERE secret = ?2", rusqlite::params![sent.display().to_string(), record.secret]).unwrap();
        drop(c);
        // Main moves on: its new head runs the same job, so the live sweep would cover it.
        let head = f.commit_file("main", None, "head.txt", "head");
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap(), Some(head));
        feed.drop_slot(&record.secret);
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        wait_for("the main run to be taken over", || f.forge.ci_note(&f.bare, &older).ok().flatten().filter(|n| n.worker.as_deref() == Some(me()) && n.status == "running").map(|_| ()));
        assert_eq!(cancel_unneeded(&forge), 0, "the live sweep lets a running publishing job on main finish");
        assert_eq!(spawns.lock().unwrap().len(), 1, "no box started beside the adopted one: {:?}", *spawns.lock().unwrap());
        std::fs::write(&go, "").unwrap();
        let done = wait_for("the adopted publishing job's verdict", || {
            let n = f.forge.ci_note(&f.bare, &older).ok().flatten()?;
            (n.status != "running" && n.status != "queued").then_some(n)
        });
        assert_eq!((done.status.as_str(), done.jobs[0].status.as_str()), ("pass", "pass"), "{done:?}");
        assert_eq!(spawns.lock().unwrap().len(), 1, "still one box in all");
        let (mut r, size) = f.forge.package_file("r", "p", &older, "file.txt").unwrap();
        let mut got = String::new();
        std::io::Read::read_to_string(&mut r, &mut got).unwrap();
        assert_eq!((got.as_str(), size), ("published-from-main\n", "published-from-main\n".len() as u64), "the files are published after the pass");
        assert!(!held_dir(&f.forge, "r", &older).exists(), "nothing stays held");
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), 42, Some("ci/test"))).unwrap();
        assert!(log.contains("main-publish-started") && log.contains("main-publish-finished"), "{log}");
        drop(holder);
    }

    /// A run whose box ran to its end before the restart, with `report` as wicket's `children`
    /// now gives the box: the old worker stopped at its spawn, the real bootstrap ran the script,
    /// and the old feed's slot is gone as it is after a restart.
    fn ended_box_case(script: &str, report: ci_spawn::RestartEnd, workflow: &str) -> (crate::testfx::Fx, tempfile::TempDir, tempfile::TempDir, crate::store::SpawnBox, String, &'static ci_spawn::Feed) {
        ended_box_case_when(script, report, workflow, false)
    }

    /// `crash_at_exit`: the old mf was up when its box ended and died before saving its verdict.
    fn ended_box_case_when(script: &str, report: ci_spawn::RestartEnd, workflow: &str, crash_at_exit: bool) -> (crate::testfx::Fx, tempfile::TempDir, tempfile::TempDir, crate::store::SpawnBox, String, &'static ci_spawn::Feed) {
        ended_box_case_in(crate::testfx::fx(), script, report, workflow, crash_at_exit)
    }

    /// As `ended_box_case_when`, with what `f` already has.
    fn ended_box_case_in(f: crate::testfx::Fx, script: &str, report: ci_spawn::RestartEnd, workflow: &str, crash_at_exit: bool) -> (crate::testfx::Fx, tempfile::TempDir, tempfile::TempDir, crate::store::SpawnBox, String, &'static ci_spawn::Feed) {
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, _run, done) = ci_spawn::restart_gateway_ending(feed, children.path().to_path_buf(), report);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit_file("agent/mf-vgm", Some("main"), ".mf/workflows/ci.yml", workflow);
        if crash_at_exit {
            ci_spawn::crash_next_exit(&sha);
        } else {
            // The test's old runner stopped, but the in-process HTTP fixture is still up.
            std::fs::write(children.path().join(".lose-exit"), "").unwrap();
        }
        let (holder, old) = old_box_with(&f, feed, &gw, &sha, 42, children.path(), script, !crash_at_exit);
        assert!(old.join().is_err(), "the old worker stopped after its box's spawn or exit");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
        wait_for("the old box's process to end", || done.load(std::sync::atomic::Ordering::SeqCst).then_some(()));
        feed.drop_slot(&record.secret);
        (f, holder, children, record, sha, feed)
    }

    fn ended_box_message_case(script: &str, end: ci_spawn::RestartEnd, workflow: &str, reply: ci_spawn::AwaitReply) -> (crate::testfx::Fx, tempfile::TempDir, tempfile::TempDir, crate::store::SpawnBox, String, &'static ci_spawn::Feed) {
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, _run, done) = match reply {
            ci_spawn::AwaitReply::Real => ci_spawn::restart_gateway_message_only(feed, children.path().to_path_buf(), end),
            r => ci_spawn::restart_gateway_message_problem(feed, children.path().to_path_buf(), end, r),
        };
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit_file("agent/mf-vgm", Some("main"), ".mf/workflows/ci.yml", workflow);
        // The test's old runner stopped, but the in-process HTTP fixture is still up.
        std::fs::write(children.path().join(".lose-exit"), "").unwrap();
        let (holder, old) = old_box_with(&f, feed, &gw, &sha, 42, children.path(), script, true);
        assert!(old.join().is_err(), "the old worker stopped after its box's spawn");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
        wait_for("the old box's process to end", || done.load(std::sync::atomic::Ordering::SeqCst).then_some(()));
        feed.drop_slot(&record.secret);
        (f, holder, children, record, sha, feed)
    }

    struct HeldProblemGateway {
        url: String,
        run: String,
        name: String,
        done: Arc<std::sync::atomic::AtomicBool>,
        spawns: Arc<Mutex<Vec<String>>>,
        deliver: Arc<Mutex<Option<String>>>,
    }

    /// A gateway whose `children` always fails or is an incomplete list that never names the
    /// box, and whose `await_message` gives a message only when the test sets `deliver`. `spawn`
    /// counts boxes and runs the real bootstrap here. For a restart's adoption and late messages.
    fn held_problem_gateway(feed: &ci_spawn::Feed, base: PathBuf, children_fail: bool) -> HeldProblemGateway {
        use std::sync::atomic::{AtomicBool, Ordering};
        let feed_port = feed.port;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let run = format!("run_01heldproblem{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0));
        let name = format!("mf-ci-h-{}", &run[run.len().saturating_sub(16)..]);
        let done = Arc::new(AtomicBool::new(false));
        let spawns: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let deliver: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let (r, d, sp, dl) = (run.clone(), done.clone(), spawns.clone(), deliver.clone());
        std::thread::spawn(move || {
            let mut i = 0usize;
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                let _ = std::io::Read::read_to_string(req.as_reader(), &mut body);
                let v: serde_json::Value = match serde_json::from_str(&body) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                let a = &v["params"]["arguments"];
                let (text, is_error) = match v["params"]["name"].as_str().unwrap_or("") {
                    "spawn" => {
                        let cmd: Vec<String> = a["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                        let mut args = cmd[3..].to_vec();
                        let dir = base.join(format!("box{i}"));
                        i += 1;
                        std::fs::create_dir_all(&dir).unwrap();
                        args[4] = dir.display().to_string();
                        sp.lock().unwrap().push(r.clone());
                        let boot = if std::fs::remove_file(base.join(".lose-exit")).is_ok() { boot_without_exit() } else { ci_spawn::BOOT.into() };
                        let mut child = Command::new("bash").arg("-c").arg(boot).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                        let d = d.clone();
                        std::thread::spawn(move || {
                            child.wait().unwrap();
                            d.store(true, Ordering::SeqCst);
                        });
                        (format!("started {r} on node local"), false)
                    }
                    "connect" => (format!("linked: parent at 127.0.0.1:{feed_port}"), false),
                    "expose" => (format!("exposed {}", a["port"]), false),
                    "children" if children_fail => ("the control host is unreachable".to_string(), true),
                    "children" => (r#"[{"state":"running"}]"#.to_string(), false),
                    "await_message" => {
                        if let Some(m) = dl.lock().unwrap().take() {
                            (m, false)
                        } else {
                            std::thread::sleep(Duration::from_millis(30));
                            ("no message".to_string(), false)
                        }
                    }
                    "stop_child" => (format!("stopped {}", a["child"].as_str().unwrap_or("")), false),
                    other => panic!("unexpected tool {other}"),
                };
                let resp = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": is_error, "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        HeldProblemGateway { url: format!("http://127.0.0.1:{port}/mcp"), run, name, done, spawns, deliver }
    }

    /// Runs a real box of an old mf through `held_problem_gateway`, lets it end, drops the old
    /// feed's slot and leaves its row with run_id unknown and the gateway's unique sender name,
    /// as a restart finds a fetched box recorded before its run was known.
    #[allow(clippy::type_complexity)]
    fn held_end_box_case(script: String, children_fail: bool) -> (crate::testfx::Fx, tempfile::TempDir, tempfile::TempDir, crate::store::SpawnBox, String, &'static ci_spawn::Feed, HeldProblemGateway) {
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let gw = held_problem_gateway(feed, children.path().to_path_buf(), children_fail);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                gw.url, feed.port
            ),
        )
        .unwrap();
        let sha = f.commit_file("agent/mf-hg1.1-held-end", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        std::fs::write(children.path().join(".lose-exit"), "").unwrap();
        let (holder, old) = old_box_with(&f, feed, &gw.url, &sha, 42, children.path(), &script, true);
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
        wait_for("the old box's process to end", || gw.done.load(std::sync::atomic::Ordering::SeqCst).then_some(()));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("UPDATE spawn_boxes SET run_id = '', name = ?1 WHERE secret = ?2", rusqlite::params![gw.name, record.secret]).unwrap();
        drop(c);
        feed.drop_slot(&record.secret);
        (f, holder, children, record, sha, feed, gw)
    }

    fn wait_for_ended_note(f: &crate::testfx::Fx, sha: &str) -> crate::base::CiNote {
        wait_for("the ended box's run to settle", || {
            let n = f.forge.ci_note(&f.bare, sha).ok().flatten()?;
            let terminal = matches!(n.status.as_str(), "pass" | "fail" | "error" | "timeout" | "stopped");
            let requeued = n.status == "queued" && n.summary.as_deref() == Some(REQUEUED);
            (terminal || requeued).then_some(n)
        })
    }

    /// A gateway for mf-4pra: a recorded job box that never fetched its payload and ended with
    /// exit 97 (wicket's bootstrap). Its `children` answer has today's wicket shape: state and
    /// status text `failed (exit status: 97)`, exit a JSON string with no code, ended_at set and no
    /// node. `case` places the box's run_finished message relative to the adopted slot's setup:
    /// "before" (held before the restart), "during" (arrives just as the slot is made) or "after"
    /// (lost, as wicket refused pre-restart ends, so only children and the probe can say it ended).
    fn unfetched_exit_97_gateway(feed: &ci_spawn::Feed, case: &'static str) -> (String, String, String) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let feed_port = feed.port;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let run = format!("run_01unfetched4pra{n}");
        let name = format!("mf-ci-unfetched-{n}");
        let r = run.clone();
        let nm = name.clone();
        let sent = Arc::new(AtomicBool::new(false));
        let s = sent.clone();
        let child_calls = Arc::new(AtomicUsize::new(0));
        let cc = child_calls.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                let tool = v["params"]["name"].as_str().unwrap();
                if tool == "await_message" {
                    let give = matches!((case, s.swap(true, Ordering::SeqCst)), ("before", false) | ("during", false));
                    if case == "during" {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    let text = if give {
                        ci_spawn::real_end_message(&r, &nm, ci_spawn::RestartEnd::Failed(97))
                    } else {
                        std::thread::sleep(Duration::from_millis(30));
                        "no message".to_string()
                    };
                    let resp = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                    req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
                    continue;
                }
                let text = match tool {
                    "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                    "children" => {
                        // At the restart wicket lists the box running (so an old mf adopts it);
                        // right after the slot is set up the box has ended with bootstrap exit 97,
                        // and children reports today's real ended shape.
                        if cc.fetch_add(1, Ordering::SeqCst) == 0 {
                            serde_json::json!({ "children": [{
                                "run": r, "name": nm, "kind": "program", "state": "running",
                                "exit": serde_json::Value::Null, "meta": null,
                                "started_at": 1797894000, "ended_at": null,
                                "adopted_from": null, "survive_parent": null
                            }] }).to_string()
                        } else {
                            let status = "failed (exit status: 97)";
                            let exit = serde_json::json!({
                                "status": status, "cause": null, "note": null, "seconds": 0,
                                "model_requests": 0, "input_tokens": 0, "cache_read_input_tokens": 0,
                                "cache_creation_input_tokens": 0, "input_tokens_total": 0,
                                "output_tokens": 0, "model_spent": { "requests": 0, "input_tokens": 0, "output_tokens": 0 },
                                "pending_requests": []
                            }).to_string();
                            serde_json::json!({ "children": [{
                                "run": r, "name": nm, "kind": "program",
                                "state": status, "status": status, "exit": exit,
                                "meta": null, "started_at": 1797894000, "ended_at": 1797894300,
                                "adopted_from": null, "survive_parent": null
                            }] }).to_string()
                        }
                    }
                    "spawn" => panic!("an unfetched recorded box should be settled, not spawned beside"),
                    other => panic!("unexpected tool {other}"),
                };
                let resp = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), run, name)
    }

    #[test]
    fn an_unfetched_box_that_ends_with_exit_97_right_after_a_restart_settles_in_bounded_time() {
        // mf-4pra: a restarted mf finds a recorded job box that never fetched its payload and ends
        // with wicket's bootstrap exit 97 right after adoption; its run_finished may be held before,
        // arrive during the slot's setup, or be lost (wicket refused pre-restart ends, wk-et5bu),
        // when only wicket's children reports the real end shape. The job must either run again in
        // a new box (queued in the spool) or be recorded as an infrastructure failure, in bounded
        // time, and a drain must see nothing still going. Red before mf-hg1.3, which stopped
        // adopting an unfetched box and probed quickly enough for an ended one.
        for case in ["before", "during", "after"] {
            let f = crate::testfx::fx();
            let feed = ci_spawn::Feed::shared(0).unwrap();
            feed.offer_to_children("http://test/mcp").ok();
            let _children = tempfile::tempdir().unwrap();
            let (gw, run, name) = unfetched_exit_97_gateway(feed, case);
            std::fs::write(
                &f.forge.root.config,
                format!(
                    "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                    feed.port
                ),
            )
            .unwrap();
            let sha = f.commit_file("agent/mf-4pra", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
            let started = chrono::Utc::now().to_rfc3339();
            let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
                "status": "running", "run": 42, "sha": sha, "ref": "refs/heads/agent/mf-4pra", "started": started,
                "log": "mf ci log 42", "pushed_by": "alex", "worker": "old:gone",
                "jobs": [{ "job": "ci/test", "runs_on": "default", "status": "running", "attempt": 1, "started": started }]
            }))
            .unwrap();
            f.forge.write_ci_note(&f.bare, &note).unwrap();
            let dirs = tempfile::tempdir().unwrap();
            let log = log_file(&f.forge.root.logs_dir().join("r"), 42, Some("ci/test"));
            std::fs::create_dir_all(log.parent().unwrap()).unwrap();
            let row = crate::store::SpawnBox {
                secret: format!("unfetched-{case}"),
                worker: "old:gone".into(),
                run_id: run.clone(),
                name: Some(name),
                fetched: false,
                repo: "r".into(),
                git_ref: "refs/heads/agent/mf-4pra".into(),
                sha: sha.clone(),
                run: 42,
                job: "ci/test".into(),
                log: log.display().to_string(),
                timeout_s: 60,
                started: chrono::Utc::now().timestamp(),
                dir: dirs.path().join("box").display().to_string(),
                tarball: None,
                result: None,
                out: None,
                job_box: true,
                node: None,
                retry_of: None,
            };
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            crate::store::spawn_box_add(&c, &row).unwrap();
            drop(c);
            let forge = Arc::new(Forge::new(f.forge.root.clone()));
            recover(&forge, chrono::Utc::now());
            let deadline = Instant::now() + Duration::from_secs(10);
            let settled = loop {
                let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
                let requeued = note.status == "queued" && note.summary.as_deref() == Some(REQUEUED);
                let infra = note.status == "error" && note.jobs.iter().all(|j| j.status != "running" && j.status != "queued");
                let going = crate::ci_drain::drain(None).1.iter().any(|(r, s)| r == "r" && s == &sha);
                if (requeued || infra) && !going {
                    break note;
                }
                assert!(Instant::now() < deadline, "{case}: mf-4pra: the run is not settled in bounded time: {note:?}, still going: {going}");
                std::thread::sleep(Duration::from_millis(20));
            };
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            if settled.status == "queued" {
                assert!(crate::store::spool_waiting(&c).unwrap().iter().any(|j| j.sha == sha), "{case}: the job is queued to run again in a new box: {settled:?}");
            }
            assert!(crate::store::spawn_boxes(&c).unwrap().iter().all(|b| b.sha != sha), "{case}: the old unfetched box is not left on record: {settled:?}");
        }
    }

    #[test]
    fn a_box_that_ended_nonzero_gives_the_job_a_failed_verdict() {
        let (f, holder, _children, _record, sha, _feed) = ended_box_case("echo failed-before-restart\nexit 7\n", ci_spawn::RestartEnd::Failed(7), "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let note = wait_for_ended_note(&f, &sha);
        assert_eq!((note.status.as_str(), note.run, note.jobs[0].status.as_str()), ("fail", 42, "fail"), "{note:?}");
        assert_eq!(note.jobs[0].summary.as_deref(), Some("exit 7"), "{note:?}");
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), 42, Some("ci/test"))).unwrap();
        assert!(log.contains("ended while mf was away") && log.contains("exit 7") && log.contains("wicket's children report"), "{log}");
        drop(holder);
    }

    #[test]
    fn a_box_that_ended_with_exit_97_is_repeated_not_given_a_verdict() {
        let (f, holder, _children, _record, sha, _feed) = ended_box_case("echo bootstrap-failed\nexit 97\n", ci_spawn::RestartEnd::Failed(97), "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let note = wait_for_ended_note(&f, &sha);
        assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("queued", "queued"), "{note:?}");
        assert_eq!(note.summary.as_deref(), Some(REQUEUED), "{note:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "old record is stopped and forgotten");
        assert!(crate::store::spool_waiting(&c).unwrap().iter().any(|j| j.sha == sha), "run is queued again");
        drop(holder);
    }

    #[test]
    fn a_box_that_ended_with_exit_96_is_repeated_not_given_a_verdict() {
        // 96 is mf's publish/upload failure in the bootstrap, not a job verdict (mf-hg1.1
        // condition 1): the restart repeats the job as today rather than saving a failure.
        let (f, holder, _children, _record, sha, _feed) = ended_box_case("echo publish-upload-failed\nexit 96\n", ci_spawn::RestartEnd::Failed(96), "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let note = wait_for_ended_note(&f, &sha);
        assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("queued", "queued"), "{note:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spool_waiting(&c).unwrap().iter().any(|j| j.sha == sha), "run is queued again");
        drop(holder);
    }

    #[test]
    fn a_box_killed_without_an_exit_is_repeated_not_given_a_verdict() {
        let (f, holder, _children, _record, sha, _feed) = ended_box_case("echo killed-box\nexit 0\n", ci_spawn::RestartEnd::Killed, "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let note = wait_for_ended_note(&f, &sha);
        assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("queued", "queued"), "{note:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spool_waiting(&c).unwrap().iter().any(|j| j.sha == sha), "run is queued again");
        drop(holder);
    }

    #[test]
    fn a_box_killed_for_memory_timed_out_or_stopped_is_repeated_not_given_a_verdict() {
        for report in [ci_spawn::RestartEnd::OutOfMemory, ci_spawn::RestartEnd::TimedOut, ci_spawn::RestartEnd::Stopped] {
            let (f, holder, _children, _record, sha, _feed) = ended_box_case("echo not-a-job-verdict\nexit 0\n", report, "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
            let forge = Arc::new(Forge::new(f.forge.root.clone()));
            recover(&forge, chrono::Utc::now());
            let note = wait_for_ended_note(&f, &sha);
            assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("queued", "queued"), "{report:?}: {note:?}");
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            assert!(crate::store::spool_waiting(&c).unwrap().iter().any(|j| j.sha == sha), "{report:?}: run is queued again");
            drop(holder);
        }
    }

    #[test]
    fn a_box_that_ended_with_its_out_upload_missing_is_repeated_not_given_a_verdict() {
        let (f, holder, _children, record, sha, _feed) = ended_box_case("echo some-files > \"$MF_OUT/result.txt\"\necho wrote-out\nexit 0\n", ci_spawn::RestartEnd::Succeeded, "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        // The old mf died after the box ended but before the upload was kept (or with only its
        // `.part`): the file its record names is not there whole. (This helper's box runs its
        // script directly, so the old row's out path is given here as execute's would be.)
        let out = _children.path().join("missing-out.tar");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("UPDATE spawn_boxes SET out = ?1 WHERE secret = ?2", rusqlite::params![out.display().to_string(), record.secret]).unwrap();
        drop(c);
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let note = wait_for_ended_note(&f, &sha);
        assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("queued", "queued"), "missing $MF_OUT is repeated, not a pass: {note:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spool_waiting(&c).unwrap().iter().any(|j| j.sha == sha), "run is queued again");
        drop(holder);
    }

    #[test]
    fn a_box_that_ended_before_storing_its_result_is_repeated_not_given_a_verdict() {
        // Condition 2's other deliverable: a publishing job's result file. The old mf died before
        // keeping it whole, so exit 0 alone is no verdict.
        let (f, holder, _children, record, sha, _feed) = ended_box_case("echo ended-without-a-stored-result\nexit 0\n", ci_spawn::RestartEnd::Succeeded, "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let result = _children.path().join("missing-result.txt");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("UPDATE spawn_boxes SET result = ?1, out = NULL WHERE secret = ?2", rusqlite::params![result.display().to_string(), record.secret]).unwrap();
        drop(c);
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let note = wait_for_ended_note(&f, &sha);
        assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("queued", "queued"), "missing result is repeated: {note:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spool_waiting(&c).unwrap().iter().any(|j| j.sha == sha), "run is queued again");
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "old box record is forgotten");
        drop(holder);
    }

    #[test]
    fn a_box_whose_branch_moved_on_while_mf_was_away_is_not_given_a_verdict() {
        // mf-hg1.1 case B condition 6: its branch now points at another commit, so the run is
        // nobody's. The old box is stopped and its row forgotten; the run ends superseded without a
        // pass or fail from the box, and no job starts a new one.
        let (f, holder, _children, record, sha, _feed) = ended_box_case("echo ended-on-the-old-head\nexit 0\n", ci_spawn::RestartEnd::Succeeded, "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        f.commit_file("agent/mf-vgm", None, "later.txt", "the branch moved on\n");
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let note = wait_for("the unwanted run to conclude", || {
            let n = f.forge.ci_note(&f.bare, &sha).ok().flatten()?;
            (n.status == "superseded").then_some(n)
        });
        assert_eq!(note.run, 42, "{note:?}");
        let summary = note.summary.as_deref().unwrap_or("");
        assert!(summary.starts_with("superseded: agent/mf-vgm no longer points at "), "{note:?}");
        assert_eq!(summary.len(), "superseded: agent/mf-vgm no longer points at ".len() + 12, "{note:?}");
        assert_eq!(note.jobs[0].status, "skipped", "{note:?}");
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), 42, Some("ci/test"))).unwrap_or_default();
        assert!(!log.contains("ended while mf was away") && !log.contains("wicket's children report"), "no verdict came from the ended box: {log}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "old box {} is stopped and forgotten", record.secret);
        assert!(crate::store::spool_waiting(&c).unwrap().is_empty(), "unwanted run isn't queued again");
        drop(holder);
    }
    #[test]
    fn a_box_whose_run_was_cancelled_before_the_restart_is_not_brought_back() {
        // The old server had already cancelled the run (its note is terminal) but died while the
        // box's row was still there. The restart stops and forgets that box; it neither adopts the
        // box's end nor requeues the cancelled run.
        let (f, holder, _children, record, sha, _feed) = ended_box_case("echo cancelled-box-ended\nexit 0\n", ci_spawn::RestartEnd::Succeeded, "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let mut note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        note.status = "superseded".into();
        note.summary = Some("superseded: cancelled before the restart".into());
        note.jobs[0].status = "skipped".into();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "old box {} is stopped and forgotten", record.secret);
        assert!(crate::store::spool_waiting(&c).unwrap().is_empty(), "cancelled run stays out of the queue");
        drop(c);
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!((n.status.as_str(), n.run, n.jobs[0].status.as_str()), ("superseded", 42, "skipped"), "{n:?}");
        assert_eq!(n.summary.as_deref(), Some("superseded: cancelled before the restart"), "{n:?}");
        drop(holder);
    }

    #[test]
    fn a_run_learned_from_a_queued_spawn_is_adopted_after_a_restart_not_spawned_again() {
        // mf-hg1.3 review: a spawn answered without a run is learned from await_grant; that record
        // must be in the store before the old server stops, or a restart adopts nothing and starts
        // a second box. Here the old thread stops right after learning it; the restarted mf adopts
        // the running box and the job passes, with no second spawn.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, spawns) = queued_restart_gateway(feed, children.path().to_path_buf());
        ci_spawn::set_test_probe(&gw, Duration::from_secs(30), Duration::from_millis(100));
        ci_spawn::set_test_room_wait(&gw, Duration::from_secs(120));
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit_file("agent/mf-hg13-adopt", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let go = children.path().join("go");
        let script = format!("echo before-the-restart > \"$MF_BOX/started\"\nfor i in $(seq 1200); do [ -e {go} ] && break; sleep 0.05; done\necho after-the-restart\nexit 0\n", go = go.display());
        let (holder, old) = old_box(&f, feed, &gw, &sha, 42, children.path(), &script);
        assert!(old.join().is_err(), "the old worker stopped after learning the run from await_grant");
        let open = crate::store::open(&f.forge.root.dir).unwrap();
        let record = crate::store::spawn_boxes(&open).unwrap().into_iter().find(|b| b.sha == sha);
        let mut record = record.expect("the run learned from await_grant is recorded before the old server stops");
        assert!(!record.run_id.is_empty(), "the record has the run await_grant named: {record:?}");
        drop(open);
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
        wait_for("the old box to fetch its payload and run", || children.path().join("box0/started").exists().then_some(()));
        // The old server's feed is gone; the box is wicket's, and the restarted mf adopts it.
        feed.drop_slot(&record.secret);
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let logs = f.forge.root.logs_dir().join("r");
        let log_path = log_file(&logs, 42, Some("ci/test"));
        wait_for("the adopted box's log line", || {
            std::fs::read_to_string(&log_path).ok().filter(|s| s.contains("adopted its job's box")).map(|_| ())
        });
        assert_eq!(spawns.lock().unwrap().len(), 1, "the restart adopts the recorded box and starts no second one");
        std::fs::write(&go, "").unwrap();
        let note = wait_for("the adopted job's verdict", || {
            let n = f.forge.ci_note(&f.bare, &sha).ok().flatten()?;
            (n.status != "running" && n.status != "queued").then_some(n)
        });
        assert_eq!((note.status.as_str(), note.run, note.jobs[0].status.as_str()), ("pass", 42, "pass"), "{note:?}");
        let log = std::fs::read_to_string(&log_path).unwrap();
        assert!(log.contains("adopted its job's box") && log.contains("after-the-restart"), "{log}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "the adopted box's record goes when its job ends");
        assert_eq!(spawns.lock().unwrap().len(), 1, "still one spawned box in all");
        drop(holder);
    }

    #[test]
    fn a_box_started_long_ago_times_out_at_once_when_a_restart_adopts_it() {
        adopted_long_ago(true);
    }

    #[test]
    fn an_adopted_box_past_its_time_limit_runs_once_more() {
        adopted_long_ago(false);
    }

    /// A box adopted past its time limit. `was_retry`: it was already its job's one retry.
    fn adopted_long_ago(was_retry: bool) {
        // mf-0uzg: an adopted box's time counts from its recorded start, not from the restart. A box
        // whose spawn was answered an hour ago, with a 60s timeout, is past it: the restart that
        // adopts it ends its job as timed out at once, instead of giving it 60s (and grace) again.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, _run, _done) = crate::ci_spawn::restart_gateway(feed, children.path().to_path_buf());
        // A fresh timeout from the restart would be 60s and this grace: far past the wait below.
        crate::ci_spawn::set_test_grace(&gw, Duration::from_secs(60));
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit_file("agent/mf-0uzg", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let go = children.path().join("go");
        // It hangs until the test ends it.
        let script = format!("echo before-the-restart > \"$MF_BOX/started\"\nwhile [ ! -e {go} ]; do sleep 0.05; done\nexit 0\n", go = go.display());
        let (holder, old) = old_box(&f, feed, &gw, &sha, 42, children.path(), &script);
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", Some(chrono::Utc::now().timestamp() - 3600));
        if was_retry {
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            c.execute("UPDATE spawn_boxes SET retry_of = 'n1' WHERE secret = ?1", [&record.secret]).unwrap();
        }
        wait_for("the old box to fetch its payload and run", || children.path().join("started").exists().then_some(()));
        feed.drop_slot(&record.secret);

        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        let restarted = Instant::now();
        recover(&forge, chrono::Utc::now());
        let note = wait_for("the adopted job's verdict", || {
            let n = f.forge.ci_note(&f.bare, &sha).ok().flatten()?;
            (n.status != "running" && n.status != "queued").then_some(n)
        });
        let took = restarted.elapsed();
        std::fs::write(&go, "").unwrap();
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), note.run, Some("ci/test"))).unwrap();
        assert!(took < Duration::from_secs(60), "timed out at once, not after a fresh timeout: {took:?}");
        if was_retry {
            assert_eq!(note.jobs[0].status, "fail", "{note:?}");
            assert!(note.jobs[0].summary.as_deref().is_some_and(|s| s.contains("timed out")), "{note:?}");
            assert!(!log.contains("microforge: retried"), "{log}");
        } else {
            assert_eq!(note.jobs[0].status, "pass", "{note:?} {log}");
            assert!(log.contains("adopted its job's box"), "the first attempt's log is kept: {log}");
            assert!(log.contains("microforge: retried on local: its box reached its 60s time limit"), "{log}");
        }
        drop(holder);
    }

    /// A restart adopts a box of `PASSES_ONCE`'s job that is about to reach its time limit.
    /// `before` sets up what the old server left; `after` runs once the box is adopted. The verdict,
    /// the job's log, and how many boxes the restarted mf asked for.
    fn adopted_at_limit(before: impl FnOnce(&crate::testfx::Fx, &crate::store::SpawnBox, &Path), after: impl FnOnce(&crate::testfx::Fx, &Arc<Forge>)) -> (CiNote, String, usize) {
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, spawns) = multi_restart_gateway(feed, children.path().to_path_buf());
        crate::ci_spawn::set_test_grace(&gw, Duration::from_secs(1));
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        // The retry's step 1 fails: this is there already.
        let marker = children.path().join("ran-once");
        std::fs::write(&marker, "").unwrap();
        let workflow = PASSES_ONCE.replace("MARKER", &marker.display().to_string());
        let sha = f.commit_file("agent/mf-vgm", Some("main"), ".mf/workflows/ci.yml", &workflow);
        let go = children.path().join("go");
        let script = format!("echo started > \"$MF_BOX/started\"\nwhile [ ! -e {} ]; do sleep 0.05; done\nexit 0\n", go.display());
        let (holder, old) = old_box(&f, feed, &gw, &sha, 42, children.path(), &script);
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        wait_for("the old box's job to start", || children.path().join("box0/started").exists().then_some(()));
        let log_path = log_file(&f.forge.root.logs_dir().join("r"), 42, Some("ci/test"));
        before(&f, &record, &log_path);
        // Its 60 s and the grace of 1 s are up a few seconds from now.
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", Some(chrono::Utc::now().timestamp() - 56));
        feed.drop_slot(&record.secret);
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        wait_for("the adopted box's slot", || feed_alive(feed, &record.secret).ok().filter(|r| r.status() == 200).map(|_| ()));
        after(&f, &forge);
        let note = wait_for("the adopted job's verdict", || {
            let n = f.forge.ci_note(&f.bare, &sha).ok().flatten()?;
            (n.status != "running" && n.status != "queued").then_some(n)
        });
        std::fs::write(&go, "").unwrap();
        let log = std::fs::read_to_string(&log_path).unwrap();
        // The first box was the old server's.
        let asked = spawns.lock().unwrap().len() - 1;
        drop(holder);
        (note, log, asked)
    }

    #[test]
    fn an_adopted_boxs_retry_reads_its_own_steps_and_marked_lines() {
        let (note, log, asked) = adopted_at_limit(
            |f, _, log| {
                crate::marks::remember(&f.forge.root.dir, log, "0123456789abcdef0123456789abcdef").unwrap();
                let said = "::: step 1: exit 0 after 0s\n::: step 2: exit 0 after 0s\n::0123456789abcdef0123456789abcdef test-failed test=old::boom\n";
                crate::ci_worker::append_log(log, said.as_bytes()).unwrap();
            },
            |_, _| {},
        );
        assert_eq!(asked, 1, "{log}");
        assert_eq!(note.jobs[0].status, "fail", "{note:?} {log}");
        assert_eq!(step_statuses(&note), ["fail", "skipped"], "{log}");
        assert!(!log.contains("annotation(s) kept"), "{log}");
    }

    #[test]
    fn an_adopted_box_at_its_limit_after_an_upload_was_taken_is_not_run_again() {
        let sent = tempfile::tempdir().unwrap();
        let dest = sent.path().join("publish.tar");
        std::fs::write(dest.with_extension("taken"), "").unwrap();
        let (note, log, asked) = adopted_at_limit(
            |f, b, _| {
                let c = crate::store::open(&f.forge.root.dir).unwrap();
                c.execute("UPDATE spawn_boxes SET result = ?1 WHERE secret = ?2", [dest.to_str().unwrap(), &b.secret]).unwrap();
            },
            |_, _| {},
        );
        assert_eq!(asked, 0, "{log}");
        assert_eq!(note.jobs[0].status, "fail", "{note:?} {log}");
        assert!(log.contains("microforge: not retried: mf had taken"), "{log}");
    }

    #[test]
    fn an_adopted_box_at_its_limit_whose_job_was_stopped_is_not_run_again() {
        let (note, log, asked) = adopted_at_limit(
            |_, _, _| {},
            |f, forge| {
                f.commit("agent/mf-vgm", None, "g");
                assert_eq!(cancel_unneeded(forge), 1);
            },
        );
        assert_eq!(asked, 0, "{log}");
        assert_eq!(note.status, "superseded", "{note:?} {log}");
        assert!(!log.contains("microforge: retried"), "{log}");
    }

    #[test]
    fn a_box_up_before_its_note_turned_running_is_adopted_not_stopped() {
        // mf-8o9.2 review: a run is queued until follow_admission flips it, up to a tick after its
        // box started. A restart in that window adopts the running box as it did when the note said
        // running, rather than stopping it and losing its progress.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, _run, _done) = crate::ci_spawn::restart_gateway(feed, children.path().to_path_buf());
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit_file("agent/mf-8o9-adopt", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let go = children.path().join("go");
        let script = format!("echo before-the-restart > \"$MF_BOX/started\"\nwhile [ ! -e {go} ]; do sleep 0.05; done\necho after-the-restart\nexit 0\n", go = go.display());
        let (holder, old) = old_box(&f, feed, &gw, &sha, 42, children.path(), &script);
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
        wait_for("the old box to fetch its payload and run", || children.path().join("started").exists().then_some(()));
        feed.drop_slot(&record.secret);
        // The note as it reads between the box starting and the follower's tick: still queued.
        let mut n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        n.status = "queued".into();
        n.jobs[0].status = "queued".into();
        f.forge.write_ci_note(&f.bare, &n).unwrap();

        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        // Its feed slot is the new server's before the box is let finish: what it sends meanwhile
        // would reach no slot.
        wait_for("the run to be taken over", || f.forge.ci_note(&f.bare, &sha).ok().flatten().filter(|n| n.worker.as_deref() == Some(me()) && n.status == "running"));
        std::fs::write(&go, "").unwrap();
        let note = wait_for("the adopted job's verdict", || {
            let n = f.forge.ci_note(&f.bare, &sha).ok().flatten()?;
            (n.status != "running" && n.status != "queued").then_some(n)
        });
        assert_eq!((note.status.as_str(), note.run), ("pass", 42), "the same run, adopted, not a new one: {note:?}");
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), note.run, Some("ci/test"))).unwrap();
        assert!(log.contains("after-the-restart"), "{log}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(crate::store::spool_waiting(&c).unwrap().len(), 0, "not queued again");
        drop(holder);
    }

    #[test]
    fn a_box_that_ended_before_the_restart_is_queued_again() {
        // mf-vgm: wicket says the box ended while mf was down and it never posted a status. The
        // restarted mf requeues the run as it did before adoption existed.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, _run, done) = crate::ci_spawn::restart_gateway(feed, children.path().to_path_buf());
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit_file("agent/mf-vgm-ended", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        std::fs::write(children.path().join(".lose-exit"), "").unwrap();
        let (holder, old) = old_box(&f, feed, &gw, &sha, 43, children.path(), "echo ended-before-the-restart\nexit 0\n");
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
        wait_for("the old box's process to end", || done.load(std::sync::atomic::Ordering::SeqCst).then_some(()));
        feed.drop_slot(&record.secret);

        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(note.status, "queued", "a run whose box ended meanwhile is queued again: {note:?}");
        assert_eq!(note.jobs[0].status, "queued", "{note:?}");
        assert_eq!(note.summary.as_deref(), Some(REQUEUED), "{note:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "the ended box's record goes");
        let waiting = crate::store::spool_waiting(&c).unwrap();
        assert!(waiting.iter().any(|j| j.repo == "r" && j.sha == sha), "the run waits in the spool again: {waiting:?}");
        drop(holder);
    }

    /// A gateway for one restart's box adoption: `children` names the boxes still running, and
    /// `expose` accepts the job feed offer.
    fn adoption_gateway(running: &[&'static str]) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let list = serde_json::Value::Array(running.iter().map(|r| serde_json::json!({ "run": r, "state": "running" })).collect()).to_string();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str().unwrap() {
                    "expose" => "exposed".to_string(),
                    "children" => list.clone(),
                    other => panic!("unexpected tool {other}"),
                };
                let resp = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        format!("http://127.0.0.1:{port}/mcp")
    }

    /// A restarted mf's gateway that answers `children` with exactly `records`, as the tests
    /// write them (today's wicket shape included).
    fn listed_adoption_gateway(records: Vec<serde_json::Value>) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let list = serde_json::Value::Array(records).to_string();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str().unwrap() {
                    "expose" => "exposed".to_string(),
                    "children" => list.clone(),
                    other => panic!("unexpected tool {other}"),
                };
                let resp = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        format!("http://127.0.0.1:{port}/mcp")
    }

    /// A restarted mf's gateway answer for adoption tests (mf-hg1.3 review round 2): `boxes` are
    /// running children as (run, name); `complete` false adds an unmappable record so a missing
    /// name proves nothing; `fail` answers children as unreachable.
    fn named_adoption_gateway(boxes: &[(&str, &str)], complete: bool, fail: bool) -> String {
        named_adoption_gateway_with_message(boxes, complete, fail, None)
    }

    /// As `named_adoption_gateway`, with `message` answered once by `await_message` (then "no
    /// message"): a held run_finished for the restarted mf's start read.
    fn named_adoption_gateway_with_message(boxes: &[(&str, &str)], complete: bool, fail: bool, message: Option<String>) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let mut list: Vec<serde_json::Value> = boxes.iter().map(|(run, name)| serde_json::json!({ "run": run, "name": name, "state": "running" })).collect();
        if !complete {
            list.push(serde_json::json!({ "state": "running" }));
        }
        let list = serde_json::Value::Array(list).to_string();
        let message = Arc::new(Mutex::new(message));
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                let (text, is_error) = match v["params"]["name"].as_str().unwrap() {
                    "expose" => ("exposed".to_string(), false),
                    "children" if fail => ("the control host is unreachable".to_string(), true),
                    "children" => (list.clone(), false),
                    "await_message" => (message.lock().unwrap().take().unwrap_or_else(|| "no message".to_string()), false),
                    other => panic!("unexpected tool {other}"),
                };
                let resp = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": is_error, "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        format!("http://127.0.0.1:{port}/mcp")
    }

    /// A restart gateway for a run with more than one box (mf-6ti): each spawn runs the real
    /// bootstrap with a run id of its own and `children` reports every spawned box as running.
    fn multi_restart_gateway(feed: &ci_spawn::Feed, base: PathBuf) -> (String, Arc<Mutex<Vec<String>>>) {
        let feed_port = feed.port;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let spawns: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let sp = spawns.clone();
        let base_id = format!("run_01testmulti{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0));
        std::thread::spawn(move || {
            let mut i = 0usize;
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                let read = std::io::Read::read_to_string(req.as_reader(), &mut body);
                let v: Option<serde_json::Value> = read.as_ref().ok().and_then(|_| serde_json::from_str(&body).ok());
                let Some(v) = v else {
                    // A client that closed under load (or a stray connection) can leave an empty
                    // or cut-off request: answer 400 and keep the gateway serving the next call
                    // instead of panicking its only thread and refusing every later call.
                    eprintln!(
                        "mf ci tests: multi gateway: bad request (read={:?}, len={}, method={:?}, url={:?}, headers={:?}, remote={:?}): answering 400",
                        read.as_ref().err().map(|e| e.to_string()),
                        body.len(),
                        req.method(),
                        req.url(),
                        req.headers(),
                        req.remote_addr(),
                    );
                    req.respond(tiny_http::Response::from_string("bad request\n").with_status_code(400)).ok();
                    continue;
                };
                let text = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let run = format!("{base_id}b{i}");
                        sp.lock().unwrap().push(run.clone());
                        let cmd: Vec<String> = v["params"]["arguments"]["command"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
                        let mut args = cmd[3..].to_vec();
                        let dir = base.join(format!("box{i}"));
                        std::fs::create_dir_all(&dir).unwrap();
                        args[4] = dir.display().to_string();
                        i += 1;
                        let mut child = Command::new("bash").arg("-c").arg(ci_spawn::BOOT).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                        std::thread::spawn(move || {
                            child.wait().unwrap();
                        });
                        format!("started {run} on node local")
                    }
                    "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                    "children" => {
                        let list: Vec<serde_json::Value> = sp.lock().unwrap().iter().map(|r| serde_json::json!({ "run": r, "state": "running" })).collect();
                        serde_json::Value::Array(list).to_string()
                    }
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(50));
                        "no message".into()
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), spawns)
    }

    fn boot_without_exit() -> String {
        let boot = ci_spawn::BOOT.replace("curl -sSf --max-time 5 --noproxy '*' --data \"$code\" \"$u/exit\" >/dev/null", "true");
        assert_ne!(boot, ci_spawn::BOOT);
        boot
    }

    /// A restart gateway for a run with more than one box, whose ended children report today's
    /// wicket shape (exit as a JSON string, state succeeded) and whose await_message reports each
    /// ended box once: the two ways wicket says a box ended. Returns spawns as (run, name) and how
    /// many run_finished notices were sent.
    #[allow(clippy::type_complexity)]
    fn notice_children_gateway(feed: &ci_spawn::Feed, base: PathBuf) -> (String, Arc<Mutex<Vec<(String, String)>>>, Arc<std::sync::atomic::AtomicUsize>, Arc<Mutex<Vec<bool>>>) {
        let feed_port = feed.port;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let spawns: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(vec![]));
        let done: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(vec![]));
        let notices = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let notified: Arc<Mutex<std::collections::HashSet<String>>> = Arc::new(Mutex::new(Default::default()));
        let (sp, dn, nt, nf) = (spawns.clone(), done.clone(), notices.clone(), notified.clone());
        let base_id = format!("run_01testnotice{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0));
        std::thread::spawn(move || {
            let mut i = 0usize;
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                let read = std::io::Read::read_to_string(req.as_reader(), &mut body);
                let v: Option<serde_json::Value> = read.as_ref().ok().and_then(|_| serde_json::from_str(&body).ok());
                let Some(v) = v else {
                    req.respond(tiny_http::Response::from_string("bad request\n").with_status_code(400)).ok();
                    continue;
                };
                let text = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let run = format!("{base_id}b{i}");
                        let name = v["params"]["arguments"]["name"].as_str().unwrap_or("mf-ci-test").to_string();
                        sp.lock().unwrap().push((run.clone(), name));
                        dn.lock().unwrap().push(false);
                        let cmd: Vec<String> = v["params"]["arguments"]["command"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
                        let mut args = cmd[3..].to_vec();
                        let dir = base.join(format!("box{i}"));
                        std::fs::create_dir_all(&dir).unwrap();
                        args[4] = dir.display().to_string();
                        let idx = i;
                        i += 1;
                        // The first box ends while mf is down; only wicket reports that exit.
                        let boot = if idx == 0 { boot_without_exit() } else { ci_spawn::BOOT.into() };
                        let mut child = Command::new("bash").arg("-c").arg(boot).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                        let dn = dn.clone();
                        std::thread::spawn(move || {
                            child.wait().unwrap();
                            dn.lock().unwrap()[idx] = true;
                        });
                        format!("started {run} on node local")
                    }
                    "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                    "children" => {
                        let items = sp.lock().unwrap().clone();
                        let done = dn.lock().unwrap().clone();
                        let succeeded_exit = serde_json::json!({
                            "status": "succeeded", "cause": null, "note": null, "seconds": 0,
                            "model_requests": 0, "input_tokens": 0, "cache_read_input_tokens": 0,
                            "cache_creation_input_tokens": 0, "input_tokens_total": 0, "output_tokens": 0,
                            "model_spent": { "requests": 0, "input_tokens": 0, "output_tokens": 0 },
                            "pending_requests": []
                        }).to_string();
                        let list: Vec<serde_json::Value> = items.iter().enumerate().map(|(idx, (run, name))| match done[idx] {
                            true => serde_json::json!({ "run": run, "name": name, "kind": "program", "state": "succeeded", "exit": &succeeded_exit, "meta": null, "started_at": 1, "ended_at": 2, "adopted_from": null, "survive_parent": null }),
                            false => serde_json::json!({ "run": run, "name": name, "kind": "program", "state": "running", "exit": null, "meta": null, "started_at": 1, "ended_at": null, "adopted_from": null, "survive_parent": null }),
                        }).collect();
                        serde_json::json!({ "children": list }).to_string()
                    }
                    "await_message" => {
                        let items = sp.lock().unwrap().clone();
                        let done = dn.lock().unwrap().clone();
                        let mut sent = nf.lock().unwrap();
                        let next = items.iter().enumerate().find(|(idx, (r, _))| done[*idx] && !sent.contains(r)).map(|(_, (r, _))| r.clone());
                        match next {
                            Some(r) => {
                                let name = items.iter().find(|(run, _)| *run == r).map(|(_, n)| n.clone()).unwrap_or_else(|| "mf-ci-test".into());
                                sent.insert(r.clone());
                                nt.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                serde_json::json!({
                                    "message_id": format!("m-test-{r}"),
                                    "kind": "run_finished",
                                    "from": { "agent": name, "zone": "test", "run": r, "id": format!("spiffe://test/a/{name}"), "relation": "child", "kind": "program" },
                                    "reply_to": null,
                                    "priority": "next",
                                    "in_reply_to": null,
                                    "body": { "status": "succeeded", "cause": null, "output_tail": "", "node": "local" },
                                    "note": null
                                }).to_string()
                            }
                            None => {
                                drop(sent);
                                std::thread::sleep(Duration::from_millis(50));
                                "no message".into()
                            }
                        }
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), spawns, notices, done)
    }

    #[test]
    fn a_run_finished_notice_and_children_for_the_same_end_give_one_verdict_and_one_next_job() {
        // mf-hg1.1 case B condition 5: wicket's notice and its children both report the ended box
        // (and the notice is read once the next job's ticker is up). The ended job gets one
        // verdict, its dependent job starts once, and the run concludes once.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, spawns, notices, boxes_done) = notice_children_gateway(feed, children.path().to_path_buf());
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let go = children.path().join("after-go");
        let workflow = format!("jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n  after:\n    runs-on: default\n    needs: [test]\n    steps:\n      - run: 'while [ ! -e {} ]; do sleep 0.05; done; echo after-ran-once'\n", go.display());
        let sha = f.commit_file("agent/mf-vgm", Some("main"), ".mf/workflows/ci.yml", &workflow);
        let (holder, old) = old_box(&f, feed, &gw, &sha, 42, children.path(), "echo old-passed-before-restart\nexit 0\n");
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
        // The resumed note names both jobs: test running (its box ended), after queued behind it.
        let started = chrono::Utc::now().to_rfc3339();
        let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 42, "sha": sha, "ref": "refs/heads/agent/mf-vgm", "started": started,
            "log": "mf ci log 42", "pushed_by": "alex", "worker": "old:gone",
            "jobs": [
                { "job": "ci/test", "runs_on": "default", "status": "running", "attempt": 1, "started": started },
                { "job": "ci/after", "runs_on": "default", "status": "queued", "attempt": 1, "needs": ["ci/test"] }
            ]
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let log0 = log_file(&f.forge.root.logs_dir().join("r"), 42, Some("ci/test"));
        wait_for("the old box to end and its log to arrive", || {
            (boxes_done.lock().unwrap().first().copied() == Some(true) && std::fs::read_to_string(&log0).ok().is_some_and(|s| s.contains("old-passed-before-restart"))).then_some(())
        });
        feed.drop_slot(&record.secret);
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        wait_for("the ended job's verdict and the dependent job's box", || (spawns.lock().unwrap().len() == 2 && notices.load(std::sync::atomic::Ordering::SeqCst) >= 1).then_some(()));
        std::fs::write(&go, "").unwrap();
        let done = wait_for("the run's one verdict", || {
            let n = f.forge.ci_note(&f.bare, &sha).ok().flatten()?;
            (n.status != "running" && n.status != "queued").then_some(n)
        });
        assert_eq!(done.status, "pass", "{done:?}");
        assert_eq!((done.jobs[0].status.as_str(), done.jobs[1].status.as_str()), ("pass", "pass"), "{done:?}");
        assert_eq!(spawns.lock().unwrap().len(), 2, "the ended box's job spawns none; its dependent job spawns once: {:?}", *spawns.lock().unwrap());
        let log1 = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), 42, Some("ci/after"))).unwrap();
        assert_eq!(log1.matches("after-ran-once").count(), 1, "dependent job ran once: {log1}");
        let log0 = std::fs::read_to_string(&log0).unwrap();
        assert_eq!(log0.matches("ended while mf was away").count(), 1, "one line says where the verdict came from: {log0}");
        assert!(log0.contains("exit 0") && log0.contains("wicket's children report"), "{log0}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty());
        assert!(crate::store::spool_waiting(&c).unwrap().is_empty());
        drop(holder);
    }

    #[allow(clippy::result_large_err)]
    fn feed_alive(feed: &ci_spawn::Feed, secret: &str) -> std::result::Result<ureq::Response, ureq::Error> {
        ureq::get(&format!("http://127.0.0.1:{}/job/{secret}/alive", feed.port)).call()
    }

    #[test]
    fn a_resumed_run_starts_its_waiting_job_as_a_new_box_and_stops_an_unadopted_one() {
        // mf-6ti: a run with one job box still running and another waiting for room is resumed:
        // the running box is adopted, the waiting job is started as a new box, and a box that
        // cannot be adopted (here a fetch box) is stopped with wicket.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, spawns) = multi_restart_gateway(feed, children.path().to_path_buf());
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n  wait:\n    runs-on: default\n    steps:\n      - run: 'true'\n";
        let sha = f.commit_file("agent/mf-vgm", Some("main"), ".mf/workflows/ci.yml", workflow);
        let go = children.path().join("go");
        let script = format!("echo started > \"$MF_BOX/started\"\nwhile [ ! -e {go} ]; do sleep 0.05; done\necho after-the-restart\nexit 0\n", go = go.display());
        let (holder, old) = old_box(&f, feed, &gw, &sha, 42, children.path(), &script);
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        // A fetch box of the same run, still "running": it is not adopted and must be stopped.
        let fetch = crate::store::SpawnBox {
            secret: "old-fetch".into(),
            worker: "old:gone".into(),
            run_id: "run_old_fetch".into(),
            repo: "r".into(),
            git_ref: "refs/heads/agent/mf-vgm".into(),
            sha: sha.clone(),
            run: 42,
            job: "ci/test".into(),
            log: children.path().join("fetch.log").display().to_string(),
            timeout_s: 60,
            started: 1,
            dir: children.path().join("fetch-dir").display().to_string(),
            tarball: None,
            result: None,
            out: None,
            job_box: false,
            name: None,
            fetched: true,
            node: None,
            retry_of: None,
        };
        crate::store::spawn_box_add(&c, &fetch).unwrap();
        drop(c);
        wait_for("the old box to fetch its payload and run", || children.path().join("box0/started").exists().then_some(()));
        feed.drop_slot(&record.secret);
        // The old note's second job was still waiting for room: running, with no box behind it.
        let started = chrono::Utc::now().to_rfc3339();
        let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 42, "sha": sha, "ref": "refs/heads/agent/mf-vgm", "started": started,
            "log": "mf ci log 42", "pushed_by": "alex", "worker": "old:gone",
            "jobs": [
                { "job": "ci/test", "runs_on": "default", "status": "running", "attempt": 1, "started": started },
                { "job": "ci/wait", "runs_on": "default", "status": "running", "attempt": 1, "started": started }
            ]
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        assert!(matches!(feed_alive(feed, "old-fetch"), Err(ureq::Error::Status(410, _))), "the unadopted fetch box is told 410 by the feed");
        feed.drop_slot("old-fetch");
        // Let the adopted job finish: the waiting job was waiting for room, and gets a box of its
        // own once the permit is free.
        std::fs::write(&go, "").unwrap();
        let done = wait_for("the resumed run's verdict", || {
            let n = f.forge.ci_note(&f.bare, &sha).ok().flatten()?;
            (n.status != "running" && n.status != "queued").then_some(n)
        });
        assert_eq!(done.status, "pass", "{done:?}");
        assert_eq!((done.jobs[0].status.as_str(), done.jobs[1].status.as_str()), ("pass", "pass"), "{done:?}");
        assert_eq!(spawns.lock().unwrap().len(), 2, "only the waiting job got a new box: {:?}", *spawns.lock().unwrap());
        let log1 = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), 42, Some("ci/test"))).unwrap();
        assert!(log1.contains("adopted its job's box") && log1.contains("after-the-restart"), "{log1}");
        assert!(log_file(&f.forge.root.logs_dir().join("r"), 42, Some("ci/wait")).is_file(), "the waiting job's new box wrote its log");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "all records are gone once the run ends");
        drop(holder);
    }

    #[test]
    fn a_restart_with_one_box_running_and_one_gone_starts_the_gone_job_again_and_concludes() {
        // mf-ddwu (review of mf-8o9.3.3): end to end, not just adopt_boxes' result. mf restarts
        // with one job's box still running and the other's box gone while it was down: the
        // running box is adopted, the gone job is queued again and gets a new box through the
        // line and ticker, both jobs end and the run concludes.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, spawns) = multi_restart_gateway(feed, children.path().to_path_buf());
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n  gone:\n    runs-on: default\n    steps:\n      - run: 'echo the-gone-job-ran-again'\n";
        let sha = f.commit_file("agent/mf-vgm", Some("main"), ".mf/workflows/ci.yml", workflow);
        let go = children.path().join("go");
        let script = format!("echo started > \"$MF_BOX/started\"\nwhile [ ! -e {go} ]; do sleep 0.05; done\necho after-the-restart\nexit 0\n", go = go.display());
        let (holder, old) = old_box(&f, feed, &gw, &sha, 42, children.path(), &script);
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut up = wait_for_record(&f.forge.root.dir, &sha);
        update_old_box(&f.forge.root.dir, &mut up, "old:gone", None);
        // The other job's box: recorded, but wicket no longer lists it (it ended while mf was down).
        let gone = crate::store::SpawnBox {
            secret: "ddwu-gone".into(),
            run_id: "run_old_ddwu_gone".into(),
            job: "ci/gone".into(),
            log: children.path().join("gone.log").display().to_string(),
            dir: children.path().join("gone-dir").display().to_string(),
            tarball: None,
            result: None,
            out: None,
            ..up.clone()
        };
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::spawn_box_add(&c, &gone).unwrap();
        drop(c);
        wait_for("the old box to fetch its payload and run", || children.path().join("box0/started").exists().then_some(()));
        feed.drop_slot(&up.secret);
        let started = chrono::Utc::now().to_rfc3339();
        let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 42, "sha": sha, "ref": "refs/heads/agent/mf-vgm", "started": started,
            "log": "mf ci log 42", "pushed_by": "alex", "worker": "old:gone",
            "jobs": [
                { "job": "ci/test", "runs_on": "default", "status": "running", "attempt": 1, "started": started, "box_started": started },
                { "job": "ci/gone", "runs_on": "default", "status": "running", "attempt": 1, "started": started, "box_started": started }
            ]
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        // The restart.
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        assert!(matches!(feed_alive(feed, "ddwu-gone"), Err(ureq::Error::Status(410, _))), "the gone box's record is stopped");
        feed.drop_slot("ddwu-gone");
        // The gone job gets a new box (through the line: jobs = 1, so once the adopted box's permit
        // is free) while the adopted one runs on to its end.
        std::fs::write(&go, "").unwrap();
        let done = wait_for("the resumed run's verdict", || {
            let n = f.forge.ci_note(&f.bare, &sha).ok().flatten()?;
            (n.status != "running" && n.status != "queued").then_some(n)
        });
        assert_eq!(done.status, "pass", "{done:?}");
        assert_eq!(done.run, 42, "the run went on, not queued again as a new one: {done:?}");
        let by_job = |j: &str| done.jobs.iter().find(|x| x.job == j).map(|x| x.status.clone());
        assert_eq!((by_job("ci/test").as_deref(), by_job("ci/gone").as_deref()), (Some("pass"), Some("pass")), "{done:?}");
        assert_eq!(spawns.lock().unwrap().len(), 2, "one new box, for the gone job only: {:?}", *spawns.lock().unwrap());
        let logs = f.forge.root.logs_dir().join("r");
        let up_log = std::fs::read_to_string(log_file(&logs, 42, Some("ci/test"))).unwrap();
        assert!(up_log.contains("adopted its job's box") && up_log.contains("after-the-restart"), "{up_log}");
        let gone_log = std::fs::read_to_string(log_file(&logs, 42, Some("ci/gone"))).unwrap();
        assert!(gone_log.contains("the-gone-job-ran-again"), "the gone job ran in its new box: {gone_log}");
        assert_eq!(gone_log.matches("the-gone-job-ran-again").count(), 1, "and ran once: {gone_log}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "all records are gone once the run ends");
        drop(holder);
    }

    #[test]
    fn an_unadopted_box_is_told_410_and_ends_its_job() {
        // mf-6ti review: a box that is not adopted must really stop. The feed answers its own
        // `alive` polling with 410 (the mf-b5a watchdog path), so the running job ends; no wicket
        // tool called "stop" is used.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, _spawns) = multi_restart_gateway(feed, children.path().to_path_buf());
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit("agent/mf-6ti-unadopted", Some("main"), "f");
        let script = "echo started > \"$MF_BOX/started\"\nwhile [ \"$(curl -s -o /dev/null -w '%{http_code}' --noproxy '*' \"$MF_FEED/alive\" 2>/dev/null)\" != 410 ]; do sleep 0.05; done\necho stopped > \"$MF_BOX/stopped\"\n";
        let (holder, old) = old_box(&f, feed, &gw, &sha, 42, children.path(), script);
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
        wait_for("the old box's job to start", || children.path().join("box0/started").exists().then_some(()));
        assert!(feed_alive(feed, &record.secret).is_ok(), "the box is alive before the restart");
        // The run concluded meanwhile, so its box is not adopted.
        let mut note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        note.status = "fail".into();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let (adoptions, _) = adopt_boxes(&f.forge, &[]);
        assert!(adoptions.is_empty(), "a finished run adopts no box");
        wait_for("the unadopted box's job to end after alive answered 410", || children.path().join("box0/stopped").exists().then_some(()));
        wait_for("the box to finish and post its exit", || (!children.path().join("box0/.mf-peak").exists()).then_some(()));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "the unadopted box's record is gone");
        drop(holder);
    }

    #[test]
    fn cancelling_an_adopted_boxs_run_stops_the_box() {
        // mf-mwwx: after a restart an adopted box's feed slot had no stop flag, so cancelling its
        // run (its branch moved on) left it running. Now its `alive` answers 410, as a box this
        // process started does, and the box stops.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, _spawns) = multi_restart_gateway(feed, children.path().to_path_buf());
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit_file("agent/mf-vgm", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let script = "echo started > \"$MF_BOX/started\"\nwhile [ \"$(curl -s -o /dev/null -w '%{http_code}' --noproxy '*' \"$MF_FEED/alive\" 2>/dev/null)\" != 410 ]; do sleep 0.05; done\necho stopped > \"$MF_BOX/stopped\"\nexit 1\n";
        let (holder, old) = old_box(&f, feed, &gw, &sha, 42, children.path(), script);
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
        wait_for("the old box's job to start", || children.path().join("box0/started").exists().then_some(()));
        feed.drop_slot(&record.secret);
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        wait_for("the adopted box's slot", || feed_alive(feed, &record.secret).ok().filter(|r| r.status() == 200).map(|_| ()));
        // Its branch moves on: the sweep cancels the run, and the adopted box is told to stop.
        f.commit("agent/mf-vgm", None, "g");
        assert!(cancel_unneeded(&forge) >= 1, "the adopted run is cancelled");
        wait_for("the adopted box to stop after alive answered 410", || children.path().join("box0/stopped").exists().then_some(()));
        let note = wait_for("the cancelled run's verdict", || {
            let n = f.forge.ci_note(&f.bare, &sha).ok().flatten()?;
            (n.status != "running" && n.status != "queued").then_some(n)
        });
        assert_eq!(note.status, "superseded", "{note:?}");
        drop(holder);
    }

    #[test]
    fn an_adopted_box_is_watched_by_the_ticker_with_no_job_thread_and_its_finished_jobs_stay_done() {
        // mf-8o9.3.3: an adopted box's end comes as an event, through its gateway's ticker: no job
        // thread waits for it. The resumed run's job that passed before the restart is not run again.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, spawns) = multi_restart_gateway(feed, children.path().to_path_buf());
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n  verify:\n    runs-on: default\n    steps:\n      - run: 'true'\n";
        let sha = f.commit_file("agent/mf-vgm", Some("main"), ".mf/workflows/ci.yml", workflow);
        let go = children.path().join("go");
        let script = format!("echo started > \"$MF_BOX/started\"\nwhile [ ! -e {go} ]; do sleep 0.05; done\necho after-the-restart\nexit 0\n", go = go.display());
        let (holder, old) = old_box(&f, feed, &gw, &sha, 42, children.path(), &script);
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        update_old_box(&f.forge.root.dir, &mut record, "old:gone", None);
        wait_for("the old box to fetch its payload and run", || children.path().join("box0/started").exists().then_some(()));
        feed.drop_slot(&record.secret);
        // Its other job had passed under the old server (the note's jobs are in the plan's order).
        let started = chrono::Utc::now().to_rfc3339();
        let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 42, "sha": sha, "ref": "refs/heads/agent/mf-vgm", "started": started,
            "log": "mf ci log 42", "pushed_by": "alex", "worker": "old:gone",
            "jobs": [
                { "job": "ci/test", "runs_on": "default", "status": "running", "attempt": 1, "started": started },
                { "job": "ci/verify", "runs_on": "default", "status": "pass", "summary": "exit 0 before the restart", "attempt": 1, "started": started }
            ]
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        // Waiting on its box: the ticker watches it, and no job thread does (other tests' jobs may
        // hold some for a moment, so the count is read until it is low, not once).
        wait_for("the ticker to watch the adopted box with no job thread", || (ci_spawn::watched_now(&gw) == 1 && ci_spawn::job_threads_now() == 0).then_some(()));
        std::fs::write(&go, "").unwrap();
        let done = wait_for("the resumed run's verdict", || {
            let n = f.forge.ci_note(&f.bare, &sha).ok().flatten()?;
            (n.status != "running" && n.status != "queued").then_some(n)
        });
        assert_eq!(done.status, "pass", "{done:?}");
        assert_eq!(done.jobs[1].summary.as_deref(), Some("exit 0 before the restart"), "the passed job kept its verdict: {done:?}");
        assert_eq!(spawns.lock().unwrap().len(), 1, "no new box: the passed job didn't run again: {:?}", *spawns.lock().unwrap());
        assert_eq!(ci_spawn::watched_now(&gw), 0);
        drop(holder);
    }

    #[test]
    fn a_run_with_one_box_running_and_one_ended_is_adopted_not_queued_again() {
        // mf-8o9.3.3: a run is never queued again while one of its boxes runs. The job whose box
        // ended while mf was down starts again in the resumed run.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let gw = adoption_gateway(&["run_old_up"]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit("agent/mf-8o9-half", Some("main"), "f");
        let started = chrono::Utc::now().to_rfc3339();
        let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 42, "sha": sha, "ref": "refs/heads/agent/mf-8o9-half", "started": started,
            "log": "mf ci log 42", "pushed_by": "alex", "worker": "old:gone",
            "jobs": [
                { "job": "ci/up", "runs_on": "default", "status": "running", "attempt": 1, "started": started, "box_started": started },
                { "job": "ci/gone", "runs_on": "default", "status": "running", "attempt": 1, "started": started, "box_started": started }
            ]
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let dirs = tempfile::tempdir().unwrap();
        let mk = |secret: &str, run_id: &str, job: &str| crate::store::SpawnBox {
            secret: secret.into(),
            worker: "old:gone".into(),
            run_id: run_id.into(),
            repo: "r".into(),
            git_ref: "refs/heads/agent/mf-8o9-half".into(),
            sha: sha.clone(),
            run: 42,
            job: job.into(),
            log: dirs.path().join(format!("{secret}.log")).display().to_string(),
            timeout_s: 60,
            started: 1,
            dir: dirs.path().join(format!("{secret}-dir")).display().to_string(),
            tarball: None,
            result: None,
            out: None,
            job_box: true,
            name: None,
            fetched: true,
            node: None,
            retry_of: None,
        };
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::spawn_box_add(&c, &mk("h1", "run_old_up", "ci/up")).unwrap();
        crate::store::spawn_box_add(&c, &mk("h2", "run_old_gone", "ci/gone")).unwrap();
        drop(c);
        let (adoptions, _) = adopt_boxes(&f.forge, &[]);
        assert_eq!(adoptions.len(), 1, "the run goes on with its running box");
        let a = &adoptions[0];
        assert_eq!(a.resume.boxes.keys().map(String::as_str).collect::<Vec<_>>(), ["ci/up"]);
        let gone = a.resume.note.jobs.iter().find(|j| j.job == "ci/gone").unwrap();
        assert_eq!((gone.status.as_str(), gone.box_started.as_deref()), ("queued", None), "the job whose box ended starts again: {gone:?}");
        assert!(matches!(feed_alive(feed, "h2"), Err(ureq::Error::Status(410, _))), "the ended box's record is stopped and forgotten");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let left: Vec<String> = crate::store::spawn_boxes(&c).unwrap().into_iter().map(|b| b.secret).collect();
        assert_eq!(left, ["h1"]);
        feed.drop_slot("h2");
    }

    #[test]
    fn a_running_box_wins_over_an_older_ended_record_for_the_same_job() {
        // Two rows for one job: the first (older) row's box ended while mf was away, the newer
        // row's box is still running. The running box is the one to adopt; the ended row is
        // stopped and forgotten, never chosen first by the rows' order.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let exit = serde_json::json!({
            "status": "succeeded", "cause": null, "note": null, "seconds": 0,
            "model_requests": 0, "input_tokens": 0, "cache_read_input_tokens": 0,
            "cache_creation_input_tokens": 0, "input_tokens_total": 0, "output_tokens": 0,
            "model_spent": { "requests": 0, "input_tokens": 0, "output_tokens": 0 },
            "pending_requests": []
        })
        .to_string();
        let gw = listed_adoption_gateway(vec![
            serde_json::json!({"run":"run_old_ended","name":"mf-ci-old","kind":"program","state":"succeeded","exit":exit,"meta":null,"started_at":1,"ended_at":2,"adopted_from":null,"survive_parent":null}),
            serde_json::json!({"run":"run_new_up","name":"mf-ci-new","kind":"program","state":"running","exit":null,"meta":null,"started_at":3,"ended_at":null,"adopted_from":null,"survive_parent":null}),
        ]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit("agent/mf-hg1.1-dupe", Some("main"), "f");
        let started = chrono::Utc::now().to_rfc3339();
        let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 42, "sha": sha, "ref": "refs/heads/agent/mf-hg1.1-dupe", "started": started,
            "log": "mf ci log 42", "pushed_by": "alex", "worker": "old:gone",
            "jobs": [{ "job": "ci/test", "runs_on": "default", "status": "running", "attempt": 1, "started": started, "box_started": started }]
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let dirs = tempfile::tempdir().unwrap();
        let mk = |secret: &str, run_id: &str, name: &str, started: i64| crate::store::SpawnBox {
            secret: secret.into(), worker: "old:gone".into(), run_id: run_id.into(), name: Some(name.into()), fetched: true,
            repo: "r".into(), git_ref: "refs/heads/agent/mf-hg1.1-dupe".into(), sha: sha.clone(), run: 42, job: "ci/test".into(),
            log: dirs.path().join(format!("{secret}.log")).display().to_string(), timeout_s: 60, started,
            dir: dirs.path().join(format!("{secret}-dir")).display().to_string(), tarball: None, result: None, out: None, job_box: true,
            node: None,
            retry_of: None,
        };
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::spawn_box_add_with_exit(&c, &mk("old", "run_old_ended", "mf-ci-old", 1), Some(0)).unwrap();
        crate::store::spawn_box_add(&c, &mk("new", "run_new_up", "mf-ci-new", 2)).unwrap();
        drop(c);
        let (adoptions, _) = adopt_boxes(&f.forge, &[]);
        assert_eq!(adoptions.len(), 1, "the run goes on");
        let a = &adoptions[0];
        assert_eq!(a.resume.boxes.get("ci/test").map(|b| b.secret.as_str()), Some("new"), "the running row is adopted, not the older ended one: {:?}", a.resume.boxes.keys().collect::<Vec<_>>());
        assert!(a.resume.ends.is_empty(), "no ended verdict is taken for the job");
        assert_eq!(a.resume.note.jobs[0].status, "running");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let left: Vec<String> = crate::store::spawn_boxes(&c).unwrap().into_iter().map(|b| b.secret).collect();
        assert_eq!(left, ["new"], "the older ended row is stopped and forgotten");
        feed.drop_slot("new");
    }

    #[test]
    fn a_restart_adopts_a_fetched_box_by_name_when_its_run_was_unknown() {
        // mf-hg1.3 review round 2: a row recorded before its run was learned (run_id '', name set,
        // fetched 1) is adopted by that name when wicket's children list it: one box, no second.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let gw = named_adoption_gateway(&[("run_old_named", "mf-ci-by-name")], true, false);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit("agent/mf-hg1.3-named", Some("main"), "f");
        let started = chrono::Utc::now().to_rfc3339();
        let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 42, "sha": sha, "ref": "refs/heads/agent/mf-hg1.3-named", "started": started,
            "log": "mf ci log 42", "pushed_by": "alex", "worker": "old:gone",
            "jobs": [{ "job": "ci/test", "runs_on": "default", "status": "running", "attempt": 1, "started": started, "box_started": started }]
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let dirs = tempfile::tempdir().unwrap();
        let row = crate::store::SpawnBox {
            secret: "s-named".into(), worker: "old:gone".into(), run_id: "".into(),
            name: Some("mf-ci-by-name".into()), fetched: true,
            repo: "r".into(), git_ref: "refs/heads/agent/mf-hg1.3-named".into(), sha: sha.clone(),
            run: 42, job: "ci/test".into(), log: dirs.path().join("named.log").display().to_string(), timeout_s: 60,
            started: 12345, dir: dirs.path().join("named-dir").display().to_string(), tarball: None, result: None, out: None, job_box: true,
            node: None,
            retry_of: None,
        };
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::spawn_box_add(&c, &row).unwrap();
        drop(c);
        let (adoptions, _) = adopt_boxes(&f.forge, &[]);
        assert_eq!(adoptions.len(), 1, "its fetched box is adopted, not stopped and started again");
        let a = &adoptions[0];
        let b = a.resume.boxes.get("ci/test").unwrap_or_else(|| panic!("criteria job adopted: {:?}", a.resume.boxes.keys().collect::<Vec<_>>()));
        assert_eq!((b.secret.as_str(), b.run_id.as_str()), ("s-named", "run_old_named"), "adopted by its name, its run learned from children");
        assert_eq!(a.resume.note.jobs[0].status, "running");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let rows = crate::store::spawn_boxes(&c).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].secret.as_str(), rows[0].run_id.as_str(), rows[0].started), ("s-named", "run_old_named", 12345), "the row keeps its secret and spawn start; its learned run is saved");
        assert!(rows[0].fetched);
        feed.drop_slot("s-named");
    }

    #[test]
    fn a_held_end_settles_a_named_unknown_run_box_when_children_fails_or_is_incomplete() {
        // mf-hg1.1 review round 4 must-fix: a failed or incomplete children answer must not make
        // an ended box look running once its held run_finished is already filed under its name.
        for (i, (case, complete, fail)) in [("children fails", true, true), ("children incomplete", false, false)].into_iter().enumerate() {
            let f = crate::testfx::fx();
            let feed = ci_spawn::Feed::shared(0).unwrap();
            let stamp = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
            let run_id = format!("run_01held{stamp}{i}");
            let name = format!("mf-ci-held-end-{stamp}-{i}");
            let secret = format!("s-held-end-{stamp}-{i}");
            let message = serde_json::json!({
                "message_id": format!("m-held-end-{stamp}-{i}"),
                "kind": "run_finished",
                "from": { "agent": name, "run": run_id },
                "body": { "status": "failed (exit status: 7)", "cause": null }
            })
            .to_string();
            let gw = named_adoption_gateway_with_message(&[], complete, fail, Some(message));
            std::fs::write(
                &f.forge.root.config,
                format!(
                    "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                    feed.port
                ),
            )
            .unwrap();
            let branch = format!("agent/mf-hg1.1-held-end-{stamp}-{i}");
            let sha = f.commit(&branch, Some("main"), "f");
            let started = chrono::Utc::now().to_rfc3339();
            let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
                "status": "running", "run": 42, "sha": sha, "ref": format!("refs/heads/{branch}"), "started": started,
                "log": "mf ci log 42", "pushed_by": "alex", "worker": "old:gone",
                "jobs": [{ "job": "ci/test", "runs_on": "default", "status": "running", "attempt": 1, "started": started }]
            }))
            .unwrap();
            f.forge.write_ci_note(&f.bare, &note).unwrap();
            let dirs = tempfile::tempdir().unwrap();
            let row = crate::store::SpawnBox {
                secret: secret.clone(), worker: "old:gone".into(), run_id: "".into(),
                name: Some(name.clone()), fetched: true,
                repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.clone(),
                run: 42, job: "ci/test".into(), log: dirs.path().join("held-end.log").display().to_string(), timeout_s: 60,
                started: 12345, dir: dirs.path().join("held-end-dir").display().to_string(), tarball: None, result: None, out: None, job_box: true,
                node: None,
                retry_of: None,
            };
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            crate::store::spawn_box_add(&c, &row).unwrap();
            drop(c);
            let (adoptions, _) = adopt_boxes(&f.forge, &[]);
            assert_eq!(adoptions.len(), 1, "{case}: the held end is adopted, not left running");
            let a = &adoptions[0];
            let end = a.resume.ends.get("ci/test").unwrap_or_else(|| panic!("{case}: a proved job end, ends are {:?}", a.resume.ends.keys().collect::<Vec<_>>()));
            assert_eq!(end.ended, ci_spawn::Ended::Exited(7), "{case}: the held run_finished proves exit 7");
            let b = a.resume.boxes.get("ci/test").unwrap_or_else(|| panic!("{case}: box record kept for the verdict, boxes {:?}", a.resume.boxes.keys().collect::<Vec<_>>()));
            assert_eq!((b.run_id.as_str(), b.name.as_deref()), (run_id.as_str(), Some(name.as_str())), "{case}: its run is learned from the message");
            assert_eq!(a.resume.note.jobs[0].status, "running", "{case}: the adopted verdict resumes the job");
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            let rows = crate::store::spawn_boxes(&c).unwrap();
            assert_eq!(rows.len(), 1, "{case}: row left for adopted_end to remove, not stopped unadopted");
            assert_eq!((rows[0].secret.as_str(), rows[0].run_id.as_str()), (secret.as_str(), run_id.as_str()));
            assert!(ci_spawn::take_ended_message(&run_id).is_none(), "{case}: the end was consumed once");
        }
    }

    #[test]
    fn a_restart_requeues_an_unfetched_box_whose_run_was_unknown_and_revokes_it() {
        // A row recorded before its run was learned and before it fetched is not adopted: the old
        // box is stopped (alive 410), its row goes, and the run is queued to ask again at once,
        // never beside the old box.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let gw = named_adoption_gateway(&[("run_old_named", "mf-ci-unfetched")], true, false);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit("agent/mf-hg1.3-unfetched", Some("main"), "f");
        let started = chrono::Utc::now().to_rfc3339();
        let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 42, "sha": sha, "ref": "refs/heads/agent/mf-hg1.3-unfetched", "started": started,
            "log": "mf ci log 42", "pushed_by": "alex", "worker": "old:gone",
            "jobs": [{ "job": "ci/test", "runs_on": "default", "status": "running", "attempt": 1, "started": started }]
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let dirs = tempfile::tempdir().unwrap();
        let row = crate::store::SpawnBox {
            secret: "s-unfetched".into(), worker: "old:gone".into(), run_id: "".into(),
            name: Some("mf-ci-unfetched".into()), fetched: false,
            repo: "r".into(), git_ref: "refs/heads/agent/mf-hg1.3-unfetched".into(), sha: sha.clone(),
            run: 42, job: "ci/test".into(), log: dirs.path().join("unfetched.log").display().to_string(), timeout_s: 60,
            started: 12345, dir: dirs.path().join("unfetched-dir").display().to_string(), tarball: None, result: None, out: None, job_box: true,
            node: None,
            retry_of: None,
        };
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::spawn_box_add(&c, &row).unwrap();
        drop(c);
        let (adoptions, _) = adopt_boxes(&f.forge, &[]);
        assert!(adoptions.is_empty(), "an unfetched box is never adopted: the job asks again");
        assert!(matches!(feed_alive(feed, "s-unfetched"), Err(ureq::Error::Status(410, _))), "its old secret is stopped (410) before another box is asked for");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "its row goes with it");
        drop(c);
        interrupted(&f.forge, chrono::Utc::now(), &[]).unwrap();
        let got = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!((got.status.as_str(), got.jobs[0].status.as_str()), ("queued", "queued"), "the run is queued again at once, not waiting a start cap: {got:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spool_waiting(&c).unwrap().iter().any(|j| j.sha == sha), "it is claimable again now");
        feed.drop_slot("s-unfetched");
    }

    #[test]
    fn an_incomplete_children_list_does_not_prove_an_unknown_box_absent() {
        // mf-hg1.3 review round 2: a partial children answer can't say our box isn't running. A
        // fetched row with an unknown run is adopted with its name kept, and the ticker looks its
        // run up after the restart, instead of stopping it and starting a second box.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let gw = named_adoption_gateway(&[("run_other", "mf-ci-other")], false, false);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit("agent/mf-hg1.3-partial", Some("main"), "f");
        let started = chrono::Utc::now().to_rfc3339();
        let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 42, "sha": sha, "ref": "refs/heads/agent/mf-hg1.3-partial", "started": started,
            "log": "mf ci log 42", "pushed_by": "alex", "worker": "old:gone",
            "jobs": [{ "job": "ci/test", "runs_on": "default", "status": "running", "attempt": 1, "started": started }]
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let dirs = tempfile::tempdir().unwrap();
        let row = crate::store::SpawnBox {
            secret: "s-partial".into(), worker: "old:gone".into(), run_id: "".into(),
            name: Some("mf-ci-partial".into()), fetched: true,
            repo: "r".into(), git_ref: "refs/heads/agent/mf-hg1.3-partial".into(), sha: sha.clone(),
            run: 42, job: "ci/test".into(), log: dirs.path().join("partial.log").display().to_string(), timeout_s: 60,
            started: 12345, dir: dirs.path().join("partial-dir").display().to_string(), tarball: None, result: None, out: None, job_box: true,
            node: None,
            retry_of: None,
        };
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::spawn_box_add(&c, &row).unwrap();
        drop(c);
        let (adoptions, _) = adopt_boxes(&f.forge, &[]);
        assert_eq!(adoptions.len(), 1, "not stopped on a partial answer: no second box beside it");
        let b = adoptions[0].resume.boxes.get("ci/test").unwrap();
        assert_eq!((b.secret.as_str(), b.run_id.as_str(), b.name.as_deref()), ("s-partial", "", Some("mf-ci-partial")), "kept under its secret and name, its run still to learn");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let rows = crate::store::spawn_boxes(&c).unwrap();
        assert_eq!(rows.len(), 1, "its row stays for the ticker to update");
        assert_eq!(rows[0].secret, "s-partial");
        feed.drop_slot("s-partial");
    }

    #[test]
    fn a_complete_children_list_without_the_unknown_box_does_not_adopt_it() {
        // Only a whole children answer proves absence (mf-hg1.3 review round 2): then the fetched
        // box whose name it doesn't list is stopped and its job starts again.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let gw = named_adoption_gateway(&[("run_other", "mf-ci-other")], true, false);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit("agent/mf-hg1.3-absent", Some("main"), "f");
        let started = chrono::Utc::now().to_rfc3339();
        let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 42, "sha": sha, "ref": "refs/heads/agent/mf-hg1.3-absent", "started": started,
            "log": "mf ci log 42", "pushed_by": "alex", "worker": "old:gone",
            "jobs": [{ "job": "ci/test", "runs_on": "default", "status": "running", "attempt": 1, "started": started }]
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let dirs = tempfile::tempdir().unwrap();
        let row = crate::store::SpawnBox {
            secret: "s-absent".into(), worker: "old:gone".into(), run_id: "".into(),
            name: Some("mf-ci-absent".into()), fetched: true,
            repo: "r".into(), git_ref: "refs/heads/agent/mf-hg1.3-absent".into(), sha: sha.clone(),
            run: 42, job: "ci/test".into(), log: dirs.path().join("absent.log").display().to_string(), timeout_s: 60,
            started: 12345, dir: dirs.path().join("absent-dir").display().to_string(), tarball: None, result: None, out: None, job_box: true,
            node: None,
            retry_of: None,
        };
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::spawn_box_add(&c, &row).unwrap();
        drop(c);
        let (adoptions, _) = adopt_boxes(&f.forge, &[]);
        assert!(adoptions.is_empty(), "name proven absent: the run starts again");
        assert!(matches!(feed_alive(feed, "s-absent"), Err(ureq::Error::Status(410, _))), "the absent old box is stopped");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "its row goes");
        feed.drop_slot("s-absent");
    }

    #[test]
    fn a_restart_whose_children_fails_adopts_a_fetched_box_whose_run_was_unknown() {
        // A failed question proves nothing either: a fetched box already running is adopted by
        // name (never stopped to start another beside it); known-run-only records keep the old
        // audited stop-and-requeue answer (restart_unasked tests).
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let gw = named_adoption_gateway(&[], true, true);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit("agent/mf-hg1.3-failed", Some("main"), "f");
        let started = chrono::Utc::now().to_rfc3339();
        let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 42, "sha": sha, "ref": "refs/heads/agent/mf-hg1.3-failed", "started": started,
            "log": "mf ci log 42", "pushed_by": "alex", "worker": "old:gone",
            "jobs": [{ "job": "ci/test", "runs_on": "default", "status": "running", "attempt": 1, "started": started }]
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let dirs = tempfile::tempdir().unwrap();
        let row = crate::store::SpawnBox {
            secret: "s-failed".into(), worker: "old:gone".into(), run_id: "".into(),
            name: Some("mf-ci-failed".into()), fetched: true,
            repo: "r".into(), git_ref: "refs/heads/agent/mf-hg1.3-failed".into(), sha: sha.clone(),
            run: 42, job: "ci/test".into(), log: dirs.path().join("failed.log").display().to_string(), timeout_s: 60,
            started: 12345, dir: dirs.path().join("failed-dir").display().to_string(), tarball: None, result: None, out: None, job_box: true,
            node: None,
            retry_of: None,
        };
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::spawn_box_add(&c, &row).unwrap();
        drop(c);
        let (adoptions, _) = adopt_boxes(&f.forge, &[]);
        assert_eq!(adoptions.len(), 1, "not stopped on a failed question: no second box beside it");
        let b = adoptions[0].resume.boxes.get("ci/test").unwrap();
        assert_eq!((b.secret.as_str(), b.run_id.as_str(), b.name.as_deref()), ("s-failed", "", Some("mf-ci-failed")));
        feed.drop_slot("s-failed");
    }

    /// A restart whose gateway answers `children` with an error, `children` (and `tools/list`
    /// with `tools`, when given): how often it was asked, the box's job log, and the run's
    /// `ci_unadopted` audit line, once mf gave up and queued the run again.
    fn restart_unasked(children: &'static str, tools: Option<&'static [&'static str]>) -> (usize, String, String, String) {
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let a = asked.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                let result = if v["method"] == "tools/list" {
                    let names = tools.expect("tools/list asked only after an unknown tool");
                    serde_json::json!({ "tools": names.iter().map(|n| serde_json::json!({ "name": n, "inputSchema": {} })).collect::<Vec<_>>() })
                } else {
                    let (err, text) = match v["params"]["name"].as_str().unwrap() {
                        "expose" => (false, "exposed".to_string()),
                        "children" => {
                            a.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            (true, children.to_string())
                        }
                        other => panic!("unexpected tool {other}"),
                    };
                    serde_json::json!({ "isError": err, "content": [{ "type": "text", "text": text }] })
                };
                let resp = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": result });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        let gw = format!("http://127.0.0.1:{port}/mcp");
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit("agent/mf-8o9-unasked", Some("main"), "f");
        let dirs = tempfile::tempdir().unwrap();
        let log = dirs.path().join("u1.log");
        let b = crate::store::SpawnBox {
            secret: "u1".into(),
            worker: "old:gone".into(),
            run_id: "run_old_unasked".into(),
            repo: "r".into(),
            git_ref: "refs/heads/agent/mf-8o9-unasked".into(),
            sha: sha.clone(),
            run: 42,
            job: "ci/test".into(),
            log: log.display().to_string(),
            timeout_s: 60,
            started: 1,
            dir: dirs.path().join("u1-dir").display().to_string(),
            tarball: None,
            result: None,
            out: None,
            job_box: true,
            name: None,
            fetched: true,
            node: None,
            retry_of: None,
        };
        crate::store::spawn_box_add(&crate::store::open(&f.forge.root.dir).unwrap(), &b).unwrap();
        let (adoptions, _) = adopt_boxes(&f.forge, &[]);
        assert!(adoptions.is_empty());
        let said = std::fs::read_to_string(&log).unwrap();
        let (audit, _) = crate::audit::read(&f.bare).unwrap();
        let line = audit.lines().find(|l| l.contains("\"ci_unadopted\"")).unwrap_or_else(|| panic!("an audit event: {audit}")).to_string();
        feed.drop_slot("u1");
        (asked.load(std::sync::atomic::Ordering::SeqCst), said, line, sha)
    }

    #[test]
    fn a_restart_that_cannot_ask_wicket_for_its_boxes_says_why_in_the_audit_and_job_logs() {
        // mf-8o9.3.3: wicket's `children` is asked again before mf gives up; when it gives up the
        // runs are queued again as before, but never silently.
        let (asked, said, line, sha) = restart_unasked("the control host is unreachable", None);
        assert_eq!(asked, 3, "asked three times before giving up");
        assert!(said.contains("couldn't ask wicket which of its boxes still run") && said.contains("the control host is unreachable"), "{said}");
        assert!(line.contains(&sha) && line.contains("couldn't ask wicket"), "{line}");
    }

    #[test]
    fn a_restart_whose_gateway_has_no_children_tool_asks_once_and_says_which_tools_it_has() {
        // mf-eanc: wicket answered `unknown tool children` at every restart, and mf asked twice
        // more as if it were passing; asking again can't mend it, and the log said nothing of
        // what the gateway does offer mf's box.
        let (asked, said, line, sha) = restart_unasked("unknown tool children", Some(&["spawn", "expose", "await_message"]));
        assert_eq!(asked, 1, "a gateway without the tool isn't asked again");
        for s in [&said, &line] {
            assert!(s.contains("unknown tool children") && s.contains("no `children` tool") && s.contains("spawn, expose, await_message"), "{s}");
        }
        assert!(line.contains(&sha), "{line}");
    }

    #[test]
    fn a_restart_adopts_running_boxes_while_other_jobs_wait_and_stops_the_rest() {
        // mf-6ti: a run with one job's box still running and another job still waiting for room
        // used to be queued whole; now the running box is adopted, the waiting job is left to be
        // started new by the resumed run, and any recorded box that isn't adopted is stopped.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let gw = adoption_gateway(&["run_old_first", "run_old_fetch", "run_old_other"]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit("agent/mf-6ti", Some("main"), "f");
        let started = chrono::Utc::now().to_rfc3339();
        let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 42, "sha": sha, "ref": "refs/heads/agent/mf-6ti", "started": started,
            "log": "mf ci log 42", "pushed_by": "alex", "worker": "old:gone",
            "jobs": [
                { "job": "ci/first", "runs_on": "default", "status": "running", "attempt": 1, "started": started },
                { "job": "ci/second", "runs_on": "default", "status": "running", "attempt": 1, "started": started }
            ]
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let dirs = tempfile::tempdir().unwrap();
        let mk = |secret: &str, run_id: &str, job: &str, job_box: bool, run: i64| crate::store::SpawnBox {
            secret: secret.into(),
            worker: "old:gone".into(),
            run_id: run_id.into(),
            repo: "r".into(),
            git_ref: "refs/heads/agent/mf-6ti".into(),
            sha: sha.clone(),
            run,
            job: job.into(),
            log: dirs.path().join(format!("{secret}.log")).display().to_string(),
            timeout_s: 60,
            started: 1,
            dir: dirs.path().join(format!("{secret}-dir")).display().to_string(),
            tarball: None,
            result: None,
            out: None,
            job_box,
            name: None,
            fetched: true,
            node: None,
            retry_of: None,
        };
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let first = mk("s1", "run_old_first", "ci/first", true, 42);
        crate::store::spawn_box_add(&c, &first).unwrap();
        // A fetch box of this run, and a job box of another run of the commit: neither is adopted.
        crate::store::spawn_box_add(&c, &mk("s2", "run_old_fetch", "ci/first", false, 42)).unwrap();
        crate::store::spawn_box_add(&c, &mk("s3", "run_old_other", "ci/first", true, 41)).unwrap();
        drop(c);

        let (adoptions, keep) = adopt_boxes(&f.forge, &[]);
        assert_eq!(adoptions.len(), 1, "the run is resumed, not queued whole");
        let a = &adoptions[0];
        assert_eq!(a.repo, "r");
        assert_eq!(a.sha, sha);
        assert_eq!(a.resume.boxes.keys().map(String::as_str).collect::<Vec<_>>(), ["ci/first"], "only the running job box is adopted; the waiting job starts new");
        assert_eq!(a.resume.boxes["ci/first"].secret, "s1");
        assert_eq!(keep, vec![PathBuf::from(&first.dir)], "only the adopted box's working directory is kept");
        for secret in ["s2", "s3"] {
            assert!(matches!(feed_alive(feed, secret), Err(ureq::Error::Status(410, _))), "unadopted box {secret} is told 410 by the feed");
        }
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let left: Vec<String> = crate::store::spawn_boxes(&c).unwrap().into_iter().map(|b| b.secret).collect();
        assert_eq!(left, ["s1"], "only the adopted box is still on record");
        feed.drop_slot("s2");
        feed.drop_slot("s3");
        let after = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(after.status, "running");
        assert_eq!(after.worker.as_deref(), Some(me()), "the resumed run belongs to this worker");
    }

    #[test]
    fn recovery_reads_every_note_of_a_repo_in_one_batch_not_one_read_per_run() {
        // mf-tbi2: recovery read each CI note on its own; git::notes_for reads them all in two git
        // processes. Counted, not timed: no per-run read, one batch for the repo, however many runs.
        let f = crate::testfx::fx();
        let mut shas = vec![];
        for i in 0..40 {
            let b = format!("agent/mf-tbi2-{i:02}");
            let sha = f.commit_file(&b, Some("main"), &format!("f{i}"), "x");
            f.note_on(&sha, &format!("refs/heads/{b}"), "pass", 1, "2000-01-01T00:00:00Z");
            shas.push(sha);
        }
        let (shows, reads) = (crate::git::NOTE_SHOWS.with(|n| n.get()), crate::git::NOTES_READS.with(|n| n.get()));
        let (marked, _) = interrupted(&f.forge, chrono::Utc::now(), &[]).unwrap();
        let shows = crate::git::NOTE_SHOWS.with(|n| n.get()) - shows;
        let reads = crate::git::NOTES_READS.with(|n| n.get()) - reads;
        // Finished runs: recovery reads each note and has nothing to write, so the counts are the read's own.
        assert_eq!(marked, 0);
        assert_eq!(reads, 1, "one batched read of the repo's notes");
        assert_eq!(shows, 0, "no note read on its own for the {} runs", shas.len());
    }

    #[test]
    fn a_restart_cuts_off_a_job_waiting_for_room_however_often_and_it_still_runs_again() {
        // 2026-12-13: jobs waiting for room were cut off by each of a night's restarts; past
        // REQUEUE_MAX they ended as errors, though no box of theirs had run. Only a job whose box
        // started counts toward the cap.
        let f = crate::testfx::fx();
        let write = |branch: &str, box_started: Option<&str>| {
            let sha = f.commit(branch, Some("main"), branch.trim_start_matches("agent/"));
            let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({
                "status": "running", "run": 7, "sha": sha, "ref": format!("refs/heads/{branch}"), "started": "2000-01-01T00:00:00Z",
                "log": "mf ci log 7", "pushed_by": "alex",
                "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "running", "attempt": REQUEUE_MAX, "box_started": box_started }],
            }))
            .unwrap();
            f.forge.write_ci_note(&f.bare, &n).unwrap();
            sha
        };
        let waiting = write("agent/waiting", None);
        let ran = write("agent/ran", Some("2000-01-01T00:01:00Z"));
        interrupted(&f.forge, chrono::Utc::now(), &[]).unwrap();
        let w = f.forge.ci_note(&f.bare, &waiting).unwrap().unwrap();
        assert_eq!((w.status.as_str(), w.summary.as_deref()), ("queued", Some(REQUEUED)), "never had a box: queued again {w:?}");
        let r = f.forge.ci_note(&f.bare, &ran).unwrap().unwrap();
        assert_eq!(r.status, "error", "its box ran, cut off REQUEUE_MAX times: it ends {r:?}");
    }

    #[test]
    fn a_run_a_restart_cut_off_keeps_its_place_in_the_spool() {
        // mf-8o9.3.3: the run goes back to waiting in the row the gone worker had claimed, so it is
        // still ahead of a run pushed after it (a new row was the newest, and a branch pushed
        // meanwhile went first; its place in the line is its row's id).
        let f = crate::testfx::fx();
        let first = f.commit("agent/cut", Some("main"), "cut");
        let later = f.commit("agent/later", Some("main"), "later");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let job = |branch: &str, sha: &str| crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.into(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        crate::store::spool_add(&c, &job("agent/cut", &first)).unwrap();
        let (id, _) = crate::store::spool_claim(&c, "old:gone", i64::MAX).unwrap().unwrap();
        crate::store::spool_add(&c, &job("agent/later", &later)).unwrap();
        let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 9, "sha": first, "ref": "refs/heads/agent/cut", "started": "2000-01-01T00:00:00Z",
            "log": "mf ci log 9", "pushed_by": "alex", "worker": "old:gone",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "running", "attempt": 1, "started": "2000-01-01T00:00:00Z", "box_started": "2000-01-01T00:00:01Z" }],
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
        let (marked, _) = interrupted(&f.forge, chrono::Utc::now(), &[me().to_string()]).unwrap();
        assert_eq!(marked, 1);
        crate::store::spool_drop_claims_but(&c, &[me().to_string()]).unwrap();
        let waiting: Vec<String> = crate::store::spool_waiting(&c).unwrap().into_iter().map(|j| j.sha).collect();
        assert_eq!(waiting, vec![first.clone(), later], "the cut-off run first, once");
        let (again, j) = crate::store::spool_claim(&c, me(), i64::MAX).unwrap().unwrap();
        assert_eq!((again, j.sha), (id, first), "in the row it had: its place");
    }

    /// A run of `sha` claimed by a worker now gone, with a note as that worker left it: queued,
    /// its box never started, taken `ago` before the restart (mf-w82b).
    fn cut_before_its_box(f: &crate::testfx::Fx, c: &rusqlite::Connection, sha: &str, run: u64, ago: Duration) {
        let (_, j) = crate::store::spool_claim(c, "old:gone", i64::MAX).unwrap().unwrap();
        assert_eq!(j.sha, sha, "the cut-off run is the one claimed");
        let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "queued", "run": run, "sha": sha, "ref": "refs/heads/agent/cut", "started": (chrono::Utc::now() - chrono::Duration::from_std(ago).unwrap()).to_rfc3339(),
            "log": format!("mf ci log {run}"), "pushed_by": "alex", "worker": "old:gone",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "queued", "attempt": 1, "started": "2000-01-01T00:00:00Z" }],
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
        interrupted(&f.forge, chrono::Utc::now(), &[me().to_string()]).unwrap();
        crate::store::spool_drop_claims_but(c, &[me().to_string()]).unwrap();
    }

    /// A spawn-sandbox run of one passing job whose threads named in `refused` the OS refuses,
    /// for the whole run (`for_a_while` None) or its first moments (mf-w82b): it still passes.
    fn a_spawn_run_passes_with_threads_refused(refused: &'static [&'static str], for_a_while: Option<Duration>) {
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let t = tempfile::tempdir().unwrap();
        let (gw, spawns) = ci_spawn::passing_gateway(feed, t.path().join("boxes"), &fake_fetch_bin(t.path(), 0), None);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"2g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n",
                port = feed.port
            ),
        )
        .unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n";
        let sha = f.commit_file("agent/mf-w82b-refused", Some("main"), ".mf/workflows/ci.yml", workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-w82b-refused".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        let refusal = ci_spawn::refuse_spawn(refused);
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|sc| {
            let h = sc.spawn(|| {
                run_commit(&f.forge, &job, None).unwrap();
                done.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            if let Some(d) = for_a_while {
                std::thread::sleep(d);
                drop(refusal);
                // As the dispatcher does on each pass: what the refusal left unstarted starts.
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    crate::ci::kick_deferred();
                    ci_spawn::kick_tickers();
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            h.join().unwrap();
        });
        assert_eq!(f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().status, "pass", "refused {refused:?}");
        assert_eq!(spawns.lock().unwrap().len(), 1, "one job box, asked for once");
    }

    /// Runs one job of `script` in `sandbox` ("spawn" or "none") on a branch whose `old.txt`
    /// changed from main's two commits back; its run's status and its job logs. With `candidate`,
    /// the commit run is under refs/mf/queue and on no branch, and `candidate` says whether the job
    /// names that ref, as a merge queue's run does.
    fn a_job_reading_history(sandbox: &str, candidate: Option<bool>, script: &str) -> (String, String) {
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let t = tempfile::tempdir().unwrap();
        let (gw, _spawns) = ci_spawn::passing_gateway(feed, t.path().join("boxes"), &fake_fetch_bin(t.path(), 0), None);
        let spawn = format!("[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n", port = feed.port);
        let (spawn, size) = if sandbox == "spawn" { (spawn.as_str(), "memory = \"2g\"\ncpus = 1\n") } else { ("", "") };
        std::fs::write(&f.forge.root.config, format!("[ci]\nsandbox = \"{sandbox}\"\njobs = 1\ntimeout_s = 60\n{size}[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n{spawn}")).unwrap();
        f.commit_file("main", None, "old.txt", "main's\n");
        let branch = "agent/mf-ggmp-history";
        f.commit_file(branch, Some("main"), "old.txt", "the branch's\n");
        let workflow = format!("jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n{}", script.lines().map(|l| format!("          {l}\n")).collect::<String>());
        let mut sha = f.commit_file(branch, None, ".mf/workflows/ci.yml", &workflow);
        if candidate.is_some() {
            f.commit_file("built", Some("main"), "old.txt", "the candidate's\n");
            sha = f.commit_file("built", None, ".mf/workflows/ci.yml", &workflow);
            for args in [&["update-ref", "refs/mf/queue/1", &sha][..], &["update-ref", "-d", "refs/heads/built"]] {
                assert!(Command::new("git").arg("-C").arg(&f.bare).args(args).status().unwrap().success());
            }
        }
        let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: (candidate == Some(true)).then(|| "refs/mf/queue/1".into()) };
        run_commit(&f.forge, &job, None).unwrap();
        fn files(d: &Path) -> Vec<PathBuf> {
            std::fs::read_dir(d).into_iter().flatten().flatten().flat_map(|e| if e.path().is_dir() { files(&e.path()) } else { vec![e.path()] }).collect()
        }
        let logs: String = files(&f.forge.root.dir.join("logs")).iter().map(|p| std::fs::read_to_string(p).unwrap_or_default()).collect();
        (f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().status, logs)
    }

    #[test]
    fn a_spawned_jobs_partial_checkout_reads_old_blobs_from_its_origin_through_the_feed() {
        // mf-ggmp: the box's checkout holds every commit and tree but only its commit's blobs; the
        // old ones come from its own repo through the job feed, which advertises no ref and takes
        // no push.
        let script = r#"set -eux
test "$(git config remote.origin.promisor)" = true
test "$(git config remote.origin.url)" = "$MF_FEED/origin"
git rev-list --objects --missing=print HEAD~2 | grep -q '^?'
test "$(git show HEAD~2:old.txt)" = "main's"
git diff --stat main -- old.txt | grep -q old.txt
git log -p -3 > /dev/null
test -z "$(git ls-remote origin)"
! git rev-list --objects --missing=print HEAD~2 | grep '^?.*'"$(git rev-parse HEAD~2:old.txt)"
! git push origin HEAD:refs/heads/x
"#;
        let (status, logs) = a_job_reading_history("spawn", None, script);
        assert_eq!(status, "pass", "{logs}");
    }

    #[test]
    fn a_spawned_jobs_checkout_fetches_no_history_twice() {
        // mf-0eht: a commit packed twice is history sent again. A candidate comes with the clone, in
        // its one pack of commits; a commit on no branch that no ref was named for is fetched after
        // it, with only what the clone doesn't have.
        for (candidate, text, packs) in [(Some(true), "the candidate's", 1), (None, "the branch's", 1), (Some(false), "the candidate's", 2)] {
            let script = format!(
                r#"set -eux
test "$(git rev-parse HEAD)" = "$MF_SHA"
test "$(cat old.txt)" = "{text}"
for i in .git/objects/pack/*.idx; do git verify-pack -v "$i"; done > ../packed
test -z "$(awk '$2 == "commit" {{ print $1 }}' ../packed | sort | uniq -d)"
test "$(for i in .git/objects/pack/*.idx; do git verify-pack -v "$i" | grep ' commit ' >/dev/null && echo; done | wc -l)" -eq {packs}
test "$(git show main:old.txt)" = "main's"
"#
            );
            let (status, logs) = a_job_reading_history("spawn", candidate, &script);
            assert_eq!(status, "pass", "candidate {candidate:?}: {logs}");
        }
    }

    #[test]
    fn a_local_jobs_checkout_stays_whole() {
        // mf-ggmp: a sandbox with no feed (here none; bwrap and wicket alike) has nothing to fetch
        // missing blobs from, so its checkout keeps them all, and no origin.
        let script = "set -eux\n! git config remote.origin.url\n! git rev-list --objects --missing=print --all | grep '^?'\ntest \"$(git show HEAD~2:old.txt)\" = \"main's\"\n";
        let (status, logs) = a_job_reading_history("none", None, script);
        assert_eq!(status, "pass", "{logs}");
    }

    #[test]
    fn a_job_boxs_turn_and_its_end_with_no_thread_run_where_they_are() {
        // mf-w82b: Waiting::turn and the ticker's end of a box run inline when refused a thread.
        a_spawn_run_passes_with_threads_refused(&["a job box's turn", "an ended job box"], None);
    }

    #[test]
    fn a_granted_job_with_no_thread_is_granted_again_once_there_is_one() {
        // mf-w82b review: left alone it held its prepare place and its run never ended.
        a_spawn_run_passes_with_threads_refused(&["a granted job"], Some(Duration::from_secs(1)));
    }

    #[test]
    fn a_ticker_with_no_thread_starts_once_there_is_one() {
        // mf-w82b: the ticker's started flags stay false, and the next event or the dispatcher's
        // kick (its box's last event may have come meanwhile) starts it.
        a_spawn_run_passes_with_threads_refused(&["a ticker", "a ticker's reader"], Some(Duration::from_secs(1)));
    }

    #[test]
    fn a_local_job_with_no_thread_waits_and_runs_once_there_is_one_even_with_no_deferred_ticker() {
        // mf-w82b review: launch's refusal deferred the run, whose ticker was a bare spawn under the
        // run's lock. Both refused: the run waits, nothing panics, and the dispatcher's kick starts
        // the ticker once threads come back.
        let f = crate::testfx::fx();
        std::fs::write(&f.forge.root.config, "[ci]\nsandbox = \"none\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/bin:/bin\"\nHOME = \"/tmp\"\n").unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n";
        let sha = f.commit_file("agent/mf-w82b-launch", Some("main"), ".mf/workflows/ci.yml", workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-w82b-launch".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        let refusal = ci_spawn::refuse_spawn(&["a job", "the deferred runs' ticker"]);
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|sc| {
            let h = sc.spawn(|| {
                run_commit(&f.forge, &job, None).unwrap();
                done.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            std::thread::sleep(Duration::from_secs(1));
            assert!(!done.load(std::sync::atomic::Ordering::SeqCst), "it waits while refused");
            drop(refusal);
            // As the dispatcher does on each pass.
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                crate::ci::kick_deferred();
                std::thread::sleep(Duration::from_millis(100));
            }
            h.join().unwrap();
        });
        assert_eq!(f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().status, "pass");
    }

    /// Well within QUICK_CUT: a restart soon after the run was taken.
    const SOON: Duration = Duration::from_secs(10);

    #[test]
    fn a_run_that_waited_long_before_each_restart_is_queued_again_however_many_there_were() {
        // mf-w82b review: deploys hours apart cutting a long wait short aren't a loop (the
        // 2026-12-13 night mf-8o9.2 fixed). Only restarts soon after the run was taken count.
        let f = crate::testfx::fx();
        let cut = f.commit("agent/cut", Some("main"), "cut");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::spool_add(&c, &crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/cut".into(), sha: cut.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None }).unwrap();
        // Two quick ones count; a long wait starts the count again.
        cut_before_its_box(&f, &c, &cut, 1, SOON);
        cut_before_its_box(&f, &c, &cut, 2, SOON);
        for run in 3..=(4 + crate::ci_workers::NEVER_STARTED_MAX as u64) {
            cut_before_its_box(&f, &c, &cut, run, crate::ci_workers::QUICK_CUT * 2);
            assert!(crate::store::spool_holds(&c, "r", &cut).unwrap(), "restart {run} after a long wait: queued again");
            assert_eq!(crate::store::spool_requeues(&c, "r", "refs/heads/agent/cut", &cut).unwrap(), 0, "its count starts again");
        }
    }

    #[test]
    fn a_run_whose_box_had_started_keeps_its_place_and_its_restarts_count_only_against_requeue_max() {
        // mf-w82b review: the started-box path (mf-26g) went through the same spool_requeue, so it
        // bumped the quick-restart count and went to the back from its second time.
        let f = crate::testfx::fx();
        let cut = f.commit("agent/cut", Some("main"), "cut");
        let later = f.commit("agent/later", Some("main"), "later");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let job = |branch: &str, sha: &str| crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.into(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        crate::store::spool_add(&c, &job("agent/cut", &cut)).unwrap();
        let original = crate::store::spool_last_id(&c).unwrap();
        crate::store::spool_add(&c, &job("agent/later", &later)).unwrap();
        // A different ref at the same SHA (and a fresh request on the very same ref) must not
        // stand in for the interrupted claim, whose original id is its GitHub restart lineage.
        crate::store::spool_add(&c, &job("agent/also-cut", &cut)).unwrap();
        crate::store::spool_add(&c, &job("agent/cut", &cut)).unwrap();
        for (run, attempt) in [(1u64, 1u32), (2, 2)] {
            let (id, j) = crate::store::spool_claim(&c, "old:gone", i64::MAX).unwrap().unwrap();
            assert_eq!((id, j.sha), (original, cut.clone()));
            assert_eq!(crate::store::spool_lineage(&c, id).unwrap(), original);
            let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({
                "status": "running", "run": run, "sha": cut, "ref": "refs/heads/agent/cut", "started": chrono::Utc::now().to_rfc3339(),
                "log": format!("mf ci log {run}"), "pushed_by": "alex", "worker": "old:gone",
                "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "running", "attempt": attempt, "started": chrono::Utc::now().to_rfc3339(), "box_started": chrono::Utc::now().to_rfc3339() }],
            }))
            .unwrap();
            f.forge.write_ci_note(&f.bare, &n).unwrap();
            interrupted(&f.forge, chrono::Utc::now() + chrono::Duration::seconds(1), &[me().to_string()]).unwrap();
            crate::store::spool_drop_claims_but(&c, &[me().to_string()]).unwrap();
            let waiting: Vec<String> = crate::store::spool_waiting(&c).unwrap().into_iter().map(|j| j.git_ref).collect();
            assert_eq!(waiting, ["refs/heads/agent/cut", "refs/heads/agent/later", "refs/heads/agent/also-cut", "refs/heads/agent/cut"], "restart {run}: it keeps its place among distinct requests");
            assert_eq!(crate::store::spool_requeues(&c, "r", "refs/heads/agent/cut", &cut).unwrap(), 0, "restart {run}: not a quick-restart count");
        }
    }

    #[test]
    fn a_run_a_restart_cut_off_again_goes_to_the_back_of_the_spool() {
        // mf-w82b: kept at the front, a run that stops the server would be taken first after every
        // restart. The first requeue keeps its place; the second sends it behind what came later.
        let f = crate::testfx::fx();
        let cut = f.commit("agent/cut", Some("main"), "cut");
        let later = f.commit("agent/later", Some("main"), "later");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let job = |branch: &str, sha: &str| crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.into(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        crate::store::spool_add(&c, &job("agent/cut", &cut)).unwrap();
        crate::store::spool_add(&c, &job("agent/later", &later)).unwrap();
        let waiting = |c: &rusqlite::Connection| crate::store::spool_waiting(c).unwrap().into_iter().map(|j| j.sha).collect::<Vec<_>>();
        cut_before_its_box(&f, &c, &cut, 1, SOON);
        assert_eq!(waiting(&c), vec![cut.clone(), later.clone()], "the first time, it keeps its place");
        cut_before_its_box(&f, &c, &cut, 2, SOON);
        assert_eq!(waiting(&c), vec![later, cut.clone()], "the second time, it goes to the back");
        assert_eq!(crate::store::spool_requeues(&c, "r", "refs/heads/agent/cut", &cut).unwrap(), 2, "its count goes with it");
    }

    #[test]
    fn a_run_cut_off_before_its_box_on_every_restart_ends_after_the_cap_and_says_why() {
        // mf-w82b (2026-12-21): a run that never got a box was queued again on every restart with
        // no cap (REQUEUE_MAX counts started boxes only), so one that stops the server looped.
        let f = crate::testfx::fx();
        let cut = f.commit("agent/cut", Some("main"), "cut");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::spool_add(&c, &crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/cut".into(), sha: cut.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None }).unwrap();
        for run in 1..=crate::ci_workers::NEVER_STARTED_MAX as u64 {
            cut_before_its_box(&f, &c, &cut, run, SOON);
            assert!(crate::store::spool_holds(&c, "r", &cut).unwrap(), "restart {run}: queued again");
        }
        cut_before_its_box(&f, &c, &cut, 99, SOON);
        assert!(!crate::store::spool_holds(&c, "r", &cut).unwrap(), "past the cap it isn't queued again");
        let n = f.forge.ci_note(&f.bare, &cut).unwrap().unwrap();
        let why = crate::ci_workers::restarts_before_a_box();
        assert_eq!((n.status.as_str(), n.summary.as_deref()), ("error", Some(why.as_str())), "{n:?}");
        assert_eq!(n.jobs[0].summary.as_deref(), Some(why.as_str()), "{n:?}");
    }

    #[test]
    fn a_repo_recovery_cannot_read_leaves_the_other_repos_runs_recovered() {
        // mf-kf7v: recovery stopped at the first repo or run it couldn't handle (`?` in its loop),
        // so every run after it stayed "queued" with no spool row, restart after restart
        // (2026-12-21: wicket's merge-queue candidate, run 7736). Each is recovered on its own.
        let f = crate::testfx::fx();
        let sha = f.commit("agent/waiting", Some("main"), "waiting");
        let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "queued", "run": 8, "sha": sha, "ref": "refs/heads/agent/waiting", "started": "2000-01-01T00:00:00Z",
            "log": "mf ci log 8", "pushed_by": "mf-queue", "worker": "old:gone",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "queued", "started": "2000-01-01T00:00:00Z" }],
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
        // A directory in repos/ that is no repo mf can name, listed before "r".
        std::fs::create_dir_all(f.forge.root.repos_dir().join("a b.git")).unwrap();
        let (marked, _) = interrupted(&f.forge, chrono::Utc::now(), &[]).unwrap();
        assert_eq!(marked, 0, "waiting for a box is not an interruption");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spool_waiting(&c).unwrap().iter().any(|j| j.sha == sha), "r's waiting run is in the spool again");
    }

    #[test]
    fn a_restart_requeues_a_run_that_never_had_a_box_without_marking_or_counting_it() {
        // mf-8o9.2: a queued run only waited for a box, so nothing of it was cut off: it goes back
        // to the spool as it was, with no "the server stopped during this run" and no count.
        let f = crate::testfx::fx();
        let sha = f.commit("agent/never", Some("main"), "never");
        let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "queued", "run": 8, "sha": sha, "ref": "refs/heads/agent/never", "started": "2000-01-01T00:00:00Z",
            "log": "mf ci log 8", "pushed_by": "alex", "summary": "2nd in line: needs 4g/4",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "queued", "attempt": REQUEUE_MAX, "started": "2000-01-01T00:00:00Z" }],
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
        let (marked, _) = interrupted(&f.forge, chrono::Utc::now(), &[]).unwrap();
        assert_eq!(marked, 0, "waiting for a box is not an interruption");
        let after = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!((after.status.as_str(), after.summary.as_deref(), after.jobs[0].status.as_str()), ("queued", Some("2nd in line: needs 4g/4"), "queued"), "{after:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spool_waiting(&c).unwrap().iter().any(|j| j.sha == sha), "it is in the spool again");
    }

    #[test]
    fn a_job_whose_setup_fails_twice_ends_as_mfs_own_error_in_its_summary_and_its_result() {
        // mf-cgr: mf's own setup failing twice is still mf's, never the job's. The summary says so
        // and the job's result says `mf_setup`, which the merge queue reads to test a candidate
        // again rather than drop it (2026-12-11: one packing failure dropped 69 wicket candidates).
        let f = crate::testfx::fx();
        // The process has one job feed, on one port; it's this test's [ci.spawn] feed_port.
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let (gw, asks) = crate::ci_spawn::box_gateway(feed, f.d.path().join("boxes"), [
            crate::ci_spawn::BoxPlan { spawn: Some("n1"), end: None, fails: false, timeout: false },
            crate::ci_spawn::BoxPlan { spawn: Some("n1"), end: None, fails: false, timeout: false },
        ]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n",
                port = feed.port
            ),
        )
        .unwrap();
        crate::ci_spawn::fail_packing(&f.forge.root.work_dir(), 2, "tar: ./.mf-fetched.tar: file changed as we read it");
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n";
        let sha = f.commit_file("agent/mf-cgr-setup", Some("main"), ".mf/workflows/ci.yml", workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-cgr-setup".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(note.status, "error", "{note:?}");
        let j = &note.jobs[0];
        let summary = j.summary.as_deref().unwrap_or_default();
        assert!(summary.starts_with("mf: packing the job: tar: "), "the summary says it is mf's: {summary}");
        assert_eq!(j.mf_setup, Some(true), "the result records that it is mf's: {j:?}");
        assert_eq!(note.cause.as_ref().map(|c| (c.cause.as_str(), c.kind.as_deref())), Some((crate::ci_causes::INFRA, Some(crate::ci_causes::SETUP))), "its cause, at its end (mf-pg06.7): {note:?}");
        assert!(asks.lock().unwrap().is_empty(), "no box was ever spawned: the failure was mf's setup, before it");
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), note.run, Some("ci/test"))).unwrap();
        assert_eq!(log.matches("microforge: retried: mf's own setup failed").count(), 1, "retried once, then reported: {log}");
    }

    /// One run of `workflow` on main, or a branch, over boxes that end as `plans` say: the run's
    /// note, its job's log, the nodes each spawn avoided and the failures counted against n1.
    fn time_limit_case<const N: usize>(git_ref: &str, workflow: &str, plans: [crate::ci_spawn::BoxPlan; N]) -> (CiNote, String, Vec<Vec<String>>, Option<String>) {
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let (gw, asks) = crate::ci_spawn::box_gateway(feed, f.d.path().join("boxes-limit"), plans);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n",
                port = feed.port
            ),
        )
        .unwrap();
        let workflow = workflow.replace("MARKER", &f.d.path().join("ran-once").display().to_string());
        // Main had the workflow before this commit, so a publishing job of it publishes (mf-spl.6).
        let before = f.commit_file(git_ref, Some("main"), ".mf/workflows/ci.yml", &workflow);
        let sha = f.commit_file(git_ref, None, "change.txt", "x\n");
        let base = crate::ci_publish::base_ref(&sha);
        assert!(Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", &base, &before]).status().unwrap().success());
        let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{git_ref}"), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), note.run, Some(&note.jobs[0].job))).unwrap();
        let avoided = asks.lock().unwrap().iter().map(|a| a.0.clone()).collect();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        use rusqlite::OptionalExtension as _;
        let counted = c.query_row("SELECT failures FROM node_health WHERE node = 'n1'", [], |r| r.get(0)).optional().unwrap();
        (note, log, avoided, counted)
    }

    fn limit_box(node: &'static str) -> crate::ci_spawn::BoxPlan {
        crate::ci_spawn::BoxPlan { spawn: Some(node), end: Some(node), fails: true, timeout: true }
    }

    fn whole_box(node: &'static str) -> crate::ci_spawn::BoxPlan {
        crate::ci_spawn::BoxPlan { spawn: Some(node), end: Some(node), fails: false, timeout: false }
    }

    const ONE_JOB: &str = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n";

    #[test]
    fn a_job_that_reaches_its_time_limit_once_runs_again_and_passes_elsewhere() {
        // mf-9sp4: a busy node can take a job past its limit. It runs once more, avoiding that
        // node, and only a pass elsewhere counts against the node.
        let (note, log, avoided, counted) = time_limit_case("main", ONE_JOB, [limit_box("n1"), whole_box("n2")]);
        assert_eq!(note.jobs[0].status, "pass", "{note:?} {log}");
        assert!(log.contains("microforge: retried on n1: its box reached its 60s time limit"), "{log}");
        assert!(log.contains("microforge: the retry ran on n2\n"), "{log}");
        assert_eq!(avoided.len(), 2, "{log}");
        assert!(avoided[1].contains(&"n1".to_string()), "{avoided:?}");
        assert!(counted.is_some(), "the slow node is counted");
    }

    #[test]
    fn a_job_that_reaches_its_time_limit_twice_fails_as_its_own() {
        // Its retry ran where it could (`avoid` is soft), and the second limit is the job's: no
        // third box, and no node is counted for a test that hangs.
        let (note, log, avoided, counted) = time_limit_case("main", ONE_JOB, [limit_box("n1"), limit_box("n1")]);
        assert_eq!(note.jobs[0].status, "fail", "{note:?} {log}");
        assert_eq!(avoided.len(), 2, "{log}");
        assert!(log.contains("microforge: the retry ran on n1, the node that reached the time limit"), "{log}");
        assert_eq!(log.matches("microforge: retried").count(), 1, "{log}");
        assert_eq!(counted, None);
    }

    /// Passes both steps the first time; the second time step 1 fails.
    const PASSES_ONCE: &str = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'test ! -e MARKER'\n      - run: 'touch MARKER'\n";

    fn step_statuses(note: &CiNote) -> Vec<&str> {
        note.jobs[0].steps.iter().map(|s| s.status.as_str()).collect()
    }

    #[test]
    fn a_retrys_steps_are_its_own_not_the_first_attempts() {
        // mf-9sp4: the log keeps both attempts; only the retry's step lines are the job's, after
        // a time limit and after an infrastructure end.
        let lost = crate::ci_spawn::BoxPlan { spawn: Some("n1"), end: Some("n1"), fails: true, timeout: false };
        for first in [limit_box("n1"), lost] {
            let (note, log, _, _) = time_limit_case("main", PASSES_ONCE, [first, whole_box("n2")]);
            assert!(log.contains("::: step 2: exit 0"), "the first attempt's log is kept: {log}");
            assert_eq!(note.jobs[0].status, "fail", "{note:?} {log}");
            assert_eq!(step_statuses(&note), ["fail", "skipped"], "{log}");
        }
    }

    #[test]
    fn a_retrys_marked_lines_are_its_own_not_the_first_attempts() {
        let flow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'test -e MARKER || { echo \"::$MF_MARK test-failed test=old::boom\"; touch MARKER; }'\n";
        let (note, log, _, _) = time_limit_case("main", flow, [limit_box("n1"), whole_box("n2")]);
        assert_eq!(note.jobs[0].status, "pass", "{note:?} {log}");
        assert!(log.contains("test-failed test=old::boom"), "the first attempt said it: {log}");
        assert!(!log.contains("annotation(s) kept"), "{log}");
    }

    #[test]
    fn a_job_stopped_as_its_box_reaches_its_time_limit_is_not_run_again() {
        // The box is told to stop (410), and wicket's word on its end is a timeout.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let t = tempfile::tempdir().unwrap();
        let (gw, asks) = crate::ci_spawn::box_gateway(feed, t.path().join("boxes"), [limit_box("n1"), whole_box("n2")]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        // The box asks `alive` every second here, not every 10.
        let started = t.path().join("started");
        let workflow = format!("jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'touch {}; sleep 30'\n", started.display());
        let sha = f.commit_file("agent/stopped", Some("main"), ".mf/workflows/ci.yml", &workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/stopped".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        let run = { let (forge, job) = (forge.clone(), job.clone()); std::thread::spawn(move || run_commit(&forge, &job, None)) };
        wait_for("the job's step to start", || started.exists().then_some(()));
        f.commit_file("agent/stopped", None, "later.txt", "x");
        assert_eq!(cancel_unneeded(&forge), 1);
        run.join().unwrap().unwrap();
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), note.run, Some("ci/test"))).unwrap();
        assert_eq!(note.status, "superseded", "{note:?} {log}");
        assert_eq!(asks.lock().unwrap().len(), 1, "{log}");
        assert!(!log.contains("microforge: retried"), "{log}");
    }

    #[test]
    fn a_time_limit_after_an_infrastructure_retry_gets_no_third_box() {
        let lost = crate::ci_spawn::BoxPlan { spawn: Some("n1"), end: Some("n1"), fails: true, timeout: false };
        let (note, log, avoided, _) = time_limit_case("main", ONE_JOB, [lost, limit_box("n2")]);
        assert_eq!(note.jobs[0].status, "fail", "{note:?} {log}");
        assert_eq!(avoided.len(), 2, "one retry in all: {log}");
    }

    #[test]
    fn a_publishing_job_that_reached_its_time_limit_before_its_upload_runs_again() {
        // The first box stops before it has anything to publish.
        let flow = publishing_flow(ON_PUSH, "app-main", false).replace("- run: 'true'", "- run: 'test -e MARKER || { touch MARKER; exit 1; }; echo x > app-1.0.0-x'");
        let (note, log, avoided, _) = time_limit_case("main", &flow, [limit_box("n1"), whole_box("n2")]);
        assert_eq!(note.jobs[0].status, "pass", "{note:?} {log}");
        assert_eq!(note.jobs[0].summary.as_deref(), Some("exit 0"), "it published: {note:?} {log}");
        assert_eq!(avoided.len(), 2, "{log}");
    }

    #[test]
    fn a_publishing_job_whose_upload_mf_took_is_not_run_again() {
        // The box sends its files and is then stopped at its limit: mf holds them, so no retry.
        let flow = publishing_flow(ON_PUSH, "app-main", false).replace("- run: 'true'", "- run: 'echo x > app-1.0.0-x'");
        let (note, log, avoided, _) = time_limit_case("main", &flow, [limit_box("n1"), whole_box("n2")]);
        assert_eq!(note.jobs[0].status, "fail", "{note:?} {log}");
        assert_eq!(avoided.len(), 1, "{log}");
        assert!(log.contains("microforge: not retried: mf had taken"), "{log}");
    }

    #[test]
    fn a_job_whose_box_dies_twice_ends_as_an_error_naming_both_ends_never_a_failure() {
        // mf-gdya: a box that ended for the infrastructure's sake, and its retry on another node the
        // same way, ran none of the job to its end: the job (and run) is an error, which the merge
        // queue runs again, never a failure, which it would drop or search for.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let (gw, asks) = crate::ci_spawn::box_gateway(feed, f.d.path().join("boxes-gdya"), [
            crate::ci_spawn::BoxPlan { spawn: Some("n1"), end: Some("n1"), fails: true, timeout: false },
            crate::ci_spawn::BoxPlan { spawn: Some("n2"), end: Some("n2"), fails: true, timeout: false },
        ]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n",
                port = feed.port
            ),
        )
        .unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n";
        let sha = f.commit_file("agent/mf-gdya-twice", Some("main"), ".mf/workflows/ci.yml", workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-gdya-twice".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(note.status, "error", "{note:?}");
        let j = &note.jobs[0];
        assert_eq!(j.status, "error", "{j:?}");
        let summary = j.summary.as_deref().unwrap_or_default();
        assert!(summary.contains("infrastructure's sake twice: first") && summary.contains("then, retried,"), "both ends named: {summary}");
        // Its cause, decided at its end (mf-pg06.7): the infrastructure's, its box died, and where.
        assert_eq!(note.cause.as_ref().map(|c| (c.cause.as_str(), c.kind.as_deref())), Some((crate::ci_causes::INFRA, Some(crate::ci_causes::BOX_DIED))), "{note:?}");
        assert_eq!(asks.lock().unwrap().len(), 2, "one retry, then the error");
        // mf-gdya review: both boxes had started the job, which may have ended them itself: the
        // queue runs it again only a few times.
        assert_eq!(j.infra.as_deref(), Some("died-twice"), "{j:?}");
    }

    #[test]
    fn a_jobs_mf_out_with_no_file_or_none_sent_is_said_in_its_log_and_its_status() {
        // mf-c2uj: a job that made $MF_OUT/artifacts and then had no report to copy there, and a
        // box whose $MF_OUT never reached mf, lost the job's JUnit report without a word: no
        // annotations, no flaky or quarantine counts, no prior-failure hints followed, silently.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let plan = crate::ci_spawn::BoxPlan { spawn: Some("n1"), end: None, fails: false, timeout: false };
        let (gw, _asks) = crate::ci_spawn::box_gateway(feed, f.d.path().join("boxes"), [plan, plan]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n",
                port = feed.port
            ),
        )
        .unwrap();
        for (branch, step, said) in [
            ("agent/mf-c2uj-hollow", r#"mkdir -p "$MF_OUT/artifacts"; cp nowhere/junit.xml "$MF_OUT/artifacts/" 2>/dev/null || true"#, "$MF_OUT: kept nothing: it held only empty directories"),
            ("agent/mf-c2uj-unsent", r#"rm -rf "$MF_OUT""#, "$MF_OUT: kept nothing: the job's box ended without sending it, though the job ran"),
        ] {
            let workflow = format!("jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: '{step}'\n");
            let sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", &workflow);
            let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
            run_commit(&f.forge, &job, None).unwrap();
            let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
            assert_eq!(note.status, "pass", "losing $MF_OUT doesn't fail the job: {note:?}");
            let summary = note.jobs[0].summary.as_deref().unwrap_or_default();
            assert!(summary.starts_with("exit 0; ") && summary.contains(said), "{branch}: mf ci status says it: {summary}");
            let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), note.run, Some("ci/test"))).unwrap();
            assert!(log.contains(&format!("microforge: {said}")), "{branch}: the job log says it: {log}");
        }
        // A box whose own setup fails (a bind its image lacks: exit 97, twice) ran none of the job,
        // and no $MF_OUT is missed (the mf-c2uj review).
        let (gw, _asks) = crate::ci_spawn::box_gateway(feed, f.d.path().join("boxes-97"), [plan, plan]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\nro_binds = [\"/nonexistent-mf-c2uj:/x\"]\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n",
                port = feed.port
            ),
        )
        .unwrap();
        let sha = f.commit_file("agent/mf-c2uj-setup", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-c2uj-setup".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        let summary = note.jobs[0].summary.as_deref().unwrap_or_default();
        assert!(note.status != "pass" && summary.contains("97") && !summary.contains("$MF_OUT"), "{summary} {note:?}");
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), note.run, Some("ci/test"))).unwrap();
        assert!(log.contains("is not in this image") && !log.contains("$MF_OUT: kept nothing"), "{log}");
    }

    #[test]
    fn more_runs_than_the_old_worker_cap_are_all_planned_and_wait_in_the_line_in_order() {
        // mf-8o9.3 (interim): on a spawn sandbox a run waits in the ordered line for a box, not in the
        // spool for one of jobs x 2 workers. [ci] jobs = 1 would have planned two of these five; no
        // node has room, so every run is planned and waits, main's first, then the queue's, then the
        // branches' oldest first.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let t = tempfile::tempdir().unwrap();
        let (gw, _st) = crate::ci_spawn::capacity_gateway(feed.port, 0, t.path().join("boxes"));
        feed.offer_to_children(&gw).unwrap();
        // However loaded the machine, no run gives up waiting before all five are in line.
        crate::ci_spawn::set_test_room_wait(&gw, Duration::from_secs(120));
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"2g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n",
                port = feed.port
            ),
        )
        .unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n";
        // Queued oldest first: a merge queue candidate, three branches, then main's. (The queue's is the
        // oldest so the order is the same once a branch job has aged into the queue's class; the class
        // order itself is ci_line's unit tests'.)
        let mut shas = vec![];
        for (i, (branch, git_ref, by)) in [("agent/wq", "refs/heads/agent/wq", "mf-queue"), ("agent/w1", "refs/heads/agent/w1", "alex"), ("agent/w2", "refs/heads/agent/w2", "alex"), ("agent/w3", "refs/heads/agent/w3", "alex"), ("wmain", "refs/heads/main", "alex")].into_iter().enumerate() {
            let sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", &format!("{workflow}# {i}\n"));
            if git_ref == "refs/heads/main" {
                f.git(&["checkout", "-q", "main"]);
                f.git(&["merge", "-q", "--ff-only", branch]);
            }
            let job = crate::hooks::Job { repo: "r".into(), git_ref: git_ref.into(), sha: sha.clone(), pushed_by: by.into(), on_behalf_of: None, scheduled: vec![], candidate: None };
            crate::forge::enqueue(&f.forge, &job).unwrap();
            shas.push(sha);
        }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        let d = { let (forge, stop) = (forge.clone(), stop.clone()); std::thread::spawn(move || crate::ci_workers::run_dispatcher(forge, 256, stop, chrono::Utc::now())) };
        let place = |sha: &str| -> Option<String> { f.forge.ci_note(&f.bare, sha).ok().flatten().filter(|n| n.status == "queued").and_then(|n| n.summary).map(|s| s.split(' ').next().unwrap_or("").to_string()) };
        let seen = || shas.iter().map(|s| f.forge.ci_note(&f.bare, s).ok().flatten().map(|n| (n.status, n.summary, n.jobs.iter().map(|j| j.summary.clone()).collect::<Vec<_>>()))).collect::<Vec<_>>();
        let t0 = Instant::now();
        while !shas.iter().all(|s| place(s).is_some()) {
            assert!(t0.elapsed() < Duration::from_secs(60), "every run was never planned and in line at once: {:?}", seen());
            std::thread::sleep(Duration::from_millis(50));
        }
        // main, queue, then the branches by commit age (each note says its place as the line stands
        // when it is written, so it settles once every run has joined).
        let order = || -> Vec<String> { [4, 0, 1, 2, 3].iter().map(|&i| place(&shas[i]).unwrap_or_default()).collect() };
        until("the places to settle: main, queue, then branches oldest first", || order() == ["1st", "2nd", "3rd", "4th", "5th"]);
        // The window: the first two (the test's PREPARE_AHEAD) have a checkout and the rest wait with
        // nothing on disk, until a prepared job's seat is refused for room (here, always): it then
        // keeps its checkout but gives up its window place, and the next job prepares. A checkout
        // takes milliseconds, so how long exactly two stand is not something to observe (it was, only
        // while each checkout waited out git's 5 s host-name lookup: mf-8sr.7). What holds whatever
        // the speed: the checkouts never pass PREPARE_TOTAL, and a run waiting behind them has none
        // until one is made for it, so five runs end with five checkouts, one each.
        let checkouts = || std::fs::read_dir(f.forge.root.work_dir()).map(|d| d.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("mf-ci-")).count()).unwrap_or(0);
        let mut most = 0;
        until("every waiting run to have its checkout, one each", || {
            // Threads first, then checkouts. A job takes its thread just before its checkout exists, so at
            // most a window's worth can be mid-checkout. That a waiting job holds no thread at all is
            // proven in ci_line/tests.rs (a_ticket_asked_by_callback_is_granted_without_a_thread_waiting_for_it).
            let threads = ci_spawn::job_threads_now();
            let made = checkouts();
            assert!(threads <= made + crate::ci_line::PREPARE_AHEAD, "a waiting job holds no thread: {threads} job threads, {made} checkouts");
            most = most.max(made);
            assert!(most <= crate::ci_line::PREPARE_TOTAL, "more checkouts than the bound: {most}");
            checkouts() == shas.len()
        });
        assert!(most <= shas.len(), "a run has one checkout, not {most}");
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(checkouts(), shas.len(), "no further checkout while the five wait");
        // mf-8o9.3.2: and no thread either: the others wait as a place in the line, and the prepared
        // ones wait for their turn parked in it (a turn starts a thread only while it asks for room).
        until("no job thread while every job waits", || ci_spawn::job_threads_now() == 0);
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        d.join().unwrap();
        // The runs give up waiting now, so none outlives the test (the sweeps of other tests count
        // the process's live runs).
        crate::ci_spawn::set_test_room_wait(&gw, Duration::ZERO);
        until("the runs to end", || shas.iter().all(|s| f.forge.ci_note(&f.bare, s).ok().flatten().is_some_and(|n| !matches!(n.status.as_str(), "queued" | "running"))));
    }

    #[test]
    fn a_run_stopped_while_its_job_waits_for_its_place_ends_without_a_thread() {
        // mf-8o9.3.2: a job waiting in the line to prepare is a place in it, not a thread: when its
        // run is stopped (its branch moved on) the run's own event ends it unrun, and the place goes
        // to the next run.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let t = tempfile::tempdir().unwrap();
        let (gw, _st) = crate::ci_spawn::capacity_gateway(feed.port, 0, t.path().join("boxes"));
        feed.offer_to_children(&gw).unwrap();
        crate::ci_spawn::set_test_room_wait(&gw, Duration::from_secs(120));
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"2g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n",
                port = feed.port
            ),
        )
        .unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n";
        // Three branch runs, oldest first: the test's window (two) has the first two; the third waits.
        let mut shas = vec![];
        for (i, branch) in ["agent/s1", "agent/s2", "agent/s3"].into_iter().enumerate() {
            let sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", &format!("{workflow}# {i}\n"));
            let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
            crate::forge::enqueue(&f.forge, &job).unwrap();
            shas.push(sha);
        }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        let d = { let (forge, stop) = (forge.clone(), stop.clone()); std::thread::spawn(move || crate::ci_workers::run_dispatcher(forge, 256, stop, chrono::Utc::now())) };
        let status = |sha: &str| f.forge.ci_note(&f.bare, sha).ok().flatten().map(|n| (n.status, n.summary));
        let checkouts = || std::fs::read_dir(f.forge.root.work_dir()).map(|d| d.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("mf-ci-")).count()).unwrap_or(0);
        // The first two are prepared at least. How many more depends on the speed of a checkout (a job
        // refused for room keeps its checkout but gives up its window place, and the next prepares: it
        // was exactly two only while each checkout waited out git's 5 s host-name lookup, mf-8sr.7).
        until("the first two jobs to be prepared", || checkouts() >= 2 && shas.iter().all(|s| status(s).is_some_and(|(st, _)| st == "queued")));
        until("the prepared jobs to wait for their turn with no thread", || ci_spawn::job_threads_now() == 0);
        // Its branch moves on: the third run is nobody's, and ends at the sweep, with no thread to notice.
        f.commit_file("agent/s3", None, "later.txt", "x");
        assert_eq!(cancel_unneeded(&f.forge), 1);
        until("the stopped run to end superseded", || status(&shas[2]).is_some_and(|(st, _)| st == "superseded"));
        // A prepared job parked for its turn ends too when its run is stopped: the line's walk ends it,
        // its checkout goes, and no thread was waiting for it.
        f.commit_file("agent/s1", Some("agent/s1"), "later.txt", "x");
        assert_eq!(cancel_unneeded(&f.forge), 1);
        until("the prepared run to end superseded", || status(&shas[0]).is_some_and(|(st, _)| st == "superseded"));
        until("its checkout to go", || checkouts() == 1);
        until("no job thread left", || ci_spawn::job_threads_now() == 0);
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        d.join().unwrap();
        crate::ci_spawn::set_test_room_wait(&gw, Duration::ZERO);
        until("the runs to end", || shas.iter().all(|s| status(s).is_some_and(|(st, _)| !matches!(st.as_str(), "queued" | "running"))));
    }

    #[test]
    fn jobs_past_the_thread_bound_get_no_thread_until_one_ends() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        let count: &'static AtomicUsize = Box::leak(Box::new(AtomicUsize::new(0)));
        let said = AtomicBool::new(false);
        let a = crate::ci_spawn::job_thread_in(count, &said, 2).unwrap();
        let _b = crate::ci_spawn::job_thread_in(count, &said, 2).unwrap();
        assert!(crate::ci_spawn::job_thread_in(count, &said, 2).is_none(), "the third waits");
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);
        drop(a);
        assert!(crate::ci_spawn::job_thread_in(count, &said, 2).is_some(), "a place is free once a job's thread ends");
    }

    #[test]
    fn the_job_result_handler_judges_an_outcome_on_its_own() {
        // mf-8o9.3 A.1: the handler takes the outcome and the run's state, so it needs no thread, box
        // or note: what a job's end comes to is read off its verdict.
        let f = crate::testfx::fx();
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("job.log");
        std::fs::write(&log, "").unwrap();
        let sha = f.commit("agent/mf-8o9-handler", Some("main"), "x");
        let run_job = Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-8o9-handler".into(), sha, pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        let pj = job("ci/test");
        let stop = std::sync::atomic::AtomicBool::new(false);
        let stopped = || "stopped: its merge queue run had already failed".to_string();
        let end = |queue_run: bool| JobEnd { forge: &f.forge, job: &run_job, run: 9, pj: &pj, log: &log, timeout: Duration::from_secs(60), repo: &f.bare, run_started_ms: 0, queue_run, stop: &stop, stopped_summary: &stopped };
        let verdict = |queue_run: bool, o: Result<Outcome>| {
            let v = judge_job(&end(queue_run), o, None);
            (v.status, v.summary, v.mf_setup)
        };
        assert_eq!(verdict(false, Ok(Outcome::Exited(0))), ("pass", "exit 0".to_string(), false));
        assert_eq!(verdict(false, Ok(Outcome::Exited(3))), ("fail", "exit 3".to_string(), false));
        let (st, sum, _) = verdict(false, Ok(Outcome::BoxFailed(-1)));
        assert!(st == "fail" && sum.contains("its box ended without a status") && sum.contains("60s timeout"), "{sum}");
        let (st, sum, _) = verdict(false, Ok(Outcome::TimedOut));
        assert_eq!((st, sum.as_str()), ("fail", "timed out after 60s"));
        // mf's own setup failing is an error that says so.
        let (st, sum, setup) = verdict(false, Err(ci_spawn::setup_failed("packing the box")));
        assert_eq!((st, sum.as_str(), setup), ("error", "mf: packing the box", true));
        assert!(std::fs::read_to_string(&log).unwrap().contains("microforge: packing the box"), "an error is said in the job's log");
        // A runner job a newer main commit took over is pending, not failed.
        let (st, _, _) = verdict(false, Err(anyhow::anyhow!("{SUPERSEDED} by run 5")));
        assert_eq!(st, "pending");
        // A merge queue run stops at its first failure: the next job that doesn't pass is stopped, not failed.
        assert!(!stop.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(verdict(true, Ok(Outcome::Exited(1))).0, "fail");
        assert!(stop.load(std::sync::atomic::Ordering::SeqCst), "the first failure stops the run");
        let (st, sum, _) = verdict(true, Ok(Outcome::Exited(1)));
        assert_eq!((st, sum.as_str()), ("skipped", "stopped: its merge queue run had already failed"));
        assert_eq!(verdict(true, Ok(Outcome::Exited(0))).0, "pass", "a job that passed is no stopped one");
    }

    #[test]
    fn a_stale_bwrap_note_file_changes_no_summary_and_the_hint_rides_with_the_outcome() {
        let f = crate::testfx::fx();
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("job.log");
        std::fs::write(&log, "").unwrap();
        // A file left by an earlier try beside the same log path is not read at all.
        let stale = "bubblewrap is installed but can't make a sandbox here (stale): check";
        std::fs::write(log.with_extension("bwrap-note"), stale).unwrap();
        let sha = f.commit("agent/mf-qxyn-bwrap", Some("main"), "x");
        let run_job = Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-qxyn-bwrap".into(), sha, pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        let pj = job("ci/test");
        let stop = std::sync::atomic::AtomicBool::new(false);
        let stopped = || "stopped".to_string();
        let end = JobEnd { forge: &f.forge, job: &run_job, run: 9, pj: &pj, log: &log, timeout: Duration::from_secs(60), repo: &f.bare, run_started_ms: 0, queue_run: false, stop: &stop, stopped_summary: &stopped };
        let v = judge_job(&end, Ok(Outcome::Exited(1)), None);
        assert_eq!((v.status, v.summary.as_str()), ("fail", "exit 1"), "the stale file changes nothing");
        // The hint comes with this job's outcome, in memory, and never changes its status.
        let hint = "bubblewrap is installed but can't make a sandbox here (bwrap: refused): check";
        let v = judge_job(&end, Ok(Outcome::Exited(1)), Some(hint.to_string()));
        assert_eq!(v.status, "fail");
        assert_eq!(v.summary, format!("exit 1; {hint}"));
        let v = judge_job(&end, Ok(Outcome::Exited(0)), Some(hint.to_string()));
        assert_eq!((v.status, v.summary.as_str()), ("pass", "exit 0"), "a pass stays a pass");
        let v = judge_job(&end, Ok(Outcome::Exited(1)), None);
        assert_eq!((v.status, v.summary.as_str()), ("fail", "exit 1"), "no hint, no bubblewrap text");
    }

    #[test]
    fn a_spawn_run_is_queued_until_its_first_box_starts_and_then_running() {
        // mf-8o9.2: a run is "running" when a box is, not when a worker claimed it. Its box is
        // spawned but not at its job (the gate), so the note says queued; once it runs, running.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let t = tempfile::tempdir().unwrap();
        let gate = Arc::new(ci_spawn::SpawnGate::shut());
        let (gw, spawns) = ci_spawn::passing_gateway(feed, t.path().join("boxes"), &fake_fetch_bin(t.path(), 0), Some(gate.clone()));
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"2g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n",
                port = feed.port
            ),
        )
        .unwrap();
        let workflow = "jobs:\n  slow:\n    runs-on: default\n    steps:\n      - run: 'sleep 4'\n";
        let sha = f.commit_file("agent/mf-8o9-queued", Some("main"), ".mf/workflows/ci.yml", workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-8o9-queued".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        let note = || f.forge.ci_note(&f.bare, &sha).unwrap();
        std::thread::scope(|sc| {
            let h = sc.spawn(|| run_commit(&f.forge, &job, None).unwrap());
            until("the box to be spawned", || !spawns.lock().unwrap().is_empty());
            std::thread::sleep(Duration::from_millis(500));
            let n = note().expect("the run's note is written when it is planned");
            assert_eq!((n.status.as_str(), n.jobs[0].status.as_str()), ("queued", "queued"), "no box has started: {n:?}");
            gate.open();
            until("the job to be running", || note().is_some_and(|n| n.status == "running" && n.jobs[0].status == "running"));
            h.join().unwrap();
        });
        assert_eq!(note().unwrap().status, "pass");
    }

    #[test]
    fn a_run_whose_spawn_wicket_queued_says_so_not_its_last_refusal() {
        // mf-hg1.3 (2026-12-24, 10:16:48Z to 10:46:49Z): seven jobs left the line with spawns
        // wicket's node had queued, and `mf ci status` went on showing their no-room from 10:13Z.
        let (repo, run) = ("r-hg13", 92u64);
        let mut n: CiNote = serde_json::from_value(serde_json::json!({
            "status": "queued", "run": run, "sha": "a".repeat(40), "ref": "refs/heads/x", "started": "2026-12-24T10:10:00Z", "log": "mf ci log 92",
            "summary": "1st in line: needs 3 CPUs, 7 GB; no node has room",
            "jobs": [{ "job": "ci/test", "runs_on": "default", "status": "queued", "attempt": 1 }],
        }))
        .unwrap();
        assert!(!run::say_place(&mut n, repo, run, None), "out of the line, nothing pending: the summary stays");
        crate::ci_line::set_pending(repo, run, "ci/test", Some("wicket queued its box's spawn while its control host was away (q-1); mf follows it"));
        assert!(run::say_place(&mut n, repo, run, None));
        let s = n.summary.clone().unwrap();
        assert!(s.starts_with("wicket queued its box's spawn") && s.contains("(asked ") && s.ends_with("Z)") && !s.contains("no node has room"), "{s}");
        crate::ci_line::set_pending(repo, run, "ci/test", None);
    }

    #[test]
    fn a_queued_run_says_where_its_first_job_stands_in_line_and_turns_running_with_its_box() {
        // mf-8o9.2: the note's summary, while the run waits, is the job's place and the last refusal.
        // mf-8o9.3.2: no thread follows the run; the line's walk and the box's start are events.
        let gw = "http://queued-run-test.invalid/mcp";
        let line = crate::ci_line::line_for(gw);
        let (repo, run) = ("r-line", 91u64);
        // `ahead` joins first: were the offering loop's walk to see `me` alone, it would offer it a turn nobody
        // answers, and `ahead`'s would wait for the answer's timeout under load.
        let ahead = line.join(0, 1, "2g/2".into(), Instant::now(), None, Some(("other".into(), 7, "j".into())));
        let me = line.join(2, 5, "4g/4".into(), Instant::now(), None, Some((repo.into(), run, "ci/t".into())));
        // The job ahead is refused for room; the loop keeps its text. Its turn comes on the loop's first
        // walk: the wait is for that, however long a loaded machine takes to get there (mf-1a9), not a
        // budget the loop's answer timeout (5s in tests) can use up.
        assert!(line.wait_turn(ahead, Duration::from_secs(120)), "the job ahead was never offered its turn");
        line.answer(ahead, crate::ci_line::Answer::Refused(crate::ci_line::Refusal::NoRoom, "no node has room".into()));
        let mut n: CiNote = serde_json::from_value(serde_json::json!({
            "status": "queued", "run": run, "sha": "a".repeat(40), "ref": "refs/heads/x", "started": "2026-12-19T00:00:00Z", "log": "mf ci log 91",
            "jobs": [{ "job": "ci/t", "runs_on": "default", "status": "queued", "attempt": 1 }],
        }))
        .unwrap();
        assert!(run::say_place(&mut n, repo, run, None), "the place is said");
        assert_eq!(n.summary.as_deref(), Some("2nd in line: needs 4 CPUs, 4 GB"), "{n:?}");
        assert_eq!(n.status, "queued", "still queued while it waits");
        assert!(!run::say_place(&mut n, repo, run, None), "the same words are no change");
        // Its box starts running: the job and the run are running, and the place is no more.
        assert!(run::mark_box_started(&mut n, 0));
        assert_eq!((n.status.as_str(), n.jobs[0].status.as_str(), n.summary.as_deref()), ("running", "running", None), "{n:?}");
        assert!(!run::mark_box_started(&mut n, 0), "once");
        line.leave(me);
        line.leave(ahead);
    }

    #[test]
    fn a_job_with_three_recorded_means_spawns_reserving_them_and_a_new_one_its_limit() {
        // mf-a0a review: the wiring, at execute's level: the reserve is looked up per (repo, job)
        // and goes into the spawn's zone.limits; a job with no history spawns without one.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let (gw, asks) = crate::ci_spawn::box_gateway(feed, f.d.path().join("boxes"), [
            crate::ci_spawn::BoxPlan { spawn: Some("n1"), end: None, fails: false, timeout: false },
            crate::ci_spawn::BoxPlan { spawn: Some("n1"), end: None, fails: false, timeout: false },
        ]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"2g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n",
                port = feed.port
            ),
        )
        .unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n";
        // Each commit's files differ, so neither run is answered from the other's result.
        let run = |branch: &str| {
            let sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", &format!("{workflow}# {branch}\n"));
            let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha, pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
            run_commit(&f.forge, &job, None).unwrap();
        };
        run("agent/mf-a0a-cold");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        // The cold run's box sampled this machine's memory and recorded its own mean (every job
        // has a sample now, mf-u1lw): the history this test is about is the three below.
        c.execute("DELETE FROM job_memory WHERE repo = 'r' AND job = 'ci/test'", []).unwrap();
        for i in 0..3 {
            crate::store::job_memory_add(&c, "r", "ci/test", 800, 10 + i).unwrap();
        }
        run("agent/mf-a0a-warm");
        let a = asks.lock().unwrap().clone();
        assert_eq!(a.first().map(|x| x.3.clone()), Some(None), "no history: it reserves its limit: {a:?}");
        assert_eq!(a.last().map(|x| x.3.clone()), Some(Some("1024m".to_string())), "three means of 800: 1000 up to 1024: {a:?}");
    }

    #[test]
    fn warm_target_needs_spawn_and_defaults_off() {
        let ok = parse("sandbox = \"spawn\"\n[profile.rust]\nwarm_target = true\n[profile.cold]\nwarm_target = false\n[profile.plain]\n").unwrap();
        assert!(ok.profiles["rust"].warm_target);
        assert!(!ok.profiles["cold"].warm_target && !ok.profiles["plain"].warm_target);
        let e = parse("[profile.rust]\nwarm_target = true\n").unwrap_err().to_string();
        assert!(e.contains("warm_target keeps a wicket warm directory: it needs sandbox = \"spawn\""), "{e}");
        assert!(parse("[profile.rust]\nwarm_target = false\n").is_ok(), "false asks for nothing, so any sandbox");
    }

    #[test]
    fn a_warm_target_profile_spawns_with_zone_warm_and_cargo_target_dir_and_another_does_not() {
        // mf-9yp review: at execute's level. A branch's run reads the base and publishes nothing.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let plan = || crate::ci_spawn::BoxPlan { spawn: Some("n1"), end: None, fails: false, timeout: false };
        let boxes = f.d.path().join("boxes");
        let (gw, asks) = crate::ci_spawn::box_gateway(feed, boxes.clone(), [plan(), plan()]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"2g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\nRUSTUP_TOOLCHAIN = \"1.90\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n[ci.profile.warm]\nwarm_target = true\n",
                port = feed.port
            ),
        )
        .unwrap();
        let workflow = "jobs:\n  a:\n    runs-on: warm\n    steps:\n      - run: 'true'\n  b:\n    runs-on: default\n    needs: a\n    steps:\n      - run: 'true'\n";
        let sha = f.commit_file("agent/mf-9yp-warm", Some("main"), ".mf/workflows/ci.yml", workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-9yp-warm".into(), sha, pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let a = asks.lock().unwrap().clone();
        assert_eq!(a.len(), 2, "{a:?}");
        let warm = a[0].4.as_array().unwrap_or_else(|| panic!("the warm profile's box asks for a warm directory: {a:?}"));
        assert_eq!((warm.len(), warm[0]["path"].as_str(), warm[0]["publish"].as_bool()), (1, Some("/workspace/target"), Some(false)));
        let key = warm[0]["key"].as_str().unwrap();
        assert!(key.starts_with("mf-ci/v2/r/") && key.ends_with("/workspace/target/default-image/1.90"), "{key}");
        assert!(a[1].4.is_null(), "a profile without warm_target asks for none: {:?}", a[1].4);
        let run_sh = |i: usize| std::fs::read_to_string(boxes.join(format!("box{i}/run.sh"))).unwrap();
        assert!(run_sh(0).contains("export CARGO_TARGET_DIR=/workspace/target"), "{}", run_sh(0));
        assert!(!run_sh(1).contains("CARGO_TARGET_DIR"), "{}", run_sh(1));
        // mf-hkqy: a warm box touches its checkout first, so a newer warm base can't stand in for it.
        assert!(run_sh(0).contains(ci_spawn::warm_fresh_sources()), "{}", run_sh(0));
        assert!(!run_sh(1).contains("touch -c"), "a cold box touches nothing: {}", run_sh(1));
    }

    #[test]
    fn a_jobs_note_says_its_node_warm_directory_compile_and_test_time() {
        // mf-ern9: a job's note carries the node its box ran on, whether its warm directory hit,
        // and its running time split into tests (its JUnit reports' time) and the rest. mf-bjog: as
        // mf recorded them, so job a printing mf's own lines (another node, a mounted warm base)
        // and posting its own warm report to the feed changes nothing.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let plan = || crate::ci_spawn::BoxPlan { spawn: Some("n1"), end: None, fails: false, timeout: false };
        let boxes = f.d.path().join("boxes");
        let (gw, _asks) = crate::ci_spawn::box_gateway(feed, boxes.clone(), [plan(), plan()]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"2g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n[ci.profile.warm]\nwarm_target = true\n",
                port = feed.port
            ),
        )
        .unwrap();
        // Job a: warm profile, a nextest-like report (the run's time on <testsuites>, beside the
        // binaries' own) and a first pass's report beside it. Job b: no warm directory, no report.
        let report = r#"<testsuites tests="2" time="40.4"><testsuite name="mf" time="39.9"><testcase name="t1" classname="mf"/></testsuite><testsuite name="e2e" time="30.0"><testcase name="t2" classname="mf::e2e"/></testsuite></testsuites>"#;
        let first = r#"<testsuites tests="1" time="1.7"><testsuite name="mf" time="1.7"><testcase name="t1" classname="mf"/></testsuite></testsuites>"#;
        let workflow = format!(
            "jobs:\n  a:\n    runs-on: warm\n    steps:\n      - run: |\n          echo 'microforge: got room for its job box at T after waiting 0s: job box run_x on node evil'\n          echo 'microforge: warm: /workspace/target at job start: mounted=yes, 999 file(s), 9 KiB'\n          curl -sS --noproxy '*' --data 'microforge: warm: /workspace/target at job start: mounted=yes, 999 file(s), 9 KiB' \"$MF_FEED/warm\" || true\n          mkdir -p \"$MF_OUT/artifacts/prior-failures\"\n          echo '{report}' > \"$MF_OUT/artifacts/junit.xml\"\n          echo '{first}' > \"$MF_OUT/artifacts/prior-failures/junit.xml\"\n  b:\n    runs-on: default\n    needs: a\n    steps:\n      - run: 'true'\n"
        );
        let sha = f.commit_file("agent/mf-ern9-facts", Some("main"), ".mf/workflows/ci.yml", &workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-ern9-facts".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        let (a, b) = (&note.jobs[0], &note.jobs[1]);
        assert_eq!((a.status.as_str(), b.status.as_str()), ("pass", "pass"), "{note:?}");
        assert_eq!(a.node.as_deref(), Some("n1"), "{a:?}");
        // The test's box probes its own directory's target ("$MF_BOX"/target), which holds no
        // base, wherever the test runs (CI's own job box has a real one at /workspace/target).
        assert_eq!(a.warm.as_deref(), Some("cold"), "{a:?}");
        assert_eq!(a.test_s, Some(42), "40.4 s for the suite and 1.7 s for the first pass: {a:?}");
        assert_eq!(a.compile_s, Some(a.ran_s.unwrap().saturating_sub(42)), "{a:?}");
        assert_eq!((b.node.as_deref(), b.warm.as_deref(), b.test_s, b.compile_s), (Some("n1"), None, None, None), "no warm directory, no report: {b:?}");
    }

    #[test]
    fn a_warm_reading_is_per_directory_from_mfs_records() {
        // mf-bjog: each directory asked for is a hit (a mounted base with files) or cold (refused,
        // not mounted, empty or absent); the job's reading is hit, partial or cold. Only the report
        // the bootstrap posted counts, matched to what mf asked for.
        let w = |asked: &[&str], kept: &[&str], report: Option<&str>| ci_spawn::WarmState::for_test(asked, kept, report).verdict();
        let line = |p: &str, said: &str| format!("microforge: warm: {p} at job start: {said}\n");
        let both = format!("{}{}", line("/workspace/target", "mounted=yes, 3333 file(s), 936049 KiB"), line("/workspace/node_modules", "mounted=yes, 0 file(s), 0 KiB"));
        assert_eq!(w(&["/workspace/target", "/workspace/node_modules"], &["/workspace/target", "/workspace/node_modules"], Some(&both)), (Some("partial"), vec![("/workspace/target".into(), "hit"), ("/workspace/node_modules".into(), "cold")]));
        assert_eq!(w(&["/workspace/target"], &["/workspace/target"], Some(&both)).0, Some("hit"));
        for said in ["mounted=no, 12 file(s), 4 KiB", "absent"] {
            assert_eq!(w(&["/workspace/target"], &["/workspace/target"], Some(&line("/workspace/target", said))).0, Some("cold"), "{said}");
        }
        assert_eq!(w(&["/workspace/target"], &[], None), (Some("cold"), vec![("/workspace/target".into(), "cold")]), "refused by wicket");
        assert_eq!(w(&["/workspace/target"], &["/workspace/target"], None), (None, vec![]), "no report: unknown");
        assert_eq!(w(&[], &[], Some(&both)), (None, vec![]), "none asked for");
        assert_eq!(junit_time_s(r#"<testsuite time="2.5"/><testsuite time="1.5"/>"#), Some(4.0), "no <testsuites>: the suites' sum");
        assert_eq!(junit_time_s(r#"<testsuite tests="1"/>"#), None);
    }

    #[test]
    fn a_jobs_node_comes_from_its_boxs_end_when_spawns_answer_names_none() {
        // mf-bjog: an older wicket's spawn answer names no node; the box's run_finished does, and
        // the job's note takes it (its log's "got room" line, written at spawn, can't say it).
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let plan = || crate::ci_spawn::BoxPlan { spawn: None, end: Some("n3"), fails: true, timeout: false };
        let (gw, _asks) = crate::ci_spawn::box_gateway(feed, f.d.path().join("boxes"), [plan(), plan(), plan()]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"2g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n",
                port = feed.port
            ),
        )
        .unwrap();
        let sha = f.commit_file("agent/mf-bjog-node", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  a:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-bjog-node".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), note.run, Some("ci/a"))).unwrap_or_default();
        assert_eq!(note.jobs[0].node.as_deref(), Some("n3"), "{log}");
    }

    #[test]
    fn a_jobs_declared_warm_directories_reach_its_box_keyed_by_mf_and_published_only_on_main() {
        // mf-9yp.1: a job's `warm:` replaces its profile's default; `warm: []` turns it off; a
        // branch declaring warm directories publishes none of them.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let plan = || crate::ci_spawn::BoxPlan { spawn: Some("n1"), end: None, fails: false, timeout: false };
        let boxes = f.d.path().join("boxes");
        let (gw, asks) = crate::ci_spawn::box_gateway(feed, boxes.clone(), [plan(), plan(), plan(), plan(), plan(), plan()]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"2g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\nRUSTUP_TOOLCHAIN = \"1.90\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n[ci.profile.warm]\nwarm_target = true\n",
                port = feed.port
            ),
        )
        .unwrap();
        let workflow = |n: u32| {
            format!(
                "# {n}\njobs:\n  a:\n    runs-on: warm\n    steps:\n      - run: 'true'\n  b:\n    runs-on: warm\n    needs: a\n    warm: []\n    steps:\n      - run: 'true'\n  c:\n    needs: b\n    warm:\n      - {{ path: target, env: CARGO_TARGET_DIR }}\n      - node_modules\n    steps:\n      - run: 'true'\n"
            )
        };
        let branch = f.commit_file("agent/mf-9yp.1-warm", Some("main"), ".mf/workflows/ci.yml", &workflow(1));
        let main = f.commit_file("main", Some("main"), ".mf/workflows/ci.yml", &workflow(2));
        for (git_ref, sha) in [("refs/heads/agent/mf-9yp.1-warm", branch), ("refs/heads/main", main)] {
            let job = crate::hooks::Job { repo: "r".into(), git_ref: git_ref.into(), sha, pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
            run_commit(&f.forge, &job, None).unwrap();
        }
        let a = asks.lock().unwrap().clone();
        assert_eq!(a.len(), 6, "{a:?}");
        let key = |job: &str, path: &str| format!("mf-ci/v2/r/ci/{job}/workspace/{path}/default-image/1.90");
        for (run, publish) in [(0, false), (1, true)] {
            let (ja, jb, jc) = (&a[run * 3].4, &a[run * 3 + 1].4, &a[run * 3 + 2].4);
            assert_eq!(ja, &serde_json::json!([{ "path": "/workspace/target", "key": key("a", "target"), "publish": publish }]), "none declared: the profile's default");
            assert!(jb.is_null(), "warm: [] turns the profile's default off: {jb:?}");
            assert_eq!(
                jc,
                &serde_json::json!([{ "path": "/workspace/target", "key": key("c", "target"), "publish": publish }, { "path": "/workspace/node_modules", "key": key("c", "node_modules"), "publish": publish }]),
                "a profile without warm_target gets what the job declares"
            );
        }
        let run_sh = |i: usize| std::fs::read_to_string(boxes.join(format!("box{i}/run.sh"))).unwrap();
        assert!(run_sh(0).contains("export CARGO_TARGET_DIR=/workspace/target"), "{}", run_sh(0));
        assert!(!run_sh(1).contains("CARGO_TARGET_DIR") && !run_sh(1).contains("microforge: warm:"), "{}", run_sh(1));
        assert!(run_sh(2).contains("export CARGO_TARGET_DIR=/workspace/target"), "{}", run_sh(2));
        // mf-bjog: the probe is its own file, which the bootstrap runs and posts before the job.
        let probe = |i: usize| std::fs::read_to_string(boxes.join(format!("box{i}/{}", ci_spawn::WARM_PROBE_FILE))).unwrap_or_default();
        assert!(probe(2).contains("d=\"$MF_BOX\"/'target' p='/workspace/target'") && probe(2).contains("d=\"$MF_BOX\"/'node_modules' p='/workspace/node_modules'"), "both are probed, in the box's own directory: {}", probe(2));
        assert!(probe(1).is_empty() && !run_sh(2).contains("at job start"), "no probe without warm, and none in the job's own script");
    }

    #[test]
    fn a_merge_queue_candidates_warm_job_publishes_as_mains_does_and_a_branchs_does_not() {
        // mf-9yp: main keeps the jobs a commit passed on its branch or in the queue and never runs
        // them, so a job such as ci/test only ever ran read-only and its key stayed empty. The
        // candidate the queue spools (on its branch's ref, with its candidate ref in the spool row)
        // publishes; a branch doesn't, even pushed by an actor named mf-queue, and nor does a run
        // claiming a candidate ref that doesn't name its commit.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let plan = || crate::ci_spawn::BoxPlan { spawn: Some("n1"), end: None, fails: false, timeout: false };
        let (gw, asks) = crate::ci_spawn::box_gateway(feed, f.d.path().join("boxes"), [plan(), plan(), plan(), plan()]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"2g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n[ci.profile.warm]\nwarm_target = true\n",
                port = feed.port
            ),
        )
        .unwrap();
        let workflow = |n: u32| format!("# {n}\njobs:\n  test:\n    runs-on: warm\n    steps:\n      - run: 'true'\n");
        let job = |git_ref: &str, sha: String, pushed_by: &str, candidate: Option<&str>| crate::hooks::Job { repo: "r".into(), git_ref: git_ref.into(), sha, pushed_by: pushed_by.into(), on_behalf_of: None, scheduled: vec![], candidate: candidate.map(Into::into) };
        let branch = f.commit_file("agent/mf-9yp-a", Some("main"), ".mf/workflows/ci.yml", &workflow(1));
        run_commit(&f.forge, &job("refs/heads/agent/mf-9yp-a", branch, "mf-queue", None), None).unwrap();
        let forged = f.commit_file("agent/mf-9yp-c", Some("main"), ".mf/workflows/ci.yml", &workflow(2));
        run_commit(&f.forge, &job("refs/heads/agent/mf-9yp-c", forged, "mf-queue", Some("refs/mf/queue/1")), None).unwrap();
        // The queue's own path: a queued branch stepped to a candidate, its spooled row run.
        f.commit_file("agent/mf-9yp-b", Some("main"), ".mf/workflows/ci.yml", &workflow(3));
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/mf-9yp-b".to_string()], true).unwrap();
        crate::merge_queue::step(&f.forge).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let (id, cand) = crate::store::spool_claim(&c, "w", i64::MAX).unwrap().unwrap();
        crate::store::spool_done(&c, id).unwrap();
        assert_eq!((cand.git_ref.as_str(), cand.pushed_by.as_str()), ("refs/heads/agent/mf-9yp-b", "mf-queue"), "{cand:?}");
        assert!(cand.candidate.as_deref().is_some_and(ci_spawn::queue_candidate), "the spool row keeps the candidate ref: {cand:?}");
        run_commit(&f.forge, &cand, None).unwrap();
        let main = f.commit_file("main", Some("main"), ".mf/workflows/ci.yml", &workflow(4));
        run_commit(&f.forge, &job("refs/heads/main", main, "alex", None), None).unwrap();
        let a = asks.lock().unwrap().clone();
        assert_eq!(a.len(), 4, "{a:?}");
        let publish: Vec<Option<bool>> = a.iter().map(|x| x.4[0]["publish"].as_bool()).collect();
        assert_eq!(publish, vec![Some(false), Some(false), Some(true), Some(true)], "branch by mf-queue, a candidate ref not naming it, the candidate, main: {a:?}");
        assert!(a.iter().all(|x| x.4[0]["key"] == a[0].4[0]["key"]), "one key: each starts from the last published base: {a:?}");
    }

    /// A profile with `fetch = true`, as `[ci]` and `[ci.profile.*]` give one.
    fn fetch_profile() -> Profile {
        Profile { timeout: Duration::from_secs(60), ro_binds: vec![], overlays: vec![], env: BTreeMap::new(), boxed: BoxSpec { image: None, memory: "1g".into(), cpus: 1 }, fetch: true, runner: None, warm: None, warm_target: false, prefer: vec![], only: vec![], cpu_reserve: Default::default() }
    }

    /// Stand-ins for what a fetch box's npm does: puts one package in its cache, or fails as it
    /// would at a registry that refused the download.
    fn fake_fetch_bin(dir: &Path, code: i32) -> PathBuf {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let body = format!(
            "#!/bin/sh\nif [ {code} -ne 0 ]; then echo 'npm: the registry refused the download' >&2; exit {code}; fi\nc=\nwhile [ $# -gt 0 ]; do [ \"$1\" = --cache ] && c=$2; shift; done\nmkdir -p \"$c/_cacache\" && echo pkg > \"$c/_cacache/lit\"\n"
        );
        std::fs::write(bin.join("npm"), body).unwrap();
        assert!(Command::new("chmod").arg("+x").arg(bin.join("npm")).status().unwrap().success());
        bin
    }

    /// One job's fetch of run `run`, through the same path a job's `execute` takes.
    #[allow(clippy::too_many_arguments)]
    fn a_fetch(gw: &str, feed: &ci_spawn::Feed, f: &ci_spawn::Fetch, work: &Path, boxdir: &Path, log: &Path, root: &Path, run: u64) -> Result<Option<Outcome>> {
        std::fs::create_dir_all(boxdir).unwrap();
        std::fs::write(log, "").unwrap();
        let r = SpawnRunner { gateway: gw.to_string(), feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: Some(f.clone()), git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        fetch_crates(&r, f, feed, work, boxdir, &fetch_profile(), "wf/job", run, log, root)
    }

    /// The keys of the archives the data root keeps now.
    fn kept_keys(root: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(fetch_dir(root))
            .map(|d| {
                d.flatten()
                    .filter_map(|e| e.file_name().to_string_lossy().to_string().strip_suffix(".tar").map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    /// The key a checkout's lockfiles and this fetch make (mf-3i7).
    fn key_of(work: &Path, probe: &Path, f: &ci_spawn::Fetch) -> String {
        fetch_key(&fetch_payload(work, probe, f).unwrap(), &fetch_profile(), f)
    }

    /// Waits for `until` (an event another thread works towards), with a generous bound.
    fn until(what: &str, mut ok: impl FnMut() -> bool) {
        let t0 = Instant::now();
        while !ok() && t0.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(ok(), "waited {} s for {what}", t0.elapsed().as_secs());
    }

    #[test]
    fn a_job_links_the_kept_fetch_and_its_prune_leaves_the_jobs_link() {
        // mf-fzj1: a job's archive is a hard link to the kept one, not a copy (~1 GB written per
        // job on home1). The kept fetch is a link to the job's upload, too.
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("fetched.tar");
        std::fs::write(&src, b"the crates").unwrap();
        let kept = keep_fetch(root.path(), "k", 7, &src).unwrap();
        let (a, b) = (root.path().join("a.tar"), root.path().join("b.tar"));
        take_fetch(&kept, &a).unwrap();
        take_fetch(&kept, &b).unwrap();
        let inode = |p: &Path| std::fs::metadata(p).unwrap().ino();
        for p in [&src, &a, &b] {
            assert_eq!(inode(p), inode(&kept), "{} shares the kept archive's inode", p.display());
        }
        assert_eq!(std::fs::metadata(&kept).unwrap().nlink(), 4);
        assert!(!std::fs::read_dir(fetch_dir(root.path())).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with('.')), "no temporary left");
        // Taken again (a retried job): still the one link, replaced.
        take_fetch(&kept, &a).unwrap();
        assert_eq!(inode(&a), inode(&kept));
        // The cache dropping it (a prune) leaves the job's file whole.
        std::fs::remove_file(&kept).unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), b"the crates");
        // Where there can't be a link, a copy.
        let to = root.path().join("no-such-dir-yet");
        assert!(link_or_copy(&root.path().join("missing"), &to).is_err(), "nothing to link or copy is an error");
    }

    /// mf-fzj1's evidence: what one job writes to disk to get a kept fetch into its payload, as main
    /// did it (a copy into the box directory, then `tar -cf box.tar`) and as it is now (a link, then
    /// the payload streamed). `MF_FZJ1_MIB` sets the archive's size (default 1024). Run with
    /// `taskset -c 0-1 cargo test --bin mf -- --ignored --nocapture payload_bytes_written`.
    #[test]
    #[ignore]
    fn payload_bytes_written_per_job_before_and_after() {
        use std::os::unix::fs::MetadataExt;
        let mib: u64 = std::env::var("MF_FZJ1_MIB").ok().and_then(|v| v.parse().ok()).unwrap_or(1024);
        let root = tempfile::tempdir_in(std::env::var("MF_FZJ1_DIR").unwrap_or_else(|_| "/volumes/target".into())).unwrap();
        let src = root.path().join("fetched.tar");
        {
            let mut f = std::fs::File::create(&src).unwrap();
            let chunk: Vec<u8> = (0..(1u32 << 20)).map(|i| (i % 253) as u8).collect();
            for _ in 0..mib {
                std::io::Write::write_all(&mut f, &chunk).unwrap();
            }
        }
        let kept = keep_fetch(root.path(), "k", 1, &src).unwrap();
        let kept_ino = std::fs::metadata(&kept).unwrap().ino();
        let wchar = || std::fs::read_to_string("/proc/self/io").ok().and_then(|s| s.lines().find_map(|l| l.strip_prefix("wchar: ").and_then(|v| v.trim().parse::<u64>().ok()))).unwrap_or(0);
        // Bytes on disk the job made: every file in its paths that isn't the kept archive's inode.
        let made = |paths: &[&Path]| -> u64 {
            let mut n = 0;
            let mut walk = vec![];
            walk.extend(paths.iter().map(|p| p.to_path_buf()));
            while let Some(p) = walk.pop() {
                let Ok(m) = std::fs::symlink_metadata(&p) else { continue };
                if m.is_dir() {
                    walk.extend(std::fs::read_dir(&p).unwrap().flatten().map(|e| e.path()));
                } else if m.ino() != kept_ino {
                    n += m.blocks() * 512;
                }
            }
            n
        };
        let job = |name: &str| {
            let d = root.path().join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("job.sh"), "cargo test\n").unwrap();
            d
        };
        // Before (main at 75fb023): take_fetch copied, pack wrote box.tar, the feed served it.
        let d = job("before");
        let (w0, t0) = (wchar(), std::time::Instant::now());
        std::fs::copy(&kept, d.join(FETCHED)).unwrap();
        let tarball = d.with_extension("tar");
        assert!(Command::new("tar").arg("-C").arg(&d).arg("-cf").arg(&tarball).arg(".").status().unwrap().success());
        std::io::copy(&mut std::fs::File::open(&tarball).unwrap(), &mut std::io::sink()).unwrap();
        let before = (made(&[&d, &tarball]), wchar() - w0, t0.elapsed());
        // After: a link, then the payload as the feed streams it.
        let d = job("after");
        let (w0, t0) = (wchar(), std::time::Instant::now());
        take_fetch(&kept, &d.join(FETCHED)).unwrap();
        let sent = std::io::copy(&mut ci_spawn::pack_stream(&d).unwrap(), &mut std::io::sink()).unwrap();
        let after = (made(&[&d, &d.with_extension("tar")]), wchar() - w0, t0.elapsed());
        println!("mf-fzj1, a {mib} MiB kept fetch, one job:");
        println!("  before: {:>12} bytes on disk made, {:>12} bytes written by mf itself, {:.2?}", before.0, before.1, before.2);
        println!("  after:  {:>12} bytes on disk made, {:>12} bytes written by mf itself, {:.2?}; payload {sent} bytes streamed", after.0, after.1, after.2);
        assert!(after.0 < (1 << 20), "after: the job writes no copy of the archive");
        assert!(before.0 >= 2 * mib * (1 << 20), "before: two copies");
    }

    #[test]
    fn several_jobs_take_one_kept_fetch_at_once_and_pack() {
        // mf-1gy: mf-3i7's tests ran jobs one at a time. Several jobs of one run taking a kept
        // archive at once while each packs its box is what made wk-gaox4's hard link fail: tar
        // saw the shared inode's change time move and said "file changed as we read it". Linked
        // again (mf-fzj1), and packed as the payload streams it: tar never reads the link.
        use std::os::unix::fs::MetadataExt;
        const JOBS: usize = 8;
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let bin = fake_fetch_bin(t.path(), 0);
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &bin, None);
        let f = fetch_cfg(&t.path().join("seed"));
        let w = repo_with(&[("package-lock.json", "{}\n")]);
        // One fetch run first, kept for the run's jobs behind it.
        a_fetch(&gw, &feed, &f, w.path(), &t.path().join("seedjob"), &t.path().join("seedjob.log"), root.path(), 7).unwrap();
        assert_eq!(spawns.lock().unwrap().len(), 1, "the seed fetch started one box");
        let key = kept_keys(root.path()).pop().expect("a kept fetch archive");
        let kept = fetch_dir(root.path()).join(format!("{key}.tar"));
        // Make the archive big enough that packing and siblings taking it overlap in time.
        let payload = t.path().join("payload");
        std::fs::create_dir_all(&payload).unwrap();
        std::fs::write(payload.join("crates"), vec![b'x'; 4 << 20]).unwrap();
        let big = t.path().join("big.tar");
        assert!(Command::new("tar").arg("-C").arg(&payload).args(["-cf"]).arg(&big).arg(".").status().unwrap().success());
        std::fs::rename(&big, &kept).unwrap();

        let barrier = std::sync::Barrier::new(JOBS);
        let gw = gw.as_str();
        let work = w.path();
        let rootp = root.path();
        let keptp = kept.as_path();
        let tdir = t.path();
        let results: Vec<(u64, u64)> = std::thread::scope(|sc| {
            let handles: Vec<_> = (0..JOBS)
                .map(|i| {
                    let (feed, f, barrier) = (&feed, &f, &barrier);
                    sc.spawn(move || {
                        let boxdir = tdir.join(format!("job{i}"));
                        let log = tdir.join(format!("job{i}.log"));
                        std::fs::create_dir_all(&boxdir).unwrap();
                        std::fs::write(boxdir.join("job.txt"), format!("job {i}\n")).unwrap();
                        barrier.wait();
                        let out = a_fetch(gw, feed, f, work, &boxdir, &log, rootp, 8).unwrap();
                        assert!(out.is_none(), "job {i} did not use the kept fetch");
                        // Packed as its box would fetch it, while its siblings link the same inode.
                        let tarball = boxdir.with_extension("tar");
                        let mut stream = ci_spawn::pack_stream(&boxdir).unwrap();
                        std::io::copy(&mut stream, &mut std::fs::File::create(&tarball).unwrap()).unwrap_or_else(|e| panic!("job {i} packing failed: {e}"));
                        let listed = Command::new("tar").arg("-tf").arg(&tarball).output().unwrap();
                        assert!(listed.status.success());
                        assert!(String::from_utf8_lossy(&listed.stdout).lines().any(|l| l.trim_start_matches("./") == FETCHED), "job {i}'s tar has the crates");
                        let m = std::fs::metadata(boxdir.join(FETCHED)).unwrap();
                        (m.ino(), m.nlink())
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(spawns.lock().unwrap().len(), 1, "the kept fetch serves all jobs: no new fetch box");
        let kept_ino = std::fs::metadata(keptp).unwrap().ino();
        for (i, (ino, nlink)) in results.into_iter().enumerate() {
            assert_eq!(ino, kept_ino, "job {i}'s archive is a link to the kept one (mf-fzj1), not a copy");
            assert!(nlink >= 2, "job {i}: {nlink} links");
        }
        for i in 0..JOBS {
            let log = std::fs::read_to_string(tdir.join(format!("job{i}.log"))).unwrap();
            assert!(log.contains("crates from an earlier fetch (") && log.contains(", run 7)"), "job {i}: {log}");
        }
    }

    #[test]
    fn two_jobs_with_the_same_lockfiles_in_a_run_start_one_fetch_box() {
        // mf-3i7: a run's jobs read the same lockfiles. The first fetches; the next uses what it
        // fetched, so a job waits for room for its job's box only.
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let bin = fake_fetch_bin(t.path(), 0);
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &bin, None);
        let f = fetch_cfg(&t.path().join("seed"));
        let w = repo_with(&[("package.json", "{}\n"), ("package-lock.json", "{}\n")]);
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        a_fetch(&gw, &feed, &f, w.path(), &a, &t.path().join("a.log"), root.path(), 7).unwrap();
        a_fetch(&gw, &feed, &f, w.path(), &b, &t.path().join("b.log"), root.path(), 7).unwrap();
        let boxes = spawns.lock().unwrap().clone();
        assert_eq!(boxes.len(), 1, "one fetch box for the run: {boxes:?}");
        assert!(a.join(FETCHED).is_file() && b.join(FETCHED).is_file(), "both job boxes have the crates at {FETCHED}");
        let log = std::fs::read_to_string(t.path().join("b.log")).unwrap();
        assert!(log.contains("microforge: crates from an earlier fetch (") && log.contains(", run 7)"), "{log}");
    }

    #[test]
    fn a_second_run_with_the_same_lockfiles_starts_no_fetch_box() {
        // mf-3i7: what a passed fetch kept serves the next run of the same lockfiles, image and
        // fetch settings.
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let bin = fake_fetch_bin(t.path(), 0);
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &bin, None);
        let f = fetch_cfg(&t.path().join("seed"));
        let w = repo_with(&[("package-lock.json", "{}\n")]);
        a_fetch(&gw, &feed, &f, w.path(), &t.path().join("a"), &t.path().join("a.log"), root.path(), 7).unwrap();
        assert_eq!(spawns.lock().unwrap().len(), 1);
        a_fetch(&gw, &feed, &f, w.path(), &t.path().join("b"), &t.path().join("b.log"), root.path(), 8).unwrap();
        let boxes = spawns.lock().unwrap().clone();
        assert_eq!(boxes.len(), 1, "the second run starts no box: {boxes:?}");
        assert!(t.path().join("b").join(FETCHED).is_file(), "the earlier archive is in its box directory");
        let log = std::fs::read_to_string(t.path().join("b.log")).unwrap();
        assert!(log.contains("crates from an earlier fetch (") && log.contains(", run 7)"), "the run that fetched it: {log}");
    }

    #[test]
    fn a_changed_npmrc_starts_a_fetch_and_a_changed_source_file_does_not() {
        // mf-3i7: a registry in .npmrc changes what is fetched though the lockfile doesn't; a
        // source file (the box gets only an empty stand-in for it) never does.
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let bin = fake_fetch_bin(t.path(), 0);
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &bin, None);
        let f = fetch_cfg(&t.path().join("seed"));
        let lock = ("package-lock.json", "{\"v\":1}\n");
        let a = repo_with(&[lock, (".npmrc", "registry=https://a.example/\n"), ("src/main.rs", "fn main() {}\n")]);
        let b = repo_with(&[lock, (".npmrc", "registry=https://a.example/\n"), ("src/main.rs", "fn main() { println!(); }\n")]);
        let c = repo_with(&[lock, (".npmrc", "registry=https://b.example/\n"), ("src/main.rs", "fn main() {}\n")]);
        a_fetch(&gw, &feed, &f, a.path(), &t.path().join("a"), &t.path().join("a.log"), root.path(), 7).unwrap();
        a_fetch(&gw, &feed, &f, b.path(), &t.path().join("b"), &t.path().join("b.log"), root.path(), 8).unwrap();
        assert_eq!(spawns.lock().unwrap().len(), 1, "a changed source file reuses the archive");
        a_fetch(&gw, &feed, &f, c.path(), &t.path().join("c"), &t.path().join("c.log"), root.path(), 9).unwrap();
        assert_eq!(spawns.lock().unwrap().len(), 2, "a changed .npmrc is fetched anew");
    }

    #[test]
    fn a_changed_lockfile_starts_a_fetch_of_its_own() {
        // mf-3i7: the key is the lockfiles' contents, so a changed one is fetched, not answered
        // from the archive of the one before it.
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let bin = fake_fetch_bin(t.path(), 0);
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &bin, None);
        let f = fetch_cfg(&t.path().join("seed"));
        let old = repo_with(&[("package-lock.json", "{\"v\":1}\n")]);
        let new = repo_with(&[("package-lock.json", "{\"v\":2}\n")]);
        a_fetch(&gw, &feed, &f, old.path(), &t.path().join("a"), &t.path().join("a.log"), root.path(), 7).unwrap();
        a_fetch(&gw, &feed, &f, old.path(), &t.path().join("b"), &t.path().join("b.log"), root.path(), 7).unwrap();
        assert_eq!(spawns.lock().unwrap().len(), 1, "the old lockfiles' archive serves again");
        a_fetch(&gw, &feed, &f, new.path(), &t.path().join("c"), &t.path().join("c.log"), root.path(), 8).unwrap();
        let boxes = spawns.lock().unwrap().clone();
        assert_eq!(boxes.len(), 2, "the changed lockfile is fetched: {boxes:?}");
        let log = std::fs::read_to_string(t.path().join("c.log")).unwrap();
        assert!(!log.contains("crates from an earlier fetch"), "{log}");
        let keys = kept_keys(root.path());
        assert!(keys.contains(&key_of(old.path(), &t.path().join("p1"), &f)) && keys.contains(&key_of(new.path(), &t.path().join("p2"), &f)), "{keys:?}");
    }

    #[test]
    fn a_failed_fetch_is_neither_kept_nor_reused() {
        // mf-3i7: a box that failed kept nothing, so the next job of those lockfiles fetches
        // again rather than use an archive that isn't there.
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let f = fetch_cfg(&t.path().join("seed"));
        let good = repo_with(&[("package-lock.json", "{\"v\":1}\n")]);
        let bad = repo_with(&[("package-lock.json", "{\"v\":2}\n")]);
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &fake_fetch_bin(t.path(), 0), None);
        a_fetch(&gw, &feed, &f, good.path(), &t.path().join("a"), &t.path().join("a.log"), root.path(), 7).unwrap();
        assert_eq!(kept_keys(root.path()).len(), 1, "a passed fetch is kept");
        // This box's npm fails as its own (no network errors): no retry, and nothing to keep.
        let bad_bin = fake_fetch_bin(&t.path().join("bad"), 3);
        let (bad_gw, bad_spawns) = ci_spawn::passing_gateway(&feed, t.path().join("bad-boxes"), &bad_bin, None);
        let out = a_fetch(&bad_gw, &feed, &f, bad.path(), &t.path().join("b"), &t.path().join("b.log"), root.path(), 8).unwrap();
        let failed = matches!(out, Some(Outcome::BoxFailed(-1)));
        assert!(failed, "the job ends where its fetch failed");
        assert_eq!(bad_spawns.lock().unwrap().len(), 1, "a failure of the box's own isn't retried");
        let key_b = key_of(bad.path(), &t.path().join("p"), &f);
        assert!(!fetch_dir(root.path()).join(format!("{key_b}.tar")).exists(), "a failed fetch is never kept");
        a_fetch(&gw, &feed, &f, bad.path(), &t.path().join("c"), &t.path().join("c.log"), root.path(), 9).unwrap();
        let boxes = spawns.lock().unwrap().clone();
        assert_eq!(boxes.len(), 2, "the same lockfiles fetch again after the failure: {boxes:?}");
        assert!(fetch_dir(root.path()).join(format!("{key_b}.tar")).exists(), "and what passed is kept");
    }

    #[test]
    fn the_oldest_fetch_archive_goes_when_the_bound_is_passed() {
        // mf-3i7: a data root keeps FETCH_KEEP archives, newest; the oldest goes as one is kept,
        // and never from under a job whose box meanwhile uses it.
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let bin = fake_fetch_bin(t.path(), 0);
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &bin, None);
        let f = fetch_cfg(&t.path().join("seed"));
        let mut keys = vec![];
        for i in 0..FETCH_KEEP + 1 {
            let w = repo_with(&[("package-lock.json", &format!("{{\"v\":{i}}}\n"))]);
            keys.push(key_of(w.path(), &t.path().join(format!("probe{i}")), &f));
            a_fetch(&gw, &feed, &f, w.path(), &t.path().join(format!("job{i}")), &t.path().join(format!("job{i}.log")), root.path(), i as u64 + 1).unwrap();
        }
        assert_eq!(spawns.lock().unwrap().len(), FETCH_KEEP + 1, "each new lockfile fetches");
        let kept = kept_keys(root.path());
        assert_eq!(kept.len(), FETCH_KEEP, "the bound holds: {kept:?}");
        assert!(!kept.contains(&keys[0]), "the oldest went: {kept:?}");
        assert!(kept.contains(keys.last().unwrap()));
        // The first job's box directory still has its archive: the cache dropped its link, not
        // the job's.
        let first = t.path().join("job0").join(FETCHED);
        assert!(first.is_file(), "the job's own link to the archive stays");
        let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&first).output().unwrap().stdout).unwrap();
        assert!(listed.contains(".npm-cache/_cacache/lit"), "{listed}");
    }

    #[test]
    fn two_jobs_asking_at_once_share_one_fetch_box() {
        // mf-3i7: jobs that need the same fetch at the same time share the first one's box; the
        // second waits in the process (no second box, no polling of files).
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let gate = Arc::new(ci_spawn::SpawnGate::shut());
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &fake_fetch_bin(t.path(), 0), Some(gate.clone()));
        let f = fetch_cfg(&t.path().join("seed"));
        let w = repo_with(&[("package-lock.json", "{}\n")]);
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        let (boxes, waiting) = std::thread::scope(|sc| {
            let ta = sc.spawn(|| a_fetch(&gw, &feed, &f, w.path(), &a, &t.path().join("a.log"), root.path(), 7));
            // Its box is at the gateway, held there: the fetch is this process's now.
            until("the first fetch box to start", || !spawns.lock().unwrap().is_empty());
            let tb = sc.spawn(|| a_fetch(&gw, &feed, &f, w.path(), &b, &t.path().join("b.log"), root.path(), 7));
            // It waits here, or starts a box of its own (which the gateway holds too).
            until("the second job to wait for the first", || fetch_waiters(root.path()) == 1 || spawns.lock().unwrap().len() > 1);
            let seen = (spawns.lock().unwrap().len(), fetch_waiters(root.path()));
            gate.open();
            ta.join().unwrap().unwrap();
            tb.join().unwrap().unwrap();
            seen
        });
        assert_eq!(boxes, 1, "one box, not two: {:?}", *spawns.lock().unwrap());
        assert_eq!(waiting, 1, "the second job waits for the first's box");
        assert!(a.join(FETCHED).is_file() && b.join(FETCHED).is_file(), "both jobs get the crates");
        let log = std::fs::read_to_string(t.path().join("b.log")).unwrap();
        assert!(log.contains("crates from an earlier fetch (") && log.contains(", run 7)"), "{log}");
    }

    #[test]
    fn a_stopped_runs_fetch_box_still_serves_the_job_of_another_run_waiting_for_it() {
        // mf-b5a review: a run stopped as superseded led the shared fetch, and the other run's job
        // waiting for it ended with the stopped run's end. The fetch box ignores its run's stop.
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let gate = Arc::new(ci_spawn::SpawnGate::shut());
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &fake_fetch_bin(t.path(), 0), Some(gate.clone()));
        let f = fetch_cfg(&t.path().join("seed"));
        let w = repo_with(&[("package-lock.json", "{}\n")]);
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        let (out_a, out_b) = std::thread::scope(|sc| {
            let ta = sc.spawn(|| {
                // Its run is already stopped.
                ci_spawn::set_run_stop(Some(Arc::new(std::sync::atomic::AtomicBool::new(true))));
                a_fetch(&gw, &feed, &f, w.path(), &a, &t.path().join("a.log"), root.path(), 7)
            });
            until("the stopped run's fetch box to start", || !spawns.lock().unwrap().is_empty());
            let tb = sc.spawn(|| a_fetch(&gw, &feed, &f, w.path(), &b, &t.path().join("b.log"), root.path(), 8));
            until("the other run's job to wait for it", || fetch_waiters(root.path()) == 1);
            gate.open();
            (ta.join().unwrap(), tb.join().unwrap())
        });
        assert!(matches!(out_a, Ok(None)), "the fetch itself passed");
        assert!(matches!(out_b, Ok(None)), "the other run's job gets the crates, not the stop");
        assert!(b.join(FETCHED).is_file());
    }

    #[test]
    fn jobs_that_share_a_failed_fetch_fail_as_the_first_did() {
        // mf-3i7: a shared box that fails ends every job waiting for it as it ended the first,
        // with the same summary, rather than each waiting for a box that will not come.
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let gate = Arc::new(ci_spawn::SpawnGate::shut());
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &fake_fetch_bin(t.path(), 3), Some(gate.clone()));
        let f = fetch_cfg(&t.path().join("seed"));
        let w = repo_with(&[("package-lock.json", "{}\n")]);
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        let (out_a, out_b, boxes, waiting) = std::thread::scope(|sc| {
            let ta = sc.spawn(|| a_fetch(&gw, &feed, &f, w.path(), &a, &t.path().join("a.log"), root.path(), 7));
            until("the first fetch box to start", || !spawns.lock().unwrap().is_empty());
            let tb = sc.spawn(|| a_fetch(&gw, &feed, &f, w.path(), &b, &t.path().join("b.log"), root.path(), 7));
            // It waits here, or starts a box of its own (which the gateway holds too).
            until("the second job to wait for the first", || fetch_waiters(root.path()) == 1 || spawns.lock().unwrap().len() > 1);
            let seen = (spawns.lock().unwrap().len(), fetch_waiters(root.path()));
            gate.open();
            let (out_a, out_b) = (ta.join().unwrap().unwrap(), tb.join().unwrap().unwrap());
            (out_a, out_b, seen.0, seen.1)
        });
        assert!(matches!(out_a, Some(Outcome::BoxFailed(-1))), "the first job ends where its fetch failed");
        assert!(matches!(out_b, Some(Outcome::BoxFailed(-1))), "the waiting job fails as the first did");
        let seen = spawns.lock().unwrap().clone();
        assert_eq!(boxes, 1, "one box for both: {seen:?}");
        assert_eq!(waiting, 1, "the second job waits for the first's box");
        for who in ["a", "b"] {
            let log = std::fs::read_to_string(t.path().join(format!("{who}.log"))).unwrap();
            assert!(log.contains("fetching crates or npm packages failed"), "{who}: {log}");
        }
        assert!(kept_keys(root.path()).is_empty(), "a failed fetch is never kept");
    }

    use super::*;
    use crate::ci_publish::base_ref;
    use crate::ci_worker::publish_matches;
    use crate::ci_settings::parse;
    use crate::ci_drain::{drain, flight_done, in_flight_waits};
    use crate::ci_workers::{REQUEUE_MAX, REQUEUED, adopt_boxes, interrupted, owner_gone, recover, sweep_work, take};

    fn job(id: &str) -> PlannedJob {
        PlannedJob { id: id.into(), runs_on: "default".into(), lfs: false, needs: vec![], env: BTreeMap::new(), timeout_minutes: None, continue_on_error: false, publish: None, warm: None, steps: vec![], notice: None, unpublished: None }
    }

    #[test]
    fn a_publishing_job_holds_its_publish_unless_a_job_needs_it_or_it_is_signed() {
        let publish = |sign: &[&str]| workflow::Publish { package: "site".into(), version: "${MF_SHA}".into(), files: vec!["a".into()], sign: sign.iter().map(|s| s.to_string()).collect() };
        let mut b = job("site/build");
        b.publish = Some(publish(&[]));
        let mut gate = job("site/gate");
        assert!(hold_publish(&[gate.clone(), b.clone()], &b), "an unsigned publish waits for its gate");
        gate.needs = vec!["site/build".into()];
        assert!(!hold_publish(&[gate.clone(), b.clone()], &b), "a job that needs the package can fetch it at once");
        let mut mid = job("site/mid");
        mid.needs = vec!["site/build".into()];
        let mut end = job("site/end");
        end.needs = vec!["site/mid".into()];
        assert!(!hold_publish(&[b.clone(), mid, end], &b), "even through a chain of needs");
        let mut signed = b.clone();
        signed.publish = Some(publish(&["a"]));
        assert!(hold_publish(&[gate, signed.clone()], &signed), "a signed publish always waits");
    }

    #[test]
    fn a_job_depends_on_a_signed_publisher_through_its_needs() {
        let mut signed = job("site/build");
        signed.publish = Some(workflow::Publish { package: "mf-main".into(), version: "${MF_SHA}".into(), files: vec!["a".into()], sign: vec!["a".into()] });
        let mut deploy = job("site/deploy");
        deploy.needs = vec!["site/build".into()];
        let mut wrap = job("site/wrap");
        wrap.needs = vec!["site/deploy".into()];
        let gate = job("site/gate");
        assert!(depends_on(&[signed.clone(), deploy.clone(), gate.clone()], &deploy.id, &signed.id));
        assert!(depends_on(&[signed.clone(), deploy, wrap, gate.clone()], "site/wrap", &signed.id), "through a chain of needs");
        assert!(!depends_on(&[signed.clone(), gate.clone()], &gate.id, &signed.id), "an independent gate does not depend on the publish");
        assert!(!depends_on(&[signed, gate], "site/gate", "site/missing"), "a missing ancestor is no dependency");
    }

    /// The box has no reach (so no network) and its own zone, within the job's limits.
    #[test]
    fn a_jobs_box_has_no_reach() {
        let b = BoxSpec { image: Some("ci:1".into()), memory: "2g".into(), cpus: 2 };
        let y = box_manifest(&job("ci/Rust_Tests.with.a.very.long.name"), &b, Duration::from_secs(600)).unwrap();
        let m: serde_json::Value = serde_yaml::from_str(&y).unwrap();
        assert_eq!(m["program"]["name"], "mf-ci-ci-rust-tests-with-a-very");
        assert_eq!(m["program"]["image"], "ci:1");
        assert_eq!(m["program"]["command"], serde_json::json!(["bash", "/workspace/run.sh"]));
        let zone = serde_json::json!({ "name": "mf-ci", "limits": { "memory": "2g", "cpus": 2, "timeout": "600s" } });
        assert_eq!(m["zone"], zone);
        assert!(m["zone"].get("reach").is_none() && m["zone"].get("inject").is_none());
        let none = box_manifest(&job("a/b"), &BoxSpec { image: None, memory: "1g".into(), cpus: 1 }, Duration::ZERO).unwrap();
        let m: serde_json::Value = serde_yaml::from_str(&none).unwrap();
        assert!(m["program"].get("image").is_none());
        assert_eq!(m["zone"]["limits"]["timeout"], "1s");
    }

    #[test]
    fn the_box_prelude_quotes_its_env() {
        let env = BTreeMap::from([("A".to_string(), "it's $HOME".to_string())]);
        let p = box_prelude(&env);
        assert!(p.contains("export A='it'\\''s $HOME'\n"), "{p}");
        assert!(p.ends_with("cd /workspace/work\nexec bash /workspace/job.sh\n"));
    }

    #[test]
    fn jobs_at_once() {
        assert_eq!(parse("jobs = 2").unwrap().jobs, 2);
        assert!(parse("jobs = 0").is_err());
    }

    #[test]
    fn a_box_end_with_exit_97_says_the_job_never_reached_mf() {
        let e = explain_box_end(r#"{"kind":"run_finished","status":"failed","exit_status":97,"output_tail":""}"#);
        assert!(e.contains("couldn't reach mf's job feed"), "{e}");
        assert_eq!(explain_box_end(r#"{"status":"failed","cause":"oom","exit_status":137}"#), r#"{"status":"failed","cause":"oom","exit_status":137}"#);
        assert!(!explain_box_end("ran for 97 seconds").contains("job feed"), "97 alone isn't the bootstrap's exit");
    }

    /// mf serve refuses a [release] key CI jobs could read (mf-gah.6).
    #[test]
    fn a_release_key_jobs_could_read_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let shared = d.path().join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let hidden = d.path().join("hidden.pem");
        let exposed = shared.join("key.pem");
        std::fs::write(&hidden, "k").unwrap();
        std::fs::write(&exposed, "k").unwrap();
        let rc = |k: &std::path::Path| crate::release::ReleaseConfig { key_file: k.to_path_buf(), environment: "mf-ci".into() };
        let bwrap = parse(&format!("ro_binds = [\"{}:/cache\"]", shared.display())).unwrap();
        let e = format!("{:#}", crate::release::check_key_hidden(&rc(&exposed), &bwrap).unwrap_err());
        assert!(e.contains("every CI job could read it"), "{e}");
        crate::release::check_key_hidden(&rc(&hidden), &bwrap).expect("a key outside what jobs see");
        let etc_key = std::path::Path::new("/etc/hostname");
        if etc_key.exists() {
            assert!(crate::release::check_key_hidden(&rc(etc_key), &bwrap).is_err(), "/etc is bound into every bwrap job");
        }
        let none = parse("sandbox = \"none\"").unwrap();
        let e = format!("{:#}", crate::release::check_key_hidden(&rc(&hidden), &none).unwrap_err());
        assert!(e.contains("sandbox = \"none\""), "{e}");
        let off = parse("sandbox = \"off\"").unwrap();
        crate::release::check_key_hidden(&rc(&exposed), &off).unwrap();
    }

    #[test]
    fn in_a_box_paths_in_the_image_are_linked_or_copied_before_the_job() {
        let ro = [(PathBuf::from("/usr/local/cargo/registry/cache"), PathBuf::from("/workspace/cargo/registry/cache"))];
        let ov = [(PathBuf::from("/opt/npm cache"), PathBuf::from("/workspace/npm"))];
        let p = box_prelude_in(&BTreeMap::new(), "/workspace", &ro, &ov);
        assert!(p.contains("[ -e '/usr/local/cargo/registry/cache' ] || "), "{p}");
        assert!(p.contains("ln -sfn '/usr/local/cargo/registry/cache' '/workspace/cargo/registry/cache'"), "{p}");
        assert!(p.contains("cp -a '/opt/npm cache'/. '/workspace/npm'/"), "{p}");
        // They run before the job, which stays last.
        assert!(p.find("ln -sfn").unwrap() < p.find("exec bash").unwrap());
        // Run for real: a link and a writable copy appear, the image's originals untouched.
        let t = tempfile::tempdir().unwrap();
        let (img, job) = (t.path().join("img"), t.path().join("job"));
        std::fs::create_dir_all(img.join("ro")).unwrap();
        std::fs::create_dir_all(img.join("ov")).unwrap();
        std::fs::write(img.join("ov/f"), "orig").unwrap();
        std::fs::create_dir_all(job.join("work")).unwrap();
        std::fs::write(job.join("job.sh"), "test -L ../ro && echo changed > ../ov/f").unwrap();
        let p = box_prelude_in(&BTreeMap::new(), &job.display().to_string(), &[(img.join("ro"), job.join("ro"))], &[(img.join("ov"), job.join("ov"))]);
        let st = Command::new("bash").arg("-c").arg(&p).status().unwrap();
        assert!(st.success());
        assert_eq!(std::fs::read_to_string(job.join("ov/f")).unwrap().trim(), "changed");
        assert_eq!(std::fs::read_to_string(img.join("ov/f")).unwrap(), "orig");
        // A path the image lacks stops the job, saying which.
        let p = box_prelude_in(&BTreeMap::new(), &job.display().to_string(), &[(img.join("nope"), job.join("x"))], &[]);
        let o = Command::new("bash").arg("-c").arg(&p).output().unwrap();
        assert_eq!(o.status.code(), Some(97));
        assert!(String::from_utf8_lossy(&o.stderr).contains("is not in this image"));
    }

    #[test]
    fn a_spawned_jobs_prelude_runs_where_its_payload_was_unpacked() {
        let p = box_prelude_in(&BTreeMap::new(), "\"$MF_BOX\"", &[], &[]);
        assert!(p.contains("cd \"$MF_BOX\"/work\n"), "{p}");
        assert!(p.contains("exec bash \"$MF_BOX\"/job.sh\n"), "{p}");
        assert!(box_prelude(&BTreeMap::new()).contains("cd /workspace/work\n"));
        let t = BTreeMap::from([("TMPDIR".to_string(), "/workspace/.tmp".to_string())]);
        assert!(box_prelude(&t).contains("mkdir -p \"$TMPDIR\"\n"));
        assert!(!box_prelude(&BTreeMap::new()).contains("TMPDIR"));
    }

    #[test]
    fn a_commit_whose_run_finished_reads_passed_while_its_worker_is_still_in_flight() {
        // mf-gc2: a fast-forwarded main is the branch run's sha, and its worker keeps (repo, sha)
        // in flight until it has cleared the spool row, after the note already says pass. Under
        // load that window is long enough for a status read to land in it.
        let f = crate::testfx::fx();
        let sha = f.commit("main", None, "gc2-in-flight");
        f.note(&sha, "pass", 7, "2026-12-06T10:00:00Z");
        let flight = |stage: Stage| IN_FLIGHT.lock().unwrap().push(InFlight { repo: "r".into(), sha: sha.clone(), stage, spool: Some(0), job: None });
        let unflight = || IN_FLIGHT.lock().unwrap().retain(|f| f.repo != "r" || f.sha != sha);
        let ci = || f.forge.status("r", "main").unwrap()["ci"].clone();
        // The flight is the run that wrote this note: it is only clearing up, not waiting.
        flight(Stage::Run(7));
        let st = ci();
        assert_eq!(st["status"], "pass", "a run that wrote its note isn't waiting for a worker: {st}");
        // Taken again while that flight clears up (a merge spools the same commit): it waits.
        flight(Stage::Planning);
        let st = ci();
        assert_eq!(st["status"], "queued", "a second take isn't hidden by the run before it: {st}");
        // Taken for a rerun and not planned yet: a real run still waits.
        unflight();
        flight(Stage::Planning);
        let st = ci();
        assert_eq!(st["status"], "queued", "a rerun taken and not yet run waits: {st}");
        // Taken, and it will run nothing (a merge spools main's head): nothing of it waits.
        unflight();
        flight(Stage::Nothing);
        let st = ci();
        assert_eq!(st["status"], "pass", "a flight that will run nothing isn't waiting: {st}");
        unflight();
    }

    #[test]
    fn a_status_read_while_a_taken_job_is_planned_asks_whether_it_runs_anything() {
        // mf-3sc9: a second push of a passed commit (another branch at the same sha) is taken and sits
        // in Planning until its worker has asked whether it runs anything. A read in that window
        // called the passed commit "queued", so `mf ci wait` returned and the next `mf status` said
        // not mergeable (the e2e gate test, under load). The window is held open here: no sleeps.
        let f = crate::testfx::fx();
        let sha = f.commit("main", None, "3sc9-planning");
        f.note(&sha, "pass", 7, "2026-12-06T10:00:00Z");
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/feature/x".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        let ci = || f.forge.status("r", "main").unwrap()["ci"].clone();
        let put = || IN_FLIGHT.lock().unwrap().push(InFlight { repo: "r".into(), sha: sha.clone(), stage: Stage::Planning, spool: Some(3), job: Some(job.clone()) });
        let unflight = || IN_FLIGHT.lock().unwrap().retain(|x| x.repo != "r" || x.sha != sha);
        assert!(!would_run(&f.forge, &job), "the passed commit's second take runs nothing");
        put();
        let st = ci();
        assert_eq!(st["status"], "pass", "a taken job that will run nothing isn't a run waiting, planned or not: {st}");
        unflight();
        // One that will run something is still a run waiting while it is planned.
        let other = f.commit("main", None, "3sc9-rerun");
        f.note(&other, "fail", 8, "2026-12-06T11:00:00Z");
        let job2 = crate::hooks::Job { sha: other.clone(), ..job.clone() };
        assert!(would_run(&f.forge, &job2), "a failed commit's rerun runs something");
        IN_FLIGHT.lock().unwrap().push(InFlight { repo: "r".into(), sha: other.clone(), stage: Stage::Planning, spool: Some(4), job: Some(job2) });
        let st = f.forge.status("r", "main").unwrap()["ci"].clone();
        assert_eq!(st["status"], "queued", "a rerun taken and not planned waits: {st}");
        IN_FLIGHT.lock().unwrap().retain(|x| x.repo != "r" || x.sha != other);
    }

    #[test]
    fn a_job_that_runs_nothing_sets_its_own_flight_not_another_roots_with_the_same_id() {
        // Tests run many data roots in one process, each counting its spool from 1: take() must
        // settle its own flight's stage, not the first flight with the same spool id (this made
        // a_workers_flight_says_whether_it_will_change_the_note fail now and then).
        let f = crate::testfx::fx();
        let sha = f.commit("main", None, "flight-of-its-own");
        f.note(&sha, "pass", 3, "2026-12-11T00:00:00Z");
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        crate::hooks::spool_job(&f.forge.root.dir, &job).unwrap();
        let id = crate::store::spool_waiting(&crate::store::open(&f.forge.root.dir).unwrap()).unwrap().len() as i64;
        let decoy = "another-roots-commit-with-the-same-spool-id";
        IN_FLIGHT.lock().unwrap().insert(0, InFlight { repo: "elsewhere".into(), sha: decoy.into(), stage: Stage::Planning, spool: Some(id), job: None });
        let (got, _) = take(&f.forge).unwrap().unwrap();
        assert_eq!(got, id, "the decoy shares the taken job's spool id");
        let stage = |repo: &str, sha: &str| IN_FLIGHT.lock().unwrap().iter().find(|x| x.repo == repo && x.sha == sha).map(|x| format!("{:?}", x.stage));
        assert_eq!(stage("r", &sha).as_deref(), Some("Nothing"), "its own flight: a job that runs nothing");
        assert_eq!(stage("elsewhere", decoy).as_deref(), Some("Planning"), "the other root's flight is left alone");
        IN_FLIGHT.lock().unwrap().retain(|x| !((x.repo == "r" && x.sha == sha) || x.sha == decoy));
    }

    #[test]
    fn a_workers_flight_says_whether_it_will_change_the_note() {
        // mf-gc2: the status read leans on the flight's stage, so the worker must set it: Nothing
        // for a job that will run nothing, and the run number once the note it writes is due.
        let f = crate::testfx::fx();
        let sha = f.commit("main", None, "gc2-nothing");
        f.note(&sha, "pass", 7, "2026-12-06T10:00:00Z");
        let spool = |f: &crate::testfx::Fx, sha: &str| {
            let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: sha.into(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
            crate::hooks::spool_job(&f.forge.root.dir, &job).unwrap();
        };
        let unflight = |sha: &str| IN_FLIGHT.lock().unwrap().retain(|x| x.repo != "r" || x.sha != sha);
        // A merge spools main's head, which adds no job: taken, it still isn't a run waiting.
        spool(&f, &sha);
        let _ = take(&f.forge).unwrap().unwrap();
        assert!(!in_flight_waits("r", &sha, 7), "a job that runs nothing isn't a run waiting");
        let st = f.forge.status("r", "main").unwrap();
        assert_eq!(st["ci"]["status"], "pass", "{st}");
        unflight(&sha);

        // A commit whose run is due: once the worker has planned run n, a note still saying the run
        // before is a run coming, not the finished run the read sees.
        let g = crate::testfx::fx();
        let sha = g.commit("main", None, "gc2-planned");
        spool(&g, &sha);
        let (_, job) = take(&g.forge).unwrap().unwrap();
        assert!(in_flight_waits("r", &sha, 7), "taken and not planned: a run is coming");
        run_commit(&g.forge, &job, None).unwrap();
        let note = g.forge.ci_note(&g.bare, &sha).unwrap().unwrap();
        assert_eq!((note.status.as_str(), note.run), ("error", 1), "no [ci] config fails the run: {note:?}");
        assert!(!in_flight_waits("r", &sha, note.run), "the note written is its own run's, not a wait");
        let st = g.forge.status("r", "main").unwrap();
        assert_eq!(st["ci"]["status"], "error", "the run that wrote this note isn't waiting: {st}");
        unflight(&sha);
    }

    /// Called by `take` just after a claim, while it holds the flights' lock (mf-61h's test).
    type AfterClaim = Box<dyn Fn(&crate::hooks::Job) + Send>;
    static AFTER_CLAIM: Mutex<Option<AfterClaim>> = Mutex::new(None);

    pub(crate) fn after_claim(job: &crate::hooks::Job) {
        if let Some(f) = AFTER_CLAIM.lock().unwrap().as_ref() {
            f(job);
        }
    }

    /// Called by `take` once its Planning flight is pushed and the lock let go, before it asks
    /// whether the job runs anything (mf-3sc9's test).
    static WHILE_PLANNED: Mutex<Option<AfterClaim>> = Mutex::new(None);

    pub(crate) fn while_planned(job: &crate::hooks::Job) {
        if let Some(f) = WHILE_PLANNED.lock().unwrap().as_ref() {
            f(job);
        }
    }

    #[test]
    fn take_leaves_a_planning_flight_that_status_reads_through_would_run() {
        // mf-3sc9: through take() itself, with its Planning window held open (no sleeps): a passed
        // sha's second take reads pass, a rerun that will run something reads queued.
        let f = crate::testfx::fx();
        let sha = f.commit("main", None, "3sc9-take");
        f.note(&sha, "pass", 7, "2026-12-06T10:00:00Z");
        let other = f.commit("agent/other", Some("main"), "3sc9-take-rerun");
        f.note_on(&other, "refs/heads/agent/other", "fail", 8, "2026-12-06T11:00:00Z");
        let mk = |sha: &str, r: &str| crate::hooks::Job { repo: "r".into(), git_ref: r.into(), sha: sha.into(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        for (job, branch, want) in [(mk(&sha, "refs/heads/feature/x"), "main", "pass"), (mk(&other, "refs/heads/agent/other"), "agent/other", "queued")] {
            crate::hooks::spool_job(&f.forge.root.dir, &job).unwrap();
            let (in_tx, in_rx) = std::sync::mpsc::channel::<()>();
            let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
            let (in_tx, go_rx) = (Mutex::new(in_tx), Mutex::new(go_rx));
            let mine = job.sha.clone();
            *WHILE_PLANNED.lock().unwrap() = Some(Box::new(move |j| {
                if j.sha == mine {
                    in_tx.lock().unwrap().send(()).unwrap();
                    let _ = go_rx.lock().unwrap().recv_timeout(Duration::from_secs(30));
                }
            }));
            std::thread::scope(|sc| {
                let worker = sc.spawn(|| take(&f.forge).unwrap().unwrap());
                in_rx.recv_timeout(Duration::from_secs(30)).expect("the worker is planning");
                let planning = IN_FLIGHT.lock().unwrap().iter().any(|x| x.sha == job.sha && matches!(x.stage, Stage::Planning) && x.job.is_some());
                let st = f.forge.status("r", branch).unwrap()["ci"]["status"].as_str().unwrap_or_default().to_string();
                go_tx.send(()).unwrap();
                worker.join().unwrap();
                assert!(planning, "take's flight carries its job while it is planned");
                assert_eq!(st, want, "status read while {} is planned", job.git_ref);
            });
            *WHILE_PLANNED.lock().unwrap() = None;
            IN_FLIGHT.lock().unwrap().retain(|x| x.repo != "r" || x.sha != job.sha);
        }
    }

    #[test]
    fn a_claimed_rerun_never_reads_as_the_verdict_before_it() {
        // mf-61h: between a worker claiming a rerun and its flight being there, a status read saw
        // neither (the row no longer waiting, no flight yet) and gave the run before's "fail" as the
        // commit's result: `mf ci wait` on the rerun returned at once, in a loaded CI box. A read in
        // that moment must say queued.
        let f = crate::testfx::fx();
        std::fs::write(&f.forge.root.config, "[ci]\nsandbox = \"none\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/bin:/bin\"\nHOME = \"/tmp\"\n").unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: exit 1\n";
        let branch = "agent/mf-61h-claimed";
        let sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        crate::hooks::spool_job(&f.forge.root.dir, &job).unwrap();
        let (id, taken) = take(&f.forge).unwrap().unwrap();
        run_commit(&f.forge, &taken, Some(id)).unwrap();
        flight_done(id);
        let ci = |forge: &Forge| forge.status("r", branch).unwrap()["ci"]["status"].as_str().unwrap_or_default().to_string();
        assert_eq!(ci(&f.forge), "fail", "run 1's verdict");
        // A rerun, and a worker held just after claiming it.
        crate::hooks::spool_job(&f.forge.root.dir, &job).unwrap();
        let (claimed_tx, claimed_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (claimed_tx, go_rx) = (Mutex::new(claimed_tx), Mutex::new(go_rx));
        let mine = sha.clone();
        *AFTER_CLAIM.lock().unwrap() = Some(Box::new(move |j| {
            if j.sha == mine {
                claimed_tx.lock().unwrap().send(()).unwrap();
                let _ = go_rx.lock().unwrap().recv_timeout(Duration::from_secs(30));
            }
        }));
        std::thread::scope(|sc| {
            let worker = sc.spawn(|| take(&f.forge).unwrap().unwrap());
            claimed_rx.recv_timeout(Duration::from_secs(30)).expect("the worker claimed the rerun");
            let read = sc.spawn(|| ci(&f.forge));
            // The read can't finish while the claim's flight isn't there; with it there, it says queued.
            std::thread::sleep(Duration::from_millis(300));
            go_tx.send(()).unwrap();
            let (id, _) = worker.join().unwrap();
            assert_eq!(read.join().unwrap(), "queued", "a rerun just claimed is queued, not the run before's verdict");
            flight_done(id);
        });
        *AFTER_CLAIM.lock().unwrap() = None;
    }

    #[test]
    fn a_rerun_is_claimable_once_the_runs_verdict_is_written() {
        // mf-61h: a worker clears its spool row only after run_commit has returned, and run_commit
        // keeps working after it writes the verdict. That window held a rerun of the same commit
        // behind the first run's row under load, until `mf ci wait` timed out. The row must go as
        // the verdict is written, while a run still going keeps its row claimed (the spool's test).
        let f = crate::testfx::fx();
        std::fs::write(&f.forge.root.config, "[ci]\nsandbox = \"none\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/bin:/bin\"\nHOME = \"/tmp\"\n").unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: exit 1\n";
        let sha = f.commit_file("agent/mf-61h-rerun", Some("main"), ".mf/workflows/ci.yml", workflow);
        let job = |sha: &str| crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-61h-rerun".into(), sha: sha.into(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        crate::hooks::spool_job(&f.forge.root.dir, &job(&sha)).unwrap();
        let (id, taken) = take(&f.forge).unwrap().unwrap();
        // Hold the worker just after the verdict is written and its row released, where it used to
        // keep working with the row still claimed.
        let (verdict_tx, verdict_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        struct Release(std::sync::mpsc::Sender<()>);
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        std::thread::scope(|sc| {
            let forge = &f.forge;
            let run = sc.spawn(move || {
                run_commit_after_verdict(forge, &taken, Some(id), None, move || {
                    let _ = verdict_tx.send(());
                    let _ = go_rx.recv();
                })
                .unwrap()
            });
            verdict_rx.recv_timeout(Duration::from_secs(120)).expect("the run reached its verdict");
            let release = Release(go_tx);
            let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
            assert_eq!(note.status, "fail", "the first run's verdict is written: {note:?}");
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            crate::store::spool_add(&c, &job(&sha)).unwrap();
            let rerun = crate::store::spool_claim(&c, "next", i64::MAX).unwrap();
            let flight_running = drain(None).1.iter().any(|(r, s)| r == "r" && s == &sha);
            if let Some((id, _)) = &rerun {
                crate::store::spool_done(&c, *id).unwrap();
            }
            drop(release);
            run.join().unwrap();
            flight_done(id);
            assert_eq!(rerun.as_ref().map(|(_, j)| j.sha.as_str()), Some(sha.as_str()), "a rerun is claimable as soon as the first run's verdict is written");
            assert!(flight_running, "a drain still waits for the run's work after its verdict");
        });
    }

    #[test]
    fn a_runs_and_its_jobs_time_split_into_waiting_and_running_and_add_up() {
        // mf-og6: the job's box start (not a fetch box's) divides its time; the run's starts with
        // its first job box. The two each add up to the duration kept for older readers.
        // A job permit, as the worker's threads have: run_commit's job threads take one.
        let f = crate::testfx::fx();
        std::fs::write(&f.forge.root.config, "[ci]\nsandbox = \"none\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/bin:/bin\"\nHOME = \"/tmp\"\n").unwrap();
        let d = tempfile::tempdir().unwrap();
        let (started, go) = (d.path().join("started"), d.path().join("go"));
        let workflow = format!("jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          touch \"{}\"\n          while [ ! -e \"{}\" ]; do sleep 0.05; done\n", started.display(), go.display());
        let sha = f.commit_file("main", None, ".mf/workflows/ci.yml", &workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        std::thread::scope(|sc| {
            let run = sc.spawn(|| run_commit(&f.forge, &job, None).unwrap());
            // Wait for the job's own script to be running (an event, not a guess at a delay),
            // then let it end.
            let t0 = Instant::now();
            while !started.exists() && t0.elapsed() < Duration::from_secs(30) {
                std::thread::sleep(Duration::from_millis(20));
            }
            let saw = started.exists();
            std::fs::write(&go, "").unwrap();
            run.join().unwrap();
            assert!(saw, "the job never began its script");
        });
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(note.status, "pass", "{note:?}");
        let j = &note.jobs[0];
        assert!(j.box_started.is_some(), "the job box's start is kept: {j:?}");
        let (total, waited, ran) = (j.duration_s.unwrap(), j.waited_s.unwrap(), j.ran_s.unwrap());
        assert_eq!(waited + ran, total, "the job's split adds up to its duration: {j:?}");
        let (nt, nw, nr) = (note.duration_s.unwrap(), note.waited_s.unwrap(), note.ran_s.unwrap());
        assert_eq!(nw + nr, nt, "the run's split adds up to its duration: {note:?}");
        assert!(nw <= nt);
    }

    #[test]
    fn a_finished_runs_cleanup_leaves_a_newer_take_of_the_same_commit_in_flight() {
        // mf-gc2: a merge spools main's head (the branch's own sha) while the branch run ends, so
        // the worker that finishes must not remove the flight the next take just pushed.
        let put = |spool: i64| IN_FLIGHT.lock().unwrap().push(InFlight { repo: "r".into(), sha: "gc2-same-commit".into(), stage: Stage::Planning, spool: Some(spool), job: None });
        put(1);
        put(2);
        flight_done(1);
        assert!(in_flight_waits("r", "gc2-same-commit", 7), "the newer take is still a run coming");
        flight_done(2);
        assert!(!in_flight_waits("r", "gc2-same-commit", 7), "both flights are done");
    }

    #[test]
    fn one_of_mfs_own_setup_steps_is_tried_once_more_and_a_second_failure_is_still_mfs() {
        // mf-cgr: a failure in mf's own setup before the box starts (writing the box's files, its
        // log, taking a fetched archive's copy) is mf's, not the job's. It is tried once more,
        // saying so, and a second failure is still mf's (the note's summary then starts "mf:").
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("job.log");
        let n = std::sync::atomic::AtomicUsize::new(0);
        let v = setup_retrying(&log, || {
            if n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return Err(anyhow::anyhow!("writing the box's run.sh: no space left on device"));
            }
            Ok(7)
        })
        .unwrap();
        assert_eq!(v, 7, "the second try's answer");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("microforge: retried: mf's own setup failed: writing the box's run.sh: no space left on device"), "{text}");
        let err = setup_retrying(&log, || Err::<(), _>(anyhow::anyhow!("copying the fetched archive into the box: input/output error"))).unwrap_err();
        assert!(ci_spawn::is_setup_failure(&err), "a second failure is still mf's: {err:#}");
        assert!(format!("{err:#}").starts_with("copying the fetched archive into the box"), "{err:#}");
    }

    #[test]
    fn a_job_passing_only_after_a_retry_is_pass_with_warnings_and_counts_over_time() {
        // mf-wqy.1: a nextest flaky test keeps the job/run pass so gates and queues go on, says
        // "pass with warnings" on the job and run, and is counted per test across runs.
        let f = crate::testfx::fx();
        ci_config(&f, None);
        let workflow = |tag: &str| {
            format!(
                "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          # {tag}\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite><testcase name=\"tests::flaky\" classname=\"pkg\"><flakyFailure message=\"panicked\">thread &apos;tests::flaky&apos; panicked at src/lib.rs:8:9: first attempt fails</flakyFailure></testcase></testsuite>' > \"$MF_OUT/junit.xml\"\n"
            )
        };
        let note = run_ci_job(&f, "agent/mf-wqy-flaky-a", "", &workflow("one"));
        assert_eq!(note.status, "pass", "warnings do not fail the run: {note:?}");
        let j = &note.jobs[0];
        assert_eq!(j.status, "pass");
        assert_eq!(j.warnings.len(), 1, "{j:?}");
        let w = &j.warnings[0];
        assert_eq!((w.kind.as_str(), w.test.as_str(), w.file.as_deref(), w.line, w.retries, w.count), ("flaky", "tests::flaky", Some("src/lib.rs"), Some(8), 1, Some(1)));
        assert!(j.summary.as_deref().unwrap_or("").contains("pass with warnings"), "{j:?}");
        assert!(note.summary.as_deref().unwrap_or("").contains("passed with warnings"), "{note:?}");
        // A second run on another commit with the same test counts it again for the repo.
        let note2 = run_ci_job(&f, "agent/mf-wqy-flaky-b", "", &workflow("two"));
        let w2 = &note2.jobs[0].warnings[0];
        assert_eq!(w2.count, Some(2), "{note2:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let n: i64 = c.query_row("SELECT count FROM flaky_tests WHERE repo = 'r' AND test = 'tests::flaky'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
    }

    #[test]
    fn a_test_failing_on_main_is_quarantined_and_warns_in_batches_while_new_failures_fail() {
        // mf-wqy.2: a JUnit failure on main is quarantined automatically; the main run and a
        // batch failing that same test are pass with warnings, a new failing test still fails a
        // batch, and a pass on main lifts the quarantine.
        let f = crate::testfx::fx();
        ci_config(&f, None);
        let failing = |tag: &str, test: &str, file: &str| {
            format!(
                "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          # {tag}\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite><testcase name=\"{test}\" file=\"{file}\" line=\"8\"><failure>boom</failure></testcase></testsuite>' > \"$MF_OUT/junit.xml\"\n          exit 1\n"
            )
        };
        let sha = f.commit_file("main", None, ".mf/workflows/ci.yml", &failing("main", "tests::slow", "src/lib.rs"));
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(note.status, "pass", "a test failing on main warns instead of making main red: {note:?}");
        let j = &note.jobs[0];
        assert_eq!(j.status, "pass");
        assert_eq!((j.warnings.len(), j.warnings[0].kind.as_str(), j.warnings[0].test.as_str()), (1, "quarantined", "tests::slow"), "{j:?}");
        assert!(j.summary.as_deref().unwrap_or("").contains("pass with warnings"), "{j:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let q = crate::store::quarantine_get(&c, "r", None, "tests::slow").unwrap().unwrap();
        assert_eq!((q.source.as_str(), q.file.as_deref(), q.line), ("main", Some("src/lib.rs"), Some(8)));
        assert!(q.since > 0);
        // A branch failing only the quarantined test passes with warnings.
        let b1 = run_ci_job(&f, "agent/mf-wqy-q1", "", &failing("q1", "tests::slow", "src/lib.rs"));
        assert_eq!(b1.status, "pass", "quarantined test doesn't fail a batch: {b1:?}");
        assert_eq!(b1.jobs[0].warnings[0].kind, "quarantined");
        // A branch failing a new test still fails, and does not quarantine it.
        let b2 = run_ci_job(&f, "agent/mf-wqy-q2", "", &failing("q2", "tests::new", "src/new.rs"));
        assert_eq!(b2.status, "fail", "a new failing test still fails: {b2:?}");
        assert_eq!(b2.jobs[0].status, "fail");
        assert!(crate::store::quarantine_get(&c, "r", None, "tests::new").unwrap().is_none());
        // Passing on main lifts the quarantine.
        let fixed = f.commit_file(
            "main",
            Some("main"),
            ".mf/workflows/ci.yml",
            "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite><testcase name=\"tests::slow\" file=\"src/lib.rs\" line=\"8\"/></testsuite>' > \"$MF_OUT/junit.xml\"\n",
        );
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: fixed.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let fixed_note = f.forge.ci_note(&f.bare, &fixed).unwrap().unwrap();
        assert_eq!(fixed_note.status, "pass", "{fixed_note:?}");
        assert!(crate::store::quarantine_get(&c, "r", None, "tests::slow").unwrap().is_none(), "a pass on main lifts quarantine");
    }

    #[test]
    fn auto_quarantine_off_leaves_main_failed_ignoring_old_automatic_marks_and_keeps_reports() {
        // mf-txke: with .mf/config.toml on main setting auto_quarantine = false, a test failing on
        // main is not set aside, automatic marks already made don't excuse failures on branches or
        // queue batches, and annotations, timings, flaky warnings and prior failures are still kept.
        let f = crate::testfx::fx();
        ci_config(&f, None);
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "auto_quarantine = false\n");
        let main_cases = r#"<testcase name="tests::slow" classname="pkg" file="src/lib.rs" line="8"><failure>boom</failure></testcase><testcase name="tests::flaky" classname="pkg"><flakyFailure message="panicked">first try</flakyFailure></testcase>"#;
        let main_workflow = format!(
            "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          # main-fail\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"100\">{main_cases}</testsuite>' > \"$MF_OUT/junit.xml\"\n          exit 1\n"
        );
        let main_sha = f.commit_file("main", Some("main"), ".mf/workflows/ci.yml", &main_workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: main_sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let note = f.forge.ci_note(&f.bare, &main_sha).unwrap().unwrap();
        assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("fail", "fail"), "main stays failed with auto quarantine off: {note:?}");
        assert!(note.jobs[0].warnings.iter().any(|w| w.kind == "flaky"), "flaky warnings are kept: {:?}", note.jobs[0].warnings);
        assert!(!note.jobs[0].warnings.iter().any(|w| w.kind == "quarantined"), "no automatic quarantine warning: {:?}", note.jobs[0].warnings);
        assert!(note.jobs[0].duration_s.is_some(), "job timing is still kept: {:?}", note.jobs[0]);
        let ann: serde_json::Value = serde_json::from_str(&crate::git::note_show(&f.bare, ANNOTATION_NOTES, &main_sha).unwrap().unwrap()).unwrap();
        assert!(ann.to_string().contains("test pkg::tests::slow failed"), "failure annotations are kept: {ann}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(crate::store::flaky_tests_list(&c, "r").unwrap().len(), 1, "flaky tests are still counted");
        assert!(crate::store::quarantine_list(&c, "r").unwrap().is_empty(), "no automatic mark was added");
        // Older automatic marks are ignored on a branch and in a queue batch.
        crate::store::quarantine_add(&c, "r", Some("pkg"), "tests::slow", Some("src/lib.rs"), Some(8), "main", None, None, Some(1), Some("ci/test"), 10).unwrap();
        let fail_cases = r#"<testcase name="tests::slow" classname="pkg" file="src/lib.rs" line="8"><failure>boom</failure></testcase>"#;
        let fail = |tag: &str| format!(
            "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          # {tag}\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"100\">{fail_cases}</testsuite>' > \"$MF_OUT/junit.xml\"\n          exit 1\n"
        );
        let run = |branch: &str, by: &str, tag: &str| {
            let sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", &fail(tag));
            let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.clone(), pushed_by: by.into(), on_behalf_of: None, scheduled: vec![], candidate: None };
            run_commit(&f.forge, &job, None).unwrap();
            let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
            assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("fail", "fail"), "an old automatic mark doesn't excuse {tag}: {note:?}");
            assert!(note.jobs[0].warnings.is_empty(), "no quarantined warning with auto quarantine off: {:?}", note.jobs[0].warnings);
            let ann: serde_json::Value = serde_json::from_str(&crate::git::note_show(&f.bare, ANNOTATION_NOTES, &sha).unwrap().unwrap()).unwrap();
            assert!(ann.to_string().contains("test pkg::tests::slow failed"), "annotations are kept: {ann}");
        };
        run("agent/mf-txke-branch", "alex", "branch");
        run("agent/mf-txke-batch", "mf-queue", "batch");
        let q = crate::store::quarantine_get(&c, "r", Some("pkg"), "tests::slow").unwrap().unwrap();
        assert_eq!((q.source.as_str(), q.count, q.last_run), ("main", 1, Some(1)), "the ignored old mark was not updated: {q:?}");
        // The branch failure was still recorded for MF_PRIOR_FAILURES.
        let stored: String = c.query_row("SELECT tests FROM job_failures WHERE repo = 'r' AND key = 'refs/heads/agent/mf-txke-branch' AND job = 'ci/test'", [], |r| r.get(0)).unwrap();
        assert!(stored.contains("tests::slow"), "prior failures are kept with auto quarantine off: {stored}");
    }

    #[test]
    fn auto_quarantine_off_still_counts_owner_marks_on_main_branches_and_batches() {
        // mf-txke: automatic quarantine off doesn't turn off an owner's manual `mf ci quarantine`
        // mark: failing that test still warns and passes on main, a branch and a queue batch.
        let f = crate::testfx::fx();
        ci_config(&f, None);
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "auto_quarantine = false\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::quarantine_add(&c, "r", Some("pkg"), "tests::manual", Some("src/lib.rs"), Some(8), "owner", Some("known flaky"), Some("alex"), None, None, 10).unwrap();
        let cases = r#"<testcase name="tests::manual" classname="pkg" file="src/lib.rs" line="8"><failure>boom</failure></testcase>"#;
        let workflow = |tag: &str| format!(
            "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          # {tag}\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"100\">{cases}</testsuite>' > \"$MF_OUT/junit.xml\"\n          exit 1\n"
        );
        let check = |sha: &str, n: u64, what: &str| {
            let note = f.forge.ci_note(&f.bare, sha).unwrap().unwrap();
            assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("pass", "pass"), "{what}: {note:?}");
            let w = &note.jobs[0].warnings;
            assert_eq!((w.len(), w[0].kind.as_str(), w[0].test.as_str(), w[0].count), (1, "quarantined", "tests::manual", Some(n)), "{what}: {note:?}");
        };
        let main_sha = f.commit_file("main", Some("main"), ".mf/workflows/ci.yml", &workflow("main"));
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: main_sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        check(&main_sha, 1, "main");
        for (branch, by, n, what) in [("agent/mf-txke-owner-branch", "alex", 2, "branch"), ("agent/mf-txke-owner-batch", "mf-queue", 3, "queue batch")] {
            let sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", &workflow(what));
            let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.clone(), pushed_by: by.into(), on_behalf_of: None, scheduled: vec![], candidate: None };
            run_commit(&f.forge, &job, None).unwrap();
            check(&sha, n, what);
        }
        let q = crate::store::quarantine_get(&c, "r", Some("pkg"), "tests::manual").unwrap().unwrap();
        assert_eq!((q.source.as_str(), q.count), ("owner", 3), "the owner's mark counts and its failures are counted: {q:?}");
    }

    #[test]
    fn auto_quarantine_true_explicitly_still_quarantines_main_and_branches() {
        // mf-txke: setting auto_quarantine = true on main behaves as the default does.
        let f = crate::testfx::fx();
        ci_config(&f, None);
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "auto_quarantine = true\n");
        let cases = |test: &str| format!(r#"<testcase name="{test}" classname="pkg" file="src/lib.rs" line="8"><failure>boom</failure></testcase>"#);
        let workflow = |tag: &str, test: &str| format!(
            "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          # {tag}\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"100\">{}</testsuite>' > \"$MF_OUT/junit.xml\"\n          exit 1\n",
            cases(test)
        );
        let main_sha = f.commit_file("main", Some("main"), ".mf/workflows/ci.yml", &workflow("main", "tests::slow"));
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: main_sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let note = f.forge.ci_note(&f.bare, &main_sha).unwrap().unwrap();
        assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("pass", "pass"), "{note:?}");
        assert_eq!(note.jobs[0].warnings[0].kind, "quarantined");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let q = crate::store::quarantine_get(&c, "r", Some("pkg"), "tests::slow").unwrap().unwrap();
        assert_eq!(q.source, "main", "a main failure is quarantined automatically when true: {q:?}");
        let branch = f.commit_file("agent/mf-txke-true-branch", Some("main"), ".mf/workflows/ci.yml", &workflow("branch", "tests::slow"));
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-txke-true-branch".into(), sha: branch.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let b = f.forge.ci_note(&f.bare, &branch).unwrap().unwrap();
        assert_eq!((b.status.as_str(), b.jobs[0].status.as_str(), b.jobs[0].warnings[0].kind.as_str()), ("pass", "pass", "quarantined"), "{b:?}");
        let new_branch = f.commit_file("agent/mf-txke-true-new", Some("main"), ".mf/workflows/ci.yml", &workflow("new", "tests::new"));
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-txke-true-new".into(), sha: new_branch.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let b = f.forge.ci_note(&f.bare, &new_branch).unwrap().unwrap();
        assert_eq!((b.status.as_str(), b.jobs[0].status.as_str()), ("fail", "fail"), "a new failure still fails a branch: {b:?}");
        assert!(b.jobs[0].warnings.is_empty(), "{:?}", b.jobs[0].warnings);
    }

    #[test]
    fn a_clean_candidate_pass_lifts_quarantine_when_main_takes_over_its_run() {
        // mf-v7q1: a test failed on main and was quarantined; a queue candidate passed it cleanly,
        // then main fast-forwards to the candidate and takes over its passing job without running
        // it. The candidate's clean pass lifts the mark (automatic or owner's); the record is used once.
        let f = crate::testfx::fx();
        ci_config(&f, None);
        let failing = |tag: &str, test: &str| format!(
            "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          # {tag}\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"100\"><testcase name=\"{test}\" classname=\"pkg\" file=\"src/lib.rs\" line=\"8\"><failure>boom</failure></testcase></testsuite>' > \"$MF_OUT/junit.xml\"\n          exit 1\n"
        );
        let passing = |tag: &str, tests: &[&str]| {
            let cases: String = tests.iter().map(|t| format!(r#"<testcase name="{t}" classname="pkg" file="src/lib.rs" line="8"/>"#)).collect();
            format!(
                "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          # {tag}\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"100\">{cases}</testsuite>' > \"$MF_OUT/junit.xml\"\n"
            )
        };
        let main_sha = f.commit_file("main", Some("main"), ".mf/workflows/ci.yml", &failing("main", "tests::slow"));
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: main_sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let note = f.forge.ci_note(&f.bare, &main_sha).unwrap().unwrap();
        assert_eq!(note.jobs[0].warnings[0].kind, "quarantined", "{note:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("UPDATE quarantined_tests SET since_ms = 1 WHERE repo = 'r'", []).unwrap();
        crate::store::quarantine_add(&c, "r", Some("pkg"), "tests::manual", Some("src/lib.rs"), Some(8), "owner", Some("known"), Some("alex"), None, None, 10).unwrap();
        c.execute("UPDATE quarantined_tests SET since_ms = 1 WHERE repo = 'r' AND test = 'tests::manual'", []).unwrap();
        let branch = "agent/mf-v7q1-cand";
        let cand_sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", &passing("cand", &["tests::slow", "tests::manual"]));
        let cand = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: cand_sha.clone(), pushed_by: "mf-queue".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &cand, None).unwrap();
        let cand_note = f.forge.ci_note(&f.bare, &cand_sha).unwrap().unwrap();
        assert_eq!(cand_note.status, "pass", "{cand_note:?}");
        assert!(crate::store::quarantine_get(&c, "r", Some("pkg"), "tests::slow").unwrap().is_some(), "a candidate pass alone lifts nothing yet");
        assert!(crate::store::quarantine_get(&c, "r", Some("pkg"), "tests::manual").unwrap().is_some());
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM clean_passes", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 2, "both clean passes are recorded for the candidate's run");
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--ff-only", branch]);
        assert_eq!(f.publish("main"), cand_sha);
        let main = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: cand_sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &main, None).unwrap();
        assert!(crate::store::quarantine_get(&c, "r", Some("pkg"), "tests::slow").unwrap().is_none(), "main taking over the candidate's pass lifts its mark");
        assert!(crate::store::quarantine_get(&c, "r", Some("pkg"), "tests::manual").unwrap().is_none(), "an owner's mark lifts the same way");
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM clean_passes", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 0, "records are removed when used");
        let after = f.forge.ci_note(&f.bare, &cand_sha).unwrap().unwrap();
        assert_eq!(after.git_ref, format!("refs/heads/{branch}"), "main ran nothing and kept the candidate's note: {after:?}");
    }

    #[test]
    fn a_candidate_failing_the_same_test_again_keeps_its_mark_when_main_takes_over() {
        // mf-v7q1: the candidate failed the quarantined test again (it warns and counts on the
        // candidate), so its report records no clean pass: main taking over its passing note keeps
        // the mark and its new count.
        let f = crate::testfx::fx();
        ci_config(&f, None);
        let failing = |tag: &str| format!(
            "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          # {tag}\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"100\"><testcase name=\"tests::slow\" classname=\"pkg\" file=\"src/lib.rs\" line=\"8\"><failure>boom</failure></testcase></testsuite>' > \"$MF_OUT/junit.xml\"\n          exit 1\n"
        );
        let main_sha = f.commit_file("main", Some("main"), ".mf/workflows/ci.yml", &failing("main"));
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: main_sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("UPDATE quarantined_tests SET since_ms = 1 WHERE repo = 'r'", []).unwrap();
        let branch = "agent/mf-v7q1-fail-again";
        let cand_sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", &failing("cand"));
        let cand = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: cand_sha.clone(), pushed_by: "mf-queue".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &cand, None).unwrap();
        let cand_note = f.forge.ci_note(&f.bare, &cand_sha).unwrap().unwrap();
        assert_eq!((cand_note.status.as_str(), cand_note.jobs[0].warnings[0].kind.as_str(), cand_note.jobs[0].warnings[0].count), ("pass", "quarantined", Some(2)), "{cand_note:?}");
        let q = crate::store::quarantine_get(&c, "r", Some("pkg"), "tests::slow").unwrap().unwrap();
        assert_eq!(q.count, 2, "the candidate's failure is counted and the mark kept: {q:?}");
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM clean_passes", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 0, "a failing test is no clean pass record");
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--ff-only", branch]);
        assert_eq!(f.publish("main"), cand_sha);
        let main = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: cand_sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &main, None).unwrap();
        let q = crate::store::quarantine_get(&c, "r", Some("pkg"), "tests::slow").unwrap().unwrap();
        assert_eq!((q.count, q.source.as_str()), (2, "main"), "main's takeover keeps the mark: {q:?}");
    }

    #[test]
    fn an_old_pass_does_not_lift_a_quarantine_mark_set_after_its_run_started() {
        // mf-v7q1: the clean pass must have come from a run that started after the mark was set.
        // A pass recorded before the mark was lifted and set again lifts nothing.
        let f = crate::testfx::fx();
        ci_config(&f, None);
        let failing = |tag: &str| format!(
            "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          # {tag}\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"100\"><testcase name=\"tests::slow\" classname=\"pkg\" file=\"src/lib.rs\" line=\"8\"><failure>boom</failure></testcase></testsuite>' > \"$MF_OUT/junit.xml\"\n          exit 1\n"
        );
        let passing = |tag: &str| format!(
            "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          # {tag}\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"100\"><testcase name=\"tests::slow\" classname=\"pkg\" file=\"src/lib.rs\" line=\"8\"/></testsuite>' > \"$MF_OUT/junit.xml\"\n"
        );
        let main_sha = f.commit_file("main", Some("main"), ".mf/workflows/ci.yml", &failing("main"));
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: main_sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("UPDATE quarantined_tests SET since_ms = 1 WHERE repo = 'r'", []).unwrap();
        let branch = "agent/mf-v7q1-old-pass";
        let cand_sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", &passing("cand"));
        let cand = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: cand_sha.clone(), pushed_by: "mf-queue".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &cand, None).unwrap();
        let started_ms: i64 = c.query_row("SELECT started_ms FROM clean_passes", [], |r| r.get(0)).unwrap();
        assert!(crate::store::quarantine_remove(&c, "r", Some("pkg"), "tests::slow").unwrap());
        crate::store::quarantine_add(&c, "r", Some("pkg"), "tests::slow", Some("src/lib.rs"), Some(8), "main", None, None, Some(1), Some("ci/test"), 10).unwrap();
        c.execute("UPDATE quarantined_tests SET since_ms = ?1 WHERE repo = 'r' AND test = 'tests::slow'", [started_ms + 1000]).unwrap();
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--ff-only", branch]);
        assert_eq!(f.publish("main"), cand_sha);
        let main = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: cand_sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &main, None).unwrap();
        assert!(crate::store::quarantine_get(&c, "r", Some("pkg"), "tests::slow").unwrap().is_some(), "an old pass never lifts a newer mark");
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM clean_passes", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 0, "the taken-over pass record is removed even when it lifts nothing");
    }

    #[test]
    fn main_taking_over_a_different_run_of_the_same_tree_lifts_nothing() {
        // mf-v7q1: the record is tied to the run and job main takes over, not the tree alone.
        let f = crate::testfx::fx();
        ci_config(&f, None);
        let failing = |tag: &str| format!(
            "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          # {tag}\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"100\"><testcase name=\"tests::slow\" classname=\"pkg\" file=\"src/lib.rs\" line=\"8\"><failure>boom</failure></testcase></testsuite>' > \"$MF_OUT/junit.xml\"\n          exit 1\n"
        );
        let passing = |tag: &str| format!(
            "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          # {tag}\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"100\"><testcase name=\"tests::slow\" classname=\"pkg\" file=\"src/lib.rs\" line=\"8\"/></testsuite>' > \"$MF_OUT/junit.xml\"\n"
        );
        let main_sha = f.commit_file("main", Some("main"), ".mf/workflows/ci.yml", &failing("main"));
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: main_sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("UPDATE quarantined_tests SET since_ms = 1 WHERE repo = 'r'", []).unwrap();
        let branch = "agent/mf-v7q1-other-run";
        let cand_sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", &passing("cand"));
        let cand = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: cand_sha.clone(), pushed_by: "mf-queue".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &cand, None).unwrap();
        // The same tree passed in another run, one main doesn't take over.
        c.execute("UPDATE clean_passes SET run = run + 100", []).unwrap();
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--ff-only", branch]);
        assert_eq!(f.publish("main"), cand_sha);
        let main = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: cand_sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &main, None).unwrap();
        assert!(crate::store::quarantine_get(&c, "r", Some("pkg"), "tests::slow").unwrap().is_some(), "another run of the same tree main doesn't use lifts nothing");
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM clean_passes", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 1, "the other run's unused record is left for retention");
    }

    #[test]
    fn a_test_passing_only_on_retry_is_not_a_clean_pass_and_lifts_nothing() {
        // mf-v7q1: clean means passed without a retry; a flaky pass on a candidate leaves the mark.
        let f = crate::testfx::fx();
        ci_config(&f, None);
        let failing = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          # main\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"100\"><testcase name=\"tests::slow\" classname=\"pkg\" file=\"src/lib.rs\" line=\"8\"><failure>boom</failure></testcase></testsuite>' > \"$MF_OUT/junit.xml\"\n          exit 1\n";
        let main_sha = f.commit_file("main", Some("main"), ".mf/workflows/ci.yml", failing);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: main_sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("UPDATE quarantined_tests SET since_ms = 1 WHERE repo = 'r'", []).unwrap();
        let flaky = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          # cand\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"100\"><testcase name=\"tests::slow\" classname=\"pkg\"><flakyFailure message=\"panicked\">first try</flakyFailure></testcase></testsuite>' > \"$MF_OUT/junit.xml\"\n";
        let branch = "agent/mf-v7q1-retry";
        let cand_sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", flaky);
        let cand = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: cand_sha.clone(), pushed_by: "mf-queue".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &cand, None).unwrap();
        let cand_note = f.forge.ci_note(&f.bare, &cand_sha).unwrap().unwrap();
        assert_eq!((cand_note.status.as_str(), cand_note.jobs[0].warnings[0].kind.as_str()), ("pass", "flaky"), "{cand_note:?}");
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM clean_passes", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 0, "passed only on retry is not a clean pass");
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--ff-only", branch]);
        assert_eq!(f.publish("main"), cand_sha);
        let main = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: cand_sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &main, None).unwrap();
        assert!(crate::store::quarantine_get(&c, "r", Some("pkg"), "tests::slow").unwrap().is_some(), "a retry pass lifts nothing");
    }

    #[test]
    fn six_failing_tests_on_main_are_a_broken_main_and_quarantine_nothing() {
        // mf-wqy.2 review: mass failures on main are not quarantined one by one; main stays red.
        let f = crate::testfx::fx();
        ci_config(&f, None);
        let cases: String = (0..6)
            .map(|i| format!(r#"<testcase name="tests::f{i}" classname="pkg" file="src/lib.rs" line="{}"><failure>boom</failure></testcase>"#, i + 1))
            .collect();
        let workflow = format!(
            "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"100\">{cases}</testsuite>' > \"$MF_OUT/junit.xml\"\n          exit 1\n"
        );
        let sha = f.commit_file("main", None, ".mf/workflows/ci.yml", &workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(note.status, "fail", "six failures are a broken main: {note:?}");
        assert_eq!(note.jobs[0].status, "fail");
        // Its cause, decided at its end (mf-pg06.7): its own failure, from its exit.
        assert_eq!(note.jobs[0].cause.as_deref(), Some(crate::ci_causes::FAILED));
        assert_eq!(note.cause.as_ref().map(|c| (c.cause.as_str(), c.kind.as_deref())), Some((crate::ci_causes::FAIL, Some(crate::ci_causes::FAILED))), "{note:?}");
        assert!(note.jobs[0].warnings.is_empty(), "nothing was quarantined: {:?}", note.jobs[0].warnings);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::quarantine_list(&c, "r").unwrap().is_empty(), "no quarantine on a broken main");
    }

    #[test]
    fn the_parts_of_a_split_suite_share_the_quarantine_ceiling() {
        // mf-0ofa review: six failures split 3+3 must not pass where one job would have failed.
        let f = crate::testfx::fx();
        ci_config(&f, None);
        let part = |id: &str, k: usize, failing: usize| {
            let cases: String = (0..failing).map(|i| format!(r#"<testcase name="tests::p{k}f{i}" classname="pkg"><failure>boom</failure></testcase>"#)).collect();
            format!("  {id}:\n    runs-on: default\n    env:\n      MF_TEST_PART: \"{k}/2\"\n    steps:\n      - run: |\n          # {failing}\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"200\">{cases}</testsuite>' > \"$MF_OUT/junit.xml\"\n          exit 1\n")
        };
        let run = |failing: usize, parent: Option<&str>| {
            let workflow = format!("jobs:\n{}{}", part("test", 1, failing), part("test2", 2, failing));
            let sha = f.commit_file("main", parent, ".mf/workflows/ci.yml", &workflow);
            let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
            run_commit(&f.forge, &job, None).unwrap();
            f.forge.ci_note(&f.bare, &sha).unwrap().unwrap()
        };
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let over = run(3, None);
        assert_eq!(over.jobs.iter().map(|j| j.status.as_str()).collect::<Vec<_>>(), ["fail", "fail"], "{over:?}");
        assert!(crate::store::quarantine_list(&c, "r").unwrap().is_empty(), "3 in each of 2 parts is a broken main");
        let within = run(2, Some("main"));
        assert_eq!(within.status, "pass", "{within:?}");
        assert_eq!(crate::store::quarantine_list(&c, "r").unwrap().len(), 4);
    }

    #[test]
    fn mfs_own_split_test_jobs_tell_mf_their_part() {
        let text = include_str!("../.mf/workflows/ci.yml");
        let jobs = crate::workflow::plan(&[("ci".into(), text.into())], "main").unwrap();
        assert_eq!(jobs.iter().map(|j| (j.id.as_str(), suite_parts(&j.env))).collect::<Vec<_>>(), [("ci/test", 2), ("ci/test2", 2)]);
    }

    #[test]
    fn a_truncated_junit_report_does_not_convert_a_quarantined_failure_to_pass() {
        // mf-wqy.2 review: fail-fast can stop a suite after the first failure; one quarantined
        // failure in a tenth of the usual tests must stay failed, saying why in its summary.
        let f = crate::testfx::fx();
        ci_config(&f, None);
        let clean = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"100\"><testcase name=\"tests::slow\" classname=\"pkg\" file=\"src/lib.rs\" line=\"8\"/></testsuite>' > \"$MF_OUT/junit.xml\"\n";
        let sha = f.commit_file("main", None, ".mf/workflows/ci.yml", clean);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(note.status, "pass", "{note:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(crate::store::main_test_count(&c, "r", "ci/test").unwrap(), Some(100), "last passing main run kept");
        crate::store::quarantine_add(&c, "r", Some("pkg"), "tests::slow", Some("src/lib.rs"), Some(8), "main", None, None, Some(1), Some("ci/test"), 1).unwrap();
        let truncated = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"10\"><testcase name=\"tests::slow\" classname=\"pkg\" file=\"src/lib.rs\" line=\"8\"><failure>boom</failure></testcase></testsuite>' > \"$MF_OUT/junit.xml\"\n          exit 1\n";
        let b = run_ci_job(&f, "agent/mf-wqy-trunc", "", truncated);
        assert_eq!(b.status, "fail", "a tenth of the usual tests must not convert: {b:?}");
        assert_eq!(b.jobs[0].status, "fail");
        let summary = b.jobs[0].summary.as_deref().unwrap_or("");
        assert!(summary.contains("not converted to pass") && summary.contains("10") && summary.contains("100"), "{summary}");
    }

    #[test]
    fn same_test_name_in_another_junit_classname_is_not_quarantined() {
        // mf-wqy.2 review: quarantine is keyed by (classname, name), not name alone.
        let f = crate::testfx::fx();
        ci_config(&f, None);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::quarantine_add(&c, "r", Some("pkg_a"), "tests::slow", Some("src/a.rs"), Some(1), "owner", Some("known"), Some("alex"), None, None, 10).unwrap();
        let failing = |classname: &str| {
            format!(
                "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite tests=\"100\"><testcase name=\"tests::slow\" classname=\"{classname}\" file=\"src/lib.rs\" line=\"8\"><failure>boom</failure></testcase></testsuite>' > \"$MF_OUT/junit.xml\"\n          exit 1\n"
            )
        };
        let b = run_ci_job(&f, "agent/mf-wqy-class-other", "", &failing("pkg_b"));
        assert_eq!(b.status, "fail", "pkg_b's tests::slow is not pkg_a's quarantine: {b:?}");
        assert_eq!(b.jobs[0].status, "fail");
        let b2 = run_ci_job(&f, "agent/mf-wqy-class-same", "", &failing("pkg_a"));
        assert_eq!(b2.status, "pass", "the quarantined pkg_a test warns instead: {b2:?}");
        assert_eq!((b2.jobs[0].warnings[0].kind.as_str(), b2.jobs[0].warnings[0].classname.as_deref(), b2.jobs[0].warnings[0].test.as_str()), ("quarantined", Some("pkg_a"), "tests::slow"));
        let q = crate::store::quarantine_get(&c, "r", Some("pkg_a"), "tests::slow").unwrap().unwrap();
        assert_eq!(q.count, 1, "the matching failure was counted, the other binary's was not: {q:?}");
    }

    /// The fixture's mf.toml with CI that runs on this host, plus [lfs] when `lfs` is given.
/// A workflow with one job `name`, run `on`, that exits `exit`, allowed to fail or not.
    fn one_job(on: &str, name: &str, exit: i32, allowed: bool) -> String {
        let allowed = if allowed { "    continue-on-error: true\n" } else { "" };
        format!("on:\n  {on}\njobs:\n  {name}:\n    runs-on: default\n{allowed}    steps:\n      - run: exit {exit}\n")
    }

    const NIGHTLY: &str = "schedule:\n    - cron: '0 3 * * *'";
    const ON_MAIN: &str = "push:\n    branches: [main]";

    fn run_scheduled(f: &crate::testfx::Fx, sha: &str, stem: &str) -> CiNote {
        let job = crate::hooks::Job { pushed_by: "schedule".into(), scheduled: vec![stem.into()], ..push_job(MAIN, sha) };
        run_commit(&f.forge, &job, None).unwrap();
        f.forge.ci_note(&f.bare, sha).unwrap().unwrap()
    }

    #[test]
    fn a_job_allowed_to_fail_stays_allowed_through_another_workflows_scheduled_run() {
        // mf-oint: the run of one schedule keeps the others' results; which of those may fail
        // is every workflow's to say, not the fired one's.
        for (failed_on, allowed) in [(NIGHTLY, true), (ON_MAIN, true), (NIGHTLY, false), (ON_MAIN, false)] {
            let f = crate::testfx::fx();
            ci_config(&f, None);
            f.commit_file("main", Some("main"), ".mf/workflows/push.yml", &one_job(ON_MAIN, "ok", 0, false));
            f.commit_file("main", None, ".mf/workflows/a.yml", &one_job(failed_on, "flaky", 1, allowed));
            // Publishes: its files wait for the run's gating jobs, which the failed job isn't one of.
            let late = format!("on:\n  {NIGHTLY}\njobs:\n  late:\n    runs-on: default\n    steps:\n      - run: echo hi > out\n    publish:\n      package: p\n      version: ${{MF_SHA}}\n      files: [out]\n");
            let before = f.commit_file("main", None, ".mf/workflows/b.yml", &late);
            let sha = f.commit_file("main", None, "later", "x");
            git::update_ref(&f.bare, &crate::ci_publish::base_ref(&sha), &before, git::ZERO, "test").unwrap();
            run_commit(&f.forge, &push_job(MAIN, &sha), None).unwrap();
            if failed_on == NIGHTLY {
                run_scheduled(&f, &sha, "a");
            }
            let note = run_scheduled(&f, &sha, "b");
            assert_eq!(note.scheduled, ["b"], "{note:?}");
            assert_eq!(main_job(&f, &sha, "a/flaky").status, "fail", "{note:?}");
            assert_eq!(main_job(&f, &sha, "b/late").status, "pass", "{note:?}");
            assert_eq!(note.status, if allowed { "pass" } else { "fail" }, "{failed_on} {allowed}: {note:?}");
            if allowed {
                until("the publish", || f.forge.package_version("r", "p", &sha).is_ok_and(|v| !v.unfinished));
            }
        }
    }

    /// The box case with the commit on main and its note a scheduled run's of `ci`; `change` has
    /// the last word on the note.
    fn scheduled_box_case(f: crate::testfx::Fx, script: &str, report: ci_spawn::RestartEnd, workflow: &str, change: impl FnOnce(&mut CiNote)) -> CiNote {
        let (f, holder, _children, _record, sha, _feed) = ended_box_case_in(f, script, report, workflow, false);
        git::update_ref(&f.bare, MAIN, &sha, &git::resolve(&f.bare, MAIN).unwrap().unwrap(), "test").unwrap();
        change_note(&f, &sha, |n| {
            n.git_ref = MAIN.into();
            n.pushed_by = Some("schedule".into());
            change(n);
        });
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let note = wait_for_ended_note(&f, &sha);
        drop(holder);
        note
    }

    #[test]
    fn a_scheduled_run_taken_over_after_a_restart_is_planned_as_its_schedule() {
        // mf-oint: planned as a push, a schedule-only workflow had no job to run. An older
        // mf's note doesn't say which schedules fired; its unfinished jobs do.
        for recorded in [true, false] {
            for (exit, allowed, status) in [(0, false, "pass"), (7, true, "pass"), (7, false, "fail")] {
                let report = if exit == 0 { ci_spawn::RestartEnd::Succeeded } else { ci_spawn::RestartEnd::Failed(exit) };
                let workflow = one_job(NIGHTLY, "test", 0, allowed);
                let note = scheduled_box_case(crate::testfx::fx(), &format!("exit {exit}\n"), report, &workflow, |n| {
                    if recorded {
                        n.scheduled = vec!["ci".into()];
                    }
                });
                assert_eq!((note.status.as_str(), note.run), (status, 42), "{recorded} {exit} {allowed}: {note:?}");
                assert_eq!(note.jobs[0].status, if exit == 0 { "pass" } else { "fail" }, "{note:?}");
            }
        }
    }

    #[test]
    fn a_taken_over_scheduled_run_matches_its_jobs_to_the_plan_by_name() {
        // mf-oint: a repo with both kinds. The note also holds a kept push job, listed first, and
        // a job no plan has, which ends saying so.
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), ".mf/workflows/push.yml", &one_job(ON_MAIN, "ok", 0, false));
        let workflow = one_job(NIGHTLY, "test", 0, false);
        let mut kept = None;
        let note = scheduled_box_case(f, "exit 0\n", ci_spawn::RestartEnd::Succeeded, &workflow, |n| {
            let test = n.jobs[0].clone();
            let push = JobResult { job: "push/ok".into(), status: "pass".into(), run: Some(41), ..test.clone() };
            let gone = JobResult { job: "ci/gone".into(), status: "queued".into(), ..test.clone() };
            kept = Some(push.clone());
            n.jobs = vec![push, gone, test];
        });
        assert_eq!(note.jobs.iter().map(|j| (j.job.as_str(), j.status.as_str())).collect::<Vec<_>>(), [("ci/test", "pass"), ("push/ok", "pass"), ("ci/gone", "error")], "{note:?}");
        assert_eq!(note.status, "error", "{note:?}");
        assert_eq!(Some(&note.jobs[1]), kept.as_ref(), "the kept job is as it was");
        assert!(note.jobs[2].summary.as_deref().unwrap().contains("no longer plans this job"), "{note:?}");
    }

    #[test]
    fn a_job_is_judged_by_the_continue_on_error_of_the_definition_that_ran_it() {
        // mf-oint review: on main the scheduled run runs `pub` as main had it, gating; the merged
        // commit's push trigger and continue-on-error must not let it through, then or later.
        let f = crate::testfx::fx();
        ci_config(&f, None);
        let publishes = |job: &str, run: &str, package: &str, allowed: &str| format!("  {job}:\n    runs-on: default\n{allowed}    steps:\n      - run: {run}\n    publish:\n      package: {package}\n      version: ${{MF_SHA}}\n      files: [out]\n");
        let w = |on: &str, allowed: &str| format!("on:\n  {on}\njobs:\n{}{}", publishes("pub", "exit 1", "p", allowed), publishes("other", "echo hi > out", "q", ""));
        f.commit_file("main", Some("main"), ".mf/workflows/push.yml", &one_job(ON_MAIN, "ok", 0, false));
        f.commit_file("main", None, ".mf/workflows/x.yml", &one_job(NIGHTLY, "fine", 0, false));
        let before = f.commit_file("main", None, ".mf/workflows/w.yml", &w(NIGHTLY, ""));
        let sha = f.commit_file("main", None, ".mf/workflows/w.yml", &w(&format!("{NIGHTLY}\n  {ON_MAIN}"), "    continue-on-error: true\n"));
        git::update_ref(&f.bare, &crate::ci_publish::base_ref(&sha), &before, git::ZERO, "test").unwrap();
        for stem in ["w", "x"] {
            let note = run_scheduled(&f, &sha, stem);
            assert_eq!(main_job(&f, &sha, "w/pub").status, "fail", "{note:?}");
            assert_eq!(note.status, "fail", "{stem}: {note:?}");
            assert!(f.forge.package_version("r", "q", &sha).is_err(), "{stem}: q stays unpublished");
        }
    }

    #[test]
    fn a_workflow_that_cant_be_planned_does_not_empty_the_others_allowed_jobs() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), ".mf/workflows/push.yml", &one_job(ON_MAIN, "flaky", 1, true));
        let bad = format!("on:\n  {NIGHTLY}\njobs:\n  b:\n    runs-on: default\n    needs: [nothing]\n    steps:\n      - run: 'true'\n");
        let sha = f.commit_file("main", None, ".mf/workflows/bad.yml", &bad);
        assert_eq!(continue_on_error_jobs(&f.bare, &sha, MAIN), ["push/flaky"]);
    }

    #[test]
    fn the_fired_schedules_of_an_older_note_leave_out_the_kept_jobs() {
        let n: CiNote = serde_json::from_value(serde_json::json!({ "status": "running", "run": 2, "sha": "a", "ref": MAIN, "started": now(), "log": "", "pushed_by": "schedule", "jobs": [
            { "job": "new/a", "runs_on": "p", "status": "running" },
            { "job": "kept/b", "runs_on": "p", "status": "pass", "run": 1 },
        ] })).unwrap();
        assert_eq!(fired(&n), ["new"]);
    }

    #[test]
    fn a_taken_over_run_keeps_what_its_job_was_started_with() {
        // The job was started gating; what the commit's workflows say of it now doesn't count.
        let note = scheduled_box_case(crate::testfx::fx(), "exit 7\n", ci_spawn::RestartEnd::Failed(7), &one_job(NIGHTLY, "test", 0, true), |n| {
            n.jobs[0].continue_on_error = Some(false);
        });
        assert_eq!(note.status, "fail", "{note:?}");
    }

    #[test]
    fn a_taken_over_run_that_cant_be_planned_ends_its_open_jobs() {
        let note = scheduled_box_case(crate::testfx::fx(), "exit 0\n", ci_spawn::RestartEnd::Succeeded, "on: [\n", |n| n.scheduled = vec!["ci".into()]);
        assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("error", "error"), "{note:?}");
    }

    #[test]
    fn a_job_finished_without_the_runs_plan_still_says_why_it_published_nothing() {
        // mf-oint: a runner job finished after a restart, and one settled from a newer head's run.
        let f = crate::testfx::fx();
        let flow = "jobs:\n  b:\n    steps:\n      - run: 'true'\n    publish:\n      package: p\n      version: v\n      files: [a]\n";
        f.commit_file("main", Some("main"), ".mf/workflows/w.yml", flow);
        let sha = f.commit_file("main", None, "older", "x");
        let newer = f.commit_file("main", None, "newer", "x");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let add = |run: i64| {
            let job = crate::store::RemoteJob { profile: "p".into(), repo: "r".into(), sha: sha.clone(), git_ref: MAIN.into(), job: "w/b".into(), run, script: "true".into(), env: "{}".into(), timeout_s: 60, log: f.d.path().join("log").display().to_string(), id: 0, state: "queued".into(), claimed_by: None, claimed_at: None, beat: None, exit_code: None, timed_out: None, why: None, created: chrono::Utc::now().timestamp() };
            crate::store::remote_add(&c, &job).unwrap()
        };
        let note = |sha: &str, run: u64, job: &str, status: &str| {
            let n: CiNote = serde_json::from_value(serde_json::json!({ "status": status, "run": run, "sha": sha, "ref": MAIN, "started": now(), "log": "", "jobs": [{ "job": job, "runs_on": "p", "status": status }] })).unwrap();
            f.forge.write_ci_note(&f.bare, &n).unwrap();
            n
        };
        let why = "; publishes nothing: mf has no record of main before this merge";
        note(&sha, 7, "w/b", "running");
        c.execute("UPDATE remote_jobs SET state = 'done', exit_code = 0 WHERE id = ?1", [add(7)]).unwrap();
        crate::ci_workers::adopt(&f.forge, "r", &sha).unwrap();
        assert_eq!(main_job(&f, &sha, "w/b").summary, Some(format!("exit 0{why}")));
        let mut pending = note(&sha, 8, "w/b", "pending");
        crate::store::remote_end(&c, add(8), &format!("{SUPERSEDED}: {} runs it", &newer[..12])).unwrap();
        note(&newer, 9, "w/b", "pass");
        settle_pending(&f.forge, "r", &f.bare, &mut pending).unwrap();
        assert!(pending.jobs[0].summary.as_deref().unwrap().ends_with(why), "{pending:?}");
    }

    fn ci_config(f: &crate::testfx::Fx, lfs: Option<&crate::testfx::FakeS3>) {
        let mut cfg = "[ci]\nsandbox = \"none\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n".to_string();
        if let Some(s3) = lfs {
            let secret = f.d.path().join("lfs.secret");
            std::fs::write(&secret, "s").unwrap();
            cfg.push_str(&format!("[lfs]\ncache_gb = 1\nmax_object_mb = 8\n[lfs.s3]\nendpoint = \"{}\"\nbucket = \"b\"\nregion = \"r\"\nprefix = \"mf/\"\naccess_key_id = \"k\"\nsecret_file = \"{}\"\n", s3.url, secret.display()));
        }
        std::fs::write(&f.forge.root.config, cfg).unwrap();
    }

    fn upload_lfs(f: &crate::testfx::Fx, body: &[u8]) -> String {
        use sha2::Digest;
        let oid = hex::encode(sha2::Sha256::digest(body));
        let lfs = crate::lfs::Lfs::for_root(&f.forge.root).unwrap().unwrap();
        lfs.upload("r", &oid, body.len() as u64, &mut std::io::Cursor::new(body)).unwrap();
        oid
    }

    fn pointer(body: &[u8]) -> String {
        use sha2::Digest;
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n", hex::encode(sha2::Sha256::digest(body)), body.len())
    }

    /// Run one job on `branch` with `workflow`, the commit also holding `pointer` as big.bin.
    fn run_ci_job(f: &crate::testfx::Fx, branch: &str, pointer: &str, workflow: &str) -> crate::base::CiNote {
        let _sha = f.commit_file(branch, Some("main"), "big.bin", pointer);
        let sha = f.commit_file(branch, None, ".mf/workflows/ci.yml", workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        f.forge.ci_note(&f.bare, &sha).unwrap().unwrap()
    }

    #[test]
    fn a_runs_many_jobs_check_out_a_few_at_a_time() {
        // mf-my1p: each checkout reads the repo's whole pack into the box's memory (+557 MiB for one
        // clone of microforge, +1156 MiB for three at once, in a gVisor box), so however many jobs
        // start together, at most CHECKOUTS_MAX check out at once. Six jobs with no slot
        // bound (tests set none) all start together, and all pass.
        let f = crate::testfx::fx();
        std::fs::write(&f.forge.root.config, "[ci]\nsandbox = \"none\"\njobs = 8\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n").unwrap();
        let workflow: String = std::iter::once("jobs:\n".to_string()).chain((0..6).map(|i| format!("  j{i}:\n    steps:\n      - run: test -f .mf/workflows/ci.yml\n"))).collect();
        let sha = f.commit_file("agent/mf-my1p", Some("main"), ".mf/workflows/ci.yml", &workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-my1p".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        // Every place held here: no job may begin its clone until one is given back. (The test's
        // prepare window is CHECKOUTS_MAX too, so contention alone wouldn't show a missing place.)
        let held: Vec<_> = (0..ci_spawn::CHECKOUTS_MAX).map(|_| ci_spawn::checkout_place()).collect();
        let forge = f.forge.clone();
        let run = std::thread::spawn(move || run_commit(&forge, &job, None));
        std::thread::sleep(Duration::from_millis(800));
        assert_eq!(ci_spawn::checkouts_peak(&f.bare), 0, "a job checked out with no place free");
        drop(held);
        run.join().unwrap().unwrap();
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(note.status, "pass", "{note:?}");
        assert_eq!(note.jobs.len(), 6, "{note:?}");
        // Counted by execute around its clone, apart from the places.
        let peak = ci_spawn::checkouts_peak(&f.bare);
        assert!((1..=ci_spawn::CHECKOUTS_MAX).contains(&peak), "checkouts at once: {peak}, bound {}", ci_spawn::CHECKOUTS_MAX);
    }

    #[test]
    fn ci_with_lfs_true_gets_the_objects_and_without_it_gets_the_pointers() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        ci_config(&f, Some(&s3));
        let body = b"the real LFS object, offline\n";
        let _oid = upload_lfs(&f, body);
        // No cached copy: the job's object is rebuilt from the store (its S3 here) as CI would.
        std::fs::remove_dir_all(f.forge.root.dir.join("lfs/cache")).unwrap();
        let ptr = pointer(body);
        let with_lfs = "jobs:\n  test:\n    lfs: true\n    steps:\n      - run: test \"$(cat big.bin)\" = 'the real LFS object, offline'\n";
        let note = run_ci_job(&f, "agent/mf-1l2.3-real", &ptr, with_lfs);
        assert_eq!(note.status, "pass", "lfs: true reads the object's bytes: {note:?}");
        // Without lfs: true the job sees the pointer file the commit holds, as it always has.
        let without = "jobs:\n  test:\n    steps:\n      - run: grep -q '^oid sha256:' big.bin\n";
        let note = run_ci_job(&f, "agent/mf-1l2.3-pointer", &ptr, without);
        assert_eq!(note.status, "pass", "without it the pointer stays: {note:?}");
    }

    #[test]
    fn a_job_with_lfs_true_whose_object_is_missing_fails_before_it_runs_naming_the_file() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        ci_config(&f, Some(&s3));
        let ptr = pointer(b"never uploaded\n");
        let ran = f.d.path().join("ran");
        let workflow = format!("jobs:\n  test:\n    lfs: true\n    steps:\n      - run: touch '{}'\n", ran.display());
        let note = run_ci_job(&f, "agent/mf-1l2.3-missing", &ptr, &workflow);
        assert_eq!(note.status, "error", "{note:?}");
        let summary = note.jobs[0].summary.as_deref().unwrap_or_default();
        assert!(summary.contains("big.bin"), "the summary names the file: {summary}");
        assert!(!ran.exists(), "the job's step never ran");
    }

    #[test]
    fn a_job_with_lfs_true_on_a_server_without_lfs_says_lfs_is_not_enabled() {
        let f = crate::testfx::fx();
        ci_config(&f, None);
        let workflow = "jobs:\n  test:\n    lfs: true\n    steps:\n      - run: 'true'\n";
        let note = run_ci_job(&f, "agent/mf-1l2.3-no-store", "version https://git-lfs.github.com/spec/v1\n", workflow);
        assert_eq!(note.status, "error", "{note:?}");
        let summary = note.jobs[0].summary.as_deref().unwrap_or_default();
        assert!(summary.contains("LFS isn't enabled on this server"), "{summary}");
    }

    #[test]
    fn a_runners_job_with_lfs_true_fails_before_it_is_queued() {
        let f = crate::testfx::fx();
        moved_on_config(&f);
        let workflow = "on:\n  push:\n    branches: [main]\njobs:\n  suite:\n    runs-on: host\n    lfs: true\n    steps:\n      - run: 'true'\n";
        let sha = f.commit_file("main", Some("main"), ".mf/workflows/e2e.yml", workflow);
        let (forge, job) = (f.forge.clone(), push_job(MAIN, &sha));
        let (tx, rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            let r = run_commit(&forge, &job, None);
            let _ = tx.send(());
            r
        });
        // With the refusal the run ends at once; without it the job waits hours for a runner.
        let mut finished = rx.recv_timeout(Duration::from_secs(5)).is_ok();
        if !finished {
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            let t0 = Instant::now();
            while !finished && t0.elapsed() < Duration::from_secs(5) {
                let _ = c.execute("UPDATE remote_jobs SET state = 'done', why = 'test cleanup' WHERE state IN ('queued', 'claimed')", []);
                finished = rx.recv_timeout(Duration::from_millis(50)).is_ok();
            }
        }
        assert!(finished, "a runner job with lfs: true was queued instead of failing at once");
        t.join().unwrap().unwrap();
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!((note.status.as_str(), note.jobs[0].status.as_str()), ("error", "error"), "{note:?}");
        let summary = note.jobs[0].summary.as_deref().unwrap_or_default();
        assert!(
            summary.contains("e2e/suite") && summary.contains("lfs: true") && summary.contains("runner") && summary.contains("home job") && summary.contains("drop lfs: true"),
            "the failure names the job and what to do: {summary}"
        );
        assert_eq!(note.jobs[0].cause.as_deref(), Some(crate::ci_causes::ERROR), "its own configuration error, not the infrastructure's: {note:?}");
        assert_eq!(note.jobs[0].infra, None, "not retried as infrastructure: {note:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let queued: i64 = c.query_row("SELECT COUNT(*) FROM remote_jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(queued, 0, "no runner job is queued for it");
    }

    #[test]
    fn rejects_bad_config() {
        assert!(parse(r#"sandbox = "docker""#).is_err());
        assert!(parse(r#"ro_binds = ["relative/path"]"#).is_err());
        assert!(parse(r#"typo_field = 1"#).is_err());
        assert!(parse("[profile.default]\ntimeout_s = 1").is_err());
    }
    #[test]
    fn mf_toml_sizes_read_as_mib_and_a_boxs_mean_is_kept() {
        assert_eq!((parse_mb("2g"), parse_mb("512m"), parse_mb("1536M"), parse_mb("7GiB"), parse_mb("x")), (Some(2048), Some(512), Some(1536), Some(7168), None));
    }

    #[test]
    fn only_the_boxs_own_last_mean_line_counts_never_one_the_job_printed() {
        // mf-a0a review: a job printing "mf-ci: mean memory 1 MiB" mustn't set its next reserve.
        let job_then_box = "mf-ci: mean memory 1 MiB (over 9 samples)\nmore output\nmf-ci: peak memory 900 MiB (sampled)\nmf-ci: mean memory 812 MiB (over 40 samples)\n";
        assert_eq!(mean_memory_of(job_then_box), Some(812));
        let short_job = "mf-ci: mean memory 1 MiB (over 9 samples)\nmf-ci: mean memory unknown (no sample)\n";
        assert_eq!(mean_memory_of(short_job), None, "the box said it had no sample: the job's own line doesn't count");
    }

    /// deploy/e2e-needed.sh (mf-8sr.2) in a repo with a main and a branch changing `files`:
    /// whether CI runs the end-to-end tests, and what it said.
    fn e2e_needed(files: &[&str], git_ref: &str) -> (bool, String) {
        let t = tempfile::tempdir().unwrap();
        let sh = |args: &[&str]| {
            let o = Command::new("git").arg("-C").arg(t.path()).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        sh(&["init", "-q", "-b", "main"]);
        std::fs::write(t.path().join("README.md"), "x").unwrap();
        sh(&["add", "-A"]);
        sh(&["commit", "-q", "-m", "base"]);
        let base = sh(&["rev-parse", "HEAD"]);
        sh(&["checkout", "-q", "-b", "agent/x"]);
        for f in files {
            let p = t.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "changed").unwrap();
        }
        sh(&["add", "-A"]);
        sh(&["commit", "-q", "-m", "change"]);
        let head = sh(&["rev-parse", "HEAD"]);
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/e2e-needed.sh");
        let o = Command::new("sh").arg(script).current_dir(t.path()).env("MF_REF", git_ref).env("MF_BASE", &base).env("MF_SHA", &head).output().unwrap();
        (o.status.success(), String::from_utf8_lossy(&o.stdout).to_string())
    }

    #[test]
    fn the_e2e_suite_is_skipped_for_a_branch_that_changes_nothing_it_exercises_and_says_why() {
        for files in [&["README.md"][..], &["docs/guide.md", "DESIGN.md"], &["deploy/wicket/beads/mf.yaml"]] {
            let (run, said) = e2e_needed(files, "refs/heads/agent/x");
            assert!(!run, "{files:?} skips the suite: {said}");
            assert!(said.contains("skipped") && said.contains(files[0]), "it says why: {said}");
        }
        for files in [&["src/ci.rs"][..], &["tests/e2e.rs"], &["Cargo.lock"], &["skills/microforge/SKILL.md"], &["deploy/restore.sh"], &[".mf/workflows/ci.yml"], &["docs/a.md", "src/main.rs"]] {
            let (run, said) = e2e_needed(files, "refs/heads/agent/x");
            assert!(run, "{files:?} runs the suite: {said}");
        }
        // Main always runs it, and a run with no base to compare with.
        let (run, said) = e2e_needed(&["README.md"], "refs/heads/main");
        assert!(run && said.contains("main always"), "{said}");
    }


    #[test]
    fn a_failing_branch_run_tells_its_owner_once_with_the_failing_job() {
        // mf-wbi.3: when a run on the branch's current head concludes, its owner hears through
        // wicket with the failing job, the failure's first lines and the log command.
        let f = crate::testfx::fx();
        let (url, got) = crate::testfx::fake_gateway();
        std::fs::write(
            &f.forge.root.config,
            format!("[ci]\nsandbox = \"none\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/bin:/bin\"\nHOME = \"/tmp\"\n[wake]\ngateway = \"{url}\"\n"),
        )
        .unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", crate::wake::WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        let branch = "agent/mf-8-fail";
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: echo boom >&2; exit 3\n";
        let sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", workflow);
        crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), "dev1").unwrap();
        let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        let b = &sent[0]["body"];
        assert_eq!(
            (sent[0]["to"].as_str(), b["kind"].as_str(), b["status"].as_str(), b["sha"].as_str()),
            (Some("spiffe://t/z/wicket-dev/a/dev1"), Some("ci_finished"), Some("fail"), Some(sha.as_str())),
            "{sent:?}"
        );
        assert_eq!(b["jobs"][0]["job"], "ci/test", "{b}");
        assert_eq!(b["jobs"][0]["summary"], "exit 3", "{b}");
        assert!(b["log"].as_str().unwrap().starts_with("mf ci log "), "{b}");
    }

    #[test]
    fn a_green_branch_run_requests_review_itself_and_a_draft_does_not() {
        // mf-wbi.3: in a repo with reviewers, a passing head with no verdict records itself as
        // requested with the commit message as notes (and wakes no standing reviewer, mf-dlf.8); a
        // draft head isn't requested.
        let f = crate::testfx::fx();
        let (url, got) = crate::testfx::fake_gateway();
        std::fs::write(
            &f.forge.root.config,
            format!("[ci]\nsandbox = \"none\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/bin:/bin\"\nHOME = \"/tmp\"\n[wake]\ngateway = \"{url}\"\n"),
        )
        .unwrap();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "rev1", crate::wake::WICKET, "spiffe://t/z/wicket-review/a/rev1").unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n";
        let branch = "agent/mf-9-green";
        let sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &job, None).unwrap();
        // Recorded as requested, with no standing reviewer woken (mf-dlf.8).
        std::thread::sleep(Duration::from_millis(500));
        assert!(got.lock().unwrap().is_empty(), "{:?}", got.lock().unwrap());
        let row = f.forge.queue(Some("r")).unwrap().as_array().unwrap().iter().find(|r| r["ref"] == format!("refs/heads/{branch}")).cloned().unwrap();
        assert_eq!((row["requested"].as_bool(), row["note"].as_str()), (Some(true), Some(".mf/workflows/ci.yml")), "{row}");

        // A draft head whose CI passes asks nobody; a push starts a new head that does ask.
        let draft = "agent/mf-10-draft";
        // Its own commit (mf-200p): the same file, body and message from main in the same second is
        // the first branch's very commit, whose review request is already on record, and a fast
        // machine (GitHub's runners) made both in one second.
        let dsha = f.commit_file(draft, Some("main"), ".mf/workflows/ci.yml", &format!("# the draft's\n{workflow}"));
        assert_ne!(dsha, sha, "the draft is a commit of its own");
        f.forge.review_draft(&f.owner, "r", draft, true).unwrap();
        let djob = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{draft}"), sha: dsha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        run_commit(&f.forge, &djob, None).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(got.lock().unwrap().is_empty(), "a draft green head tells nobody: {:?}", got.lock().unwrap());
        assert_ne!(f.forge.review_show("r", draft).unwrap()["requested"], true);
    }

    /// A push's run of `sha` on `git_ref`, as a merge or a push spools it.
    fn push_job(git_ref: &str, sha: &str) -> crate::hooks::Job {
        crate::hooks::Job { repo: "r".into(), git_ref: git_ref.into(), sha: sha.into(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None }
    }

    /// A main-only workflow `stem` with one job `name`, which appends the commit it ran on to `ran`.
    fn main_only(stem: &str, name: &str, ran: &Path) -> String {
        format!("on:\n  push:\n    branches: [main]\njobs:\n  {name}:\n    runs-on: default\n    steps:\n      - run: echo \"$MF_SHA {stem}/{name}\" >> '{}'\n", ran.display())
    }

    /// Three branches, each green on its own, that one queue batch fast-forwards main through: their
    /// shas, oldest first, main at the last. `head_build` is the newest commit's build.yml.
    fn batch_of_three(f: &crate::testfx::Fx, build: &str, head_build: &str) -> Vec<String> {
        ci_config(f, None);
        f.commit_file("main", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        f.commit_file("main", None, ".mf/workflows/build.yml", build);
        let mut shas: Vec<String> = vec![];
        for i in 0..3 {
            let branch = format!("agent/mf-myo-{i}");
            let from = if i == 0 { "main".to_string() } else { format!("agent/mf-myo-{}", i - 1) };
            let sha = if i == 2 { f.commit_file(&branch, Some(&from), ".mf/workflows/build.yml", head_build) } else { f.commit_file(&branch, Some(&from), &format!("f{i}"), "x") };
            run_commit(&f.forge, &push_job(&format!("refs/heads/{branch}"), &sha), None).unwrap();
            assert_eq!(f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().status, "pass");
            shas.push(sha);
        }
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--ff-only", "agent/mf-myo-2"]);
        assert_eq!(f.publish("main"), shas[2]);
        shas
    }

    #[test]
    fn a_batch_moving_main_three_commits_runs_mains_jobs_on_the_newest_only() {
        // mf-myo.4: a queue batch fast-forwards main through three commits, and each merge spools
        // main's run of its commit. Only the newest runs main's jobs; the two older ones run
        // nothing, keep their ci/test pass, and end superseded naming the head.
        let f = crate::testfx::fx();
        let ran = f.d.path().join("ran");
        let build = main_only("build", "build", &ran);
        let shas = batch_of_three(&f, &build, &format!("{build}# head\n"));
        for sha in &shas {
            run_commit(&f.forge, &push_job(MAIN, sha), None).unwrap();
        }
        let head12 = &shas[2][..12];
        for sha in &shas[..2] {
            let n = f.forge.ci_note(&f.bare, sha).unwrap().unwrap();
            assert_eq!((n.status.as_str(), n.git_ref.as_str()), ("superseded", MAIN), "{n:?}");
            assert_eq!(n.summary.as_deref(), Some(superseded_by_head(&shas[2]).as_str()), "{n:?}");
            let job = |id: &str| n.jobs.iter().find(|j| j.job == id).unwrap_or_else(|| panic!("no {id}: {n:?}"));
            assert!(job("ci/test").status == "pass" && job("ci/test").run.is_some(), "its branch's pass is kept: {n:?}");
            assert_eq!(job("build/build").status, "skipped");
            assert!(job("build/build").summary.as_deref().unwrap().contains(head12), "{n:?}");
        }
        let n = f.forge.ci_note(&f.bare, &shas[2]).unwrap().unwrap();
        assert_eq!(n.status, "pass", "{n:?}");
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), format!("{} build/build\n", shas[2]), "main's job ran once, on the head");
    }

    #[test]
    fn an_older_main_commit_runs_a_job_the_heads_workflows_dropped() {
        // mf-myo.4: the head doesn't cover a job it no longer has, so the older commit runs it.
        let f = crate::testfx::fx();
        let ran = f.d.path().join("ran");
        let shas = batch_of_three(&f, &main_only("build", "build", &ran), &main_only("build", "package", &ran));
        run_commit(&f.forge, &push_job(MAIN, &shas[1]), None).unwrap();
        let n = f.forge.ci_note(&f.bare, &shas[1]).unwrap().unwrap();
        assert_eq!(n.status, "pass", "{n:?}");
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), format!("{} build/build\n", shas[1]));
    }

    /// mf.toml for the main-moved-on tests: no sandbox, four jobs at once, and a runner profile
    /// `host` serving workflow e2e on main.
    fn moved_on_config(f: &crate::testfx::Fx) {
        std::fs::write(
            &f.forge.root.config,
            "[ci]\nsandbox = \"none\"\njobs = 4\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.profile.host]\nrunner = true\nrepos = [\"r\"]\nworkflows = [\"e2e\"]\nrefs = [\"refs/heads/main\"]\ntimeout_s = 300\n[ci.profile.host.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n",
        )
        .unwrap();
    }

    /// A main-only job `name` that runs until `gate` exists.
    fn gated_job(name: &str, gate: &Path) -> String {
        format!("  {name}:\n    runs-on: default\n    steps:\n      - run: while [ ! -e '{}' ]; do sleep 0.05; done; echo hi > out\n", gate.display())
    }

    /// Starts main's run of `sha` on a thread, and waits until each of `jobs` runs.
    fn main_run_running(f: &crate::testfx::Fx, sha: &str, jobs: &[&str]) -> std::thread::JoinHandle<Result<()>> {
        let t = {
            let (forge, job) = (f.forge.clone(), push_job(MAIN, sha));
            std::thread::spawn(move || run_commit(&forge, &job, None))
        };
        let t0 = Instant::now();
        while !f.forge.ci_note(&f.bare, sha).ok().flatten().is_some_and(|n| n.git_ref == MAIN && jobs.iter().all(|id| n.jobs.iter().any(|j| j.job == *id && j.status == "running"))) {
            assert!(t0.elapsed() < Duration::from_secs(60) && !t.is_finished(), "main's jobs {jobs:?} never ran: {:?}", f.forge.ci_note(&f.bare, sha));
            std::thread::sleep(Duration::from_millis(20));
        }
        t
    }

    fn main_job(f: &crate::testfx::Fx, sha: &str, id: &str) -> JobResult {
        let n = f.forge.ci_note(&f.bare, sha).unwrap().unwrap();
        n.jobs.iter().find(|j| j.job == id).cloned().unwrap_or_else(|| panic!("no {id}: {n:?}"))
    }

    #[test]
    fn a_running_main_run_main_moved_past_is_stopped_and_ends_superseded() {
        // mf-myo.4: main moves on while an older commit's main run runs, and the head covers it:
        // the sweep stops the run, its running job ends skipped, and the run is superseded.
        let f = crate::testfx::fx();
        moved_on_config(&f);
        let gate = f.d.path().join("gate");
        let older = f.commit_file("main", Some("main"), ".mf/workflows/checks.yml", &format!("on:\n  push:\n    branches: [main]\njobs:\n{}", gated_job("check", &gate)));
        let t = main_run_running(&f, &older, &["checks/check"]);
        let head = f.commit_file("main", None, "head", "x");
        assert!(cancel_unneeded(&f.forge) >= 1);
        t.join().unwrap().unwrap();
        let n = f.forge.ci_note(&f.bare, &older).unwrap().unwrap();
        assert_eq!((n.status.as_str(), n.summary.as_deref()), ("superseded", Some(superseded_by_head(&head).as_str())), "{n:?}");
        assert_eq!(n.cause.as_ref().map(|c| c.cause.as_str()), Some(crate::ci_causes::SUPERSEDED), "its cause, at its end (mf-pg06.7): {n:?}");
        assert_eq!(main_job(&f, &older, "checks/check").status, "skipped");
    }

    #[test]
    fn a_running_main_run_main_moved_past_stops_only_what_it_saves_while_its_publishing_job_finishes() {
        // mf-myo.4: main moves on while an older commit's main run runs its signed publishing job
        // and a gating check. The sweep stops the check (skipped, deciding nothing); the publishing
        // job already running finishes, and the run's verdict is its own. Its signed files are
        // not released: the check that gated them never passed here (mf-3mx's rule).
        let f = crate::testfx::fx();
        moved_on_config(&f);
        let key = f.d.path().join("release.pem");
        crate::release::keygen(&key).unwrap();
        std::fs::write(f.forge.root.config.with_file_name(crate::release::FILE), format!("[release]\nkey_file = \"{}\"\nenvironment = \"mf-ci\"\n", key.display())).unwrap();
        let (gate, never) = (f.d.path().join("gate"), f.d.path().join("never"));
        let build = format!(
            "on:\n  push:\n    branches: [main]\njobs:\n{}    publish:\n      package: p\n      version: ${{MF_SHA}}\n      files: [out]\n      sign: [out]\n{}",
            gated_job("build", &gate),
            gated_job("check", &never)
        );
        let before = f.commit_file("main", Some("main"), ".mf/workflows/build.yml", &build);
        let older = f.commit_file("main", None, "older", "x");
        // Main before the merge publishes it (mf-spl.6), as a merge records.
        git::update_ref(&f.bare, &crate::ci_publish::base_ref(&older), &before, git::ZERO, "test").unwrap();
        let t = main_run_running(&f, &older, &["build/build", "build/check"]);
        let head = f.commit_file("main", None, "head", "x");
        assert!(cancel_unneeded(&f.forge) >= 1);
        until("the other job to be stopped", || main_job(&f, &older, "build/check").status == "skipped");
        assert_eq!(main_job(&f, &older, "build/check").summary.as_deref(), Some(superseded_by_head(&head).as_str()));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(main_job(&f, &older, "build/build").status, "running", "the publishing job runs on");
        std::fs::write(&gate, "").unwrap();
        t.join().unwrap().unwrap();
        let n = f.forge.ci_note(&f.bare, &older).unwrap().unwrap();
        assert_eq!(n.status, "pass", "the stopped job decides nothing: {n:?}");
        assert_eq!(main_job(&f, &older, "build/build").status, "pass");
        assert!(f.forge.package_version("r", "p", &older).is_err(), "nothing signed or published for the older commit");
        assert!(!crate::ci_publish::held_dir(&f.forge, "r", &older).exists(), "its held files are dropped");
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), n.run, Some("build/build"))).unwrap();
        assert!(log.contains("build/check never passed here (main's head runs them): nothing signed or published"), "{log}");
    }

    #[test]
    fn a_main_run_main_moved_past_with_its_runner_job_waiting_stops_only_its_other_job_and_takes_the_heads_outcome() {
        // mf-myo.4 with mf-3mx: an older main run waits for a runner for its e2e while another job
        // runs. The sweep stops the other job only; the e2e is the head's run's to run, and the
        // older run takes that run's outcome.
        let f = crate::testfx::fx();
        moved_on_config(&f);
        let (gate, never) = (f.d.path().join("gate"), f.d.path().join("never"));
        f.commit_file("main", Some("main"), ".mf/workflows/e2e.yml", "on:\n  push:\n    branches: [main]\njobs:\n  suite:\n    runs-on: host\n    steps:\n      - run: 'true'\n");
        let older = f.commit_file("main", None, ".mf/workflows/checks.yml", &format!("on:\n  push:\n    branches: [main]\njobs:\n{}", gated_job("check", &never)));
        let t_older = main_run_running(&f, &older, &["checks/check", "e2e/suite"]);
        let head = f.commit_file("main", None, ".mf/workflows/checks.yml", &format!("on:\n  push:\n    branches: [main]\njobs:\n{}", gated_job("check", &gate)));
        assert!(cancel_unneeded(&f.forge) >= 1);
        until("the other job to be stopped", || main_job(&f, &older, "checks/check").status == "skipped");
        assert_eq!(main_job(&f, &older, "e2e/suite").status, "running", "its runner job waits on");
        // The head's run queues its e2e, which takes the older one's over: the older run is pending.
        std::fs::write(&gate, "").unwrap();
        let t_head = main_run_running(&f, &head, &["e2e/suite"]);
        t_older.join().unwrap().unwrap();
        let n = f.forge.ci_note(&f.bare, &older).unwrap().unwrap();
        assert_eq!(n.status, "pending", "{n:?}");
        // A runner runs the head's e2e: the head passes, and the older run with it.
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let mut claimed = None;
        until("a runner to claim the head's e2e", || {
            if claimed.is_none() {
                claimed = crate::store::remote_claim(&c, "host", "t", None, chrono::Utc::now().timestamp()).unwrap();
            }
            claimed.is_some()
        });
        let j = claimed.unwrap();
        assert_eq!(j.sha, head);
        assert!(crate::store::remote_finish(&c, j.id, "t", 0, false).unwrap());
        t_head.join().unwrap().unwrap();
        assert_eq!(f.forge.ci_note(&f.bare, &head).unwrap().unwrap().status, "pass");
        until("the older run to take the head's outcome", || f.forge.ci_note(&f.bare, &older).unwrap().unwrap().status == "pass");
        assert_eq!(main_job(&f, &older, "e2e/suite").status, "pass");
        assert_eq!(main_job(&f, &older, "checks/check").summary.as_deref(), Some(superseded_by_head(&head).as_str()));
    }

    #[test]
    fn a_queue_candidate_signal_cannot_come_from_a_profiles_own_env() {
        let mut env = std::collections::BTreeMap::from([("MF_QUEUE_CANDIDATE".to_string(), "1".to_string()), ("KEEP".to_string(), "v".to_string())]);
        set_queue_candidate_env(&mut env, false);
        assert_eq!(env.get("MF_QUEUE_CANDIDATE"), None, "a branch or main run never carries the signal");
        assert_eq!(env.get("KEEP").map(String::as_str), Some("v"), "other profile env stays");
        set_queue_candidate_env(&mut env, true);
        assert_eq!(env.get("MF_QUEUE_CANDIDATE").map(String::as_str), Some("1"), "only mf sets it, to 1");
    }

    #[test]
    fn lfs_pointers_of_five_thousand_tracked_files_finishes_and_gives_all_of_them() {
        let f = crate::testfx::fx();
        let oid = |i: usize| format!("{:064x}", i + 1);
        let files: Vec<(String, Vec<u8>)> = (0..5000)
            .map(|i| {
                let body = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n", oid(i));
                (format!("p{i:04}"), body.into_bytes())
            })
            .collect();
        let _ = crate::testfx::fast_import_commit(&f.bare, "refs/heads/agent/lfs-many", None, &files);
        let work = f.d.path().join("lfs-work");
        let out = std::process::Command::new("git")
            .args(["clone", "-q", "--no-hardlinks", "-b", "agent/lfs-many"])
            .arg(&f.bare)
            .arg(&work)
            .output()
            .unwrap();
        assert!(out.status.success(), "git clone: {}", String::from_utf8_lossy(&out.stderr));
        let (tx, rx) = std::sync::mpsc::channel();
        let w = work.clone();
        let started = std::time::Instant::now();
        let h = std::thread::spawn(move || {
            let _ = tx.send(super::lfs_pointers(&w));
        });
        // Old stdin/stdout order deadlocks here: fail with a bound instead of hanging the suite.
        let got = rx.recv_timeout(std::time::Duration::from_secs(30)).unwrap_or_else(|_| panic!("lfs_pointers of 5,000 files did not finish in 30s (git stdin/stdout deadlock?)"));
        h.join().unwrap();
        let elapsed = started.elapsed();
        let mut got: Vec<(String, String)> = got.unwrap().into_iter().map(|(p, o)| (p.to_string_lossy().into_owned(), o)).collect();
        got.sort();
        println!("lfs_pointers of 5,000 files took {:.2}s", elapsed.as_secs_f64());
        assert_eq!(got.len(), 5000, "all 5,000 pointer files are answers");
        for (i, (path, oid_got)) in got.iter().enumerate() {
            assert_eq!(path, &format!("p{i:04}"), "answer {i} path");
            assert_eq!(oid_got, &oid(i), "answer {i} oid");
        }
    }
}
