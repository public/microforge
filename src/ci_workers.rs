//! The CI worker, and what a restart does with the runs it interrupted (mf-b38.4, split out of
//! ci.rs): the dispatcher taking the spool's commits (mf-8o9.3.4: no pool of workers), which
//! workers are alive, adopting the job boxes that outlived the old process, requeueing or marking
//! the runs a restart stopped, sweeping their directories, and what a deploy may restart over. It
//! runs ci.rs's runs; ci.rs knows nothing of it. It changes with restarts and deploys, not with how
//! a run is planned or a job executed.

use crate::base::{CiNote, JobResult, MAIN};
use crate::ci::{Outcome, Resume, SUPERSEDED, await_remote, concluded, continue_on_error_jobs, resume_run, run_commit, settle_pending, verdict, would_run};
use crate::ci_drain::{IN_FLIGHT, InFlight, Stage, draining, flight_done, live_turn};
use crate::ci::{spool_finished, work_prefix};
use crate::ci_settings::{Sandbox, Settings};
use crate::ci_spawn::{self, me};
use crate::ci_worker::Worker;
use crate::forge::Forge;
use crate::git;
use crate::hooks::Job;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The worker: one dispatcher taking each commit from the spool into a run of its own, up to
/// `MAX_RUNS` at once; `jobs` sets only the slots of the processes mf starts itself
/// (`ci_spawn::set_slots`, mf-8o9.3.4).
pub fn spawn_worker(forge: Arc<Forge>, jobs: usize) {
    crate::ci_spawn::set_slots(jobs);
    // Off the server's own thread, so it listens at once; the dispatcher starts
    // only once the sweep is done, so it takes no job first.
    let since = chrono::Utc::now();
    // This worker's heartbeat (mf-chb.3), first thing, so no recovery takes it for gone.
    let beat = |f: &Forge| crate::store::open(&f.root.dir).and_then(|c| crate::store::worker_beat(&c, me(), crate::serve_lock::holder(), chrono::Utc::now().timestamp()));
    if let Err(e) = beat(&forge) {
        eprintln!("mf ci: worker heartbeat: {e:#}");
    }
    let f = forge.clone();
    let mut memory = crate::memory_log::MemoryLog::default();
    std::thread::spawn(move || loop {
        std::thread::sleep(WORKER_BEAT);
        if let Err(e) = beat(&f) {
            eprintln!("mf ci: worker heartbeat: {e:#}");
        }
        memory.tick();
    });
    // The leader recovers what gone workers left: at start, then whenever one goes stale.
    let f = forge.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(300));
        crate::serve_lock::as_leader(|| {
            let stale = crate::store::open(&f.root.dir).and_then(|c| crate::store::workers(&c)).map(|w| w.iter().any(|w| !worker_alive(w)));
            if stale.unwrap_or(false) {
                recover(&f, since);
            }
        });
    });
    std::thread::spawn(move || {
        // Recovery is the leader's alone (mf-chb.5), and touches only what this worker or a
        // gone one left (mf-chb.3): never a live peer's runs, claims or directories.
        crate::serve_lock::as_leader(|| recover(&forge, since));
        // Then this thread is the dispatcher, in every sandbox (mf-8o9.3.4: no worker pool).
        run_dispatcher(forge, MAX_RUNS, Arc::new(std::sync::atomic::AtomicBool::new(false)), since);
    });
}

/// How often a CI worker beats, and how long without one before it's taken for gone.
pub(crate) const WORKER_BEAT: Duration = Duration::from_secs(10);
pub(crate) const WORKER_STALE: Duration = Duration::from_secs(60);

/// Whether a worker is alive: this one; not one inside an mf serve that no longer holds the
/// data root's serve.lock (only the holder serves, so that server is gone, however fresh its
/// last heartbeat); and one whose heartbeat is fresh.
pub(crate) fn worker_alive(w: &crate::store::Worker) -> bool {
    if w.id == me() {
        return true;
    }
    if let (Some(theirs), Some(mine)) = (w.serve.as_deref(), crate::serve_lock::holder())
        && theirs != mine
    {
        return false;
    }
    chrono::Utc::now().timestamp() - w.beat < WORKER_STALE.as_secs() as i64
}

/// The workers alive now (this one always), and those gone.
pub(crate) fn workers_now(forge: &Forge) -> Result<(Vec<String>, Vec<String>)> {
    let c = crate::store::open(&forge.root.dir)?;
    let (mut alive, mut gone) = (vec![me().to_string()], vec![]);
    for w in crate::store::workers(&c)? {
        if worker_alive(&w) {
            if w.id != me() {
                alive.push(w.id);
            }
        } else {
            gone.push(w.id);
        }
    }
    Ok((alive, gone))
}

/// The live workers (this one included), for the evidence resync's `owner_gone`: same rule as
/// recovery, never a second guess.
pub(crate) fn alive_workers(c: &rusqlite::Connection) -> Result<Vec<String>> {
    let mut alive: Vec<String> = vec![me().to_string()];
    for w in crate::store::workers(c)? {
        if worker_alive(&w) && w.id != me() {
            alive.push(w.id);
        }
    }
    Ok(alive)
}

/// A run whose boxes a restart can adopt: the note the old server left, and the boxes to wait for.
pub(crate) struct BoxAdoption {
    pub(crate) repo: String,
    pub(crate) sha: String,
    pub(crate) resume: Resume,
}

/// Stops a recorded box a restarted mf does not adopt (mf-6ti) by keeping its secret in the job
/// feed with `alive` answering 410 (the box's watchdog ends the job), then forgets its record. The
/// feed keeps the slot until the box posts its exit or `survive_parent`'s hour passes.
pub(crate) fn stop_unadopted_box(feed: &ci_spawn::Feed, c: &rusqlite::Connection, b: &crate::store::SpawnBox) {
    feed.stop_unadopted(
        &b.secret,
        b.tarball.as_ref().map(std::path::PathBuf::from),
        std::path::Path::new(&b.log),
        b.result.as_ref().map(std::path::PathBuf::from),
        b.out.as_ref().map(std::path::PathBuf::from),
    );
    if let Err(e) = crate::store::spawn_box_remove(c, &b.secret) {
        eprintln!("mf ci: forgetting box {} of run {} {}: {e:#}", b.run_id, b.run, b.job);
    }
}

