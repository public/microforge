//! The line of CI jobs waiting for a box (mf-8o9.1, docs/explanation/research/05-ci-admission.md).
//!
//! One list, ordered by (class, commit age), replaces job permits, per-size room tickets and the
//! priority hold. A job thread joins it, waits for its turn, and then asks wicket for its box
//! itself; an offering loop walks the list from the front whenever a box ends and every
//! [`OFFER_EVERY`], giving each job its turn in order and stopping on wicket's cap or a transient
//! refusal. A job that doesn't fit and is main's or a merge queue candidate's blocks the jobs behind
//! it for [`BLOCK_MAX`]; a branch job that doesn't fit is overtaken (BestEffortFIFO), and a branch
//! job that has waited [`AGE_AFTER`] counts as a queue job, so it can't starve.
//!
//! The order and the walk are plain data ([`Order`]), so a test drives them with a fake wicket and
//! a clock of its own; [`Line`] only adds the threads' handshake around them.

use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A branch job's class: after main's (0) and a merge queue candidate's (1).
pub const CLASS_BRANCH: u8 = 2;

/// How long a branch job waits before it ranks as a queue job's (mf-h19).
pub const AGE_AFTER: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(600) };
/// How long a main or queue job that doesn't fit blocks the jobs behind it, from its first refusal
/// at the front (mf-126's hold, 2026-12-13: wicket's 7 GB test box with n2 down held every branch
/// job of every size for as long as it waited).
pub const BLOCK_MAX: Duration = if cfg!(test) { Duration::from_secs(2) } else { Duration::from_secs(600) };
/// The offering loop's fallback: it also walks the list whenever a box ends or a job joins.
pub const OFFER_EVERY: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(30) };
/// How long the loop waits for a job thread to answer its turn: a spawn's own timeout is 60 s.
const ANSWER_WITHIN: Duration = if cfg!(test) { Duration::from_secs(5) } else { Duration::from_secs(90) };
/// While CI is draining the loop offers nothing, but checks now and then so a lease that ran out
/// resumes it even if nothing kicked the line.
const DRAIN_CHECK_EVERY: Duration = if cfg!(test) { Duration::from_millis(20) } else { Duration::from_secs(1) };

/// Why wicket refused a box.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Refusal {
    /// mf's own cap ("may start at most N boxes"): nothing behind it could start either.
    Cap,
    /// The ledger is busy, the control host is unreachable, the room is held for waking agents:
    /// ask again at the next offer.
    Transient,
    /// No node has room for this job's box now.
    NoRoom,
}

/// A job thread's answer to its turn.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// Its box started: it leaves the list.
    Started,
    Refused(Refusal, String),
    /// It ended its turn without a box (its run was stopped, an error): it leaves the list.
    Left,
}

/// One job on the list.
#[derive(Debug, Clone)]
pub struct Item {
    pub id: u64,
    /// 0 main's (a run moved with --first counts as main's), 1 a merge queue candidate's, else a branch's.
    pub class: u8,
    /// The commit's place in the spool (oldest first): a run's later jobs keep their run's place.
    pub age: u64,
    /// When it joined the list: a branch job ages into the queue class from here.
    pub since: Instant,
    /// What its box needs, for display.
    pub size: String,
    /// Its first refusal at the front, while it is main's or a queue job: the block runs from here.
    pub blocked_since: Option<Instant>,
    /// The last refusal's own text.
    pub last: Option<String>,
    /// The (repo, run, job) it is the box of, when it is a job's.
    pub label: Option<(String, u64, String)>,
}

impl Item {
    /// The class it ranks as now: a branch job that has waited AGE_AFTER ranks as a queue job.
    pub fn rank_class(&self, now: Instant) -> u8 {
        if self.class > 1 && now.saturating_duration_since(self.since) >= AGE_AFTER { 1 } else { self.class }
    }
}

/// The list and its order.
#[derive(Debug, Default, Clone)]
pub struct Order {
    pub items: Vec<Item>,
}

impl Order {
    /// The items in the order they are offered: (class as it ranks now, commit age, arrival).
    pub fn sorted(&self, now: Instant) -> Vec<Item> {
        let mut v = self.items.clone();
        v.sort_by_key(|i| (i.rank_class(now), i.age, i.id));
        v
    }

