//! Change counters waiters sleep on (mf-i3lj), one per key: each repo's (`repo`), bumped by every
//! write mf makes to it (a CI note, a review, a merge, the merge queue, a push), so a waiter
//! (`ci?wait=`, `mf wait`'s `changes`) sleeps until its repo changes instead of working out the
//! branch's status every 100 ms; and the watch hub's ([`WATCH_EVENTS`]), bumped when it records an
//! event, which `mf watch`'s streams sleep on. It costs no git process and no file: an in-process
//! count, and a condition variable waiters sleep on.
//!
//! A count is this process's: a generation names the process too (`<boot>.<n>`), so a waiter
//! that asks a restarted server sees a change and looks again.

use std::collections::HashMap;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Instant;

/// The watch hub's key: a new event is in mf.db. Not a repo name (those have no NUL).
pub const WATCH_EVENTS: &str = "\0watch-events";

static COUNTS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);
static CHANGED: Condvar = Condvar::new();

/// This process's name in a generation: when it started, in ms, and its pid.
fn boot() -> &'static str {
    static BOOT: OnceLock<String> = OnceLock::new();
    BOOT.get_or_init(|| {
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        format!("{ms:x}{:x}", std::process::id())
    })
}

/// `repo` (a key) changed: every waiter on it looks again.
pub fn bump(repo: &str) {
    let mut c = COUNTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    *c.get_or_insert_with(HashMap::new).entry(repo.to_string()).or_default() += 1;
    CHANGED.notify_all();
}

/// `repo`'s generation now.
pub fn generation(repo: &str) -> String {
    let c = COUNTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    format!("{}.{}", boot(), c.as_ref().and_then(|m| m.get(repo)).copied().unwrap_or(0))
}

/// Sleeps until `repo`'s generation differs from `since`, or `until`: the generation then.
pub fn wait_past(repo: &str, since: &str, until: Instant) -> String {
    let mut c = COUNTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        let now = format!("{}.{}", boot(), c.as_ref().and_then(|m| m.get(repo)).copied().unwrap_or(0));
        let left = until.saturating_duration_since(Instant::now());
        if now != since || left.is_zero() {
            return now;
        }
        c = CHANGED.wait_timeout(c, left).unwrap_or_else(std::sync::PoisonError::into_inner).0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_waiter_wakes_on_its_repos_change_and_not_anothers() {
        let g = generation("changes-a");
        assert_eq!(wait_past("changes-a", &g, Instant::now() + Duration::from_millis(100)), g, "nothing changed: the same");
        let t = std::thread::spawn(move || {
            let started = Instant::now();
            let now = wait_past("changes-a", &g, Instant::now() + Duration::from_secs(30));
            (now != g, started.elapsed())
        });
        std::thread::sleep(Duration::from_millis(200));
        bump("changes-b");
        std::thread::sleep(Duration::from_millis(200));
        bump("changes-a");
        let (changed, took) = t.join().unwrap();
        assert!(changed && took < Duration::from_secs(5), "{took:?}");
        // A generation from another process (a restart) is a change at once.
        assert_ne!(wait_past("changes-a", "0.0", Instant::now() + Duration::from_secs(30)), "0.0");
    }
}
