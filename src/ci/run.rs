//! A run as a record of its jobs' states, moved forward by events (mf-8o9.3.2, research 05 part 3).
//!
//! A run no longer has a thread of its own that loops over its jobs and waits for each to end. It
//! is a [`Machine`] (which jobs have started, which are running) over the run's note (each job's
//! status), and two events move it: a job's box (or process) ending ([`Run::job_ended`], which
//! judges the outcome with the job-result handler, `judge_job`) and a job becoming ready, which is
//! the same step: every event runs [`Machine::advance`], which skips the jobs whose needs failed,
//! starts those whose needs passed, and says when nothing more can happen. The run's verdict is
//! written by whichever event finishes the last job ([`Run::conclude`]).
//!
//! The machine is plain data over a note, so a test drives a whole run with events and no threads,
//! boxes or gateway; the driver around it (`Run`) adds the locks, the note's writes and the threads
//! of jobs that are running.

use super::*;
use crate::ci_publish::{Ready, drop_held, mark_publish_failed, owed_summary, publish_pass};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Weak;

/// What the run's shape says about its jobs: needs, and which wait on what (computed once when the
/// run is planned).
pub(super) struct Shape<'a> {
    pub(super) plan: &'a [PlannedJob],
    /// A publishing job on main builds alongside the run's gating jobs, not after its needs (mf-1l4).
    pub(super) builds_alongside: &'a [bool],
    /// A job that needs a signed publish's package waits for the signed publish to be released.
    pub(super) consumes_signed: &'a [bool],
}

/// What a step may know of the world outside the note.
pub(super) struct Gate<'a> {
    /// Why the run was stopped (a merge queue run's first failure, a cancelled run), once it was.
    pub(super) stopped: Option<String>,
    /// Whether a job here may publish: a run on main, of a commit on main (mf-22u).
    pub(super) may_publish: bool,
    /// Whether the held signed files have gone out (mf-3mx).
    pub(super) released: bool,
    /// Whether job `i`'s signed publisher has been released, for the jobs that consume one.
    pub(super) signed_ready: &'a dyn Fn(usize, &CiNote) -> Ready,
}

/// What a step did, for its caller to act on.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Step {
    /// The jobs it started, in order.
    pub(super) started: Vec<usize>,
    /// Jobs it wanted to start but `start` refused (the process's thread bound): ask again soon.
    pub(super) deferred: bool,
    /// The note changed (a job skipped, the rest left unrun): write it.
    pub(super) dirty: bool,
    /// No job is running and none can start: the run is over, every job has its status.
    pub(super) done: bool,
}

/// Which jobs of a run have started and how many are running.
#[derive(Debug)]
pub(super) struct Machine {
    started: Vec<bool>,
    running: usize,
}

impl Machine {
    pub(super) fn new(jobs: usize) -> Machine {
        Machine { started: vec![false; jobs], running: 0 }
    }

    /// A run a restart resumed (mf-vgm): a job the old server saw end has its verdict on the note
    /// and never starts again (mf-8o9.3.3); only its queued and running jobs are the machine's.
    pub(super) fn resumed(&mut self, n: &CiNote) {
        for (i, j) in n.jobs.iter().enumerate().take(self.started.len()) {
            if !matches!(j.status.as_str(), "queued" | "running") {
                self.started[i] = true;
            }
        }
    }

    /// Something beside the jobs that the run isn't over without: `ended` says it is done.
    pub(super) fn hold(&mut self) {
        self.running += 1;
    }

    /// A job's box (or process) ended: one fewer is running.
    pub(super) fn ended(&mut self) {
        self.running = self.running.saturating_sub(1);
    }

    #[cfg(test)]
    pub(super) fn running(&self) -> usize {
        self.running
    }

    /// One pass over the jobs, in plan order: the same rules the run's own thread applied each time
    /// a job ended, now run on each event. `start(i)` starts job `i` and says whether it could.
    pub(super) fn advance(&mut self, shape: &Shape, n: &mut CiNote, gate: &Gate, start: &mut dyn FnMut(usize) -> bool) -> Step {
        let mut step = Step::default();
        for (i, pj) in shape.plan.iter().enumerate() {
            if self.started[i] {
                continue;
            }
            if n.jobs[i].run.is_some() {
                self.started[i] = true; // passed in an earlier run
                continue;
            }
            if let Some(why) = &gate.stopped {
                n.jobs[i].status = "skipped".into();
                n.jobs[i].summary = Some(pj.summed_up(why.clone()));
                self.started[i] = true;
                step.dirty = true;
                continue;
            }
            let need = |name: &String| n.jobs.iter().find(|r| &r.job == name).map(|r| r.status.clone());
            let states: Vec<(String, Option<String>)> = if shape.builds_alongside[i] { vec![] } else { pj.needs.iter().map(|x| (x.clone(), need(x))).collect() };
            if let Some((x, _)) = states.iter().find(|(_, st)| !matches!(st.as_deref(), Some("pass") | Some("queued") | Some("running"))) {
                n.jobs[i].status = "skipped".into();
                n.jobs[i].summary = Some(pj.summed_up(format!("needs {x}, which did not pass")));
                self.started[i] = true;
                step.dirty = true;
                continue;
            }
            if !states.iter().all(|(_, st)| st.as_deref() == Some("pass")) {
                continue; // waits on a need still queued or running
            }
            if gate.may_publish && shape.consumes_signed[i] && !gate.released {
                match (gate.signed_ready)(i, n) {
                    Ready::Yes => {}
                    Ready::Wait => continue, // waits for the signed package it needs to be released
                    Ready::Unreadable(_) => {
                        step.deferred = true;
                        continue;
                    }
                    Ready::Never(why) => {
                        n.jobs[i].status = "error".into();
                        n.jobs[i].summary = Some(pj.summed_up(why));
                        self.started[i] = true;
                        step.dirty = true;
                        continue;
                    }
                }
            }
            if !start(i) {
                step.deferred = true;
                continue;
            }
            self.started[i] = true;
            self.running += 1;
            step.started.push(i);
        }
        if self.running == 0 && !step.deferred {
            // Nothing running and nothing more can start: a need that never started (e.g. one the
            // plan lacks) leaves its job unrun.
            for i in 0..shape.plan.len() {
                if !self.started[i] {
                    n.jobs[i].status = "skipped".into();
                    n.jobs[i].summary = Some(shape.plan[i].summed_up("its needs never ran".into()));
                    step.dirty = true;
                }
            }
            step.done = true;
        }
        step
    }
}

/// Whether a job of a run of `job` finishes once it runs when a newer main head takes the run over
/// (mf-myo.4): on main, a publishing job, one consuming a signed publish (the deploy), and a runner
/// job (the newer run takes it over, and this run takes that one's outcome: mf-3mx).
fn lets_finish(job: &Job, settings: &Settings, pj: &PlannedJob, consumes_signed: bool) -> bool {
    job.git_ref == MAIN && (pj.publish.is_some() || consumes_signed || settings.profiles.get(&pj.runs_on).is_some_and(|p| p.runner.is_some()))
}

/// A run's whole state behind one lock.
struct State {
    note: CiNote,
    machine: Machine,
    /// The held signed files have gone out (mf-3mx).
    released: bool,
    /// They are going out now, in their own thread.
    releasing: bool,
    /// The run's verdict is being (or has been) written: once.
    concluded: bool,
    /// A job waits for a thread; the ticker asks again.
    deferred: bool,
    /// When the queued note last said its place in line.
    said_at: Option<Instant>,
    /// Jobs started but waiting for the line to let them prepare (mf-8o9.3.2): no thread of theirs,
    /// no checkout; only their place in the line, which a stop gives back.
    waiting: HashMap<usize, Waiting>,
    /// Why the run's publish was given up on (mf-6k3t).
    publish_failed: Option<String>,
    /// Since when a consumer's package couldn't be looked for (mf-hvgm).
    unread_since: Option<Instant>,
}

/// A job that waits in the line to prepare its box.
struct Waiting {
    ticket: ci_spawn::PrepareTicket,
    /// When it started waiting: its duration counts from here.
    queued_at: Instant,
}

