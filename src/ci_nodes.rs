//! Node health for CI's spawned boxes (mf-30k): a node whose boxes keep ending for
//! infrastructure reasons, rather than the job's own, is avoided until a canary box passes
//! there again. No one takes a node out of CI by hand after a fault, and none stays out by hand.
//!
//! The score lives in mf.db, so a restarted mf avoids the same nodes; a canary that passes on
//! one clears it. What is process-local (the job feed, the boxes) is not here.

use crate::ci_settings::{Sandbox, Settings};
use crate::ci_spawn;
use crate::forge::Forge;
use anyhow::Result;
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::path::Path;

/// How many infrastructure failures make a node suspect.
pub const SUSPECT_FAILURES: usize = 3;
/// How long a node's failures count: older ones are forgotten.
pub const WINDOW: i64 = 3600;
/// How often the scheduler canaries a suspect node.
pub const CANARY_EVERY: i64 = 600;
/// The meta key holding when the canaries last ran.
const CANARY_AT: &str = "node_canary_at";

/// A node mf avoids until a canary passes on it: its failures in the window, the last of them,
/// and since when it has been suspect.
#[derive(Debug, Clone, PartialEq)]
pub struct Suspect {
    pub node: String,
    pub failures: usize,
    pub last: i64,
    pub since: i64,
}

fn times(text: &str) -> Vec<i64> {
    serde_json::from_str(text).unwrap_or_default()
}