/// Takes over the boxes wicket still runs for jobs the old mf started (mf-vgm): each gets its
/// feed slot again with the secret it knows, its job stays claimed, and a run with at least one
/// running job box is resumed rather than queued again, its jobs still waiting for room started as
/// new. Any recorded box it does not adopt is stopped (mf-6ti). Returns those runs, and the
/// working directories a sweep must leave alone.
pub(crate) fn adopt_boxes(forge: &Forge, alive: &[String]) -> (Vec<BoxAdoption>, Vec<std::path::PathBuf>) {
    let (mut adoptions, mut keep) = (vec![], vec![]);
    let Ok(c) = crate::store::open(&forge.root.dir) else { return (adoptions, keep) };
    let records: Vec<crate::store::SpawnBox> = match crate::store::spawn_boxes(&c) {
        // Only a gone worker's boxes: this server's own are running with their threads.
        Ok(r) => r.into_iter().filter(|b| !alive.contains(&b.worker)).collect(),
        Err(e) => {
            eprintln!("mf ci: reading the boxes a stopped server started: {e:#}");
            return (adoptions, keep);
        }
    };
    if records.is_empty() {
        return (adoptions, keep);
    }
    let kept_ends = match crate::store::spawn_box_ends(&c) {
        Ok(ends) => ends,
        Err(e) => {
            eprintln!("mf ci: reading the exits a stopped server kept: {e:#}");
            return (adoptions, keep);
        }
    };
    let settings = match Settings::load(&forge.root) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mf ci: adopting boxes: server CI config: {e:#}");
            return (adoptions, keep);
        }
    };
    let r = match &settings.sandbox {
        Sandbox::Spawn(r) => r,
        _ => {
            // A config change away from spawn leaves no feed to adopt or stop boxes on: the runs
            // are queued again as any restart's were, and their records go.
            for b in &records {
                if let Err(e) = crate::store::spawn_box_remove(&c, &b.secret) {
                    eprintln!("mf ci: forgetting box {} of run {} {}: {e:#}", b.run_id, b.run, b.job);
                }
            }
            return (adoptions, keep);
        }
    };
    let feed = match ci_spawn::Feed::shared(r.feed_port) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("mf ci: adopting boxes: {e:#}");
            // No feed to answer 410 on: just forget the records, without gateway calls that can't
            // stop anything when the feed itself didn't start.
            for b in &records {
                if let Err(e) = crate::store::spawn_box_remove(&c, &b.secret) {
                    eprintln!("mf ci: forgetting box {} of run {} {}: {e:#}", b.run_id, b.run, b.job);
                }
            }
            return (adoptions, keep);
        }
    };
    if let Err(e) = feed.offer_to_children(&r.gateway) {
        eprintln!("mf ci: offering the job feed to the boxes a stopped server started: {e:#}");
    }
    let children = match if records.iter().all(|b| kept_ends.contains_key(&b.secret)) {
        // With only proved exits, wicket has nothing left to tell us about these attempts.
        Ok(ci_spawn::ChildrenAnswer::default())
    } else {
        children_retrying(r)
    } {
        Ok(a) => a,
        Err(e) => {
            // A fetched box whose run was never learned is the one case the old answer can't
            // settle: wicket didn't say, but stopping it and starting another could put a second
            // box beside a running one (mf-hg1.3 review round 2). Keep it and adopt it by name;
            // the ticker looks its run up once wicket answers. Other records keep the old
            // all-stopped, audited answer (mf-8o9.3.3).
            if records.iter().any(|b| kept_ends.contains_key(&b.secret)) {
                eprintln!("mf ci: couldn't ask wicket for the boxes a stopped server started ({e:#}); using the exits already kept");
                ci_spawn::ChildrenAnswer::default()
            } else if records.iter().any(|b| b.job_box && b.fetched && b.run_id.is_empty() && b.name.is_some()) {
                eprintln!("mf ci: couldn't ask wicket for the boxes a stopped server started ({e:#}); a box recorded before its run was known is kept for adoption by name");
                ci_spawn::ChildrenAnswer::default()
            } else {
                let why = format!("the restarted server couldn't ask wicket which of its boxes still run ({e:#}): they were stopped and the run queued again");
                eprintln!("mf ci: {why}");
                say_unadopted(forge, &records, &why);
                for b in &records {
                    stop_unadopted_box(feed, &c, b);
                }
                return (adoptions, keep);
            }
        }
    };
    // A recorded, fetched job box that children doesn't show running may have ended before this
    // server's run: wicket doesn't list it, and its end is in the held run_finished messages.
    let shows_running = |b: &crate::store::SpawnBox| -> bool {
        if !b.run_id.is_empty() {
            children.running.get(&b.run_id) == Some(&true)
        } else if let Some(name) = &b.name {
            children.named.get(name).is_some_and(|run| children.running.get(run) == Some(&true))
        } else {
            false
        }
    };
    if records.iter().any(|b| b.job_box && b.fetched && !kept_ends.contains_key(&b.secret) && !shows_running(b)) {
        let n = ci_spawn::drain_ended_messages(&r.gateway, "boxes a stopped server left");
        if n > 0 {
            eprintln!("mf ci: read {n} waiting run_finished message(s) for boxes a stopped server left");
        }
    }
    let mut groups: HashMap<(String, String), Vec<crate::store::SpawnBox>> = HashMap::new();
    for b in records {
        groups.entry((b.repo.clone(), b.sha.clone())).or_default().push(b);
    }
    let queue_state = match crate::ci_drain::queue_candidates(forge) {
        Ok(q) => q,
        Err(e) => {
            eprintln!("mf ci: reading the merge queue for unwanted runs: {e}; leaving queue runs alone");
            crate::ci_drain::QueueCandidates { known: false, candidates: vec![] }
        }
    };
    for ((name, sha), boxes) in groups {
        let repo = match forge.repo(&name) {
            Ok(r) => r,
            Err(_) => {
                for b in &boxes {
                    stop_unadopted_box(feed, &c, b);
                }
                continue;
            }
        };
        // A run is queued until its first box starts (mf-8o9.2) and turns running a tick later, so one
        // whose box is already up can still read queued: adoption decides from wicket's answer and
        // the recorded boxes (running_box below), not from the note's word, and a queued run with
        // no running box is stopped and queued again, as before.
        let note = match forge.ci_note(&repo, &sha) {
            Ok(Some(n)) if matches!(n.status.as_str(), "running" | "queued") => n,
            _ => {
                for b in &boxes {
                    stop_unadopted_box(feed, &c, b);
                }
                continue;
            }
        };
        // A record of another run of this commit (a rerun after a crash) is not this run's.
        let mut this_run = vec![];
        for b in boxes {
            if b.run == note.run as i64 {
                this_run.push(b);
            } else {
                stop_unadopted_box(feed, &c, &b);
            }
        }
        let boxes = this_run;
        if boxes.is_empty() {
            continue;
        }
        // A run nobody wants any more (its branch moved on, its queue candidate changed) ends
        // superseded: its boxes are stopped and no job starts a new one. A run cancelled before
        // the restart is already out of the note filter above; one whose note was still running
        // while mf was away is caught here before its box's end could give it a verdict or its job
        // could launch again. A run on main is not decided here: a publishing or deploying job
        // already running finishes, and the live sweep decides what is no longer needed.
        if let Some(why) = unwanted_why(forge, &name, &note, &queue_state) {
            for b in &boxes {
                stop_unadopted_box(feed, &c, b);
            }
            let mut resume_note = note;
            resume_note.worker = Some(me().to_string());
            resume_note.jobs.iter_mut().filter(|j| matches!(j.status.as_str(), "queued" | "running")).for_each(JobResult::cut_off);
            if let Err(e) = crate::forge::InProcess::new(forge).post_result(&name, &resume_note) {
                eprintln!("mf ci: {name}@{sha}: taking over an unwanted run: {e:?}");
                continue;
            }
            let spool = match crate::forge::reassign_claim(forge, &name, &sha, me()) {
                Ok(id) => id,
                Err(e) => {
                    eprintln!("mf ci: {name}@{sha}: keeping an unwanted run's job claimed while it ends: {e:#}");
                    None
                }
            };
            adoptions.push(BoxAdoption { repo: name, sha, resume: Resume { note: resume_note, boxes: HashMap::new(), ends: HashMap::new(), cancelled: Some(why), spool } });
            continue;
        }
        let open: Vec<String> = note.jobs.iter().filter(|j| matches!(j.status.as_str(), "queued" | "running")).map(|j| j.job.clone()).collect();
        // The run a recorded job box is running, when wicket's children name it running. This is
        // only what children prove: an incomplete or failed answer's unknown-run box is settled
        // below against any end already filed for its name before it is allowed to look running.
        let known_running = |b: &crate::store::SpawnBox| -> Option<String> {
            if !b.job_box || !b.fetched || kept_ends.contains_key(&b.secret) {
                return None;
            }
            if !b.run_id.is_empty() {
                return (children.running.get(&b.run_id) == Some(&true)).then(|| b.run_id.clone());
            }
            let name = b.name.as_ref()?;
            let run = children.named.get(name)?;
            (children.running.get(run) == Some(&true)).then(|| run.clone())
        };
        // Ends are judged once per box: reading a run_finished message takes it away. A box
        // children still shows running is left for its watcher to consume the message. Every
        // consumed end is remembered even when it proves no verdict or its files weren't kept:
        // the box is over, so an unknown-run one must not be adopted as running just because
        // children was incomplete or failed (mf-hg1.1 review round 5 A). With a verdict and all
        // files kept it gets that verdict; otherwise the job starts again through the ordinary
        // unadopted path, never as a running box.
        let mut ends_by_box: HashMap<String, (String, ci_spawn::ChildEnd)> = HashMap::new();
        let mut ended_seen = std::collections::HashSet::new();
        // Rows arrive in spawn order. An older attempt's exit cannot decide a job that has
        // since been asked for again, even if wicket cannot currently describe the newer box.
        let current: HashMap<&str, &str> = boxes.iter().filter(|b| b.job_box).map(|b| (b.job.as_str(), b.secret.as_str())).collect();
        for b in &boxes {
            if !b.job_box || !b.fetched || known_running(b).is_some() {
                continue;
            }
            if current.get(b.job.as_str()).copied() != Some(b.secret.as_str()) {
                ended_seen.insert(b.secret.clone());
                continue;
            }
            let kept_files = deliverables_kept(b);
            let named_run = match b.run_id.is_empty() {
                true => b.name.as_ref().and_then(|n| children.named.get(n)).cloned(),
                false => Some(b.run_id.clone()),
            };
            if let Some(&(exit, feed)) = kept_ends.get(&b.secret) {
                ended_seen.insert(b.secret.clone());
                if feed || kept_files {
                    ends_by_box.insert(b.secret.clone(), (b.run_id.clone(), ci_spawn::ChildEnd { exit, node: b.node.clone(), source: ci_spawn::EndSource::Kept }));
                }
                continue;
            }
            if children.complete
                && let Some(run) = &named_run
                && let Some(end) = children.ended.get(run)
            {
                ended_seen.insert(b.secret.clone());
                if kept_files {
                    keep_reported_end(&c, b, run, end);
                    ends_by_box.insert(b.secret.clone(), (run.clone(), end.clone()));
                }
                continue;
            }
            let got = match &named_run {
                Some(run) if !run.is_empty() => ci_spawn::take_ended_message(run).map(|m| (run.clone(), m)),
                _ => b.name.as_ref().and_then(|n| ci_spawn::take_ended_named(n)),
            };
            let Some((run, m)) = got else { continue };
            ended_seen.insert(b.secret.clone());
            if let Some(exit) = ci_spawn::message_verdict(&m) {
                if kept_files {
                    let end = ci_spawn::ChildEnd { exit, node: ci_spawn::message_node(&m), source: ci_spawn::EndSource::Message };
                    keep_reported_end(&c, b, &run, &end);
                    ends_by_box.insert(b.secret.clone(), (run, end));
                }
            } else if let Err(e) = crate::ci_worker::append_log(Path::new(&b.log), format!("microforge: the run_finished message wicket held for run {run} proved no job exit; its job starts again\n").as_bytes()) {
                eprintln!("mf ci: {}: saying its run_finished message proved no verdict: {e:#}", b.log);
            }
        }
        // The run a recorded job box is running: Some("") when the answer is incomplete and a
        // fetched box with an unknown run isn't listed by name (it must still be adopted, not
        // duplicated), None when it isn't running. A filed end for its name (above) settles it as
        // ended, never running. An unfetched box is never adopted: starting it again after
        // stopping it is how a row written before its fetch is retried within the minute.
        let running_box = |b: &crate::store::SpawnBox| -> Option<String> {
            if let Some(run) = known_running(b) {
                return Some(run);
            }
            if !b.job_box || !b.fetched || ended_seen.contains(&b.secret) || !b.run_id.is_empty() {
                return None;
            }
            let name = b.name.as_ref()?;
            if children.named.contains_key(name) {
                return None;
            }
            (!children.complete).then(String::new)
        };
        let running_job = |job: &str| boxes.iter().any(|b| b.job_box && b.job == job && running_box(b).is_some());
        let ended_box = |b: &crate::store::SpawnBox| -> Option<(String, ci_spawn::ChildEnd)> {
            (b.job_box && b.fetched).then(|| ends_by_box.get(&b.secret).cloned()).flatten()
        };
        let ended_job = |job: &str| boxes.iter().any(|b| b.job_box && b.job == job && ended_box(b).is_some());
        // No recorded job box for this job: either it was waiting for room, or the old mf died
        // between wicket answering its spawn and the spawn_boxes record being written. Neither can
        // be adopted; starting it again is no worse than the old whole-run requeue, which did too.
        // A job whose box ended while mf was down with a verdict wicket still reports is resumed,
        // not run again; one whose box ended without a complete verdict starts again in the
        // resumed run (a run is never queued again while one of its boxes runs, mf-8o9.3.3).
        let adoptable = open.iter().any(|job| running_job(job) || ended_job(job));
        if !adoptable {
            // A run with no running box left is queued again as any restart's run was; its boxes
            // are stopped so they don't outlive their feed.
            for b in &boxes {
                stop_unadopted_box(feed, &c, b);
            }
            continue;
        }
        let mut resume_note = note;
        resume_note.worker = Some(me().to_string());
        // Its boxes run, whatever the note said when the old server stopped.
        resume_note.status = "running".into();
        for j in resume_note.jobs.iter_mut().filter(|j| matches!(j.status.as_str(), "queued" | "running")) {
            // An adopted box can't report.
            j.cut_off();
            if running_job(&j.job) || ended_job(&j.job) {
                j.status = "running".into();
            } else {
                // It starts again in the resumed run: queued until its new box runs.
                j.status = "queued".into();
                j.box_started = None;
            }
        }
        if let Err(e) = crate::forge::InProcess::new(forge).post_result(&name, &resume_note) {
            eprintln!("mf ci: {name}@{sha}: taking over its boxes: {e:?}");
            for b in &boxes {
                if ends_by_box.contains_key(&b.secret) {
                    keep.push(std::path::PathBuf::from(&b.dir));
                } else {
                    stop_unadopted_box(feed, &c, b);
                }
            }
            continue;
        }
        let spool = match crate::forge::reassign_claim(forge, &name, &sha, me()) {
            Ok(id) => id,
            Err(e) => {
                eprintln!("mf ci: {name}@{sha}: keeping its job claimed while its box runs: {e:#}");
                None
            }
        };
        let mut adopted = HashMap::new();
        let mut ends = HashMap::new();
        let mut taken = std::collections::HashSet::new();
        // A running box wins over an ended record for the same job, whatever order the rows are
        // in: a newer rerun's box is the one to adopt, not an older ended row.
        for b in &boxes {
            let take = open.iter().any(|job| job == &b.job) && !adopted.contains_key(&b.job);
            if let Some(run) = running_box(b).filter(|_| take) {
                let mut kept = b.clone();
                if !run.is_empty() && kept.run_id != run {
                    kept.run_id = run.clone();
                    if let Err(e) = crate::store::spawn_box_set_run(&c, &b.secret, &run) {
                        eprintln!("mf ci: recording the run of box {} of run {} {}: {e:#}", b.secret, b.run, b.job);
                    }
                }
                keep.push(std::path::PathBuf::from(&b.dir));
                taken.insert(b.secret.clone());
                adopted.insert(b.job.clone(), kept);
            }
        }
        for b in &boxes {
            let take = open.iter().any(|job| job == &b.job) && !adopted.contains_key(&b.job);
            if let Some((run, end)) = ended_box(b).filter(|_| take) {
                let mut kept = b.clone();
                kept.run_id = run.clone();
                let node = end.node.as_deref().unwrap_or("an unknown node");
                let source = match end.source {
                    ci_spawn::EndSource::Children => "wicket's children report",
                    ci_spawn::EndSource::Message => "wicket's held run_finished message",
                    ci_spawn::EndSource::Kept => "the previous server's record",
                };
                if let Err(e) = crate::ci_worker::append_log(
                    std::path::Path::new(&b.log),
                    format!("microforge: its box ended while mf was away (run {run} on {node}): exit {}; its verdict comes from {source}\n", end.exit).as_bytes(),
                ) {
                    eprintln!("mf ci: {}: saying its box ended while mf was away: {e:#}", b.log);
                }
                ci_spawn::forget_ended(&run);
                keep.push(std::path::PathBuf::from(&b.dir));
                ends.insert(b.job.clone(), ci_spawn::BoxEnd { ended: ci_spawn::Ended::Exited(end.exit), fetched: true, node: end.node.clone(), warm: (None, vec![]), publishing: vec![], start: None });
                taken.insert(b.secret.clone());
                adopted.insert(b.job.clone(), kept);
            }
        }
        for b in &boxes {
            // A fetch box, one that ended without a complete verdict, an unfetched one, a duplicate
            // row for a job already adopted, or one for a job no longer open: no job comes back to
            // it.
            if !taken.contains(&b.secret) {
                stop_unadopted_box(feed, &c, b);
            }
        }
        eprintln!("mf ci: {name}@{}: run {} goes on with the box of {}; taken over", &sha[..12.min(sha.len())], resume_note.run, open.join(", "));
        adoptions.push(BoxAdoption { repo: name, sha, resume: Resume { note: resume_note, boxes: adopted, ends, cancelled: None, spool } });
    }
    (adoptions, keep)
}

