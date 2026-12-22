//! The queue holds while main fails the same way (mf-zy1d, 2026-12-22: main went red in CI job
//! checkouts, mf-shve, and batch 8427's six branches failed only on that test; the search then
//! retested and dropped innocent branches one by one, burning CI ahead of the fix).
//!
//! When a candidate's run fails before any search (a batch's top, or a single candidate on main),
//! the queue first asks whether main fails the same way: the same failing jobs, with the same first
//! failure line normalised as the drop streak reads it (`normalize_line`). Main's head note is not
//! enough: in the incident it was green because main's ci/test kept the pre-merge result of the
//! batch's run. So main's own run counts only where it ran those jobs itself; otherwise the queue
//! runs main alone once per main (a commit with main's tree on main, under `refs/mf/hold/main`),
//! beside the search's first step rather than before it, so a real failure's search isn't delayed.
//! Until main's verdict is in, the search drops nobody.
//!
//! If main fails the same way the queue holds: the search is called off (its waiting retests leave
//! the spool), and there is no drop and no new spool. Each held entry
//! says so, and the owner and each held branch's agent hear once (`queue_held`). A hold main's own
//! run decides at once sends no `batch_failed`; one awaiting main alone has told it already, as
//! its search began. Released when main moves (the batch is rebuilt on it and runs again, as today),
//! or when main's own head goes green (it was flaky): the held top runs again. While held, a branch
//! queued --first is built alone on main and runs and merges by itself: that is how a fix gets in.
//! A different failure, or a main that passes, is searched as before. State: `queue_hold` in
//! mf.db, one row per repo, for one main.

use super::*;

/// The ref keeping the commit that runs main alone.
pub(crate) const CHECK_REF: &str = "refs/mf/hold/main";

/// One repo's hold for one main.
#[derive(Debug, Clone, PartialEq)]
struct Hold {
    /// The main it was worked out for: a move ends it.
    main: String,
    /// checking (main's verdict is awaited) | held | clear (main passes, or fails otherwise: search)
    state: String,
    /// The failed candidate it is about.
    failed: String,
    /// The entries held (their ids).
    ids: Vec<i64>,
    /// The commit running main alone, when one was needed.
    check: Option<String>,
    /// Whether the owner and the held branches' agents were told.
    told: bool,
}

fn table(c: &rusqlite::Connection) -> Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS queue_hold (
            repo TEXT PRIMARY KEY, main TEXT NOT NULL, state TEXT NOT NULL, failed TEXT NOT NULL, ids TEXT NOT NULL,
            check_sha TEXT, told INTEGER NOT NULL)",
    )?;
    Ok(())
}

fn load_hold(forge: &Forge, repo: &str) -> Result<Option<Hold>> {
    let c = db(forge)?;
    table(&c)?;
    let row = c
        .query_row("SELECT main, state, failed, ids, check_sha, told FROM queue_hold WHERE repo = ?1", [repo], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, Option<String>>(4)?, r.get::<_, i64>(5)?))
        })
        .optional()?;
    Ok(row.map(|(main, state, failed, ids, check, told)| Hold { main, state, failed, ids: serde_json::from_str(&ids).unwrap_or_default(), check, told: told != 0 }))
}

fn save_hold(forge: &Forge, repo: &str, h: &Hold) -> Result<()> {
    let c = db(forge)?;
    table(&c)?;
    c.execute(
        "INSERT INTO queue_hold (repo, main, state, failed, ids, check_sha, told) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(repo) DO UPDATE SET main = excluded.main, state = excluded.state, failed = excluded.failed, ids = excluded.ids,
         check_sha = excluded.check_sha, told = excluded.told",
        rusqlite::params![repo, h.main, h.state, h.failed, serde_json::to_string(&h.ids)?, h.check, h.told as i64],
    )?;
    Ok(())
}

fn clear_hold(forge: &Forge, seams: &QueueSeams, repo: &str) -> Result<()> {
    let c = db(forge)?;
    table(&c)?;
    c.execute("DELETE FROM queue_hold WHERE repo = ?1", [repo])?;
    set_ref(seams.refs, CHECK_REF, None);
    Ok(())
}

/// The commits each repo's hold runs main alone on (repo, sha): runs the queue still needs.
pub fn checks(forge: &Forge) -> Vec<(String, String)> {
    let Ok(c) = db(forge) else { return vec![] };
    if table(&c).is_err() {
        return vec![];
    }
    let Ok(mut st) = c.prepare("SELECT repo, check_sha FROM queue_hold WHERE check_sha IS NOT NULL") else { return vec![] };
    st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map(|rows| rows.filter_map(|r| r.ok()).collect()).unwrap_or_default()
}

/// A failed run's failing jobs (sorted) and its first failure line, normalised: what "the same
/// way" compares.
fn failure_of(n: &CiNote) -> (Vec<String>, String) {
    let mut jobs: Vec<String> = n.jobs.iter().filter(|j| matches!(j.status.as_str(), "fail" | "error")).map(|j| j.job.clone()).collect();
    jobs.sort();
    jobs.dedup();
    let (_, more) = failed_run(&n.sha, Some(n));
    (jobs, first_failure_line(&more).map(|l| normalize_line(&l)).unwrap_or_default())
}