    /// One pass of the offering loop: asks `offer` for each job from the front, until it stops.
    /// Returns how many boxes started.
    ///
    /// - Started or Left: the job leaves the list; go on.
    /// - The cap, or a transient refusal: stop.
    /// - No room: a main or queue job blocks the jobs behind it until BLOCK_MAX after its first
    ///   refusal; then they are offered too, though it is still asked first every pass. A branch
    ///   job doesn't block: go on. Only the first such refusal blocks, so the jobs behind an
    ///   expired block don't start a new one.
    pub fn walk(&mut self, now: Instant, offer: &mut dyn FnMut(&Item) -> Answer) -> usize {
        let mut started = 0;
        let mut blocker: Option<u64> = None;
        for item in self.sorted(now) {
            if let Some(b) = blocker {
                let since = self.items.iter().find(|i| i.id == b).and_then(|i| i.blocked_since);
                if since.is_none_or(|s| now.saturating_duration_since(s) < BLOCK_MAX) {
                    break;
                }
            }
            match offer(&item) {
                Answer::Started => {
                    started += 1;
                    self.items.retain(|i| i.id != item.id);
                }
                Answer::Left => self.items.retain(|i| i.id != item.id),
                Answer::Refused(Refusal::Cap | Refusal::Transient, why) => {
                    self.note(item.id, &why);
                    break;
                }
                Answer::Refused(Refusal::NoRoom, why) => {
                    self.note(item.id, &why);
                    if item.rank_class(now) <= 1 && blocker.is_none() {
                        if let Some(i) = self.items.iter_mut().find(|i| i.id == item.id) {
                            i.blocked_since.get_or_insert(now);
                        }
                        blocker = Some(item.id);
                    }
                }
            }
        }
        started
    }

    fn note(&mut self, id: u64, why: &str) {
        if let Some(i) = self.items.iter_mut().find(|i| i.id == id) {
            i.last = Some(why.to_string());
        }
    }
}

/// One job thread's handshake with the offering loop.
#[derive(Debug, Default)]
struct Slot {
    turn: bool,
    answer: Option<Answer>,
}

#[derive(Default)]
struct State {
    order: Order,
    slots: std::collections::HashMap<u64, Slot>,
    next: u64,
    /// Whether the offering loop's thread runs: it ends when the list is empty.
    running: bool,
    /// Bumped whenever a box ends or a job joins, so the loop walks at once.
    kicks: u64,
}

/// A line of jobs for one wicket (one gateway): the threads' side and the offering loop's.
pub struct Line {
    st: Mutex<State>,
    cv: Condvar,
    /// Whether CI is draining now (mf-8o9.4): while true the offering loop walks nothing. A
    /// function pointer so a unit test can drive its own line without the process-wide drain.
    draining: fn() -> bool,
}

impl Line {
    pub fn new() -> Arc<Line> {
        Self::with_draining(crate::ci_drain::draining)
    }

    fn with_draining(draining: fn() -> bool) -> Arc<Line> {
        Arc::new(Line { st: Mutex::new(State::default()), cv: Condvar::new(), draining })
    }

    /// A job joins the list. `since` and `blocked_since` carry over when it rejoins after a box that
    /// ended before it ran.
    pub fn join(self: &Arc<Line>, class: u8, age: u64, size: String, since: Instant, blocked_since: Option<Instant>, label: Option<(String, u64, String)>) -> u64 {
        let mut st = self.st.lock().unwrap();
        st.next += 1;
        let id = st.next;
        st.order.items.push(Item { id, class, age, since, size, blocked_since, last: None, label });
        st.slots.insert(id, Slot::default());
        st.kicks += 1;
        if !st.running {
            st.running = true;
            let line = Arc::clone(self);
            std::thread::spawn(move || line.offering());
        }
        self.cv.notify_all();
        id
    }