fn keep_reported_end(c: &rusqlite::Connection, b: &crate::store::SpawnBox, run: &str, end: &ci_spawn::ChildEnd) {
    if let Err(e) = crate::store::spawn_box_end(c, &b.secret, end.exit, end.node.as_deref(), false, Some(run)) {
        eprintln!("mf ci: keeping the exit of box {run} of run {} {}: {e:#}", b.run, b.job);
    }
}

/// Why a run's commit is no longer wanted, using the live sweep's own branch/queue decision. A
/// queue run gets the same grace as in the sweep, measured from the run's start (a just-spooled
/// candidate whose queue entry is still being saved is not called replaced). A run on main is
/// left alone: the live sweep decides it, so a publishing or deploying job already running can
/// finish.
fn unwanted_why(forge: &Forge, repo_name: &str, note: &crate::base::CiNote, queue_state: &crate::ci_drain::QueueCandidates) -> Option<String> {
    if note.git_ref == crate::base::MAIN {
        return None;
    }
    let age = chrono::DateTime::parse_from_rfc3339(&note.started)
        .ok()
        .and_then(|started| chrono::Utc::now().signed_duration_since(started.with_timezone(&chrono::Utc)).to_std().ok())
        .unwrap_or(Duration::ZERO);
    crate::ci_drain::branch_or_queue_unwanted(forge, repo_name, &note.sha, &note.git_ref, note.pushed_by.as_deref() == Some("mf-queue"), age, queue_state)
}

/// Whether the files a job's box uploaded are all on disk now: an upload is renamed into place
/// only after the whole body was written, so a `.part` or a missing file is one mf didn't keep.
pub(crate) fn deliverables_kept(b: &crate::store::SpawnBox) -> bool {
    let result = b.result.as_deref().is_none_or(|p| std::path::Path::new(p).is_file());
    let out = b.out.as_deref().is_none_or(|p| {
        let p = std::path::Path::new(p);
        p.is_file() || p.with_extension("toobig").is_file()
    });
    result && out
}

/// How often, and how far apart, a restart asks wicket which boxes still run before it gives up.
const CHILDREN_TRIES: u32 = 3;
const CHILDREN_BACKOFF: Duration = if cfg!(test) { Duration::from_millis(50) } else { Duration::from_secs(5) };

/// wicket's `children`, asked again after a failure (mf-8o9.3.3): a gateway briefly away must not
/// cost the restart every running box. A gateway without the tool isn't asked again: it says
/// which tools it has instead (mf-eanc), so the restart's log shows what changed.
fn children_retrying(r: &ci_spawn::SpawnRunner) -> Result<ci_spawn::ChildrenAnswer> {
    let mut tries = 0;
    loop {
        tries += 1;
        match ci_spawn::children_state(r) {
            Ok(m) => return Ok(m),
            Err(e) if ci_spawn::unknown_tool(&e) => {
                let has = match ci_spawn::tools(&r.gateway, Duration::from_secs(30)) {
                    Ok(t) if t.is_empty() => "it lists no tools".to_string(),
                    Ok(t) => format!("it offers this box: {}", t.join(", ")),
                    Err(l) => format!("listing its tools failed too: {l:#}"),
                };
                return Err(e.context(format!("wicket's gateway has no `children` tool for mf's box; {has}")));
            }
            Err(e) if tries >= CHILDREN_TRIES => return Err(e.context(format!("asked {tries} times"))),
            Err(e) => {
                eprintln!("mf ci: asking wicket for the boxes a stopped server started (try {tries} of {CHILDREN_TRIES}): {e:#}");
                std::thread::sleep(CHILDREN_BACKOFF * tries);
            }
        }
    }
}

