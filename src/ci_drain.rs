//! What the CI worker keeps in memory about runs in flight (mf-b38.4, split out of ci.rs): the runs
//! the sweep may cancel, the commits a worker has taken from the spool and how far it got, and
//! draining with its turn (a deploy waits for the spool to empty in order). forge and server ask
//! these questions; they change with the queue's and deploy's needs, not with how a job runs.
//! The statics are in DESIGN.md's table of what one process may assume.

use crate::base::MAIN;
use crate::forge::Forge;
use crate::git;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A run in progress that the sweep may cancel (mf-b5a).
pub(crate) struct LiveRun {
    /// Its forge's data root: a sweep stops only its own forge's runs (tests run many forges in
    /// one process, each with a repo `r`).
    pub(crate) root: std::path::PathBuf,
    pub(crate) repo: String,
    pub(crate) sha: String,
    pub(crate) git_ref: String,
    /// A merge queue candidate's run, not a branch's.
    pub(crate) queue: bool,
    pub(crate) since: Instant,
    pub(crate) stop: Arc<std::sync::atomic::AtomicBool>,
    /// What a job that publishes or deploys watches once it runs (mf-myo.4): set with `stop`, except
    /// when a newer main head takes the run over, which lets such a job already running finish.
    pub(crate) hard_stop: Arc<std::sync::atomic::AtomicBool>,
    /// A push's (not a scheduled) run on main: the jobs it runs, its kept passes left out, for
    /// whether main's head covers them (mf-myo.4). None for any other run.
    pub(crate) main_jobs: Option<Vec<String>>,
    /// Its jobs a stop doesn't end once they run: runner jobs (a newer main run takes theirs over
    /// and this run takes its outcome, mf-3mx) and those watching `hard_stop`.
    pub(crate) lets_finish: Vec<String>,
    /// Set with `stop` when main's head takes over only the jobs a stop saves, while a job it lets
    /// finish still runs (mf-myo.4): the run's verdict is then that job's (a runner job's being the
    /// head's run's, mf-3mx), not `superseded`.
    pub(crate) handover: Arc<std::sync::atomic::AtomicBool>,
    /// Why it was cancelled, once it has been.
    pub(crate) cancelled: Arc<Mutex<Option<String>>>,
    /// Moves the run on once it is stopped: its waiting jobs are skipped by the next step.
    pub(crate) wake: Arc<dyn Fn() + Send + Sync>,
}

pub(crate) static LIVE: Mutex<Vec<LiveRun>> = Mutex::new(Vec::new());

/// Keeps a run in LIVE while it runs.
pub(crate) struct LiveGuard(Arc<std::sync::atomic::AtomicBool>);

impl Drop for LiveGuard {
    fn drop(&mut self) {
        LIVE.lock().unwrap().retain(|l| !Arc::ptr_eq(&l.stop, &self.0));
    }
}

impl LiveRun {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add(root: &std::path::Path, repo: &str, sha: &str, git_ref: &str, queue: bool, stop: &Arc<std::sync::atomic::AtomicBool>, cancelled: &Arc<Mutex<Option<String>>>, wake: Arc<dyn Fn() + Send + Sync>) -> LiveGuard {
        Self::add_main(root, repo, sha, git_ref, queue, stop, stop, None, vec![], &Arc::default(), cancelled, wake)
    }

    /// As `add`, with the stop that publishing and deploying jobs watch and, for a push's run on
    /// main, the jobs it runs (mf-myo.4).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add_main(root: &std::path::Path, repo: &str, sha: &str, git_ref: &str, queue: bool, stop: &Arc<std::sync::atomic::AtomicBool>, hard_stop: &Arc<std::sync::atomic::AtomicBool>, main_jobs: Option<Vec<String>>, lets_finish: Vec<String>, handover: &Arc<std::sync::atomic::AtomicBool>, cancelled: &Arc<Mutex<Option<String>>>, wake: Arc<dyn Fn() + Send + Sync>) -> LiveGuard {
        LIVE.lock().unwrap().push(LiveRun { root: root.into(), repo: repo.into(), sha: sha.into(), git_ref: git_ref.into(), queue, since: Instant::now(), stop: Arc::clone(stop), hard_stop: Arc::clone(hard_stop), main_jobs, lets_finish, handover: Arc::clone(handover), cancelled: Arc::clone(cancelled), wake });
        LiveGuard(Arc::clone(stop))
    }
}

/// How long a merge queue candidate's run is left alone before the sweep may call it replaced: the
/// queue saves its candidate before it spools the run, but a step may be mid-way.
const CANDIDATE_GRACE: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 30 });

/// The merge queue candidates a run may belong to, read once. `known` is false when the queue
/// couldn't be read: a queue that can't be read is not an empty one (mf-4czk).
pub(crate) struct QueueCandidates {
    pub(crate) known: bool,
    pub(crate) candidates: Vec<(String, String)>,
}

