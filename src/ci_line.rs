//! The line of CI jobs waiting for a box (mf-8o9.1, docs/explanation/research/05-ci-admission.md).
//!
//! One list, ordered by (class, commit age), replaces job permits, per-size room tickets and the
//! priority hold. A job thread joins it, waits for its turn, and then asks wicket for its box
//! itself; an offering loop walks the list from the front whenever a box ends and every
//! [`OFFER_EVERY`], giving each job its turn in order and stopping on wicket's cap or a transient
//! refusal. A job that doesn't fit and is main's or a merge queue candidate's blocks the jobs behind
//! it for [`BLOCK_MAX`]; a branch job that doesn't fit is overtaken (BestEffortFIFO), and a branch
//! job that has waited [`AGE_AFTER`] goes ahead of the other branch jobs (never of main's or the
//! queue's, mf-0qt4), so it can't starve behind newer branches.
//!
//! The order and the walk are plain data ([`Order`]), so a test drives them with a fake wicket and
//! a clock of its own; [`Line`] only adds the threads' handshake around them.

use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// A branch job's class: after main's (0) and a merge queue candidate's (1).
pub const CLASS_BRANCH: u8 = 2;

/// How long a branch job waits before it goes ahead of the other branch jobs (mf-h19, mf-0qt4).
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
    /// 0 main's, 1 a merge queue candidate's, else a branch's.
    pub class: u8,
    /// The commit's place in the spool (oldest first): a run's later jobs keep their run's place.
    pub age: u64,
    /// When it joined the list: a branch job ages into the queue class from here.
    pub since: Instant,
    /// What its box needs, for display.
    pub size: String,
    /// What its node reserves for its box beside that size (mf-xpgf), for display: `memory_mb` and
    /// `cpus` are null where it reserves its limit; `text` says it in words. None: not known.
    pub reserve: Option<serde_json::Value>,
    /// Its first refusal at the front, while it is main's or a queue job: the block runs from here.
    pub blocked_since: Option<Instant>,
    /// The last refusal's own text.
    pub last: Option<String>,
    /// When it was given (unix seconds, mf-hg1.3): a refusal is shown with it, so one from before
    /// the job last asked never reads as wicket's word now.
    pub last_at: Option<i64>,
    /// Whether that last refusal was for room (a box that doesn't fit now), not the cap or a busy ledger.
    pub no_room: bool,
    /// For a prepare ticket: it has been let prepare, so it holds a checkout (until its box starts).
    pub prepared: bool,
    /// The (repo, run, job) it is the box of, when it is a job's.
    pub label: Option<(String, u64, String)>,
    /// Its run was moved with `mf ci run --first` (mf-9fz6): 0 not, else the order of the moves
    /// (the later the move, the nearer the front, as in the spool).
    pub first: u64,
}

impl Item {
    /// The class it ranks as: main's 0, a queue candidate's 1, a branch's 2. Waiting never changes
    /// it (mf-0qt4: an aged branch job ranked as a queue job's and, with the older commit, ran
    /// before a fresh candidate).
    pub fn rank_class(&self, _now: Instant) -> u8 {
        self.class
    }

    /// Whether it is a branch job that has waited AGE_AFTER: it goes ahead of the other branch jobs,
    /// never ahead of main's or the queue's.
    pub fn aged(&self, now: Instant) -> bool {
        self.class > 1 && now.saturating_duration_since(self.since) >= AGE_AFTER
    }

    /// The order's key: (tier, latest `--first` move, aged first within its class, commit age, arrival).
    /// The tiers: main's 0, a run moved with --first 1 (mf-9fz6: ahead of the queue's candidates and
    /// every branch job, since the operator asked for it ahead of everything waiting, but never of
    /// main's jobs, which stay first as ever), a queue candidate's 2, a branch's 3. A main or queue
    /// job keeps its own tier whether moved or not.
    pub fn order_key(&self, now: Instant) -> (u8, u64, bool, u64, u64) {
        let class = self.rank_class(now);
        if class == 0 {
            (0, 0, !self.aged(now), self.age, self.id)
        } else if self.first > 0 {
            (1, u64::MAX - self.first, !self.aged(now), self.age, self.id)
        } else {
            (class + 1, 0, !self.aged(now), self.age, self.id)
        }
    }
}