/// Says why a restart adopted none of these boxes: in each run's audit log (`ci_unadopted`) and in
/// each job box's job log.
fn say_unadopted(forge: &Forge, records: &[crate::store::SpawnBox], why: &str) {
    let mf = crate::config::Principal { user: "mf".into(), role: crate::config::Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
    let mut runs: Vec<(&str, &str, i64)> = records.iter().map(|b| (b.repo.as_str(), b.sha.as_str(), b.run)).collect();
    runs.sort();
    runs.dedup();
    for (name, sha, run) in runs {
        match forge.repo(name) {
            Ok(repo) => {
                forge.audit(&repo, &mf, "ci_unadopted", serde_json::json!({ "sha": sha, "run": run, "why": why }));
            }
            Err(e) => eprintln!("mf ci: {name}: auditing its unadopted boxes: {e:?}"),
        }
    }
    for b in records.iter().filter(|b| b.job_box) {
        if let Err(e) = crate::ci_worker::append_log(Path::new(&b.log), format!("microforge: {why}\n").as_bytes()) {
            eprintln!("mf ci: {}: saying why its box wasn't adopted: {e:#}", b.log);
        }
    }
}

/// What gone workers left: their runs marked interrupted, their claims dropped, their jobs'
/// working directories removed; then they're forgotten. Leftovers naming no worker (from an
/// older mf) count as gone when they're older than this server.
/// Recovery's threads (mf-w82b): a refused thread is asked for again for a while, then the work
/// runs on recovery's own thread, which holds no lock (it waits for it rather than lose it).
fn spawn_or_wait(what: &'static str, f: impl FnOnce() + Send + 'static) {
    let mut f = f;
    for _ in 0..if cfg!(test) { 3 } else { 30 } {
        match ci_spawn::try_spawn(what, f) {
            Ok(()) => return,
            Err(back) => f = back,
        }
        std::thread::sleep(Duration::from_millis(if cfg!(test) { 10 } else { 1000 }));
    }
    eprintln!("mf ci: still no thread for {what}: recovery runs it itself");
    f();
}

pub(crate) fn recover(forge: &Arc<Forge>, since: chrono::DateTime<chrono::Utc>) {
    let (alive, gone) = match workers_now(forge) {
        Ok(w) => w,
        Err(e) => return eprintln!("mf ci: recovery: reading the workers: {e:#}"),
    };
    // The boxes wicket still runs are taken over first, so their runs' notes name this worker
    // before `interrupted` looks: it leaves them running, and their claims aren't dropped.
    let (box_adoptions, keep) = adopt_boxes(forge, &alive);
    // The adopted boxes' slots are up before the sweep and before any other recovery work: a box
    // that ends meanwhile posts its status to a feed that knows it (mf-vgm).
    for a in box_adoptions {
        let f = forge.clone();
        #[cfg(test)]
        let busy = crate::testfx::background(&forge.root.dir, "a run whose box the restart adopted");
        spawn_or_wait("a run whose box the restart adopted", move || {
            #[cfg(test)]
            let _busy = busy;
            if let Err(e) = resume_run(&f, &a.repo, &a.sha, a.resume) {
                eprintln!("mf ci: {}@{}: finishing a run whose box the restart adopted: {e:#}", a.repo, &a.sha[..12.min(a.sha.len())]);
            }
        });
    }
    match interrupted(forge, since, &alive) {
        Ok((_, adopted)) => {
            for (name, sha) in adopted {
                let f = forge.clone();
                #[cfg(test)]
                let busy = crate::testfx::background(&forge.root.dir, "an adopted run");
                spawn_or_wait("an adopted run", move || {
                    #[cfg(test)]
                    let _busy = busy;
                    if let Err(e) = adopt(&f, &name, &sha) {
                        eprintln!("mf ci: {name}@{}: finishing an adopted run: {e:#}", &sha[..12.min(sha.len())]);
                    }
                });
            }
        }
        Err(e) => eprintln!("mf ci: marking interrupted runs: {e:#}"),
    }
    publish_held_by_ended_runs(forge);
    // Jobs a gone worker had claimed: their runs are interrupted (marked above).
    match crate::forge::drop_claims_but(forge, &alive) {
        Ok(0) => {}
        Ok(n) => eprintln!("mf ci: dropped {n} job(s) a stopped worker had claimed"),
        Err(e) => eprintln!("mf ci: dropping a stopped worker's claims: {e:#}"),
    }
    // A merge whose server stopped between moving main and queueing main's run (mf-zax0). After
    // the claims are dropped: a main run a gone worker claimed but hadn't numbered (no note yet)
    // left the spool with them, and is queued again here.
    match spool_lost_main_runs(forge) {
        Ok(spooled) => {
            for (name, sha) in spooled {
                eprintln!("mf ci: {name}@{}: main moved to it but its run was never queued (a restart between the two): queued now", &sha[..12.min(sha.len())]);
            }
        }
        Err(e) => eprintln!("mf ci: looking for main heads whose run was never queued: {e:#}"),
    }
    match sweep_work(&forge.root.work_dir(), since, &alive, &keep) {
        Ok(0) => {}
        Ok(n) => eprintln!("mf ci: removed {n} working director(ies) a stopped worker left"),
        Err(e) => eprintln!("mf ci: sweeping old working directories: {e:#}"),
    }
    sweep_tmp(forge, since);
    if let Ok(c) = crate::store::open(&forge.root.dir) {
        for g in &gone {
            if let Err(e) = crate::store::worker_forget(&c, g) {
                eprintln!("mf ci: forgetting stopped worker {g}: {e:#}");
            }
        }
    }
}

/// Held files of runs that have their verdict (mf-6k3t): a restart between a "pass" and its
/// publish (an older main run that took a newer head's outcome) leaves no run to publish them.
/// Each commit on a thread of its own: a slow or failing publish holds nothing else up. A run
/// still queued, running or pending releases its own.
pub(crate) fn publish_held_by_ended_runs(forge: &Arc<Forge>) {
    for name in forge.live_repos().unwrap_or_default() {
        let Ok(entries) = std::fs::read_dir(forge.root.dir.join("publish-held").join(&name)) else { continue };
        let Ok(repo) = forge.repo(&name) else { continue };
        for e in entries.flatten() {
            let sha = e.file_name().to_string_lossy().into_owned();
            // Being published now.
            if crate::ci_publish::being_published(forge, &name, &sha) {
                continue;
            }
            let note = match forge.ci_note(&repo, &sha) {
                Ok(Some(n)) if !matches!(n.status.as_str(), "queued" | "running" | "pending") => n,
                Ok(_) => continue,
                Err(e) => {
                    eprintln!("mf ci: {name}@{sha}: reading the CI note for its held publish: {e:?}");
                    continue;
                }
            };
            #[cfg(test)]
            let busy = crate::testfx::background(&forge.root.dir, "a held publish");
            let (forge, name, repo) = (forge.clone(), name.clone(), repo.clone());
            spawn_or_wait("a held publish", move || {
                #[cfg(test)]
                let _busy = busy;
                crate::ci_publish::release_held(&forge, &name, &repo, &note);
                crate::wake::coordinator::settled(&forge.root, &name, &note);
            });
        }
    }
}

/// Removes the temporary files a dead mf left in `work/` (lfs::sweep_tmp, mf-6om1), saying how
/// many and how big. The leader's, at start and after each run: a crash or a restart mid-upload
/// leaves one at its object's whole size.
pub(crate) fn sweep_tmp(forge: &Forge, since: chrono::DateTime<chrono::Utc>) {
    match crate::lfs::sweep_tmp(&forge.root.work_dir(), std::time::SystemTime::from(since), std::time::SystemTime::now()) {
        Ok((0, _)) => {}
        Ok((n, bytes)) => eprintln!("mf: removed {n} temporary file(s) a stopped mf left in work/ ({} MiB)", bytes >> 20),
        Err(e) => eprintln!("mf: sweeping work/'s temporary files: {e:#}"),
    }
}

/// Main's head whose run was lost (mf-zax0): `Forge::merge` moves main, records main before it
/// (`refs/mf/base/<sha>`), archives the branch, audits the merge, then spools main's run; mf has
/// no graceful shutdown, so a server stopped anywhere after main moved left main's own jobs (its
/// build, its publish) never run. A main head mf merged is one with that base ref (only
/// `Forge::merge` writes it, right after moving main: a direct push has none) or the audit log's
/// last merge. With no CI note of main's own (one from its queue candidate's run doesn't count),
/// no run in the spool and jobs to run, main's run is spooled, as the merge would have: by its
/// merger when the audit names it, else as "mf". Under the forge's write lock, which a merge
/// holds until it has spooled, so a live server's recovery pass can't spool it a second time.
/// What stays open is the base ref's one update-ref after main moves. Returns the (repo, sha)
/// spooled.
pub(crate) fn spool_lost_main_runs(forge: &Forge) -> Result<Vec<(String, String)>> {
    let c = crate::store::open(&forge.root.dir)?;
    let mut spooled = vec![];
    for name in forge.live_repos().map_err(|e| anyhow::anyhow!("{e:?}"))? {
        let Ok(repo) = forge.repo(&name) else { continue };
        let _g = forge.write.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(main) = crate::git::resolve(&repo, MAIN)? else { continue };
        if forge.ci_note(&repo, &main).map_err(|e| anyhow::anyhow!("{e:?}"))?.is_some_and(|n| n.sha == main && n.git_ref == MAIN) || crate::store::spool_holds(&c, &name, &main)? {
            continue;
        }
        // Only a commit mf merged: an imported or a new repo's main runs CI when asked (mf ci run).
        let log = match crate::audit_map::read_saying(&repo, "ci") {
            Ok(l) => l.text,
            Err(e) => {
                eprintln!("mf ci: {name}: reading its audit log for main's last merge: {e:#}");
                String::new()
            }
        };
        let merge = log.lines().rev().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).find(|v| v["event"] == "merge").filter(|m| m["sha"].as_str() == Some(main.as_str()));
        // Stopped after main moved but before the audit's merge landed: the base ref says mf merged it.
        let based = crate::git::resolve(&repo, &crate::ci_publish::base_ref(&main))?.is_some();
        if merge.is_none() && !based {
            continue;
        }
        let job = Job {
            repo: name.clone(),
            git_ref: MAIN.into(),
            sha: main.clone(),
            pushed_by: merge.as_ref().and_then(|m| m["actor"].as_str()).unwrap_or("mf").to_string(),
            on_behalf_of: merge.as_ref().and_then(|m| m["on_behalf_of"].as_str()).map(str::to_string),
            scheduled: vec![],
            candidate: None,
        };
        // A main whose plan runs nothing (its jobs all passed as the candidate) is no run lost: not
        // spooled again on every recovery pass, nor said to be.
        if !crate::ci::would_run(forge, &job) {
            continue;
        }
        crate::hooks::spool_job(&forge.root.dir, &job)?;
        spooled.push((name, main));
    }
    Ok(spooled)
}

/// Whether a leftover's owner is gone: a worker not alive, or none named (an older mf's) and
/// the leftover older than this server.
pub(crate) fn owner_gone(owner: Option<&str>, before_since: bool, alive: &[String]) -> bool {
    match owner {
        Some(w) => !alive.iter().any(|a| a == w),
        None => before_since,
    }
}

/// Remove the jobs' working directories made before `since` (this server's
/// start): their jobs died with the server that made them. Returns how many.
pub fn sweep_work(dir: &Path, since: chrono::DateTime<chrono::Utc>, alive: &[String], keep: &[std::path::PathBuf]) -> Result<usize> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Ok(0) };
    let since = std::time::SystemTime::from(since);
    let prefixes: Vec<String> = alive.iter().map(|a| work_prefix(a)).collect();
    let mut n = 0;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with("mf-ci-") || prefixes.iter().any(|p| name.starts_with(p.as_str())) {
            continue;
        }
        // An adopted box's directory is still its job's (mf-vgm), though the worker that made it
        // is gone.
        if keep.iter().any(|k| k.starts_with(e.path())) {
            continue;
        }
        // A worker-named directory whose worker isn't alive goes; an unnamed one (an older
        // mf's) only if it's older than this server.
        let named = name.strip_prefix("mf-ci-").is_some_and(|r| r.split('-').next().is_some_and(|w| w.contains('_')));
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < since);
        if named || old {
            std::fs::remove_dir_all(e.path()).with_context(|| format!("removing {}", e.path().display()))?;
            n += 1;
        }
    }
    Ok(n)
}