/// Reads a merge queue's rebased candidates, plus the checks a held queue's main run is.
pub(crate) fn queue_candidates(forge: &Forge) -> anyhow::Result<QueueCandidates> {
    let mut candidates: Vec<(String, String)> = crate::merge_queue::load(forge)?.into_iter().filter(|e| e.open() && e.state == "rebased").filter_map(|e| e.sha.map(|s| (e.repo, s))).collect();
    // A held queue's run of main alone (mf-zy1d) is the queue's too.
    candidates.extend(crate::merge_queue::hold::checks(forge));
    Ok(QueueCandidates { known: true, candidates })
}

/// Why a branch or merge queue run is no longer wanted, as the live sweep and a restart's
/// adoption both decide it: a branch's commit its branch no longer points at, or a queue run's
/// commit that is no open entry's current candidate (never inside `CANDIDATE_GRACE` of its start).
/// None when it is still wanted, unknown, or too new to tell. Not for a run on main.
pub(crate) fn branch_or_queue_unwanted(forge: &Forge, repo_name: &str, sha: &str, git_ref: &str, queue: bool, age: Duration, queue_state: &QueueCandidates) -> Option<String> {
    if queue {
        if !queue_state.known || age < CANDIDATE_GRACE || queue_state.candidates.iter().any(|(r, s)| r == repo_name && s == sha) {
            return None;
        }
        return Some(format!("superseded: {} is no longer a merge queue candidate", &sha[..12.min(sha.len())]));
    }
    let Ok(repo) = forge.repo(repo_name) else { return None };
    // A read that fails is not a branch that moved.
    let Ok(head) = git::resolve(&repo, git_ref) else { return None };
    if head.as_deref() == Some(sha) {
        return None;
    }
    Some(format!("superseded: {} no longer points at {}", git_ref.trim_start_matches("refs/heads/"), &sha[..12.min(sha.len())]))
}

/// Stops only the live CI runs of one branch name (not main, and not another branch at the same
/// commit): used when the branch is archived. Waiting spool rows of the branch are removed with
/// its queue records; this ends its running boxes. How many live runs it stopped.
pub fn cancel_branch(forge: &Forge, repo_name: &str, git_ref: &str, why: &str) -> usize {
    cancel_branch_except(forge, repo_name, git_ref, why, None)
}

/// As `cancel_branch`, but skips a live run for `keep_sha` (a new branch of the same name that
/// appeared after an archive moved the old branch).
pub fn cancel_branch_except(forge: &Forge, repo_name: &str, git_ref: &str, why: &str, keep_sha: Option<&str>) -> usize {
    if git_ref == MAIN {
        return 0;
    }
    type ToStop = (
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::sync::Arc<dyn Fn() + Send + Sync>,
        std::sync::Arc<std::sync::Mutex<Option<String>>>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    );
    let refs: Vec<ToStop> = LIVE
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.root == forge.root.dir && l.repo == repo_name && l.git_ref == git_ref && keep_sha.is_none_or(|k| l.sha != k))
        .map(|l| (Arc::clone(&l.stop), Arc::clone(&l.wake), Arc::clone(&l.cancelled), Arc::clone(&l.hard_stop)))
        .collect();
    let n = refs.len();
    for (stop, wake, cancelled, hard) in refs {
        *cancelled.lock().unwrap() = Some(why.to_string());
        hard.store(true, SeqCst);
        stop.store(true, SeqCst);
        wake();
    }
    n
}

