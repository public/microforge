//! `mf watch` (mf-83s): one long-lived Server-Sent Events connection per watcher, one line per
//! event on the branches it watches, so agents stop polling `mf queue`.
//!
//! Events are CI ended (`ci`), review requested / verdict / open review threads (`review`), a
//! branch entering the merge queue (`queued`), its queue place changing (`queue_place`), being
//! dropped (`dropped`), merging (`merged`, seen when the branch leaves the queue's rows and its
//! head is on main), and conflicting with main so it needs a rebase (`needs_rebase`).
//!
//! A background thread (the hub, one per server, leader only) polls the warm queue copies and
//! diffs each branch against its last seen state, appending events to mf.db's `watch_events` table
//! with increasing ids. `GET /api/watch?repo=<repo>[&branch=<branch>]` [or `&all=1`] tails that
//! log as `text/event-stream`: each event carries its id, name and JSON data. A reconnect sends
//! `Last-Event-ID` (or `from=<id>`) and gets every matching event after it, so a dropped
//! connection loses nothing. Without a last id it starts at the newest event (only what happens
//! next). A comment every 15 s keeps proxies from closing a quiet stream.
//!
//! Scope: `branch` watches one branch; `all=1` watches every branch in the repo (coordinator,
//! reviewer); neither watches only the asker's branches (those they last pushed).

use crate::base::{Error, now};
use crate::forge::Forge;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What a watcher sees: one branch, every branch, or the asker's own.
#[derive(Debug, Clone, PartialEq)]
pub enum Scope {
    Branch(String),
    All,
    Owned(String),
}

/// How often the hub checks the queue copies for changes.
const HUB_POLL: Duration = Duration::from_secs(1);
/// How often a quiet stream sends a comment line.
const HEARTBEAT: Duration = Duration::from_secs(15);
/// A stream closes after this long; the client reconnects from its last event id.
const MAX_AGE: Duration = Duration::from_secs(6 * 3600);
/// Streams open now, across the process.
static OPEN: AtomicUsize = AtomicUsize::new(0);
const MAX_OPEN: usize = 64;
const BATCH: usize = 200;

/// The per-branch state the hub compares. A queue row resets its head's CI, review and rebase
/// state when `sha` moves; the queue place is kept so a place change across a push still shows.
#[derive(Debug, Clone, Default, PartialEq)]
struct Seen {
    sha: Option<String>,
    ci: Option<String>,
    verdict: Option<String>,
    threads_open: u64,
    requested_at: Option<String>,
    merge_queue: Option<(u64, String, String)>,
    dropped: Option<String>,
    needs_rebase: bool,
}

fn seen_of(row: &Value) -> Seen {
    Seen {
        sha: row["sha"].as_str().map(str::to_string),
        ci: row["ci"].as_str().map(str::to_string),
        verdict: row["verdict"].as_str().map(str::to_string),
        threads_open: row["threads_open"].as_u64().unwrap_or(0),
        requested_at: row["requested_at"].as_str().map(str::to_string),
        merge_queue: row["merge_queue"].as_object().map(|m| {
            (
                m.get("place").and_then(Value::as_u64).unwrap_or(0),
                m.get("state").and_then(Value::as_str).unwrap_or("").to_string(),
                m.get("why").and_then(Value::as_str).unwrap_or("").to_string(),
            )
        }),
        dropped: row["dropped"].as_str().map(str::to_string),
        needs_rebase: row["conflicts"].as_array().is_some_and(|a| !a.is_empty()),
    }
}

fn base_event(kind: &str, repo: &str, row: &Value) -> Value {
    let git_ref = row["ref"].as_str().unwrap_or("");
    json!({
        "event": kind,
        "repo": repo,
        "branch": git_ref.trim_start_matches("refs/heads/"),
        "ref": git_ref,
        "issue": row["issue"],
        "sha": row["sha"],
        "at": now(),
    })
}

fn with(mut base: Value, extra: Value) -> Value {
    if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    base
}