/// The list and its order.
#[derive(Debug, Default, Clone)]
pub struct Order {
    pub items: Vec<Item>,
}

impl Order {
    /// The items in the order they are offered: `Item::order_key` (main's, moved-first, queue, branch; aged branch jobs first, commit age, arrival).
    pub fn sorted(&self, now: Instant) -> Vec<Item> {
        let mut v = self.items.clone();
        v.sort_by_key(|i| i.order_key(now));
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
                    self.note(item.id, &why, false);
                    break;
                }
                Answer::Refused(Refusal::NoRoom, why) => {
                    self.note(item.id, &why, true);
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

    fn note(&mut self, id: u64, why: &str, no_room: bool) {
        if let Some(i) = self.items.iter_mut().find(|i| i.id == id) {
            i.last = Some(why.to_string());
            i.last_at = Some(chrono::Utc::now().timestamp());
            i.no_room = no_room;
        }
    }
}

/// One job thread's handshake with the offering loop.
#[derive(Debug, Default)]
struct Slot {
    turn: bool,
    answer: Option<Answer>,
}

/// How many jobs, at most, may have their checkout made and payload packed while they wait for a
/// box (mf-8o9.3): the first of the line's jobs, by the same order as the line. The rest wait with
/// nothing on disk, so a flood of runs doesn't fill it with checkouts that sit and wait.
pub const PREPARE_AHEAD: usize = if cfg!(test) { 2 } else { 16 };
/// The most checkouts held at once: the window plus the jobs that are prepared but refused for room
/// (those give up their window place, so the jobs behind them can be offered a box, but keep their
/// checkout). At this bound nobody new prepares until a refused job's box starts, its refusal
/// clears or it gives up; the jobs already prepared go on being offered, so the line never stalls.
pub const PREPARE_TOTAL: usize = if cfg!(test) { 6 } else { 64 };

#[derive(Default)]
struct State {
    order: Order,
    /// Jobs that have asked to prepare, until their job box starts: the first PREPARE_AHEAD may.
    tickets: Order,
    slots: std::collections::HashMap<u64, Slot>,
    next: u64,
    /// Whether the offering loop's thread runs: it ends when the list is empty.
    running: bool,
    /// Bumped whenever a box ends or a job joins, so the loop walks at once.
    kicks: u64,
    /// What to run when a ticket that asked by callback may prepare (mf-8o9.3.2): no thread of the
    /// job waits for it.
    grants: std::collections::HashMap<u64, Box<dyn FnOnce() + Send>>,
    /// The jobs waiting for their turn with no thread (mf-8o9.3.2, slice 3): the turn, or giving up,
    /// is theirs to act on when it comes.
    waiters: std::collections::HashMap<u64, Box<dyn Waiter>>,
    /// The runs moved with --first (mf-9fz6) that have jobs here, and the order of the move: a
    /// job of such a run that joins later is first too.
    firsts: std::collections::HashMap<(String, u64), u64>,
}

/// A job waiting in the line for its turn with no thread of its own (mf-8o9.3.2): the line runs
/// `turn` when the offering loop gives it its turn, and `give_up` when a walk finds it `expired`.
/// Both run on the line's own threads, holding none of its locks: they only start a thread, which
/// answers the turn (`answer`), parks the job again (`park`) or ends it.
pub trait Waiter: Send {
    /// Its turn has come: it must answer it, as a thread waiting in `wait_turn` would.
    fn turn(self: Box<Self>);
    /// Whether it gives up waiting now (its run was stopped, its wait for room ran out). Asked under
    /// the line's lock: it must only read flags and clocks.
    fn expired(&self) -> bool;
    /// It gave up: it ends, leaving the line.
    fn give_up(self: Box<Self>);
}

impl State {
    /// Whether ticket `id` may prepare: it already did (it keeps its checkout, whatever ranks ahead
    /// of it later), or it is among the first unprepared tickets while the prepared ones not refused
    /// for room are fewer than PREPARE_AHEAD and all the prepared ones fewer than PREPARE_TOTAL. A
    /// ticket whose job has a seat that wicket last refused for room holds its checkout but not a
    /// window place, so a job behind it may prepare and be offered (BestEffortFIFO).
    fn may_prepare(&self, id: u64, now: Instant) -> bool {
        let (sorted, ids) = self.unprepared_places(now);
        sorted.iter().any(|t| t.id == id && t.prepared) || ids.contains(&id)
    }