/// The most runs in flight at once (mf-8o9.3): a sanity bound far above real load, said in the log
/// when it is hit.
pub(crate) const MAX_RUNS: usize = 256;

const SWEEP_EVERY: Duration = if cfg!(test) { Duration::from_millis(200) } else { Duration::from_secs(30) };

/// Takes commits from the spool, each into a thread of its own, up to `max` runs at once, until `stop`.
/// It is how every sandbox takes runs (mf-8o9.3.4: the worker pool, `[ci] jobs` x 2 threads that
/// each ran one commit, and its `start_workers` are gone). A run's jobs wait for what bounds them:
/// a spawn box in its gateway's line, a process mf starts itself (bwrap, none, wicket run) for one
/// of the `[ci] jobs` slots (`ci_spawn::take_slot`, in the line's order).
pub(crate) fn run_dispatcher(forge: Arc<Forge>, max: usize, stop: Arc<std::sync::atomic::AtomicBool>, since: chrono::DateTime<chrono::Utc>) {
    let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut said = false;
    let mut swept = Instant::now();
    while !stop.load(std::sync::atomic::Ordering::SeqCst) {
        // A deferred runs' ticker the OS once refused a thread starts now (mf-w82b).
        crate::ci::kick_deferred();
        ci_spawn::kick_tickers();
        // The later tries of a passed run's publish (mf-6k3t).
        if swept.elapsed() >= SWEEP_EVERY {
            swept = Instant::now();
            // A test's process is never the leader.
            if cfg!(test) {
                publish_held_by_ended_runs(&forge);
            } else {
                crate::serve_lock::as_leader(|| publish_held_by_ended_runs(&forge));
            }
        }
        if live.load(std::sync::atomic::Ordering::SeqCst) >= max {
            if !std::mem::replace(&mut said, true) {
                eprintln!("mf ci: {max} runs are in flight: the rest wait in the spool (mf-8o9.3's sanity bound)");
            }
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        said = false;
        match take(&forge) {
            Ok(Some((id, job))) => {
                live.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (f, l) = (forge.clone(), live.clone());
                let run = move || {
                    run_taken(&f, &job, id);
                    // What a dead mf left in work/ goes after each run too, not only at start: the
                    // start's sweep leaves what was under an hour old then (mf-6om1).
                    crate::serve_lock::as_leader(|| sweep_tmp(&f, since));
                    // Still running until here, for a drain or a deploy: what follows the verdict is
                    // lost if mf restarts in the middle of it.
                    flight_done(id);
                    l.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                };
                // Without a thread its claim goes back, and it is taken again (mf-w82b).
                if ci_spawn::try_spawn("a run", run).is_err() {
                    live.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    if let Err(e) = crate::store::open(&forge.root.dir).and_then(|c| crate::store::spool_unclaim(&c, id)) {
                        eprintln!("mf ci: giving back spool row {id}'s claim: {e:#}");
                    }
                    flight_done(id);
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(300)),
            Err(e) => {
                eprintln!("mf ci: {e:#}");
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

/// Runs spool row `id`'s commit, then lets the row go; a run that ended in an error is seen to
/// (`after_failed_run`) first.
pub(crate) fn run_taken(forge: &Arc<Forge>, job: &Job, id: i64) {
    if let Err(e) = run_commit(forge, job, Some(id)) {
        eprintln!("mf ci: {}@{}: {e:#}", job.repo, &job.sha[..12.min(job.sha.len())]);
        after_failed_run(forge, job, id, &e);
    }
    spool_finished(forge, id);
}

/// How many times a run that ended in an error of mf's own goes back in the spool before its note
/// is marked with that error instead (mf-my3c).
pub(crate) const PUT_BACK_MAX: i64 = 2;

/// A run whose thread ended in an error with no verdict written (mf-my3c, 2026-12-21: a stale lock
/// on wicket's CI notes failed every note write; each run's thread errored, its spool row was
/// deleted and its note said "queued" for good, so nothing ever ran it again). Its spool row goes
/// back, at the back of the spool, up to PUT_BACK_MAX times; after that its note says the error, so
/// its owner hears of it and `mf ci run` reruns it, and if even that can't be written the row goes
/// back regardless, so a run is never left "queued" with no row. Whether it wrote its verdict is
/// decided by its own run number: the commit's older verdict (a rerun, main after a merge) is not
/// this run's.
pub(crate) fn after_failed_run(forge: &Forge, job: &Job, id: i64, err: &anyhow::Error) {
    let short = &job.sha[..12.min(job.sha.len())];
    let this = crate::ci_drain::flight_run(id);
    let repo = forge.repo(&job.repo).ok();
    let note = repo.as_ref().and_then(|r| forge.ci_note(r, &job.sha).ok().flatten()).filter(|n| n.sha == job.sha);
    let unfinished = |n: &CiNote| matches!(n.status.as_str(), "queued" | "running" | "pending");
    if note.as_ref().is_some_and(|n| Some(n.run) == this && !unfinished(n)) {
        return;
    }
    let put_back = |capped: bool| -> Result<Option<i64>> {
        let c = crate::store::open(&forge.root.dir)?;
        match crate::store::spool_failures(&c, id)? {
            Some(n) if !capped || n < PUT_BACK_MAX => crate::store::spool_put_back(&c, id),
            _ => Ok(None),
        }
    };
    match put_back(true) {
        Ok(Some(n)) => return eprintln!("mf ci: {}@{short}: its run ended in an error of mf's own ({err:#}); put back in the spool ({} of {PUT_BACK_MAX} times), taken again in {} s", job.repo, n + 1, crate::store::put_back_delay(n)),
        Ok(None) => {}
        Err(e) => eprintln!("mf ci: {}@{short}: putting its run back in the spool: {e:#}", job.repo),
    }
    // Put back as often as it may be: its note says why, if it is left saying queued or running.
    let (Some(repo), Some(mut n)) = (repo, note.filter(|n| unfinished(n))) else {
        return eprintln!("mf ci: {}@{short}: its run ended in an error of mf's own ({err:#}), put back {PUT_BACK_MAX} times already: given up (mf ci run reruns it)", job.repo);
    };
    let (why, was) = (format!("mf couldn't run this: {err:#} (mf ci run reruns it)"), n.status.clone());
    for j in n.jobs.iter_mut().filter(|j| j.status == "queued" || j.status == "running") {
        j.cut_off();
        j.status = "error".into();
        j.summary = Some(why.clone());
        j.mf_setup = Some(true);
        j.cause = Some(crate::ci_causes::SETUP.into());
    }
    n.status = "error".into();
    n.summary = Some(why);
    crate::ci_causes::decide_and_keep(forge, &job.repo, &mut n);
    match crate::forge::InProcess::new(forge).post_result(&job.repo, &n) {
        Ok(()) => concluded(forge, &job.repo, &repo, &n),
        // Never a "queued" note with no row: back in the spool, whatever the count.
        Err(e) => match put_back(false) {
            Ok(back) => eprintln!("mf ci: {}@{short}: run {} still says {was} and its note can't be written ({e:#}): put back in the spool again, taken again in {} s (/api/ci/drain lists it under held)", job.repo, n.run, crate::store::put_back_delay(back.unwrap_or(0))),
            Err(x) => eprintln!("mf ci: {}@{short}: run {} still says {was}, its note can't be written ({e:#}) and it can't go back in the spool ({x:#}): a restart queues it again", job.repo, n.run),
        },
    }
}

/// What a run the server stopped mid-way says, once the next server finds it.
pub const INTERRUPTED: &str = "interrupted: the server stopped during this run (mf ci run reruns it)";

/// A run the server stopped during, queued again by the restarted server (mf-26g).
pub const REQUEUED: &str = "the server stopped during this run: it runs again";

/// How many times a job may be cut off by a restart and queued again (mf-26g): a job that itself
/// brings the server down ends as an error, not in a loop.
pub(crate) const REQUEUE_MAX: u32 = 3;

/// How many restarts may put back a run that never got a box (mf-w82b): one that is cut off each
/// time before its box starts may be what stops the server, and REQUEUE_MAX, which counts only
/// started boxes, never ends it (2026-12-21: a restart loop, the same runs requeued each start).
pub(crate) const NEVER_STARTED_MAX: i64 = 3;

/// A restart this soon after a run was taken counts toward NEVER_STARTED_MAX (mf-w82b): a loop
/// restarts within seconds, a deploy minutes or hours apart.
pub(crate) const QUICK_CUT: Duration = Duration::from_secs(300);

/// What such a run says once it ends.
pub(crate) fn restarts_before_a_box() -> String {
    format!("not run: the server stopped {NEVER_STARTED_MAX} times within minutes of taking this run, before its box started (it may be what stopped it); mf ci run reruns it")
}

/// At startup, before the worker takes a job: a note still `queued` or
/// `running` belongs to a run the previous server never finished (it was
/// stopped or restarted mid-job), since one worker runs one run at a time and
/// this one hasn't started. Each such note becomes an `error`, its unfinished
/// jobs too, so the gate says why and `mf ci run` may queue it again. Jobs
/// that passed stay passed. Only notes started before `since` (this worker's
/// start) are marked: one started later is another live server's, should two
/// ever share a data root. Returns how many notes it marked.
pub fn interrupted(forge: &Forge, since: chrono::DateTime<chrono::Utc>, alive: &[String]) -> Result<(usize, Vec<(String, String)>)> {
    let mut n = 0;
    let mut adopted = vec![];
    for name in forge.live_repos().map_err(|e| anyhow::anyhow!("{e:?}"))? {
        // One repo, or one run, that can't be recovered doesn't stop the others' (mf-kf7v).
        let repo = match forge.repo(&name) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("mf ci: recovery: repo {name}: {e:?}; its runs are left as they are, the other repos' are recovered");
                continue;
            }
        };
        let shas = match git::note_list(&repo, crate::base::CI_NOTES) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("mf ci: recovery: reading {name}'s CI notes: {e:#}; its runs are left as they are");
                continue;
            }
        };
        // Every note in two git processes, not one read per run (mf-tbi2).
        let mut raw = match git::notes_for(&repo, crate::base::CI_NOTES, &shas) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("mf ci: recovery: reading {name}'s CI notes: {e:#}; its runs are left as they are");
                continue;
            }
        };
        for sha in shas {
            let Some(text) = raw.remove(&sha) else { continue };
            let note = match serde_json::from_str::<CiNote>(&text) {
                Ok(n) => n,
                Err(e) => {
                    eprintln!("mf ci: {name}@{}: reading its CI note for recovery: bad CI note: {e}; left as it is", &sha[..12.min(sha.len())]);
                    continue;
                }
            };
            match interrupted_one(forge, since, alive, &name, &repo, note, &sha) {
                Ok(Some(Recovered::Marked)) => n += 1,
                Ok(Some(Recovered::Adopted)) => adopted.push((name.clone(), sha.clone())),
                Ok(None) => {}
                Err(e) => eprintln!("mf ci: {name}@{}: recovering its run: {e:#}; the other runs are recovered still (mf-kf7v)", &sha[..12.min(sha.len())]),
            }
        }
    }
    Ok((n, adopted))
}