/// Counts one infrastructure failure against `node` at `at` (epoch seconds), and makes it
/// suspect once `SUSPECT_FAILURES` fall within `WINDOW`. A node already suspect stays so until
/// a canary clears it: an hour without a failure doesn't by itself say the node is well.
pub fn record_failure(root: &Path, node: &str, at: i64) -> Result<()> {
    let c = crate::store::open(root)?;
    // Reads, then writes (mf-xhe0).
    let tx = crate::store::write_tx(&c)?;
    let old: Option<(String, Option<i64>)> = tx
        .query_row("SELECT failures, suspect_since FROM node_health WHERE node = ?1", [node], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    #[cfg(test)]
    tests::between_read_and_write();
    let (mut list, mut since) = old.map_or((vec![], None), |(f, s)| (times(&f), s));
    list.push(at);
    list.retain(|t| *t >= at - WINDOW);
    list.sort_unstable();
    if since.is_none() && list.len() >= SUSPECT_FAILURES {
        since = Some(at);
    }
    let text = serde_json::to_string(&list)?;
    tx.execute(
        "INSERT INTO node_health (node, failures, suspect_since) VALUES (?1, ?2, ?3) ON CONFLICT(node) DO UPDATE SET failures = excluded.failures, suspect_since = excluded.suspect_since",
        rusqlite::params![node, text, since],
    )?;
    tx.commit()?;
    Ok(())
}

/// The nodes mf avoids now, alphabetically.
pub fn suspects(root: &Path) -> Result<Vec<Suspect>> {
    let c = crate::store::open(root)?;
    let mut st = c.prepare("SELECT node, failures, suspect_since FROM node_health WHERE suspect_since IS NOT NULL ORDER BY node")?;
    let rows = st.query_map([], |r| {
        let node: String = r.get(0)?;
        let list = times(&r.get::<_, String>(1)?);
        let since: i64 = r.get(2)?;
        Ok(Suspect { node, failures: list.len(), last: list.last().copied().unwrap_or(since), since })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The node names every spawn passes as `avoid`, but `except` (a canary's own node, which it
/// must not avoid).
pub fn avoid(root: &Path, except: Option<&str>) -> Result<Vec<String>> {
    Ok(suspects(root)?.into_iter().filter(|s| except != Some(s.node.as_str())).map(|s| s.node).collect())
}

/// A canary passed on `node`: it is taken back into CI, with no failures held against it.
pub fn clear(root: &Path, node: &str) -> Result<()> {
    let c = crate::store::open(root)?;
    c.execute("DELETE FROM node_health WHERE node = ?1", [node])?;
    Ok(())
}

/// Whether this is the moment to canary the suspects (and marking it so): once every
/// `CANARY_EVERY`, however often the scheduler looks.
pub fn due(root: &Path, now: i64) -> Result<bool> {
    let c = crate::store::open(root)?;
    let last = crate::store::meta_get(&c, CANARY_AT)?.and_then(|s| s.parse::<i64>().ok());
    if last.is_some_and(|t| now - t < CANARY_EVERY) {
        return Ok(false);
    }
    crate::store::meta_set(&c, CANARY_AT, Some(&now.to_string()))?;
    Ok(true)
}

/// The suspects as `/api/ci/drain` gives them, and the queue page's sub line: "node n2 avoided:
/// 3 box failures, last 01:12" (UTC, as mf's own times are). A database mf can't read is no
/// suspects, not an error for the page.
pub fn suspects_json(root: &Path) -> Value {
    let list = suspects(root).unwrap_or_default();
    let nodes: Vec<Value> = list
        .iter()
        .map(|s| json!({ "node": s.node, "failures": s.failures, "last": rfc3339(s.last), "since": rfc3339(s.since) }))
        .collect();
    json!({ "nodes": nodes, "text": text(&list) })
}

fn rfc3339(t: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(t, 0).map(|d| d.to_rfc3339())
}

/// What the queue page's sub line says of the suspects, one per node.
pub fn text(list: &[Suspect]) -> String {
    list.iter()
        .map(|s| {
            let at = chrono::DateTime::from_timestamp(s.last, 0).map(|d| d.format("%H:%M").to_string()).unwrap_or_default();
            format!("node {} avoided: {} box failure{}, last {}", s.node, s.failures, if s.failures == 1 { "" } else { "s" }, at)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// A canary now on every node mf avoids, whoever has already checked that it is due. The
/// scheduler runs this off its own thread: a canary can take a minute, and the schedules it fires
/// must not wait for it.
pub fn canary_suspects(forge: &Forge) -> Result<Vec<(String, bool)>> {
    let mut tried = vec![];
    for s in suspects(&forge.root.dir)? {
        match canary(forge, &s.node) {
            Ok(true) => {
                eprintln!("mf ci: canary on {} passed: the node is taken back into CI", s.node);
                tried.push((s.node, true));
            }
            Ok(false) => tried.push((s.node, false)),
            Err(e) => {
                eprintln!("mf ci: canary on {}: {e:#}", s.node);
                tried.push((s.node, false));
            }
        }
    }
    Ok(tried)
}

/// Runs one canary box for `node`: a minimal box in the CI image, placed with `only: [node]`.
pub fn canary(forge: &Forge, node: &str) -> Result<bool> {
    let settings = Settings::load(&forge.root)?;
    let Sandbox::Spawn(r) = &settings.sandbox else { return Ok(false) };
    let profile = settings.profiles.get("default").expect("the default profile is always there");
    let feed = ci_spawn::Feed::shared(r.feed_port)?;
    feed.offer_to_children(&r.gateway)?;
    ci_spawn::canary(r, feed, node, profile.boxed.image.as_deref(), &profile.boxed.memory, profile.boxed.cpus, &forge.root.dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp()
    }

    type Between = Box<dyn FnOnce()>;
    thread_local! {
        static BETWEEN: std::cell::RefCell<Option<Between>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn between_read_and_write() {
        if let Some(run) = BETWEEN.take() {
            run();
        }
    }

    #[test]
    fn a_write_by_another_connection_cant_come_between_counting_a_failures_read_and_write() {
        // mf-xhe0: in a deferred transaction that write succeeded, and the failure was then
        // refused at once with "database is locked", so it went uncounted.
        let f = crate::testfx::fx();
        let root = f.forge.root.dir.clone();
        let other = crate::store::open(&root).unwrap();
        // No waiting for the lock: it is held by this very thread.
        other.busy_timeout(std::time::Duration::ZERO).unwrap();
        let wrote = std::rc::Rc::new(std::cell::Cell::new(None));
        let seen = wrote.clone();
        BETWEEN.set(Some(Box::new(move || {
            seen.set(Some(crate::store::identity_set(&other, "alex", crate::wake::WICKET, "spiffe://t/z/a/a/alex").is_ok()));
        })));
        record_failure(&root, "n2", at("2026-12-09T01:12:00Z")).unwrap();
        assert_eq!(wrote.get(), Some(false), "the other connection's write waits for the count");
    }

    #[test]
    fn three_failures_within_the_hour_make_a_node_suspect_and_older_ones_are_forgotten() {
        let f = crate::testfx::fx();
        let root = &f.forge.root.dir;
        let now = at("2026-12-09T01:12:00Z");
        record_failure(root, "n2", now - 3000).unwrap();
        record_failure(root, "n2", now - 2000).unwrap();
        assert!(suspects(root).unwrap().is_empty(), "two failures don't make it suspect");
        record_failure(root, "n2", now).unwrap();
        let s = suspects(root).unwrap();
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!((s[0].node.as_str(), s[0].failures, s[0].last), ("n2", 3, now));
        assert_eq!(s[0].since, now, "suspect from the failure that made three");
        assert_eq!(avoid(root, None).unwrap(), ["n2"]);
        assert!(avoid(root, Some("n2")).unwrap().is_empty(), "a canary on n2 doesn't avoid n2");
        assert_eq!(text(&s), "node n2 avoided: 3 box failures, last 01:12");

        // Three failures spread over more than the hour are not a recent fault.
        let g = crate::testfx::fx();
        let root = &g.forge.root.dir;
        record_failure(root, "n3", now - 8000).unwrap();
        record_failure(root, "n3", now - 5000).unwrap();
        record_failure(root, "n3", now).unwrap();
        assert!(suspects(root).unwrap().is_empty(), "the first two fell out of the window");

        // A pass clears it, failures and all.
        clear(root, "n2").unwrap();
        assert!(suspects(root).unwrap().is_empty());
        record_failure(root, "n2", now + 10).unwrap();
        assert!(suspects(root).unwrap().is_empty(), "a cleared node starts again with no failures held");
    }

    #[test]
    fn the_suspects_are_json_for_the_drain_and_the_queue_pages_sub_line() {
        let f = crate::testfx::fx();
        let now = at("2026-12-09T01:12:00Z");
        for i in 0..3 {
            record_failure(&f.forge.root.dir, "n2", now - (2 - i) * 60).unwrap();
        }
        let v = suspects_json(&f.forge.root.dir);
        assert_eq!(v["text"], "node n2 avoided: 3 box failures, last 01:12");
        let n = &v["nodes"][0];
        assert_eq!((n["node"].as_str(), n["failures"].as_u64()), (Some("n2"), Some(3)));
        assert_eq!(n["last"], "2026-12-09T01:12:00+00:00");
        assert_eq!(n["since"], "2026-12-09T01:12:00+00:00");
    }

    #[test]
    fn the_scheduler_canaries_the_suspects_once_every_ten_minutes() {
        let f = crate::testfx::fx();
        let root = &f.forge.root.dir;
        let t0 = at("2026-12-09T01:12:00Z");
        assert!(due(root, t0).unwrap(), "the first look is the moment");
        assert!(!due(root, t0 + 60).unwrap(), "not a minute later");
        assert!(!due(root, t0 + CANARY_EVERY - 1).unwrap());
        assert!(due(root, t0 + CANARY_EVERY).unwrap(), "ten minutes on");
        // A suspect list is what the pass walks; with no [ci] spawn there is no node to ask.
        for i in 0..3 {
            record_failure(root, "n2", t0 + i).unwrap();
        }
        // As the scheduler does: when it is due, a canary on each suspect.
        assert!(due(root, t0 + 2 * CANARY_EVERY).unwrap());
        let tried = canary_suspects(&f.forge).unwrap();
        assert_eq!(tried, [("n2".to_string(), false)], "the suspect was tried, and mf's config can't clear it");
        assert_eq!(suspects(root).unwrap().len(), 1, "a canary that didn't run doesn't clear the node");
    }
}