    /// The tickets in order, and the ids of the unprepared ones that may prepare now.
    fn unprepared_places(&self, now: Instant) -> (Vec<Item>, Vec<u64>) {
        let sorted = self.tickets.sorted(now);
        let refused = |t: &Item| t.label.is_some() && self.order.items.iter().any(|s| s.no_room && s.label == t.label);
        // A prepared ticket keeps its checkout whatever arrives after it, so it counts however the
        // order changes; only the unprepared ones are ranked for the places left.
        let held = sorted.iter().filter(|t| t.prepared).count();
        let active = sorted.iter().filter(|t| t.prepared && !refused(t)).count();
        let free = PREPARE_AHEAD.saturating_sub(active).min(PREPARE_TOTAL.saturating_sub(held));
        let ids = sorted.iter().filter(|t| !t.prepared).take(free).map(|t| t.id).collect();
        (sorted, ids)
    }
}

// Every lock of a line recovers from poison (mf-w82b): a seat's or ticket's drop takes it, and a
// panic in a drop while another unwinds aborts the whole server, which then restarts into the same
// state. A line whose holder panicked is still a list of jobs; a panic is logged where it happens.
/// A line of jobs for one wicket (one gateway): the threads' side and the offering loop's.
pub struct Line {
    st: Mutex<State>,
    cv: Condvar,
    /// Whether CI is draining now (mf-8o9.4): while true the offering loop walks nothing. A
    /// function pointer so a unit test can drive its own line without the process-wide drain.
    draining: fn() -> bool,
    /// Whether the drain holds back a job of this run (mf-ivaz): not one of a run it lets
    /// through, nor of a run going as it came on. Asked only while `draining`.
    holds: fn(Option<&(String, u64, String)>) -> bool,
}

/// What a drain holds of a job in a line (mf-ivaz): a job of a run it doesn't let through.
fn drain_holds(label: Option<&(String, u64, String)>) -> bool {
    label.is_none_or(|(repo, run, _)| crate::ci_drain::holds_run(repo, *run))
}

impl Line {
    pub fn new() -> Arc<Line> {
        Arc::new(Line { st: Mutex::new(State::default()), cv: Condvar::new(), draining: crate::ci_drain::draining, holds: drain_holds })
    }

    /// A line for a test, on its own drain: while `draining` says so it holds every job.
    #[cfg(test)]
    fn with_draining(draining: fn() -> bool) -> Arc<Line> {
        Arc::new(Line { st: Mutex::new(State::default()), cv: Condvar::new(), draining, holds: |_| true })
    }

    /// A job joins the list. `since` and `blocked_since` carry over when it rejoins after a box that
    /// ended before it ran.
    pub fn join(self: &Arc<Line>, class: u8, age: u64, size: String, since: Instant, blocked_since: Option<Instant>, label: Option<(String, u64, String)>) -> u64 {
        self.join_as(class, age, size, since, blocked_since, label, None)
    }

    /// A job joins the list again after its box ended for want of room (`why`) before it ran
    /// (mf-bbfh): as `join`, but it wakes nobody. It is offered at the next box's end, the next
    /// job to join, or the loop's [`OFFER_EVERY`], not at once: a node whose reservations were full
    /// ended box after box wicket's scheduler placed there, each end rejoined and woke the loop, and
    /// the loop asked again at once (13 boxes in 16 s, runs 8112 and 8113).
    pub fn join_refused(self: &Arc<Line>, class: u8, age: u64, size: String, since: Instant, label: Option<(String, u64, String)>, why: &str) -> u64 {
        self.join_as(class, age, size, since, None, label, Some(why))
    }