/// What recovery did with one run (`interrupted_one`).
enum Recovered {
    /// Marked interrupted (queued again, or ended).
    Marked,
    /// Taken over: its runner jobs go on (mf-7b2.24).
    Adopted,
}

/// Recovers one commit's run, if a gone worker left it queued or running (see `interrupted`).
#[allow(clippy::too_many_arguments)]
fn interrupted_one(forge: &Forge, since: chrono::DateTime<chrono::Utc>, alive: &[String], name: &str, repo: &Path, mut note: CiNote, sha: &str) -> Result<Option<Recovered>> {
    let (name, sha) = (name.to_string(), sha.to_string());
    if note.status != "queued" && note.status != "running" {
        return Ok(None);
    }
    // A time this worker can't read isn't one it wrote: the note predates it.
    let before = chrono::DateTime::parse_from_rfc3339(&note.started).map_or(true, |t| t < since);
    if !owner_gone(note.worker.as_deref(), before, alive) {
        // A live worker's run (another process, or one of this server's): its own to finish.
        if note.worker.as_deref() != Some(me()) {
            eprintln!("mf ci: {name}@{}: run {} is {} under live worker {}: left to it", &sha[..12.min(sha.len())], note.run, note.status, note.worker.as_deref().unwrap_or("none"));
        }
        return Ok(None);
    }
    // A run whose every unfinished job is a runner's, still beating (mf-7b2.24: the deploy
    // job that restarted this server), isn't cut off: this server takes it over.
    if adoptable(forge, &name, &note) {
        note.worker = Some(me().to_string());
        crate::forge::InProcess::new(forge).post_result(&name, &note)?;
        eprintln!("mf ci: {name}@{}: run {} goes on with its runner job(s); taken over", &sha[..12.min(sha.len())], note.run);
        return Ok(Some(Recovered::Adopted));
    }
    // A restart is no verdict (mf-26g, 2026-12-05: a reboot's interrupted runs read as
    // failures, and the merge queue dropped a branch for one). The run is queued again:
    // its passed jobs are kept, the rest run. Not a scheduled run (a push's rerun would plan
    // other workflows), nor a job cut off REQUEUE_MAX times.
    let cut: Vec<&JobResult> = note.jobs.iter().filter(|j| j.status == "queued" || j.status == "running").collect();
    // A scheduled run with nothing left but its held publish isn't cut off (mf-6k3t): it ends as
    // it would have, and the publish is taken up. One with a job still to run ends below, which
    // drops what it held: a gating publish's consumer waiting for it, or a continue-on-error job
    // still running.
    if note.pushed_by.as_deref() == Some("schedule") && cut.is_empty() && crate::ci_publish::held_dir(forge, &name, &sha).exists() {
        settle_pending(forge, &name, repo, &mut note)?;
        let (status, summary) = verdict(&note, &continue_on_error_jobs(repo, &sha, &note.git_ref));
        note.status = status.into();
        note.summary = Some(format!("{summary} (finished after a restart)"));
        crate::ci_causes::decide_and_keep(forge, &name, &mut note);
        crate::forge::InProcess::new(forge).post_result(&name, &note)?;
        eprintln!("mf ci: {name}@{}: run {} had only its publish left: {status}", &sha[..12.min(sha.len())], note.run);
        concluded(forge, &name, repo, &note);
        return Ok(Some(Recovered::Marked));
    }
    // Only a job whose box had started counts against the cap: one cut off while it waited
    // for room ran nothing that could have brought the server down (2026-12-13: a night of
    // restarts ended 15 waiting runs as errors no one reran).
    let again = note.pushed_by.as_deref() != Some("schedule") && cut.iter().all(|j| j.box_started.is_none() || j.attempt.unwrap_or(1) < REQUEUE_MAX);
    // A run that never had a box was only waiting for one (mf-8o9.2): nothing of it was cut
    // off, so it isn't marked or counted as interrupted. It is queued again, as it was.
    // (A scheduled run, which `again` leaves out, is marked as before: it isn't queued again.)
    let never_started = note.status == "queued" && cut.iter().all(|j| j.box_started.is_none());
    // ...but only so many times in quick succession (mf-w82b): a run cut off soon after it was
    // taken, each time, may be what stops the server, and past the cap it ends below with
    // its own reason. One that waited longer (a deploy cutting its wait short) counts afresh.
    let quick = chrono::DateTime::parse_from_rfc3339(&note.started).is_ok_and(|t| since.signed_duration_since(t) < chrono::Duration::from_std(QUICK_CUT).unwrap_or_default());
    let requeues = match crate::store::open(&forge.root.dir).and_then(|c| crate::store::spool_requeues(&c, &name, &note.git_ref, &sha)) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("mf ci: {name}@{}: reading how often run {} was put back: {e:#}", &sha[..12.min(sha.len())], note.run);
            0
        }
    };
    let capped = never_started && quick && requeues >= NEVER_STARTED_MAX;
    if again && never_started && !capped {
        let job = Job { repo: name.clone(), git_ref: note.git_ref.clone(), sha: sha.clone(), pushed_by: note.pushed_by.clone().unwrap_or_else(|| "mf".into()), on_behalf_of: note.on_behalf_of.clone(), scheduled: vec![], candidate: None };
        let how = if quick { crate::store::Requeue::Quick } else { crate::store::Requeue::Waited };
        crate::forge::requeue(forge, &job, alive, how)?;
        eprintln!("mf ci: {name}@{}: run {} was still waiting for a box; queued again", &sha[..12.min(sha.len())], note.run);
        // The old run is cut off whether or not its spool row was already waiting: the next run
        // gets a new number, so the old row must not stay unfinished.
        crate::ci_evidence::mark_interrupted(&forge.root.dir, &name, &sha, note.run);
        return Ok(None);
    }
    if again && !capped {
        for j in note.jobs.iter_mut().filter(|j| j.status == "queued" || j.status == "running") {
            j.cut_off();
            j.status = "queued".into();
            j.summary = Some(REQUEUED.into());
        }
        note.status = "queued".into();
        note.summary = Some(REQUEUED.into());
        crate::forge::InProcess::new(forge).post_result(&name, &note)?;
        crate::ci_evidence::mark_interrupted(&forge.root.dir, &name, &sha, note.run);
        let job = Job { repo: name.clone(), git_ref: note.git_ref.clone(), sha: sha.clone(), pushed_by: note.pushed_by.clone().unwrap_or_else(|| "mf".into()), on_behalf_of: note.on_behalf_of.clone(), scheduled: vec![], candidate: None };
        // Keep its row and place in line, even when a fresh request for this commit already
        // waits. The original row carries the GitHub dispatch lineage (mf-64mb).
        crate::forge::requeue(forge, &job, alive, crate::store::Requeue::Started)?;
        eprintln!("mf ci: {name}@{}: run {} was interrupted; queued again", &sha[..12.min(sha.len())], note.run);
        return Ok(Some(Recovered::Marked));
    }
    for j in note.jobs.iter_mut().filter(|j| j.status == "queued" || j.status == "running") {
        j.summary = Some(match j.status.as_str() {
            _ if capped => restarts_before_a_box(),
            "running" => INTERRUPTED.into(),
            _ => "not run: the server stopped during this run".into(),
        });
        j.cut_off();
        j.status = "error".into();
        j.cause = Some(crate::ci_causes::INTERRUPTED.into());
    }
    note.status = "error".into();
    note.summary = Some(if capped { restarts_before_a_box() } else { INTERRUPTED.into() });
    crate::ci_causes::decide_and_keep(forge, &name, &mut note);
    crate::forge::InProcess::new(forge).post_result(&name, &note)?;
    if capped {
        eprintln!("mf ci: {name}@{}: run {} was put back {requeues} times without a box; marked error", &sha[..12.min(sha.len())], note.run);
    } else {
        eprintln!("mf ci: {name}@{}: run {} was interrupted; marked error", &sha[..12.min(sha.len())], note.run);
    }
    concluded(forge, &name, repo, &note);
    Ok(Some(Recovered::Marked))
}

/// How long after its runner's last beat a runner job may still be taken over by a restarted
/// server: a restart takes a minute or two; the runner beats again once mf answers.
pub(crate) const ADOPT_WINDOW: i64 = 600;

