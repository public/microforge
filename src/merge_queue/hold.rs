//! The queue holds while main fails the same way (mf-zy1d, 2026-12-22: main went red in CI job
//! checkouts, mf-shve, and batch 8427's six branches failed only on that test; the search then
//! retested and dropped innocent branches one by one, burning CI ahead of the fix).
//!
//! When a candidate's run fails before any search (a batch's top, or a single candidate on main),
//! the queue first asks whether main fails the same way: the same failing jobs, with the same first
//! failure line normalised as the drop streak reads it (`normalize_line`). Main's head note is not
//! enough by itself: in the incident it was green because main's ci/test kept the pre-merge result
//! of the batch's run. So main's note passes those jobs only when every one's pass is from a run
//! newer than the failed candidate's run (kept from an earlier run or not: mf-pmqn); otherwise the
//! queue runs main alone once per main (a commit with main's tree on main, under `refs/mf/hold/main`),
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

/// How many times a failed-as-infrastructure run of main alone is run again before the queue holds.
const INFRA_RESPOOLS: u32 = 3;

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
    /// Whether the run of main alone was run again once after it failed (mf-cm98): one failed
    /// run is no proof that main stays red (a box that timed out, a busy disk).
    retried: bool,
    /// How many times main alone was run again after failing only as infrastructure (mf-pmqn).
    respools: u32,
    /// When it began (unix seconds, mf-pg06.8); 0 in a hold an older mf saved.
    at: i64,
}

fn table(c: &rusqlite::Connection) -> Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS queue_hold (
            repo TEXT PRIMARY KEY, main TEXT NOT NULL, state TEXT NOT NULL, failed TEXT NOT NULL, ids TEXT NOT NULL,
            check_sha TEXT, told INTEGER NOT NULL)",
    )?;
    crate::store::add_column(c, "queue_hold", "retried", "INTEGER")?;
    crate::store::add_column(c, "queue_hold", "respools", "INTEGER")?;
    crate::store::add_column(c, "queue_hold", "at", "INTEGER")?;
    Ok(())
}

fn load_hold(forge: &Forge, repo: &str) -> Result<Option<Hold>> {
    let c = db(forge)?;
    table(&c)?;
    let row = c
        .query_row("SELECT main, state, failed, ids, check_sha, told, retried, respools, at FROM queue_hold WHERE repo = ?1", [repo], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, Option<String>>(4)?, r.get::<_, i64>(5)?, r.get::<_, Option<i64>>(6)?, r.get::<_, Option<i64>>(7)?, r.get::<_, Option<i64>>(8)?))
        })
        .optional()?;
    Ok(row.map(|(main, state, failed, ids, check, told, retried, respools, at)| Hold { main, state, failed, ids: serde_json::from_str(&ids).unwrap_or_default(), check, told: told != 0, retried: retried.unwrap_or(0) != 0, respools: respools.unwrap_or(0) as u32, at: at.unwrap_or(0) }))
}

/// For the queue's sentences (mf-pg06.8): whether it holds (else it still asks main), the commit
/// whose run of main it goes by, and since when.
pub(crate) fn waits(forge: &Forge, repo: &str) -> Option<(bool, String, i64)> {
    let h = load_hold(forge, repo).ok().flatten()?;
    let held = match h.state.as_str() {
        "held" => true,
        "checking" => false,
        _ => return None,
    };
    Some((held, h.check.unwrap_or(h.main), h.at))
}