/// A run in progress: everything its jobs and its verdict need, shared by the threads of the jobs
/// that are running and by the events that move it.
pub(super) struct Run {
    pub(super) forge: Arc<Forge>,
    pub(super) job: Job,
    pub(super) spool: Option<i64>,
    pub(super) run: u64,
    pub(super) repo: PathBuf,
    pub(super) branch: String,
    pub(super) settings: Settings,
    pub(super) main: Option<String>,
    pub(super) work_dir: PathBuf,
    pub(super) logs: PathBuf,
    pub(super) plan: Vec<PlannedJob>,
    pub(super) may_publish: bool,
    pub(super) builds_alongside: Vec<bool>,
    pub(super) consumes_signed: Vec<bool>,
    pub(super) consumer_publishers: Vec<Vec<usize>>,
    pub(super) signed_consumers: Vec<String>,
    /// Jobs that don't gate the run: continue-on-error ones (mf-pvx.9).
    pub(super) not_gating: Vec<String>,
    pub(super) queue_run: bool,
    pub(super) stop: Arc<std::sync::atomic::AtomicBool>,
    /// What a publishing or deploying job on main watches once it runs (mf-myo.4): a newer main
    /// head taking the run over sets `stop` alone, and such a job already running finishes.
    pub(super) hard_stop: Arc<std::sync::atomic::AtomicBool>,
    /// Main's head took over only the jobs a stop saves (mf-myo.4): the run keeps its own verdict.
    pub(super) handover: Arc<std::sync::atomic::AtomicBool>,
    pub(super) cancelled: Arc<Mutex<Option<String>>>,
    pub(super) resume_boxes: HashMap<String, crate::store::SpawnBox>,
    pub(super) resume_ends: HashMap<String, ci_spawn::BoxEnd>,
    /// Jobs whose adopted box reached its time limit, to run once more as new ones (mf-9sp4).
    again: Mutex<HashMap<usize, ci_spawn::LimitRetry>>,
    pub(super) t0: Instant,
    /// When this run started, in unix milliseconds (mf-v7q1).
    pub(super) started_ms: i64,
    /// Run once the verdict is written and the spool row released (a test holds it there).
    pub(super) after_verdict: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    st: Mutex<State>,
    /// Keeps the run listed for the sweep (`cancel_unneeded`) while it lives.
    live: Mutex<Option<crate::ci_drain::LiveGuard>>,
    /// The run's end: its result, once concluded.
    done: Mutex<Option<Result<()>>>,
    /// Jobs granted their place whose thread the OS refused (mf-w82b): the deferred ticker grants
    /// them again, outside every lock. Apart from `st`, since a grant may come under it.
    regrant: Mutex<Vec<usize>>,
    done_cv: Condvar,
}

/// How a run is started from planning.
pub(super) struct Planned {
    pub(super) forge: Arc<Forge>,
    pub(super) job: Job,
    pub(super) spool: Option<i64>,
    pub(super) run: u64,
    pub(super) repo: PathBuf,
    pub(super) branch: String,
    pub(super) settings: Settings,
    pub(super) main: Option<String>,
    pub(super) work_dir: PathBuf,
    pub(super) logs: PathBuf,
    pub(super) plan: Vec<PlannedJob>,
    pub(super) may_publish: bool,
    pub(super) builds_alongside: Vec<bool>,
    pub(super) consumes_signed: Vec<bool>,
    pub(super) consumer_publishers: Vec<Vec<usize>>,
    pub(super) signed_consumers: Vec<String>,
    pub(super) not_gating: Vec<String>,
    pub(super) queue_run: bool,
    /// The run rebuilds a package a passed commit lost: main's head doesn't take it over.
    pub(super) rebuilds: bool,
    pub(super) resume_boxes: HashMap<String, crate::store::SpawnBox>,
    pub(super) resume_ends: HashMap<String, ci_spawn::BoxEnd>,
    pub(super) cancelled: Option<String>,
    pub(super) t0: Instant,
    pub(super) started_ms: i64,
    pub(super) note: CiNote,
    pub(super) after_verdict: Box<dyn FnOnce() + Send>,
}

/// Runs whose queued note says their place in line: the line's offering loop refreshes them as it
/// walks, so no thread of the run's own does.
static QUEUED: Mutex<Vec<Weak<Run>>> = Mutex::new(Vec::new());
/// Runs with a job that found no thread (the process's bound): the ticker asks them again.
static DEFERRED: Mutex<Deferred> = Mutex::new(Deferred { runs: Vec::new(), ticking: false });

static REFRESH: Mutex<Refresh> = Mutex::new(Refresh { pending: false, running: false });

struct Refresh {
    pending: bool,
    running: bool,
}

struct Deferred {
    runs: Vec<Weak<Run>>,
    ticking: bool,
}

const TICK: Duration = Duration::from_millis(500);