/// Which of `running` a restart now would cut nothing of (mf-7b2.27), read in one pass: each
/// repo's notes read once for all of its runs and mf.db opened once, not a `git notes show` and a
/// database open per run. The queue page's drain line waits on this, and a process per run made it
/// take 0.9-4 s on a busy forge (mf-jvr, 2026-12-12). The same commit can be in flight twice (a
/// second take of it): one read serves both.
pub fn restart_safe_many(forge: &Forge, running: &[(String, String)]) -> Vec<bool> {
    let mut out = vec![false; running.len()];
    let mut by_repo: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, (repo, _)) in running.iter().enumerate() {
        by_repo.entry(repo.as_str()).or_default().push(i);
    }
    for (name, idx) in by_repo {
        let Ok(repo) = forge.repo(name) else { continue };
        let shas: Vec<String> = {
            let mut v: Vec<String> = idx.iter().map(|&i| running[i].1.clone()).collect();
            v.sort();
            v.dedup();
            v
        };
        let Ok(notes) = git::notes_for(&repo, crate::base::CI_NOTES, &shas) else { continue };
        let Ok(c) = crate::store::open(&forge.root.dir) else { continue };
        let now = chrono::Utc::now().timestamp();
        for i in idx {
            let Some(note) = notes.get(&running[i].1).and_then(|n| match serde_json::from_str::<CiNote>(n) {
                Ok(note) => Some(note),
                Err(e) => {
                    eprintln!("mf ci: {name}@{}: unreadable CI note: {e}", running[i].1);
                    None
                }
            }) else { continue };
            if note.sha != running[i].1 {
                continue;
            }
            out[i] = adoptable_in(&c, name, &note, now);
        }
    }
    out
}

/// Whether a restart now would cut nothing of this run off (mf-7b2.27): everything it has left is
/// runner jobs, which the restarted server takes over. The recovery sweep asks it of one note;
/// the drain asks `restart_safe_many` of every running run at once.
pub(crate) fn adoptable(forge: &Forge, repo: &str, note: &CiNote) -> bool {
    let Ok(c) = crate::store::open(&forge.root.dir) else { return false };
    adoptable_in(&c, repo, note, chrono::Utc::now().timestamp())
}

pub(crate) fn adoptable_in(c: &rusqlite::Connection, repo: &str, note: &CiNote, now: i64) -> bool {
    let open: Vec<&JobResult> = note.jobs.iter().filter(|j| j.status == "queued" || j.status == "running").collect();
    !open.is_empty()
        && open.iter().all(|j| match crate::store::remote_for(c, repo, &note.sha, note.run as i64, &j.job) {
            Ok(Some(r)) => r.state != "claimed" || now - r.beat.or(r.claimed_at).unwrap_or(0) <= ADOPT_WINDOW,
            _ => false,
        })
}

/// Finishes a run taken over after a restart (mf-7b2.24): waits for its runner jobs, records
/// each as the run would have, then the run's verdict.
pub(crate) fn adopt(forge: &Forge, repo_name: &str, sha: &str) -> Result<()> {
    let repo = forge.repo(repo_name).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let note = forge.ci_note(&repo, sha).map_err(|e| anyhow::anyhow!("{e:?}"))?.context("its note is gone")?;
    // It writes the note of the run it takes over, so its flight is that run's from the start.
    IN_FLIGHT.lock().unwrap().push(InFlight { repo: repo_name.to_string(), sha: sha.to_string(), stage: Stage::Run(note.run), spool: None, job: None });
    struct Out<'a>(&'a str, &'a str);
    impl Drop for Out<'_> {
        fn drop(&mut self) {
            IN_FLIGHT.lock().unwrap().retain(|f| !(f.repo == self.0 && f.sha == self.1 && f.spool.is_none()));
        }
    }
    let _out = Out(repo_name, sha);
    let c = crate::store::open(&forge.root.dir)?;
    let adopted_at = chrono::Utc::now().timestamp();
    let open: Vec<String> = note.jobs.iter().filter(|j| j.status == "queued" || j.status == "running").map(|j| j.job.clone()).collect();
    for job in open {
        let r = crate::store::remote_for(&c, repo_name, sha, note.run as i64, &job)?.context("its runner job is gone")?;
        let outcome = await_remote(&c, r.id, &r.profile, Duration::from_secs(r.timeout_s.max(0) as u64), adopted_at);
        // As execute() does: after what the job (or its runner) logged, how it ended, so a
        // skipped job's log doesn't end on "waiting for a runner".
        if let Err(e) = &outcome
            && let Err(log_err) = crate::ci_worker::append_log(Path::new(&r.log), format!("microforge: {e:#}\n").as_bytes())
        {
            eprintln!("mf ci: writing {}: {log_err:#}", r.log);
        }
        let (status, summary) = match outcome {
            Ok(Outcome::Exited(0)) => ("pass", "exit 0".to_string()),
            Ok(Outcome::Exited(code)) => ("fail", format!("exit {code}")),
            Ok(Outcome::TimedOut) => ("fail", format!("timed out after {}s", r.timeout_s)),
            Ok(Outcome::BoxFailed(code)) => ("fail", format!("its runner reported {code}")),
            Err(e) if format!("{e:#}").starts_with(SUPERSEDED) => ("pending", format!("{e:#}")),
            Err(e) => ("error", format!("{e:#}")),
        };
        let mut note = forge.ci_note(&repo, sha).map_err(|e| anyhow::anyhow!("{e:?}"))?.context("its note is gone")?;
        let summary = crate::ci::summed_up(&repo, &note, &job, summary);
        if let Some(j) = note.jobs.iter_mut().find(|j| j.job == job) {
            j.status = status.into();
            j.summary = Some(summary);
            j.duration_s = r.claimed_at.map(|t| (chrono::Utc::now().timestamp() - t).max(0) as u64);
        }
        crate::forge::InProcess::new(forge).post_result(repo_name, &note)?;
    }
    let mut note = forge.ci_note(&repo, sha).map_err(|e| anyhow::anyhow!("{e:?}"))?.context("its note is gone")?;
    settle_pending(forge, repo_name, &repo, &mut note)?;
    let (status, summary) = verdict(&note, &continue_on_error_jobs(&repo, sha, &note.git_ref));
    note.status = status.into();
    note.summary = Some(format!("{summary} (finished after a restart)"));
    note.duration_s = match chrono::DateTime::parse_from_rfc3339(&note.started) {
        Ok(t) => Some((chrono::Utc::now().timestamp() - t.timestamp()).max(0) as u64),
        Err(e) => {
            eprintln!("mf ci: {repo_name}@{}: unreadable run start time {:?}: {e}", &sha[..12.min(sha.len())], note.started);
            None
        }
    };
    crate::forge::InProcess::new(forge).post_result(repo_name, &note)?;
    eprintln!("mf ci: {repo_name}@{}: run {} taken over after a restart: {status}", &sha[..12.min(sha.len())], note.run);
    concluded(forge, repo_name, &repo, &note);
    Ok(())
}


/// The oldest spooled commit no other worker is running, claimed (mf-chb.1: one transaction in
/// the server's database, so no two workers or processes take it).
pub(crate) fn take(forge: &Forge) -> Result<Option<(i64, Job)>> {
    // Draining: only the runs it lets through (mf-ivaz: a deploy's own) leave the spool.
    let through = draining().then(crate::ci_drain::let_through);
    if through.as_ref().is_some_and(Vec::is_empty) {
        return Ok(None);
    }
    // The claim and its flight are one step to a reader (mf-61h). A status read looks at the spool's
    // waiting rows first and then at the flights; once the row is claimed it is no longer waiting,
    // so until its flight is there the commit read as its last verdict: `mf ci wait` on a rerun
    // returned the run before's "fail" as final, in a loaded CI box. Holding the flights' lock from
    // before the claim until the flight is pushed makes a reader that saw the row claimed wait
    // for the flight.
    let mut flights = IN_FLIGHT.lock().unwrap();
    let claimed = match &through {
        None => crate::forge::InProcess::new(forge).claim_job(me(), live_turn())?,
        Some(t) => crate::store::spool_claim_of(&crate::store::open(&forge.root.dir)?, me(), live_turn(), Some(t))?,
    };
    let Some((id, job)) = claimed else { return Ok(None) };
    #[cfg(test)]
    crate::ci::after_claim(&job);
    flights.push(InFlight { repo: job.repo.clone(), sha: job.sha.clone(), stage: Stage::Planning, spool: Some(id), job: Some(job.clone()) });
    drop(flights);
    #[cfg(test)]
    crate::ci::while_planned(&job);
    // Whether it will run anything is known now: a job that won't (a merge spools main's head,
    // which usually adds nothing) changes no note, so it isn't a run waiting while it's planned.
    // It reads git, so it runs after the lock is let go.
    if !would_run(forge, &job) {
        // Its own flight: the spool's id with its commit, as tests run many data roots in one
        // process, each counting its spool from 1.
        if let Some(f) = IN_FLIGHT.lock().unwrap().iter_mut().find(|f| f.spool == Some(id) && f.repo == job.repo && f.sha == job.sha) {
            f.stage = Stage::Nothing;
        }
    }
    Ok(Some((id, job)))
}

#[cfg(test)]
mod failed_run_tests {
    use super::*;

    /// A head on `branch` with a job only main runs (a build filtered to main): what the
    /// candidate's run never ran, so main's run has work to lose.
    fn head_with_main_job(f: &crate::testfx::Fx, branch: &str) -> String {
        f.commit_file(branch, Some("main"), ".mf/workflows/main.yml", "on:\n  push:\n    branches: [main]\njobs:\n  build:\n    runs-on: rust\n    steps:\n      - run: \"true\"\n")
    }

    fn main_runs_spooled(f: &crate::testfx::Fx, sha: &str) -> usize {
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::spool_waiting(&c).unwrap().iter().filter(|j| j.sha == sha && j.git_ref == MAIN).count()
    }

