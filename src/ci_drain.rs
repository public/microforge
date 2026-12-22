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
    let mut queue_known = true;
    let mut candidates: Vec<(String, String)> = match crate::merge_queue::load(forge) {
        Ok(v) => v.into_iter().filter(|e| e.open() && e.state == "rebased").filter_map(|e| e.sha.map(|s| (e.repo, s))).collect(),
        Err(e) => {
            eprintln!("mf ci: cancelling unneeded runs: reading the merge queue: {e}; leaving every queue run alone");
            queue_known = false;
            vec![]
        }
    };
    // A held queue's run of main alone (mf-zy1d) is the queue's too.
    candidates.extend(crate::merge_queue::hold::checks(forge));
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
        } else if queue {
            if !queue_known || since.elapsed() < CANDIDATE_GRACE || candidates.iter().any(|(r, s)| *r == repo_name && *s == sha) {
                continue;
            }
            format!("superseded: {} is no longer a merge queue candidate", &sha[..12.min(sha.len())])
        } else {
            let Ok(repo) = forge.repo(&repo_name) else { continue };
            // A read that fails is not a branch that moved.
            let Ok(head) = git::resolve(&repo, &git_ref) else { continue };
            if head.as_deref() == Some(sha.as_str()) {
                continue;
            }
            format!("superseded: {} no longer points at {}", git_ref.trim_start_matches("refs/heads/"), &sha[..12.min(sha.len())])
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
#[derive(Debug, Clone, Copy, Default)]
struct DrainState {
    on: bool,
    /// When a leased drain ends (unix seconds); 0 for a plain drain with no lease.
    until: i64,
}

impl DrainState {
    /// Whether draining now; a lease whose time has passed clears itself and says so.
    fn active(&mut self, now: i64) -> bool {
        if !self.on {
            return false;
        }
        if self.until > 0 && now >= self.until {
            self.on = false;
            self.until = 0;
            eprintln!("mf ci: a drain with a lease lapsed (not renewed before it ran out); CI goes on");
            return false;
        }
        true
    }

    fn set(&mut self, on: bool, lease: Option<u64>, now: i64) {
        if on {
            self.on = true;
            let secs = lease.unwrap_or(0).min(i64::MAX as u64 / 2) as i64;
            self.until = if lease.is_some() { now.saturating_add(secs) } else { 0 };
        } else {
            self.on = false;
            self.until = 0;
        }
    }
}

static DRAIN_STATE: Mutex<DrainState> = Mutex::new(DrainState { on: false, until: 0 });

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
    let now = chrono::Utc::now().timestamp();
    let (draining, changed) = {
        let mut st = DRAIN_STATE.lock().unwrap();
        let was_on = st.on;
        st.active(now);
        if let Some(on) = on {
            st.set(on, lease, now);
            if !on {
                TURN.store(i64::MAX, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let active = st.active(now);
        (active, was_on != st.on)
    };
    if changed {
        crate::ci_line::kick_all();
    }
    let running = IN_FLIGHT.lock().unwrap().iter().map(|f| (f.repo.clone(), f.sha.clone())).collect();
    (draining, running)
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
    fn a_drain_lease_that_is_not_renewed_ends_by_itself() {
        let mut d = DrainState::default();
        d.set(true, Some(10), 100);
        assert!(d.active(109), "the lease holds while it has time left");
        d.set(true, Some(10), 118); // renewed
        assert!(d.active(127), "a renewed lease holds to its new end");
        assert!(!d.active(128), "an unrenewed lease ends by itself");
        assert!(!d.on, "and the state is cleared");
        d.set(true, Some(10), 200);
        d.set(true, None, 200);
        assert!(d.active(10_000), "a plain drain has no lease and does not lapse");
        d.set(false, None, 10_000);
        assert!(!d.active(10_000));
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
