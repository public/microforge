//! "Why isn't this moving?" (mf-pg06.8): one plain sentence per thing a branch or a queue waits
//! for, made from facts mf already holds. `mf queue`, its `--json`, the branches page and the API
//! print these sentences as they are; the queue page itself now shows only what is being merged,
//! what is next, and one such sentence when the queue itself is stuck (mf-28z3). A sentence has no
//! time of its own: `since` and `until` are fields, which each reader prints its own way. Nothing
//! here names another repository, its branches or its runs, though the line for boxes is shared by
//! all of them.
//!
//! The functions are pure: facts and a clock in, sentences out. The facts are gathered in
//! `forge.rs` while the queue board is built, never on a page request.

use serde::Serialize;
use std::sync::Mutex;

/// One thing that is waited for.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Wait {
    pub kind: &'static str,
    /// What it waits for and what releases it.
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// When it ends at the latest, when mf knows that.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    /// The CI run behind it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<u64>,
    /// The commit `run` tested, where the page can't tell (a dropped candidate).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The job it is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    /// The job's GitHub run (mf-91te).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Whether it belongs at the top of the queue page: something is held up that somebody may
    /// wonder about. A job running as usual, or a branch waiting for its own agent, says it only
    /// in its own row.
    pub listed: bool,
}

fn rfc(t: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(t, 0).map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

fn wait(kind: &'static str, text: String, since: Option<i64>, listed: bool) -> Wait {
    Wait { kind, text, since: since.and_then(rfc), until: None, run: None, commit: None, job: None, link: None, listed }
}

/// Unix seconds of an RFC 3339 time, as notes and the store keep them.
pub fn unix(t: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(t).ok().map(|t| t.timestamp())
}

/// `n` as "1st", "2nd", "3rd", "4th".
fn ordinal(n: usize) -> String {
    let end = match (n % 100, n % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    };
    format!("{n}{end}")
}

fn minutes(s: u64) -> String {
    format!("{} min", ((s + 30) / 60).max(1))
}

/// One job of a live CI run.
#[derive(Debug, Clone, Default)]
pub struct Job {
    pub job: String,
    /// The note's: queued | running | ...
    pub status: String,
    /// When its box started, once it has.
    pub box_started: Option<i64>,
    /// When it was started by mf (on GitHub, all it knows until the end).
    pub started: Option<i64>,
    pub github: bool,
    /// On GitHub, what mf last heard of it there: "waiting" or "running" (mf-91te).
    pub there: Option<String>,
    pub link: Option<String>,
    pub node: Option<String>,
    /// When its time limit ends it, as the box's watch counts it.
    pub ends_at: Option<i64>,
    /// How long this job usually runs.
    pub usual_s: Option<u64>,
    /// What the job itself said it waits for, and until when (the `waiting` mark).
    pub waiting: Option<(i64, String)>,
}

/// Where a commit's run stands before any box of it runs.
#[derive(Debug, Clone, Default)]
pub struct Spool {
    pub place: usize,
    pub of: usize,
    pub claimed: bool,
    /// Failed starts so far and when it is tried again (mf's own errors).
    pub put_back: Option<(i64, i64)>,
    pub queued_at: Option<i64>,
}

/// The line for boxes, as it is for one run.
#[derive(Debug, Clone, Default)]
pub struct Line {
    pub place: usize,
    /// wicket's last refusal of its box, raw.
    pub refused: Option<String>,
    /// What wicket answered to a spawn that named no run.
    pub pending: Option<String>,
}

/// A commit's CI, while it is queued or running.
#[derive(Debug, Clone, Default)]
pub struct Ci {
    pub run: Option<u64>,
    pub jobs: Vec<Job>,
    pub spool: Option<Spool>,
    pub line: Option<Line>,
}

/// Much slower than usual: more than twice the usual time and five minutes over it.
fn slow(ran: i64, usual: u64) -> bool {
    let ran = ran.max(0) as u64;
    ran > usual.saturating_mul(2) && ran > usual + 300
}

fn running(job: &Job, run: Option<u64>, now: i64) -> Option<Wait> {
    job_wait(job, run, now).map(|w| Wait { job: Some(job.job.clone()), ..w })
}

fn job_wait(job: &Job, run: Option<u64>, now: i64) -> Option<Wait> {
    let name = &job.job;
    if let Some((until, why)) = job.waiting.as_ref().filter(|(until, _)| *until > now) {
        let mut w = wait("job_waits", format!("{name} waits: {why}."), job.box_started, true);
        w.until = rfc(*until);
        w.run = run;
        return Some(w);
    }
    if job.github {
        // Never called slow: how long GitHub takes is not mf's to judge (mf-91te).
        let text = match job.there.as_deref() {
            Some("waiting") => format!("{name} waits for GitHub's machine."),
            Some("running") => format!("{name} runs on GitHub."),
            _ => format!("{name} is on GitHub."),
        };
        let mut w = wait("github", text, job.started, false);
        w.link = job.link.clone();
        w.run = run;
        return Some(w);
    }
    let since = job.box_started?;
    let on = job.node.as_ref().map(|n| format!(" on {n}")).unwrap_or_default();
    let is_slow = job.usual_s.is_some_and(|u| slow(now - since, u));
    let mut text = match job.usual_s {
        Some(u) if is_slow => format!("{name} runs{on}, much slower than usual (usually {}).", minutes(u)),
        Some(u) => format!("{name} runs{on}; usually {}.", minutes(u)),
        None => format!("{name} runs{on}; no usual time yet."),
    };
    if job.ends_at.is_some() {
        text.push_str(" Its time limit ends it.");
    }
    let mut w = wait(if is_slow { "slow" } else { "running" }, text, Some(since), is_slow);
    w.until = job.ends_at.and_then(rfc);
    w.run = run;
    Some(w)
}

/// Why wicket refused, in mf's own words: its answer is free text, which this page's reader may
/// not be allowed to read (it could name another repository's box or run). The job's log has it.
fn refused(raw: &str) -> String {
    if let Some(d) = crate::ci_line::words::room_detail(raw) {
        let s = |k: &str| d[k].as_str().unwrap_or("").to_string();
        return format!("too little {} (needs {}, {} of {} free). Starts when there is room there", s("resource"), s("asked"), s("free"), s("of"));
    }
    let why = if raw.contains("may start at most") {
        "mf has as many boxes as wicket allows it"
    } else if raw.contains("no room") || raw.contains("no node of this tenant") {
        "no machine has room for it"
    } else if raw.starts_with("CI is draining") {
        "CI is draining"
    } else {
        "wicket did not start it, and its log says why"
    };
    format!("{why}. mf keeps asking")
}

/// What a queued or running run waits for: its jobs going now and, beside them, a job that waits
/// for a box.
pub fn ci_waits(ci: &Ci, now: i64) -> Vec<Wait> {
    let mut out: Vec<Wait> = ci.jobs.iter().filter(|j| j.status == "running" || (j.github && j.status == "queued")).filter_map(|j| running(j, ci.run, now)).collect();
    // The line first: it says why a box is missing.
    if let Some(line) = &ci.line {
        // Since its job began waiting for the box, which the note keeps; none when it doesn't say.
        let since = ci.jobs.iter().filter(|j| j.status == "queued" && !j.github && j.box_started.is_none()).filter_map(|j| j.started).min();
        let (kind, text) = match (&line.pending, &line.refused) {
            (Some(said), _) => ("room", format!("Waits for a box: {}.", said.trim_end_matches('.'))),
            (None, Some(raw)) => ("room", format!("Waits for a box: {}.", refused(raw))),
            (None, None) => ("line", format!("Waits for a box, {} in the line every repository shares.", ordinal(line.place))),
        };
        let mut w = wait(kind, text, since, true);
        w.run = ci.run;
        out.push(w);
        return out;
    }
    if !out.is_empty() {
        return out;
    }
    let queued_at = ci.spool.as_ref().and_then(|s| s.queued_at);
    if let Some(s) = &ci.spool {
        let mut w = match s.put_back {
            Some((failures, again)) => {
                let times = if failures == 1 { "once".to_string() } else { format!("{failures} times") };
                let mut w = wait("put_back", format!("Failed to start {times}; mf tries again."), queued_at, true);
                w.until = rfc(again);
                w
            }
            None if s.claimed => wait("spool", "CI is preparing its run.".to_string(), queued_at, true),
            None => wait("spool", format!("Waits for a CI worker, {} of {} in line.", ordinal(s.place), s.of), queued_at, true),
        };
        w.run = ci.run;
        return vec![w];
    }
    vec![]
}

/// Which of main's waits belong at the top: its ordinary wait for a CI worker only once it has
/// gone on as long as a slow job's margin, or while the queue is held over main.
fn main_waits(waits: Vec<Wait>, held: bool, now: i64) -> Vec<Wait> {
    let ordinary = |w: &Wait| w.kind == "spool" && !held && w.since.as_deref().and_then(unix).is_none_or(|t| now - t < 300);
    waits.into_iter().filter(|w| w.listed && !ordinary(w)).collect()
}

/// What holds a whole repo's queue.
#[derive(Debug, Clone, Default)]
pub struct Queue {
    /// Its owner's pause: by, why, when.
    pub paused: Option<(String, String, Option<i64>)>,
    pub drain: Option<Drain>,
    /// A deploy waits for its turn. No count of what goes first: that is of every repo's commits.
    pub turn: bool,
    /// The queue holds, or is asking, over main: held, main's run, since when.
    pub hold: Option<(bool, Option<u64>, Option<i64>)>,
    /// The batch waits a little for this branch, whose CI is almost done, until then.
    pub linger: Option<(String, i64)>,
}

#[derive(Debug, Clone, Default)]
pub struct Drain {
    pub by: Option<String>,
    pub why: Option<String>,
    pub since: Option<i64>,
    /// A drain with a lease, which lapses unless renewed.
    pub leased: bool,
}

/// The first of what holds the queue, or None.
pub fn queue_wait(q: &Queue) -> Option<Wait> {
    if let Some((by, why, at)) = &q.paused {
        let why = why.trim_end_matches('.');
        return Some(wait("paused", format!("The queue is paused by {by}: {why}. An owner resumes it."), *at, true));
    }
    if let Some(d) = &q.drain {
        let by = d.by.as_ref().map(|b| format!(" by {b}")).unwrap_or_default();
        let why = d.why.as_ref().map(|w| format!(": {}", w.trim_end_matches('.'))).unwrap_or_default();
        // A leased hold is renewed while its holder works: no time is promised.
        let ends = if d.leased { "when the hold is lifted, or once its holder stops renewing it" } else { "when the hold is lifted" };
        return Some(wait("drain", format!("New jobs are on hold{by}{why}. They start {ends}."), d.since, true));
    }
    if q.turn {
        return Some(wait("turn", "New jobs are on hold for a deploy; what was queued before it goes first.".to_string(), None, true));
    }
    if let Some((held, run, since)) = q.hold {
        let n = run.map(|r| format!(" (run {r})")).unwrap_or_default();
        let text = match held {
            true => format!("Held: main fails the same way{n}. Released when main passes, main moves, or an owner can release it with mf queue release."),
            false => format!("Waits for main's own result on the failing test{n}."),
        };
        let mut w = wait("main", text, since, true);
        w.run = run;
        return Some(w);
    }
    if let Some((branch, until)) = &q.linger {
        let mut w = wait("linger", format!("The batch waits for {branch}, whose CI is almost done."), None, true);
        w.until = rfc(*until);
        return Some(w);
    }
    None
}

/// Why a branch is its agent's to move.
#[derive(Debug, Clone)]
pub enum Agent {
    CiFailed(Option<u64>),
    Changes,
    Conflicts,
    NoCi,
    Other(String),
}

/// What is known of one branch.
#[derive(Debug, Clone, Default)]
pub struct Branch {
    pub draft: bool,
    pub dropped: Option<Dropped>,
    /// Its place in the merge queue: whether it waits for a later batch, and the run under test.
    pub queued: Option<Queued>,
    /// A review is waited for, since then.
    pub review: Option<Option<i64>>,
    /// A passkey is needed: since when it was asked for, or `None` when nobody has been asked.
    pub passkey: Option<Option<i64>>,
    /// Why nobody can sign for its protected files, when nobody can.
    pub unsignable: Option<String>,
    /// It queues by itself once this run passes; true when it has.
    pub when_green: Option<(Option<u64>, Option<i64>, bool)>,
    pub ready: Option<Option<i64>>,
    pub agent: Option<(Agent, Option<i64>)>,
    /// Its own head's run, or its candidate's when queued, while queued or running.
    pub ci: Option<Ci>,
    /// Its review's open threads, where main's policy holds merges on them.
    pub threads: Option<u64>,
    /// Since when the oldest of them has been open.
    pub threads_since: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct Queued {
    pub next: bool,
    /// Whether a batch is under test, for this one to wait behind.
    pub ahead: bool,
    /// Whether it is in that batch itself.
    pub under_test: bool,
    /// Whether that batch failed and is being searched.
    pub searching: bool,
    pub batch_run: Option<u64>,
    pub added: Option<i64>,
    /// What holds the whole queue.
    pub held: Option<Wait>,
    /// Where its own candidate stands, when that isn't simply in or behind the run under test.
    pub standing: Option<Standing>,
}

/// A queued branch whose candidate the batch's run doesn't speak for.
#[derive(Debug, Clone, PartialEq)]
pub enum Standing {
    /// Its run failed and it is the one at fault: the queue drops it.
    AtFault(Option<u64>),
    /// Its run failed; which branch broke it is still being found.
    Failed(Option<u64>),
    Passed(Option<u64>),
    /// A search tests only branches ahead of it (the run under test).
    NotInRun(Option<u64>),
    /// A branch ahead broke the batch and nothing is under test.
    Rebuilt,
    /// Run again after an infrastructure error; `true` once held after its tries.
    Infra(Option<u64>, bool),
    ReviewsUnreadable,
}

fn standing_wait(s: &Standing, since: Option<i64>, threads: bool) -> Wait {
    let n = |r: &Option<u64>| r.map(|r| format!(" (run {r})")).unwrap_or_default();
    let (kind, text, run) = match s {
        Standing::AtFault(r) => ("at_fault", format!("Its test run failed{}: the queue drops it.", n(r)), *r),
        Standing::Failed(r) => ("failed", format!("A test run with it failed{}; mf is finding which branch broke it.", n(r)), *r),
        // Open threads make the merge refuse it, whatever its run says.
        Standing::Passed(r) if threads => ("passed", format!("Its test run passed{}.", n(r)), *r),
        Standing::Passed(r) => ("passed", format!("Its test run passed{}; the queue merges it next.", n(r)), *r),
        Standing::NotInRun(r) => ("batch_ahead", format!("Not in the run under test{}; it waits for the search of the failed batch to end.", n(r)), *r),
        Standing::Rebuilt => ("batch_ahead", "A branch ahead broke the batch; it is tested again without that one.".to_string(), None),
        Standing::Infra(r, false) => ("infra", format!("Its test run errored on infrastructure{}; mf runs it again by itself.", n(r)), *r),
        Standing::Infra(r, true) => ("infra", format!("Its test run keeps erroring on infrastructure{}; mf tries again by itself, or an owner can release it with mf queue release --rerun.", n(r)), *r),
        Standing::ReviewsUnreadable => ("reviews", "Its reviews can't be read; mf tries again by itself.".to_string(), None),
    };
    Wait { run, ..wait(kind, text, since, true) }
}

/// The queue's drop of the branch's head, while it is still the head and isn't queued again.
#[derive(Debug, Clone, Default)]
pub struct Dropped {
    /// The queue's own reason.
    pub why: String,
    /// Its candidate's run, when CI is why: the run, the jobs that didn't pass, the candidate.
    pub ci: Option<(u64, Vec<String>, String)>,
    pub since: Option<i64>,
}

fn dropped_wait(d: &Dropped) -> Wait {
    let why = match &d.ci {
        Some((run, jobs, _)) if jobs.is_empty() => format!("CI didn't pass on its merge with main (run {run})"),
        Some((run, jobs, _)) => format!("CI didn't pass on its merge with main (run {run}, {})", jobs.join(", ")),
        None => d.why.trim_end_matches('.').to_string(),
    };
    let mut w = wait("dropped", format!("Dropped: {why}.{}", releases(&why)), d.since, true);
    if let Some((run, _, commit)) = &d.ci {
        (w.run, w.commit) = (Some(*run), Some(commit.clone()));
    }
    w
}

/// Whether a drop's reason is a reviewer's changes: mf's words, after the reviewer's name. The
/// name is one word (it may hold a ':'); every other reason starts with more than one, so what a
/// person wrote can't stand where the name does.
fn for_changes(why: &str) -> bool {
    why.split_once(" asked for changes on its queued head ").is_some_and(|(by, _)| !by.contains(char::is_whitespace))
}

/// What ends a drop for `why`: nothing where the reason says it itself, and never "queue it
/// again" where queueing the same head again would only be dropped again. It goes by the kind of
/// drop, which mf's own words at the start or end say: what a person wrote chooses nothing.
fn releases(why: &str) -> &'static str {
    const AGAIN: &str = " Push a fix or queue it again.";
    // Their own words end these two.
    if why.starts_with("its author owned the batch's failure: ") {
        return AGAIN;
    }
    if why.starts_with("taken out of the queue by ") {
        return " Queue it again when ready.";
    }
    // The same head would only be dropped again, and its reason says what to do.
    if why.starts_with(crate::merge_queue::UNRELATED) {
        return "";
    }
    if for_changes(why) {
        return " Push a fix.";
    }
    if why.starts_with("conflicts with main: ") {
        return if why.ends_with(" ahead of it in the queue)") { " Once those have merged, rebase and push." } else { " Rebase and push." };
    }
    let said = ["queue it again", "queue it again once it passes", "queues by itself once approved", "queues by itself once green", "ask for a review of the new head"];
    if said.iter().any(|end| why.ends_with(end)) { "" } else { AGAIN }
}

fn threads_wait(n: u64, since: Option<i64>) -> Wait {
    let (are, hold, they) = if n == 1 { ("review thread is", "holds", "it is") } else { ("review threads are", "hold", "they are") };
    wait("threads", format!("{n} {are} open and {hold} the merge until {they} resolved or dismissed."), since, true)
}

/// What one branch waits for.
pub fn branch_waits(b: &Branch, now: i64) -> Vec<Wait> {
    let mut all = own_waits(b, now);
    // Said beside what else it waits for on its way to main: the merge refuses it while they're open.
    let on_its_way = b.queued.is_some() || (!b.draft && all.iter().any(|w| matches!(w.kind, "when_green" | "passkey")));
    if let Some(n) = b.threads.filter(|_| on_its_way) {
        all.push(threads_wait(n, b.threads_since));
    }
    all
}

fn own_waits(b: &Branch, now: i64) -> Vec<Wait> {
    let draft = (b.draft && b.queued.is_none()).then(|| wait("draft", "Draft: its agent isn't done.".to_string(), None, false));
    // A drop says more than what the head looks like now; queued again (or when green), it is over.
    if let Some(d) = b.dropped.as_ref().filter(|_| b.queued.is_none() && b.when_green.is_none()) {
        let asked = b.passkey.flatten().map(|since| wait("passkey", "Waits for a passkey: approve it on What needs you.".to_string(), Some(since), true));
        let ci = b.ci.as_ref().map(|c| ci_waits(c, now)).unwrap_or_default().into_iter().map(|w| Wait { listed: false, ..w });
        // A review asked for, or changes, since the drop say more than the drop does: both, it first.
        let review = b.review.map(|since| wait("review", "Waits for a review; a reviewer's verdict moves it.".to_string(), since, true));
        let changes = b.agent.as_ref().filter(|(a, _)| matches!(a, Agent::Changes) && !for_changes(&d.why));
        let changes = changes.map(|(_, since)| wait("agent", "Waits for its agent: changes were requested.".to_string(), *since, true));
        return asked.into_iter().chain([dropped_wait(d)]).chain(review).chain(changes).chain(draft).chain(ci).collect();
    }
    if let Some(draft) = draft {
        return vec![draft];
    }
    let ci = b.ci.as_ref().map(|c| ci_waits(c, now)).unwrap_or_default();
    if let Some(q) = &b.queued {
        // A drain or a deploy's turn holds new jobs only: one going still says how it goes.
        let going = ci.iter().any(|w| matches!(w.kind, "running" | "slow" | "github" | "job_waits"));
        // Held over main, a --first run is tested all the same: it says how its run goes.
        let held = q.held.as_ref().filter(|h| !(h.kind == "main" && q.under_test));
        if let Some(held) = held.filter(|h| !(going && matches!(h.kind, "drain" | "turn"))) {
            return vec![held.clone()];
        }
        if let Some(s) = &q.standing {
            return [standing_wait(s, q.added, b.threads.is_some())].into_iter().chain(ci).collect();
        }
        let run = q.batch_run.map(|r| format!(" (run {r})")).unwrap_or_default();
        if q.next && !q.ahead {
            return vec![wait("starting", "In the merge queue; its test run hasn't started yet.".to_string(), q.added, true)];
        }
        if q.next {
            let text = match q.searching {
                true => format!("Waits for the search of the failed batch ahead{run} to finish."),
                false => format!("Waits for the batch ahead{run}; it is tested when that ends."),
            };
            let mut w = wait("batch_ahead", text, q.added, true);
            w.run = q.batch_run;
            return vec![w];
        }
        if !ci.is_empty() {
            return ci;
        }
        let mut w = wait("in_batch", format!("Is in the batch under test{run}."), q.added, false);
        w.run = q.batch_run;
        return vec![w];
    }
    // Its own run says more beside these, but only as a job held up.
    let beside = |first: Wait| {
        let mut all = vec![first];
        all.extend(ci.iter().cloned());
        all
    };
    // A passkey asked for comes first: it is what a person can do now.
    if let Some(why) = &b.unsignable {
        return vec![wait("passkey", format!("Can't be signed: {why}"), None, true)];
    }
    if let Some(since @ Some(_)) = b.passkey {
        return vec![wait("passkey", "Waits for a passkey: approve it on What needs you.".to_string(), since, true)];
    }
    if let Some(since) = b.review {
        return beside(wait("review", "Waits for a review; a reviewer's verdict moves it.".to_string(), since, true));
    }
    if let Some((run, since, passed)) = b.when_green.filter(|(_, _, passed)| !passed || b.passkey.is_none()) {
        let n = run.map(|r| format!("run {r}")).unwrap_or_else(|| "its CI".to_string());
        let text = if passed { "Its CI passed; mf queues it by itself.".to_string() } else { format!("Queues by itself when {n} passes.") };
        let mut w = wait("when_green", text, since, true);
        w.run = run;
        return beside(w);
    }
    if b.passkey.is_some() {
        return vec![wait("passkey", "Needs a passkey: queue or merge it, and mf asks for one.".to_string(), None, true)];
    }
    if !ci.is_empty() {
        // A branch nobody asked anything about yet: its row only.
        return ci.into_iter().map(|mut w| { w.listed = false; w }).collect();
    }
    if let Some((why, since)) = &b.agent {
        let (text, run) = match why {
            Agent::CiFailed(run) => {
                let n = run.map(|r| format!(" (run {r})")).unwrap_or_default();
                (format!("Waits for its agent: CI failed{n}. A new push releases it."), *run)
            }
            Agent::Changes => ("Waits for its agent: changes were requested.".to_string(), None),
            Agent::Conflicts => ("Waits for its agent: it conflicts with main.".to_string(), None),
            Agent::NoCi => ("No CI run yet; mf ci run starts one.".to_string(), None),
            Agent::Other(said) => (format!("Waits for its agent: {}.", said.trim_end_matches('.')), None),
        };
        let mut w = wait("agent", text, *since, false);
        w.run = run;
        return vec![w];
    }
    if let Some(since) = b.ready {
        if let Some(n) = b.threads {
            return vec![threads_wait(n, b.threads_since)];
        }
        return vec![wait("ready", "Ready to merge; nobody has queued it.".to_string(), since, true)];
    }
    vec![]
}

/// What the box watch and the run know of a job going now, which its note doesn't keep.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Live {
    pub github: bool,
    pub node: Option<String>,
    pub ends_at: Option<i64>,
}