/// Stops the runs nobody needs (mf-b5a): a branch's run of a commit its branch no longer points at
/// (pushed again, or deleted), and a merge queue run of a commit that is no open entry's current
/// candidate (replaced, or dropped). Never a queue's current candidate. A stopped run's boxes
/// end, its unstarted jobs ask for none, and it ends `superseded`. A push's run on main is stopped
/// only when main has moved past its commit to a head whose run covers every job it runs
/// (mf-myo.4); then a publishing or deploying job already running finishes. How many it stopped.
pub fn cancel_unneeded(forge: &Forge) -> usize {
    let mut n = 0;
    // A queue that can't be read is not an empty one (mf-4czk): with no candidates known, every
    // live queue run would be stopped as superseded. Queue runs are left alone then.
    let queue_state = match queue_candidates(forge) {
        Ok(q) => q,
        Err(e) => {
            eprintln!("mf ci: cancelling unneeded runs: reading the merge queue: {e}; leaving every queue run alone");
            QueueCandidates { known: false, candidates: vec![] }
        }
    };
    // Read before the lock: a repo read under it would hold up every run starting or ending.
    // repo, sha, ref, a queue run's, since, a main run's jobs, and those a stop lets finish
    type Seen = (String, String, String, bool, Instant, Option<Vec<String>>, Vec<String>);
    let live: Vec<Seen> = LIVE
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.root == forge.root.dir && (l.git_ref != MAIN || l.main_jobs.is_some()) && !l.stop.load(std::sync::atomic::Ordering::SeqCst))
        .map(|l| (l.repo.clone(), l.sha.clone(), l.git_ref.clone(), l.queue, l.since, l.main_jobs.clone(), l.lets_finish.clone()))
        .collect();
    for (repo_name, sha, git_ref, queue, since, main_jobs, lets_finish) in live {
        // A run on main moved past (mf-myo.4): its publishing or deploying job already running
        // finishes, so only `stop` is set, not `hard_stop`.
        let soft = git_ref == MAIN;
        let mut hand_over = false;
        let why = if let Some(jobs) = main_jobs.filter(|_| git_ref == MAIN) {
            let Ok(repo) = forge.repo(&repo_name) else { continue };
            let Some(head) = crate::ci::covering_head(&repo, &sha, &jobs) else { continue };
            // Stopped only where that saves work: a job not yet started, or one running that a stop
            // ends. A run left only with jobs that finish anyway keeps its verdict to come: its
            // runner jobs take the head's run's outcome (mf-3mx), and with it its held publish.
            // With one of those still running, only the jobs a stop saves are stopped (they decide
            // nothing), and the run's verdict is the running one's.
            let Ok(Some(n)) = forge.ci_note(&repo, &sha) else { continue };
            let unfinished: Vec<_> = n.jobs.iter().filter(|j| j.run.is_none() && matches!(j.status.as_str(), "queued" | "running")).collect();
            let finishes = |j: &&crate::base::JobResult| j.started.is_some() && lets_finish.contains(&j.job);
            if unfinished.iter().all(finishes) {
                continue;
            }
            hand_over = unfinished.iter().any(finishes);
            crate::ci::superseded_by_head(&head)
        } else if git_ref == MAIN {
            continue;
        } else {
            let Some(why) = branch_or_queue_unwanted(forge, &repo_name, &sha, &git_ref, queue, since.elapsed(), &queue_state) else { continue };
            why
        };
        // The wakes run after the lock: a run moving forward may itself list or unlist runs.
        let mut wakes = vec![];
        for l in LIVE.lock().unwrap().iter().filter(|l| l.repo == repo_name && l.sha == sha && l.git_ref == git_ref && l.queue == queue) {
            *l.cancelled.lock().unwrap() = Some(why.clone());
            if !soft {
                l.hard_stop.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if hand_over {
                l.handover.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            l.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            wakes.push(Arc::clone(&l.wake));
            eprintln!("mf ci: {repo_name}@{}: {why}: its run is stopped", &sha[..12.min(sha.len())]);
            n += 1;
        }
        for w in wakes {
            w();
        }
    }
    n
}

/// How far a worker has got with a commit it took from the spool (mf-gc2).
#[derive(Clone, Copy, Debug)]
pub(crate) enum Stage {
    /// Taken, and it will run: until it writes its running note, the commit's note is its run before's.
    Planning,
    /// Writing the note of run n: until it has, that note is the run before it.
    Run(u64),
    /// Taken, and it will run nothing (a merge spools main's head, which usually adds no job): no
    /// note of the commit's changes.
    Nothing,
}

/// A commit a worker has taken from the spool, and how far it has got: a second push of the same
/// commit waits in the spool rather than run beside the first (they share a note).
pub(crate) struct InFlight {
    pub(crate) repo: String,
    pub(crate) sha: String,
    pub(crate) stage: Stage,
    /// The spool row it took, so only that worker removes this flight: a newer take of the same
    /// commit (a merge spools main's head while its branch run ends) pushes its own. None for a
    /// run adopted after a restart, which took no row.
    pub(crate) spool: Option<i64>,
    /// The job a Planning flight took, so a status read can ask whether it will run anything instead of
    /// counting it as a run waiting until its worker has planned it (mf-3sc9). None when unknown.
    pub(crate) job: Option<crate::hooks::Job>,
}

/// Runs waiting between the tries of a publish (mf-6k3t), by (repo, commit): a drain doesn't wait
/// for them, as the next server takes them up.
static PUBLISH_OWED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

pub(crate) fn publish_owed(repo: &str, sha: &str, owed: bool) {
    let mut v = PUBLISH_OWED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    v.retain(|(r, s)| r != repo || s != sha);
    if owed {
        v.push((repo.into(), sha.into()));
    }
}

pub(crate) fn owes_publish(repo: &str, sha: &str) -> bool {
    PUBLISH_OWED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().any(|(r, s)| r == repo && s == sha)
}

pub(crate) static IN_FLIGHT: Mutex<Vec<InFlight>> = Mutex::new(Vec::new());

/// Whether this process has a run of `repo`@`sha` in flight (mf-kf7v).
pub(crate) fn in_flight_now(repo: &str, sha: &str) -> bool {
    IN_FLIGHT.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().any(|f| f.repo == repo && f.sha == sha)
}

/// Done with spool row `id`: its flight goes, and only its own.
pub(crate) fn flight_done(id: i64) {
    IN_FLIGHT.lock().unwrap().retain(|f| f.spool != Some(id));
}

/// Move the flight for (repo, sha), if a worker has one, to `stage`: the newest one, which the
/// worker that just took the commit pushed.
pub(crate) fn in_flight_stage(repo: &str, sha: &str, stage: Stage) {
    if let Some(f) = IN_FLIGHT.lock().unwrap().iter_mut().rev().find(|f| f.repo == repo && f.sha == sha) {
        f.stage = stage;
    }
    if let Stage::Run(n) = stage {
        through_numbered(repo, sha, n);
    }
}

/// The run number spool row `id`'s flight is writing, once it has one (mf-my3c).
pub(crate) fn flight_run(id: i64) -> Option<u64> {
    IN_FLIGHT.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().find(|f| f.spool == Some(id)).and_then(|f| match f.stage {
        Stage::Run(n) => Some(n),
        _ => None,
    })
}

/// The repos with a run a worker has taken and not finished (adopted after a restart too): runs
/// that may yet queue a runner's job (mf-nfh).
pub fn in_flight_repos() -> Vec<String> {
    let mut v: Vec<String> = IN_FLIGHT.lock().unwrap().iter().map(|f| f.repo.clone()).collect();
    v.sort();
    v.dedup();
    v
}

/// Whether a worker's flight on (repo, sha) may still change the commit's note, whose latest run is
/// `run`: a job taken and not planned yet may; one that will run nothing won't; and a flight
/// writing run `run` has already written its note (it keeps the commit in flight until it has
/// cleared the spool row too, so that window is a finished run, not one waiting for a worker).
/// Any flight of it may: the same commit can be taken again as the first finishes clearing up.
#[cfg(test)]
pub fn in_flight_waits(repo: &str, sha: &str, run: u64) -> bool {
    in_flight_waits_if(repo, sha, run, |_| true)
}

/// As [`in_flight_waits`], but a flight still Planning that carries its job counts only when
/// `would_run` says the job runs something (mf-3sc9): the worker decides that after taking the row,
/// and a read in between must not call a passed commit queued for a job that will run nothing.
/// `would_run` reads git, so it is asked with the flights' lock let go.
pub fn in_flight_waits_if(repo: &str, sha: &str, run: u64, would_run: impl Fn(&crate::hooks::Job) -> bool) -> bool {
    let mut planning = Vec::new();
    {
        let flights = IN_FLIGHT.lock().unwrap();
        for f in flights.iter().filter(|f| f.repo == repo && f.sha == sha) {
            match &f.stage {
                Stage::Nothing => {}
                Stage::Run(own) if *own == run => {}
                Stage::Run(_) => return true,
                Stage::Planning => match &f.job {
                    Some(j) => planning.push(j.clone()),
                    None => return true,
                },
            }
        }
    }
    planning.iter().any(would_run)
}

/// Draining (mf-ils): no worker takes a new job and the line offers none; queued ones wait, and
/// a restart (which starts undrained) picks them up. Running ones finish. A drain may carry a
/// lease (`mf ci drain --for`): it lapses on its own unless renewed, so a dead deploy's drain
/// can't hold CI back (mf-8o9.4).
#[derive(Debug, Clone, Default)]
struct DrainState {
    on: bool,
    /// When it came on (unix seconds, mf-pg06.8).
    since: i64,
    /// When a leased drain ends (unix seconds); 0 for a plain drain with no lease.
    until: i64,
    /// Who started it, as a job it holds says (mf-zo62): "paused by X until T".
    by: Option<String>,
    /// Why, as its holder said (`mf ci drain --why`, mf-vkss): "wicket deploy". A renewal that
    /// says none keeps it.
    why: Option<String>,
    /// The runs it lets through (mf-ivaz), by (repo, commit): a deploy's own, whose build it
    /// must not hold back. A worker still takes them from the spool, and their jobs start.
    through: Vec<(String, String)>,
    /// The commits whose runs were going as it came on (mf-ivaz): they finish, jobs and all.
    started: Vec<(String, String)>,
    /// The run numbers of `through`'s runs, once they have them: "except run N".
    through_runs: Vec<(String, String, u64)>,
}

impl DrainState {
    /// The drain in force at `now`, as [`paused`] gives it.
    pub(crate) fn paused(&mut self, now: i64) -> Option<Paused> {
        if !self.active(now) {
            return None;
        }
        let until = (self.until > 0).then_some(self.until);
        Some(Paused { since: (self.since > 0).then_some(self.since), by: self.by.clone(), why: self.why.clone(), until, through: self.through.clone(), said: paused_words(self.by.as_deref(), until, &self.except_words()) })
    }

    /// Whether draining now; a lease whose time has passed clears itself and says so.
    fn active(&mut self, now: i64) -> bool {
        if !self.on {
            return false;
        }
        if self.until > 0 && now >= self.until {
            self.on = false;
            self.until = 0;
            self.by = None;
            self.why = None;
            self.through.clear();
            self.started.clear();
            self.through_runs.clear();
            eprintln!("mf ci: a drain with a lease lapsed (not renewed before it ran out); CI goes on");
            return false;
        }
        true
    }

    fn set(&mut self, on: bool, lease: Option<u64>, now: i64, by: Option<&str>, why: Option<&str>) {
        if on {
            // One that lapsed unnoticed is over: this is a new one.
            self.active(now);
            if !self.on {
                self.since = now;
                self.why = None;
            }
            self.on = true;
            if let Some(why) = why.map(str::trim).filter(|w| !w.is_empty()) {
                self.why = Some(why.to_string());
            }
            let secs = lease.unwrap_or(0).min(i64::MAX as u64 / 2) as i64;
            self.until = if lease.is_some() { now.saturating_add(secs) } else { 0 };
            if let Some(by) = by {
                self.by = Some(by.to_string());
            }
        } else {
            self.on = false;
            self.until = 0;
            self.by = None;
            self.why = None;
            self.through.clear();
            self.started.clear();
            self.through_runs.clear();
        }
    }

    /// Whether it holds back the jobs of `repo`@`sha`'s run (mf-ivaz): not one it lets through,
    /// nor one going as it came on.
    fn holds(&self, repo: &str, sha: &str) -> bool {
        let is = |(r, s): &(String, String)| r == repo && s == sha;
        self.on && !self.through.iter().any(is) && !self.started.iter().any(is)
    }

    /// "except run 10234" (or the commit, before its run has a number), for each run let through.
    fn except_words(&self) -> String {
        let one = |(r, s): &(String, String)| match self.through_runs.iter().find(|(rr, ss, _)| rr == r && ss == s) {
            Some((_, _, n)) => format!("run {n}"),
            None => format!("{r}@{}", &s[..12.min(s.len())]),
        };
        let names: Vec<String> = self.through.iter().map(one).collect();
        if names.is_empty() {
            String::new()
        } else {
            format!(", except {}", names.join(", "))
        }
    }
}

static DRAIN_STATE: Mutex<DrainState> = Mutex::new(DrainState { on: false, since: 0, until: 0, by: None, why: None, through: Vec::new(), started: Vec::new(), through_runs: Vec::new() });

/// A drain in force, as a job it holds shows it (mf-zo62, mf-ivaz).
#[derive(Debug, Clone, PartialEq)]
pub struct Paused {
    pub by: Option<String>,
    /// Why, as its holder said (mf-vkss).
    pub why: Option<String>,
    /// When it came on (unix seconds).
    pub since: Option<i64>,
    /// When its lease ends (unix seconds); None for a drain with no lease.
    pub until: Option<i64>,
    /// The runs it lets through, as (repo, commit).
    pub through: Vec<(String, String)>,
    /// "paused by alex until 17:35 UTC, except run 10234: CI is draining".
    pub said: String,
}

/// "paused by alex until 17:35 UTC: CI is draining" (mf-zo62): a drain's holder and its lease's
/// end, as known.
fn paused_words(by: Option<&str>, until: Option<i64>, except: &str) -> String {
    let by = by.map(|b| format!(" by {b}")).unwrap_or_default();
    let until = until.and_then(|u| chrono::DateTime::from_timestamp(u, 0)).map(|t| format!(" until {}", t.format("%H:%M UTC"))).unwrap_or_else(|| " until the drain is lifted".into());
    format!("paused{by}{until}{except}: CI is draining")
}

/// While CI is draining (mf-zo62): who started the drain (when known), when its lease ends, the
/// runs it lets through (mf-ivaz), in words. None when not draining.
pub fn paused() -> Option<Paused> {
    DRAIN_STATE.lock().unwrap().paused(chrono::Utc::now().timestamp())
}

/// Whether the drain holds `repo`@`sha` back from the spool (mf-ivaz): draining, and not a run
/// it lets through.
pub fn holds_spooled(repo: &str, sha: &str) -> bool {
    let mut st = DRAIN_STATE.lock().unwrap();
    st.active(chrono::Utc::now().timestamp()) && !st.through.iter().any(|(r, s)| r == repo && s == sha)
}

/// The runs a drain in force lets through the spool (mf-ivaz); empty when not draining.
pub fn let_through() -> Vec<(String, String)> {
    let mut st = DRAIN_STATE.lock().unwrap();
    if !st.active(chrono::Utc::now().timestamp()) {
        return vec![];
    }
    st.through.clone()
}

/// Whether the drain holds back the next box of run `run` of `repo` (mf-ivaz: a drain held the
/// jobs of runs already going, and its own deploy's build): only a run neither let through nor
/// going as it came on. A run this process has no flight for (adopted, or done) is not held.
pub fn holds_run(repo: &str, run: u64) -> bool {
    let sha = IN_FLIGHT.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().find(|f| f.repo == repo && matches!(f.stage, Stage::Run(n) if n == run)).map(|f| f.sha.clone());
    let Some(sha) = sha else { return false };
    let mut st = DRAIN_STATE.lock().unwrap();
    st.active(chrono::Utc::now().timestamp()) && st.holds(repo, &sha)
}

/// A let-through run got its number (mf-ivaz): the pause says "except run N" from now on.
fn through_numbered(repo: &str, sha: &str, run: u64) {
    let mut st = DRAIN_STATE.lock().unwrap();
    if st.through.iter().any(|(r, s)| r == repo && s == sha) && !st.through_runs.iter().any(|(r, s, n)| r == repo && s == sha && *n == run) {
        st.through_runs.retain(|(r, s, _)| !(r == repo && s == sha));
        st.through_runs.push((repo.to_string(), sha.to_string(), run));
    }
}

/// Whether CI is draining now, with an expired lease cleared and logged.
pub fn draining() -> bool {
    let mut st = DRAIN_STATE.lock().unwrap();
    st.active(chrono::Utc::now().timestamp())
}

/// A queued drain's turn (mf-ils): workers still take commits spooled up to this id, none after.
/// i64::MAX: none.
pub(crate) static TURN: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(i64::MAX);
/// When its holder last asked for the turn (unix seconds). A turn nobody keeps asking for lapses
/// after TURN_LEASE (mf-ils): a deploy that died or lost mf mid-wait can't hold CI back.
pub(crate) static TURN_SEEN: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
pub const TURN_LEASE: i64 = if cfg!(test) { 3 } else { 120 };
/// When the turn in force was taken (unix seconds), and until when none may be taken again after
/// one hit TURN_MAX (mf-7b2.28): however its holder renews it, a turn holds CI back at most
/// TURN_MAX, and then CI runs freely for TURN_COOLDOWN, whatever waits on it.
pub(crate) static TURN_SINCE: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
pub(crate) static TURN_COOLDOWN_UNTIL: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
pub const TURN_MAX: i64 = if cfg!(test) { 6 } else { 90 * 60 };
pub const TURN_COOLDOWN: i64 = if cfg!(test) { 6 } else { 10 * 60 };

/// The turn in force: i64::MAX when there's none or it lapsed (and then it's dropped).
pub(crate) fn live_turn() -> i64 {
    let t = TURN.load(SeqCst);
    let now = chrono::Utc::now().timestamp();
    if t != i64::MAX && now - TURN_SEEN.load(SeqCst) > TURN_LEASE {
        if TURN.compare_exchange(t, i64::MAX, SeqCst, SeqCst).is_ok() {
            eprintln!("mf ci: a drain in turn lapsed (its holder stopped asking for {TURN_LEASE}s); CI goes on");
        }
        return i64::MAX;
    }
    if t != i64::MAX && now - TURN_SINCE.load(SeqCst) > TURN_MAX {
        if TURN.compare_exchange(t, i64::MAX, SeqCst, SeqCst).is_ok() {
            TURN_COOLDOWN_UNTIL.store(now + TURN_COOLDOWN, SeqCst);
            eprintln!("mf ci: a drain in turn held CI for {TURN_MAX}s, its most: dropped, and none taken for {TURN_COOLDOWN}s");
        }
        return i64::MAX;
    }
    t
}

/// Start or stop draining (no lease); then whether draining, and the (repo, commit) of every run
/// still going. Stopping also drops a queued drain's turn.
pub fn drain(on: Option<bool>) -> (bool, Vec<(String, String)>) {
    drain_with(on, None)
}

/// Start or stop draining, optionally with a lease in seconds (renew by asking again; it clears
/// itself when it runs out); then whether draining, and the (repo, commit) of every run going.
/// Any change of the drain state wakes the lines so the offering loop pauses or resumes.
pub fn drain_with(on: Option<bool>, lease: Option<u64>) -> (bool, Vec<(String, String)>) {
    drain_by(on, lease, None)
}

/// `drain_with`, saying who starts it (mf-zo62): a job it holds says "paused by <by>".
pub fn drain_by(on: Option<bool>, lease: Option<u64>, by: Option<&str>) -> (bool, Vec<(String, String)>) {
    drain_through(on, lease, by, None, None).0
}

/// `drain_by`, naming the runs it lets through (mf-ivaz; None keeps those named before, and a
/// drain that comes on keeps the runs going then as `started`). Also whether the drain's state
/// changed (on, off, or the runs let through), for the audit.
pub fn drain_through(on: Option<bool>, lease: Option<u64>, by: Option<&str>, through: Option<Vec<(String, String)>>, why: Option<&str>) -> ((bool, Vec<(String, String)>), bool) {
    let now = chrono::Utc::now().timestamp();
    let (draining, changed, moved) = {
        let mut st = DRAIN_STATE.lock().unwrap();
        st.active(now);
        let was_on = st.on;
        let was_through = st.through.clone();
        if let Some(on) = on {
            st.set(on, lease, now, by, why);
            if !on {
                TURN.store(i64::MAX, std::sync::atomic::Ordering::SeqCst);
            }
            if on && !was_on {
                st.started = IN_FLIGHT.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().map(|f| (f.repo.clone(), f.sha.clone())).collect();
            }
            if let (true, Some(t)) = (on, through) {
                st.through_runs.retain(|(r, s, _)| t.iter().any(|(tr, ts)| tr == r && ts == s));
                st.through = t;
            }
        }
        let active = st.active(now);
        (active, was_on != st.on, was_on != st.on || was_through != st.through)
    };
    if changed {
        crate::ci_line::kick_all();
    }
    let running = IN_FLIGHT.lock().unwrap().iter().filter(|f| !owes_publish(&f.repo, &f.sha)).map(|f| (f.repo.clone(), f.sha.clone())).collect();
    ((draining, running), moved)
}

/// Drain in turn, as a deploy waits (mf-ils): the commits spooled now still run, in their order;
/// those spooled from now on wait for the restarted server. A turn already taken stays where it
/// is. Returns it.
pub fn drain_in_turn(forge: &Forge) -> anyhow::Result<i64> {
    live_turn();
    let now = chrono::Utc::now().timestamp();
    TURN_SEEN.store(now, SeqCst);
    // Just after a turn hit TURN_MAX, none is taken: CI runs (the waiter keeps waiting, untaken).
    if now < TURN_COOLDOWN_UNTIL.load(SeqCst) {
        return Ok(i64::MAX);
    }
    let last = crate::store::spool_last_id(&crate::store::open(&forge.root.dir)?)?;
    if TURN.compare_exchange(i64::MAX, last, SeqCst, SeqCst).is_ok() {
        TURN_SINCE.store(now, SeqCst);
    }
    Ok(TURN.load(SeqCst))
}

/// A queued drain's turn, and how many commits before it no worker has taken yet; None: no turn.
pub fn turn(forge: &Forge) -> anyhow::Result<Option<(i64, usize)>> {
    let t = live_turn();
    if t == i64::MAX {
        return Ok(None);
    }
    Ok(Some((t, crate::store::spool_unclaimed_upto(&crate::store::open(&forge.root.dir)?, t)?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_a_drain_holds_says_who_paused_ci_and_until_when() {
        // mf-zo62: "paused by X until T", not "queued for room".
        let mut d = DrainState::default();
        d.set(true, Some(600), 1_798_000_000, Some("oval"), None);
        assert_eq!(d.by.as_deref(), Some("oval"));
        assert_eq!(paused_words(d.by.as_deref(), Some(d.until), ""), "paused by oval until 04:36 UTC: CI is draining");
        assert_eq!(paused_words(None, None, ""), "paused until the drain is lifted: CI is draining");
        d.set(true, Some(600), 1_798_000_100, None, None);
        assert_eq!(d.by.as_deref(), Some("oval"), "a renewal that names nobody keeps who started it");
        d.set(false, None, 1_798_000_200, None, None);
        assert_eq!(d.by, None);
    }

    #[test]
    fn a_drain_lets_its_named_runs_and_the_runs_going_as_it_came_on_through() {
        // mf-ivaz (16:34Z): a drain held back the build of the very deploy it was turned on for,
        // and the jobs of runs already going. Only a run neither named nor going is held.
        let mut d = DrainState::default();
        d.set(true, Some(600), 1_798_000_000, Some("oval"), None);
        d.through = vec![("microforge".into(), "deploy1".into())];
        d.started = vec![("microforge".into(), "going1".into())];
        assert!(!d.holds("microforge", "deploy1"), "the deploy's own run goes on");
        assert!(!d.holds("microforge", "going1"), "a run going as the drain came on finishes");
        assert!(d.holds("microforge", "later1"), "any other run waits");
        assert!(d.holds("other", "deploy1"), "a commit of another repo is not the deploy's");
        assert_eq!(d.except_words(), ", except microforge@deploy1");
        d.through_runs.push(("microforge".into(), "deploy1".into(), 10234));
        assert_eq!(paused_words(d.by.as_deref(), Some(d.until), &d.except_words()), "paused by oval until 04:36 UTC, except run 10234: CI is draining");
        d.set(false, None, 1_798_000_100, None, None);
        assert!(d.through.is_empty() && d.started.is_empty() && !d.holds("microforge", "later1"), "off: nothing held, nothing kept");
    }

    #[test]
    fn a_drain_says_since_when_it_came_on_and_a_renewal_keeps_that() {
        // mf-pg06.8: the page's drain sentence.
        let mut d = DrainState::default();
        d.set(true, Some(10), 100, None, None);
        assert_eq!(d.since, 100);
        d.set(true, Some(10), 108, None, None);
        assert_eq!(d.since, 100, "renewed");
        // Lapsed with nobody having looked: the next is a new drain.
        d.set(true, Some(10), 500, None, None);
        assert_eq!(d.since, 500);
        d.set(false, None, 505, None, None);
        d.set(true, None, 900, None, None);
        assert_eq!(d.since, 900);
    }

    #[test]
    fn the_queues_drain_sentence_is_since_the_drain_came_on_and_says_a_lease() {
        // mf-pg06.8: from the drain's own state to the sentence, without the process's one drain.
        use crate::waiting::{Queue, gather::drain_of, queue_wait};
        for (lease, leased) in [(Some(10), true), (None, false)] {
            let mut d = DrainState::default();
            d.set(true, lease, 1_000_000_000, Some("oval"), Some("a deploy"));
            let w = queue_wait(&Queue { drain: d.paused(1_000_000_005).map(drain_of), ..Queue::default() }).unwrap();
            assert_eq!(w.since.as_deref(), Some("2001-09-09T01:46:40Z"));
            assert_eq!(w.text.contains("stops renewing"), leased, "{}", w.text);
            assert!(w.text.starts_with("New jobs are on hold by oval: a deploy."), "{}", w.text);
        }
    }

    #[test]
    fn a_drain_lease_that_is_not_renewed_ends_by_itself() {
        let mut d = DrainState::default();
        d.set(true, Some(10), 100, None, None);
        assert!(d.active(109), "the lease holds while it has time left");
        d.set(true, Some(10), 118, None, None); // renewed
        assert!(d.active(127), "a renewed lease holds to its new end");
        assert!(!d.active(128), "an unrenewed lease ends by itself");
        assert!(!d.on, "and the state is cleared");
        d.set(true, Some(10), 200, None, None);
        d.set(true, None, 200, None, None);
        assert!(d.active(10_000), "a plain drain has no lease and does not lapse");
        d.set(false, None, 10_000, None, None);
        assert!(!d.active(10_000));
    }

    #[test]
    fn a_drain_keeps_why_its_holder_said_through_renewals_and_forgets_it_when_it_ends() {
        // mf-vkss: the queue page says "on hold until 12:16 (alex: wicket deploy)".
        let mut d = DrainState::default();
        d.set(true, Some(600), 100, Some("alex"), Some("wicket deploy"));
        assert_eq!(d.why.as_deref(), Some("wicket deploy"));
        d.set(true, Some(600), 400, Some("alex"), None);
        assert_eq!(d.why.as_deref(), Some("wicket deploy"), "a renewal that says no why keeps it");
        d.set(true, Some(600), 500, Some("alex"), Some("  "));
        assert_eq!(d.why.as_deref(), Some("wicket deploy"), "a blank why is none");
        assert!(!d.active(1_100), "the lease lapsed");
        assert_eq!(d.why, None, "a lapsed drain forgets why");
        d.set(true, None, 2_000, Some("oval"), None);
        assert_eq!(d.why, None, "a new drain doesn't inherit an old why");
        d.set(true, None, 2_000, None, Some("restart"));
        d.set(false, None, 2_100, None, None);
        assert_eq!(d.why, None, "off forgets it");
    }

    /// The turn is process-wide: its tests take turns.
    static TURN_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_turn_holds_ci_at_most_turn_max_however_renewed() {
        let _g = TURN_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        use std::sync::atomic::Ordering::SeqCst;
        let now = chrono::Utc::now().timestamp();
        TURN_COOLDOWN_UNTIL.store(0, SeqCst);
        TURN.store(9, SeqCst);
        TURN_SEEN.store(now, SeqCst); // renewed just now
        TURN_SINCE.store(now - TURN_MAX - 1, SeqCst); // but taken longer ago than its most
        assert_eq!(live_turn(), i64::MAX, "dropped at TURN_MAX though renewed");
        assert!(TURN_COOLDOWN_UNTIL.load(SeqCst) > now, "and a cooldown starts");
        TURN_COOLDOWN_UNTIL.store(0, SeqCst);
    }

    #[test]
    fn a_turn_nobody_asks_for_lapses() {
        let _g = TURN_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        use std::sync::atomic::Ordering::SeqCst;
        let now = chrono::Utc::now().timestamp();
        TURN.store(7, SeqCst);
        TURN_SINCE.store(now, SeqCst);
        TURN_SEEN.store(now, SeqCst);
        assert_eq!(live_turn(), 7, "asked for just now: in force");
        TURN_SEEN.store(now - TURN_LEASE - 1, SeqCst);
        assert_eq!(live_turn(), i64::MAX, "its holder stopped asking: lapsed");
        assert_eq!(TURN.load(SeqCst), i64::MAX, "and dropped");
    }
}
