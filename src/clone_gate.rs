//! The clone gate (mf-u7x9), a module of its own because both mf's git HTTP and the job feed,
//! which is below `forge`, take places in it (mf-odon).

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How many git-upload-pack POSTs may run at once (mf-u7x9): each full clone's pack-objects
/// memory, with one pack thread and a 16m delta base cache, stays within mf's box.
pub(crate) const CLONE_SLOTS: usize = 6;

/// How many of the [`CLONE_SLOTS`] one side may hold (mf-odon): neither mf's git HTTP nor the job
/// feed can take them all, so each always has two. A burst of jobs must not keep people's clones
/// out, nor slow clones (which have no total time limit) a job's fetch.
pub(crate) const CLONE_SIDE_MAX: usize = 4;

/// Whose fetch takes a place in the [`CloneGate`].
#[derive(Clone, Copy)]
pub(crate) enum Side {
    /// mf's git HTTP.
    Http,
    /// The job feed (a box's fetch).
    Feed,
}

/// The clone gate: at most [`CLONE_SLOTS`] git-upload-pack POSTs run at once, mf's git HTTP's and
/// the job feed's together (mf-odon), and at most [`CLONE_SIDE_MAX`] of either's. Another waits
/// for a slot, up to the caller's bound; pushes, pages and the API never take it.
pub(crate) struct CloneGate {
    /// Places held, by [`Side`].
    active: Mutex<[usize; 2]>,
    cv: Condvar,
    waiting: std::sync::atomic::AtomicUsize,
}

/// A held clone slot: dropping it frees the slot for the next waiting clone.
pub(crate) struct CloneSlot {
    gate: Arc<CloneGate>,
    side: Side,
}

struct CloneWaiting<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for CloneWaiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl CloneGate {
    pub(crate) fn new() -> Self {
        CloneGate { active: Default::default(), cv: Condvar::new(), waiting: Default::default() }
    }

    /// Take a slot, waiting at most `wait`; None if none was free to `side` for the whole wait.
    pub(crate) fn acquire(self: &Arc<Self>, side: Side, wait: Duration) -> Option<CloneSlot> {
        self.acquire_while(side, wait, || true)
    }

    /// [`Self::acquire`], also giving up (None) soon after `alive` says its caller is gone.
    pub(crate) fn acquire_while(self: &Arc<Self>, side: Side, wait: Duration, alive: impl Fn() -> bool) -> Option<CloneSlot> {
        let deadline = Instant::now() + wait;
        let mut n = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let full = |n: &[usize; 2]| n[0] + n[1] >= CLONE_SLOTS || n[side as usize] >= CLONE_SIDE_MAX;
        if full(&n) {
            self.waiting.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _waiting = CloneWaiting(&self.waiting);
            while full(&n) {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() || !alive() {
                    return None;
                }
                n = self.cv.wait_timeout(n, left.min(Duration::from_millis(100))).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
        n[side as usize] += 1;
        Some(CloneSlot { gate: self.clone(), side })
    }

    #[cfg(test)]
    pub(crate) fn active(&self) -> usize {
        self.active.lock().unwrap_or_else(|e| e.into_inner()).iter().sum()
    }

    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for CloneSlot {
    fn drop(&mut self) {
        let mut n = self.gate.active.lock().unwrap_or_else(|e| e.into_inner());
        let held = &mut n[self.side as usize];
        *held = held.saturating_sub(1);
        // All of them: the one woken alone might be of a side that is still at its own limit.
        self.gate.cv.notify_all();
    }
}