    #[allow(clippy::too_many_arguments)]
    fn join_as(self: &Arc<Line>, class: u8, age: u64, size: String, since: Instant, blocked_since: Option<Instant>, label: Option<(String, u64, String)>, refused: Option<&str>) -> u64 {
        let mut st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
        st.next += 1;
        let id = st.next;
        let first = label.as_ref().and_then(|(r, n, _)| st.firsts.get(&(r.clone(), *n)).copied()).unwrap_or(0);
        st.order.items.push(Item { id, class, age, since, size, reserve: None, blocked_since, last: refused.map(str::to_string), last_at: refused.map(|_| chrono::Utc::now().timestamp()), no_room: refused.is_some(), prepared: false, label, first });
        st.slots.insert(id, Slot::default());
        if refused.is_none() {
            st.kicks += 1;
        }
        if !st.running {
            let line = Arc::clone(self);
            // A refused job's new loop waits for a kick or OFFER_EVERY before its first walk.
            let seen = if refused.is_some() { st.kicks } else { st.kicks.wrapping_sub(1) };
            // Without a thread, the next job to join tries again (mf-w82b).
            st.running = crate::ci_spawn::try_spawn("a line's offering", move || line.offering(seen)).is_ok();
        }
        self.cv.notify_all();
        drop(st);
        // The queued runs say their places anew (mf-8o9.3.2: no thread of theirs follows the line).
        crate::ci::refresh_queued();
        id
    }