/// A running job by repo, run and job.
type Key = (String, u64, String);
static LIVE: Mutex<Vec<(Key, Live)>> = Mutex::new(Vec::new());

fn live_update(repo: &str, run: u64, job: &str, f: impl FnOnce(&mut Live)) {
    let mut v = LIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (repo.to_string(), run, job.to_string());
    match v.iter().position(|(k, _)| *k == key) {
        Some(i) => f(&mut v[i].1),
        None => {
            let mut l = Live::default();
            f(&mut l);
            v.push((key, l));
        }
    }
}

/// A job starts: whether it runs on GitHub.
pub fn job_starts(repo: &str, run: u64, job: &str, github: bool) {
    live_update(repo, run, job, |l| *l = Live { github, ..Live::default() });
}

/// A job's box runs: its node and when its time limit ends it.
pub fn job_box(repo: &str, run: u64, job: &str, node: Option<String>, ends_at: i64) {
    // Only of a job still going: the box's watch may say it after the job's end.
    let mut v = LIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, l)) = v.iter_mut().find(|((r, n, j), _)| r == repo && *n == run && j == job) {
        l.node = node;
        l.ends_at = Some(ends_at);
    }
}

pub fn job_ended(repo: &str, run: u64, job: &str) {
    LIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|((r, n, j), _)| r != repo || *n != run || j != job);
}

/// Forgets a job whose thread panics (mf-pg06.8): every other end of it calls [`job_ended`].
pub struct GoneOnPanic(pub String, pub u64, pub String);

impl Drop for GoneOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            job_ended(&self.0, self.1, &self.2);
        }
    }
}

pub fn job_live(repo: &str, run: u64, job: &str) -> Live {
    LIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().find(|((r, n, j), _)| r == repo && *n == run && j == job).map(|(_, l)| l.clone()).unwrap_or_default()
}

/// Whether anything is kept of a running job.
#[cfg(test)]
pub(crate) fn job_is_kept(repo: &str, run: u64, job: &str) -> bool {
    LIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().any(|((r, n, j), _)| r == repo && *n == run && j == job)
}

pub mod gather;
#[cfg(test)]
mod tests;