impl Run {
    pub(super) fn new(p: Planned) -> Arc<Run> {
        let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(p.cancelled.is_some()));
        let hard_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // A push's run on main: the jobs it runs (not those kept from an earlier run), for the sweep
        // to stop it once main's head covers them (mf-myo.4).
        let main_jobs: Option<Vec<String>> = (p.job.git_ref == MAIN && p.job.scheduled.is_empty() && !p.rebuilds)
            .then(|| p.plan.iter().zip(&p.note.jobs).filter(|(_, r)| r.run.is_none()).map(|(j, _)| j.id.clone()).collect::<Vec<_>>())
            .filter(|j| !j.is_empty());
        // The jobs a newer main head's stop lets finish once they run.
        let lets_finish: Vec<String> = p
            .plan
            .iter()
            .enumerate()
            .filter(|(i, j)| lets_finish(&p.job, &p.settings, j, p.consumes_signed[*i]))
            .map(|(_, j)| j.id.clone())
            .collect();
        let was_cancelled = p.cancelled.is_some();
        let cancelled: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(p.cancelled));
        let jobs = p.plan.len();
        let mut machine = Machine::new(jobs);
        if !p.resume_boxes.is_empty() || !p.resume_ends.is_empty() || was_cancelled {
            machine.resumed(&p.note);
        }
        let run = Arc::new(Run {
            forge: p.forge,
            job: p.job,
            spool: p.spool,
            run: p.run,
            repo: p.repo,
            branch: p.branch,
            settings: p.settings,
            main: p.main,
            work_dir: p.work_dir,
            logs: p.logs,
            plan: p.plan,
            may_publish: p.may_publish,
            builds_alongside: p.builds_alongside,
            consumes_signed: p.consumes_signed,
            consumer_publishers: p.consumer_publishers,
            signed_consumers: p.signed_consumers,
            not_gating: p.not_gating,
            queue_run: p.queue_run,
            stop: stop_flag,
            hard_stop,
            handover: Arc::default(),
            cancelled,
            resume_boxes: p.resume_boxes,
            resume_ends: p.resume_ends,
            again: Mutex::default(),
            t0: p.t0,
            started_ms: p.started_ms,
            after_verdict: Mutex::new(Some(p.after_verdict)),
            st: Mutex::new(State { note: p.note, machine, released: false, releasing: false, concluded: false, deferred: false, publish_failed: None, unread_since: None, said_at: None, waiting: HashMap::new() }),
            live: Mutex::new(None),
            done: Mutex::new(None),
            regrant: Mutex::new(Vec::new()),
            done_cv: Condvar::new(),
        });
        // Listed while it runs, so the sweep (`cancel_unneeded`) can stop a run nobody needs (mf-b5a):
        // its wake moves the run forward once the stop is set, as a job's end does.
        let weak = Arc::downgrade(&run);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(r) = weak.upgrade() {
                r.event();
            }
        });
        *run.live.lock().unwrap() = Some(crate::ci_drain::LiveRun::add_main(&run.forge.root.dir, &run.job.repo, &run.job.sha, &run.job.git_ref, run.queue_run, &run.stop, &run.hard_stop, main_jobs, lets_finish, &run.handover, &run.cancelled, wake));
        QUEUED.lock().unwrap().push(Arc::downgrade(&run));
        run
    }

    /// The stop job `i` watches once it runs: one `lets_finish` names watches `hard_stop`, so a newer
    /// main head taking the run over lets it finish (mf-myo.4); every other job, `stop`.
    fn box_stop(&self, i: usize) -> &Arc<std::sync::atomic::AtomicBool> {
        if lets_finish(&self.job, &self.settings, &self.plan[i], self.consumes_signed[i]) { &self.hard_stop } else { &self.stop }
    }

    fn stopped_summary(&self) -> String {
        self.cancelled.lock().unwrap().clone().unwrap_or_else(|| ci_spawn::STOPPED.to_string())
    }

    fn write(&self, n: &CiNote) -> Result<()> {
        crate::forge::InProcess::new(&self.forge).post_result(&self.job.repo, n)
    }

    /// Starts the run: its first step. Jobs whose needs are met start now.
    pub(super) fn start(self: &Arc<Run>) {
        // A resumed run may have nothing left to end, and held files still to publish (mf-6k3t).
        let release = self.release_due(&mut self.st.lock().unwrap());
        if let Some(gates) = release {
            self.release(gates);
        }
        self.event();
    }

    /// Something happened (the run starts, a job ended, the run was stopped, a thread is free): move
    /// the run forward, and conclude it if that was the end.
    pub(super) fn event(self: &Arc<Run>) {
        let (done, unrun) = {
            let mut st = self.st.lock().unwrap();
            let done = self.step(&mut st);
            // A stopped run's jobs still waiting for the line end unrun: no thread of theirs notices.
            let unrun: Vec<(usize, Waiting)> = if self.stop.load(SeqCst) { st.waiting.drain().collect() } else { Vec::new() };
            (done, unrun)
        };
        for (i, w) in unrun {
            let Waiting { ticket, queued_at } = w;
            drop(ticket);
            self.end_unrun(i, queued_at);
        }
        // Its jobs whose boxes wait for a turn with no thread end at the line's next walk: now.
        if self.stop.load(SeqCst)
            && let Sandbox::Spawn(r) = &self.settings.sandbox
        {
            crate::ci_line::line_for(&r.gateway).kick();
        }
        if done {
            self.conclude();
        }
    }

    /// One pass of the machine under the lock; true when the run is over and this call is the one
    /// to conclude it.
    fn step(self: &Arc<Run>, st: &mut State) -> bool {
        if st.concluded {
            return false;
        }
        let stopped = self.stop.load(SeqCst).then(|| self.stopped_summary());
        let unread_since = std::cell::Cell::new(st.unread_since);
        let ready = |i: usize, n: &CiNote| match signed_publish_ready(&self.forge, &self.job.repo, &self.job.sha, n, &self.plan, &self.consumer_publishers[i]) {
            // A store fault may pass: asked again for a while, then it is the consumer's error.
            Ready::Unreadable(why) => {
                let since = unread_since.get().unwrap_or_else(Instant::now);
                unread_since.set(Some(since));
                match since.elapsed() < self.forge.store_patience {
                    true => Ready::Unreadable(why),
                    false => Ready::Never(why),
                }
            }
            other => other,
        };
        let gate = Gate { stopped, may_publish: self.may_publish, released: st.released, signed_ready: &ready };
        let shape = Shape { plan: &self.plan, builds_alongside: &self.builds_alongside, consumes_signed: &self.consumes_signed };
        let me = Arc::clone(self);
        let State { note, machine, waiting, .. } = st;
        let mut step = machine.advance(&shape, note, &gate, &mut |i| me.launch(i, waiting));
        st.unread_since = unread_since.get();
        // A job that waits in the line has started, as far as its note goes (the thread of the
        // others says so when it begins).
        for &i in &step.started {
            if self.waits_for_grant(i) {
                note.jobs[i].started = Some(now());
                step.dirty = true;
            }
        }
        if step.dirty
            && let Err(e) = self.write(&st.note)
        {
            eprintln!("mf ci: {}@{}: writing the CI note: {e:#}", self.job.repo, &self.job.sha[..12.min(self.job.sha.len())]);
        }
        if step.deferred && !st.deferred {
            st.deferred = true;
            defer(self);
        } else if !step.deferred {
            st.deferred = false;
        }
        if step.done {
            st.concluded = true;
        }
        step.done
    }

    /// A thread for job `i`, within the process's bound: false (it waits, and is asked again) past it.
    fn launch(self: &Arc<Run>, i: usize, waiting: &mut HashMap<usize, Waiting>) -> bool {
        if self.waits_for_grant(i) {
            // No thread until the line lets the job prepare (its checkout, its payload).
            let me = Arc::clone(self);
            let Sandbox::Spawn(r) = &self.settings.sandbox else { unreachable!("waits_for_grant says a spawn sandbox") };
            let label = (self.job.repo.clone(), self.run, self.plan[i].id.clone());
            let ticket = ci_spawn::ask_to_prepare(&r.gateway, self.job_class(), self.job_age(), label, Box::new(move || me.granted(i)));
            waiting.insert(i, Waiting { ticket, queued_at: Instant::now() });
            return true;
        }
        let Some(slot) = ci_spawn::job_thread() else { return false };
        let run = Arc::clone(self);
        // Without a thread the job waits as for a free one: its slot goes back, and it is asked
        // again (mf-w82b).
        ci_spawn::try_spawn("a job", move || run.job_thread(i, slot, None)).is_ok()
    }

    /// Whether job `i` waits in the line for its turn to prepare, with no thread: a job of a spawn
    /// sandbox's own box (a runner's, an adopted box's and a local process's start at once).
    fn waits_for_grant(&self, i: usize) -> bool {
        let pj = &self.plan[i];
        let new = self.retry_of(i).is_some() || (!self.resume_boxes.contains_key(&pj.id) && !self.resume_ends.contains_key(&pj.id));
        matches!(self.settings.sandbox, Sandbox::Spawn(_)) && self.settings.profiles[&pj.runs_on].runner.is_none() && new
    }

    /// Job `i`'s retry after its adopted box's end, if that is what runs now.
    fn retry_of(&self, i: usize) -> Option<ci_spawn::LimitRetry> {
        self.again.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&i).cloned()
    }

    /// Main's jobs, then a merge queue candidate's, then a branch's get a slot and room first, each
    /// oldest first (mf-126, mf-h19, mf-8o9.1): their place in the line.
    fn job_class(&self) -> u8 {
        if self.job.git_ref == MAIN { 0 } else if self.job.pushed_by == "mf-queue" { 1 } else { ci_spawn::CLASS_BRANCH }
    }

    fn job_age(&self) -> u64 {
        self.spool.map_or(u64::MAX, |s| s.max(0) as u64)
    }

    /// The line lets job `i` prepare: a thread takes it from here (called by whichever thread freed
    /// its place, holding none of the line's locks, so it only starts the thread).
    fn granted(self: &Arc<Run>, i: usize) {
        let slot = ci_spawn::job_thread_granted();
        let run = Arc::clone(self);
        let take = move || {
            let waiting = run.st.lock().unwrap().waiting.remove(&i);
            // Gone: the run was stopped and its event ended the job unrun.
            if let Some(w) = waiting {
                run.job_thread(i, slot, Some(w));
            }
        };
        // Not run here without a thread: a grant can run under this run's own lock (ask_to_prepare
        // from launch). The deferred ticker grants it again, outside every lock (mf-w82b): left
        // alone it would hold its prepare place, and the run would never end.
        if ci_spawn::try_spawn("a granted job", take).is_err() {
            eprintln!("mf ci: {}@{}: run {}'s job {} was granted its place but has no thread: it is granted again shortly", self.job.repo, &self.job.sha[..12.min(self.job.sha.len())], self.run, self.plan[i].id);
            self.regrant.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(i);
            defer(self);
        }
    }

    /// A job that never got its box because its run was stopped meanwhile.
    fn end_unrun(self: &Arc<Run>, i: usize, queued_at: Instant) {
        let (job, run, pj) = (&self.job, self.run, &self.plan[i]);
        let profile = &self.settings.profiles[&pj.runs_on];
        let timeout = match pj.timeout_minutes {
            Some(m) => profile.timeout.min(Duration::from_secs(m * 60)),
            None => profile.timeout,
        };
        let log = log_file(&self.logs, run, Some(&pj.id));
        let stopped_summary = || self.stopped_summary();
        let verdict = judge_job(&JobEnd { forge: &self.forge, job, run, pj, log: &log, timeout, repo: &self.repo, run_started_ms: self.started_ms, queue_run: self.queue_run, stop: &self.stop, stopped_summary: &stopped_summary }, Err(anyhow::anyhow!("{}", ci_spawn::STOPPED)), None);
        self.job_ended(i, verdict, queued_at, None);
    }

    /// A job's box (or process) has started running: the job, and the run with it, turn running.
    pub(super) fn box_started(&self, i: usize) {
        let mut st = self.st.lock().unwrap();
        let st = &mut *st;
        if mark_box_started(&mut st.note, i)
            && let Err(e) = self.write(&st.note)
        {
            eprintln!("mf ci: {}@{}: writing the running note: {e:#}", self.job.repo, &self.job.sha[..12.min(self.job.sha.len())]);
        }
    }

    /// What GitHub, or mf's sending of it there, says of job `i` (mf-91te), on its note. Nothing
    /// once the job has ended.
    fn github_said(&self, i: usize, said: crate::ci_github::Said) {
        let (repo, run, job) = (&self.job.repo, self.run, &self.plan[i].id);
        let mut st = self.st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let n = &mut st.note;
        let heard = hear(n, i, said);
        match heard.clock {
            // Its own box starts its clock.
            Clock::Keep => {}
            Clock::Start => ci_spawn::box_started_for(repo, run, job),
            Clock::Forget => drop(ci_spawn::take_box_started(repo, run, job)),
        }
        if heard.changed
            && let Err(e) = self.write(n)
        {
            eprintln!("mf ci: {repo}@{}: writing what GitHub says of job {job}: {e:#}", &self.job.sha[..12.min(self.job.sha.len())]);
        }
    }

    /// Job `i`'s marker (mf-h97j), empty for none: fresh for each attempt and kept for its end and a
    /// restart's adoption; an adopted box's is the one its old server gave it. Its log is tailed for
    /// marks until its end.
    fn start_marks(self: &Arc<Run>, i: usize, log: &std::path::Path, adopted: bool) -> String {
        let (job, root) = (&self.job, &self.forge.root.dir);
        let mark = if adopted {
            crate::marks::mark_of(root, log).unwrap_or_default()
        } else {
            let m = crate::marks::new_mark();
            match crate::marks::remember(root, log, &m) {
                Ok(()) => m,
                Err(e) => {
                    eprintln!("mf ci: {}@{}: keeping job {}'s MF_MARK: {e:#}; it gets none", job.repo, &job.sha[..12.min(job.sha.len())], self.plan[i].id);
                    String::new()
                }
            }
        };
        if !mark.is_empty() {
            let weak = Arc::downgrade(self);
            crate::marks::watch(log, &mark, Box::new(move |live, tell| match weak.upgrade() {
                Some(r) => r.live(i, live, tell),
                None => false,
            }));
        }
        mark
    }

    /// A running job's marked lines so far (mf-h97j): on its note, and told to the branch's owner
    /// when `tell`. Nothing once the job has ended; false then, so its watch goes.
    fn live(&self, i: usize, live: crate::base::LiveJob, tell: bool) -> bool {
        let note = {
            let mut st = self.st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let n = &mut st.note;
            if !matches!(n.jobs[i].status.as_str(), "queued" | "running") {
                return false;
            }
            n.jobs[i].live = Some(live.clone());
            if let Err(e) = self.write(n) {
                eprintln!("mf ci: {}@{}: writing job {}'s live report: {e:#}", self.job.repo, &self.job.sha[..12.min(self.job.sha.len())], self.plan[i].id);
            }
            n.clone()
        };
        if tell {
            crate::wake::ci_running(&self.forge.root, &self.job.repo, &self.job.git_ref, &note, &self.plan[i].id, &live);
        }
        true
    }

    /// A job's end, judged by the job-result handler: its verdict is on the note, and the run moves
    /// forward.
    fn job_ended(self: &Arc<Run>, i: usize, v: JobVerdict, jt: Instant, box_started: Option<String>) {
        self.keep_job_end(i, v, jt, box_started, |_| {});
    }

    fn keep_job_end(self: &Arc<Run>, i: usize, v: JobVerdict, jt: Instant, box_started: Option<String>, cleanup: impl FnOnce(bool)) {
        let release;
        let written;
        let passed = v.status == "pass";
        {
            let mut st = self.st.lock().unwrap();
            let n = &mut st.note;
            let JobVerdict { status, summary, steps, mf_setup, infra, warnings, facts, cause } = v;
            n.jobs[i].status = status.into();
            n.jobs[i].cause = cause.map(str::to_string);
            n.jobs[i].summary = Some(self.plan[i].summed_up(summary));
            n.jobs[i].steps = steps;
            n.jobs[i].mf_setup = mf_setup.then_some(true);
            n.jobs[i].infra = infra.map(String::from);
            n.jobs[i].warnings = warnings;
            // Its annotations say it now.
            n.jobs[i].live = None;
            let total = jt.elapsed().as_secs();
            let (waited_s, ran_s) = split_seconds(total, n.jobs[i].started.as_deref(), box_started.as_deref());
            n.jobs[i].duration_s = Some(total);
            // A GitHub job mf never saw start: how it split is unknown (mf-91te).
            let unsplit = n.jobs[i].on_github().is_some() && box_started.is_none();
            n.jobs[i].waited_s = (!unsplit).then_some(waited_s);
            n.jobs[i].ran_s = (!unsplit).then_some(ran_s);
            n.jobs[i].cut_off();
            n.jobs[i].box_started = box_started;
            // Where and how it ran (mf-ern9): its tests' time, and the rest of its running time.
            n.jobs[i].node = facts.node;
            n.jobs[i].warm = facts.warm.map(str::to_string);
            n.jobs[i].test_s = facts.test_s;
            n.jobs[i].compile_s = facts.test_s.filter(|_| !unsplit).map(|t| ran_s.saturating_sub(t));
            written = match self.write(n) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("mf ci: {}@{}: writing the CI note for job {}: {e}", self.job.repo, &self.job.sha[..12.min(self.job.sha.len())], self.plan[i].id);
                    false
                }
            };
            st.machine.ended();
            release = self.release_due(&mut st);
        }
        cleanup(written);
        crate::waiting::job_ended(&self.job.repo, self.run, &self.plan[i].id);
        if passed {
            self.record_job_time(i);
        }
        if let Some(gates) = release {
            self.release(gates);
        }
        self.event();
    }

    /// How long job `i`'s pass ran (mf-pg06.8).
    fn record_job_time(&self, i: usize) {
        let pj = &self.plan[i];
        let ran = self.st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).note.jobs[i].ran_s;
        let github = self.settings.profiles.get(&pj.runs_on).is_some_and(|p| p.runner.is_some());
        let Some(ran) = ran else { return };
        if let Err(e) = crate::store::open(&self.forge.root.dir).and_then(|c| crate::store::job_time_add(&c, &self.job.repo, &pj.id, github, ran, chrono::Utc::now().timestamp())) {
            eprintln!("mf ci: {}: recording how long job {} ran: {e:#}", self.job.repo, pj.id);
        }
    }

    /// The note to release the held files by, when they are due and no release has begun.
    fn release_due(&self, st: &mut State) -> Option<CiNote> {
        // Signed files held (mf-3mx) go out once every gating job passed (Wicket, 2026-12-04): a
        // continue-on-error job still running doesn't hold them, unless it is a publisher whose
        // package a job waits for: released without it, that job would start without it (mf-6k3t).
        // One that waits for a release itself holds none.
        let needed_at_work = self.may_publish && self.consumer_publishers.iter().flatten().any(|&i| !self.signed_consumers.contains(&self.plan[i].id) && matches!(st.note.jobs[i].status.as_str(), "queued" | "running"));
        if needed_at_work || st.released || st.releasing || !held_dir(&self.forge, &self.job.repo, &self.job.sha).exists() || !st.note.jobs.iter().filter(|j| !self.not_gating.contains(&j.job) && !(self.may_publish && self.signed_consumers.contains(&j.job))).all(|j| j.status == "pass") {
            return None;
        }
        // The run waits for it, and no consumer starts before `released`.
        st.releasing = true;
        st.machine.hold();
        let mut gates = st.note.clone();
        gates.status = "pass".into();
        Some(gates)
    }

    /// Tries the run's held publishes until each is done or given up on (mf-6k3t), holding no
    /// lock between tries; the run's note says what is owed meanwhile. False when another server
    /// has taken the root.
    fn publish_until_done(&self, gates: &CiNote) -> bool {
        let (name, sha) = (&self.job.repo, &self.job.sha);
        let mut tries = HashMap::new();
        let mut said = false;
        let pass = loop {
            let pass = publish_pass(&self.forge, name, &self.repo, gates, &mut tries);
            if pass.overtaken {
                return false;
            }
            if pass.owed.is_empty() {
                break pass;
            }
            {
                let mut st = self.st.lock().unwrap();
                owed_summary(&mut st.note, &pass.owed);
                st.note.status = "running".into();
                if let Err(e) = self.write(&st.note) {
                    eprintln!("mf ci: {name}@{}: writing that a publish is owed: {e:#}", &sha[..12.min(sha.len())]);
                }
            }
            said = true;
            // A drain waits for no publish: the next server takes it up.
            crate::ci_drain::publish_owed(name, sha, true);
            std::thread::sleep(pass.wait.unwrap_or_default());
        };
        crate::ci_drain::publish_owed(name, sha, false);
        let mut st = self.st.lock().unwrap();
        if said {
            owed_summary(&mut st.note, &[]);
        }
        if !pass.gave_up.is_empty() {
            self.publish_gave_up(&mut st, &pass.gave_up);
        }
        let mut written = true;
        if (said || !pass.gave_up.is_empty())
            && let Err(e) = self.write(&st.note)
        {
            eprintln!("mf ci: {name}@{}: writing what became of its publish: {e:#}", &sha[..12.min(sha.len())]);
            written = false;
        }
        drop(st);
        // The error is written before the files go; unwritten, the run's end drops them.
        if written && !pass.gave_up.is_empty() {
            drop_held(&self.forge, name, sha, self.run, Some(&pass.gave_up), "given up");
        }
        true
    }

    /// Marks the jobs whose publish is given up on as errors. The run is one too, unless each of
    /// them is continue-on-error: then it counts as any failure of such a job does.
    fn publish_gave_up(&self, st: &mut State, jobs: &[(String, String)]) {
        let why = mark_publish_failed(&mut st.note, jobs);
        if jobs.iter().any(|(j, _)| !self.not_gating.contains(j)) {
            st.note.summary = Some(why.clone());
            st.publish_failed = Some(why);
        }
    }

    /// The publishing thread panicked: the jobs whose files are still held are errors, and the
    /// run ends on that, which drops them.
    fn publish_crashed(&self) {
        crate::ci_drain::publish_owed(&self.job.repo, &self.job.sha, false);
        let dir = held_dir(&self.forge, &self.job.repo, &self.job.sha);
        let mut st = self.st.lock().unwrap();
        let held: Vec<(String, String)> = st.note.jobs.iter().filter(|j| dir.join(j.job.replace('/', "__")).exists()).map(|j| (j.job.clone(), "mf failed while publishing it: mf's own log says how".to_string())).collect();
        if held.is_empty() {
            return;
        }
        self.publish_gave_up(&mut st, &held);
        if let Err(e) = self.write(&st.note) {
            eprintln!("mf ci: {}@{}: writing that its publish failed: {e:#}", self.job.repo, &self.job.sha[..12.min(self.job.sha.len())]);
        }
    }

    /// Publishes the held files in a thread of its own, outside the run's lock: a publish that is
    /// tried again takes a minute (mf-6k3t), and the run's other jobs end meanwhile.
    fn release(self: &Arc<Run>, gates: CiNote) {
        let me = Arc::clone(self);
        let go = move || {
            // A panic gives the hold back too, with nothing counted as released (mf-6k3t).
            let released = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| me.publish_until_done(&gates))) {
                // Another server has the root: the run stays as it is, for that one to take up.
                Ok(false) => return,
                Ok(true) => true,
                Err(_) => {
                    me.publish_crashed();
                    false
                }
            };
            {
                let mut st = me.st.lock().unwrap();
                st.releasing = false;
                st.released = released;
                st.machine.ended();
            }
            me.event();
        };
        // Without a thread, here: late, and nothing lost.
        if let Err(go) = ci_spawn::try_spawn("a publish", go) {
            go()
        }
    }

    /// One job's thread, from its start to its verdict.
    fn job_thread(self: Arc<Run>, i: usize, slot: ci_spawn::JobThread, granted: Option<Waiting>) {
        // A panic skips `job_ended`: what was kept of the running job goes all the same.
        let _gone = crate::waiting::GoneOnPanic(self.job.repo.clone(), self.run, self.plan[i].id.clone());
        let thread_slot = slot;
        let (job, run, pj) = (&self.job, self.run, &self.plan[i]);
        let forge: &Forge = &self.forge;
        let (settings, repo, main, work_dir, logs) = (&self.settings, &self.repo, &self.main, &self.work_dir, &self.logs);
        let stop = &self.stop;
        let profile = &settings.profiles[&pj.runs_on];
        let retry = self.retry_of(i);
        let adopted = self.resume_boxes.get(&pj.id).filter(|_| retry.is_none()).cloned();
        let hold_publish = hold_publish(&self.plan, pj);
        // Main's jobs, then a merge queue candidate's, then a branch's get a slot and
        // room first, each oldest first (mf-126, mf-h19, mf-8o9.1): its place in the line.
        ci_spawn::set_job_class(self.job_class());
        ci_spawn::set_job_age(self.job_age());
        // A job the line let prepare keeps its place until its box starts, and its time counts from
        // when it began to wait.
        let queued_at = granted.as_ref().map(|w| w.queued_at);
        let was_granted = granted.is_some();
        if let Some(w) = granted {
            ci_spawn::keep_prepare_ticket(w.ticket);
        }
        // A runner's job (mf-chb.9) runs elsewhere, and a spawn box waits in the line
        // for its turn instead: only a sandbox mf starts the processes of takes a slot.
        let line_slot = (profile.runner.is_none() && !matches!(settings.sandbox, Sandbox::Spawn(_))).then(crate::ci_spawn::take_slot).flatten();
        // Until its box starts, a stop ends it unrun; once it runs, it watches its own stop.
        ci_spawn::set_run_stop(Some(Arc::clone(self.box_stop(i))));
        let timeout = match &adopted {
            Some(b) => Duration::from_secs(b.timeout_s.max(0) as u64),
            None => match pj.timeout_minutes {
                Some(m) => profile.timeout.min(Duration::from_secs(m * 60)),
                None => profile.timeout,
            },
        };
        let (old_started, attempt, note_attempt) = {
            let st = self.st.lock().unwrap();
            (st.note.jobs[i].started.clone(), st.note.jobs[i].attempt.unwrap_or(1), st.note.jobs[i].attempt)
        };
        if adopted.is_none() && !was_granted {
            let mut st = self.st.lock().unwrap();
            let n = &mut st.note;
            // A spawn box's job is running once its box has started, which `box_started` records;
            // until then it waits in the line, queued (mf-8o9.2). Another sandbox starts its process at once.
            if !(matches!(settings.sandbox, Sandbox::Spawn(_)) && profile.runner.is_none()) {
                n.jobs[i].status = "running".into();
                if n.status == "queued" {
                    n.status = "running".into();
                    n.summary = None;
                }
            }
            n.jobs[i].started = Some(now());
            if let Err(e) = self.write(n) {
                eprintln!("mf ci: {}@{}: writing the CI note for job {}: {e}", job.repo, &job.sha[..12.min(job.sha.len())], pj.id);
            }
        }
        // An adopted job's time began with its box in the old server.
        let jt = match &old_started {
            Some(s) if adopted.is_some() => {
                let age = match chrono::DateTime::parse_from_rfc3339(s) {
                    Ok(t) => (chrono::Utc::now().timestamp() - t.timestamp()).max(0) as u64,
                    Err(e) => {
                        eprintln!("mf ci: {}@{}: unreadable job {} start time {s:?}: {e}", job.repo, &job.sha[..12.min(job.sha.len())], pj.id);
                        0
                    }
                };
                Instant::now() - Duration::from_secs(age)
            }
            _ => queued_at.unwrap_or_else(Instant::now),
        };
        let log = match &adopted {
            Some(b) => std::path::PathBuf::from(&b.log),
            None => log_file(logs, run, Some(&pj.id)),
        };
        set_current_job(&job.repo, run, &pj.id);
        crate::waiting::job_starts(&job.repo, run, &pj.id, profile.runner.is_some());
        let mark = self.start_marks(i, &log, adopted.is_some());
        let weak = Arc::downgrade(&self);
        ci_spawn::set_box_hook(Some(Arc::new(move || {
            if let Some(r) = weak.upgrade() {
                r.box_started(i);
            }
        })));
        let ctx = JobCtx { forge, repo_name: &job.repo, run, attempt, may_publish: self.may_publish, hold_publish, repo, sha: &job.sha, git_ref: &job.git_ref, candidate: job.candidate.as_deref(), main: main.as_deref(), work: work_dir, scheduled: !job.scheduled.is_empty(), mark: &mark, queue_run: self.queue_run, retry: retry.as_ref() };
        // An adopted box is watched by its gateway's ticker, as a box this process started is
        // (mf-8o9.3.3): no thread waits for it, and its end comes to `adopted_end`.
        if let (Some(b), Sandbox::Spawn(r)) = (&adopted, &settings.sandbox) {
            clear_current_job();
            ci_spawn::set_box_hook(None);
            ci_spawn::set_run_stop(None);
            if let Some(end) = self.resume_ends.get(&pj.id) {
                // It was already over when this mf took the run on: judged exactly as one that
                // ends while mf is up (`adopted_end` and what it uses).
                self.adopted_end(i, attempt, jt, &log, timeout, b, Ok(end.clone()), Some(thread_slot));
                return;
            }
            let (me, b2, log2) = (Arc::clone(&self), b.clone(), log.clone());
            let done: ci_spawn::BoxDone = Box::new(move |end, slot| me.adopted_end(i, attempt, jt, &log2, timeout, &b2, end, slot));
            // The same stop a box this process starts has (mf-mwwx).
            let stop = Some(Arc::clone(self.box_stop(i)));
            match ci_spawn::Feed::shared(r.feed_port) {
                Ok(feed) => ci_spawn::adopt_parked(r, feed, b, &forge.root.dir, note_attempt, stop, done),
                Err(e) => done(Err(e), Some(thread_slot)),
            }
            return;
        }
        // A granted job's box waits for its turn with no thread: its end comes to `parked_end`.
        let mut park: Option<ParkThen> = was_granted.then(|| {
            let (me, log) = (Arc::clone(&self), log.clone());
            Box::new(move |end: Result<ci_spawn::BoxEnd>, kept: SpawnKept, slot: Option<ci_spawn::JobThread>| me.parked_end(i, attempt, jt, &log, timeout, end, kept, slot)) as ParkThen
        });
        // A job its repo sends to GitHub (mf-200p) runs there, unless GitHub gives no verdict:
        // then here, as planned.
        let on_github = match &adopted {
            None if retry.is_none() => {
                let my_stop = Arc::clone(self.box_stop(i));
                let sandbox = match &settings.sandbox {
                    Sandbox::Spawn(r) => Some(r),
                    _ => None,
                };
                let weak = Arc::downgrade(&self);
                let tell: crate::ci_github::Tell = Arc::new(move |said| {
                    if let Some(r) = weak.upgrade() {
                        r.github_said(i, said);
                    }
                });
                crate::ci_github::try_job(&ctx, pj, &log, timeout, sandbox, self.spool, &move || my_stop.load(SeqCst), &tell)
            }
            _ => None,
        };
        let outcome: Result<(Outcome, Option<String>)> = match (&adopted, &profile.runner) {
            _ if on_github.is_some() => on_github.expect("checked just above").map(|o| (o, None)),
            // A spawn sandbox's adopted box went to the ticker above.
            (Some(_), _) => Err(anyhow::anyhow!("a spawned box was recorded for a server no longer using sandbox = \"spawn\"")),
            (None, Some(_)) => execute_remote(&ctx, pj, &log, &pj.runs_on, profile, timeout).map(|o| (o, None)),
            (None, None) => ci_spawn::with_box_job(&forge.root.dir, &job.repo, &job.git_ref, &job.sha, run, attempt, &pj.id, || {
                // On a spawn sandbox its checkout is made once it is among the line's first jobs, so
                // a flood of waiting runs holds nothing on disk (mf-8o9.3).
                if let Sandbox::Spawn(r) = &settings.sandbox
                    && !was_granted
                    && !ci_spawn::wait_to_prepare(&r.gateway, &|| stop.load(SeqCst))
                {
                    return Err(anyhow::anyhow!("{}", ci_spawn::STOPPED));
                }
                // Its run was stopped as the line let it prepare: it makes no checkout.
                if was_granted && stop.load(SeqCst) {
                    return Err(anyhow::anyhow!("{}", ci_spawn::STOPPED));
                }
                execute(&ctx, pj, &log, &settings.sandbox, profile, timeout, &mut park)
            }),
        };
        // Its box waits for its turn with no thread (mf-8o9.3.2): `parked_end` takes the job from there.
        if was_granted && park.is_none() {
            clear_current_job();
            ci_spawn::set_box_hook(None);
            ci_spawn::set_run_stop(None);
            return;
        }
        ci_spawn::release_prepare();
        // An adopted box's working directory was the old server's tempdir; its files
        // are read now, so it can go as a finished job's does.
        if let Some(b) = &adopted {
            let boxdir = std::path::PathBuf::from(&b.dir);
            if let Some(tmp) = boxdir.parent()
                && tmp.file_name().is_some_and(|n| n.to_string_lossy().starts_with("mf-ci-"))
            {
                remove_dir_best_effort(tmp);
            }
        }
        // When its box started running: kept on the job, no longer live.
        clear_current_job();
        ci_spawn::set_box_hook(None);
        let box_started = match &adopted {
            Some(b) => chrono::DateTime::from_timestamp(b.started, 0).map(|t| t.to_rfc3339()),
            None => take_box_started(&job.repo, run, &pj.id),
        };
        let (outcome, bwrap_hint) = match outcome {
            Ok((outcome, hint)) => (Ok(outcome), hint),
            Err(e) => (Err(e), None),
        };
        let stopped_summary = || self.stopped_summary();
        let verdict = judge_job(&JobEnd { forge, job, run, pj, log: &log, timeout, repo, run_started_ms: self.started_ms, queue_run: self.queue_run, stop: self.box_stop(i), stopped_summary: &stopped_summary }, outcome, bwrap_hint);
        // The verdict's bookkeeping (concluding the run) is not this job's to hold a slot for.
        drop(line_slot);
        drop(thread_slot);
        self.job_ended(i, verdict, jt, box_started);
    }

    /// An adopted box's end (mf-vgm, mf-8o9.3.3), on the short thread its gateway's ticker started:
    /// read as `execute` reads a box's end, judged, and the run moves on. `slot`: that thread's place
    /// under MAX_JOB_THREADS, given back before the run's bookkeeping.
    #[allow(clippy::too_many_arguments)]
    fn adopted_end(self: &Arc<Run>, i: usize, attempt: u32, jt: Instant, log: &std::path::Path, timeout: Duration, b: &crate::store::SpawnBox, end: Result<ci_spawn::BoxEnd>, slot: Option<ci_spawn::JobThread>) {
        let (job, run, pj) = (&self.job, self.run, &self.plan[i]);
        let forge: &Forge = &self.forge;
        let ctx = JobCtx { forge, repo_name: &job.repo, run, attempt, may_publish: self.may_publish, hold_publish: hold_publish(&self.plan, pj), repo: &self.repo, sha: &job.sha, git_ref: &job.git_ref, candidate: job.candidate.as_deref(), main: self.main.as_deref(), work: &self.work_dir, scheduled: !job.scheduled.is_empty(), mark: "", queue_run: self.queue_run, retry: None };
        let publish = pj.publish.as_ref().filter(|_| self.may_publish);
        let (sent, out) = (b.result.as_ref().map(std::path::PathBuf::from), b.out.as_ref().map(std::path::PathBuf::from));
        let mut end = end;
        let lost = match &mut end {
            Ok(end) if b.job_box => ci_spawn::adopted_verdict(&forge.root.dir, log, b, end),
            _ => None,
        };
        if let (Ok(end), Some(first)) = (&end, b.retry_of.as_deref().filter(|n| !n.is_empty())) {
            ci_spawn::limit_retry_ran(&forge.root.dir, log, Some(first), end);
        }
        // Its box reached its time limit: once more, as a new box of this job (mf-9sp4).
        if let Ok(end) = &end
            && b.job_box
            && b.retry_of.is_none()
            && ci_spawn::reached_time_limit(&end.ended)
            && matches!(self.settings.sandbox, Sandbox::Spawn(_))
            && self.settings.profiles[&pj.runs_on].runner.is_none()
            && !self.box_stop(i).load(SeqCst)
        {
            if sent.as_deref().is_some_and(ci_spawn::upload_taken) {
                ci_spawn::append_line(log, ci_spawn::NOT_RETRIED_TAKEN);
            } else {
                drop(slot);
                ci_spawn::append_line(log, &ci_spawn::limit_retry_line(end.node.as_deref(), timeout));
                return self.run_again(i, log, b, ci_spawn::LimitRetry { node: end.node.clone(), infra: None });
            }
        }
        // Its end proved no verdict (mf-ykh7): the job's one retry, if it hasn't had it.
        if let Some(why) = lost
            && let Ok(ended) = &end
            && !self.box_stop(i).load(SeqCst)
        {
            let node = ended.node.clone();
            if b.retry_of.is_none() && matches!(self.settings.sandbox, Sandbox::Spawn(_)) && self.settings.profiles[&pj.runs_on].runner.is_none() {
                drop(slot);
                ci_spawn::append_line(log, &format!("microforge: retried: {why}\n"));
                return self.run_again(i, log, b, ci_spawn::LimitRetry { node, infra: Some(why) });
            }
            end = Err(ci_spawn::infra_after_retry(&why, node));
        }
        let outcome = end.and_then(|end| spawn_box_result(&ctx, pj, log, timeout, publish, sent.as_deref(), out.as_deref(), end));
        #[cfg(test)]
        if std::fs::remove_file(log.with_extension("stop-after-files")).is_ok() {
            // Model a stopped server without letting the subsequent verdict reach disk.
            return;
        }
        // When its box started running, under the old server.
        let box_started = chrono::DateTime::from_timestamp(b.started, 0).map(|t| t.to_rfc3339());
        let stopped_summary = || self.stopped_summary();
        let verdict = judge_job(&JobEnd { forge, job, run, pj, log, timeout, repo: &self.repo, run_started_ms: self.started_ms, queue_run: self.queue_run, stop: self.box_stop(i), stopped_summary: &stopped_summary }, outcome, None);
        // The note commits the verdict. Until it is written, the exit and upload inputs are
        // still needed by a restarted server, even if we already collected or published them.
        drop(slot);
        self.keep_job_end(i, verdict, jt, box_started, |written| {
            if written {
                self.forget_box(b);
                remove_adopted_dir(b);
            }
        });
    }

    /// Job `i`'s one retry after its adopted box reached its time limit (mf-9sp4) or ended with no
    /// verdict (mf-ykh7): it waits in the line as a new job does, for a box of its own.
    fn run_again(self: &Arc<Run>, i: usize, log: &std::path::Path, b: &crate::store::SpawnBox, retry: ci_spawn::LimitRetry) {
        ci_spawn::new_attempt(log);
        remove_adopted_dir(b);
        self.forget_box(b);
        self.again.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(i, retry);
        let mut st = self.st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let st = &mut *st;
        st.note.jobs[i].started = Some(now());
        if let Err(e) = self.write(&st.note) {
            eprintln!("mf ci: {}@{}: writing that job {} runs again: {e:#}", self.job.repo, &self.job.sha[..12.min(self.job.sha.len())], self.plan[i].id);
        }
        // A job that waits for its grant is always taken on.
        self.launch(i, &mut st.waiting);
    }

    fn forget_box(&self, b: &crate::store::SpawnBox) {
        if let Err(e) = crate::store::open(&self.forge.root.dir).and_then(|c| crate::store::spawn_box_remove(&c, &b.secret)) {
            eprintln!("mf ci: forgetting adopted box {}: {e:#}", b.run_id);
        }
    }

    /// A parked job box's end (mf-8o9.3.2), on whichever thread ended it: read as `execute` reads a
    /// box's end, judged, and the run moves on. `slot`: that thread's place under MAX_JOB_THREADS,
    /// given back before the run's bookkeeping, as `job_thread` gives its own (mf-8o9.3.5).
    #[allow(clippy::too_many_arguments)]
    fn parked_end(self: &Arc<Run>, i: usize, attempt: u32, jt: Instant, log: &std::path::Path, timeout: Duration, end: Result<ci_spawn::BoxEnd>, kept: SpawnKept, slot: Option<ci_spawn::JobThread>) {
        let (job, run, pj) = (&self.job, self.run, &self.plan[i]);
        let forge: &Forge = &self.forge;
        let ctx = JobCtx { forge, repo_name: &job.repo, run, attempt, may_publish: self.may_publish, hold_publish: hold_publish(&self.plan, pj), repo: &self.repo, sha: &job.sha, git_ref: &job.git_ref, candidate: job.candidate.as_deref(), main: self.main.as_deref(), work: &self.work_dir, scheduled: !job.scheduled.is_empty(), mark: "", queue_run: self.queue_run, retry: None };
        let publish = pj.publish.as_ref().filter(|_| self.may_publish);
        let replayable = matches!(&end, Ok(end) if matches!(end.ended, ci_spawn::Ended::Exited(_)));
        let outcome = end.and_then(|end| spawn_box_result(&ctx, pj, log, timeout, publish, publish.map(|_| kept.sent.as_path()), Some(&kept.out_tar), end));
        #[cfg(test)]
        if std::fs::remove_file(log.with_extension("stop-after-files")).is_ok() {
            let _ = kept._tmp.keep();
            return;
        }
        let box_started = take_box_started(&job.repo, run, &pj.id);
        let stopped_summary = || self.stopped_summary();
        let verdict = judge_job(&JobEnd { forge, job, run, pj, log, timeout, repo: &self.repo, run_started_ms: self.started_ms, queue_run: self.queue_run, stop: self.box_stop(i), stopped_summary: &stopped_summary }, outcome, None);
        // The verdict's bookkeeping (concluding the run) is not this job's to hold a slot for.
        drop(slot);
        self.keep_job_end(i, verdict, jt, box_started, |written| {
            if replayable && !written {
                // Don't let the TempDir drop the input of an exit that still needs replay.
                let _ = kept._tmp.keep();
            } else if replayable
                && let Err(e) = crate::store::open(&forge.root.dir).and_then(|c| crate::store::spawn_box_forget_ended_in(&c, &kept._tmp.path().join("box")))
            {
                eprintln!("mf ci: forgetting the box of run {run} {}: {e:#}", pj.id);
            }
        });
    }

    /// The run's verdict, once its last job is done: written, the spool row released, and everyone
    /// told. The result goes to whoever waits for it.
    fn conclude(self: &Arc<Run>) {
        let result = self.conclude_inner();
        // No later job of it joins the box line: its --first mark goes (mf-9fz6).
        crate::ci_line::run_ended(&self.job.repo, self.run);
        // No longer listed, queued or live.
        self.live.lock().unwrap().take();
        QUEUED.lock().unwrap().retain(|w| w.upgrade().is_some_and(|r| !Arc::ptr_eq(&r, self)));
        *self.done.lock().unwrap() = Some(result);
        self.done_cv.notify_all();
    }

    /// Waits for the run's verdict: its result. For callers that want a run to block (the worker
    /// pools, tests); a run itself needs no thread to wait.
    pub(super) fn wait(&self) -> Result<()> {
        let mut d = self.done.lock().unwrap();
        loop {
            if let Some(r) = d.take() {
                return r;
            }
            d = self.done_cv.wait(d).unwrap();
        }
    }

    fn conclude_inner(self: &Arc<Run>) -> Result<()> {
        let (forge, job, repo, run, branch, spool) = (&*self.forge, &self.job, &self.repo, self.run, self.branch.as_str(), self.spool);
        let mut note = self.st.lock().unwrap().note.clone();
        // A job marked continue-on-error (mf-pvx.9) keeps its own verdict but doesn't decide the run's.
        // Over every workflow of the commit: a scheduled run keeps jobs its plan doesn't have.
        let allowed = continue_on_error_jobs(repo, &job.sha, &job.git_ref);
        // A job a newer main commit's run took over (mf-chb.9) is pending on it (mf-3mx), unless that
        // run has its verdict already.
        settle_pending(forge, &job.repo, repo, &mut note)?;
        let (status, summary) = verdict(&note, &allowed);
        // A publish given up on (mf-6k3t) is the run's error, whoever else ran its jobs.
        let publish_failed = self.st.lock().unwrap().publish_failed.clone();
        // A run cancelled as unneeded (mf-b5a) is no verdict on its commit: `superseded`.
        // Main's head taking the whole run over (mf-myo.4) leaves it no verdict, even where what it
        // kept passed; taking over only some jobs leaves it the verdict of the rest (its held files
        // are dropped all the same: release_held). A whole run taken over is superseded even if a
        // job slipped in and failed (one starting as the sweep stopped it, or one waiting in the
        // spawn line for its turn): no main_failed notice then, and its held files are dropped.
        let (status, summary) = match self.cancelled.lock().unwrap().clone() {
            _ if publish_failed.is_some() => ("error", publish_failed.unwrap_or_default()),
            Some(_) if self.handover.load(SeqCst) => (status, summary),
            Some(why) if status != "pass" || why.starts_with(MAIN_MOVED_ON) => ("superseded", why),
            _ => (status, summary),
        };
        finish_note(&mut note, self.t0, status, summary.clone());
        // Its one cause, if it didn't pass, decided here and kept with it (mf-pg06.7).
        crate::ci_causes::decide_and_keep(forge, &job.repo, &mut note);
        self.write(&note)?;
        // When this run was first queued, read while its spool row is still there (the release below
        // removes it).
        let queued_at = match status {
            "pass" => match crate::store::open(&forge.root.dir).and_then(|c| crate::store::spool_added(&c, &job.repo, &job.sha)) {
                Ok(added) => added,
                Err(e) => {
                    eprintln!("mf ci: {}@{}: reading when the run was queued: {e:#}", job.repo, &job.sha[..12.min(job.sha.len())]);
                    None
                }
            },
            _ => None,
        };
        // The run has concluded. Let a rerun of this commit be claimed now, not after the bookkeeping
        // below, which another run need not wait for (mf-61h). Its jobs are all done, and its verdict is
        // written, so no second worker can run this commit beside it.
        if let Some(id) = spool {
            spool_finished(forge, id);
        }
        if let Some(after) = self.after_verdict.lock().unwrap().take() {
            after();
        }
        // A passed run's waiting and running times, apart, for the queue page's estimates: waiting is in
        // the queue (from when it was first spooled) and for room (until its first box ran); running is
        // from its first box to its end.
        if status == "pass"
            && let Ok(c) = crate::store::open(&forge.root.dir)
        {
            let t = |s: &str| match chrono::DateTime::parse_from_rfc3339(s) {
                Ok(d) => Some(d.timestamp()),
                Err(e) => {
                    eprintln!("mf ci: {}@{}: unreadable run time {s:?}: {e}", job.repo, &job.sha[..12.min(job.sha.len())]);
                    None
                }
            };
            let (started, end) = (t(&note.started), chrono::Utc::now().timestamp());
            let queued = queued_at.as_deref().and_then(t).or(started);
            let first_box = note.jobs.iter().filter(|j| j.run.is_none()).filter_map(|j| j.box_started.as_deref().and_then(t)).min().or(started);
            if let (Some(q), Some(b)) = (queued, first_box) {
                let kind = match (job.git_ref == MAIN, job.pushed_by == "mf-queue") {
                    (true, _) => crate::store::RUN_MAIN,
                    (false, true) => crate::store::RUN_QUEUE,
                    (false, false) => crate::store::RUN_BRANCH,
                };
                if let Err(e) = crate::store::run_time_add(&c, &job.repo, kind, (b - q).max(0) as u64, (end - b).max(0) as u64, end) {
                    eprintln!("mf ci: {}@{}: recording run timing: {e:#}", job.repo, &job.sha[..12.min(job.sha.len())]);
                }
            }
        }
        concluded(forge, &job.repo, repo, &note);
        // A branch's CI on its issue, when its state changed (mf-pvx.6).
        // Failures on main filed on the repo's Beads, when main's .mf/config.toml asks (mf-pvx.7).
        if job.git_ref == MAIN {
            crate::issues::main_finished(&forge.root, &job.repo, &note);
            // And the merge's queuer, and the repo's main watchers, told (main has no branch owner).
            crate::wake::main_finished(&forge.root, &job.repo, &note);
        }
        if job.git_ref != MAIN {
            crate::issues::ci_finished(&forge.root, &job.repo, &job.git_ref, &note);
            // A reviewer's --when-green request queues the branch now, or lapses (mf-6ub).
            if let Err(e) = crate::merge_queue::when_green_ci(forge, &job.repo, &job.git_ref, &note.sha, &note.status) {
                eprintln!("mf ci: {}@{}: a --when-green request: {e:#}", job.repo, &note.sha[..12.min(note.sha.len())]);
            }
        }

        // A failure on a branch already put up for review needs the owner to know
        // the request is stale; failures on unrequested work are the agent's.
        let ever_requested = match forge.ever_requested(repo, &job.sha) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("mf ci: {}@{}: checking whether review was requested: {e}", job.repo, &job.sha[..12.min(job.sha.len())]);
                false
            }
        };
        if status != "pass" && status != "superseded" && ever_requested {
            let issue = crate::base::issue_of(&job.git_ref);
            crate::notify::send(&forge.root, crate::notify::Event {
                kind: "ci_failed",
                repo: &job.repo,
                git_ref: &job.git_ref,
                issue: issue.as_deref(),
                message: format!("CI {status} on {}/{branch} (run {run}, {summary}), which is up for review", job.repo),
            });
        }
        Ok(())
    }

    /// Says where the run's first job stands in the line, if it is still queued (mf-8o9.2). Called by
    /// the line as its offering loop walks: nothing waits on the run's behalf.
    /// When it said it too recently, how long until it may again: the refresher asks again then, so
    /// a change inside the throttle is not left stale until the line's next event.
    fn refresh_place(&self) -> Option<Duration> {
        let mut st = self.st.lock().unwrap();
        if st.concluded || st.note.status != "queued" {
            return None;
        }
        let say_every = Duration::from_secs(if cfg!(test) { 0 } else { 5 });
        if let Some(t) = st.said_at.filter(|t| t.elapsed() < say_every) {
            return Some(say_every - t.elapsed());
        }
        st.said_at = Some(Instant::now());
        let local = match &self.settings.sandbox {
            Sandbox::Spawn(r) => r.local_node.as_deref(),
            _ => None,
        };
        if say_place(&mut st.note, &self.job.repo, self.run, local)
            && let Err(e) = self.write(&st.note)
        {
            eprintln!("mf ci: {} run {}: writing the queued note: {e:#}", self.job.repo, self.run);
        }
        None
    }
}