/// What main says of the jobs a candidate failed.
enum MainSays {
    Pass,
    Fail(Box<CiNote>),
    /// A run of main is awaited.
    Pending,
    /// Main has no run of its own that ran those jobs: it must be run alone.
    Unknown,
}

/// The run on main's commit counts where it ran `jobs` itself (none kept from an earlier run, as a
/// merge's run of main keeps its candidate's passes). It may be main's own run, or the run that
/// tested the commit as a queue candidate before main moved to it (a search's pass that merged):
/// either ran those jobs on this very tree. Then the run of main alone, if there is one.
fn main_says(ci: &dyn CiResults, main: &str, jobs: &[String], check: Option<&str>) -> Result<MainSays> {
    if let Some(n) = ci.result(main)?.filter(|n| n.sha == main) {
        let ran_them = jobs.iter().all(|j| n.jobs.iter().any(|x| &x.job == j && x.run.is_none_or(|r| r == n.run)));
        let pending = matches!(n.status.as_str(), "queued" | "running");
        if pending && n.jobs.iter().filter(|x| jobs.contains(&x.job)).all(|x| x.run.is_none_or(|r| r == n.run)) {
            return Ok(MainSays::Pending);
        }
        if ran_them {
            match n.status.as_str() {
                "pass" => return Ok(MainSays::Pass),
                "fail" | "error" => return Ok(MainSays::Fail(Box::new(n))),
                _ => {}
            }
        }
    }
    let Some(check) = check else { return Ok(MainSays::Unknown) };
    Ok(match ci.result(check)?.filter(|n| n.sha == check) {
        Some(n) if n.status == "pass" => MainSays::Pass,
        Some(n) if matches!(n.status.as_str(), "fail" | "error") => MainSays::Fail(Box::new(n)),
        Some(_) | None => MainSays::Pending,
    })
}

/// A commit with main's tree on main, under CHECK_REF, spooled as the queue's own run.
fn run_main_alone(forge: &Forge, name: &str, seams: &QueueSeams, repo: &Path, main: &str, git_ref: &str) -> Result<String> {
    let tree = String::from_utf8_lossy(&git_output(repo, &["rev-parse", &format!("{main}^{{tree}}")])?.stdout).trim().to_string();
    let msg = format!("mf merge queue: main {} alone\n\nA batch failed; this runs main by itself to see whether it fails the same way (mf-zy1d).\n", &main[..12.min(main.len())]);
    let check = commit_squashed(repo, &tree, main, &[], &msg)?;
    set_ref(seams.refs, CHECK_REF, Some(&check));
    spool_check(forge, name, git_ref, &check)?;
    Ok(check)
}

/// Spools the run of main alone, once.
fn spool_check(forge: &Forge, name: &str, git_ref: &str, check: &str) -> Result<()> {
    let c = crate::store::open(&forge.root.dir)?;
    if crate::store::spool_holds(&c, name, check)? || crate::ci_drain::in_flight_now(name, check) {
        return Ok(());
    }
    let job = crate::hooks::Job { repo: name.to_string(), git_ref: git_ref.to_string(), sha: check.to_string(), pushed_by: "mf-queue".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
    crate::hooks::spool_job(&forge.root.dir, &job)
}

/// The failure a hold is about: the top of the standing stack (after merges) when it failed and
/// nothing below it has run yet: a batch's top before any search, or a single candidate on main.
/// One standing candidate: its entry's index, the candidate, and what its CI says.
type Link = (usize, String, Option<String>);

fn failure_in_question<'a>(ci: &dyn CiResults, q: &[Entry], rest: &'a [Link]) -> Result<Option<&'a Link>> {
    let Some((last, below)) = rest.split_last() else { return Ok(None) };
    if !matches!(last.2.as_deref(), Some("fail" | "error")) || below.iter().any(|(_, _, st)| st.is_some()) {
        return Ok(None);
    }
    let Some(n) = ci.result(&last.1)?.filter(|n| n.sha == last.1) else { return Ok(None) };
    // mf's own setup is retested, not compared (mf-cgr).
    if mf_setup_only(&n) || q[last.0].retests > 0 {
        return Ok(None);
    }
    Ok(Some(last))
}

/// What the rest of a queue step may do, as the repo's hold says.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Step {
    /// Everything, as before holds.
    Go,
    /// Search, but drop nobody: main's verdict on the failure is still awaited.
    NoDrop,
    /// Nothing: the hold took the step (held, or released this step).
    Took,
}

/// One step of a repo's hold, after the step's merges. While main's verdict on a failure is
/// awaited the search goes on beside it (coordinator, 2026-12-22: a serial run of main first
/// delayed every real search by a run), but nobody is dropped; if main fails the same way the
/// search is called off and the queue holds.
#[allow(clippy::too_many_arguments)]
pub(super) fn hold_step(forge: &Forge, name: &str, seams: &QueueSeams, repo: &Path, q: &mut [Entry], idx: &[usize], chain: &[Link], merged: usize, main: Option<&str>) -> Result<Step> {
    let Some(main) = main else { return Ok(Step::Go) };
    let rest = &chain[merged.min(chain.len())..];
    let mut h = match hold_to_work(forge, name, seams, q, rest, main)? {
        Start::Proceed => return Ok(Step::Go),
        Start::Work(h) => h,
    };
    let wording = match judge(forge, name, seams, repo, q, &mut h, main)? {
        Judged::Proceed => return Ok(Step::Go),
        Judged::Waiting => return Ok(Step::NoDrop),
        Judged::Took => return Ok(Step::Took),
        Judged::Hold(why) => why,
    };
    say(q, &h.ids, &wording);
    call_off_search(forge, name, q, &h)?;
    first_lane(forge, name, seams, repo, q, idx, &h, main)?;
    Ok(Step::Took)
}