fn save_hold(forge: &Forge, repo: &str, h: &Hold) -> Result<()> {
    let c = db(forge)?;
    table(&c)?;
    c.execute(
        "INSERT INTO queue_hold (repo, main, state, failed, ids, check_sha, told, retried, respools, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(repo) DO UPDATE SET main = excluded.main, state = excluded.state, failed = excluded.failed, ids = excluded.ids,
         check_sha = excluded.check_sha, told = excluded.told, retried = excluded.retried, respools = excluded.respools, at = excluded.at",
        rusqlite::params![repo, h.main, h.state, h.failed, serde_json::to_string(&h.ids)?, h.check, h.told as i64, h.retried as i64, h.respools as i64, h.at],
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
    /// The run of main alone failed only as infrastructure: no evidence about main (mf-pmqn). It
    /// is run again, up to INFRA_RESPOOLS times, then the queue holds and says so. `infra_only`
    /// also takes "timed out after" and "ended without a status" (a box that started and ran
    /// tests, so a hung test or an out-of-memory regression on main looks the same): the limit is
    /// what keeps those from stalling the queue for ever; a box that never started is plain infra.
    Infra(Box<CiNote>),
}

/// A passing note on main's commit counts as a pass only when each of `jobs` passed in a run newer
/// than the failed candidate's run `after` (kept from an earlier run or not, mf-pmqn): that is
/// evidence from after the failure. A pass older than the failure (a merge's run of main keeping its
/// candidate's pre-merge pass, the mf-zy1d incident) says nothing. A failing or running note counts
/// where it ran `jobs` itself (none kept from an earlier run). It may be main's own run, or the run that
/// tested the commit as a queue candidate before main moved to it (a search's pass that merged):
/// either ran those jobs on this very tree. Then the run of main alone, if there is one.
fn main_says(ci: &dyn CiResults, main: &str, jobs: &[String], after: u64, check: Option<&str>) -> Result<MainSays> {
    if let Some(n) = ci.result(main)?.filter(|n| n.sha == main) {
        // Main's own note passes those jobs on main's commit: that is a pass, whether this run
        // ran them or kept them from an earlier run of the same jobs (mf-pmqn).
        if n.status == "pass" && jobs.iter().all(|j| n.jobs.iter().any(|x| &x.job == j && x.status == "pass" && x.run.unwrap_or(n.run) > after)) {
            return Ok(MainSays::Pass);
        }
        // A failure that is only infrastructure says nothing of main: the run of main alone, if
        // there is one, decides (mf-rrc5: answering Unknown here, before the check, made a new run
        // of main alone every queue step: 811 runs on 23 Dec while main's deploy runner was down).
        let infra = matches!(n.status.as_str(), "fail" | "error") && infra_only(&n);
        let ran_them = jobs.iter().all(|j| n.jobs.iter().any(|x| &x.job == j && x.run.is_none_or(|r| r == n.run)));
        let pending = !infra && matches!(n.status.as_str(), "queued" | "running");
        if pending && n.jobs.iter().filter(|x| jobs.contains(&x.job)).all(|x| x.run.is_none_or(|r| r == n.run)) {
            return Ok(MainSays::Pending);
        }
        if ran_them && !infra {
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
        Some(n) if matches!(n.status.as_str(), "fail" | "error") && infra_only(&n) => MainSays::Infra(Box::new(n)),
        Some(n) if matches!(n.status.as_str(), "fail" | "error") => MainSays::Fail(Box::new(n)),
        Some(_) | None => MainSays::Pending,
    })
}

/// Whether `check` is a run of main alone on `main` that is still to decide: waiting in the spool,
/// taken by a worker, or with a note that is queued, running or none yet (mf-rrc5).
fn check_pending(forge: &Forge, name: &str, ci: &dyn CiResults, repo: &Path, check: &str, main: &str) -> Result<bool> {
    if !one_commit_on(repo, check, main) {
        return Ok(false);
    }
    if crate::store::spool_holds(&crate::store::open(&forge.root.dir)?, name, check)? || crate::ci_drain::in_flight_now(name, check) {
        return Ok(true);
    }
    Ok(match ci.result(check)?.filter(|n| n.sha == check) {
        None => true,
        Some(n) => matches!(n.status.as_str(), "queued" | "running"),
    })
}

/// A commit with main's tree on main, under CHECK_REF, spooled as the queue's own run. Never a
/// second one while `current`, a run of main alone on this main, is still to decide (mf-rrc5):
/// that one is kept and returned.
fn run_main_alone(forge: &Forge, name: &str, seams: &QueueSeams, repo: &Path, main: &str, git_ref: &str, current: Option<&str>) -> Result<String> {
    if let Some(c) = current
        && check_pending(forge, name, seams.ci, repo, c, main)?
    {
        spool_check(forge, name, git_ref, c)?;
        return Ok(c.to_string());
    }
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

fn failure_in_question<'a>(ci: &dyn CiResults, _q: &[Entry], rest: &'a [Link]) -> Result<Option<&'a Link>> {
    let Some((last, below)) = rest.split_last() else { return Ok(None) };
    if !matches!(last.2.as_deref(), Some("fail" | "error")) || below.iter().any(|(_, _, st)| st.is_some()) {
        return Ok(None);
    }
    let Some(n) = ci.result(&last.1)?.filter(|n| n.sha == last.1) else { return Ok(None) };
    // mf's own setup, or a run that errored on infrastructure, is run again, not compared (mf-cgr,
    // mf-gdya). A real failure after such runs again is compared as any.
    if mf_setup_only(&n) {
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
pub(super) fn hold_step(
    forge: &Forge,
    name: &str,
    seams: &QueueSeams,
    repo: &Path,
    q: &mut [Entry],
    idx: &[usize],
    chain: &[Link],
    merged: usize,
    main: Option<&str>,
    batch: &mut BatchSize,
    settings: &crate::repoconf::MergeQueueSettings,
) -> Result<Step> {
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
    first_lane(forge, name, seams, repo, q, idx, &h, main, batch, settings)?;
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

/// What the hold says while main alone is being run again after failing only as infrastructure.
pub(super) fn infra_note(forge: &Forge, name: &str) -> Option<String> {
    let h = load_hold(forge, name).ok().flatten()?;
    (h.respools > 0 && h.state != "held").then(|| format!("main alone failed only as infrastructure; run again, {} of {INFRA_RESPOOLS}", h.respools))
}

/// The failure at the front that would have been dropped this step, said to wait for main (and, if
/// main alone is being run again after an infrastructure failure, that).
pub(super) fn waiting_front(q: &mut [Entry], chain: &[Link], merged: usize, infra: Option<&str>) {
    if let Some((i, _, st)) = chain.get(merged)
        && matches!(st.as_deref(), Some("fail" | "error"))
    {
        q[*i].why = "its candidate failed; waiting for main's own verdict on that failure before dropping it".into();
    }
    // Every standing entry says why main's verdict is still awaited.
    if let Some(note) = infra {
        for (i, _, _) in chain.iter().skip(merged) {
            q[*i].why = format!("{}; {note}", q[*i].why);
        }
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
        (Some(h), Some(f)) if h.state == "clear" && f.1 != h.failed => Start::Work(Hold { main: main.to_string(), state: "checking".into(), failed: f.1.clone(), ids: rest.iter().map(|(i, _, _)| q[*i].id).collect(), check: h.check, told: false, retried: false, respools: 0, at: chrono::Utc::now().timestamp() }),
        (Some(h), _) if h.state == "clear" => Start::Proceed,
        (Some(h), _) => Start::Work(h),
        (None, None) => Start::Proceed,
        (None, Some(f)) => Start::Work(Hold { main: main.to_string(), state: "checking".into(), failed: f.1.clone(), ids: rest.iter().map(|(i, _, _)| q[*i].id).collect(), check: None, told: false, retried: false, respools: 0, at: chrono::Utc::now().timestamp() }),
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
    let says = main_says(seams.ci, main, &failure.0, failed_note.run, h.check.as_deref())?;
    // A held hold rests on the run of main alone when main's own note has no pass of those jobs
    // from after the failure: that one failed run is run again, once, by itself
    // (mf-cm98). Its verdict then decides: a pass releases the hold, a second failure keeps it.
    // Until that run has started, the old failure is no verdict.
    if h.state == "held"
        && let Some(check) = h.check.clone()
        && h.retried
        && crate::store::spool_holds(&crate::store::open(&forge.root.dir)?, name, &check)?
    {
        save_hold(forge, name, h)?;
        return Ok(Judged::Waiting);
    }
    if h.state == "held"
        && !h.retried
        && let (MainSays::Fail(m), Some(check)) = (&says, h.check.clone())
        && m.sha == check
    {
        h.retried = true;
        save_hold(forge, name, h)?;
        spool_check(forge, name, &held_ref, &check)?;
        return Ok(Judged::Waiting);
    }
    Ok(match says {
        // Run again, by itself, a few times (mf-pmqn); each says so on the held entries, and the
        // last says what ends it. While a rerun waits in the spool the old failure is no news.
        MainSays::Infra(m) => {
            let Some(c) = h.check.clone() else { return Ok(Judged::Waiting) };
            let at = &main[..12.min(main.len())];
            let said = m.jobs.iter().find_map(|j| j.summary.clone()).unwrap_or_default();
            if crate::store::spool_holds(&crate::store::open(&forge.root.dir)?, name, &c)? || crate::ci_drain::in_flight_now(name, &c) {
                save_hold(forge, name, h)?;
                return Ok(Judged::Waiting);
            }
            if h.respools < INFRA_RESPOOLS {
                h.respools += 1;
                save_hold(forge, name, h)?;
                spool_check(forge, name, &held_ref, &c)?;
                say(q, &h.ids, &format!("main alone failed only as infrastructure (run {}: {said}); run again, {} of {INFRA_RESPOOLS}", m.run, h.respools));
                return Ok(Judged::Waiting);
            }
            h.state = "held".into();
            save_hold(forge, name, h)?;
            Judged::Hold(format!(
                "held: main alone failed only as infrastructure {INFRA_RESPOOLS} times (last run {}: {said}) and is not run again by itself. Releases when main passes {} on {at}, when main moves, or when an owner runs `mf queue release -m <why>` (`--rerun` runs main alone again)",
                m.run,
                failure.0.join(", ")
            ))
        }
        MainSays::Pass if h.state == "held" => {
            release(forge, name, seams, q, h)?;
            Judged::Took
        }
        MainSays::Fail(m) if failure_of(&m) == failure => {
            let first = !h.told;
            h.state = "held".into();
            h.told = true;
            save_hold(forge, name, h)?;
            let why = format!(
                "held: main fails the same way (run {} on {}); waiting for main. Releases when main passes {} on {}, when main moves (a fix merges), or when an owner runs `mf queue release -m <why>`",
                m.run,
                &main[..12.min(main.len())],
                failure.0.join(", "),
                &main[..12.min(main.len())]
            );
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
            h.check = Some(run_main_alone(forge, name, seams, repo, main, &held_ref, h.check.as_deref())?);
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

/// An owner ends a repo's hold by hand (mf-pmqn), saying why: the batch runs again whole, as when
/// main passes (`rerun` false), or main alone is run once more and decides (`rerun` true).
/// Audited with who and why, and said on the held entries, which `mf queue` shows.
pub fn owner_release(forge: &Forge, p: &Principal, repo: &str, why: &str, rerun: bool) -> Result<Value> {
    if p.role != Role::Owner || !p.may_use(repo) {
        bail!("only an owner may release {repo}'s hold");
    }
    let why = why.trim();
    if why.is_empty() {
        bail!("say why the hold is released (-m)");
    }
    let r = forge.repo(repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let _g = FILE.lock().unwrap();
    let Some(mut h) = load_hold(forge, repo)?.filter(|h| matches!(h.state.as_str(), "checking" | "held")) else {
        // No hold on main: --rerun runs the candidates waiting to run again after an
        // infrastructure error now (mf-gdya).
        if rerun {
            return rerun_infra(forge, p, repo, &r, why);
        }
        bail!("{repo}'s merge queue holds nothing: nothing is held")
    };
    let mut q = load(forge)?;
    let before = q.clone();
    let refs = crate::refs::BareRefs::new(&r);
    let ci = crate::ci_results::CiNotes::new(forge, &r);
    let changes = crate::change_requests::MfChangeRequests::new(&forge.root, repo, &r);
    let approvals = crate::approvals::MfApprovals::new(&forge.root);
    let seams = QueueSeams { refs: &refs, ci: &ci, changes: &changes, approvals: &approvals };
    let held_ref = q.iter().find(|e| e.sha.as_deref() == Some(h.failed.as_str())).map(|e| e.git_ref.clone()).unwrap_or_else(|| MAIN.to_string());
    let who = p.actor();
    match (rerun, h.check.clone()) {
        (true, Some(check)) => {
            h.retried = true;
            h.respools = 0;
            save_hold(forge, repo, &h)?;
            spool_check(forge, repo, &held_ref, &check)?;
            say(&mut q, &h.ids, &format!("held: {who} had main run again alone ({why}); its verdict decides"));
        }
        (true, None) => bail!("{repo}'s hold has no run of main alone to rerun: release it instead"),
        (false, _) => {
            release(forge, repo, &seams, &mut q, &mut h)?;
            say(&mut q, &h.ids, &format!("hold released by {who}: {why}; the batch runs again"));
        }
    }
    let changed: Vec<&Entry> = q.iter().zip(before.iter()).filter(|(a, b)| a != b).map(|(a, _)| a).collect();
    if !changed.is_empty() {
        save_changed(forge, &changed)?;
    }
    forge.audit(&r, p, "merge_queue_hold_release", json!({ "why": why, "rerun": rerun, "main": h.main, "failed": h.failed, "held": h.ids }));
    crate::base::mark_queue_dirty(&forge.root.dir, repo);
    Ok(json!({ "repo": repo, "released_by": who, "why": why, "rerun": rerun, "main": h.main }))
}

/// An owner's `mf queue release --rerun` with no hold (mf-gdya): every open candidate of `repo`
/// whose run errored on infrastructure, and that waits to run again, runs again now. Audited, and
/// said on each entry; refused when none waits so.
fn rerun_infra(forge: &Forge, p: &Principal, repo: &str, r: &Path, why: &str) -> Result<Value> {
    let mut q = load(forge)?;
    let ci = crate::ci_results::CiNotes::new(forge, r);
    let c = crate::store::open(&forge.root.dir)?;
    let who = p.actor();
    let mut ran: Vec<String> = vec![];
    for e in q.iter_mut().filter(|e| e.repo == repo && e.open() && e.state == "rebased") {
        let Some(cand) = e.sha.clone() else { continue };
        if ci_status_of(&ci, &cand, &e.added, e.died)?.as_deref() != Some(INFRA) || crate::store::spool_holds(&c, repo, &cand)? || crate::ci_drain::in_flight_now(repo, &cand) {
            continue;
        }
        e.retests += 1;
        spool_candidate(forge, e)?;
        e.why = format!("{who} had it run again after an infrastructure error ({why})");
        save_changed(forge, &[&*e])?;
        ran.push(e.git_ref.clone());
    }
    if ran.is_empty() {
        bail!("{repo}'s merge queue holds nothing and no candidate waits to run again after an infrastructure error");
    }
    forge.audit(r, p, "merge_queue_infra_rerun", json!({ "why": why, "refs": ran }));
    crate::base::mark_queue_dirty(&forge.root.dir, repo);
    Ok(json!({ "repo": repo, "released_by": who, "why": why, "rerun": true, "ran": ran }))
}

/// While the queue holds, the first open entry queued --first (and not held) is built alone on
/// main and runs; its pass merges in the step's merges (it stands on main), which moves main and
/// releases the hold. Every other entry waits.
#[allow(clippy::too_many_arguments)]
fn first_lane(
    forge: &Forge,
    name: &str,
    seams: &QueueSeams,
    repo: &Path,
    q: &mut [Entry],
    idx: &[usize],
    h: &Hold,
    main: &str,
    batch: &mut BatchSize,
    settings: &crate::repoconf::MergeQueueSettings,
) -> Result<()> {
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
    let others: Vec<String> = branch_heads(q, name).into_iter().filter(|(r, _)| *r != q[i].git_ref).map(|(_, h)| h).collect();
    let e = &mut q[i];
    let Some(head) = seams.refs.resolve(&e.git_ref)? else {
        drop_entry(forge, name, seams, repo, e, None, "the branch is gone".into());
        return Ok(());
    };
    if drop_unrelated(forge, name, seams, repo, e, main, &head)? {
        return Ok(());
    }
    let pusher = pusher_of(forge, name, &e.git_ref);
    let records = crate::store::open(&forge.root.dir)?;
    let (entry, git_ref) = (e.id, e.git_ref.clone());
    // Alone on main: it holds nothing but itself.
    let mut note = |cand: &str| {
        let source = crate::queue_inputs::Source { git_ref: git_ref.clone(), head: head.clone(), candidate: cand.to_string() };
        crate::queue_inputs::record(&records, name, entry, cand, main, source, Some(vec![]))?;
        Ok(())
    };
    let cand = match rebuild_candidate(repo, seams.refs, e, &head, &Some(main.to_string()), Some(main), None, &others, pusher.as_deref(), &mut note)? {
        Ok(c) => c,
        Err(files) => {
            drop_entry(forge, name, seams, repo, e, Some(&head), format!("conflicts with main: {}", files.join(", ")));
            return Ok(());
        }
    };
    reuse_head_ci(seams.ci, repo, e, &head, &cand)?;
    match ci_status_of(seams.ci, &cand, &e.added, e.died)?.as_deref() {
        None => {
            spool_candidate(forge, e)?;
            e.why = "queued first while the queue holds: tested alone on main".into();
        }
        Some("fail" | "error") => {
            let note = seams.ci.result(&cand)?.filter(|n| n.sha == cand);
            let (why, more) = failed_run(&cand, note.as_ref());
            apply_verdict(forge, name, batch, settings, false, Some(&head))?;
            drop_with(forge, name, seams, repo, e, Some(&head), why, more);
        }
        // Errored on infrastructure: run again as itself, never dropped for it (mf-gdya).
        Some(INFRA) => retry_infra(forge, name, seams.ci, repo, e)?,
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
        // mf-pg06.8: the queue's sentence reads which run of main it goes by, and since when.
        let (holds, by, since) = waits(&f.forge, "r").unwrap();
        assert!(holds && by == main && since > 0, "{holds} {by} {since}");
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
        // The incident: main's ci/test kept the pre-merge pass of an older run (30, before the
        // batch's failure in run 41), so its note was green: no evidence, main is run alone.
        let f = fx();
        let (a, b, top) = failed_batch(&f);
        let main = main_sha(&f);
        note(&f, &main, MAIN, "pass", 40, &[("ci/test", "pass", "", Some(30))]);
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

    /// The incident's start: main's note is green by a reused result, main alone ran and failed
    /// the same way, and the batch is held on that one failed run. Returns (a, b, top, main, check).
    fn held_on_main_alone(f: &Fx) -> (String, String, String, String, String) {
        let (a, b, top) = failed_batch(f);
        let main = main_sha(f);
        note(f, &main, MAIN, "pass", 40, &[("ci/test", "pass", "", Some(30))]);
        step(&f.forge).unwrap();
        let check = git::resolve(&f.bare, CHECK_REF).unwrap().expect("main runs alone");
        taken(f);
        note(f, &check, "refs/heads/agent/mf-3-c", "fail", 44, &[("ci/test", "fail", &format!("{T} (run 44)"), None)]);
        step(&f.forge).unwrap();
        assert!(held(f), "{:?}", NAMES.map(|n| entry(f, n).why));
        (a, b, top, main, check)
    }

    #[test]
    fn a_hold_on_one_failed_run_of_main_alone_runs_it_again_once_and_releases_on_pass() {
        // mf-cm98: one failed run (a busy disk) must not hold the queue for good.
        let f = fx();
        let (_, _, top, _, check) = held_on_main_alone(&f);
        step(&f.forge).unwrap();
        assert_eq!(spooled(&f, &check), 1, "main alone runs again, by itself");
        // Until that run starts, the old failure is no verdict; the queue neither drops nor reruns it twice.
        step(&f.forge).unwrap();
        assert_eq!(spooled(&f, &check), 1, "spooled once");
        assert!(NAMES.iter().all(|n| entry(&f, n).state == "rebased"), "nobody dropped while the run again is awaited");
        taken(&f);
        note(&f, &check, "refs/heads/agent/mf-3-c", "pass", 46, &[("ci/test", "pass", "", None)]);
        step(&f.forge).unwrap();
        assert_eq!(spooled(&f, &top), 1, "released: the batch runs again whole");
        assert!(!held(&f));
    }

    #[test]
    fn a_different_failure_after_a_retried_release_gets_its_own_one_rerun() {
        // mf-cm98 review: release() leaves retried set; a new hold starts unretried.
        let f = fx();
        let (a, _, _, _, check) = held_on_main_alone(&f);
        step(&f.forge).unwrap();
        taken(&f);
        note(&f, &check, "refs/heads/agent/mf-3-c", "pass", 46, &[("ci/test", "pass", "", None)]);
        step(&f.forge).unwrap();
        assert!(!held(&f));
        // The first branch is dropped by hand: the rest is rebuilt, and its new top fails otherwise.
        db(&f.forge).unwrap().execute("UPDATE merge_queue SET state = 'dropped' WHERE git_ref = 'refs/heads/agent/mf-1-a'", []).unwrap();
        taken(&f);
        step(&f.forge).unwrap();
        let top = entry(&f, NAMES[2]).sha.unwrap();
        assert_ne!(entry(&f, NAMES[1]).sha.as_deref(), Some(a.as_str()));
        let u = "step 3 (tests) failed: test other::thing ... FAILED";
        taken(&f);
        note(&f, &top, "refs/heads/agent/mf-3-c", "fail", 50, &[("ci/test", "fail", &format!("{u} (run 50)"), None)]);
        note(&f, &check, "refs/heads/agent/mf-3-c", "fail", 51, &[("ci/test", "fail", &format!("{u} (run 51)"), None)]);
        step(&f.forge).unwrap();
        let h = load_hold(&f.forge, "r").unwrap().unwrap();
        assert!(h.state == "held" && !h.retried, "a new hold starts unretried: {h:?}");
        assert!(NAMES[1..].iter().all(|n| entry(&f, n).why.starts_with("held: main fails the same way")), "{:?}", NAMES.map(|n| entry(&f, n).why));
        step(&f.forge).unwrap();
        assert!(load_hold(&f.forge, "r").unwrap().unwrap().retried);
        assert_eq!(spooled(&f, &check), 1, "its own one rerun of main alone");
    }

    #[test]
    fn a_hold_releases_when_mains_head_note_passes_the_jobs_reused_from_an_earlier_run() {
        // mf-pmqn: the night's hold: main's head showed pass with ci/test reused from run 8866.
        let f = fx();
        let (_, _, top, main, _) = held_on_main_alone(&f);
        note(&f, &main, MAIN, "pass", 48, &[("ci/test", "pass", "", Some(8866))]);
        step(&f.forge).unwrap();
        assert_eq!(spooled(&f, &top), 1, "released: the batch runs again");
        assert!(!held(&f));
    }

    #[test]
    fn a_main_check_that_failed_only_as_infrastructure_is_run_again_and_holds_nothing() {
        // mf-pmqn: a box that never started is no evidence that main is broken.
        let f = fx();
        failed_batch(&f);
        step(&f.forge).unwrap();
        let check = git::resolve(&f.bare, CHECK_REF).unwrap().expect("main runs alone");
        taken(&f);
        note(&f, &check, "refs/heads/agent/mf-3-c", "error", 44, &[("ci/test", "error", "starting the job's box: gateway spawn timed out", None)]);
        step(&f.forge).unwrap();
        assert_eq!(spooled(&f, &check), 1, "respooled, not taken as main's verdict");
        assert!(!held(&f), "not held on it");
        assert!(NAMES.iter().all(|n| entry(&f, n).state == "rebased"), "nobody dropped");
        taken(&f);
        note(&f, &check, "refs/heads/agent/mf-3-c", "pass", 45, &[("ci/test", "pass", "", None)]);
        step(&f.forge).unwrap();
        assert!(!held(&f));
    }

    #[test]
    fn a_pass_on_mains_note_older_than_the_failure_is_no_evidence() {
        // mf-pmqn review: a kept pass from before the batch's failure (run 30; it failed in 41) is
        // zy1d's incident, however it is kept.
        let f = fx();
        let (a, _, _) = failed_batch(&f);
        let main = main_sha(&f);
        note(&f, &main, MAIN, "pass", 40, &[("ci/test", "pass", "", Some(30))]);
        step(&f.forge).unwrap();
        assert!(git::resolve(&f.bare, CHECK_REF).unwrap().is_some(), "main runs alone");
        assert_eq!(spooled(&f, &a), 1);
    }

    #[test]
    fn main_alone_failing_only_as_infrastructure_is_run_again_a_few_times_then_holds_and_says_so() {
        let f = fx();
        failed_batch(&f);
        step(&f.forge).unwrap();
        let check = git::resolve(&f.bare, CHECK_REF).unwrap().expect("main runs alone");
        let mut spools = 0;
        for k in 0..INFRA_RESPOOLS + 2 {
            taken(&f);
            note(&f, &check, "refs/heads/agent/mf-3-c", "error", 50 + k as u64, &[("ci/test", "error", "starting the job's box: gateway spawn timed out", None)]);
            step(&f.forge).unwrap();
            spools += spooled(&f, &check);
            if k < INFRA_RESPOOLS {
                let whys: Vec<String> = NAMES.iter().map(|n| entry(&f, n).why).collect();
                assert!(whys.iter().any(|w| w.contains(&format!("run again, {} of {INFRA_RESPOOLS}", k + 1))), "{whys:?}");
            }
        }
        assert_eq!(spools, INFRA_RESPOOLS as i64, "spooled exactly that many times");
        let whys: Vec<String> = NAMES.iter().map(|n| entry(&f, n).why).collect();
        assert!(whys.iter().any(|w| w.contains("only as infrastructure") && w.contains("mf queue release") && w.contains("--rerun")), "{whys:?}");
        assert!(NAMES.iter().all(|n| entry(&f, n).state == "rebased"), "nobody dropped");
        // An owner's rerun starts the count again.
        owner_release(&f.forge, &f.owner, "r", "disk was busy", true).unwrap();
        assert_eq!(load_hold(&f.forge, "r").unwrap().unwrap().respools, 0);
    }

    /// Main's own note failing only as infrastructure: its deploy job's runner stopped answering,
    /// as on 23 Dec (mf-rrc5).
    fn main_infra_only(f: &Fx, main: &str) {
        note(f, main, MAIN, "error", 40, &[("ci/test", "pass", "", None), ("build/deploy", "error", "its runner (runner.deploy-home1) stopped answering", None)]);
    }

    /// The queue's runs of main alone in the spool: commits on main with main's tree.
    fn main_alone_spooled(f: &Fx, main: &str) -> Vec<String> {
        let c = db(&f.forge).unwrap();
        let mut st = c.prepare("SELECT sha FROM spool WHERE pushed_by = 'mf-queue'").unwrap();
        let shas: Vec<String> = st.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
        shas.into_iter().filter(|s| s != main && one_commit_on(&f.bare, s, main) && same_tree(&f.bare, s, main)).collect()
    }

    #[test]
    fn a_mains_note_failing_only_as_infrastructure_runs_main_alone_once_not_every_step() {
        // mf-rrc5 (23 Dec, 16:55 to 18:09Z): main's note failed only as infrastructure (its deploy
        // runner was stopped), main_says answered Unknown before looking at the run of main alone,
        // and judge made a new one every queue step: 811 runs. Two steps leave exactly one.
        let f = fx();
        failed_batch(&f);
        let main = main_sha(&f);
        main_infra_only(&f, &main);
        step(&f.forge).unwrap();
        let check = git::resolve(&f.bare, CHECK_REF).unwrap().expect("main runs alone");
        assert_eq!(main_alone_spooled(&f, &main), std::slice::from_ref(&check), "one run of main alone");
        step(&f.forge).unwrap();
        step(&f.forge).unwrap();
        assert_eq!(git::resolve(&f.bare, CHECK_REF).unwrap().as_deref(), Some(check.as_str()), "the same check, not a new one each step");
        assert_eq!(main_alone_spooled(&f, &main), std::slice::from_ref(&check), "still exactly one");
        // Taken by a worker and running: still no second.
        taken(&f);
        note(&f, &check, "refs/heads/agent/mf-3-c", "running", 44, &[("ci/test", "running", "", None)]);
        step(&f.forge).unwrap();
        assert!(main_alone_spooled(&f, &main).is_empty(), "none spooled beside the running one");
        assert_eq!(git::resolve(&f.bare, CHECK_REF).unwrap().as_deref(), Some(check.as_str()));
        // Its verdict decides, as for any run of main alone.
        note(&f, &check, "refs/heads/agent/mf-3-c", "fail", 44, &[("ci/test", "fail", &format!("{T} (run 44)"), None)]);
        step(&f.forge).unwrap();
        assert!(held(&f), "{:?}", NAMES.map(|n| entry(&f, n).why));
    }

    #[test]
    fn main_alone_is_never_run_again_while_its_run_on_the_same_main_is_still_to_decide() {
        // mf-rrc5's guard: whatever asks, run_main_alone keeps a check on this main that waits or
        // runs; one that has decided, or is on an older main, is no reason not to make a new one.
        let f = fx();
        failed_batch(&f);
        let main = main_sha(&f);
        let refs = crate::refs::BareRefs::new(&f.bare);
        let ci = crate::ci_results::CiNotes::new(&f.forge, &f.bare);
        let changes = crate::change_requests::MfChangeRequests::new(&f.forge.root, "r", &f.bare);
        let approvals = crate::approvals::MfApprovals::new(&f.forge.root);
        let seams = QueueSeams { refs: &refs, ci: &ci, changes: &changes, approvals: &approvals };
        let first = run_main_alone(&f.forge, "r", &seams, &f.bare, &main, MAIN, None).unwrap();
        // A commit made again a second later is another sha (its date): "kept" is then visible.
        let tick = || std::thread::sleep(std::time::Duration::from_millis(1100));
        tick();
        let again = run_main_alone(&f.forge, "r", &seams, &f.bare, &main, MAIN, Some(&first)).unwrap();
        assert_eq!(again, first, "spooled: kept");
        taken(&f);
        tick();
        let again = run_main_alone(&f.forge, "r", &seams, &f.bare, &main, MAIN, Some(&first)).unwrap();
        assert_eq!(again, first, "no note yet (a worker has it, or a restart lost its row): kept, and spooled again");
        assert_eq!(spooled(&f, &first), 1);
        taken(&f);
        note(&f, &first, "refs/heads/agent/mf-3-c", "running", 44, &[("ci/test", "running", "", None)]);
        tick();
        assert_eq!(run_main_alone(&f.forge, "r", &seams, &f.bare, &main, MAIN, Some(&first)).unwrap(), first, "running: kept");
        assert_eq!(spooled(&f, &first), 1, "spooled once more only as spool_check would: once");
        taken(&f);
        note(&f, &first, "refs/heads/agent/mf-3-c", "fail", 44, &[("ci/test", "fail", "x", None)]);
        tick();
        let decided = run_main_alone(&f.forge, "r", &seams, &f.bare, &main, MAIN, Some(&first)).unwrap();
        assert_ne!(decided, first, "a decided check is made again");
        // On an older main (the check's parent isn't this main): not this main's, not kept.
        f.commit("main", Some("main"), "moved");
        let moved = main_sha(&f);
        let other = run_main_alone(&f.forge, "r", &seams, &f.bare, &moved, MAIN, Some(&first)).unwrap();
        assert_ne!(other, first, "another main's check is no guard");
        assert!(one_commit_on(&f.bare, &other, &moved));
    }

    #[test]
    fn with_mains_note_infra_only_main_alone_failing_as_infrastructure_counts_against_its_limit() {
        // mf-rrc5: respools never counted, since Unknown came first; now each infra failure of the
        // run of main alone is one of INFRA_RESPOOLS, then the queue holds and says so.
        let f = fx();
        failed_batch(&f);
        let main = main_sha(&f);
        main_infra_only(&f, &main);
        step(&f.forge).unwrap();
        let check = git::resolve(&f.bare, CHECK_REF).unwrap().expect("main runs alone");
        let mut spools = 0;
        for k in 0..INFRA_RESPOOLS + 3 {
            taken(&f);
            note(&f, &check, "refs/heads/agent/mf-3-c", "error", 50 + k as u64, &[("ci/test", "error", "starting the job's box: gateway spawn timed out", None)]);
            step(&f.forge).unwrap();
            spools += spooled(&f, &check);
            assert_eq!(git::resolve(&f.bare, CHECK_REF).unwrap().as_deref(), Some(check.as_str()), "one check throughout");
            assert!(main_alone_spooled(&f, &main).len() <= 1);
        }
        assert_eq!(spools, INFRA_RESPOOLS as i64, "run again exactly INFRA_RESPOOLS times");
        assert_eq!(load_hold(&f.forge, "r").unwrap().unwrap().respools, INFRA_RESPOOLS);
        let whys: Vec<String> = NAMES.iter().map(|n| entry(&f, n).why).collect();
        assert!(whys.iter().any(|w| w.starts_with("held: main alone failed only as infrastructure")), "{whys:?}");
        assert!(NAMES.iter().all(|n| entry(&f, n).state == "rebased"), "nobody dropped");
    }

    #[test]
    fn an_owner_rerun_with_no_run_of_main_alone_or_nothing_held_is_refused() {
        let f = fx();
        assert!(owner_release(&f.forge, &f.owner, "r", "x", false).is_err(), "nothing held");
        let (_, _, _, _, _) = held_on_main_alone(&f);
        owner_release(&f.forge, &f.owner, "r", "ok", false).unwrap();
        assert!(owner_release(&f.forge, &f.owner, "r", "again", false).is_err(), "a cleared hold holds nothing");
        // A hold decided by main's own run has no run of main alone.
        let f = fx();
        failed_batch(&f);
        let main = main_sha(&f);
        note(&f, &main, MAIN, "fail", 40, &[("ci/test", "fail", &format!("{T} (run 40)"), None)]);
        step(&f.forge).unwrap();
        let err = owner_release(&f.forge, &f.owner, "r", "x", true).unwrap_err();
        assert!(format!("{err:#}").contains("no run of main alone"), "{err:#}");
    }

    #[test]
    fn an_owner_release_clears_a_hold_and_is_audited_and_the_held_text_names_what_releases_it() {
        let f = fx();
        let (_, _, top, main, _) = held_on_main_alone(&f);
        let why = entry(&f, NAMES[0]).why;
        assert!(why.contains(&format!("Releases when main passes ci/test on {}", &main[..12])) && why.contains("mf queue release"), "{why}");
        let dev = Principal { user: "dev".into(), role: Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        assert!(owner_release(&f.forge, &dev, "r", "flaky", false).is_err(), "owners only");
        assert!(owner_release(&f.forge, &f.owner, "r", " ", false).is_err(), "a reason is needed");
        owner_release(&f.forge, &f.owner, "r", "main passed in run 8986", false).unwrap();
        assert_eq!(load_hold(&f.forge, "r").unwrap().unwrap().state, "clear");
        let e = entry(&f, NAMES[0]);
        assert!(e.why.contains("hold released by") && e.why.contains("main passed in run 8986"), "{}", e.why);
        step(&f.forge).unwrap();
        assert_eq!(spooled(&f, &top), 1, "the batch runs again");
        let audit = f.forge.audit_show("r").unwrap().to_string();
        assert!(audit.contains("merge_queue_hold_release") && audit.contains("main passed in run 8986"), "{audit}");
    }

    #[test]
    fn an_owner_rerun_runs_main_alone_once_more() {
        let f = fx();
        let (_, _, _, _, check) = held_on_main_alone(&f);
        owner_release(&f.forge, &f.owner, "r", "disk was busy", true).unwrap();
        assert_eq!(spooled(&f, &check), 1);
        assert!(entry(&f, NAMES[0]).why.contains("main run again alone"), "{}", entry(&f, NAMES[0]).why);
    }

    #[test]
    fn a_hold_stays_when_the_run_again_fails_too_and_is_not_run_a_third_time() {
        let f = fx();
        let (a, b, top, _, check) = held_on_main_alone(&f);
        step(&f.forge).unwrap();
        taken(&f);
        note(&f, &check, "refs/heads/agent/mf-3-c", "fail", 46, &[("ci/test", "fail", &format!("{T} (run 46)"), None)]);
        for _ in 0..3 {
            step(&f.forge).unwrap();
        }
        assert!(held(&f), "{:?}", NAMES.map(|n| entry(&f, n).why));
        assert_eq!((spooled(&f, &check), spooled(&f, &a), spooled(&f, &b), spooled(&f, &top)), (0, 0, 0, 0), "no third run, no search");
    }

    #[test]
    fn a_hold_whose_main_has_a_passing_run_of_the_failed_jobs_releases() {
        // mf-cm98: main's own run of those jobs passes on the same commit.
        let f = fx();
        let (_, _, top, main, _) = held_on_main_alone(&f);
        note(&f, &main, MAIN, "pass", 47, &[("ci/test", "pass", "", None)]);
        step(&f.forge).unwrap();
        assert_eq!(spooled(&f, &top), 1, "released");
        assert!(!held(&f));
    }

    #[test]
    fn a_real_failures_search_is_not_delayed_by_main_alone_and_drops_once_main_passes() {
        let f = fx();
        let (a, _, _) = failed_batch(&f);
        let main = main_sha(&f);
        note(&f, &main, MAIN, "pass", 40, &[("ci/test", "pass", "", Some(30))]);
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
    fn a_fix_queued_first_during_a_hold_is_credited_to_its_recorded_pusher() {
        let f = fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "commit_author = \"Alex <alex@example.com>\"\n");
        let (_, _, _top) = failed_batch(&f);
        let main = main_sha(&f);
        note(&f, &main, MAIN, "fail", 40, &[("ci/test", "fail", &format!("{T} (run 40)"), None)]);
        step(&f.forge).unwrap();
        assert!(held(&f));
        f.commit("agent/mf-9-fix", Some("main"), "fix");
        f.commit("agent/mf-9-fix", None, "fix2");
        {
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            crate::store::set_branch_caller(&c, "r", "refs/heads/agent/mf-9-fix", "pusher", "spiffe://t/z/wicket-dev/a/dev-lane", None, false).unwrap();
        }
        add(&f.forge, &f.owner, "r", &["agent/mf-9-fix".to_string()], true).unwrap();
        first(&f.forge, &f.owner, "r", &["agent/mf-9-fix".to_string()]).unwrap();
        step(&f.forge).unwrap();
        let cand = entry(&f, "agent/mf-9-fix").sha.unwrap();
        let msg = String::from_utf8_lossy(&git_output(&f.bare, &["log", "-1", "--format=%B", &cand]).unwrap().stdout).to_string();
        assert!(msg.contains("Co-authored-by: dev-lane <dev-lane@agents.invalid>"), "the first lane credits the pusher: {msg}");
    }

    #[test]
    fn a_first_branch_with_no_common_history_is_dropped_during_a_hold() {
        let f = fx();
        failed_batch(&f);
        let main = main_sha(&f);
        note(&f, &main, MAIN, "fail", 40, &[("ci/test", "fail", &format!("{T} (run 40)"), None)]);
        step(&f.forge).unwrap();
        assert!(held(&f));
        f.git(&["checkout", "-q", "--orphan", "agent/mf-9-orphan"]);
        f.git(&["commit", "-qm", "a history of its own"]);
        f.publish("agent/mf-9-orphan");
        add(&f.forge, &f.owner, "r", &["agent/mf-9-orphan".to_string()], true).unwrap();
        first(&f.forge, &f.owner, "r", &["agent/mf-9-orphan".to_string()]).unwrap();
        step(&f.forge).unwrap();
        let e = entry(&f, "agent/mf-9-orphan");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert!(e.why.starts_with("no common history with main"), "{}", e.why);
    }

    #[test]
    fn a_first_branch_dropped_during_a_hold_counts_as_its_own_failure() {
        let f = fx();
        failed_batch(&f);
        let main = main_sha(&f);
        note(&f, &main, MAIN, "fail", 40, &[("ci/test", "fail", &format!("{T} (run 40)"), None)]);
        step(&f.forge).unwrap();
        assert!(held(&f));
        f.commit("agent/mf-9-fix", Some("main"), "fix1");
        let head = f.commit("agent/mf-9-fix", None, "fix2");
        add(&f.forge, &f.owner, "r", &["agent/mf-9-fix".to_string()], true).unwrap();
        first(&f.forge, &f.owner, "r", &["agent/mf-9-fix".to_string()]).unwrap();
        step(&f.forge).unwrap();
        let e = entry(&f, "agent/mf-9-fix");
        assert_eq!(e.state, "rebased", "{e:?}");
        let cand = e.sha.clone().unwrap();
        assert_ne!(cand, head, "a rebuilt branch's candidate differs from its head");
        taken(&f);
        note(&f, &cand, "refs/heads/agent/mf-9-fix", "fail", 46, &[("ci/test", "fail", "its own failure", None)]);
        step(&f.forge).unwrap();
        assert_eq!(entry(&f, "agent/mf-9-fix").state, "dropped");
        let d = 29.0 / 30.0;
        let s = load_batch_size(&f.forge, "r").unwrap();
        assert!((s.seen - (20.0 * d + 1.0)).abs() < 1e-9, "seen {}", s.seen);
        assert!((s.bad - (2.0 * d + 1.0)).abs() < 1e-9, "bad {}", s.bad);
        let c = db(&f.forge).unwrap();
        let keyed: String = c.query_row("SELECT head FROM queue_drop_weight WHERE repo = 'r'", [], |r| r.get(0)).unwrap();
        assert_eq!(keyed, head, "the drop weight is keyed by the branch head, not its candidate");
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
        note(&f, &main, MAIN, "pass", 40, &[("ci/test", "pass", "", Some(30))]);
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
        note(&f, &main, MAIN, "pass", 40, &[("ci/test", "pass", "", Some(30))]);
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