/// `why` as one short line: without the address and body an error of GitHub's carries (the job's
/// log has it whole).
fn short_why(why: &str) -> String {
    let line = why.lines().next().unwrap_or_default();
    let end = ["http://", "https://", "{"].iter().filter_map(|m| line.find(m)).min().unwrap_or(line.len());
    let said = line[..end].trim_end_matches([' ', ':']);
    match said.char_indices().nth(80) {
        Some((at, _)) => format!("{}\u{2026}", said[..at].rsplit_once(' ').map_or(&said[..at], |(a, _)| a)),
        None => said.to_string(),
    }
}

/// What `hear` made of a word from GitHub: whether the note changed, and what becomes of the
/// job's clock.
pub(super) struct Heard {
    pub(super) changed: bool,
    pub(super) clock: Clock,
}

#[derive(Debug, PartialEq)]
pub(super) enum Clock {
    Keep,
    /// A GitHub machine has it: it has waited until now.
    Start,
    /// It runs at mf's after all: its own box starts the clock.
    Forget,
}

/// Job `i`'s note, told `said` of it on GitHub (mf-91te). Nothing once the job has ended.
pub(super) fn hear(n: &mut CiNote, i: usize, said: crate::ci_github::Said) -> Heard {
    use crate::ci_github::Said;
    let mut heard = Heard { changed: false, clock: Clock::Keep };
    if !matches!(n.jobs[i].status.as_str(), "queued" | "running") {
        return heard;
    }
    let before = (n.jobs[i].github.clone(), n.jobs[i].status.clone());
    let mut g = before.0.clone().unwrap_or_default();
    let mut started = false;
    match said {
        Said::Sent => {
            g = Default::default();
            // Whatever the summary said of a box's place is not of this job now.
            if n.status == "queued" {
                n.summary = None;
            }
        }
        // The box's result has spoken: no report changes that.
        Said::There { .. } if g.state.as_deref() == Some("done") => return heard,
        Said::There { runs, link, timed } => {
            g.link = link.or(g.link);
            // A job that had a machine doesn't go back to waiting for one.
            if let Some(runs) = runs
                && g.state.as_deref() != Some("running")
            {
                g.state = Some(if runs { "running" } else { "waiting" }.into());
                started = runs;
                if runs && timed {
                    heard.clock = Clock::Start;
                }
            }
        }
        Said::Done { link } => {
            // The result's run, whatever a report named. A report's link of that same run also
            // names the attempt: kept.
            if let Some(link) = link
                && !g.link.as_ref().is_some_and(|said| said.starts_with(&format!("{link}/")))
            {
                g.link = Some(link);
            }
            g.state = Some("done".into());
        }
        Said::Home(why) => {
            // It waits for a box of mf's again.
            if g.state.as_deref() == Some("running") {
                n.jobs[i].status = "queued".into();
            }
            g.state = None;
            g.home = Some(short_why(&why));
            heard.clock = Clock::Forget;
        }
    }
    n.jobs[i].github = Some(g);
    if started {
        mark_box_started(n, i);
    }
    heard.changed = (n.jobs[i].github.clone(), n.jobs[i].status.clone()) != before;
    heard
}