/// A held batch's search runs no more: its retests still waiting for a worker leave the spool.
/// One a worker already has finishes; a pass merges as any pass does, and a failure drops nobody
/// while the queue holds.
fn call_off_search(forge: &Forge, name: &str, q: &[Entry], h: &Hold) -> Result<()> {
    let c = crate::store::open(&forge.root.dir)?;
    for e in q.iter().filter(|e| h.ids.contains(&e.id) && e.open()) {
        if let Some(cand) = &e.sha {
            c.execute("DELETE FROM spool WHERE repo = ?1 AND sha = ?2 AND pushed_by = 'mf-queue' AND claimed_by IS NULL", rusqlite::params![name, cand])?;
        }
    }
    Ok(())
}

/// The failure at the front that would have been dropped this step, said to wait for main.
pub(super) fn waiting_front(q: &mut [Entry], chain: &[Link], merged: usize) {
    if let Some((i, _, st)) = chain.get(merged)
        && matches!(st.as_deref(), Some("fail" | "error"))
    {
        q[*i].why = "its candidate failed; waiting for main's own verdict on that failure before dropping it".into();
    }
}

/// What a step does with the repo's hold before asking main.
enum Start {
    /// No hold: the step goes on as before.
    Proceed,
    /// A hold (new, checking or held) to judge against main.
    Work(Hold),
}

/// Sets the open held entries' reason.
fn say(q: &mut [Entry], ids: &[i64], why: &str) {
    for e in q.iter_mut().filter(|e| ids.contains(&e.id) && e.open()) {
        e.why = why.to_string();
    }
}

/// The repo's hold for this main: ended when main moved or its entries are gone, and begun on a
/// failure in question. A hold that cleared (main passed, or failed otherwise) is begun again for a
/// new failure on the same main (review of mf-zy1d: a batch rebuilt after its culprit's drop can
/// then fail exactly as main does), reusing that main's one run of main alone.
fn hold_to_work(forge: &Forge, name: &str, seams: &QueueSeams, q: &mut [Entry], rest: &[Link], main: &str) -> Result<Start> {
    let mut hold = load_hold(forge, name)?;
    // Main moved (a fix, or a --first branch, merged): the batch is rebuilt on it and runs again.
    // A hold whose entries are all gone (dropped by hand, owned) holds nothing either.
    let gone = |h: &Hold| h.state != "clear" && !h.ids.iter().any(|id| q.iter().any(|e| e.id == *id && e.open()));
    if hold.as_ref().is_some_and(|h| h.main != main || gone(h)) {
        clear_hold(forge, seams, name)?;
        hold = None;
    }
    let found = failure_in_question(seams.ci, q, rest)?;
    Ok(match (hold, found) {
        (Some(h), Some(f)) if h.state == "clear" && f.1 != h.failed => Start::Work(Hold { main: main.to_string(), state: "checking".into(), failed: f.1.clone(), ids: rest.iter().map(|(i, _, _)| q[*i].id).collect(), check: h.check, told: false }),
        (Some(h), _) if h.state == "clear" => Start::Proceed,
        (Some(h), _) => Start::Work(h),
        (None, None) => Start::Proceed,
        (None, Some(f)) => Start::Work(Hold { main: main.to_string(), state: "checking".into(), failed: f.1.clone(), ids: rest.iter().map(|(i, _, _)| q[*i].id).collect(), check: None, told: false }),
    })
}

/// What main's verdict makes of a hold.
enum Judged {
    Proceed,
    /// Main's verdict is awaited: the search goes on, dropping nobody.
    Waiting,
    Took,
    /// Checking or held, with the held entries' reason.
    Hold(String),
}

/// Asks main about the hold's failure: holds it, keeps checking, releases it, or lets the step go
/// on (a main that passes, or fails otherwise).
fn judge(forge: &Forge, name: &str, seams: &QueueSeams, repo: &Path, q: &mut [Entry], h: &mut Hold, main: &str) -> Result<Judged> {
    let Some(failed_note) = seams.ci.result(&h.failed)?.filter(|n| n.sha == h.failed) else {
        clear_hold(forge, seams, name)?;
        return Ok(Judged::Proceed);
    };
    let failure = failure_of(&failed_note);
    let held_ref = q.iter().find(|e| e.sha.as_deref() == Some(h.failed.as_str())).map(|e| e.git_ref.clone()).unwrap_or_else(|| MAIN.to_string());
    Ok(match main_says(seams.ci, main, &failure.0, h.check.as_deref())? {
        MainSays::Pass if h.state == "held" => {
            release(forge, name, seams, q, h)?;
            Judged::Took
        }
        MainSays::Fail(m) if failure_of(&m) == failure => {
            let first = !h.told;
            h.state = "held".into();
            h.told = true;
            save_hold(forge, name, h)?;
            let why = format!("held: main fails the same way (run {} on {}); waiting for main", m.run, &main[..12.min(main.len())]);
            if first {
                tell_held(forge, name, q, h, &m, &why);
            }
            Judged::Hold(why)
        }
        // Main passes, or fails otherwise: the batch's failure is its own to search.
        MainSays::Pass | MainSays::Fail(_) => {
            h.state = "clear".into();
            save_hold(forge, name, h)?;
            Judged::Proceed
        }
        MainSays::Pending => {
            // A restart may have lost its spool row: spooled again while it has no run yet.
            if let Some(c) = &h.check
                && seams.ci.result(c)?.is_none()
            {
                spool_check(forge, name, &held_ref, c)?;
            }
            save_hold(forge, name, h)?;
            Judged::Waiting
        }
        MainSays::Unknown => {
            h.check = Some(run_main_alone(forge, name, seams, repo, main, &held_ref)?);
            save_hold(forge, name, h)?;
            Judged::Waiting
        }
    })
}