    /// Waits up to `poll` for this job's turn. True: it is its turn, and it must answer.
    pub fn wait_turn(&self, id: u64, poll: Duration) -> bool {
        let mut st = self.st.lock().unwrap();
        let until = Instant::now() + poll;
        loop {
            if st.slots.get(&id).is_some_and(|s| s.turn) {
                return true;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            st = self.cv.wait_timeout(st, left).unwrap().0;
        }
    }

    /// Answers its turn.
    pub fn answer(&self, id: u64, a: Answer) {
        let mut st = self.st.lock().unwrap();
        if let Some(s) = st.slots.get_mut(&id) {
            s.turn = false;
            s.answer = Some(a);
        }
        self.cv.notify_all();
    }

    /// The job leaves the list (it has its box, or gave up); returns its block's start.
    pub fn leave(&self, id: u64) -> Option<Instant> {
        let mut st = self.st.lock().unwrap();
        let blocked = st.order.items.iter().find(|i| i.id == id).and_then(|i| i.blocked_since);
        st.order.items.retain(|i| i.id != id);
        st.slots.remove(&id);
        self.cv.notify_all();
        blocked
    }

    /// A box ended: room may have freed.
    pub fn kick(&self) {
        let mut st = self.st.lock().unwrap();
        st.kicks += 1;
        self.cv.notify_all();
    }

    /// The jobs in order, for display.
    pub fn snapshot(&self) -> Vec<serde_json::Value> {
        let now = Instant::now();
        let st = self.st.lock().unwrap();
        st.order
            .sorted(now)
            .into_iter()
            .map(|i| (["main", "queue", "branch"][i.rank_class(now).min(2) as usize], i))
            .map(|(class, i)| serde_json::json!({ "class": class, "waited_s": now.saturating_duration_since(i.since).as_secs(), "size": i.size, "refused": i.last, "repo": i.label.as_ref().map(|l| l.0.clone()), "run": i.label.as_ref().map(|l| l.1), "job": i.label.as_ref().map(|l| l.2.clone()) }))
            .collect()
    }

    /// The offering loop, on its own thread while the list has jobs.
    fn offering(self: Arc<Line>) {
        let mut seen = 0;
        loop {
            {
                let mut st = self.st.lock().unwrap();
                if st.order.items.is_empty() {
                    st.running = false;
                    return;
                }
                if st.kicks == seen {
                    let wait = if (self.draining)() { DRAIN_CHECK_EVERY } else { OFFER_EVERY };
                    st = self.cv.wait_timeout_while(st, wait, |s| s.kicks == seen && !s.order.items.is_empty()).unwrap().0;
                }
                seen = st.kicks;
            }
            // Draining (mf-8o9.4): offer nothing while it lasts; a kick or the lease ending wakes
            // this loop again, and already-running boxes keep finishing.
            if (self.draining)() {
                continue;
            }
            let mut order = self.st.lock().unwrap().order.clone();
            order.walk(Instant::now(), &mut |item| {
                if (self.draining)() {
                    Answer::Refused(Refusal::Transient, "CI is draining: no new runs start".into())
                } else {
                    self.offer(item.id)
                }
            });
            // What the walk learned (refusals, blocks) stays with the jobs still waiting.
            let mut st = self.st.lock().unwrap();
            for i in order.items {
                if let Some(mine) = st.order.items.iter_mut().find(|m| m.id == i.id) {
                    mine.blocked_since = i.blocked_since;
                    mine.last = i.last;
                }
            }
        }
    }

    /// Gives job `id` its turn and waits for its answer.
    fn offer(&self, id: u64) -> Answer {
        let mut st = self.st.lock().unwrap();
        let Some(s) = st.slots.get_mut(&id) else { return Answer::Left };
        s.turn = true;
        s.answer = None;
        self.cv.notify_all();
        let until = Instant::now() + ANSWER_WITHIN;
        loop {
            match st.slots.get_mut(&id) {
                // Its thread is gone.
                None => return Answer::Left,
                Some(s) => {
                    if let Some(a) = s.answer.take() {
                        // A started box leaves the list; the thread's own leave() finds it gone.
                        if matches!(a, Answer::Started | Answer::Left) {
                            st.order.items.retain(|i| i.id != id);
                            st.slots.remove(&id);
                        }
                        return a;
                    }
                }
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                if let Some(s) = st.slots.get_mut(&id) {
                    s.turn = false;
                }
                return Answer::Refused(Refusal::Transient, "its job thread didn't answer its turn".into());
            }
            st = self.cv.wait_timeout(st, left).unwrap().0;
        }
    }
}

/// The lines, one per wicket gateway: mf has one, and a test's own mock has its own.
static LINES: OnceLock<Mutex<std::collections::HashMap<String, Arc<Line>>>> = OnceLock::new();

/// The line for jobs asking `gateway` for boxes.
pub fn line_for(gateway: &str) -> Arc<Line> {
    LINES.get_or_init(Default::default).lock().unwrap().entry(gateway.to_string()).or_insert_with(Line::new).clone()
}

/// Where a run's first job stands in line (mf-8o9.2): its place (1 is next), what its box needs and
/// the last refusal's text, or None when none of the run's jobs is in a line.
pub fn waiting_for(repo: &str, run: u64) -> Option<(usize, String, Option<String>)> {
    let now = Instant::now();
    let lines: Vec<Arc<Line>> = LINES.get().map(|m| m.lock().unwrap().values().cloned().collect()).unwrap_or_default();
    lines
        .iter()
        .filter_map(|l| {
            let st = l.st.lock().unwrap();
            st.order.sorted(now).into_iter().enumerate().find(|(_, i)| i.label.as_ref().is_some_and(|(r, n, _)| r == repo && *n == run)).map(|(k, i)| (k + 1, i.size, i.last))
        })
        .min_by_key(|(k, ..)| *k)
}

/// Every line's jobs in order, for `/api/ci/drain` and the queue page (mf-8o9.1).
pub fn waiting() -> Vec<serde_json::Value> {
    let lines: Vec<Arc<Line>> = LINES.get().map(|m| m.lock().unwrap().values().cloned().collect()).unwrap_or_default();
    lines.iter().flat_map(|l| l.snapshot()).collect()
}

/// Wakes every line's offering loop: called when the drain turns on, off, or its lease lapses,
/// so the loop pauses or resumes without waiting for its fallback tick (mf-8o9.4).
pub fn kick_all() {
    let lines: Vec<Arc<Line>> = LINES.get().map(|m| m.lock().unwrap().values().cloned().collect()).unwrap_or_default();
    for l in lines {
        l.kick();
    }
}

#[cfg(test)]
mod tests;