    /// Waits up to `poll` for this job's turn. True: it is its turn, and it must answer.
    pub fn wait_turn(&self, id: u64, poll: Duration) -> bool {
        let mut st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
        let until = Instant::now() + poll;
        loop {
            if st.slots.get(&id).is_some_and(|s| s.turn) {
                return true;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            st = self.cv.wait_timeout(st, left).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Job `id` (joined) waits for its turn with no thread: `w.turn` runs when it comes, at once if
    /// its turn is open already (offered while its last thread was ending), and `w.give_up` once a
    /// walk finds it expired, or if it has left the line.
    pub fn park(&self, id: u64, w: Box<dyn Waiter>) {
        self.park_as(id, w, true)
    }

    /// As `park`, for a job wicket just refused room (mf-bbfh): it wakes nobody, so its next turn
    /// comes at the next box's end, the next job to join, or OFFER_EVERY, not at once. Its wait
    /// was just checked (the refusal's `no_room_yet`), so no walk needs to ask it now.
    pub fn park_refused(&self, id: u64, w: Box<dyn Waiter>) {
        self.park_as(id, w, false)
    }

    fn park_as(&self, id: u64, w: Box<dyn Waiter>, kick: bool) {
        let mut st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
        match st.slots.get(&id).map(|s| s.turn) {
            Some(false) => {
                // A job parks once per wait: a waiter already there would be a second wait for the
                // same place. Dropped outside the lock if it ever were: its seat's drop comes back here.
                let replaced = st.waiters.insert(id, w);
                debug_assert!(replaced.is_none(), "a second waiter parked for place {id}");
                // A walk asks it at once whether it is still worth waiting for.
                if kick {
                    st.kicks += 1;
                    self.cv.notify_all();
                }
                drop(st);
                drop(replaced);
            }
            Some(true) => {
                drop(st);
                w.turn();
            }
            None => {
                drop(st);
                w.give_up();
            }
        }
    }

    /// Answers its turn.
    pub fn answer(&self, id: u64, a: Answer) {
        let mut st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(s) = st.slots.get_mut(&id) {
            s.turn = false;
            s.answer = Some(a);
        }
        self.cv.notify_all();
    }

    /// The job leaves the list (it has its box, or gave up); returns its block's start.
    pub fn leave(&self, id: u64) -> Option<Instant> {
        let mut st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
        let blocked = st.order.items.iter().find(|i| i.id == id).and_then(|i| i.blocked_since);
        st.order.items.retain(|i| i.id != id);
        st.slots.remove(&id);
        let parked = st.waiters.remove(&id);
        self.cv.notify_all();
        drop(st);
        // Dropped outside the lock: a waiter owns its seat, whose drop comes back here.
        drop(parked);
        blocked
    }

    /// A job asks to prepare its box (check out, pack): its place among those asking, by class and
    /// commit age. It holds the place until `release_ticket`.
    pub fn take_ticket(self: &Arc<Line>, class: u8, age: u64, label: Option<(String, u64, String)>) -> u64 {
        let mut st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
        st.next += 1;
        let id = st.next;
        let first = label.as_ref().and_then(|(r, n, _)| st.firsts.get(&(r.clone(), *n)).copied()).unwrap_or(0);
        st.tickets.items.push(Item { id, class, age, since: Instant::now(), size: String::new(), reserve: None, blocked_since: None, last: None, last_at: None, no_room: false, prepared: false, label, first });
        self.cv.notify_all();
        drop(st);
        crate::ci::refresh_queued();
        id
    }

    /// As `take_ticket`, but no thread waits for the place: `grant` runs (on whichever thread frees
    /// the place, holding no lock of the line, and so briefly and without blocking) once the job
    /// may prepare, which marks it prepared (mf-8o9.3.2). Its place is given back by
    /// `release_ticket`, which also forgets a `grant` that never ran.
    pub fn take_ticket_cb(self: &Arc<Line>, class: u8, age: u64, label: Option<(String, u64, String)>, grant: Box<dyn FnOnce() + Send>) -> u64 {
        let id = self.take_ticket(class, age, label);
        self.st.lock().unwrap_or_else(PoisonError::into_inner).grants.insert(id, grant);
        self.grant_ready();
        id
    }

    /// Runs the grants of the tickets that may prepare now, each once, after marking them prepared.
    fn grant_ready(&self) {
        let ready: Vec<Box<dyn FnOnce() + Send>> = {
            let mut st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
            if st.grants.is_empty() {
                return;
            }
            let ids = st.unprepared_places(Instant::now()).1;
            let mut ready = Vec::new();
            for id in ids {
                if let Some(g) = st.grants.remove(&id) {
                    if let Some(t) = st.tickets.items.iter_mut().find(|t| t.id == id) {
                        t.prepared = true;
                    }
                    ready.push(g);
                }
            }
            ready
        };
        for g in ready {
            g();
        }
    }

    /// Waits up to `poll` until the job's place is among the first PREPARE_AHEAD: true when it is.
    pub fn wait_prepare(&self, id: u64, poll: Duration) -> bool {
        let until = Instant::now() + poll;
        let mut st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            let now = Instant::now();
            if st.may_prepare(id, now) {
                if let Some(t) = st.tickets.items.iter_mut().find(|t| t.id == id) {
                    t.prepared = true;
                }
                return true;
            }
            let left = until.saturating_duration_since(now);
            if left.is_zero() {
                return false;
            }
            st = self.cv.wait_timeout(st, left).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// The job's box has started, or it gave up: the next one may prepare.
    pub fn release_ticket(&self, id: u64) {
        let mut st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
        st.tickets.items.retain(|i| i.id != id);
        st.grants.remove(&id);
        self.cv.notify_all();
        drop(st);
        // The place it frees goes to the next that asked by callback.
        self.grant_ready();
    }

    /// A box ended: room may have freed.
    pub fn kick(&self) {
        let mut st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
        st.kicks += 1;
        self.cv.notify_all();
    }

    /// Moves run `run` of `repo` to the front (mf-9fz6): its jobs waiting here, for a prepare place
    /// or for a box, and the run's jobs that join later, rank in the `first` tier. Returns the names
    /// of the waiting jobs it moved (none: nothing of the run waits here, and nothing is marked).
    pub fn move_first(&self, repo: &str, run: u64, seq: u64) -> Vec<String> {
        let mut guard = self.st.lock().unwrap_or_else(PoisonError::into_inner);
        let st = &mut *guard;
        let mine = |i: &Item| i.label.as_ref().is_some_and(|(r, n, _)| r == repo && *n == run);
        let mut jobs: Vec<String> = vec![];
        for i in st.order.items.iter_mut().chain(st.tickets.items.iter_mut()).filter(|i| mine(i)) {
            i.first = seq;
            if let Some((_, _, j)) = &i.label
                && !jobs.contains(j)
            {
                jobs.push(j.clone());
            }
        }
        if jobs.is_empty() {
            return jobs;
        }
        st.firsts.insert((repo.to_string(), run), seq);
        self.cv.notify_all();
        st.kicks += 1;
        drop(guard);
        self.grant_ready();
        crate::ci::refresh_queued();
        jobs
    }

    /// Forgets run `run` of `repo` was moved first (mf-9fz6): its run has ended, so no job of it
    /// joins again.
    pub fn forget_run(&self, repo: &str, run: u64) {
        let mut st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
        st.firsts.remove(&(repo.to_string(), run));
    }

    /// Says what its node reserves for the box of item `id` (mf-xpgf): shown beside its size.
    pub fn set_reserve(&self, id: u64, reserve: serde_json::Value) {
        let mut st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(i) = st.order.items.iter_mut().find(|i| i.id == id) {
            i.reserve = Some(reserve);
        }
    }

    /// The jobs in order, for display: what each needs and why it was refused in words (mf-8h24),
    /// `local` naming wicket's node "local"; `refused_raw` is wicket's own text, for the API only.
    pub fn snapshot(&self, local: Option<&str>) -> Vec<serde_json::Value> {
        let now = Instant::now();
        let st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
        st.order
            .sorted(now)
            .into_iter()
            .map(|i| (["main", "queue", "branch"][i.rank_class(now).min(2) as usize], i))
            .map(|(class, i)| serde_json::json!({ "class": class, "waited_s": now.saturating_duration_since(i.since).as_secs(), "size": i.size, "reserve": i.reserve, "needs": words::needs(&i.size), "refused": i.last.as_deref().map(|r| words::refusal(r, local)), "refused_raw": i.last, "refused_at": i.last_at.map(asked_at), "repo": i.label.as_ref().map(|l| l.0.clone()), "run": i.label.as_ref().map(|l| l.1), "job": i.label.as_ref().map(|l| l.2.clone()) }))
            .collect()
    }

    /// The offering loop, on its own thread while the list has jobs: it walks when `kicks` differs
    /// from `seen`, and every OFFER_EVERY.
    fn offering(self: Arc<Line>, mut seen: u64) {
        // A walk that held jobs or skipped for a drain comes again soon, not after OFFER_EVERY.
        let mut soon = false;
        loop {
            {
                let mut st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
                if st.order.items.is_empty() {
                    st.running = false;
                    return;
                }
                if st.kicks == seen {
                    let wait = if soon || (self.draining)() { DRAIN_CHECK_EVERY } else { OFFER_EVERY };
                    st = self.cv.wait_timeout_while(st, wait, |s| s.kicks == seen && !s.order.items.is_empty()).unwrap_or_else(PoisonError::into_inner).0;
                }
                seen = st.kicks;
            }
            soon = false;
            // Jobs waiting with no thread whose wait is over (their run stopped, their wait for room
            // ran out) end now, whether or not a turn is offered (mf-8o9.3.2).
            let expired: Vec<Box<dyn Waiter>> = {
                let mut st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
                let ids: Vec<u64> = st.waiters.iter().filter(|(_, w)| w.expired()).map(|(id, _)| *id).collect();
                ids.iter().filter_map(|id| st.waiters.remove(id)).collect()
            };
            for w in expired {
                w.give_up();
            }
            // Draining (mf-8o9.4): offer nothing it holds while it lasts; a kick or the lease
            // ending wakes this loop again, and already-running boxes keep finishing. The jobs of
            // runs it lets through, and of runs going as it came on, are offered (mf-ivaz).
            // Read the drain before taking the walk's snapshot: a drain that clears after this
            // still holds the jobs this walk saw at its start (the next walk offers them soon),
            // and one that begins after this still holds when each job is offered. `holds` asks
            // the drain too (drain_holds), so a drain that cleared would answer false: after
            // calling it, check the drain again, and if it cleared since the snapshot offer
            // nothing from this stale order and rewalk soon. The order is a snapshot for this
            // walk: a job that joins while it is under way waits for the next walk (its join
            // kicks the loop).
            let drain_at_start = (self.draining)();
            let mut order = self.st.lock().unwrap_or_else(PoisonError::into_inner).order.clone();
            if drain_at_start && !(self.draining)() {
                soon = true;
                continue;
            }
            if (drain_at_start || (self.draining)()) && order.items.iter().all(|i| (self.holds)(i.label.as_ref())) {
                soon = true;
                continue;
            }
            let mut drain_held = false;
            order.walk(Instant::now(), &mut |item| {
                let held = (drain_at_start || (self.draining)()) && (self.holds)(item.label.as_ref());
                if (drain_at_start && !(self.draining)()) || held {
                    drain_held = true;
                    Answer::Refused(Refusal::Transient, "CI is draining: no new runs start".into())
                } else {
                    self.offer(item.id)
                }
            });
            if drain_held {
                soon = true;
            }
            // What the walk learned (refusals, blocks) stays with the jobs still waiting.
            let mut st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
            for i in order.items {
                if let Some(mine) = st.order.items.iter_mut().find(|m| m.id == i.id) {
                    mine.blocked_since = i.blocked_since;
                    mine.last = i.last;
                    mine.last_at = i.last_at;
                    mine.no_room = i.no_room;
                }
            }
            // A refusal for room frees (or a cleared one takes back) a place in the prepare window.
            self.cv.notify_all();
            drop(st);
            self.grant_ready();
            crate::ci::refresh_queued();
        }
    }

    /// Gives job `id` its turn and waits for its answer.
    fn offer(&self, id: u64) -> Answer {
        let mut st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(s) = st.slots.get_mut(&id) else { return Answer::Left };
        s.turn = true;
        s.answer = None;
        self.cv.notify_all();
        // A job waiting with no thread starts one to answer (mf-8o9.3.2).
        if let Some(w) = st.waiters.remove(&id) {
            drop(st);
            w.turn();
            st = self.st.lock().unwrap_or_else(PoisonError::into_inner);
        }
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
            st = self.cv.wait_timeout(st, left).unwrap_or_else(PoisonError::into_inner).0;
        }
    }
}

/// The lines, one per wicket gateway: mf has one, and a test's own mock has its own.
static LINES: OnceLock<Mutex<std::collections::HashMap<String, Arc<Line>>>> = OnceLock::new();

/// The line for jobs asking `gateway` for boxes.
pub fn line_for(gateway: &str) -> Arc<Line> {
    LINES.get_or_init(Default::default).lock().unwrap_or_else(PoisonError::into_inner).entry(gateway.to_string()).or_insert_with(Line::new).clone()
}

static ELSEWHERE: Mutex<Vec<(String, u64, String)>> = Mutex::new(Vec::new());

/// Keeps `job` out of what a run says of its place while it lives: the job is on GitHub, and only
/// the box that waits for it there is in the line (mf-91te).
pub struct Elsewhere((String, u64, String));

pub fn elsewhere(repo: &str, run: u64, job: &str) -> Elsewhere {
    let key = (repo.to_string(), run, job.to_string());
    ELSEWHERE.lock().unwrap_or_else(PoisonError::into_inner).push(key.clone());
    Elsewhere(key)
}

impl Drop for Elsewhere {
    fn drop(&mut self) {
        ELSEWHERE.lock().unwrap_or_else(PoisonError::into_inner).retain(|k| *k != self.0);
    }
}

/// Where a run's first job stands in line (mf-8o9.2): its place (1 is next), what its box needs and
/// the last refusal's text, or None when none of the run's jobs is in a line.
pub fn waiting_for(repo: &str, run: u64) -> Option<(usize, String, Option<Said>)> {
    let now = Instant::now();
    let lines: Vec<Arc<Line>> = LINES.get().map(|m| m.lock().unwrap_or_else(PoisonError::into_inner).values().cloned().collect()).unwrap_or_default();
    let away = ELSEWHERE.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let mine = |i: &Item| i.label.as_ref().is_some_and(|l| l.0 == repo && l.1 == run && !away.contains(l));
    lines
        .iter()
        .filter_map(|l| {
            let st = l.st.lock().unwrap_or_else(PoisonError::into_inner);
            // Its place among every job still waiting for its box, those not yet prepared included
            // (the tickets); what it needs and why it was refused come from its seat, once it has one.
            let place = st.tickets.sorted(now).iter().position(mine).map(|k| k + 1);
            let seat = st.order.sorted(now).into_iter().enumerate().find(|(_, i)| mine(i));
            match (place, seat) {
                (Some(p), Some((_, i))) => Some((p, i.size, i.last.zip(i.last_at))),
                (Some(p), None) => Some((p, "its box".to_string(), None)),
                (None, Some((k, i))) => Some((k + 1, i.size, i.last.zip(i.last_at))),
                (None, None) => None,
            }
        })
        .min_by_key(|(k, ..)| *k)
}

/// A time a refusal was given, or a spawn asked, as status shows it: HH:MM:SSZ (mf-hg1.3).
pub fn asked_at(t: i64) -> String {
    chrono::DateTime::from_timestamp(t, 0).map(|t| t.format("%H:%M:%SZ").to_string()).unwrap_or_default()
}

/// The jobs whose box mf asked for and wicket answered without a run (mf-hg1.3), by repo and run:
/// (job, what that answer was, in words, and when it came). They have left the line, so its place
/// says nothing of them; a queued run's summary says this instead of its last refusal, which is
/// older. Set by the job's watch, which takes it off when it learns more or ends.
static PENDING: Mutex<Vec<(String, u64, String, Said)>> = Mutex::new(Vec::new());

/// What wicket said (a refusal, or a spawn's answer, in words) and when (unix seconds).
pub type Said = (String, i64);

/// Notes (or with None, forgets) that job `job` of run `run` of `repo` has a spawn wicket answered
/// without a run (mf-hg1.3), and lets queued runs say so.
pub fn set_pending(repo: &str, run: u64, job: &str, said: Option<&str>) {
    {
        let mut g = PENDING.lock().unwrap_or_else(PoisonError::into_inner);
        g.retain(|(r, n, j, _)| !(r == repo && *n == run && j == job));
        if let Some(said) = said {
            g.push((repo.to_string(), run, job.to_string(), (said.to_string(), chrono::Utc::now().timestamp())));
        }
    }
    crate::ci::refresh_queued();
}

/// A run's job with a spawn pending without a run (mf-hg1.3): what wicket's answer was and when.
pub fn pending(repo: &str, run: u64) -> Option<Said> {
    let away = ELSEWHERE.lock().unwrap_or_else(PoisonError::into_inner).clone();
    PENDING.lock().unwrap_or_else(PoisonError::into_inner).iter().filter(|(r, n, j, _)| r == repo && *n == run && !away.iter().any(|(a, b, c)| a == r && b == n && c == j)).map(|(_, _, _, s)| s.clone()).min_by_key(|(_, t)| *t)
}

/// Moves the jobs of run `run` of `repo` that wait for room (or a place to prepare) to the front of
/// every line they are in (mf-9fz6, `mf ci run --first`): behind main's jobs and the jobs that
/// already have their boxes, ahead of the queue's candidates and the branch jobs. Returns the
/// names of the jobs it moved, empty when none of the run's jobs waits.
pub fn move_first(repo: &str, run: u64) -> Vec<String> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let lines: Vec<Arc<Line>> = LINES.get().map(|m| m.lock().unwrap_or_else(PoisonError::into_inner).values().cloned().collect()).unwrap_or_default();
    let mut jobs: Vec<String> = vec![];
    for l in lines {
        for j in l.move_first(repo, run, seq) {
            if !jobs.contains(&j) {
                jobs.push(j);
            }
        }
    }
    jobs
}

/// Drops the record that run `run` of `repo` was moved first (mf-9fz6) from every line: called
/// when the run concludes, so the per-run records don't outlive their runs.
pub fn run_ended(repo: &str, run: u64) {
    let lines: Vec<Arc<Line>> = LINES.get().map(|m| m.lock().unwrap_or_else(PoisonError::into_inner).values().cloned().collect()).unwrap_or_default();
    for l in lines {
        l.forget_run(repo, run);
    }
}

/// Every line's jobs in order, for `/api/ci/drain` and the queue page (mf-8o9.1); `local` names
/// wicket's node "local" (mf-8h24).
pub fn waiting(local: Option<&str>) -> Vec<serde_json::Value> {
    let lines: Vec<Arc<Line>> = LINES.get().map(|m| m.lock().unwrap_or_else(PoisonError::into_inner).values().cloned().collect()).unwrap_or_default();
    lines.iter().flat_map(|l| l.snapshot(local)).collect()
}

/// Wakes every line's offering loop: called when the drain turns on, off, or its lease lapses,
/// so the loop pauses or resumes without waiting for its fallback tick (mf-8o9.4).
pub fn kick_all() {
    let lines: Vec<Arc<Line>> = LINES.get().map(|m| m.lock().unwrap_or_else(PoisonError::into_inner).values().cloned().collect()).unwrap_or_default();
    for l in lines {
        l.kick();
    }
}

pub mod words;

#[cfg(test)]
mod tests;