/// Main went green on its own (it was flaky): the batch runs again as one batch. Every held
/// candidate's failed run from before (the top's, and any step of the search the hold called off)
/// is main's failure, no verdict on it: each is marked superseded, so the next step runs the top
/// again and no search step's old failure drops its branch (review of mf-zy1d).
fn release(forge: &Forge, name: &str, seams: &QueueSeams, q: &mut [Entry], h: &mut Hold) -> Result<()> {
    for e in q.iter().filter(|e| h.ids.contains(&e.id) && e.open()) {
        let Some(cand) = &e.sha else { continue };
        if let Some(mut n) = seams.ci.result(cand)?.filter(|n| &n.sha == cand && matches!(n.status.as_str(), "fail" | "error")) {
            n.status = "superseded".into();
            n.summary = Some(format!("main passed on its own run after failing the same way: run {} was main's failure, not this candidate's", n.run));
            seams.ci.write(&n)?;
        }
    }
    // The top runs again now, as one batch (its superseded run is no result).
    if let Some(e) = q.iter().find(|e| e.sha.as_deref() == Some(h.failed.as_str()) && e.open())
        && !crate::ci_drain::in_flight_now(name, &h.failed)
    {
        spool_candidate(forge, e)?;
    }
    h.state = "clear".into();
    save_hold(forge, name, h)?;
    say(q, &h.ids, "main passed on its own run: the batch runs again");
    Ok(())
}

/// While the queue holds, the first open entry queued --first (and not held) is built alone on
/// main and runs; its pass merges in the step's merges (it stands on main), which moves main and
/// releases the hold. Every other entry waits.
#[allow(clippy::too_many_arguments)]
fn first_lane(forge: &Forge, name: &str, seams: &QueueSeams, repo: &Path, q: &mut [Entry], idx: &[usize], h: &Hold, main: &str) -> Result<()> {
    let mut lane: Option<usize> = None;
    for &i in idx {
        let e = &q[i];
        if !e.open() || h.ids.contains(&e.id) {
            continue;
        }
        if e.first && lane.is_none() {
            lane = Some(i);
        } else {
            q[i].why = "waiting: the queue holds while main fails as its batch did".into();
        }
    }
    let Some(i) = lane else { return Ok(()) };
    let e = &mut q[i];
    let Some(head) = seams.refs.resolve(&e.git_ref)? else {
        drop_entry(forge, name, seams, repo, e, "the branch is gone".into());
        return Ok(());
    };
    let cand = match rebuild_candidate(repo, seams.refs, e, &head, &Some(main.to_string()), Some(main), None)? {
        Ok(c) => c,
        Err(files) => {
            drop_entry(forge, name, seams, repo, e, format!("conflicts with main: {}", files.join(", ")));
            return Ok(());
        }
    };
    reuse_head_ci(seams.ci, repo, e, &head, &cand)?;
    match ci_status_of(seams.ci, &cand, &e.added)?.as_deref() {
        None => {
            spool_candidate(forge, e)?;
            e.why = "queued first while the queue holds: tested alone on main".into();
        }
        Some("fail" | "error") => {
            let note = seams.ci.result(&cand)?.filter(|n| n.sha == cand);
            let (why, more) = failed_run(&cand, note.as_ref());
            drop_with(forge, name, seams, repo, e, why, more);
        }
        Some(_) => e.why = "queued first while the queue holds: testing alone on main".into(),
    }
    Ok(())
}