    #[test]
    fn a_restart_between_moving_main_and_queueing_its_run_queues_the_run_at_recovery() {
        // mf-zax0: Forge::merge moves main, then spools main's run. A server stopped between the
        // two lost main's own jobs for that commit; recovery now queues them.
        let f = crate::testfx::fx();
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        let head = head_with_main_job(&f, "agent/mf-zax0");
        // Merged after its queue candidate's run passed: that note is the candidate's, not main's.
        f.note_on(&head, "refs/heads/agent/mf-zax0", "pass", 3, "2026-12-23T10:00:00Z");
        f.forge.merge(&f.owner, "r", "agent/mf-zax0").unwrap();
        assert_eq!(crate::git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(head.as_str()));
        assert_eq!(main_runs_spooled(&f, &head), 1, "the merge queues main's run");
        // The server stopped after main moved, before the run was queued.
        crate::store::open(&f.forge.root.dir).unwrap().execute("DELETE FROM spool", []).unwrap();
        recover(&forge, chrono::Utc::now());
        assert_eq!(main_runs_spooled(&f, &head), 1, "recovery queues main's run");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let job = crate::store::spool_waiting(&c).unwrap().into_iter().find(|j| j.sha == head).unwrap();
        assert_eq!(job.pushed_by, f.owner.actor(), "as its merger's, as the merge would have");
        // Recovery again, with it queued (or with main's own note), queues no second one.
        recover(&forge, chrono::Utc::now());
        assert_eq!(main_runs_spooled(&f, &head), 1, "not twice");
        c.execute("DELETE FROM spool", []).unwrap();
        f.note_on(&head, MAIN, "pass", 4, "2026-12-23T11:00:00Z");
        recover(&forge, chrono::Utc::now());
        assert_eq!(main_runs_spooled(&f, &head), 0, "main's own run has a note: nothing lost");
    }

    #[test]
    fn a_restart_after_main_moved_but_before_the_merge_was_audited_queues_mains_run_as_mf() {
        // mf-zax0 review: Forge::merge moves main, writes refs/mf/base/<sha>, archives, then
        // audits (a commit and update-ref of its own), then spools. Stopped before the audit's
        // update-ref, the last audited merge is the one before: the base ref says mf merged it.
        let f = crate::testfx::fx();
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        let head = head_with_main_job(&f, "agent/mf-zax0b");
        f.note_on(&head, "refs/heads/agent/mf-zax0b", "pass", 3, "2026-12-23T10:00:00Z");
        let audit_before = crate::git::resolve(&f.bare, crate::audit::AUDIT_REF).unwrap();
        f.forge.merge(&f.owner, "r", "agent/mf-zax0b").unwrap();
        crate::store::open(&f.forge.root.dir).unwrap().execute("DELETE FROM spool", []).unwrap();
        let git = |args: &[&str]| assert!(std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(args).status().unwrap().success(), "{args:?}");
        match &audit_before {
            Some(a) => git(&["update-ref", crate::audit::AUDIT_REF, a]),
            None => git(&["update-ref", "-d", crate::audit::AUDIT_REF]),
        }
        recover(&forge, chrono::Utc::now());
        assert_eq!(main_runs_spooled(&f, &head), 1, "recovery queues main's run");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let job = crate::store::spool_waiting(&c).unwrap().into_iter().find(|j| j.sha == head).unwrap();
        assert_eq!((job.pushed_by.as_str(), job.on_behalf_of.as_deref()), ("mf", None), "no audited merger: as mf");
    }

    #[test]
    fn a_merged_main_whose_jobs_all_passed_as_the_candidate_is_no_run_lost() {
        // mf-zax0 review: main's plan runs nothing (its candidate's run passed every job), so
        // recovery doesn't queue a no-op on every pass, nor say it was never queued.
        let f = crate::testfx::fx();
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        let head = f.commit("agent/mf-zax0c", Some("main"), "zc");
        f.note_on(&head, "refs/heads/agent/mf-zax0c", "pass", 3, "2026-12-23T10:00:00Z");
        f.forge.merge(&f.owner, "r", "agent/mf-zax0c").unwrap();
        crate::store::open(&f.forge.root.dir).unwrap().execute("DELETE FROM spool", []).unwrap();
        recover(&forge, chrono::Utc::now());
        assert_eq!(main_runs_spooled(&f, &head), 0);
    }

    #[test]
    fn a_main_head_mf_never_merged_is_not_queued_at_recovery() {
        // mf-zax0: an imported or new repo's main runs CI when asked (mf ci run), not on a restart.
        let f = crate::testfx::fx();
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        let main = crate::git::resolve(&f.bare, MAIN).unwrap().unwrap();
        crate::store::open(&f.forge.root.dir).unwrap().execute("DELETE FROM spool", []).unwrap();
        recover(&forge, chrono::Utc::now());
        assert_eq!(main_runs_spooled(&f, &main), 0);
    }

    fn fresh_lock(bare: &Path) -> std::path::PathBuf {
        let lock = bare.join("refs/notes/ci.lock");
        std::fs::write(&lock, "").unwrap();
        lock
    }

    #[test]
    fn a_run_whose_note_cannot_be_written_goes_back_in_the_spool_then_says_why() {
        // mf-my3c (2026-12-21): a lock left on wicket's refs/notes/ci failed every CI note write.
        // Each run's thread errored, the dispatcher deleted its spool row and its note said
        // "queued" for good: 13 wicket runs no one would ever run again. Now the run goes back in
        // the spool while it may, and then its note says the error.
        let f = crate::testfx::fx();
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        let sha = f.commit("agent/locked", Some("main"), "locked");
        f.note_on(&sha, "refs/heads/agent/locked", "queued", 7, "2026-12-21T05:18:00Z");
        let job = Job { repo: "r".into(), git_ref: "refs/heads/agent/locked".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        crate::forge::enqueue(&forge, &job).unwrap();
        let c = crate::store::open(&forge.root.dir).unwrap();
        let (id, taken) = crate::store::spool_claim(&c, me(), i64::MAX).unwrap().unwrap();
        assert_eq!(taken.sha, sha);
        // The lock stays fresh however slow a loaded box makes this test (mf-555m: at 72 s it was
        // "60s old" and the sweep removed it), so the threshold is raised for this thread.
        crate::git::STALE_LOCK_FOR_TEST.with(|d| d.set(Some(Duration::from_secs(86400))));
        let lock = fresh_lock(&f.bare);
        run_taken(&forge, &taken, id);
        let waiting = crate::store::spool_waiting(&c).unwrap();
        assert!(waiting.iter().any(|j| j.sha == sha), "the run is back in the spool, not lost");
        assert_eq!(f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().status, "queued");

        // Put back as often as it may be: then its note says the error (here written once the lock
        // is gone), and nothing is left waiting.
        // It waits before it is taken again (mf-61nw), and says so on /api/ci/drain's list.
        let now = chrono::Utc::now().timestamp();
        let held = crate::store::spool_held(&c, now).unwrap();
        assert_eq!(held.len(), 1, "{held:?}");
        assert_eq!((held[0].sha.as_str(), held[0].failures), (sha.as_str(), 1));
        assert!(held[0].not_before >= now + crate::store::put_back_delay(0) - 1, "{held:?}");
        assert!(crate::store::spool_claim(&c, me(), i64::MAX).unwrap().is_none(), "not taken before its time");
        let due = || c.execute("UPDATE spool SET not_before = NULL", []).unwrap();
        due();
        std::fs::remove_file(&lock).unwrap();
        let (id, _) = crate::store::spool_claim(&c, me(), i64::MAX).unwrap().unwrap();
        c.execute("UPDATE spool SET failures = ?1 WHERE id = ?2", rusqlite::params![PUT_BACK_MAX, id]).unwrap();
        after_failed_run(&forge, &job, id, &anyhow::anyhow!("refs/notes/ci: not written"));
        crate::ci::spool_finished(&forge, id);
        let n = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(n.status, "error", "{n:?}");
        assert!(n.summary.as_deref().is_some_and(|s| s.contains("not written") && s.contains("mf ci run")), "{n:?}");
        assert!(n.jobs.iter().all(|j| j.status == "error" && j.mf_setup == Some(true)), "{n:?}");
        assert!(!crate::store::spool_waiting(&c).unwrap().iter().any(|j| j.sha == sha), "{:?}", crate::store::spool_waiting(&c));

        // The commit's older verdict is not this run's (a rerun, main after a merge): a run that
        // couldn't write its first note goes back in the spool.
        f.note_on(&sha, "refs/heads/agent/locked", "fail", 9, "2026-12-21T06:00:00Z");
        crate::forge::enqueue(&forge, &job).unwrap();
        let (id, taken) = crate::store::spool_claim(&c, me(), i64::MAX).unwrap().unwrap();
        // As take() leaves it: the flight plan_run names its run number in.
        IN_FLIGHT.lock().unwrap().push(InFlight { repo: "r".into(), sha: sha.clone(), stage: Stage::Planning, spool: Some(id), job: None });
        let lock = fresh_lock(&f.bare);
        run_taken(&forge, &taken, id);
        flight_done(id);
        assert!(crate::store::spool_waiting(&c).unwrap().iter().any(|j| j.sha == sha), "a rerun on a passed commit is back in the spool");
        assert_eq!(f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().run, 9);

        // Out of put-backs with a note saying queued that can't be written either: still back in
        // the spool, never "queued" with no row.
        std::fs::remove_file(&lock).unwrap();
        f.note_on(&sha, "refs/heads/agent/locked", "queued", 10, "2026-12-21T06:00:00Z");
        due();
        let (id, _) = crate::store::spool_claim(&c, me(), i64::MAX).unwrap().unwrap();
        c.execute("UPDATE spool SET failures = ?1 WHERE id = ?2", rusqlite::params![PUT_BACK_MAX, id]).unwrap();
        let lock = fresh_lock(&f.bare);
        after_failed_run(&forge, &job, id, &anyhow::anyhow!("refs/notes/ci: not written"));
        crate::ci::spool_finished(&forge, id);
        assert!(crate::store::spool_waiting(&c).unwrap().iter().any(|j| j.sha == sha), "back in the spool though its note can't say why");
        // Past the cap it still waits, and longer each time: no loop every few seconds.
        let held = crate::store::spool_held(&c, chrono::Utc::now().timestamp()).unwrap();
        assert_eq!(held.len(), 1, "{held:?}");
        assert!(held[0].not_before - chrono::Utc::now().timestamp() >= crate::store::put_back_delay(PUT_BACK_MAX) - 1, "{held:?}");
        assert_eq!(f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().status, "queued");
        std::fs::remove_file(&lock).unwrap();
    }
}