/// The job's box has started: it, and its run, are running (mf-8o9.2). True when the note changed.
pub(super) fn mark_box_started(n: &mut CiNote, i: usize) -> bool {
    if n.jobs[i].status != "queued" || n.jobs[i].run.is_some() {
        return false;
    }
    n.jobs[i].status = "running".into();
    if n.status == "queued" {
        n.status = "running".into();
        n.summary = None;
    }
    true
}

/// While a run is queued, its summary says where its first job stands in the line ("3rd in line:
/// needs 4 CPUs, 4 GB; ...") and the last refusal in words (mf-8o9.2, mf-8h24). True when the note changed.
pub(super) fn say_place(n: &mut CiNote, repo: &str, run: u64, local: Option<&str>) -> bool {
    let Some((place, size, last)) = crate::ci_line::waiting_for(repo, run) else {
        // Out of the line with a spawn wicket answered without a run (mf-hg1.3): that, not the
        // place and refusal from before the ask, which the summary would otherwise keep.
        let Some((said, at)) = crate::ci_line::pending(repo, run) else { return false };
        let text = format!("{said} (asked {})", crate::ci_line::asked_at(at));
        if n.summary.as_deref() == Some(text.as_str()) {
            return false;
        }
        n.summary = Some(text);
        return true;
    };
    let ord = match (place % 100, place % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    };
    let text = match last {
        Some((l, at)) => format!("{place}{ord} in line: {}; {} (asked {})", crate::ci_line::words::needs(&size), crate::ci_line::words::refusal(&l, local).chars().take(300).collect::<String>(), crate::ci_line::asked_at(at)),
        None => format!("{place}{ord} in line: {}", crate::ci_line::words::needs(&size)),
    };
    if n.summary.as_deref() == Some(text.as_str()) {
        return false;
    }
    n.summary = Some(text);
    true
}