/// The events one branch's new queue row means against its last seen state, and the state to keep.
fn diff(prev: &Seen, repo: &str, row: &Value) -> (Vec<(String, Value)>, Seen) {
    let cur = seen_of(row);
    let sha = cur.sha.clone().unwrap_or_default();
    let same_head = prev.sha.as_deref() == Some(sha.as_str());
    let old_ci = if same_head { prev.ci.clone() } else { None };
    let old_verdict = if same_head { prev.verdict.clone() } else { None };
    let old_requested = if same_head { prev.requested_at.clone() } else { None };
    let old_threads = if same_head { prev.threads_open } else { 0 };
    let old_needs = if same_head { prev.needs_rebase } else { false };
    let old_dropped = if same_head { prev.dropped.clone() } else { None };
    let mut out = vec![];
    // CI ended: a final result on the branch's head, once.
    if let Some(ci) = cur.ci.as_deref()
        && matches!(ci, "pass" | "fail" | "error")
        && old_ci.as_deref() != Some(ci)
    {
        out.push(("ci".into(), with(base_event("ci", repo, row), json!({ "status": ci }))));
    }
    // Review: a new request, a verdict change, or the open thread count moving.
    if let Some(at) = &cur.requested_at
        && old_requested.as_deref() != Some(at.as_str())
    {
        let mut d = with(base_event("review", repo, row), json!({ "what": "requested", "at": at }));
        if let Some(note) = row["note"].as_str() {
            d["note"] = json!(note);
        }
        out.push(("review".into(), d));
    }
    if let Some(v) = &cur.verdict
        && old_verdict.as_deref() != Some(v.as_str())
    {
        let mut d = with(base_event("review", repo, row), json!({ "what": "verdict", "verdict": v }));
        if let Some(at) = row["last_verdict"]["at"].as_str() {
            d["at"] = json!(at);
        }
        if let Some(kind) = row["last_verdict"]["kind"].as_str() {
            d["verdict"] = json!(kind);
        }
        out.push(("review".into(), d));
    }
    if cur.threads_open != old_threads {
        out.push(("review".into(), with(base_event("review", repo, row), json!({ "what": "threads", "open": cur.threads_open }))));
    }
    // The merge queue: entering it, and its place changing.
    match (&prev.merge_queue, &cur.merge_queue) {
        (None, Some((place, state, why))) => {
            out.push(("queued".into(), with(base_event("queued", repo, row), json!({ "place": place, "state": state, "why": why }))));
        }
        (Some((old_place, ..)), Some((place, state, why))) if old_place != place => {
            out.push(("queue_place".into(), with(base_event("queue_place", repo, row), json!({ "was": old_place, "place": place, "state": state, "why": why }))));
        }
        _ => {}
    }
    // Dropped from the queue, with why.
    if let Some(why) = &cur.dropped
        && old_dropped.as_deref() != Some(why.as_str())
    {
        out.push(("dropped".into(), with(base_event("dropped", repo, row), json!({ "why": why }))));
    }
    // Now conflicting with main: the branch needs a rebase.
    if cur.needs_rebase && !old_needs {
        let conflicts: Vec<&str> = row["conflicts"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        out.push(("needs_rebase".into(), with(base_event("needs_rebase", repo, row), json!({ "conflicts": conflicts }))));
    }
    (out, cur)
}

/// Starts the hub: one pass over every repo's warm queue copy each second, appending what changed
/// to `watch_events` (leader only, as the queue changes once). Each repo's first state is a silent
/// baseline taken only once its warm copy is built (every row has `queue_age_s`), so a restart
/// doesn't record a cold pending row's later `needs_rebase` or a landed branch's departure as news.
/// A server that isn't leader yet takes that baseline on its first pass as leader, not before.
pub fn spawn(forge: Arc<Forge>) {
    std::thread::spawn(move || {
        let mut state: HashMap<String, HashMap<String, Seen>> = HashMap::new();
        let mut baselined: HashSet<String> = HashSet::new();
        loop {
            crate::serve_lock::as_leader(|| match poll_all(&forge, &mut state, &mut baselined) {
                Ok(0) => {}
                Ok(n) => eprintln!("mf watch: {n} event(s)"),
                Err(e) => eprintln!("mf watch: {e:#}"),
            });
            std::thread::sleep(HUB_POLL);
        }
    });
}

/// The rows the hub reads: `Forge::queue_known`'s whole board rows (ci, verdict, threads_open,
/// requested_at, merge_queue, dropped, conflicts, sha). It depends on those fields; mf-cv9's
/// proposed merge-queue-only cache view is not enough and whichever of the two lands second must
/// keep them available here.
fn poll_all(forge: &Forge, state: &mut HashMap<String, HashMap<String, Seen>>, baselined: &mut HashSet<String>) -> anyhow::Result<usize> {
    let db = crate::store::open(&forge.root.dir)?;
    let repos = forge.live_repos().map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let mut written = 0;
    for name in repos {
        let rows = match forge.queue_known(Some(&name)) {
            Ok(Value::Array(items)) => items,
            Ok(_) => vec![],
            Err(e) => {
                eprintln!("mf watch: {name}: {e:?}");
                continue;
            }
        };
        if !baselined.contains(&name) {
            // A cold copy answers pending known-only rows with queue_age_s null: wait for the
            // warmer's built copy before taking this repo's baseline. An empty answer has no rows
            // to misread; its first branch later is real news.
            if !rows.is_empty() && !rows.iter().all(|r| r["queue_age_s"].is_number()) {
                continue;
            }
            let prev = state.entry(name.clone()).or_default();
            for row in &rows {
                if let Some(git_ref) = row["ref"].as_str() {
                    prev.insert(git_ref.to_string(), seen_of(row));
                }
            }
            baselined.insert(name.clone());
            continue;
        }
        let prev = state.entry(name.clone()).or_default();
        let mut present = HashSet::new();
        for row in rows.iter() {
            let Some(git_ref) = row["ref"].as_str() else { continue };
            present.insert(git_ref.to_string());
            if let Some(prev_seen) = prev.get_mut(git_ref) {
                let (events, next) = diff(prev_seen, &name, row);
                *prev_seen = next;
                for (kind, data) in events {
                    record_event(&db, &mut written, &name, git_ref, &kind, &data);
                }
            } else {
                let (events, next) = diff(&Seen::default(), &name, row);
                prev.insert(git_ref.to_string(), next);
                for (kind, data) in events {
                    record_event(&db, &mut written, &name, git_ref, &kind, &data);
                }
            }
        }
        // A watched branch gone from the queue's rows: archived by hand says archived, its head
        // now on main says merged.
        let gone: Vec<String> = prev.keys().filter(|r| !present.contains(*r)).cloned().collect();
        for git_ref in gone {
            record_gone(forge, &db, &mut written, &name, &git_ref);
            prev.remove(&git_ref);
        }
    }
    Ok(written)
}

/// Record what became of a watched branch that left the queue's rows: `archived` when it was
/// archived by hand (or `merged` when its head is on main). A merged branch keeps its old event.
fn record_gone(forge: &Forge, db: &Connection, written: &mut usize, repo: &str, git_ref: &str) {
    let branch = git_ref.trim_start_matches("refs/heads/");
    let Ok(st) = forge.status(repo, branch) else { return };
    if st["merge"] == "archived" || st["archived"]["manual"] == true {
        let at = now();
        let data = json!({
            "event": "archived", "repo": repo, "branch": branch, "ref": git_ref,
            "issue": st["issue"], "sha": st["sha"], "at": at,
            "archived": st["archived"],
        });
        record_event(db, written, repo, git_ref, "archived", &data);
    } else if st["merged"] == true {
        let at = now();
        let data = json!({
            "event": "merged", "repo": repo, "branch": branch, "ref": git_ref,
            "issue": st["issue"], "sha": st["sha"], "at": at,
        });
        record_event(db, written, repo, git_ref, "merged", &data);
    }
}

fn record_event(db: &Connection, written: &mut usize, repo: &str, git_ref: &str, kind: &str, data: &Value) {
    let at = data["at"].as_str().unwrap_or("").to_string();
    match crate::store::watch_event_add(db, repo, git_ref, kind, &data.to_string(), &at) {
        Ok(_) => *written += 1,
        Err(e) => eprintln!("mf watch: recording {kind} for {repo} {git_ref}: {e:#}"),
    }
}

/// Wake every open stream that is waiting: a new event is in mf.db (called by watch_event_add).
/// Open streams sleep on its change counter (mf-i3lj: the same mechanism the repos' waiters use):
/// they read mf.db when something is new, heartbeat or time out, not every 250 ms while idle.
pub(crate) fn events_changed() {
    crate::changes::bump(crate::changes::WATCH_EVENTS);
}

fn scope_matches(scope: &Scope, db: &Connection, repo: &str, git_ref: &str) -> bool {
    match scope {
        Scope::All => true,
        Scope::Branch(full) => git_ref == full,
        Scope::Owned(actor) => crate::store::branch_owner(db, repo, git_ref).ok().flatten().as_deref() == Some(actor.as_str()),
    }
}

/// An open `text/event-stream` of branch events: one event per read, heartbeats while quiet.
pub struct WatchStream {
    db: Connection,
    repo: String,
    scope: Scope,
    cursor: i64,
    pending: std::collections::VecDeque<Vec<u8>>,
    out: Vec<u8>,
    sent: usize,
    last_write: Instant,
    started: Instant,
    ended: bool,
}

impl Drop for WatchStream {
    fn drop(&mut self) {
        OPEN.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Opens a stream for `repo`. `branch` watches one branch, `all` every branch; neither the
/// actor's own branches. `from` is the last event id the client saw (else start at the newest).
pub fn open(forge: &Forge, repo: &str, branch: Option<&str>, all: bool, actor: &str, from: Option<i64>) -> Result<WatchStream, Error> {
    forge.repo(repo)?;
    if branch.is_some() && all {
        return Err(Error::BadRequest("branch and all can't both be set".into()));
    }
    let scope = match branch {
        Some(b) => Scope::Branch(crate::git::branch_ref(b).map_err(|e| Error::BadRequest(e.to_string()))?),
        None if all => Scope::All,
        None => Scope::Owned(actor.to_string()),
    };
    if OPEN.fetch_add(1, Ordering::SeqCst) >= MAX_OPEN {
        OPEN.fetch_sub(1, Ordering::SeqCst);
        return Err(Error::TooMany(format!("{MAX_OPEN} watch streams are open already")));
    }
    let db = match crate::store::open(&forge.root.dir) {
        Ok(c) => c,
        Err(e) => {
            OPEN.fetch_sub(1, Ordering::SeqCst);
            return Err(Error::Internal(e));
        }
    };
    let cursor = match from {
        Some(id) => id,
        None => match crate::store::watch_last_id(&db) {
            Ok(id) => id,
            Err(e) => {
                OPEN.fetch_sub(1, Ordering::SeqCst);
                return Err(Error::Internal(e));
            }
        },
    };
    let mut pending = std::collections::VecDeque::new();
    // Watching one branch that is already archived gets the archived event at once, not silence.
    if let Scope::Branch(full) = &scope {
        let branch = full.strip_prefix("refs/heads/").unwrap_or(full);
        if let Ok(st) = forge.status(repo, branch)
            && (st["merge"] == "archived" || st["archived"]["manual"] == true)
        {
            let data = json!({
                "event": "archived", "repo": repo, "branch": branch, "ref": full,
                "issue": st["issue"], "sha": st["sha"], "at": now(),
                "archived": st["archived"],
            });
            pending.push_back(format!("event: archived\ndata: {data}\n\n").into_bytes());
        }
    }
    Ok(WatchStream {
        db,
        repo: repo.to_string(),
        scope,
        cursor,
        pending,
        out: Vec::new(),
        sent: 0,
        last_write: Instant::now(),
        started: Instant::now(),
        ended: false,
    })
}

impl WatchStream {
    fn next_event(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        loop {
            if self.ended {
                return Ok(None);
            }
            if let Some(ev) = self.pending.pop_front() {
                return Ok(Some(ev));
            }
            // Check the generation before reading mf.db: if the hub records an event between
            // this query and the wait, the generation it bumped keeps us from sleeping through it.
            let generation = crate::changes::generation(crate::changes::WATCH_EVENTS);
            let rows = crate::store::watch_events_after(&self.db, &self.repo, self.cursor, BATCH).map_err(|e| std::io::Error::other(format!("{e:#}")))?;
            if !rows.is_empty() {
                self.cursor = rows.last().unwrap().0;
                for (id, git_ref, kind, data, at) in rows {
                    if !scope_matches(&self.scope, &self.db, &self.repo, &git_ref) {
                        continue;
                    }
                    let mut v: Value = serde_json::from_str(&data).unwrap_or_else(|_| json!({}));
                    if let Some(o) = v.as_object_mut() {
                        o.insert("id".into(), json!(id));
                        o.insert("event".into(), json!(kind));
                        if !o.contains_key("at") {
                            o.insert("at".into(), json!(at));
                        }
                    }
                    self.pending.push_back(format!("id: {id}\nevent: {kind}\ndata: {v}\n\n").into_bytes());
                }
                continue;
            }
            if self.started.elapsed() > MAX_AGE {
                self.ended = true;
                return Ok(None);
            }
            if self.last_write.elapsed() >= HEARTBEAT {
                return Ok(Some(b": watching\n\n".to_vec()));
            }
            // Sleep until the hub records something, or until the next heartbeat or end is due.
            let wait = HEARTBEAT
                .saturating_sub(self.last_write.elapsed())
                .min(MAX_AGE.saturating_sub(self.started.elapsed()))
                .max(Duration::from_millis(1));
            let timed_out = crate::changes::wait_past(crate::changes::WATCH_EVENTS, &generation, Instant::now() + wait) == generation;
            if timed_out {
                if self.started.elapsed() >= MAX_AGE {
                    self.ended = true;
                    return Ok(None);
                }
                if self.last_write.elapsed() >= HEARTBEAT {
                    return Ok(Some(b": watching\n\n".to_vec()));
                }
            }
        }
    }
}

impl Read for WatchStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.sent == self.out.len() {
            match self.next_event()? {
                Some(ev) => {
                    self.out = ev;
                    self.sent = 0;
                    self.last_write = Instant::now();
                }
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.out.len() - self.sent);
        buf[..n].copy_from_slice(&self.out[self.sent..self.sent + n]);
        self.sent += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(sha: &str, extra: Value) -> Value {
        let mut v = json!({
            "repo": "r", "ref": "refs/heads/agent/mf-9-x", "issue": "mf-9", "sha": sha,
            "ci": null, "verdict": null, "threads_open": 0, "requested_at": null,
            "last_verdict": null, "merge_queue": null, "dropped": null, "conflicts": [],
        });
        if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
            for (k, val) in e {
                o.insert(k.clone(), val.clone());
            }
        }
        v
    }

    fn kinds(events: &[(String, Value)]) -> Vec<&str> {
        events.iter().map(|(k, _)| k.as_str()).collect()
    }

    #[test]
    fn events_follow_ci_review_queue_place_drop_merge_prep_and_head_moves() {
        let first = row("a", json!({ "ci": "running" }));
        let mut seen = seen_of(&first);
        assert!(diff(&seen, "r", &first).0.is_empty(), "a running CI is not an end");
        let passed = row("a", json!({ "ci": "pass" }));
        let (ev, next) = diff(&seen, "r", &passed);
        assert_eq!(kinds(&ev), ["ci"]);
        assert_eq!((ev[0].1["event"].as_str(), ev[0].1["status"].as_str(), ev[0].1["issue"].as_str()), (Some("ci"), Some("pass"), Some("mf-9")));
        seen = next;
        assert!(diff(&seen, "r", &passed).0.is_empty(), "the same result again is not news");

        // Review: a request, a verdict, open threads to act on.
        let req = row("a", json!({ "ci": "pass", "requested_at": "2026-12-15T10:00:00Z", "note": "please look" }));
        let (ev, next) = diff(&seen, "r", &req);
        assert_eq!(kinds(&ev), ["review"]);
        assert_eq!((ev[0].1["what"].as_str(), ev[0].1["note"].as_str()), (Some("requested"), Some("please look")));
        seen = next;
        let verdict = row("a", json!({ "ci": "pass", "requested_at": "2026-12-15T10:00:00Z", "verdict": "approve", "last_verdict": { "kind": "approve", "at": "2026-12-15T10:05:00Z" } }));
        let (ev, next) = diff(&seen, "r", &verdict);
        assert_eq!(kinds(&ev), ["review"]);
        assert_eq!((ev[0].1["what"].as_str(), ev[0].1["verdict"].as_str()), (Some("verdict"), Some("approve")));
        seen = next;
        let threads = row("a", json!({ "ci": "pass", "verdict": "approve", "last_verdict": { "kind": "approve", "at": "2026-12-15T10:05:00Z" }, "threads_open": 2 }));
        let (ev, next) = diff(&seen, "r", &threads);
        assert_eq!(kinds(&ev), ["review"]);
        assert_eq!((ev[0].1["what"].as_str(), ev[0].1["open"].as_u64()), (Some("threads"), Some(2)));
        seen = next;

        // Queued, its place changes, then it is dropped with why.
        let state = json!({ "ci": "pass", "verdict": "approve", "last_verdict": { "kind": "approve", "at": "2026-12-15T10:05:00Z" }, "threads_open": 2 });
        let mut q = state.clone();
        q["merge_queue"] = json!({ "place": 1, "state": "queued", "why": "waiting its turn" });
        let queued = row("a", q);
        let (ev, next) = diff(&seen, "r", &queued);
        assert_eq!(kinds(&ev), ["queued"]);
        assert_eq!(ev[0].1["place"].as_u64(), Some(1));
        seen = next;
        let mut m = state.clone();
        m["merge_queue"] = json!({ "place": 3, "state": "queued", "why": "waiting its turn" });
        let moved = row("a", m);
        let (ev, next) = diff(&seen, "r", &moved);
        assert_eq!(kinds(&ev), ["queue_place"]);
        assert_eq!((ev[0].1["was"].as_u64(), ev[0].1["place"].as_u64()), (Some(1), Some(3)));
        seen = next;
        let mut dr = state.clone();
        dr["dropped"] = json!("conflicts with main: a");
        let dropped = row("a", dr);
        let (ev, next) = diff(&seen, "r", &dropped);
        assert_eq!(kinds(&ev), ["dropped"]);
        assert!(ev[0].1["why"].as_str().unwrap().contains("conflicts with main"));
        seen = next;

        // Conflicting with main: needs a rebase, once.
        let mut cl = state.clone();
        cl["conflicts"] = json!(["a"]);
        let clash = row("a", cl);
        let (ev, next) = diff(&seen, "r", &clash);
        assert_eq!(kinds(&ev), ["needs_rebase"]);
        assert_eq!(ev[0].1["conflicts"], json!(["a"]));
        seen = next;
        assert!(diff(&seen, "r", &clash).0.is_empty());

        // A moved head starts its own CI/review/rebase state; the old head's result is not news.
        let moved_head = row("b", json!({ "ci": "pass" }));
        let (ev, next) = diff(&seen, "r", &moved_head);
        assert_eq!(kinds(&ev), ["ci"], "the new head's pass is its own event");
        assert_eq!(next.sha.as_deref(), Some("b"));
        assert!(!next.needs_rebase);
    }

    #[test]
    fn a_restart_baselines_from_the_warm_copy_and_does_not_replay_conflicts_or_landed_branches() {
        // mf-83s review: after a deploy the queue cache is cold, so the hub's first pass saw
        // known-only pending rows (no conflicts, landed branches not yet dropped). Once the
        // warmer built the copy, every conflicting branch emitted needs_rebase and every landed
        // branch emitted merged, flooding --all watchers. The baseline waits for the built copy.
        let f = crate::testfx::fx();
        // A landed branch: its patch is on main too (cherry-picked equivalent), so the warm copy
        // drops it as all-in even though its branch ref still exists.
        f.commit_file("agent/mf-2-landed", Some("main"), "landed.txt", "landed\n");
        f.commit_file("main", Some("main"), "landed.txt", "landed\n");
        // A conflicting branch: it and main both change shared.txt. Its CI passed, as a live
        // branch's has, so the queue computes its merge state against main.
        let clash_sha = f.commit_file("agent/mf-1-clash", Some("main"), "shared.txt", "branch side\n");
        f.commit_file("main", Some("main"), "shared.txt", "main side\n");
        f.note_on(&clash_sha, "refs/heads/agent/mf-1-clash", "pass", 1, "2026-12-15T10:00:00Z");

        let mut state: HashMap<String, HashMap<String, Seen>> = HashMap::new();
        let mut baselined: HashSet<String> = HashSet::new();
        let events = || crate::store::watch_last_id(&crate::store::open(&f.forge.root.dir).unwrap()).unwrap();
        let cold = f.forge.queue_known(Some("r")).unwrap();
        let cold_rows = cold.as_array().unwrap();
        assert!(cold_rows.iter().any(|r| r["ref"] == "refs/heads/agent/mf-1-clash" && r["queue_age_s"].is_null()), "a cold copy has pending rows: {cold}");
        assert_eq!(poll_all(&f.forge, &mut state, &mut baselined).unwrap(), 0);
        assert!(!baselined.contains("r"), "the cold pending rows are not the baseline");
        assert_eq!(events(), 0, "a restart records nothing from the cold copy");

        // The warmer builds the copy: the conflicting branch now says conflicts, the landed one is gone.
        let _ = f.forge.queue_fresh(Some("r")).unwrap();
        let warm = f.forge.queue_known(Some("r")).unwrap();
        let warm_rows = warm.as_array().unwrap();
        assert!(warm_rows.iter().all(|r| r["queue_age_s"].is_number()), "warm copy rows carry their age: {warm}");
        let clash = warm_rows.iter().find(|r| r["ref"] == "refs/heads/agent/mf-1-clash").unwrap_or_else(|| panic!("{warm}"));
        assert_eq!(clash["conflicts"], json!(["shared.txt"]), "{warm}");
        assert!(!warm_rows.iter().any(|r| r["ref"] == "refs/heads/agent/mf-2-landed"), "the landed branch is gone from the warm copy: {warm}");

        // First pass on the built copy is the silent baseline; no needs_rebase or merged news.
        assert_eq!(poll_all(&f.forge, &mut state, &mut baselined).unwrap(), 0);
        assert!(baselined.contains("r"));
        assert_eq!(poll_all(&f.forge, &mut state, &mut baselined).unwrap(), 0);
        assert_eq!(events(), 0, "no needs_rebase from the conflicting branch and no merged from the landed one after warm-up");
        // The conflicting branch's baseline remembers it already conflicts, so the next copy is quiet too.
        assert!(state["r"]["refs/heads/agent/mf-1-clash"].needs_rebase);
    }

    #[test]
    fn scope_watches_one_branch_everything_or_only_the_askers_own() {
        let d = tempfile::tempdir().unwrap();
        let root = crate::config::Root::new(d.path());
        root.ensure().unwrap();
        let db = crate::store::open(&root.dir).unwrap();
        crate::store::set_branch_owner(&db, "r", "refs/heads/agent/mf-1-a", "alex").unwrap();
        crate::store::set_branch_owner(&db, "r", "refs/heads/agent/mf-2-b", "bob").unwrap();
        let a = "refs/heads/agent/mf-1-a";
        let b = "refs/heads/agent/mf-2-b";
        assert!(scope_matches(&Scope::Owned("alex".into()), &db, "r", a));
        assert!(!scope_matches(&Scope::Owned("alex".into()), &db, "r", b));
        assert!(scope_matches(&Scope::All, &db, "r", a) && scope_matches(&Scope::All, &db, "r", b));
        assert!(scope_matches(&Scope::Branch(a.into()), &db, "r", a));
        assert!(!scope_matches(&Scope::Branch(a.into()), &db, "r", b));
    }
    #[test]
    fn a_branch_archived_by_hand_says_archived_in_watch_events_and_at_once_in_its_stream() {
        let _serial = crate::archive::test_serial();
        let f = crate::testfx::fx();
        let _ = f.commit("agent/x", Some("main"), "x");
        crate::archive::archive_manual(&f.forge, &f.owner, "r", "agent/x", "old work").unwrap();
        let db = crate::store::open(&f.forge.root.dir).unwrap();
        let mut written = 0;
        record_gone(&f.forge, &db, &mut written, "r", "refs/heads/agent/x");
        assert_eq!(written, 1, "the hub records the archived event");
        let rows = crate::store::watch_events_after(&db, "r", 0, 10).unwrap();
        let (_, _, kind, data, _) = rows.last().unwrap();
        assert_eq!(kind, "archived", "{rows:?}");
        let v: Value = serde_json::from_str(data).unwrap();
        assert_eq!((v["event"].as_str(), v["branch"].as_str(), v["archived"]["why"].as_str()), (Some("archived"), Some("agent/x"), Some("old work")), "{v}");
        // A watch opened on an already archived branch gets the event at once.
        let mut stream = open(&f.forge, "r", Some("agent/x"), false, "alex", None).unwrap();
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).unwrap();
        let text = String::from_utf8_lossy(&buf[..n]);
        assert!(text.contains("event: archived") && text.contains("old work") && text.contains("agent/x"), "{text}");
    }

}