/// Tells the owner (notify.toml) and each held branch's agent, once per hold.
fn tell_held(forge: &Forge, name: &str, q: &[Entry], h: &Hold, main_run: &CiNote, why: &str) {
    let line = failure_of(main_run).1;
    let sample = {
        let (_, more) = failed_run(&main_run.sha, Some(main_run));
        first_failure_line(&more).unwrap_or(line)
    };
    let held: Vec<&Entry> = q.iter().filter(|e| h.ids.contains(&e.id) && e.open()).collect();
    let branches: Vec<String> = held.iter().map(|e| e.git_ref.trim_start_matches("refs/heads/").to_string()).collect();
    // A batch_failed already went to these authors as the search began (main alone ran beside
    // it): the hold says plainly that failure isn't theirs to own.
    let told_failed = crate::store::open(&forge.root.dir)
        .and_then(|c| Ok(c.query_row("SELECT COUNT(*) FROM queue_failure_seen WHERE repo = ?1 AND sha = ?2", rusqlite::params![name, h.failed], |r| r.get::<_, i64>(0))? > 0))
        .unwrap_or(false);
    let mut body = json!({ "why": why, "line": sample, "main": h.main, "main_run": main_run.run, "log": format!("mf ci log {}", main_run.run), "branches": branches, "held": true });
    if told_failed {
        body["not_yours"] = json!(true);
        body["note"] = json!("The batch failure you were told of earlier isn't your branch's: main fails the same way. You need not own it (no mf own); the queue runs your branch again once main is fixed.");
    }
    for e in &held {
        let head = e.head.clone().unwrap_or_default();
        crate::wake::event(&forge.root, "queue_held", name, &e.git_ref, &head, body.clone());
    }
    crate::notify::send(
        &forge.root,
        crate::notify::Event {
            kind: "queue_held",
            repo: name,
            git_ref: MAIN,
            issue: None,
            message: format!(
                "Queue held: {name}'s merge queue holds {} branch(es) instead of searching them, since main {} fails the same way (run {}).\n{sample}\nheld: {}\nIt goes on when main moves or passes; a fix queued with mf merge --queue --first runs alone on main.\n",
                branches.len(),
                &h.main[..12.min(h.main.len())],
                main_run.run,
                branches.join(", ")
            ),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testfx::{Fx, fx};

    const T: &str = "step 3 (tests) failed: test ci::checkout_keeps_lfs ... FAILED";

    fn entry(f: &Fx, branch: &str) -> Entry {
        load(&f.forge).unwrap().into_iter().filter(|e| e.git_ref == format!("refs/heads/{branch}")).max_by_key(|e| e.id).unwrap()
    }

    fn spooled(f: &Fx, sha: &str) -> i64 {
        db(&f.forge).unwrap().query_row("SELECT COUNT(*) FROM spool WHERE sha = ?1 AND pushed_by = 'mf-queue'", [sha], |r| r.get(0)).unwrap()
    }

    /// A worker took everything spooled.
    fn taken(f: &Fx) {
        db(&f.forge).unwrap().execute("DELETE FROM spool", []).unwrap();
    }

    /// A note for `sha`: each (job, status, summary, kept-from run).
    fn note(f: &Fx, sha: &str, git_ref: &str, status: &str, run: u64, jobs: &[(&str, &str, &str, Option<u64>)]) {
        let jobs: Vec<serde_json::Value> = jobs.iter().map(|(j, st, s, kept)| json!({ "job": j, "runs_on": "rust", "status": st, "summary": s, "run": kept })).collect();
        let n: CiNote = serde_json::from_value(json!({
            "status": status, "run": run, "sha": sha, "ref": git_ref, "started": chrono::Utc::now().to_rfc3339(), "log": format!("mf ci log {run}"), "jobs": jobs,
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
    }

    fn main_sha(f: &Fx) -> String {
        git::resolve(&f.bare, MAIN).unwrap().unwrap()
    }

    const NAMES: [&str; 3] = ["agent/mf-1-a", "agent/mf-2-b", "agent/mf-3-c"];

    /// Three branches queued and their batch's top failed on T (run 41, its own numbers in it).
    fn failed_batch(f: &Fx) -> (String, String, String) {
        for b in NAMES {
            f.commit(b, Some("main"), b.rsplit('-').next().unwrap());
            add(&f.forge, &f.owner, "r", &[b.to_string()], true).unwrap();
        }
        step(&f.forge).unwrap();
        let sha = |i: usize| entry(f, NAMES[i]).sha.unwrap();
        let (a, b, top) = (sha(0), sha(1), sha(2));
        assert_eq!(spooled(f, &top), 1);
        taken(f);
        note(f, &top, "refs/heads/agent/mf-3-c", "fail", 41, &[("ci/test", "fail", &format!("{T} (run 41)"), None), ("ci/lint", "pass", "", None)]);
        (a, b, top)
    }

    fn held(f: &Fx) -> bool {
        NAMES.iter().all(|n| {
            let e = entry(f, n);
            e.state == "rebased" && e.why.starts_with("held: main fails the same way")
        })
    }

    #[test]
    fn a_batch_failing_as_main_does_is_held_not_searched_or_dropped_and_runs_again_when_main_passes() {
        let f = fx();
        let (a, b, top) = failed_batch(&f);
        let main = main_sha(&f);
        // main's own run of ci/test failed the same way, in a run of its own.
        note(&f, &main, MAIN, "fail", 40, &[("ci/test", "fail", &format!("{T} (run 40)"), None), ("ci/lint", "pass", "", Some(30))]);
        step(&f.forge).unwrap();
        step(&f.forge).unwrap();
        assert!(held(&f), "{:?}", NAMES.map(|n| entry(&f, n).why));
        assert!(entry(&f, NAMES[0]).why.contains(&format!("(run 40 on {})", &main[..12])), "{}", entry(&f, NAMES[0]).why);
        assert_eq!((spooled(&f, &a), spooled(&f, &b), spooled(&f, &top)), (0, 0, 0), "no search and no new run while held");
        assert!(crate::store::queue_failure_seen(&crate::store::open(&f.forge.root.dir).unwrap(), "r", &top, 0).unwrap().0, "no batch_failed was told");
        // main's own head goes green (it was flaky): the held top runs again, not searched.
        note(&f, &main, MAIN, "pass", 42, &[("ci/test", "pass", "", None), ("ci/lint", "pass", "", Some(30))]);
        step(&f.forge).unwrap();
        assert_eq!((spooled(&f, &a), spooled(&f, &b), spooled(&f, &top)), (0, 0, 1), "the batch runs again whole");
        step(&f.forge).unwrap();
        assert_eq!(spooled(&f, &b), 0, "its old failure starts no search");
        assert!(entry(&f, NAMES[1]).why.contains("in the run of 3 branches"), "the batch runs again as one: {}", entry(&f, NAMES[1]).why);
        // Its new run fails again, with main green: that failure is the batch's own, searched.
        taken(&f);
        note(&f, &top, "refs/heads/agent/mf-3-c", "fail", 43, &[("ci/test", "fail", &format!("{T} (run 43)"), None)]);
        step(&f.forge).unwrap();
        assert_eq!(spooled(&f, &a), 1, "searched now: the first half runs");
    }

    #[test]
    fn a_held_batch_is_rebuilt_on_main_and_runs_again_when_main_moves() {
        let f = fx();
        let (_, _, top) = failed_batch(&f);
        let main = main_sha(&f);
        note(&f, &main, MAIN, "fail", 40, &[("ci/test", "fail", &format!("{T} (run 40)"), None)]);
        step(&f.forge).unwrap();
        assert!(held(&f));
        f.commit("main", Some("main"), "the-fix");
        step(&f.forge).unwrap();
        let rebuilt = entry(&f, NAMES[2]).sha.unwrap();
        assert_ne!(rebuilt, top, "rebuilt on the new main");
        assert_eq!(spooled(&f, &rebuilt), 1, "and run again");
        assert!(load_hold(&f.forge, "r").unwrap().is_none(), "the hold ended with its main");
    }

    #[test]
    fn a_failure_main_does_not_share_is_searched_as_before() {
        let f = fx();
        let (a, _, _) = failed_batch(&f);
        let main = main_sha(&f);
        note(&f, &main, MAIN, "fail", 40, &[("ci/test", "fail", "step 3 (tests) failed: test other::thing ... FAILED", None)]);
        step(&f.forge).unwrap();
        assert!(!held(&f));
        assert_eq!(spooled(&f, &a), 1, "the search starts");
        // And with main green, likewise (a second repo state: a fresh fixture).
        let f = fx();
        let (a, _, _) = failed_batch(&f);
        let main = main_sha(&f);
        note(&f, &main, MAIN, "pass", 40, &[("ci/test", "pass", "", None)]);
        step(&f.forge).unwrap();
        assert_eq!(spooled(&f, &a), 1, "main passes T: searched");
    }

    #[test]
    fn a_main_green_only_by_a_reused_result_is_run_alone_and_holds_before_any_drop_when_it_fails_the_same_way() {
        // The incident: main's ci/test kept the pre-merge pass of run 8402, so its note was green.
        let f = fx();
        let (a, b, top) = failed_batch(&f);
        let main = main_sha(&f);
        note(&f, &main, MAIN, "pass", 40, &[("ci/test", "pass", "", Some(8402))]);
        step(&f.forge).unwrap();
        let check = git::resolve(&f.bare, CHECK_REF).unwrap().expect("main runs alone");
        assert_eq!(git::resolve(&f.bare, &format!("{check}^")).unwrap().as_deref(), Some(main.as_str()), "on main");
        assert!(same_tree(&f.bare, &check, &main), "with main's tree");
        assert_eq!((spooled(&f, &check), spooled(&f, &a)), (1, 1), "main alone runs beside the search's first step");
        step(&f.forge).unwrap();
        assert_eq!(spooled(&f, &check), 1, "spooled once");
        assert_eq!(checks(&f.forge), vec![("r".to_string(), check.clone())], "its run is the queue's: not cancelled as unneeded");
        // The search's first step fails on main the same way: it would drop a, but main's verdict
        // is still awaited.
        taken(&f);
        note(&f, &a, "refs/heads/agent/mf-1-a", "fail", 45, &[("ci/test", "fail", &format!("{T} (run 45)"), None)]);
        step(&f.forge).unwrap();
        step(&f.forge).unwrap();
        let e = entry(&f, NAMES[0]);
        assert_eq!(e.state, "rebased", "no drop while main's verdict is pending: {e:?}");
        assert!(e.why.contains("waiting for main's own verdict"), "{}", e.why);
        note(&f, &check, "refs/heads/agent/mf-3-c", "fail", 44, &[("ci/test", "fail", &format!("{T} (run 44)"), None), ("ci/lint", "pass", "", None)]);
        step(&f.forge).unwrap();
        assert!(held(&f), "{:?}", NAMES.map(|n| entry(&f, n).why));
        assert!(entry(&f, NAMES[0]).why.contains("(run 44 on"), "{}", entry(&f, NAMES[0]).why);
        assert_eq!((spooled(&f, &a), spooled(&f, &b), spooled(&f, &top)), (0, 0, 0));
    }

    #[test]
    fn a_real_failures_search_is_not_delayed_by_main_alone_and_drops_once_main_passes() {
        let f = fx();
        let (a, _, _) = failed_batch(&f);
        let main = main_sha(&f);
        note(&f, &main, MAIN, "pass", 40, &[("ci/test", "pass", "", Some(8402))]);
        step(&f.forge).unwrap();
        let check = git::resolve(&f.bare, CHECK_REF).unwrap().unwrap();
        assert_eq!(spooled(&f, &a), 1, "the search starts at once");
        taken(&f);
        note(&f, &a, "refs/heads/agent/mf-1-a", "fail", 45, &[("ci/test", "fail", "step 3 (tests) failed: test a::own ... FAILED", None)]);
        step(&f.forge).unwrap();
        assert_eq!(entry(&f, NAMES[0]).state, "rebased", "found, but kept until main's verdict");
        note(&f, &check, "refs/heads/agent/mf-3-c", "pass", 44, &[("ci/test", "pass", "", None)]);
        step(&f.forge).unwrap();
        let e = entry(&f, NAMES[0]);
        assert_eq!(e.state, "dropped", "main passed: the culprit goes: {e:?}");
        assert!(e.why.contains("a::own"), "{}", e.why);
        step(&f.forge).unwrap();
        assert_eq!(git::resolve(&f.bare, CHECK_REF).unwrap().as_deref(), Some(check.as_str()), "main alone ran once for this main");
        assert_eq!(spooled(&f, &check), 1, "and was spooled once");
    }

    #[test]
    fn a_fix_queued_first_runs_alone_on_main_and_merges_while_the_queue_holds() {
        let f = fx();
        let (_, _, top) = failed_batch(&f);
        let main = main_sha(&f);
        note(&f, &main, MAIN, "fail", 40, &[("ci/test", "fail", &format!("{T} (run 40)"), None)]);
        step(&f.forge).unwrap();
        assert!(held(&f));
        f.commit("agent/mf-9-fix", Some("main"), "fix");
        f.commit("agent/mf-8-other", Some("main"), "other");
        add(&f.forge, &f.owner, "r", &["agent/mf-8-other".to_string(), "agent/mf-9-fix".to_string()], true).unwrap();
        first(&f.forge, &f.owner, "r", &["agent/mf-9-fix".to_string()]).unwrap();
        step(&f.forge).unwrap();
        let fix = entry(&f, "agent/mf-9-fix");
        let cand = fix.sha.clone().unwrap();
        assert_eq!((fix.state.as_str(), fix.base.as_deref()), ("rebased", Some(main.as_str())), "alone on main: {fix:?}");
        assert_eq!(spooled(&f, &cand), 1);
        assert!(held(&f), "the batch stays held: {:?}", NAMES.map(|n| entry(&f, n).why));
        assert_eq!(entry(&f, "agent/mf-8-other").state, "queued", "others wait");
        assert!(entry(&f, "agent/mf-8-other").why.contains("holds"), "{}", entry(&f, "agent/mf-8-other").why);
        note(&f, &cand, "refs/heads/agent/mf-9-fix", "pass", 45, &[("ci/test", "pass", "", None)]);
        step(&f.forge).unwrap();
        assert_eq!(entry(&f, "agent/mf-9-fix").state, "merged");
        assert_eq!(main_sha(&f), cand, "main moved to the fix");
        step(&f.forge).unwrap();
        let rebuilt = entry(&f, NAMES[2]).sha.unwrap();
        assert_ne!(rebuilt, top, "the held batch is rebuilt on the fix");
        assert_eq!(entry(&f, NAMES[0]).base.as_deref(), Some(cand.as_str()));
    }

    #[test]
    fn entering_a_hold_tells_the_owner_and_each_held_branchs_agent_once() {
        let f = fx();
        let (url, got) = crate::testfx::fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let out = f.d.path().join("notify.out");
        let script = f.d.path().join("notify.sh");
        std::fs::write(&script, "#!/bin/sh\nprintf '[%s %s]\\n' \"$MF_EVENT\" \"$MF_REPO\" >> \"$1\"\ncat >> \"$1\"\n").unwrap();
        std::fs::write(f.forge.root.dir.join("notify.toml"), format!("command = [\"sh\", {:?}, {:?}]\n", script.to_str().unwrap(), out.to_str().unwrap())).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", crate::wake::WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        for b in NAMES {
            crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{b}"), "dev1").unwrap();
        }
        failed_batch(&f);
        let main = main_sha(&f);
        note(&f, &main, MAIN, "fail", 40, &[("ci/test", "fail", &format!("{T} (run 40)"), None)]);
        step(&f.forge).unwrap();
        step(&f.forge).unwrap();
        crate::testfx::messages(&got, 3);
        std::thread::sleep(Duration::from_millis(300));
        let told: Vec<serde_json::Value> = got.lock().unwrap().clone().into_iter().filter(|m| m["body"]["kind"] == "queue_held").collect();
        assert_eq!(told.len(), 3, "each held branch's agent, once: {told:?}");
        assert!(got.lock().unwrap().iter().all(|m| m["body"]["kind"] != "batch_failed"), "no batch_failed");
        let body = &told[0]["body"];
        assert_eq!(told[0]["to"], "spiffe://t/z/wicket-dev/a/dev1");
        assert_eq!(body["main_run"], 40, "{body}");
        assert!(body["line"].as_str().unwrap_or("").contains("checkout_keeps_lfs"), "{body}");
        assert_eq!(body["branches"], json!(NAMES), "{body}");
        assert!(body.get("not_yours").is_none(), "no batch_failed went out, so nothing to take back: {body}");
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let text = loop {
            let text = std::fs::read_to_string(&out).unwrap_or_default();
            if text.contains("[queue_held r]") {
                break text;
            }
            assert!(std::time::Instant::now() < deadline, "notify.toml got only: {text:?}");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(text.contains("checkout_keeps_lfs") && text.contains("agent/mf-1-a"), "{text}");
        assert_eq!(text.matches("[queue_held r]").count(), 1, "the owner hears once: {text}");
    }

    #[test]
    fn a_hold_after_a_batch_failed_tells_its_authors_the_failure_is_not_theirs() {
        let f = fx();
        let (url, got) = crate::testfx::fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", crate::wake::WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        for b in NAMES {
            crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{b}"), "dev1").unwrap();
        }
        failed_batch(&f);
        let main = main_sha(&f);
        note(&f, &main, MAIN, "pass", 40, &[("ci/test", "pass", "", Some(8402))]);
        step(&f.forge).unwrap();
        let failed = crate::testfx::messages(&got, 3);
        assert_eq!(failed.iter().filter(|m| m["body"]["kind"] == "batch_failed").count(), 3, "the search began, telling its authors: {failed:?}");
        let check = git::resolve(&f.bare, CHECK_REF).unwrap().unwrap();
        note(&f, &check, "refs/heads/agent/mf-3-c", "fail", 44, &[("ci/test", "fail", &format!("{T} (run 44)"), None)]);
        step(&f.forge).unwrap();
        assert!(held(&f));
        crate::testfx::messages(&got, 6);
        let held_msgs: Vec<serde_json::Value> = got.lock().unwrap().iter().filter(|m| m["body"]["kind"] == "queue_held").cloned().collect();
        assert_eq!(held_msgs.len(), 3, "{held_msgs:?}");
        for m in &held_msgs {
            assert_eq!(m["body"]["not_yours"], true, "{m}");
            assert!(m["body"]["note"].as_str().unwrap_or("").contains("isn't your branch's"), "{m}");
        }
    }

    #[test]
    fn a_release_runs_the_whole_batch_again_and_drops_no_branch_on_a_search_step_main_failed() {
        // Review of mf-zy1d (finding 1): the search's first step failed as main does, the queue
        // held, then main's own run passed (flaky). That step's old failure is main's, not a's.
        let f = fx();
        let (a, _, top) = failed_batch(&f);
        let main = main_sha(&f);
        note(&f, &main, MAIN, "pass", 40, &[("ci/test", "pass", "", Some(8402))]);
        step(&f.forge).unwrap();
        let check = git::resolve(&f.bare, CHECK_REF).unwrap().unwrap();
        taken(&f);
        note(&f, &a, "refs/heads/agent/mf-1-a", "fail", 45, &[("ci/test", "fail", &format!("{T} (run 45)"), None)]);
        step(&f.forge).unwrap();
        note(&f, &check, "refs/heads/agent/mf-3-c", "fail", 44, &[("ci/test", "fail", &format!("{T} (run 44)"), None)]);
        step(&f.forge).unwrap();
        assert!(held(&f));
        note(&f, &main, MAIN, "pass", 46, &[("ci/test", "pass", "", None)]);
        step(&f.forge).unwrap();
        step(&f.forge).unwrap();
        let e = entry(&f, NAMES[0]);
        assert_eq!(e.state, "rebased", "a is not dropped for main's failure: {e:?}");
        assert_eq!((spooled(&f, &a), spooled(&f, &top)), (0, 1), "the whole batch runs again from its top");
        let old = f.forge.ci_note(&f.bare, &a).unwrap().unwrap();
        assert_eq!(old.status, "superseded", "{old:?}");
    }

    #[test]
    fn a_second_failure_on_the_same_main_is_compared_with_main_again() {
        // Review of mf-zy1d (finding 2): main fails on U; the batch's first failure is a real
        // culprit's T, so it is searched and a dropped. The rest, rebuilt on the same main, fails
        // only on U, exactly as main does: held, not searched.
        let f = fx();
        let (a, _, _) = failed_batch(&f);
        let main = main_sha(&f);
        let u = "step 3 (tests) failed: test other::thing ... FAILED";
        note(&f, &main, MAIN, "fail", 40, &[("ci/test", "fail", &format!("{u} (run 40)"), None)]);
        step(&f.forge).unwrap();
        assert_eq!(spooled(&f, &a), 1, "T isn't main's U: searched");
        taken(&f);
        note(&f, &a, "refs/heads/agent/mf-1-a", "fail", 45, &[("ci/test", "fail", &format!("{T} (run 45)"), None)]);
        step(&f.forge).unwrap();
        step(&f.forge).unwrap();
        assert_eq!(entry(&f, NAMES[0]).state, "dropped");
        let top = entry(&f, NAMES[2]).sha.unwrap();
        taken(&f);
        note(&f, &top, "refs/heads/agent/mf-3-c", "fail", 47, &[("ci/test", "fail", &format!("{u} (run 47)"), None)]);
        step(&f.forge).unwrap();
        step(&f.forge).unwrap();
        let st: Vec<String> = NAMES[1..].iter().map(|n| format!("{} {}", entry(&f, n).state, entry(&f, n).why)).collect();
        assert!(NAMES[1..].iter().all(|n| entry(&f, n).state == "rebased" && entry(&f, n).why.starts_with("held: main fails the same way")), "{st:?}");
    }
}