/// A run's verdict on its note, with its timings: `t0` is when the run began.
pub(super) fn finish_note(note: &mut CiNote, t0: Instant, status: &str, summary: String) {
    note.status = status.into();
    note.summary = Some(summary);
    let total = t0.elapsed().as_secs();
    // The run's first job box: a kept job's box ran in an earlier run, so it isn't this
    // run's wait. With no box at all, all of its time was waiting.
    let first_box = note.jobs.iter().filter(|j| j.run.is_none()).filter_map(|j| j.box_started.as_deref()).min();
    let (waited_s, ran_s) = split_seconds(total, Some(&note.started), first_box);
    note.duration_s = Some(total);
    note.waited_s = Some(waited_s);
    note.ran_s = Some(ran_s);
}

/// The line has changed (a job joined, a turn was answered): every queued run says its place anew.
/// The line's own threads only flag it: one refresher thread (coalescing, so a burst of changes is one
/// pass) takes the runs' locks and writes the notes, so the line's offering walk never waits on a forge write.
pub(crate) fn refresh_queued() {
    {
        let mut r = REFRESH.lock().unwrap();
        r.pending = true;
        if r.running {
            return;
        }
        r.running = true;
    }
    let refresher = || loop {
        {
            let mut r = REFRESH.lock().unwrap();
            if !r.pending {
                r.running = false;
                return;
            }
            r.pending = false;
        }
        let runs: Vec<Arc<Run>> = QUEUED.lock().unwrap().iter().filter_map(Weak::upgrade).collect();
        let mut again: Option<Duration> = None;
        for r in runs {
            if let Some(w) = r.refresh_place() {
                again = Some(again.map_or(w, |a| a.min(w)));
            }
        }
        // A run that said its place too recently is asked again once it may.
        if let Some(w) = again {
            std::thread::sleep(w);
            REFRESH.lock().unwrap().pending = true;
        }
    };
    // Without a thread the change stays pending, and the next change tries again (mf-w82b).
    if ci_spawn::try_spawn("the queued runs' refresher", refresher).is_err() {
        REFRESH.lock().unwrap().running = false;
    }
}

/// A run's job found no thread: a ticker asks the run again until one is free, instead of a thread
/// of its own that sleeps. One ticker for the process, which ends when nothing is deferred.
fn defer(run: &Arc<Run>) {
    let mut d = DEFERRED.lock().unwrap();
    d.runs.push(Arc::downgrade(run));
    start_deferred_ticker(&mut d);
}

/// Starts the deferred runs' ticker if runs wait and none ticks: the dispatcher calls it on each
/// pass too, so a ticker the OS once refused a thread starts later (mf-w82b).
pub(crate) fn kick_deferred() {
    start_deferred_ticker(&mut DEFERRED.lock().unwrap());
}

fn start_deferred_ticker(d: &mut Deferred) {
    if d.ticking || d.runs.is_empty() {
        return;
    }
    let ticker = || loop {
        std::thread::sleep(TICK);
        let runs: Vec<Arc<Run>> = {
            let mut d = DEFERRED.lock().unwrap();
            let runs: Vec<Arc<Run>> = std::mem::take(&mut d.runs).iter().filter_map(Weak::upgrade).collect();
            if runs.is_empty() {
                d.ticking = false;
                return;
            }
            runs
        };
        for r in runs {
            // Grants whose thread was refused, again, holding no lock (mf-w82b).
            let regrant = std::mem::take(&mut *r.regrant.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
            for i in regrant {
                r.granted(i);
            }
            // A run asks again from its own step, which defers it once more if need be.
            r.st.lock().unwrap().deferred = false;
            r.event();
        }
    };
    // Without a thread, the next defer or the dispatcher's next pass tries again (mf-w82b).
    d.ticking = ci_spawn::try_spawn("the deferred runs' ticker", ticker).is_ok();
}

/// Removes an adopted box's working directory, the old server's tempdir.
fn remove_adopted_dir(b: &crate::store::SpawnBox) {
    if let Some(tmp) = std::path::Path::new(&b.dir).parent()
        && tmp.file_name().is_some_and(|n| n.to_string_lossy().starts_with("mf-ci-"))
    {
        remove_dir_best_effort(tmp);
    }
}

#[cfg(test)]
mod tests;
