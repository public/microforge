//! The merge queue (mf-grr.4, mf-grr.6). main only moves by fast-forward, so sibling
//! branches stop fitting once one of them lands. As GitHub's queue does, each queued branch is
//! tested as a stacked candidate: main, every branch ahead of it in the queue, and it, squashed
//! on the server into one commit (mf-ab8, Alex 2026-12-05: developers merge main into their
//! branches, which a rebase undid): its net change, its first author (others as Co-authored-by),
//! every commit's title and body in order but merges, microforge the committer. A branch that is
//! already one commit on its base is its own candidate. Kept under refs/mf/queue/<id>, up to an
//! adaptive batch size per repo (mf-olrp): exponentially weighted seen/bad verdicts.
//!
//! Batched (mf-myo.1, Alex 2026-12-05: one CI run for N branches): only the top candidate of the
//! stack runs CI, since it holds main and every branch below it. When it passes, so do they all:
//! each branch in turn moves to its candidate and main fast-forwards through them. When it fails,
//! the queue bisects: it runs the candidate halfway between the highest one known to pass (or
//! main) and the lowest known to fail, until a failure sits directly on a pass; that branch's own
//! change is to blame, so it alone is dropped with the reason, and the ones above it are rebuilt
//! without it. A conflict drops a branch the same way.
//!
//! State: the `merge_queue` table in mf.db (mf-chb.1), one row per entry, worked by one thread;
//! an older `<root>/merge-queue.json` is imported once.

use crate::approvals::Approvals;
use crate::change_requests::ChangeRequests;
use crate::config::{Principal, Role, Root};
use crate::base::{CiNote, MAIN};
use crate::ci_results::CiResults;
use crate::forge::Forge;
use crate::git;
use crate::refs::Refs;
use anyhow::{Context, Result, bail};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub repo: String,
    /// `refs/heads/...`
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// Who queued it: the merge is theirs.
    pub by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<String>,
    pub added: String,
    /// queued | rebased | merged | dropped | archived | unqueued
    pub state: String,
    /// What happened last, for people.
    #[serde(default)]
    pub why: String,
    /// The commit mf is waiting on: its candidate (mf-grr.6), or the branch's head when queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    /// What its candidate is built on: main, or the candidate ahead of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// The branch's head its candidate was built from: a push since means a rebuild.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The branch head the queue accepted: the one its own CI passed on when it was queued, or a
    /// later head that was a rebase of it (same patch-id) or a push by a token that may merge. A
    /// head that is neither is not what was approved, so the entry drops (mf-14i7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved: Option<String>,
    /// How many times mf has tested the candidate again after a run that failed only on mf's own
    /// setup (mf-cgr): at most once, then a failure like it is the candidate's drop.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retests: u32,
    /// How many of those runs again were for a box that died after its job started (mf-gdya
    /// review): only these bound `Infra::Started`, so a gateway outage's not-started runs before
    /// don't make the first died-twice a failure at once.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub died: u32,
    /// Its row in mf.db (0 before it has one).
    #[serde(skip)]
    pub id: i64,
    /// Queued with --first (mf-62g): a running batch doesn't keep it out (mf-49m).
    #[serde(skip)]
    pub first: bool,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl Entry {
    pub fn open(&self) -> bool {
        matches!(self.state.as_str(), "queued" | "rebased")
    }
}

/// A review count together with the commit it was read from, in the store `forge.reviews` reads
/// (mf-bi3l round 7): a count is a mark only for that exact commit. Anywhere the head and the
/// count's commit don't match, or the count isn't known, the mark is absent and the time fallback
/// applies (a verdict in the same second counts as after it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewMark {
    pub sha: String,
    pub seen: i64,
}

impl ReviewMark {
    /// The count if this mark was read from `head`, else None.
    fn for_head(&self, head: &str) -> Option<i64> {
        (self.sha == head).then_some(self.seen)
    }
}

/// A branch whose head moved between the commit an action named (an approval or a when-green
/// check) and the head the queue resolved under FILE (mf-bi3l round 8). Nothing is recorded or
/// queued for the new head: its own review is needed.
#[derive(Debug)]
pub(crate) struct BranchMoved {
    pub branch: String,
    pub head: String,
}

impl std::fmt::Display for BranchMoved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the branch {} moved to {} and needs its own review", self.branch, self.head)
    }
}

impl std::error::Error for BranchMoved {}

/// A durable policy refusal, rather than a transient storage or Git failure.
#[derive(Debug)]
pub(crate) struct QueueRefusal(pub String);

impl std::fmt::Display for QueueRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}

impl std::error::Error for QueueRefusal {}

/// A branch whose own CI was still running when its queueing was asked for (mf-6ub): mf queues it
/// when that head passes, and lapses the request (telling `by`) if it fails or the head moves.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WhenGreen {
    pub repo: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub sha: String,
    pub by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<String>,
    pub at: String,
    #[serde(skip)]
    pub seen: Option<ReviewMark>,
}

static FILE: Mutex<()> = Mutex::new(());

/// The queue's lock, for a test of what runs beside a step.
#[cfg(test)]
pub(crate) fn hold_file() -> std::sync::MutexGuard<'static, ()> {
    FILE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Wait briefly for the queue's lock, as a request does before archiving a branch (mf-nrbh): a
/// pass that holds it for long (a batch under test) makes archive refuse, not wait indefinitely.
/// Tests wait as long as production: under a test binary's parallel tests an ordinary queue add
/// can hold the shared lock past a few milliseconds, which is not the busy refusal this is for.
pub(crate) fn archive_lock() -> Result<std::sync::MutexGuard<'static, ()>> {
    let wait = std::time::Duration::from_millis(2500);
    let start = std::time::Instant::now();
    loop {
        match FILE.try_lock() {
            Ok(g) => return Ok(g),
            Err(std::sync::TryLockError::Poisoned(_)) => return Ok(FILE.lock().unwrap_or_else(|e| e.into_inner())),
            Err(std::sync::TryLockError::WouldBlock) if start.elapsed() < wait => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(std::sync::TryLockError::WouldBlock) => bail!("the queue is busy, try again"),
        }
    }
}

/// What a cleanup may remove when a new branch of the same name is already live: only rows that
/// belonged to the archived commit (queue ids and spool rows up to the snapshot, waits and marks
/// for that commit, and the callers recorded at archiving time).
pub(crate) struct ForgetScope<'a> {
    pub sha: &'a str,
    pub queue_max_id: i64,
    pub spool_max_id: i64,
    pub old_callers: &'a str,
}

/// Removes a now-archived branch from the queue and every wait that belonged to its name: open
/// entries become `archived`, its candidate ref, waiting CI spool rows, when-green marks, passkey
/// asks, notices and per-branch caller records go. `branch_owner` stays, so restore still knows
/// its owner until a new branch of that name is pushed. Caller holds FILE and `Forge.write`.
pub(crate) fn forget_archived(forge: &Forge, repo: &str, git_ref: &str, why: &str) -> Result<()> {
    forget_archived_with(forge, repo, git_ref, why, None)
}

/// As `forget_archived`, but only removes what belonged to the archived commit.
pub(crate) fn forget_archived_scoped(forge: &Forge, repo: &str, git_ref: &str, why: &str, scope: &ForgetScope<'_>) -> Result<()> {
    forget_archived_with(forge, repo, git_ref, why, Some(scope))
}

fn forget_archived_with(forge: &Forge, repo: &str, git_ref: &str, why: &str, scope: Option<&ForgetScope<'_>>) -> Result<()> {
    let c = db(forge)?;
    let repo_dir = forge.repo(repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let open_ids: Vec<i64> = match scope {
        Some(s) => {
            let mut st = c.prepare("SELECT id FROM merge_queue WHERE repo = ?1 AND git_ref = ?2 AND state IN ('queued', 'rebased') AND id <= ?3")?;
            st.query_map(rusqlite::params![repo, git_ref, s.queue_max_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        }
        None => {
            let mut st = c.prepare("SELECT id FROM merge_queue WHERE repo = ?1 AND git_ref = ?2 AND state IN ('queued', 'rebased')")?;
            st.query_map(rusqlite::params![repo, git_ref], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        }
    };
    let refs = crate::refs::BareRefs::new(&repo_dir);
    for id in &open_ids {
        let cand = format!("refs/mf/queue/{id}");
        if refs.resolve(&cand)?.is_some() {
            refs.swap(&cand, None, None, "mf archive: remove archived branch's candidate")?;
        }
    }
    // Tables created lazily by their features: make them exist before deleting from them.
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS passkey_asked (repo TEXT NOT NULL, git_ref TEXT NOT NULL, user TEXT NOT NULL, digest TEXT NOT NULL, approval TEXT NOT NULL, action TEXT NOT NULL, PRIMARY KEY (repo, git_ref, user, digest));
         CREATE TABLE IF NOT EXISTS merger_head (repo TEXT NOT NULL, git_ref TEXT NOT NULL, sha TEXT NOT NULL, PRIMARY KEY (repo, git_ref, sha));
         CREATE TABLE IF NOT EXISTS branch_callers (repo TEXT NOT NULL, git_ref TEXT NOT NULL, role TEXT NOT NULL, principal TEXT NOT NULL, session TEXT, at TEXT NOT NULL, PRIMARY KEY (repo, git_ref, role));",
    )?;
    let tx = c.unchecked_transaction()?;
    match scope {
        None => {
            tx.execute(
                "UPDATE merge_queue SET state = 'archived', why = ?3 WHERE repo = ?1 AND git_ref = ?2 AND state IN ('queued', 'rebased')",
                rusqlite::params![repo, git_ref, format!("archived: {why}")],
            )?;
        }
        Some(s) => {
            tx.execute(
                "UPDATE merge_queue SET state = 'archived', why = ?3 WHERE repo = ?1 AND git_ref = ?2 AND state IN ('queued', 'rebased') AND id <= ?4",
                rusqlite::params![repo, git_ref, format!("archived: {why}"), s.queue_max_id],
            )?;
        }
    }
    for id in &open_ids {
        tx.execute("DELETE FROM queue_review_seen WHERE entry = ?1", [id])?;
    }
    let exists_in = |name: &str| -> rusqlite::Result<bool> {
        tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)", [name], |r| r.get(0))
    };
    match scope {
        None => {
            for table in [
                "when_green", "when_green_unreadable", "linger_stretched", "merge_ready_seen",
                "ci_finished_seen", "behind_main_seen", "conflict_told", "branch_callers",
                "merger_head", "passkey_asked", "spool",
            ] {
                if exists_in(table)? {
                    tx.execute(&format!("DELETE FROM {table} WHERE repo = ?1 AND git_ref = ?2"), rusqlite::params![repo, git_ref])?;
                }
            }
        }
        Some(s) => {
            // Per-commit waits and marks: only the archived commit's.
            for table in ["when_green", "when_green_unreadable", "linger_stretched", "merge_ready_seen", "ci_finished_seen", "merger_head"] {
                if exists_in(table)? {
                    tx.execute(&format!("DELETE FROM {table} WHERE repo = ?1 AND git_ref = ?2 AND sha = ?3"), rusqlite::params![repo, git_ref, s.sha])?;
                }
            }
            for table in ["behind_main_seen", "conflict_told"] {
                if exists_in(table)? {
                    tx.execute(&format!("DELETE FROM {table} WHERE repo = ?1 AND git_ref = ?2 AND head = ?3"), rusqlite::params![repo, git_ref, s.sha])?;
                }
            }
            if exists_in("passkey_asked")? {
                let asks: Vec<(String, String, String)> = {
                    let mut st = tx.prepare("SELECT user, digest, action FROM passkey_asked WHERE repo = ?1 AND git_ref = ?2")?;
                    st.query_map(rusqlite::params![repo, git_ref], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?
                };
                for (user, digest, action) in asks {
                    let belongs = crate::policy::parse_merge_action(&action).is_none_or(|(_, sha, _, _)| sha == s.sha);
                    if belongs {
                        tx.execute("DELETE FROM passkey_asked WHERE repo = ?1 AND git_ref = ?2 AND user = ?3 AND digest = ?4", rusqlite::params![repo, git_ref, user, digest])?;
                    }
                }
            }
            if exists_in("branch_callers")? {
                let old: Vec<serde_json::Value> = serde_json::from_str(s.old_callers).unwrap_or_default();
                for v in old {
                    let (Some(role), Some(principal), Some(at)) = (v["role"].as_str(), v["principal"].as_str(), v["at"].as_str()) else { continue };
                    let session = v["session"].as_str();
                    tx.execute(
                        "DELETE FROM branch_callers WHERE repo = ?1 AND git_ref = ?2 AND role = ?3 AND principal = ?4 AND session IS ?5 AND at = ?6",
                        rusqlite::params![repo, git_ref, role, principal, session, at],
                    )?;
                }
            }
            if exists_in("spool")? {
                tx.execute("DELETE FROM spool WHERE repo = ?1 AND git_ref = ?2 AND sha = ?3 AND id <= ?4", rusqlite::params![repo, git_ref, s.sha, s.spool_max_id])?;
            }
        }
    }
    tx.commit()?;
    crate::base::mark_queue_dirty(&forge.root.dir, repo);
    Ok(())
}

/// When a merge-ready notice was last attempted, per (root, repo, ref, sha) (mf-wbi.4): a failed
/// attempt (no gateway, an unlinked reviewer/owner) is remembered too, for a few minutes, so queue
/// reads do not repeat its git work on every request.
type MergeReadyTried = std::collections::HashMap<(String, String, String, String), std::time::Instant>;
static MERGE_READY_TRIED: Mutex<Option<MergeReadyTried>> = Mutex::new(None);
const MERGE_READY_RETRY: Duration = Duration::from_secs(5 * 60);

fn db(forge: &Forge) -> Result<rusqlite::Connection> {
    db_root(&forge.root)
}

pub(crate) fn db_root(root: &Root) -> Result<rusqlite::Connection> {
    let c = crate::store::open(&root.dir)?;
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_queue (
            id INTEGER PRIMARY KEY AUTOINCREMENT, repo TEXT NOT NULL, git_ref TEXT NOT NULL, by TEXT NOT NULL,
            on_behalf_of TEXT, added TEXT NOT NULL, state TEXT NOT NULL, why TEXT NOT NULL, sha TEXT, first_at INTEGER)",
    )?;
    // The current run of drops on one failure line (mf-7iv), per repo: a restart must neither
    // forget how far a streak got nor tell its watchers twice.
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS queue_streak (
            repo TEXT PRIMARY KEY, line TEXT NOT NULL, sample TEXT NOT NULL, count INTEGER NOT NULL,
            drops TEXT NOT NULL, base TEXT NOT NULL, told INTEGER NOT NULL)",
    )?;
    crate::store::add_column(&c, "merge_queue", "first_at", "INTEGER")?;
    crate::store::add_column(&c, "merge_queue", "base", "TEXT")?;
    crate::store::add_column(&c, "merge_queue", "head", "TEXT")?;
    crate::store::add_column(&c, "merge_queue", "retests", "INTEGER")?;
    crate::store::add_column(&c, "merge_queue", "approved", "TEXT")?;
    crate::store::add_column(&c, "merge_queue", "died", "INTEGER")?;
    // Each repo's adaptive batch size (mf-dd7): the size the next batch starts at, the size of
    // the batch now being searched (kept until that search ends), and whether it has failed yet.
    // The history is the recent pass rate a new repo's first size comes from.
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS queue_batch_size (
            repo TEXT PRIMARY KEY, size INTEGER NOT NULL, current INTEGER, failed INTEGER NOT NULL DEFAULT 0)",
    )?;
    crate::store::add_column(&c, "queue_batch_size", "seen", "REAL")?;
    crate::store::add_column(&c, "queue_batch_size", "bad", "REAL")?;
    crate::store::add_column(&c, "queue_batch_size", "seeded", "INTEGER")?;
    // A past own-failure drop whose weight is taken back if that same branch head merges later.
    c.execute_batch("CREATE TABLE IF NOT EXISTS queue_drop_weight (repo TEXT NOT NULL, head TEXT NOT NULL, weight REAL NOT NULL, PRIMARY KEY (repo, head))")?;
    // Distinct bad [merge_queue] settings already told to main_watchers (once each).
    c.execute_batch("CREATE TABLE IF NOT EXISTS queue_config_told (repo TEXT NOT NULL, problem TEXT NOT NULL, PRIMARY KEY (repo, problem))")?;
    // For each head an entry was queued or accepted on (a same-patch rebase appends its new
    // head): how many of that head's reviews were already there then (mf-bi3l). A counting
    // "changes" added after that stops it before its merge.
    c.execute_batch("CREATE TABLE IF NOT EXISTS queue_review_seen (entry INTEGER NOT NULL, head TEXT NOT NULL, seen INTEGER NOT NULL, ord INTEGER NOT NULL, PRIMARY KEY (entry, head))")?;
    // Requests to queue a branch once its own CI passes (mf-6ub), one per branch: the head they
    // were made on, who asked, and when.
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS when_green (
            repo TEXT NOT NULL, git_ref TEXT NOT NULL, sha TEXT NOT NULL, by TEXT NOT NULL,
            on_behalf_of TEXT, at TEXT NOT NULL, seen INTEGER, seen_sha TEXT, PRIMARY KEY (repo, git_ref)
        )",
    )?;
    crate::store::add_column(&c, "when_green", "seen", "INTEGER")?;
    crate::store::add_column(&c, "when_green", "seen_sha", "TEXT")?;
    // A when-green request whose reviews couldn't be read is logged once per state (mf-bi3l
    // round 4), not on every queue sweep tick.
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS when_green_unreadable (
            repo TEXT NOT NULL, git_ref TEXT NOT NULL, sha TEXT NOT NULL, at TEXT NOT NULL,
            PRIMARY KEY (repo, git_ref, sha, at)
        )",
    )?;
    // A when-green branch whose due CI stretched a batch's linger (mf-wbi.5): one stretch per
    // branch head, remembered across restarts, never extended a second time.
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS linger_stretched (
            repo TEXT NOT NULL, git_ref TEXT NOT NULL, sha TEXT NOT NULL, until INTEGER NOT NULL,
            at INTEGER NOT NULL, PRIMARY KEY (repo, git_ref, sha)
        )",
    )?;
    // A repo's queue an owner paused (mf-zy1d): who, why and when; no row is not paused.
    c.execute_batch("CREATE TABLE IF NOT EXISTS queue_paused (repo TEXT PRIMARY KEY, by TEXT NOT NULL, why TEXT NOT NULL, at TEXT NOT NULL)")?;
    // The file an older mf kept, once.
    let old = root.dir.join("merge-queue.json");
    if old.exists() {
        let s = std::fs::read_to_string(&old).with_context(|| format!("reading {}", old.display()))?;
        let q: Vec<Entry> = serde_json::from_str(&s).with_context(|| format!("parsing {}", old.display()))?;
        let tx = c.unchecked_transaction()?;
        for e in &q {
            insert(&tx, e)?;
        }
        tx.commit()?;
        std::fs::rename(&old, root.dir.join("merge-queue.json.imported"))?;
    }
    Ok(c)
}

fn insert(c: &rusqlite::Connection, e: &Entry) -> Result<i64> {
    c.execute(
        "INSERT INTO merge_queue (repo, git_ref, by, on_behalf_of, added, state, why, sha, retests, approved) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        rusqlite::params![e.repo, e.git_ref, e.by, e.on_behalf_of, e.added, e.state, e.why, e.sha, e.retests, e.approved],
    )?;
    Ok(c.last_insert_rowid())
}

/// The branch refs of `repo` with an open queue entry (mf-wbi.2): the queue owns rebasing them,
/// and tells their owners itself when it drops or retests one (mf-wbi.1).
pub fn queued_refs(root: &Root, repo: &str) -> std::collections::HashSet<String> {
    queued_refs_checked(root, repo).unwrap_or_default()
}

/// As `queued_refs`, but an unreadable database or table is an error instead of an empty queue
/// (used by `--in-main`, where treating a failed read as "nothing queued" would archive a queued
/// branch).
pub fn queued_refs_checked(root: &Root, repo: &str) -> Result<std::collections::HashSet<String>> {
    let c = db_root(root)?;
    let mut st = c.prepare("SELECT git_ref FROM merge_queue WHERE repo = ?1 AND state IN ('queued', 'rebased')")?;
    let rows = st.query_map([repo], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<std::collections::HashSet<_>>>()?)
}

/// When each branch in `repo` was last put in the merge queue, whatever became of that entry:
/// git_ref to its latest `added` time. For the queue view's "touched" measure (mf-28z3).
pub fn latest_entry_times(root: &Root, repo: &str) -> Result<std::collections::HashMap<String, String>> {
    let c = db_root(root)?;
    let mut st = c.prepare("SELECT git_ref, MAX(added) FROM merge_queue WHERE repo = ?1 GROUP BY git_ref")?;
    let rows = st.query_map([repo], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut out = std::collections::HashMap::new();
    for row in rows {
        let (full, at) = row?;
        out.insert(full, at);
    }
    Ok(out)
}

pub fn load(forge: &Forge) -> Result<Vec<Entry>> {
    let c = db(forge)?;
    let mut st = c.prepare("SELECT id, repo, git_ref, by, on_behalf_of, added, state, why, sha, base, head, retests, first_at IS NOT NULL, approved, died FROM merge_queue
         ORDER BY CASE WHEN state = 'rebased' THEN 0 WHEN first_at IS NOT NULL THEN 1 ELSE 2 END, first_at DESC, id")?;
    let v = st
        .query_map([], |r| {
            Ok(Entry { id: r.get(0)?, repo: r.get(1)?, git_ref: r.get(2)?, by: r.get(3)?, on_behalf_of: r.get(4)?, added: r.get(5)?, state: r.get(6)?, why: r.get(7)?, sha: r.get(8)?, base: r.get(9)?, head: r.get(10)?, retests: r.get::<_, Option<u32>>(11)?.unwrap_or(0), first: r.get(12)?, approved: r.get(13)?, died: r.get::<_, Option<u32>>(14)?.unwrap_or(0) })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(in_stack_order(v))
}

/// The rebased entries in the order their candidates stack (each on the one below it), not the
/// order of `first_at` (mf-wsup, 2026-12-21: wicket's wk-8q46x.2 and .3, queued --first while a
/// batch ran, joined on top of it, then sorted ahead of it on the next step, and the queue
/// rebuilt all four candidates and dropped the running batch's run). --first ranks only queued
/// entries: a rebased one keeps its place in its stack. The entry below one is the rebased entry
/// whose candidate it is on, looked for through the candidates of entries dropped or archived
/// since (a search drops one from the middle of a stack; archiving one must keep the stack above
/// it in order too). One on no rebased entry starts a stack, in the query's
/// order; anything left (a cycle, two on one base) follows in that order too.
fn in_stack_order(v: Vec<Entry>) -> Vec<Entry> {
    let n = v.iter().take_while(|e| e.state == "rebased").count();
    let (rebased, rest) = v.split_at(n);
    let on = |o: &Entry, e: &Entry, base: &Option<String>| o.repo == e.repo && o.id != e.id && o.sha.is_some() && o.sha == *base;
    let below = |e: &Entry| {
        let mut base = e.base.clone();
        for _ in 0..v.len() {
            if let Some(k) = rebased.iter().position(|o| on(o, e, &base)) {
                return Some(k);
            }
            base = rest.iter().find(|o| matches!(o.state.as_str(), "dropped" | "archived" | "unqueued") && on(o, e, &base))?.base.clone();
        }
        None
    };
    let mut done = vec![false; n];
    let mut out: Vec<Entry> = Vec::with_capacity(v.len());
    for root in 0..n {
        if done[root] || below(&rebased[root]).is_some() {
            continue;
        }
        let mut at = root;
        loop {
            done[at] = true;
            out.push(rebased[at].clone());
            match (0..n).find(|&k| !done[k] && below(&rebased[k]) == Some(at)) {
                Some(next) => at = next,
                None => break,
            }
        }
    }
    out.extend((0..n).filter(|&k| !done[k]).map(|k| rebased[k].clone()));
    out.extend(rest.iter().cloned());
    out
}

/// The most finished entries (merged or dropped) kept, newest last.
const KEEP_DONE: i64 = 50;

/// Write back the entries `step` changed, each its own row; then forget all but the newest
/// KEEP_DONE finished ones.
fn save_changed(forge: &Forge, changed: &[&Entry]) -> Result<()> {
    let c = db(forge)?;
    let tx = c.unchecked_transaction()?;
    for e in changed {
        tx.execute("UPDATE merge_queue SET state = ?1, why = ?2, sha = ?3, base = ?4, head = ?5, retests = ?6, approved = ?7, died = ?9 WHERE id = ?8", rusqlite::params![e.state, e.why, e.sha, e.base, e.head, e.retests, e.approved, e.id, e.died])?;
    }
    tx.execute(
        "DELETE FROM merge_queue WHERE state NOT IN ('queued', 'rebased') AND id NOT IN
           (SELECT id FROM merge_queue WHERE state NOT IN ('queued', 'rebased') ORDER BY id DESC LIMIT ?1)",
        [KEEP_DONE],
    )?;
    tx.execute("DELETE FROM queue_review_seen WHERE entry NOT IN (SELECT id FROM merge_queue)", [])?;
    tx.commit()?;
    if !changed.is_empty() {
        for name in changed.iter().map(|e| e.repo.as_str()).collect::<std::collections::HashSet<_>>() {
            crate::base::mark_queue_dirty(&forge.root.dir, name);
        }
    }
    Ok(())
}

/// A branch's own CI, as the queue cares (Alex 2026-12-12): branches pass CI alone before a batch
/// tests them together, so a batch fails only on a clash.
enum OwnCi {
    Pass,
    /// No run yet, or one still going: a `--when-green` request waits for it.
    Pending(String),
    Failed(String),
}

fn own_ci(ci: &dyn CiResults, branch: &str, sha: &str) -> Result<OwnCi> {
    let short = &sha[..12.min(sha.len())];
    Ok(match ci.result(sha)? {
        None => OwnCi::Pending(format!("its own CI hasn't run on {short} yet")),
        Some(n) if n.status == "pass" && n.sha == sha => OwnCi::Pass,
        Some(n) if n.status == "fail" || n.status == "error" => {
            let failed: Vec<&str> = n.jobs.iter().filter(|j| j.status == "fail" || j.status == "error").map(|j| j.job.as_str()).collect();
            OwnCi::Failed(format!("its own CI failed on {short} (run {}{})", n.run, if failed.is_empty() { String::new() } else { format!(": {}", failed.join(", ")) }))
        }
        Some(n) => OwnCi::Pending(format!("its own CI is still {} on {short} (run {}): mf ci wait {branch}, then queue it", n.status, n.run)),
    })
}

/// Put branches in their repo's queue, in this order. One already queued keeps its place.
/// Each one's own CI must have passed on its head, unless `force` (mf merge --queue --force): a
/// batch then fails only when its branches clash.
pub fn add(forge: &Forge, p: &Principal, repo: &str, refs: &[String], force: bool) -> Result<Vec<Entry>> {
    let on_behalf = p.on_behalf_of();
    add_inner(forge, repo, refs, force, &p.actor(), on_behalf.as_deref(), false).map(|(e, _)| e)
}

/// `mf merge --queue --when-green` (mf-6ub): branches whose own CI already passed join the queue
/// now; one still running or never run is recorded, and mf queues it the moment that head passes.
pub fn add_when_green(forge: &Forge, p: &Principal, repo: &str, refs: &[String]) -> Result<(Vec<Entry>, Vec<WhenGreen>)> {
    let on_behalf = p.on_behalf_of();
    add_inner(forge, repo, refs, false, &p.actor(), on_behalf.as_deref(), true)
}

/// `add_when_green` for the request an approval records (mf-bi3l round 5): the branch's mark is
/// the approval's own place in the review list, not a fresh count after a later verdict. The
/// approval's commit is checked against the branch head the queue resolves under FILE (round 8):
/// if the branch moved, nothing is recorded or queued for the new head.
pub(crate) fn add_when_green_approved(forge: &Forge, p: &Principal, repo: &str, full: &str, sha: &str, mark: Option<ReviewMark>) -> Result<(Vec<Entry>, Vec<WhenGreen>)> {
    let on_behalf = p.on_behalf_of();
    let mut marks = std::collections::HashMap::new();
    marks.insert(full.to_string(), mark);
    let g = FILE.lock().unwrap();
    add_locked(&g, forge, repo, &[full.to_string()], false, &p.actor(), on_behalf.as_deref(), true, Some(&marks), Some((full, sha)), None)
}

/// The same approval queue path, with a durable attempt key recorded in the queue transaction.
/// Replay cannot requeue something a person has since removed.
#[allow(dead_code)] // The automatic-review runtime is not enabled yet.
pub(crate) fn add_when_green_auto(forge: &Forge, p: &Principal, repo: &str, full: &str, sha: &str, mark: Option<ReviewMark>, attempt: i64) -> Result<(Vec<Entry>, Vec<WhenGreen>)> {
    let on_behalf = p.on_behalf_of();
    let mut marks = std::collections::HashMap::new();
    marks.insert(full.to_string(), mark);
    let g = FILE.lock().unwrap();
    let c = db(forge)?;
    let refused: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM auto_review_queue_refusals WHERE attempt_id = ?1)", [attempt], |r| r.get(0))?;
    if refused { return Err(QueueRefusal("automatic queue request was already refused".into()).into()); }
    add_locked(&g, forge, repo, &[full.to_string()], false, &p.actor(), on_behalf.as_deref(), true, Some(&marks), Some((full, sha)), Some(attempt))
}

/// Drops a when-green request's unreadable-log rows with the request (mf-bi3l round 4).
fn clear_when_green_unreadable(c: &rusqlite::Connection, repo: &str, git_ref: &str) -> rusqlite::Result<()> {
    c.execute("DELETE FROM when_green_unreadable WHERE repo = ?1 AND git_ref = ?2", rusqlite::params![repo, git_ref])?;
    Ok(())
}

/// Drops unreadable-log rows that no longer match the request stored for the ref (a replaced or
/// re-headed request; mf-bi3l round 4).
fn prune_when_green_unreadable(c: &rusqlite::Connection, repo: &str, git_ref: &str) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM when_green_unreadable
         WHERE repo = ?1 AND git_ref = ?2
           AND NOT EXISTS (
               SELECT 1 FROM when_green
               WHERE when_green.repo = when_green_unreadable.repo
                 AND when_green.git_ref = when_green_unreadable.git_ref
                 AND when_green.sha = when_green_unreadable.sha
                 AND when_green.at = when_green_unreadable.at
           )",
        rusqlite::params![repo, git_ref],
    )?;
    Ok(())
}

fn add_inner(forge: &Forge, repo: &str, branches: &[String], force: bool, by: &str, on_behalf_of: Option<&str>, when_green: bool) -> Result<(Vec<Entry>, Vec<WhenGreen>)> {
    let g = FILE.lock().unwrap();
    add_locked(&g, forge, repo, branches, force, by, on_behalf_of, when_green, None, None, None)
}

/// `add_inner` for a caller that already holds FILE (`_held`): the queue read's sweep, which only
/// takes it when it is free (mf-6mp0).
#[allow(clippy::too_many_arguments)]
fn add_locked(_held: &std::sync::MutexGuard<'_, ()>, forge: &Forge, repo: &str, branches: &[String], force: bool, by: &str, on_behalf_of: Option<&str>, when_green: bool, marks_override: Option<&std::collections::HashMap<String, Option<ReviewMark>>>, expected: Option<(&str, &str)>, auto_attempt: Option<i64>) -> Result<(Vec<Entry>, Vec<WhenGreen>)> {
    let r = forge.repo(repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let refs = crate::refs::BareRefs::new(&r);
    // A branch whose merge changes human-only paths enters the queue only with its passkey
    // approval (mf-sxdi.1). Asked before the transaction opens: the approval lives in mf.db too.
    // Each branch's head is read once, here: the hold is decided on it and the entry is made of
    // it, so a push in between can't queue a head the passkey check never saw.
    let mut shas: std::collections::HashMap<String, String> = Default::default();
    for b in branches {
        let full = if b.starts_with("refs/") { b.clone() } else { format!("refs/heads/{b}") };
        if full == MAIN {
            bail!("main can't be queued");
        }
        // A new branch of a name with an interrupted archive cleanup finishes that cleanup
        // first, so only what belonged to the archived commit is removed, before the queue is read.
        crate::archive::finish_pending_cleanup_for_locked(forge, repo, &full)?;
        let sha = refs.resolve(&full)?.with_context(|| format!("no branch {b}"))?;
        shas.entry(full).or_insert(sha);
    }
    // An approval or a green-head check named one commit: a mark or request for another commit
    // has no meaning left (mf-bi3l round 8). Check the head read above, before recording or
    // queueing anything, and say plainly that the branch moved and needs its own review.
    if let Some((b, expected)) = expected {
        let full = if b.starts_with("refs/") { b.to_string() } else { format!("refs/heads/{b}") };
        let sha = &shas[&full];
        if sha != expected {
            return Err(BranchMoved { branch: full.trim_start_matches("refs/heads/").to_string(), head: sha[..12.min(sha.len())].to_string() }.into());
        }
    }
    let main = refs.resolve(MAIN)?;
    let ci = crate::ci_results::CiNotes::new(forge, &r);
    let q = load(forge)?;
    let holds = passkey_holds(forge, &r, &ci, &q, repo, branches, &shas, force, by, on_behalf_of)?;
    // A when-green request passes the review count from the same read that let it through
    // (mf-bi3l): a verdict landing after that read lies above the mark and stops the entry.
    let review_marks: std::collections::HashMap<String, Option<ReviewMark>> = match marks_override {
        Some(m) => m.clone(),
        None => shas.iter().map(|(full, sha)| (full.clone(), review_mark(forge, &r, sha))).collect(),
    };
    let mark_for = |full: &str, sha: &str| -> Option<ReviewMark> {
        review_marks.get(full).and_then(|m| m.as_ref()).filter(|m| m.sha == sha).cloned()
    };
    // Nobody can sign for one that can't be shown whole: nothing to wait for, so no request is
    // kept and nobody is asked.
    if !holds.is_empty() && (!when_green || holds.values().any(|h| h.cant.is_some())) {
        // Plain add is all or nothing, as for a branch whose CI hasn't passed: the request is
        // kept, so the branch queues by itself once approved, and the call says why it didn't.
        let mut why = vec![];
        for (full, hold) in &holds {
            if let Some(cant) = &hold.cant {
                why.push(format!("{} isn't queued: it changes human-only paths ({}) and can't be signed: {cant}", full.trim_start_matches("refs/heads/"), hold.paths.join(", ")));
                continue;
            }
            record_when_green(forge, &WhenGreen { repo: repo.into(), git_ref: full.clone(), sha: shas[full].clone(), by: by.into(), on_behalf_of: on_behalf_of.map(str::to_string), at: crate::base::now(), seen: mark_for(full, &shas[full]) })?;
            let url = ask_passkey(forge, &r, repo, full, &shas[full], &hold.paths, &hold.user, by);
            why.push(format!("{} isn't queued: it changes human-only paths ({}) and waits for {}'s passkey approval{}; once given, it queues by itself", full.trim_start_matches("refs/heads/"), hold.paths.join(", "), hold.user, if url.is_empty() { String::new() } else { format!(" at {url}") }));
        }
        why.sort();
        // The page says what each of these waits for now: built again at once (mf-pg06.8).
        crate::base::mark_queue_dirty(&forge.root.dir, repo);
        return refuse_held_queue(forge, auto_attempt, expected, repo, why.join("; "));
    }
    // Cleanup above must precede this guard: archive cleanup can itself take Forge.write.
    let auto_guard = automatic_queue_guard(forge, auto_attempt, expected, repo)?;
    let c = db(forge)?;
    let tx = queue_transaction(&c, auto_attempt)?;
    if let Some(replay) = automatic_effect_replay(&tx, auto_attempt, expected, repo, by)? {
        tx.commit()?;
        drop(auto_guard);
        return Ok(replay.answer(forge, &r, repo, by, &holds));
    }
    let mut added = vec![];
    let mut pending = vec![];
    let mut renewed = false;
    for b in branches {
        let full = if b.starts_with("refs/") { b.clone() } else { format!("refs/heads/{b}") };
        let sha = shas[&full].clone();
        if let Some(e) = q.iter().find(|e| e.open() && e.repo == repo && e.git_ref == full) {
            // Queued again on a head it moved to (mf-4ep3): the entry takes it when it is approved
            // and green, or the call fails saying why, so a head its record doesn't hold isn't
            // left to drop at its turn while the command said it was queued.
            let renewal = match renew_head(forge, &r, &ci, e, &sha, on_behalf_of.unwrap_or(by))? {
                Ok(r) => r,
                Err(refusal) => {
                    let message = format!("{b} is queued on {}, not its head {}: {}", e.approved.as_deref().or(e.head.as_deref()).or(e.sha.as_deref()).map(|s| &s[..12.min(s.len())]).unwrap_or("?"), &sha[..12.min(sha.len())], refusal.why);
                    return refuse_renewal(tx, auto_attempt, refusal.permanent, message);
                }
            };
            if e.approved.as_deref() != Some(sha.as_str()) {
                let old = e.approved.clone().or_else(|| e.head.clone()).or_else(|| e.sha.clone().filter(|_| e.state == "queued"));
                let same_patch = old.as_deref().is_some_and(|o| o != sha && same_patch_heads(&r, main.as_deref(), o, &sha));
                let mark_seen = match &renewal {
                    Renewal::Approved(app) => app.mark.for_head(&sha),
                    Renewal::Accepted => mark_for(&full, &sha).map(|m| m.seen),
                };
                tx.execute("UPDATE merge_queue SET approved = ?1 WHERE id = ?2", rusqlite::params![sha, e.id])?;
                if e.state == "queued" {
                    tx.execute("UPDATE merge_queue SET sha = ?1 WHERE id = ?2", rusqlite::params![sha, e.id])?;
                }
                // A same-patch rebase appends the new head to the review baselines (mf-bi3l);
                // its own verdicts come after queueing. A new patch is a new review state.
                if same_patch {
                    let had: i64 = tx.query_row("SELECT COUNT(*) FROM queue_review_seen WHERE entry = ?1", [e.id], |r| r.get(0))?;
                    if had == 0 && let Some(o) = old.as_deref() && o != sha {
                        // A pre-mark entry keeps its old head by timestamp fallback (mf-bi3l).
                        tx.execute("INSERT INTO queue_review_seen (entry, head, seen, ord) VALUES (?1, ?2, -1, 0)", rusqlite::params![e.id, o])?;
                    }
                    tx.execute(
                        "INSERT OR IGNORE INTO queue_review_seen (entry, head, seen, ord)
                         SELECT ?1, ?2, 0, COALESCE(MAX(ord) + 1, 0) FROM queue_review_seen WHERE entry = ?1",
                        rusqlite::params![e.id, sha],
                    )?;
                } else {
                    tx.execute("DELETE FROM queue_review_seen WHERE entry = ?1", [e.id])?;
                    if let Some(n) = mark_seen {
                        tx.execute("INSERT INTO queue_review_seen (entry, head, seen, ord) VALUES (?1, ?2, ?3, 0)", rusqlite::params![e.id, sha, n])?;
                    }
                }
                renewed = true;
            }
            // It is in the queue: a request to queue it when green has nothing left to do.
            tx.execute("DELETE FROM when_green WHERE repo = ?1 AND git_ref = ?2", rusqlite::params![repo, full])?;
            clear_when_green_unreadable(&tx, repo, &full)?;
            continue;
        }
        if added.iter().any(|e: &Entry| e.git_ref == full) {
            continue;
        }
        let request = || WhenGreen {
            repo: repo.into(),
            git_ref: full.clone(),
            sha: sha.clone(),
            by: by.into(),
            on_behalf_of: on_behalf_of.map(str::to_string),
            at: crate::base::now(),
            seen: mark_for(&full, &sha),
        };
        let record = |w: &WhenGreen| put_when_green(&tx, w);
        if holds.contains_key(&full) {
            // Held for the passkey: a request, so the queue sweep queues it when approval comes.
            let w = request();
            record(&w)?;
            pending.push(w);
            continue;
        }
        if !force {
            match own_ci(&ci, b, &sha)? {
                OwnCi::Pass => {}
                OwnCi::Pending(_why) if when_green => {
                    let w = request();
                    record(&w)?;
                    pending.push(w);
                    continue;
                }
                OwnCi::Pending(why) | OwnCi::Failed(why) => {
                    bail!("{b} isn't queued: {why}. A branch joins the queue once its own CI passes (--force queues it anyway; --when-green waits for it)");
                }
            }
        }
        let mut e = Entry {
            repo: repo.into(),
            git_ref: full.clone(),
            by: by.into(),
            on_behalf_of: on_behalf_of.map(str::to_string),
            added: crate::base::now(),
            state: "queued".into(),
            why: "waiting its turn".into(),
            approved: Some(sha.clone()),
            sha: Some(sha.clone()),
            base: None,
            head: None,
            retests: 0,
            died: 0,
            id: 0,
            first: false,
        };
        e.id = insert(&tx, &e)?;
        crate::merge_asks::mark_held(&tx, repo, &full, &sha)?;
        if let Some(mark) = mark_for(&full, &sha) {
            tx.execute("INSERT INTO queue_review_seen (entry, head, seen, ord) VALUES (?1, ?2, ?3, 0)", rusqlite::params![e.id, sha, mark.seen])?;
        }
        // Queued now, it needs no request when its CI passes later.
        tx.execute("DELETE FROM when_green WHERE repo = ?1 AND git_ref = ?2", rusqlite::params![repo, full])?;
        clear_when_green_unreadable(&tx, repo, &full)?;
        added.push(e);
    }
    record_automatic_effect(&tx, auto_attempt)?;
    tx.commit()?;
    drop(auto_guard);
    // Asked only now that nothing can refuse the call: an ask whose request was rolled back
    // would wait for ever with nothing waiting for it (mf-elq1).
    for w in &pending {
        if let Some(hold) = holds.get(&w.git_ref) {
            ask_passkey(forge, &r, repo, &w.git_ref, &w.sha, &hold.paths, &hold.user, by);
        }
    }
    if !added.is_empty() || !pending.is_empty() || renewed {
        crate::base::mark_queue_dirty(&forge.root.dir, repo);
    }
    Ok((added, pending))
}

/// Return a prior automatic effect's still-pending passkey request, if any. None means this is
/// the first call. The publication check and marker lookup run in the queue's write transaction.
fn automatic_queue_guard<'a>(forge: &'a Forge, attempt: Option<i64>, expected: Option<(&str, &str)>, repo: &str) -> Result<Option<std::sync::MutexGuard<'a, ()>>> {
    let Some(attempt) = attempt else { return Ok(None) };
    let Some((full, sha)) = expected else { bail!("automatic queue request has no pinned head") };
    // FILE is held first, matching archive's lock order; keep Forge.write until queue commit.
    let guard = forge.write.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::auto_review::reviewer_queue_ready(forge, attempt, repo, full, sha)?;
    Ok(Some(guard))
}

fn queue_transaction(c: &rusqlite::Connection, attempt: Option<i64>) -> rusqlite::Result<rusqlite::Transaction<'_>> {
    if attempt.is_some() { rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate) }
    else { c.unchecked_transaction() }
}

struct AutoReplay<'a> { full: &'a str, sha: &'a str, pending: Option<WhenGreen> }

impl AutoReplay<'_> {
    fn answer(self, forge: &Forge, repo_dir: &Path, repo: &str, by: &str, holds: &std::collections::HashMap<String, PasskeyHold>) -> (Vec<Entry>, Vec<WhenGreen>) {
        // A crash may follow commit but precede its ask. Only ask while its pending row remains.
        if let (Some(w), Some(hold)) = (self.pending, holds.get(self.full)) {
            ask_passkey(forge, repo_dir, repo, self.full, self.sha, &hold.paths, &hold.user, by);
            return (vec![], vec![w]);
        }
        (vec![], vec![])
    }
}

fn record_automatic_effect(c: &rusqlite::Connection, attempt: Option<i64>) -> Result<()> {
    if let Some(attempt) = attempt { c.execute("INSERT INTO auto_review_queue_effects (attempt_id) VALUES (?1)", [attempt])?; }
    Ok(())
}

fn automatic_effect_replay<'a>(c: &rusqlite::Connection, attempt: Option<i64>, expected: Option<(&'a str, &'a str)>, repo: &str, by: &str) -> Result<Option<AutoReplay<'a>>> {
    let Some(attempt) = attempt else { return Ok(None) };
    let Some((full, sha)) = expected else { bail!("automatic queue request has no pinned head") };
    let current: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM auto_review_publications p
        JOIN auto_review_heads h ON h.repo = p.repo AND h.git_ref = p.git_ref AND h.head = p.head
        WHERE p.attempt_id = ?1 AND p.repo = ?2 AND p.git_ref = ?3 AND p.head = ?4
          AND p.state = 'effects_pending' AND h.state = 'effects_pending')",
        rusqlite::params![attempt, repo, full, sha], |r| r.get(0))?;
    if !current { bail!("automatic review queue effect is no longer current"); }
    let done: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM auto_review_queue_effects WHERE attempt_id = ?1)", [attempt], |r| r.get(0))?;
    if !done { return Ok(None); }
    let pending = c.query_row("SELECT repo, git_ref, sha, by, on_behalf_of, at, seen, seen_sha FROM when_green
        WHERE repo = ?1 AND git_ref = ?2 AND sha = ?3 AND by = ?4", rusqlite::params![repo, full, sha, by], when_green_row).optional()?;
    Ok(Some(AutoReplay { full, sha, pending }))
}

/// Persist a policy refusal before returning it: after a crash replay must not queue later.
fn refuse_held_queue<T>(forge: &Forge, attempt: Option<i64>, expected: Option<(&str, &str)>, repo: &str, why: String) -> Result<T> {
    if let Some(id) = attempt {
        let _guard = automatic_queue_guard(forge, attempt, expected, repo)?;
        db(forge)?.execute("INSERT OR IGNORE INTO auto_review_queue_refusals (attempt_id) VALUES (?1)", [id])?;
    }
    Err(QueueRefusal(why).into())
}

fn refuse_renewal<T>(tx: rusqlite::Transaction<'_>, attempt: Option<i64>, permanent: bool, why: String) -> Result<T> {
    if let Some(id) = attempt {
        if !permanent { bail!("{why}"); }
        tx.execute("INSERT OR IGNORE INTO auto_review_queue_refusals (attempt_id) VALUES (?1)", [id])?;
        tx.commit()?;
    }
    Err(QueueRefusal(why).into())
}

/// Why a queued entry can't take `sha`, its branch's head, when it is queued again (mf-4ep3);
/// None when it already holds it or may take it: approved by one of the repo's reviewers or an
/// owner (in a repo with `reviewers`), its own CI green on it, and no human-only path waiting for
/// a passkey. In a repo without `reviewers`, queueing it is the acceptance, and no weaker than a
/// fresh `mf merge --queue` there: the queue's add is refused to a developer's (--no-merge)
/// token by the server, so only a token that may merge renews, and the head needs its own CI
/// green and its passkey as a new entry does (stricter: --force doesn't skip CI here).
fn renew_head(forge: &Forge, repo_dir: &Path, ci: &dyn CiResults, e: &Entry, sha: &str, user: &str) -> Result<std::result::Result<Renewal, RenewalRefusal>> {
    let held = e.approved.as_deref().or(e.head.as_deref()).or(e.sha.as_deref().filter(|_| e.state == "queued"));
    if held.is_none_or(|h| h == sha) {
        return Ok(Ok(Renewal::Accepted));
    }
    // An unreadable config is not "no reviewers": the renewal is refused, saying why.
    let conf = match crate::repoconf::RepoConfig::load(repo_dir) {
        Ok(c) => c,
        Err(x) => return Ok(Err(RenewalRefusal { why: format!("main's {} can't be read ({x:#}), so who may approve it is unknown", crate::repoconf::PATH), permanent: false })),
    };
    let needs_review = !conf.reviewers.is_empty();
    let approval = if needs_review {
        match approval_of(forge, repo_dir, sha) {
            Some(a) => Some(a),
            None => return Ok(Err(RenewalRefusal { why: "the new head has no approval from one of the repo's reviewers: ask for a review of it, then queue it again".into(), permanent: true })),
        }
    } else {
        None
    };
    match own_ci(ci, e.git_ref.trim_start_matches("refs/heads/"), sha)? {
        OwnCi::Pass => {}
        OwnCi::Pending(why) | OwnCi::Failed(why) => return Ok(Err(RenewalRefusal { why: format!("{why}; queue it again once it passes"), permanent: false })),
    }
    if let Some(n) = passkey_needed(forge, repo_dir, &e.repo, &e.git_ref, sha, user)? {
        let paths = n.paths.join(", ");
        return Ok(Err(RenewalRefusal { why: match n.cant {
            Some(why) => format!("the new head changes human-only paths ({paths}) and can't be signed: {why}"),
            None => format!("the new head changes human-only paths ({paths}) and needs {user}'s passkey approval of it first"),
        }, permanent: true }));
    }
    Ok(Ok(match approval {
        Some(a) => Renewal::Approved(a),
        None => Renewal::Accepted,
    }))
}

/// Distinguish durable policy refusals from unreadable configuration or CI that can retry.
struct RenewalRefusal { why: String, permanent: bool }

/// How a renewal passed: on CI alone, or through an approval with its review count.
enum Renewal {
    Accepted,
    Approved(Approval),
}

/// A when-green row's mark: its count only when stored beside the same commit (`seen_sha ==
/// sha`). Older rows or a row moved to another head without its mark read as without a mark.
fn row_mark(sha: &str, seen: Option<i64>, seen_sha: Option<String>) -> Option<ReviewMark> {
    match (seen, seen_sha) {
        (Some(seen), Some(seen_sha)) if seen_sha == sha => Some(ReviewMark { sha: seen_sha, seen }),
        _ => None,
    }
}

/// Reads a `when_green` row's columns in the order every SELECT below uses.
fn when_green_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<WhenGreen> {
    let sha: String = r.get(2)?;
    let seen: Option<i64> = r.get(6)?;
    let seen_sha: Option<String> = r.get(7)?;
    Ok(WhenGreen {
        repo: r.get(0)?,
        git_ref: r.get(1)?,
        sha: sha.clone(),
        by: r.get(3)?,
        on_behalf_of: r.get(4)?,
        at: r.get(5)?,
        seen: row_mark(&sha, seen, seen_sha),
    })
}

/// Writes a when-green request's row, keeping the mark only beside its own commit; a same-sha
/// upsert keeps an earlier mark, a new head replaces it (with its own commit).
fn put_when_green(c: &rusqlite::Connection, w: &WhenGreen) -> rusqlite::Result<()> {
    let (seen, seen_sha) = match &w.seen {
        Some(m) if m.sha == w.sha => (Some(m.seen), Some(m.sha.as_str())),
        _ => (None, None),
    };
    c.execute(
        "INSERT INTO when_green (repo, git_ref, sha, by, on_behalf_of, at, seen, seen_sha) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(repo, git_ref) DO UPDATE SET
            sha = excluded.sha,
            by = CASE WHEN when_green.sha = excluded.sha THEN when_green.by ELSE excluded.by END,
            on_behalf_of = CASE WHEN when_green.sha = excluded.sha THEN when_green.on_behalf_of ELSE excluded.on_behalf_of END,
            at = CASE WHEN when_green.sha = excluded.sha THEN when_green.at ELSE excluded.at END,
            seen = CASE WHEN when_green.sha = excluded.sha THEN when_green.seen ELSE excluded.seen END,
            seen_sha = CASE WHEN when_green.sha = excluded.sha THEN when_green.seen_sha ELSE excluded.seen_sha END",
        rusqlite::params![w.repo, w.git_ref, w.sha, w.by, w.on_behalf_of, w.at, seen, seen_sha],
    )?;
    prune_when_green_unreadable(c, &w.repo, &w.git_ref)?;
    crate::merge_asks::mark_held(c, &w.repo, &w.git_ref, &w.sha)?;
    Ok(())
}

/// Records a `--when-green` request on its own (its own short transaction).
fn record_when_green(forge: &Forge, w: &WhenGreen) -> Result<()> {
    let c = db(forge)?;
    let tx = c.unchecked_transaction()?;
    put_when_green(&tx, w)?;
    tx.commit()?;
    Ok(())
}

/// A branch held for a person's passkey approval before it may join the queue (mf-sxdi.1).
pub(crate) struct PasskeyHold {
    pub paths: Vec<String>,
    pub user: String,
    pub cant: Option<String>,
}

/// Whether `sha`'s merge changes human-only paths without an approval of `user`'s that covers
/// it: an approval of exactly this head, or of an earlier head of the branch with the same patch
/// and the same protected files (mf-wbi.6's carry-over, so a queue rebase keeps it). The human-only
/// paths it changes when it is held.
pub(crate) fn passkey_needed(forge: &Forge, repo_dir: &Path, repo: &str, full: &str, sha: &str, user: &str) -> Result<Option<Needed>> {
    let main = crate::refs::BareRefs::new(repo_dir).resolve(MAIN)?;
    // A refusal is said as it is (mf-o17n review: the caller of `mf merge --queue` sees why).
    let said = |e: crate::base::Error| match e {
        crate::base::Error::Refused(v) => anyhow::anyhow!("{} isn't queued: {}", full.trim_start_matches("refs/heads/"), v["error"].as_str().unwrap_or("merge refused")),
        e => anyhow::anyhow!("{e:?}"),
    };
    let paths = crate::policy::human_only_changes(repo_dir, main.as_deref(), sha).map_err(said)?;
    if paths.is_empty() {
        return Ok(None);
    }
    let digest = crate::policy::protected_digest(repo_dir, main.as_deref(), sha, &paths).map_err(said)?;
    let action = crate::policy::merge_action(repo, full, sha, &paths, &digest);
    use crate::approvals::{Approvals, Signable};
    let approvals = crate::approvals::MfApprovals::new(&forge.root);
    match approvals.signable(&action) {
        Signable::Yes => {}
        Signable::No(why) => {
            crate::merge_asks::say_once(format!("mf queue: {repo}: {} at {}: {why}", full.trim_start_matches("refs/heads/"), &sha[..12.min(sha.len())]));
            return Ok(Some(Needed { paths, cant: Some(why) }));
        }
        // Not an answer about the change: the caller keeps what it has and tries again.
        Signable::Unread(why) => anyhow::bail!("{why}"),
    }
    if approvals.approved_starting(user, &format!("merge {full} at {sha} ")).map_err(|e| anyhow::anyhow!("{e:?}"))?.iter().any(|(_, a)| *a == action) {
        return Ok(None);
    }
    let p = Principal { user: user.to_string(), role: Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
    let carried = forge.approval_carried_over(repo_dir, &p, full, sha, main.as_deref(), &paths, &action, &approvals).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    Ok(carried.is_none().then_some(Needed { paths, cant: None }))
}

/// A head that waits for a passkey: the protected paths it changes, and why nobody can sign for
/// them, if nobody can. Then nobody is asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Needed {
    pub paths: Vec<String>,
    pub cant: Option<String>,
}

/// Why `sha`'s merge can't be signed for, whoever is asked, when it changes protected files. None
/// when it can, changes none, or that can't be told now.
pub(crate) fn unsignable(forge: &Forge, repo_dir: &Path, repo: &str, full: &str, sha: &str) -> Option<String> {
    use crate::approvals::{Approvals, Signable};
    let main = crate::refs::BareRefs::new(repo_dir).resolve(MAIN).ok()?;
    let paths = crate::policy::human_only_changes(repo_dir, main.as_deref(), sha).ok().filter(|p| !p.is_empty())?;
    let digest = protected_digest(repo_dir, main.as_deref(), sha, &paths)?;
    match crate::approvals::MfApprovals::new(&forge.root).signable(&crate::policy::merge_action(repo, full, sha, &paths, &digest)) {
        Signable::No(why) => Some(why),
        Signable::Yes | Signable::Unread(_) => None,
    }
}

/// A digest of the protected files a merge of `sha` changes: their paths and tree entries, at
/// `policy::protected_base` and in `sha` (mf-o17n: the same pair as the change found and signed).
/// The same digest is the same version of what the person is asked to approve. None when git
/// can't say what the base is: then no earlier ask is this one.
pub(crate) fn protected_digest(repo_dir: &Path, main: Option<&str>, sha: &str, paths: &[String]) -> Option<String> {
    // The very digest the signed action carries (mf-o17n), so the two can't drift apart.
    crate::policy::protected_digest(repo_dir, main, sha, paths).ok()
}

/// What became of the passkey ask for this version of the branch's protected files, if one was
/// made: waiting, refused, expired or approved.
pub(crate) fn passkey_ask_state(forge: &Forge, repo_dir: &Path, repo: &str, full: &str, sha: &str, paths: &[String], user: &str) -> Option<crate::approvals::Approval> {
    use crate::approvals::Approvals;
    let c = crate::store::open(&forge.root.dir).ok()?;
    let main = crate::refs::BareRefs::new(repo_dir).resolve(MAIN).ok()?;
    let (id, action) = crate::store::passkey_asked(&c, repo, full, user, &protected_digest(repo_dir, main.as_deref(), sha, paths)?).ok().flatten()?;
    let other_head = crate::policy::parse_merge_action(&action).is_some_and(|(_, asked, ..)| asked != sha);
    match crate::approvals::MfApprovals::new(&forge.root).state(&crate::approvals::Ask { id, url: String::new(), user: user.to_string(), action }).ok()? {
        // A waiting ask of an earlier head isn't this head's: it is asked, which moves it here
        // (mf-elq1: until then it can't be signed).
        crate::approvals::Approval::Pending { .. } if other_head => None,
        state => Some(state),
    }
}

/// Asks `user` for the passkey approval of `sha`'s merge and tells the repo's watchers. Once per
/// version of the protected files: a new head with the same protected blobs moves the waiting ask
/// to itself and tells no one again (an ask already waiting for the same text is the same one).
/// Returns the approval's url ("" if mf couldn't ask).
#[allow(clippy::too_many_arguments)]
pub(crate) fn ask_passkey(forge: &Forge, repo_dir: &Path, repo: &str, full: &str, sha: &str, paths: &[String], user: &str, by: &str) -> String {
    use crate::approvals::Approvals;
    let approvals = crate::approvals::MfApprovals::new(&forge.root);
    // A main or a base git can't read asks nothing: the merge stays held, and is tried again.
    let main = match crate::refs::BareRefs::new(repo_dir).resolve(MAIN) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("mf queue: {repo}: asking {user} for a passkey approval of {full}: reading main: {e:#}");
            return String::new();
        }
    };
    let (signed, digest) = match (crate::policy::protected_digest(repo_dir, main.as_deref(), sha, paths), protected_digest(repo_dir, main.as_deref(), sha, paths)) {
        (Ok(s), Some(d)) => (s, d),
        (signed, _) => {
            eprintln!("mf queue: {repo}: asking {user} for a passkey approval of {full}: its protected change can't be read: {}", signed.err().map(|e| format!("{e:#}")).unwrap_or_default());
            return String::new();
        }
    };
    let text = crate::policy::merge_action(repo, full, sha, paths, &signed);
    let c = crate::store::open(&forge.root.dir).ok();
    let mut superseded = false;
    // An ask for a version of the protected files other than the one asked about before (main
    // changed a signed file under the branch, or the digest's form changed with a deploy) is news,
    // told once though this head was told of already (mf-o17n review). Once asked, it is the
    // recorded version, and asking again tells nothing more.
    let replaces = c.as_ref().is_some_and(|c| {
        crate::store::passkey_asked(c, repo, full, user, &digest).is_ok_and(|v| v.is_none()) && crate::store::passkey_asked_other(c, repo, full, user, &digest).unwrap_or(false)
    });
    if let Some(c) = &c
        && let Ok(Some((_, old))) = crate::store::passkey_asked(c, repo, full, user, &digest)
        && old != text
    {
        superseded = approvals.retarget(user, &old, &text).unwrap_or(false);
    }
    let action = crate::approvals::Action { user: user.to_string(), asked_by: by.to_string(), text: text.clone() };
    // Whether this version's ask is recorded: until it is, asking again is still "another
    // version", so nobody is told of it before it is (mf-o17n review).
    let mut recorded = false;
    let url = match approvals.ask(&action) {
        Ok(ask) => {
            if let Some(c) = &c {
                match crate::store::set_passkey_asked(c, repo, full, user, &digest, &ask.id, &text) {
                    Ok(()) => recorded = true,
                    Err(e) => eprintln!("mf queue: {repo}: recording the passkey ask for {full}: {e:#}"),
                }
            }
            ask.url
        }
        Err(e) => {
            crate::merge_asks::say_once(format!("mf queue: {repo}: can't ask {user} for a passkey approval of {full}: {e}"));
            String::new()
        }
    };
    if let Some(c) = &c {
        let now = chrono::Utc::now().timestamp();
        if superseded {
            // Told already for this version of the protected files.
            let _ = crate::store::mark_merge_ready_seen(c, repo, full, sha, now);
        } else if recorded && !url.is_empty() {
            // An ask made and recorded, with its link: told once per head, and once more for a
            // version of the protected files other than the one asked about before (mf-o17n review).
            if (replaces || !crate::store::merge_ready_told(c, repo, full, sha).unwrap_or(true)) && crate::wake::needs_passkey(&forge.root, repo, full, sha, paths, &url) {
                let _ = crate::store::mark_merge_ready_seen(c, repo, full, sha, now);
            }
        } else if !crate::store::merge_ready_told(c, repo, full, sha).unwrap_or(true)
            && !crate::store::passkey_wait_told(c, repo, full, sha).unwrap_or(true)
            && crate::wake::needs_passkey(&forge.root, repo, full, sha, paths, &url)
        {
            // No ask to link to (or none recorded): the person still learns, once per head, that
            // the branch waits for a passkey. Marked apart from the told head, so the first ask
            // that works still tells, with its link (mf-o17n review).
            let _ = crate::store::mark_passkey_wait_told(c, repo, full, sha, now);
        }
    }
    url
}

/// The branches `add_locked` must hold for a passkey: those not already queued whose own CI
/// passed (or that are forced) and whose merge changes human-only paths without an approval.
#[allow(clippy::too_many_arguments)]
fn passkey_holds(forge: &Forge, repo_dir: &Path, ci: &dyn CiResults, q: &[Entry], repo: &str, branches: &[String], shas: &std::collections::HashMap<String, String>, force: bool, by: &str, on_behalf_of: Option<&str>) -> Result<std::collections::HashMap<String, PasskeyHold>> {
    let user = on_behalf_of.unwrap_or(by);
    let mut out = std::collections::HashMap::new();
    for b in branches {
        let full = if b.starts_with("refs/") { b.clone() } else { format!("refs/heads/{b}") };
        if full == MAIN || q.iter().any(|e| e.open() && e.repo == repo && e.git_ref == full) {
            continue;
        }
        let Some(sha) = shas.get(&full) else { continue };
        if !force && !matches!(own_ci(ci, b, sha)?, OwnCi::Pass) {
            continue;
        }
        if let Some(n) = passkey_needed(forge, repo_dir, repo, &full, sha, user)? {
            out.insert(full, PasskeyHold { paths: n.paths, cant: n.cant, user: user.to_string() });
        }
    }
    Ok(out)
}

/// Every branch's pending `--when-green` request.
pub fn when_green_requests(forge: &Forge) -> Result<Vec<WhenGreen>> {
    let c = db(forge)?;
    let mut st = c.prepare("SELECT repo, git_ref, sha, by, on_behalf_of, at, seen, seen_sha FROM when_green ORDER BY repo, git_ref")?;
    let v = st.query_map([], when_green_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

/// The request for one branch, if it is still waiting.
pub fn when_green_for(forge: &Forge, repo: &str, git_ref: &str) -> Result<Option<WhenGreen>> {
    when_green_for_root(&forge.root, repo, git_ref)
}

/// The pending `--when-green` request for one branch, from a root (for callers with no Forge).
pub fn when_green_for_root(root: &Root, repo: &str, git_ref: &str) -> Result<Option<WhenGreen>> {
    let c = db_root(root)?;
    Ok(pending_for(&c, repo, git_ref)?)
}

fn pending_for(c: &rusqlite::Connection, repo: &str, git_ref: &str) -> rusqlite::Result<Option<WhenGreen>> {
    c.query_row(
        "SELECT repo, git_ref, sha, by, on_behalf_of, at, seen, seen_sha FROM when_green WHERE repo = ?1 AND git_ref = ?2",
        rusqlite::params![repo, git_ref],
        when_green_row,
    )
    .optional()
}

/// What an approval that doesn't queue leaves standing (mf-bpnl): the branch already in the
/// queue, or a `--when-green` request for `sha`, with who asked and when. Neither waits for an
/// approval: a request queues its head when that head's CI passes.
pub(crate) fn still_asked(forge: &Forge, repo: &str, full: &str, sha: &str) -> Result<Option<String>> {
    let branch = full.trim_start_matches("refs/heads/");
    let held = if let Some(e) = load(forge)?.into_iter().find(|e| e.open() && e.repo == repo && e.git_ref == full) {
        format!("it is already in the merge queue (queued by {} at {})", e.by, e.added)
    } else if let Some(w) = when_green_for(forge, repo, full)?.filter(|w| w.sha == sha) {
        format!("an earlier --when-green request by {} ({}) still stands: it queues once its CI passes and nothing else holds it", w.by, w.at)
    } else {
        return Ok(None);
    };
    Ok(Some(format!("{held}; mf unqueue {branch} -m \"<why>\" withdraws it")))
}

/// Whether the queue's latest entry for `git_ref` was dropped on exactly `sha`, the head it had
/// accepted (mf-hqyz): its owner and queuer already heard `queue_dropped`, so a merge-ready notice
/// for the same head is skipped. A head it never accepted (moved to after queueing) is not this,
/// and the row's `head` stays the build head it always was. A missing row or an unreadable queue
/// is false, so the caller sends as before.
pub fn latest_entry_dropped_on_head(root: &Root, repo: &str, git_ref: &str, sha: &str) -> bool {
    let Ok(c) = db_root(root) else { return false };
    let row = c
        .query_row(
            "SELECT state, approved FROM merge_queue WHERE repo = ?1 AND git_ref = ?2 ORDER BY id DESC LIMIT 1",
            rusqlite::params![repo, git_ref],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .optional();
    match row {
        Ok(Some((state, approved))) => state == "dropped" && approved.as_deref() == Some(sha),
        _ => false,
    }
}

/// Whether `git_ref`'s head `sha` is already queued or merged by the queue: an open entry on that
/// head, or a merged entry whose head was it. `when_green_ci` takes a passed branch's WhenGreen
/// record away as it queues it, so a green notice racing it finds no record left; this entry is
/// then the branch's record for the same head.
pub fn queued_or_merged_on_head(root: &Root, repo: &str, git_ref: &str, sha: &str) -> bool {
    let Ok(c) = db_root(root) else { return false };
    let Ok(mut st) = c.prepare("SELECT state, sha, head, approved FROM merge_queue WHERE repo = ?1 AND git_ref = ?2 ORDER BY id DESC") else { return false };
    let Ok(rows) = st.query_map(rusqlite::params![repo, git_ref], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?))) else { return false };
    for (state, cand, head, approved) in rows.flatten() {
        let on_head = approved.as_deref() == Some(sha) || head.as_deref() == Some(sha) || (state == "queued" && cand.as_deref() == Some(sha));
        if on_head && matches!(state.as_str(), "queued" | "rebased" | "merged") {
            return true;
        }
    }
    false
}

/// Take a request back, only if it is still the same head's.
fn take_when_green(forge: &Forge, repo: &str, git_ref: &str, sha: &str) -> Result<Option<WhenGreen>> {
    let c = db(forge)?;
    let tx = crate::store::write_tx(&c)?;
    let w = tx
        .query_row(
            "SELECT repo, git_ref, sha, by, on_behalf_of, at, seen, seen_sha FROM when_green WHERE repo = ?1 AND git_ref = ?2 AND sha = ?3",
            rusqlite::params![repo, git_ref, sha],
            when_green_row,
        )
        .optional()?;
    #[cfg(test)]
    tests::between_read_and_write();
    if w.is_some() {
        tx.execute("DELETE FROM when_green WHERE repo = ?1 AND git_ref = ?2 AND sha = ?3", rusqlite::params![repo, git_ref, sha])?;
        clear_when_green_unreadable(&tx, repo, git_ref)?;
    }
    tx.commit()?;
    Ok(w)
}

/// Reviews for a when-green request about to queue its head (mf-bi3l): the review count from this
/// same read (the mark the queued entry gets) and any counting reviewer's "changes" that came
/// after the request was recorded and still stands. A pre-deploy request without a stored count
/// falls back to its time; a verdict in the same second counts as after it (stop rather than
/// queue). Unreadable reviews are Err: the request stays and is tried again.
fn when_green_reviews(forge: &Forge, repo_dir: &Path, w: &WhenGreen) -> std::result::Result<(ReviewMark, Option<(String, String)>), String> {
    let reviews = forge.reviews(repo_dir, &w.sha).map_err(|x| x.to_string())?;
    let conf = crate::repoconf::RepoConfig::load_or_default(repo_dir);
    let added = chrono::DateTime::parse_from_rfc3339(&w.at).ok();
    let baseline = w.seen.as_ref().and_then(|m| m.for_head(&w.sha));
    let mut latest = vec![];
    collect_counting(&mut latest, &reviews, &w.sha, baseline, false, &conf, added);
    let mark = ReviewMark { sha: w.sha.clone(), seen: reviews.len() as i64 };
    for v in latest {
        if v.verdict == "changes" && v.after {
            return Ok((mark, Some((v.actor, v.said))));
        }
    }
    Ok((mark, None))
}

/// Logs that a when-green request's reviews can't be read, once per request state (repo, ref,
/// head, recorded time) so the 3-second sweep doesn't repeat it (mf-bi3l round 4).
fn log_when_green_unreadable(forge: &Forge, repo: &str, w: &WhenGreen, x: &str) {
    let first = match db(forge).and_then(|c| {
        Ok(c.execute(
            "INSERT OR IGNORE INTO when_green_unreadable (repo, git_ref, sha, at) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![repo, &w.git_ref, &w.sha, &w.at],
        )?)
    }) {
        Ok(n) => n > 0,
        Err(_) => true,
    };
    if first {
        let short = &w.sha[..12.min(w.sha.len())];
        eprintln!("mf queue: {repo}: {} at {short}: reading its reviews for a --when-green request: {x}", w.git_ref);
    }
}

/// Takes a when-green request whose head got a counting changes after it (mf-bi3l), tells its
/// requester why (naming the reviewer and the first line of the comment), once; a concurrent
/// caller that already took the request tells no one again.
fn lapse_when_green_changes(forge: &Forge, repo: &str, w: &WhenGreen, by: &str, said: &str) -> Result<()> {
    let Some(w) = take_when_green(forge, repo, &w.git_ref, &w.sha)? else { return Ok(()) };
    crate::base::mark_queue_dirty(&forge.root.dir, repo);
    let short = &w.sha[..12.min(w.sha.len())];
    let why = if said.is_empty() {
        format!("{by} asked for changes on its head {short} after the request was made")
    } else {
        format!("{by} asked for changes on its head {short} after the request was made: {said}")
    };
    crate::wake::when_green_lapsed(&forge.root, &w, &why);
    Ok(())
}

/// Whether `w`'s head waits for a passkey: the paths it waits for. Err when that can't be read
/// now, said once per request and reason: the request then stays as it is, for the next try
/// (mf-elq1: a read error never ends a request). A protected name no passkey can ever be asked
/// about is no read error: nothing waits, and adding the branch says why it can't be queued.
fn when_green_passkey(forge: &Forge, repo_dir: &Path, repo: &str, w: &WhenGreen) -> std::result::Result<Option<Needed>, ()> {
    let user = w.on_behalf_of.as_deref().unwrap_or(&w.by);
    passkey_needed(forge, repo_dir, repo, &w.git_ref, &w.sha, user).or_else(|x| {
        if never_checkable(repo_dir, &w.sha) {
            return Ok(None);
        }
        let short = &w.sha[..12.min(w.sha.len())];
        crate::merge_asks::say_once(format!("mf queue: {repo}: {} at {short} ({}): can't tell whether it waits for a passkey, so its --when-green request stays: {x:#}", w.git_ref, w.at));
        Err(())
    })
}

/// Whether no later read can say which protected paths `sha` changes: it has paths that can't be
/// read at all, which the merge itself refuses.
fn never_checkable(repo_dir: &Path, sha: &str) -> bool {
    let Ok(main) = crate::refs::BareRefs::new(repo_dir).resolve(MAIN) else { return false };
    matches!(crate::policy::human_only_changes(repo_dir, main.as_deref(), sha), Err(crate::base::Error::Refused(v)) if v.get("unreadable_paths").is_some())
}

/// A run on a branch concluded (mf-6ub): queue a branch whose `--when-green` request named this
/// head when it passed, or lapse the request and tell its requester when it failed.
pub fn when_green_ci(forge: &Forge, repo: &str, git_ref: &str, sha: &str, status: &str) -> Result<Option<Entry>> {
    when_green_ci_with(forge, repo, git_ref, sha, status, None)
}

/// Queues a passed when-green head under FILE with the review count from the check's read
/// (mf-bi3l), so a verdict that landed after that read lies above the new entry's mark.
fn add_when_green_checked(g: &std::sync::MutexGuard<'_, ()>, forge: &Forge, repo: &str, git_ref: &str, w: &WhenGreen, mark: ReviewMark) -> Result<(Vec<Entry>, Vec<WhenGreen>)> {
    let mut marks = std::collections::HashMap::new();
    marks.insert(git_ref.to_string(), Some(mark));
    add_locked(g, forge, repo, &[git_ref.to_string()], false, &w.by, w.on_behalf_of.as_deref(), false, Some(&marks), Some((git_ref, &w.sha)), None)
}

/// `when_green_ci`, queueing a passed head under `held` (FILE, already taken) when given.
fn when_green_ci_with(forge: &Forge, repo: &str, git_ref: &str, sha: &str, status: &str, held: Option<&std::sync::MutexGuard<'_, ()>>) -> Result<Option<Entry>> {
    if !matches!(status, "pass" | "fail" | "error") {
        return Ok(None);
    }
    let Some(w) = when_green_for(forge, repo, git_ref)? else { return Ok(None) };
    if w.sha != sha {
        return Ok(None);
    }
    if status != "pass" {
        let Some(w) = take_when_green(forge, repo, git_ref, sha)? else { return Ok(None) };
        crate::base::mark_queue_dirty(&forge.root.dir, repo);
        crate::wake::when_green_lapsed(&forge.root, &w, &format!("its own CI {status} on {}; the request lapses, and mf ci run asks again", &sha[..12.min(sha.len())]));
        return Ok(None);
    }
    let r = forge.repo(repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let refs = crate::refs::BareRefs::new(&r);
    let head = refs.resolve(git_ref)?;
    if head.is_none() && !matches!(git::ref_absent(&r, git_ref), Ok(true)) {
        return Ok(None);
    }
    if head.as_deref() != Some(sha) {
        let Some(w) = take_when_green(forge, repo, git_ref, sha)? else { return Ok(None) };
        crate::base::mark_queue_dirty(&forge.root.dir, repo);
        crate::wake::when_green_lapsed(&forge.root, &w, "its head moved before its CI passed; ask again on the new head");
        return Ok(None);
    }
    // Check before taking the request: unreadable reviews leave it for the next try (mf-bi3l).
    let (mark, blocked) = match when_green_reviews(forge, &r, &w) {
        Ok(x) => x,
        Err(x) => {
            log_when_green_unreadable(forge, repo, &w, &x);
            return Ok(None);
        }
    };
    if let Some((by, said)) = blocked {
        lapse_when_green_changes(forge, repo, &w, &by, &said)?;
        return Ok(None);
    }
    #[cfg(test)]
    tests::note_when_green_checked(&w.sha);
    // FILE before the request is taken: between its row going and the entry's being written the
    // branch must not look held by nothing to the sweep of passkey requests (mf-elq1).
    let taken;
    let held = match held {
        Some(g) => g,
        None => {
            taken = FILE.lock().unwrap();
            &taken
        }
    };
    // Also before taking it: the add below can't keep a request whose need of a passkey can't be
    // read. Under FILE, which may have been a long wait.
    if when_green_passkey(forge, &r, repo, &w).is_err() {
        return Ok(None);
    }
    let Some(w) = take_when_green(forge, repo, git_ref, sha)? else { return Ok(None) };
    crate::base::mark_queue_dirty(&forge.root.dir, repo);
    // The mark is the count from the check's read, not a later read: a verdict landing in
    // between lies above the mark and stops the entry later (mf-bi3l).
    let added = add_when_green_checked(held, forge, repo, git_ref, &w, mark);
    match added {
        Ok((mut added, _)) => {
            crate::base::mark_queue_dirty(&forge.root.dir, repo);
            Ok(added.pop())
        }
        Err(e) => {
            crate::wake::when_green_lapsed(&forge.root, &w, &format!("its CI passed, but mf could not queue it: {e:#}"));
            Ok(None)
        }
    }
}

/// The queue read's sweep of `--when-green` requests (mf-6ub): apply one whose head already has a
/// concluded CI note (the race with a run concluding, or a verdict a restart lost), and lapse one
/// whose head moved or whose branch is gone, telling its requester. `heads` is the repo's branch
/// ref to head, as the queue read it.
///
/// A queue read never waits for FILE, which `step` holds for its whole pass (mf-wbi.4, mf-6mp0):
/// queueing a passed head takes it, so the read (`wait` false) applies such a request only when
/// FILE is free and otherwise leaves it in place. The merge-queue worker's tick
/// (`sweep_when_green_all`, after each step) applies it then, with no read or CI event needed.
pub fn sweep_when_green(forge: &Forge, repo: &str, heads: &std::collections::HashMap<String, String>, wait: bool) -> Result<()> {
    let r = forge.repo(repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let ci = crate::ci_results::CiNotes::new(forge, &r);
    for w in when_green_requests(forge)?.into_iter().filter(|w| w.repo == repo) {
        let Some(head) = heads.get(&w.git_ref) else {
            // A branch whose commit can't be read now isn't gone (mf-elq1).
            if !matches!(git::ref_absent(&r, &w.git_ref), Ok(true)) {
                continue;
            }
            if let Some(w) = take_when_green(forge, repo, &w.git_ref, &w.sha)? {
                crate::wake::when_green_lapsed(&forge.root, &w, "its branch is gone; the request lapses");
                crate::base::mark_queue_dirty(&forge.root.dir, repo);
            }
            continue;
        };
        if head != &w.sha {
            if let Some(w) = take_when_green(forge, repo, &w.git_ref, &w.sha)? {
                crate::wake::when_green_lapsed(&forge.root, &w, &format!("its head moved to {}; ask again on the new head", &head[..12.min(head.len())]));
                crate::base::mark_queue_dirty(&forge.root.dir, repo);
            }
            continue;
        }
        // Its CI concluded while the request was being recorded (or no run's verdict path reached
        // it): apply that verdict now, rather than show "queues when green" under it.
        if let Ok(Some(n)) = ci.result(&w.sha)
            && n.sha == w.sha
            && matches!(n.status.as_str(), "pass" | "fail" | "error")
        {
            // A counting changes after the request stops it even while held for its passkey
            // (mf-bi3l); unreadable reviews leave the request for the next sweep.
            if n.status == "pass" {
                match when_green_reviews(forge, &r, &w) {
                    Ok((_, Some((by, said)))) => {
                        lapse_when_green_changes(forge, repo, &w, &by, &said)?;
                        continue;
                    }
                    Ok((_, None)) => {}
                    Err(x) => {
                        log_when_green_unreadable(forge, repo, &w, &x);
                        continue;
                    }
                }
            }
            // Held for its passkey (mf-sxdi.1): nothing to apply until the approval exists, and
            // the request stays so the sweep after the approval queues it.
            let user = w.on_behalf_of.as_deref().unwrap_or(&w.by);
            let waits = match n.status.as_str() {
                "pass" => match when_green_passkey(forge, &r, repo, &w) {
                    Ok(x) => x,
                    Err(()) => continue,
                },
                _ => None,
            };
            if let Some(Needed { paths, cant }) = waits {
                use crate::approvals::Approval;
                // Nobody is asked for what nobody can sign; the request stays for a change of it.
                if cant.is_some() {
                    continue;
                }
                match passkey_ask_state(forge, &r, repo, &w.git_ref, &w.sha, &paths, user) {
                    // Refused: final for this version. The request lapses and its requester is
                    // told; a new head of other protected files, or a new request, asks again.
                    Some(Approval::Refused(_)) => {
                        if let Some(w) = take_when_green(forge, repo, &w.git_ref, &w.sha)? {
                            crate::wake::when_green_lapsed(&forge.root, &w, &format!("{user} refused the passkey approval of its protected files ({}); the request lapses, and a new request or a change to them asks again", paths.join(", ")));
                            crate::base::mark_queue_dirty(&forge.root.dir, repo);
                        }
                    }
                    // Waiting: the same ask stands.
                    Some(Approval::Pending { .. }) => {}
                    // Expired, or never asked: asked again (once per version, an ask still
                    // waiting is the same one).
                    _ => {
                        ask_passkey(forge, &r, repo, &w.git_ref, &w.sha, &paths, user, &w.by);
                    }
                }
                continue;
            }
            let applied = if wait {
                when_green_ci(forge, repo, &w.git_ref, &w.sha, &n.status)
            } else {
                match FILE.try_lock() {
                    Ok(g) => when_green_ci_with(forge, repo, &w.git_ref, &w.sha, &n.status, Some(&g)),
                    // step holds it: the worker's tick applies this request after that step.
                    Err(std::sync::TryLockError::WouldBlock) => continue,
                    Err(std::sync::TryLockError::Poisoned(e)) => panic!("{e}"),
                }
            };
            if let Err(e) = applied {
                eprintln!("mf queue: {repo}: applying a --when-green request: {e:#}");
            }
        }
    }
    Ok(())
}

/// The merge-queue worker's sweep of every repo's `--when-green` requests (mf-6mp0), after each
/// step: a request a queue read skipped while step held FILE is applied here, and a lapsed one
/// told, even if no read and no CI event comes.
pub fn sweep_when_green_all(forge: &Forge) -> Result<()> {
    let mut repos: Vec<String> = when_green_requests(forge)?.into_iter().map(|w| w.repo).collect();
    repos.sort();
    repos.dedup();
    // One repo's error doesn't hold up the repos after it (mf-id0z: it returned at the first, so
    // a repo sorted after one that kept failing waited as long as the failure lasted). Each is
    // said, and the pass goes on.
    let mut failed = vec![];
    for repo in repos {
        let swept = (|| -> Result<()> {
            let r = forge.repo(&repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let refs = crate::refs::BareRefs::new(&r);
            let mut heads = std::collections::HashMap::new();
            for w in when_green_requests(forge)?.into_iter().filter(|w| w.repo == repo) {
                if let Some(head) = refs.resolve(&w.git_ref)? {
                    heads.insert(w.git_ref, head);
                }
            }
            sweep_when_green(forge, &repo, &heads, true)
        })();
        if let Err(e) = swept {
            failed.push(format!("{repo}: {e:#}"));
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        bail!("{}", failed.join("; "))
    }
}

fn rfc3339_time(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s).ok().map(|t| t.timestamp())
}

fn human_only_changes_for_sweep(repo_dir: &Path, main: Option<&str>, sha: &str) -> Result<Vec<String>, crate::base::Error> {
    #[cfg(test)]
    tests::note_human_only_check();
    crate::policy::human_only_changes(repo_dir, main, sha)
}

/// The queue read's sweep of approved green branches that are neither queued nor waiting on a
/// `--when-green` request (mf-wbi.4): once the branch has been approved and green for 15 minutes,
/// tell its reviewers (or, when the merge changes human-only paths, the repo's main_watchers and
/// `[wake]` owners so whoever has a passkey can approve), once per head. Best effort and off the
/// read's thread: a missing gateway or linked identity leaves the head to be retried on the next
/// tick, and only a queued message is marked.
#[allow(clippy::too_many_arguments)]
pub fn sweep_merge_ready(
    forge: &Forge,
    repo: &str,
    repo_dir: &std::path::Path,
    main: Option<&str>,
    _conf: &crate::repoconf::RepoConfig,
    branches: &[(String, String)],
    ci_notes: &std::collections::HashMap<String, crate::base::CiNote>,
    review_notes: &std::collections::HashMap<String, Vec<crate::base::Review>>,
) -> Result<()> {
    // No FILE lock (mf-wbi.4 review): these are reads and one sqlite row, and step holds that
    // lock for its whole pass over every repo. A stale read costs at most a notice for a branch
    // queued a moment ago.
    let Ok(c) = crate::store::open(&forge.root.dir) else { return Ok(()) };
    let queued = queued_refs(&forge.root, repo);
    let waiting: std::collections::HashSet<String> = when_green_requests(forge)?.into_iter().filter(|w| w.repo == repo).map(|w| w.git_ref).collect();
    let now = chrono::Utc::now().timestamp();
    const WAIT_S: i64 = 15 * 60;
    for (full, sha) in branches {
        if full == MAIN || queued.contains(full) || waiting.contains(full) {
            continue;
        }
        let Some(note) = ci_notes.get(sha).filter(|n| n.sha == *sha && n.status == "pass") else { continue };
        let reviews = review_notes.get(sha).cloned().unwrap_or_default();
        if !crate::base::approved(&reviews, sha) {
            continue;
        }
        if crate::store::merge_ready_told(&c, repo, full, sha).unwrap_or(true) {
            continue;
        }
        // Approved and green for 15 minutes. Use whichever time is available so a fixture with
        // an old note or verdict is testable; with both, the earlier one marks how long it has
        // been waiting (neither the approval nor the pass is newer than it).
        let approved_at = reviews.iter().rev().find(|r| r.sha == *sha && matches!(r.verdict.as_str(), "approve" | "changes")).and_then(|r| rfc3339_time(&r.at));
        let ci_at = rfc3339_time(&note.started).map(|t| {
            let spent = note
                .duration_s
                .or_else(|| match (note.waited_s, note.ran_s) {
                    (Some(w), Some(r)) => w.checked_add(r),
                    _ => None,
                })
                .unwrap_or(0);
            t + spent as i64
        });
        let ready_at = match (approved_at, ci_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let Some(ready_at) = ready_at else { continue };
        if now - ready_at < WAIT_S {
            continue;
        }
        // Remember the attempt before doing the git work: a notice that cannot be sent (no
        // gateway, no linked identity) waits a few minutes before trying again (mf-wbi.4 review).
        let key = (forge.root.dir.to_string_lossy().into_owned(), repo.to_string(), full.clone(), sha.clone());
        {
            let mut seen = MERGE_READY_TRIED.lock().unwrap();
            let tried = seen.get_or_insert_with(Default::default);
            tried.retain(|_, at: &mut std::time::Instant| at.elapsed() < Duration::from_secs(86400));
            if tried.get(&key).is_some_and(|at| at.elapsed() < MERGE_READY_RETRY) {
                continue;
            }
            tried.insert(key.clone(), std::time::Instant::now());
        }
        // A policy that can't be read is never "no human-only paths" (mf-zyms): that would tell
        // reviewers a branch needing a passkey is ready. The head is tried again later.
        let human_only = match human_only_changes_for_sweep(repo_dir, main, sha) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("mf queue: {repo}: {full} at {sha}: reading main's policy: {e}");
                continue;
            }
        };
        let sent = if human_only.is_empty() {
            crate::wake::review_merge_ready(&forge.root, repo, full, sha)
        } else {
            crate::wake::needs_passkey(&forge.root, repo, full, sha, &human_only, "")
        };
        if sent {
            let _ = crate::store::mark_merge_ready_seen(&c, repo, full, sha, now);
            if let Some(tried) = MERGE_READY_TRIED.lock().unwrap().as_mut() {
                tried.remove(&key);
            }
        }
    }
    Ok(())
}

/// Move queued branches to the front of their repo's queue (mf-62g): behind only an entry
/// already rebased and in CI, which keeps its turn; the newest moved goes first. Audited.
pub fn first(forge: &Forge, p: &Principal, repo: &str, refs: &[String]) -> Result<Vec<String>> {
    let _g = FILE.lock().unwrap();
    let r = forge.repo(repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let c = db(forge)?;
    let now = chrono::Utc::now().timestamp_micros();
    let mut moved = vec![];
    for (i, b) in refs.iter().enumerate() {
        let full = if b.starts_with("refs/") { b.clone() } else { format!("refs/heads/{b}") };
        // Earlier in the list goes nearer the front.
        let n = c.execute("UPDATE merge_queue SET first_at = ?1 WHERE repo = ?2 AND git_ref = ?3 AND state = 'queued'", rusqlite::params![now - i as i64, repo, full])?;
        if n > 0 {
            forge.audit(&r, p, "merge_queue_first", serde_json::json!({ "ref": full }));
            moved.push(full);
        }
    }
    if !moved.is_empty() {
        crate::base::mark_queue_dirty(&forge.root.dir, repo);
    }
    Ok(moved)
}

/// Each open entry's place in its repo's queue (1 is being worked), by (repo, ref).
pub fn places(forge: &Forge) -> Vec<(String, String, usize, Entry)> {
    let q = load(forge).unwrap_or_default();
    let mut out = vec![];
    let mut n: std::collections::HashMap<String, usize> = Default::default();
    for e in q.into_iter().filter(Entry::open) {
        let k = n.entry(e.repo.clone()).or_default();
        *k += 1;
        out.push((e.repo.clone(), e.git_ref.clone(), *k, e));
    }
    out
}

/// `head`'s branch as one commit on `base` (Alex, 2026-12-05: the queue squashes, as wicket's
/// developers merge main into their branches, and a rebase replayed their commits without those
/// merges, into the conflicts they had resolved): the tree of `head` merged onto `base`, and a
/// message keeping every commit's title and body, in order, but merges. The new commit, or the
/// conflicting files. `main`: what the branch's own commits are counted from.
/// `below`: the head of the nearest queue entry below it whose head `head` holds, when `head` is
/// stacked on one. Then only `head`'s own changes since `below` go onto `base` (mf-uar, 2026-12-09: a
/// branch stacked on another in one batch always conflicted, because the lower branch's original
/// commits and its squashed candidate brought the same changes twice).
/// `others`: the heads of the other branches the queue has had; a commit one of those carries
/// doesn't title the squash (`own_commits`).
/// `pusher`: the wicket caller recorded as the branch's last pusher (mf-d9bo), credited when the
/// repo sets `commit_author`.
fn squash(repo: &Path, head: &str, base: &str, main: Option<&str>, below: Option<&str>, others: &[String], pusher: Option<&str>) -> Result<std::result::Result<String, Vec<String>>> {
    let below = below.filter(|b| git::is_ancestor(repo, b, head).unwrap_or(false));
    let onto = stacked_onto(repo, base, below)?;
    let tree = match merge_tree(repo, &onto, head)? {
        Ok(tree) => tree,
        Err(files) => return Ok(Err(files)),
    };
    let commits = branch_commits(repo, head, main, below)?;
    let conf = crate::repoconf::RepoConfig::load_or_default(repo);
    let title = conf.squash_title();
    let own = own_commits(repo, &commits, head, main, others)?;
    if let Some(ca) = conf.commit_author() {
        let (msg, author) = credited_message(repo, &commits, &own, head, &ca, pusher, title)?;
        return Ok(Ok(commit_squashed_as(repo, &tree, base, &author, &ca, &msg)?));
    }
    let (msg, authors) = squash_message(repo, &commits, &own, head, title)?;
    Ok(Ok(commit_squashed(repo, &tree, base, &authors, &msg)?))
}

/// The commits of `commits` that are this branch's to be titled by (mf-3cq4): not those it shares
/// with another branch of `others`, as with the one it is stacked on once that has landed as a
/// squash of its own, even if it moved on since. A branch stacked on this one holds all of it, so
/// says nothing. All of them when that leaves none.
fn own_commits(repo: &Path, commits: &[String], head: &str, main: Option<&str>, others: &[String]) -> Result<Vec<String>> {
    // An old head may have been pruned: ignored, not the whole list lost.
    let list = |args: &[String]| -> Result<std::collections::HashSet<String>> {
        let all: Vec<&str> = ["rev-list", "--ignore-missing"].into_iter().chain(args.iter().map(String::as_str)).collect();
        Ok(String::from_utf8_lossy(&git_output(repo, &all)?.stdout).lines().map(str::to_string).collect())
    };
    if others.is_empty() {
        return Ok(commits.to_vec());
    }
    let above = list(&[vec!["--ancestry-path".to_string(), format!("^{head}")], others.to_vec()].concat())?;
    let mut args = vec![head.to_string()];
    args.extend(main.iter().map(|m| format!("^{m}")));
    args.extend(others.iter().filter(|o| *o != head && !above.contains(*o)).map(|o| format!("^{o}")));
    let left = list(&args)?;
    let own: Vec<String> = commits.iter().filter(|c| left.contains(*c)).cloned().collect();
    Ok(if own.is_empty() { commits.to_vec() } else { own })
}

/// The subject a squash is titled with, from the subjects of its `own_commits` in order: the first
/// commit's or the last's, as the repo's `squash_title` says (mf-9r2u).
fn squash_title_of(subjects: &[String], title: crate::repoconf::SquashTitle) -> Option<&str> {
    use crate::repoconf::SquashTitle;
    match title {
        SquashTitle::First => subjects.iter().find(|s| !s.is_empty()),
        SquashTitle::Last => subjects.last(),
    }
    .map(String::as_str)
}

/// The wicket caller recorded as `git_ref`'s last pusher (mf-d9bo), for the squash's credit.
fn pusher_of(forge: &Forge, repo_name: &str, git_ref: &str) -> Option<String> {
    let c = crate::store::open(&forge.root.dir).ok()?;
    crate::store::branch_caller(&c, repo_name, git_ref, "pusher").ok().flatten().map(|(p, _)| p)
}

/// The message of a squash under the repo's `commit_author` (mf-d9bo), and its author: the
/// configured identity, or the one bot that wrote every commit. Same layout as `squash_message`,
/// but the trailers of every message and everyone to credit are one block at the end.
fn credited_message(
    repo: &Path,
    commits: &[String],
    own: &[String],
    head: &str,
    ca: &(String, String),
    pusher: Option<&str>,
    title: crate::repoconf::SquashTitle,
) -> Result<(String, (String, String))> {
    use crate::credit;
    let mut subjects = vec![];
    let mut bodies = vec![];
    let mut writers: Vec<credit::Identity> = vec![];
    for c in commits {
        subjects.push(commit_field(repo, c, "%s")?);
        bodies.push(commit_field(repo, c, "%b")?);
        let a = (commit_field(repo, c, "%an")?, commit_field(repo, c, "%ae")?);
        if !writers.contains(&a) {
            writers.push(a);
        }
    }
    let sifted = credit::sift(&bodies);
    let mut msg = String::new();
    let titles: Vec<String> = commits.iter().zip(&subjects).filter(|(c, _)| own.contains(c)).map(|(_, s)| s.clone()).collect();
    if let Some(heading) = squash_title_of(&titles, title) {
        msg.push_str(heading);
        msg.push('\n');
        if commits.len() > 1 {
            msg.push_str(&format!("\n{} commits, squashed by the merge queue; each one's message follows, in order.\n", commits.len()));
        }
        for (subject, body) in subjects.iter().zip(&sifted.bodies) {
            if commits.len() > 1 {
                msg.push_str(&format!("\n{subject}\n"));
            }
            if !body.is_empty() {
                msg.push_str(&format!("\n{body}\n"));
            }
        }
    } else {
        msg = format!("merge {}\n", &head[..12.min(head.len())]);
    }
    let author = match writers.as_slice() {
        [one] if credit::is_bot(one) => one.clone(),
        _ => ca.clone(),
    };
    let mut found = writers.clone();
    found.extend(sifted.co_authors.iter().cloned());
    found.extend(pusher.and_then(credit::agent_of_principal));
    let mut block = sifted.trailers.clone();
    block.extend(credit::co_author_lines(&found, &[ca, &author]));
    if !block.is_empty() {
        msg.push_str(&format!("\n{}\n", block.join("\n")));
    }
    Ok((msg, author))
}

/// Runs one git command in `repo` and returns its output.
fn git_output(repo: &Path, args: &[&str]) -> Result<std::process::Output> {
    std::process::Command::new("git").arg("--git-dir").arg(repo).args(args).output().context("running git")
}

/// The commit the stack's merge is made onto: `base` itself, or for a stacked branch a throwaway
/// commit holding `base`'s files whose only parent is `below`, so git's merge base is `below`
/// (merge-tree's --merge-base needs git 2.40, newer than the git mf runs with).
fn stacked_onto(repo: &Path, base: &str, below: Option<&str>) -> Result<String> {
    let Some(b) = below else { return Ok(base.to_string()) };
    let o = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["commit-tree", &format!("{base}^{{tree}}"), "-p", b, "-m", "mf merge queue: the candidate below, on its branch"])
        .env("GIT_AUTHOR_NAME", "microforge")
        .env("GIT_AUTHOR_EMAIL", "mf@localhost")
        .env("GIT_COMMITTER_NAME", "microforge")
        .env("GIT_COMMITTER_EMAIL", "mf@localhost")
        .output()
        .context("running git commit-tree")?;
    if !o.status.success() {
        bail!("git commit-tree: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Merges `head` onto `onto` in the object database: the tree, or the conflicting files.
fn merge_tree(repo: &Path, onto: &str, head: &str) -> Result<std::result::Result<String, Vec<String>>> {
    let o = git_output(repo, &["merge-tree", "--write-tree", "--name-only", "--no-messages", onto, head])?;
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    let mut lines = out.lines();
    let tree = lines.next().unwrap_or("").trim().to_string();
    match o.status.code() {
        Some(0) => Ok(Ok(tree)),
        Some(1) => Ok(Err(lines.filter(|l| !l.is_empty()).map(str::to_string).collect())),
        _ => bail!("git merge-tree: {}", String::from_utf8_lossy(&o.stderr).trim()),
    }
}

/// The branch's own commits, leaving out any main already has by content (a branch that carried
/// copies of commits since squashed onto main listed them again, mf-cu4). Stacked: only its own
/// commits; the lower branch's are in its own candidate's message.
fn branch_commits(repo: &Path, head: &str, main: Option<&str>, below: Option<&str>) -> Result<Vec<String>> {
    let o = match (below, main) {
        // Leave out both the lower branch's commits and anything main already has (by content):
        // a stacked branch that merged main must not report main's commits as its own.
        (Some(b), Some(m)) => git_output(
            repo,
            &["log", "--reverse", "--no-merges", "--cherry-pick", "--right-only", "--format=%H", &format!("{m}...{head}"), &format!("^{b}")],
        )?,
        (Some(b), None) => git_output(repo, &["log", "--reverse", "--no-merges", "--format=%H", &format!("{b}..{head}")])?,
        (None, Some(m)) => git_output(repo, &["log", "--reverse", "--no-merges", "--cherry-pick", "--right-only", "--format=%H", &format!("{m}...{head}")])?,
        (None, None) => git_output(repo, &["log", "--reverse", "--no-merges", "--format=%H", head])?,
    };
    Ok(String::from_utf8_lossy(&o.stdout).lines().map(str::to_string).collect())
}

/// One field of a commit's log record.
fn commit_field(repo: &Path, commit: &str, field: &str) -> Result<String> {
    Ok(String::from_utf8_lossy(&git_output(repo, &["log", "-1", &format!("--format={field}"), commit])?.stdout).trim_end().to_string())
}

/// The squashed commit's message, and the authors to credit, in commit order. By default the
/// title is the last commit's, which says what the branch ended as (Alex, mf-cu4: a first commit's
/// "protocol 37" landed though a later one renumbered it to 36); `squash_title = "first"` picks
/// the first commit `branch_commits` brings instead.
fn squash_message(
    repo: &Path,
    commits: &[String],
    own: &[String],
    head: &str,
    title: crate::repoconf::SquashTitle,
) -> Result<(String, Vec<(String, String)>)> {
    let mut msg = String::new();
    let mut authors: Vec<(String, String)> = vec![];
    let mut subjects = Vec::with_capacity(commits.len());
    for c in commits {
        subjects.push(commit_field(repo, c, "%s")?);
    }
    for (k, c) in commits.iter().enumerate() {
        let subject = &subjects[k];
        let body = commit_field(repo, c, "%b")?;
        if k == 0 {
            let titles: Vec<String> = commits.iter().zip(&subjects).filter(|(c, _)| own.contains(c)).map(|(_, s)| s.clone()).collect();
            msg.push_str(squash_title_of(&titles, title).unwrap_or(""));
            msg.push('\n');
            if commits.len() > 1 {
                msg.push_str(&format!("\n{} commits, squashed by the merge queue; each one's message follows, in order.\n", commits.len()));
            }
        }
        if commits.len() > 1 {
            msg.push_str(&format!("\n{subject}\n"));
        }
        if !body.is_empty() {
            msg.push_str(&format!("\n{body}\n"));
        }
        let a = (commit_field(repo, c, "%an")?, commit_field(repo, c, "%ae")?);
        if !authors.contains(&a) {
            authors.push(a);
        }
    }
    if commits.is_empty() {
        msg = format!("merge {}\n", &head[..12.min(head.len())]);
    }
    for (n, e) in authors.iter().skip(1) {
        if !msg.contains(&format!("Co-authored-by: {n} <{e}>")) {
            msg.push_str(&format!("\nCo-authored-by: {n} <{e}>"));
        }
    }
    Ok((msg, authors))
}

/// Commits `tree` onto `base` by `author`, committed by `committer` (dates are git's own: now).
fn commit_squashed_as(repo: &Path, tree: &str, base: &str, author: &(String, String), committer: &(String, String), msg: &str) -> Result<String> {
    let mut c = std::process::Command::new("git");
    c.arg("--git-dir").arg(repo).args(["commit-tree", tree, "-p", base, "-F", "-"]);
    c.env("GIT_AUTHOR_NAME", &author.0).env("GIT_AUTHOR_EMAIL", &author.1).env("GIT_COMMITTER_NAME", &committer.0).env("GIT_COMMITTER_EMAIL", &committer.1);
    c.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = c.spawn().context("running git commit-tree")?;
    std::io::Write::write_all(child.stdin.as_mut().context("git commit-tree's stdin")?, msg.as_bytes())?;
    let o = child.wait_with_output()?;
    if !o.status.success() {
        bail!("git commit-tree: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Commits `tree` onto `base` as microforge, crediting `authors` (the first as author, the rest as
/// Co-authored-by in the message).
fn commit_squashed(repo: &Path, tree: &str, base: &str, authors: &[(String, String)], msg: &str) -> Result<String> {
    let (an, ae) = authors.first().cloned().unwrap_or_else(|| ("microforge".into(), "mf@localhost".into()));
    let mut c = std::process::Command::new("git");
    c.arg("--git-dir").arg(repo).args(["commit-tree", tree, "-p", base, "-F", "-"]);
    c.env("GIT_AUTHOR_NAME", an).env("GIT_AUTHOR_EMAIL", ae).env("GIT_COMMITTER_NAME", "microforge").env("GIT_COMMITTER_EMAIL", "mf@localhost");
    c.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = c.spawn().context("running git commit-tree")?;
    std::io::Write::write_all(child.stdin.as_mut().context("git commit-tree's stdin")?, msg.as_bytes())?;
    let o = child.wait_with_output()?;
    if !o.status.success() {
        bail!("git commit-tree: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Whether `head` is already one commit on `base`: then it's its own squash, and its CI counts.
fn one_commit_on(repo: &Path, head: &str, base: &str) -> bool {
    std::process::Command::new("git").arg("--git-dir").arg(repo).args(["rev-parse", &format!("{head}^")]).output().is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == base)
}

/// Whether two commits hold the same files.
fn same_tree(repo: &Path, a: &str, b: &str) -> bool {
    let tree = |sha: &str| {
        let o = std::process::Command::new("git").arg("--git-dir").arg(repo).args(["rev-parse", &format!("{sha}^{{tree}}")]).output().ok()?;
        o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    matches!((tree(a), tree(b)), (Some(x), Some(y)) if x == y)
}

/// Whether the branch's own run skipped jobs its candidate's would run: `on: merge_queue`
/// workflows. Then only the candidate's own run can pass it, whatever its tree.
fn has_queue_only_jobs(repo: &Path, head: &str) -> bool {
    match crate::ci::workflow_files(repo, head) {
        Ok(files) => crate::workflow::has_merge_queue(&files),
        Err(_) => true,
    }
}

/// A candidate whose tree is exactly its branch head's runs the same files the head's run did,
/// so the head's passing note counts for it too (mf-cnx): written as the candidate's own note,
/// naming the head, since the gate reads the commit that lands. A candidate that already has a
/// note (its own run, or a pass reused before) is left as it is.
fn reuse_head_ci(ci: &dyn CiResults, repo: &Path, e: &Entry, head: &str, cand: &str) -> Result<()> {
    if cand == head || has_queue_only_jobs(repo, head) || !same_tree(repo, cand, head) {
        return Ok(());
    }
    if ci.result(cand)?.is_some() {
        return Ok(());
    }
    let Some(note) = ci.result(head)? else { return Ok(()) };
    if note.sha != head || note.status != "pass" {
        return Ok(());
    }
    let mut own = note;
    own.sha = cand.to_string();
    own.git_ref = e.git_ref.clone();
    own.summary = Some(format!("passed as its branch head {}, the same tree", &head[..12.min(head.len())]));
    ci.write(&own)?;
    Ok(())
}

/// The reason each branch's latest queue entry was dropped, while the branch is where it was then
/// and isn't queued again. mf queue shows it (mf-ab8): a branch dropped for a
/// conflict otherwise just left the queue.
pub fn drops(forge: &Forge) -> Vec<Drop> {
    let q = load(forge).unwrap_or_default();
    let mut latest: std::collections::HashMap<(String, String), &Entry> = Default::default();
    for e in &q {
        let k = (e.repo.clone(), e.git_ref.clone());
        if latest.get(&k).is_none_or(|o| o.id < e.id) {
            latest.insert(k, e);
        }
    }
    latest.into_values().filter(|e| e.state == "dropped").map(|e| Drop { repo: e.repo.clone(), git_ref: e.git_ref.clone(), why: e.why.clone(), head: e.head.clone().or(e.sha.clone()).unwrap_or_default(), candidate: e.sha.clone() }).collect()
}

/// One of [`drops`]: the branch's head when it was dropped, and the candidate last built for it.
pub struct Drop {
    pub repo: String,
    pub git_ref: String,
    pub why: String,
    pub head: String,
    pub candidate: Option<String>,
}

/// Entries per repo stacked into one batch (mf-myo.1), sized from the repo's exponentially
/// weighted seen/bad history (mf-olrp): consecutive branch verdicts decay by (remember-1)/remember.
/// The size is frozen per batch in `current`; the next batch's size follows each verdict.
#[derive(Debug, Clone)]
struct BatchSize {
    /// The size the next batch starts at.
    size: usize,
    /// The size of the batch now being tested or searched, kept until it ends.
    current: Option<usize>,
    seen: f64,
    bad: f64,
}

/// What `mf queue --json` carries about a repo's batch sizing (mf-olrp).
#[derive(Debug, Clone, PartialEq)]
pub struct QueueStats {
    /// The batch size in force (the running/current batch's size, else the next batch's).
    pub n: usize,
    pub p: f64,
    pub seen: f64,
    pub bad: f64,
    pub settings: crate::repoconf::MergeQueueSettings,
}

fn decay(settings: &crate::repoconf::MergeQueueSettings) -> f64 {
    (settings.remember as f64 - 1.0) / settings.remember as f64
}

fn p_of(seen: f64, bad: f64) -> f64 {
    if seen <= 0.0 { 0.0 } else { 1.0 - bad / seen }
}

/// round(ln(pass_chance)/ln(p)) within [min_batch, max_batch]; max_batch when bad ~ 0.
fn batch_size_for(seen: f64, bad: f64, settings: &crate::repoconf::MergeQueueSettings) -> usize {
    let p = p_of(seen, bad);
    let raw = if bad <= 1e-12 || p >= 1.0 {
        settings.max_batch as f64
    } else if p <= 0.0 {
        0.0
    } else {
        let k = settings.pass_chance.ln() / p.ln();
        if k.is_finite() { k.round().max(1.0) } else { settings.min_batch as f64 }
    };
    (raw as usize).clamp(settings.min_batch, settings.max_batch)
}

/// Whether a drop's why is the branch's own CI failure (as counted by mf-olrp), not a conflict,
/// an owned failure or infrastructure.
fn own_failure_why(why: &str) -> bool {
    why.starts_with("CI didn't pass for its candidate") || why.starts_with("its box died after its job started")
}

/// The `[merge_queue]` settings on main and any problems with them. Pure: reads use only this;
/// the queue step records the problems and tells main_watchers once each.
fn settings_with_problems(repo: &Path) -> (crate::repoconf::MergeQueueSettings, Vec<String>) {
    crate::repoconf::RepoConfig::load_or_default(repo).merge_queue_settings()
}

/// The settings alone, for read paths (never writes).
fn settings_of(repo: &Path) -> crate::repoconf::MergeQueueSettings {
    settings_with_problems(repo).0
}

/// Record the bad `[merge_queue]` values and tell main_watchers once per distinct problem. Only the
/// queue's step calls this; a read never does.
fn tell_settings_problems(forge: &Forge, name: &str, problems: &[String]) {
    if problems.is_empty() {
        return;
    }
    if let Ok(c) = db(forge) {
        for problem in problems {
            let new = c
                .execute("INSERT OR IGNORE INTO queue_config_told (repo, problem) VALUES (?1, ?2)", rusqlite::params![name, problem])
                .unwrap_or(0)
                > 0;
            if new {
                eprintln!("mf merge queue: {name}: .mf/config.toml: {problem}; using the default");
                crate::wake::merge_queue_config_problem(&forge.root, name, problem);
            }
        }
    }
}

/// Replay a repo's audit log from the prior (seen 20, bad 2) once, to seed a repo that predates
/// mf-olrp. Merge events are seen; own-failure drops are bad; conflicts, owned and infra drops
/// change nothing. A drop of the same branch head that later merges is taken back: drop lines
/// carry the branch head in `sha` and the candidate in `candidate`; new merge lines carry the
/// branch head in `head` (and the merged candidate in `sha`), while older merge lines only have
/// the candidate in `sha`, so those match the drop's `candidate` (or `head` for a one-commit
/// branch); for old lines only what the log proves is taken back, so the first size can be
/// somewhat small (it fades after about 30 verdicts).
fn seed_state(repo: &Path, settings: &crate::repoconf::MergeQueueSettings) -> (f64, f64) {
    struct PendingDrop {
        head: String,
        candidate: Option<String>,
        weight: f64,
    }
    let (mut seen, mut bad) = (20.0, 2.0);
    let Ok((text, _)) = crate::audit::read(repo) else { return (seen, bad) };
    let d = decay(settings);
    let mut pending: Vec<PendingDrop> = vec![];
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return (20.0, 2.0) };
        let event = v["event"].as_str().unwrap_or("");
        let own_drop = event == "merge_queue_drop" && own_failure_why(v["why"].as_str().unwrap_or(""));
        if event != "merge" && !own_drop {
            continue;
        }
        for p in &mut pending {
            p.weight *= d;
        }
        seen = seen * d + 1.0;
        bad = bad * d + if own_drop { 1.0 } else { 0.0 };
        let sha = v["sha"].as_str().unwrap_or("");
        if own_drop {
            if !sha.is_empty() {
                pending.push(PendingDrop {
                    head: sha.to_string(),
                    candidate: v["candidate"].as_str().map(str::to_string),
                    weight: 1.0,
                });
            }
        } else if event == "merge" {
            let head = v["head"].as_str();
            let mut taken = 0.0;
            let mut left = Vec::with_capacity(pending.len());
            for p in pending {
                let hit = match head {
                    Some(h) => p.head == h,
                    None => p.head == sha || p.candidate.as_deref() == Some(sha),
                };
                if hit {
                    taken += p.weight;
                } else {
                    left.push(p);
                }
            }
            pending = left;
            seen -= taken;
            bad -= taken;
        }
    }
    (seen.max(0.0), bad.max(0.0))
}

type BatchRow = (i64, Option<i64>, Option<f64>, Option<f64>, Option<i64>);

type BatchReadRow = (Option<i64>, Option<f64>, Option<f64>, Option<i64>);

/// Read a repo's batch row without writing anything: no schema setup, no import, no CREATE TABLE,
/// no insert or update. A missing database/table/row is just no row.
fn read_batch_row(forge: &Forge, repo_name: &str) -> Option<BatchReadRow> {
    let path = forge.root.dir.join(crate::store::FILE);
    if !path.exists() || forge.root.dir.join("merge-queue.json").exists() {
        return None;
    }
    let c = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let _ = c.busy_timeout(Duration::from_secs(10));
    c.query_row("SELECT current, seen, bad, seeded FROM queue_batch_size WHERE repo = ?1", [repo_name], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })
    .optional()
    .ok()
    .flatten()
}

/// Read a repo's batch sizing without writing: a GET computes (seeding in memory if the row has
/// not been seeded by the queue step yet) and shows it, never creating or overwriting a row.
fn read_batch_size_for(
    forge: &Forge,
    repo_name: &str,
    repo: &Path,
    settings: &crate::repoconf::MergeQueueSettings,
) -> Result<BatchSize> {
    let row = read_batch_row(forge, repo_name);
    let (current, seen, bad) = match row {
        Some((current, Some(seen), Some(bad), Some(seeded))) if seeded != 0 => (current, seen, bad),
        Some((current, _, _, _)) => {
            let (seen, bad) = seed_state(repo, settings);
            (current, seen, bad)
        }
        None => {
            let (seen, bad) = seed_state(repo, settings);
            (None, seen, bad)
        }
    };
    Ok(BatchSize {
        size: batch_size_for(seen, bad, settings),
        current: current.map(|n| n.max(0) as usize),
        seen,
        bad,
    })
}

fn load_batch_size_for(
    forge: &Forge,
    repo_name: &str,
    repo: &Path,
    settings: &crate::repoconf::MergeQueueSettings,
) -> Result<BatchSize> {
    let c = db(forge)?;
    let row: Option<BatchRow> = c
        .query_row(
            "SELECT size, current, seen, bad, seeded FROM queue_batch_size WHERE repo = ?1",
            [repo_name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let (size, current, seen, bad, seeded) = match row {
        Some((_size, current, Some(seen), Some(bad), Some(seeded))) if seeded != 0 => (
            batch_size_for(seen, bad, settings),
            current.map(|n| n.max(0) as usize),
            seen,
            bad,
            true,
        ),
        Some((_, current, _, _, _)) => {
            let (seen, bad) = seed_state(repo, settings);
            (batch_size_for(seen, bad, settings), current.map(|n| n.max(0) as usize), seen, bad, false)
        }
        None => {
            let (seen, bad) = seed_state(repo, settings);
            (batch_size_for(seen, bad, settings), None, seen, bad, false)
        }
    };
    let s = BatchSize { size, current, seen, bad };
    if !seeded || row.map(|r| r.0 as usize) != Some(size) {
        let c = db(forge)?;
        c.execute(
            "INSERT INTO queue_batch_size (repo, size, current, seen, bad, seeded) VALUES (?1, ?2, ?3, ?4, ?5, 1)
             ON CONFLICT(repo) DO UPDATE SET size = excluded.size, current = excluded.current, seen = excluded.seen,
             bad = excluded.bad, seeded = 1",
            rusqlite::params![repo_name, s.size as i64, s.current.map(|n| n as i64), s.seen, s.bad],
        )?;
    }
    Ok(s)
}

#[cfg(test)]
fn load_batch_size(forge: &Forge, repo_name: &str) -> Result<BatchSize> {
    let repo = forge.repo(repo_name).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let settings = settings_of(&repo);
    load_batch_size_for(forge, repo_name, &repo, &settings)
}

fn save_batch_size_on(c: &rusqlite::Connection, repo: &str, s: &BatchSize) -> Result<()> {
    c.execute(
        "INSERT INTO queue_batch_size (repo, size, current, seen, bad, seeded) VALUES (?1, ?2, ?3, ?4, ?5, 1)
         ON CONFLICT(repo) DO UPDATE SET size = excluded.size, current = excluded.current, seen = excluded.seen,
         bad = excluded.bad, seeded = 1",
        rusqlite::params![repo, s.size as i64, s.current.map(|n| n as i64), s.seen, s.bad],
    )?;
    Ok(())
}

fn save_batch_size(forge: &Forge, repo: &str, s: &BatchSize) -> Result<()> {
    let c = db(forge)?;
    save_batch_size_on(&c, repo, s)
}

/// A counted branch verdict in the repo's queue (mf-olrp): a merge, or a drop for its own failure.
/// Both decay seen and bad and add one to seen; only an own-failure drop adds to bad. A previous
/// drop of the same branch head is taken back when that head later merges. All its own writes are
/// one transaction.
fn apply_verdict(
    forge: &Forge,
    repo_name: &str,
    batch: &mut BatchSize,
    settings: &crate::repoconf::MergeQueueSettings,
    passed: bool,
    head: Option<&str>,
) -> Result<()> {
    let c = db(forge)?;
    let tx = c.unchecked_transaction()?;
    let d = decay(settings);
    tx.execute("UPDATE queue_drop_weight SET weight = weight * ?1 WHERE repo = ?2", rusqlite::params![d, repo_name])?;
    // A head that never merges would otherwise keep its decaying row for ever; below 0.01 it
    // can no longer matter.
    tx.execute("DELETE FROM queue_drop_weight WHERE repo = ?1 AND weight < 0.01", rusqlite::params![repo_name])?;
    let mut seen = batch.seen * d + 1.0;
    let mut bad = batch.bad * d + if passed { 0.0 } else { 1.0 };
    match (passed, head.filter(|h| !h.is_empty())) {
        (true, Some(h)) => {
            let w: Option<f64> = tx
                .query_row("SELECT weight FROM queue_drop_weight WHERE repo = ?1 AND head = ?2", rusqlite::params![repo_name, h], |r| r.get(0))
                .optional()?;
            if let Some(w) = w {
                tx.execute("DELETE FROM queue_drop_weight WHERE repo = ?1 AND head = ?2", rusqlite::params![repo_name, h])?;
                seen -= w;
                bad -= w;
            }
        }
        (false, Some(h)) => {
            tx.execute(
                "INSERT INTO queue_drop_weight (repo, head, weight) VALUES (?1, ?2, 1.0)
                 ON CONFLICT(repo, head) DO UPDATE SET weight = weight + 1.0",
                rusqlite::params![repo_name, h],
            )?;
        }
        _ => {}
    }
    batch.seen = seen.max(0.0);
    batch.bad = bad.max(0.0);
    batch.size = batch_size_for(batch.seen, batch.bad, settings);
    save_batch_size_on(&tx, repo_name, batch)?;
    tx.commit()?;
    Ok(())
}

/// The batch sizing in force for a repo, as `mf queue --json` carries it. Pure read: no writes.
pub fn queue_stats(forge: &Forge, repo_name: &str) -> QueueStats {
    let (settings, batch) = match forge.repo(repo_name) {
        Ok(r) => {
            let settings = settings_of(&r);
            let batch = read_batch_size_for(forge, repo_name, &r, &settings).ok();
            (settings, batch)
        }
        Err(_) => (crate::repoconf::MergeQueueSettings::default(), None),
    };
    let (n, seen, bad) = match batch {
        Some(s) => (s.current.unwrap_or(s.size), s.seen, s.bad),
        None => (batch_size_for(20.0, 2.0, &settings), 20.0, 2.0),
    };
    QueueStats { n, p: p_of(seen, bad), seen, bad, settings }
}

/// The size a repo's batch is (or would be): what `mf queue` and the page show. A read only.
pub fn batch_size(forge: &Forge, repo: &str) -> usize {
    let (settings, batch) = match forge.repo(repo) {
        Ok(r) => {
            let settings = settings_of(&r);
            let batch = read_batch_size_for(forge, repo, &r, &settings).ok();
            (settings, batch)
        }
        Err(_) => (crate::repoconf::MergeQueueSettings::default(), None),
    };
    batch
        .map(|s| s.current.unwrap_or(s.size))
        .unwrap_or_else(|| batch_size_for(20.0, 2.0, &settings))
}

/// A batch ended: release its frozen size; the next batch uses the size the verdicts produced.
fn finish_batch_size(forge: &Forge, repo: &str, s: &mut BatchSize) -> Result<()> {
    if s.current.take().is_some() {
        save_batch_size(forge, repo, s)?;
    }
    Ok(())
}

/// Where an entry's candidate is kept, so its commit lives while it's tested.
fn cand_ref(e: &Entry) -> String {
    format!("refs/mf/queue/{}", e.id)
}

/// Sets (or deletes) one of the queue's private refs, logging a failure: for refs whose loss
/// costs nothing (a deleted candidate, a check). A candidate the queue tests uses
/// `swap_retrying` itself, so that a lost write fails the step (mf-erva).
fn set_ref(refs: &dyn Refs, name: &str, sha: Option<&str>) {
    if let Err(e) = swap_retrying(refs, name, sha) {
        eprintln!("mf merge queue: {name}: giving up: {e:#}");
    }
}

/// How many times a queue ref's write is tried before it fails (mf-erva).
const REF_TRIES: u32 = 3;

/// Writes one of the queue's refs, tried again (bounded, with a short pause) when git refuses,
/// say on a packed-refs.lock race with gc's pack-refs: a tested candidate with no ref may be
/// pruned before it lands (mf-erva). Each failure is logged; the last is returned.
fn swap_retrying(refs: &dyn Refs, name: &str, sha: Option<&str>) -> Result<()> {
    let mut tries = 0;
    loop {
        tries += 1;
        match refs.swap(name, sha, None, "mf merge queue: candidate") {
            Ok(()) => return Ok(()),
            Err(e) => {
                let what = sha.map_or("deleting it".to_string(), |s| format!("setting it to {}", &s[..12.min(s.len())]));
                eprintln!("mf merge queue: {name}: {what} failed (try {tries} of {REF_TRIES}): {e:#}");
                if tries >= REF_TRIES {
                    return Err(e.context(format!("{name}: {what} failed {REF_TRIES} times")));
                }
                std::thread::sleep(std::time::Duration::from_millis(50 * u64::from(tries)));
            }
        }
    }
}

/// One repo's queue as the queue page draws it (mf-jvr): the batch under test as one block (its
/// branches in order, each candidate, its run, and each job's state and time), a failed batch's
/// bisection (which half is tested, which branch is suspected), and the branches waiting for the
/// next batch. `entries` are the repo's open places rows in order; `notes` gives each candidate's
/// CI note, which the queue's answer reads once for all of them. Every branch says only its own
/// state (Alex, 2026-12-12: places 1-7 said they waited for "the test of the batch above it",
/// place 1 too, while place 8 was testing).
pub fn batch_block(repo: &str, entries: &[(String, String, usize, Entry)], notes: &std::collections::HashMap<String, CiNote>, size: usize) -> Value {
    // A candidate is an entry step 4 rebuilt (`rebased`); one still holding its head waits on.
    // Its ref, place, candidate, note, reason, and how often it was run again (mf-gdya review).
    type Cand<'a> = (&'a str, usize, &'a str, Option<&'a CiNote>, &'a str, u32);
    let mut cands: Vec<Cand> = vec![];
    let mut next = vec![];
    for (_, full, place, e) in entries {
        match e.sha.as_deref().filter(|_| e.state == "rebased") {
            Some(cand) => cands.push((full, *place, cand, notes.get(cand).filter(|n| n.sha == cand), &e.why, e.died)),
            None => next.push(json!({ "place": place, "ref": full })),
        }
    }
    let st = |k: usize| cands[k].3.map(|n| queue_status(n, cands[k].5));
    // The bisection step 5 runs, read back from what the candidates' notes say: everything up to
    // the highest pass is known, the first failure above it brackets the rest, and the middle of
    // that is being tested. A failure directly on a pass (or main) is step 3's to drop.
    let lo = (0..cands.len()).rev().find(|&k| st(k) == Some("pass")).map_or(0, |p| p + 1);
    // A failure below a run that errored on infrastructure, to run again, is no search yet (mf-gdya).
    let fail = (lo..cands.len()).find(|&k| matches!(st(k), Some("fail") | Some("error")) && !(k + 1..cands.len()).any(|j| st(j) == Some(INFRA)));
    let run = match fail {
        Some(f) if f > lo => Some(lo + (f - lo - 1) / 2),
        Some(_) => None,
        None => cands.len().checked_sub(1),
    };
    let mut branches = vec![];
    for (k, (full, place, cand, note, why, _)) in cands.iter().enumerate() {
        let jobs: Vec<Value> = note.map(|n| n.jobs.iter().map(|j| job_json(repo, n, j)).collect()).unwrap_or_default();
        let state = match st(k) {
            Some("pass") => "passed",
            Some("fail") | Some("error") => "failed",
            Some(INFRA) => "errored on infrastructure: run again",
            Some(s) => s,
            None if Some(k) == run => "testing",
            None => "in the batch",
        };
        branches.push(json!({
            "place": place,
            "ref": full,
            "candidate": cand,
            "ci": st(k),
            "warning_count": note.map(|n| n.warning_count()).unwrap_or(0),
            "run": note.map(|n| n.run),
            "state": state,
            "jobs": jobs,
            "why": why,
        }));
    }
    let testing = run.map(|k| {
        // Which part of what is unproven (lo..=fail) it is: the lower half, the upper, or the middle.
        let half = fail.filter(|f| *f > lo).map(|f| match (2 * k).cmp(&(lo + f)) {
            std::cmp::Ordering::Less => "lower",
            std::cmp::Ordering::Greater => "upper",
            std::cmp::Ordering::Equal => "middle",
        });
        json!({ "place": cands[k].1, "ref": cands[k].0, "candidate": cands[k].2, "half": half, "state": branches[k]["state"] })
    });
    // A failure directly on a pass (or main) needs no bisection: step 3 drops that branch.
    let bisect = fail.filter(|f| *f > lo).map(|f| {
        let from = if lo == 0 { json!({ "ref": MAIN }) } else { json!({ "place": cands[lo - 1].1, "ref": cands[lo - 1].0 }) };
        // Since when the failed run ended, when the note says.
        let since = cands[f].3.and_then(|n| {
            let end = rfc3339_time(&n.started)? + n.duration_s.unwrap_or(0) as i64;
            chrono::DateTime::from_timestamp(end, 0).map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        });
        json!({ "from": from, "to": { "place": cands[f].1, "ref": cands[f].0 }, "since": since })
    });
    let suspect = fail.map(|_| json!({ "place": cands[lo].1, "ref": cands[lo].0, "candidate": cands[lo].2 }));
    json!({ "batch": branches, "batch_size": size, "testing": testing, "bisect": bisect, "suspect": suspect, "next": next })
}

/// One job of a candidate's run for the queue page: its own state (a running job whose box hasn't
/// started is queued for room) and its times, waiting and running apart (mf-og6). The live box
/// start comes from the worker while the job runs; the note keeps it once it has ended.
fn job_json(repo: &str, note: &CiNote, j: &crate::base::JobResult) -> Value {
    let box_started = j.box_started.clone().or_else(|| crate::ci::job_box_started(repo, note.run, &j.job));
    // A job a drain holds says who paused CI and until when (mf-zo62), not "queued for room".
    let paused = crate::ci_drain::paused().map(|z| z.said);
    let there = j.on_github().and_then(|g| g.state.as_deref());
    let state = match j.status.as_str() {
        // On GitHub it waits for no box of mf's, and a drain holds none of it (mf-91te).
        "running" | "queued" if j.on_github().is_some() => match there {
            Some("waiting") => "waiting for GitHub",
            Some("running") => "running on GitHub",
            _ => "on GitHub",
        },
        "running" | "queued" if box_started.is_none() && paused.is_some() && (j.status == "running" || j.started.is_some()) => paused.as_deref().unwrap_or_default(),
        "pass" if !j.warnings.is_empty() => "passed with warnings",
        "pass" => "passed",
        "fail" | "error" => "failed",
        "running" if box_started.is_none() => "queued for room",
        "running" => "running",
        // Started, no box yet: it waits in the line for its turn (mf-8o9.2).
        "queued" if j.started.is_some() => "queued for room",
        "queued" => "queued",
        other => other,
    };
    json!({
        "job": j.job,
        "status": j.status,
        "warning_count": if j.status == "pass" { j.warnings.len() } else { 0 },
        "state": state,
        "summary": j.summary,
        "started": j.started,
        "box_started": box_started,
        "waited_s": j.waited_s,
        "ran_s": j.ran_s,
        "duration_s": j.duration_s,
        "run": j.run,
        "github": j.github,
    })
}

/// When the queue first saw a candidate's infrastructure error: the earliest first sighting of
/// its errored runs kept in `queue_failure_seen` (mf-gdya, mf-28z3 review M6).
fn infra_hold_since(c: &rusqlite::Connection, repo: &str, cand: &str) -> Result<Option<i64>> {
    let pat = format!("{cand}#infra-run-%");
    let at: Option<i64> = c.query_row("SELECT MIN(at) FROM queue_failure_seen WHERE repo = ?1 AND sha LIKE ?2", rusqlite::params![repo, pat], |r| r.get(0))?;
    Ok(at)
}

/// Adds `held_since` (RFC 3339) to a batch entry held by infrastructure errors: when the queue
/// first saw its candidate error, not when its latest run ended (mf-28z3 review M6).
pub fn attach_held_since(forge: &Forge, name: &str, block: &mut Value) {
    let Some(batch) = block["batch"].as_array_mut() else { return };
    if !batch.iter().any(|e| e["why"].as_str().is_some_and(|w| w.starts_with("held: errored on infrastructure"))) {
        return;
    }
    let c = match crate::store::open(&forge.root.dir) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mf queue: {name}: reading when a candidate was first seen errored: {e:#}");
            return;
        }
    };
    for e in batch {
        if !e["why"].as_str().is_some_and(|w| w.starts_with("held: errored on infrastructure")) {
            continue;
        }
        let Some(cand) = e["candidate"].as_str() else { continue };
        match infra_hold_since(&c, name, cand) {
            Ok(Some(at)) => {
                if let Some(t) = chrono::DateTime::from_timestamp(at, 0) {
                    e["held_since"] = json!(t.format("%Y-%m-%dT%H:%M:%SZ").to_string());
                }
            }
            Ok(None) => {}
            Err(e) => eprintln!("mf queue: {name}: reading when {cand} was first seen errored: {e:#}"),
        }
    }
}

/// Adds each job's usual duration (`usual_s`) to a batch block, when mf has one for the job.
pub fn attach_usual(block: &mut Value, usual: &std::collections::HashMap<String, u64>) {
    let Some(batch) = block["batch"].as_array_mut() else { return };
    for e in batch {
        let Some(jobs) = e["jobs"].as_array_mut() else { continue };
        for j in jobs {
            let Some(name) = j["job"].as_str() else { continue };
            if let Some(s) = usual.get(name) {
                j["usual_s"] = json!(s);
            }
        }
    }
}

/// One step of each repo's queue.
pub fn step(forge: &Forge) -> Result<()> {
    let _g = FILE.lock().unwrap();
    // A branch archived earlier whose cleanup failed (or was interrupted) is finished here.
    if let Err(e) = crate::archive::finish_pending_cleanups(forge) {
        eprintln!("mf queue: finishing archived branch cleanup: {e:#}");
    }
    let mut q = load(forge)?;
    let before = q.clone();
    let repos: Vec<String> = {
        let mut r: Vec<String> = q.iter().filter(|e| e.open()).map(|e| e.repo.clone()).collect();
        r.sort();
        r.dedup();
        r
    };
    for name in repos {
        // An owner paused it (mf-zy1d): nothing moves until they resume it.
        if pause::paused(&forge.root, &name).is_some() {
            continue;
        }
        let idx: Vec<usize> = q.iter().enumerate().filter(|(_, e)| e.open() && e.repo == name).map(|(i, _)| i).collect();
        let res = match forge.repo(&name) {
            Ok(repo) => {
                let refs = crate::refs::BareRefs::new(&repo);
                let ci = crate::ci_results::CiNotes::new(forge, &repo);
                step_repo(forge, &name, &refs, &ci, &mut q, &idx)
            }
            Err(x) => Err(anyhow::anyhow!("{x:?}")),
        };
        if let Err(e) = res
            && let Some(&i) = idx.first()
        {
                q[i].why = format!("{e:#}");
            }
    }
    let changed: Vec<&Entry> = q.iter().zip(before.iter()).filter(|(a, b)| a != b).map(|(a, _)| a).collect();
    if !changed.is_empty() {
        save_changed(forge, &changed)?;
    }
    Ok(())
}

/// The seam adapters one queue step (or drop) works through.
struct QueueSeams<'a> {
    refs: &'a dyn Refs,
    ci: &'a dyn CiResults,
    changes: &'a dyn ChangeRequests,
    approvals: &'a dyn Approvals,
}

/// Drops an entry and tells its branch's owner why (Alex, 2026-12-06: agents hear about their
/// CI): a drop said nothing, and a fix dropped at 03:14 sat unnoticed for five hours. The same
/// message channel as a CI result or a merge (mf-7b2.4), kind "queue_dropped".
fn drop_entry(forge: &Forge, name: &str, seams: &QueueSeams, repo: &Path, e: &mut Entry, judged: Option<&str>, why: String) {
    drop_with(forge, name, seams, repo, e, judged, why, serde_json::json!({}));
}

/// Drop `e`, telling its owner why, with `more` (a failed run's number and jobs) in the message.
#[allow(clippy::too_many_arguments)]
fn drop_with(forge: &Forge, name: &str, seams: &QueueSeams, repo: &Path, e: &mut Entry, judged: Option<&str>, why: String, more: serde_json::Value) {
    let refs = seams.refs;
    let changes = seams.changes;
    set_ref(refs, &cand_ref(e), None);
    e.state = "dropped".into();
    e.why = why.clone();
    // The drop is shown while the branch stays on the head that was judged (`drops`): a moved
    // head, or the candidate the branch was put on before a refused merge, is not the one first
    // queued, and a push since it was judged ends the drop. Without one, where the branch is.
    let sha = judged.map(str::to_string).or_else(|| refs.resolve(&e.git_ref).ok().flatten()).or_else(|| e.head.clone()).unwrap_or_default();
    if !sha.is_empty() {
        e.head = Some(sha.clone());
    }
    let mut body = serde_json::json!({ "why": why });
    if let (Some(b), Some(m)) = (body.as_object_mut(), more.as_object()) {
        b.extend(m.clone());
    }
    // The rows keep only the newest 50 finished entries, so a drop that matters after the branch is
    // gone has to be in the audit log (mf-em5). It names who queued it, the candidate that failed,
    // the run and failing jobs when there were any, and the branch head at the drop.
    let mut details = serde_json::json!({
        "ref": e.git_ref, "sha": sha, "candidate": e.sha, "why": why,
        "queued_by": e.by, "on_behalf_of_queued": e.on_behalf_of,
    });
    if let (Some(d), Some(m)) = (details.as_object_mut(), body.as_object()) {
        for (k, v) in m {
            if k != "why" && !d.contains_key(k) {
                d.insert(k.clone(), v.clone());
            }
        }
    }
    let who = Principal { user: "mf-queue".into(), role: Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
    forge.audit(repo, &who, "merge_queue_drop", details);
    // The change adapter tells the agent that queued it and its owner, not the token's user
    // (mf-wbi.1).
    let change = crate::change_requests::Change {
        repo: name.to_string(),
        git_ref: e.git_ref.clone(),
        sha: sha.clone(),
        actor: "mf-queue".into(),
        queued_by: Some(e.by.clone()),
    };
    if let Err(x) = changes.say(&change, &body.to_string()) {
        eprintln!("mf merge queue: saying {name}'s drop: {x:#}");
    }
    record_drop_with(forge, name, refs, e, &more);
}


/// A branch's author owns its batch's failure (mf-26o): mf drops the branch with the reason, and
/// the rest of the batch is retested without it, with no search. Its queuer or an owner may.
pub fn own(forge: &Forge, p: &Principal, repo: &str, branch: &str, why: &str) -> Result<Entry> {
    let _g = FILE.lock().unwrap();
    let full = if branch.starts_with("refs/") { branch.to_string() } else { format!("refs/heads/{branch}") };
    let mut q = load(forge)?;
    let Some(e) = q.iter_mut().find(|e| e.open() && e.repo == repo && e.git_ref == full) else { bail!("{branch} isn't in {repo}'s merge queue") };
    // Its queuer (often the reviewer), the branch's author (who was told of the failure), or an owner.
    let author = crate::store::branch_owner(&crate::store::open(&forge.root.dir)?, repo, &full)?;
    if e.by != p.actor() && author.as_deref() != Some(p.actor().as_str()) && p.role != Role::Owner {
        bail!("{branch} was queued by {} for {}: only they or an owner may own its failure", e.by, author.as_deref().unwrap_or("nobody known"));
    }
    let r = forge.repo(repo).map_err(|x| anyhow::anyhow!("{x:?}"))?;
    let why = why.trim();
    if why.is_empty() {
        bail!("say why the failure is this branch's (-m)");
    }
    let refs = crate::refs::BareRefs::new(&r);
    let ci = crate::ci_results::CiNotes::new(forge, &r);
    let changes = crate::change_requests::MfChangeRequests::new(&forge.root, repo, &r);
    let approvals = crate::approvals::MfApprovals::new(&forge.root);
    let seams = QueueSeams { refs: &refs, ci: &ci, changes: &changes, approvals: &approvals };
    let head = refs.resolve(&e.git_ref)?.or(e.head.clone()).unwrap_or_default();
    // An entry still waiting its turn was in no run: taking it out is no failure (mf-bpnl).
    let waiting = e.state == "queued";
    let said = if waiting { format!("taken out of the queue by {}: {why}", p.actor()) } else { format!("its author owned the batch's failure: {why}") };
    drop_with(forge, repo, &seams, &r, e, e.head.clone().as_deref(), said, json!({ "by": p.actor() }));
    if !waiting {
        // Owned is named: the branches sharing its files hear of it (mf-gey1).
        let how = json!({ "how": "owned", "reason": why, "read": format!("mf status {}", e.git_ref.trim_start_matches("refs/heads/")) });
        crate::wake::queue_failed_nearby(&forge.root, repo, &e.git_ref, &head, how);
    }
    let e = e.clone();
    save_changed(forge, &[&e])?;
    crate::base::mark_queue_dirty(&forge.root.dir, repo);
    Ok(e)
}

/// Withdraw a queue intent, not a failure. Keep the retired candidate's base in the row so
/// the worker keeps the later candidates in stack order as it rebuilds them without this one.
pub(crate) fn unqueue(forge: &Forge, p: &Principal, repo: &str, branch: &str, why: &str) -> crate::base::Result<Value> {
    use crate::base::Error;
    let why = why.trim();
    if why.is_empty() {
        return Err(Error::BadRequest("unqueue needs a reason (-m)".into()));
    }
    if branch.starts_with("refs/") && !branch.starts_with("refs/heads/") {
        return Err(Error::BadRequest("ref must name a branch".into()));
    }
    let full = git::branch_ref(branch).map_err(|e| Error::BadRequest(e.to_string()))?;
    let _queue = FILE.lock().unwrap();
    // A direct merge takes Forge.write, while the queue worker takes FILE first.
    let _write = forge.write.lock().unwrap();
    let dir = forge.repo(repo)?;
    let refs = crate::refs::BareRefs::new(&dir);
    let q = load(forge)?;
    let latest = q.iter().filter(|e| e.repo == repo && e.git_ref == full).max_by_key(|e| e.id);
    let entry = latest.filter(|e| e.open());
    let c = db(forge)?;
    let tx = crate::store::write_tx(&c).map_err(anyhow::Error::from)?;
    let pending = pending_for(&tx, repo, &full).map_err(anyhow::Error::from)?;
    let too_late = |why: &str| Error::Refused(json!({ "error": format!("cannot unqueue {branch}: {why}"), "ref": full }));
    if entry.is_none() && pending.is_none() {
        let why = if latest.is_some_and(|e| e.state == "merged") { "the queue entry already merged" } else { "no active queue entry or pending request remains" };
        return Err(too_late(why));
    }
    // Main can have moved before a finished queue row was saved (e.g. a restart after landing).
    // Check the recorded head too, including a squash merged directly and archived by a merge.
    let main = refs.resolve(MAIN)?;
    let head = entry.and_then(|e| e.approved.as_deref().or(e.head.as_deref()).or(e.sha.as_deref())).or_else(|| pending.as_ref().map(|w| w.sha.as_str()));
    let candidate = entry.filter(|e| e.state == "rebased").and_then(|e| e.sha.as_deref());
    for sha in [head, candidate].into_iter().flatten() {
        if let Some(main) = &main
            && refs.resolve(sha)?.is_some()
            && git::is_ancestor(&dir, sha, main)?
        {
            return Err(too_late("the queued change already landed"));
        }
        if let Some(archived) = crate::archive::archive_ref(&full, sha)
            && refs.resolve(&archived)?.as_deref() == Some(sha)
        {
            return Err(too_late("the queued change already merged"));
        }
    }
    let remove = || -> rusqlite::Result<()> {
        if let Some(e) = entry {
            tx.execute("UPDATE merge_queue SET state = 'unqueued', why = ?1 WHERE id = ?2", rusqlite::params![format!("unqueued by {}: {why}", p.actor()), e.id])?;
            // The worker skips empty queues. Release the frozen size here without recording a
            // verdict or changing what the next batch learned from earlier verdicts.
            tx.execute(
                "UPDATE queue_batch_size SET current = NULL WHERE repo = ?1 AND current IS NOT NULL
                 AND NOT EXISTS (SELECT 1 FROM merge_queue WHERE repo = ?1 AND state IN ('queued', 'rebased'))",
                [repo],
            )?;
        }
        tx.execute("DELETE FROM when_green WHERE repo = ?1 AND git_ref = ?2", rusqlite::params![repo, full])?;
        clear_when_green_unreadable(&tx, repo, &full)
    };
    remove().map_err(anyhow::Error::from)?;
    // Approved, green and unqueued is what the merge-ready sweep announces with "queue it": a head
    // someone just held back counts as already told. A new head is announced as usual.
    if let Some(tip) = refs.resolve(&full)? {
        crate::store::mark_merge_ready_seen(&tx, repo, &full, &tip, chrono::Utc::now().timestamp())?;
    }
    tx.commit().map_err(anyhow::Error::from)?;
    if let Some(e) = entry {
        set_ref(&refs, &cand_ref(e), None);
    }
    let mut details = json!({ "ref": full, "why": why, "removed_entry": entry.is_some(), "cancelled_when_green": pending.is_some(), "sha": head, "candidate": candidate });
    forge.audit(&dir, p, "merge_queue_unqueue", details.clone());
    details["by"] = json!(p.actor());
    crate::base::mark_queue_dirty(&forge.root.dir, repo);
    Ok(details)
}

/// One candidate a repo's queue dropped in its current streak, as the stuck alert names it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct DropRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run: Option<u64>,
    #[serde(rename = "ref")]
    git_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    candidate: Option<String>,
}

/// A repo's current run of drops whose failures share one line (mf-7iv): kept in mf.db so a
/// restart continues the streak, and its `told` flag keeps the alert to one per streak.
struct Streak {
    /// The failure line normalised, for comparing one drop with the last.
    line: String,
    /// The first drop's line as it read, for whoever the alert reaches.
    sample: String,
    count: i64,
    drops: Vec<DropRecord>,
    /// main when the streak began: any merge moves it, which ends the streak.
    base: String,
    told: bool,
}

/// The first line of the first job that failed, which is the failure's own summary of why.
fn first_failure_line(more: &serde_json::Value) -> Option<String> {
    let jobs = more.get("jobs")?.as_array()?;
    jobs.iter().filter(|j| matches!(j["status"].as_str(), Some("fail" | "error"))).find_map(|j| {
        let summary = j["summary"].as_str()?.trim();
        summary.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_string)
    })
}

fn trim_edges(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';' | '"' | '\'' | '`'))
}

fn is_hex(s: &str) -> bool {
    s.len() >= 7 && s.chars().all(|c| c.is_ascii_hexdigit()) && (s.len() == 40 || s.chars().any(|c| c.is_ascii_digit()))
}

fn is_time(s: &str) -> bool {
    let allowed_date = |c: char| c.is_ascii_digit() || matches!(c, '-' | ':' | 'T' | '.' | 'Z' | '+');
    let date = s.len() >= 10 && s.as_bytes()[..4].iter().all(u8::is_ascii_digit) && s.as_bytes()[4] == b'-';
    let clock = s.len() >= 4 && s.contains(':') && s.chars().all(allowed_date);
    let duration = ["ms", "s", "m", "h", "d"].iter().any(|unit| {
        s.strip_suffix(unit).is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit() || c == '.'))
    });
    (date && s.chars().all(allowed_date)) || clock || duration
}

/// A path part that carries an id: two or more digits together, or six hex digits or more. A
/// temp file named after a run or a commit then reads the same each time.
fn part_has_id(part: &str) -> bool {
    let (mut digits, mut hex) = (0usize, 0usize);
    for c in part.chars() {
        if c.is_ascii_digit() {
            digits += 1;
        } else {
            if digits >= 2 {
                return true;
            }
            digits = 0;
        }
        if c.is_ascii_hexdigit() {
            hex += 1;
        } else {
            if hex >= 6 {
                return true;
            }
            hex = 0;
        }
    }
    digits >= 2 || hex >= 6
}

fn replace_digit_runs(s: &str, with: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            while chars.peek().is_some_and(char::is_ascii_digit) {
                chars.next();
            }
            out.push_str(with);
        } else {
            out.push(c);
        }
    }
    out
}

/// `run 3094`, `run=3094`, `(run 3094)` and the like: the number after the word run is not the
/// failure's identity, so it must not split a streak.
fn replace_run_digits(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let run = i + 3 <= chars.len() && chars[i..i + 3].iter().collect::<String>().eq_ignore_ascii_case("run");
        let before_ok = i == 0 || !chars[i - 1].is_ascii_alphanumeric();
        let after_ok = i + 3 >= chars.len() || !chars[i + 3].is_ascii_alphabetic();
        if run && before_ok && after_ok {
            out.push_str(&chars[i..i + 3].iter().collect::<String>());
            i += 3;
            while i < chars.len() && matches!(chars[i], '=' | ':' | '#' | '-') {
                out.push(chars[i]);
                i += 1;
            }
            if i < chars.len() && chars[i].is_ascii_digit() {
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                out.push_str("<n>");
            }
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn normalize_path(s: &str) -> String {
    s.split('/').map(|part| if part_has_id(part) { "<id>" } else { part }).collect::<Vec<_>>().join("/")
}

fn is_run_word(s: &str) -> bool {
    s.trim_matches(|c: char| !c.is_ascii_alphanumeric()).eq_ignore_ascii_case("run")
}

/// A failure line without the parts that change from one run to the next: run numbers, commit
/// shas, times, and path parts that carry ids (mf-7iv: wicket's queue dropped every candidate for
/// ten hours on the same packing error, and the runs and shas made each drop look new).
fn normalize_line(line: &str) -> String {
    let mut out = vec![];
    let (mut after_run, mut after_sha) = (false, false);
    for raw in line.split_whitespace() {
        let mut tok = raw.to_string();
        if after_run {
            tok = replace_digit_runs(&tok, "<n>");
        }
        tok = replace_run_digits(&tok);
        let core = trim_edges(&tok);
        // After the word sha (or commit) any hex is one, even with no digit or a trailing "d" that
        // reads as a duration (mf-23nd: such a random sha split a streak).
        if after_sha && core.len() >= 7 && core.chars().all(|c| c.is_ascii_hexdigit()) {
            tok = "<sha>".into();
        } else if is_time(core) {
            tok = "<time>".into();
        } else if is_hex(core) {
            tok = "<sha>".into();
        } else if core.contains('/') {
            let path = normalize_path(core);
            if path != core {
                tok = path;
            }
        }
        after_run = is_run_word(&tok);
        after_sha = matches!(trim_edges(&tok).trim_end_matches(':').to_ascii_lowercase().as_str(), "sha" | "commit");
        out.push(tok);
    }
    out.join(" ")
}

fn load_streak(c: &rusqlite::Connection, repo: &str) -> Option<Streak> {
    let row: Option<(String, String, i64, String, String, i64)> = c
        .query_row("SELECT line, sample, count, drops, base, told FROM queue_streak WHERE repo = ?1", [repo], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })
        .optional()
        .ok()?;
    let (line, sample, count, drops, base, told) = row?;
    Some(Streak { line, sample, count, drops: serde_json::from_str(&drops).ok()?, base, told: told != 0 })
}

fn save_streak(c: &rusqlite::Connection, repo: &str, s: &Streak) -> Result<()> {
    c.execute(
        "INSERT INTO queue_streak (repo, line, sample, count, drops, base, told) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(repo) DO UPDATE SET line = excluded.line, sample = excluded.sample, count = excluded.count,
         drops = excluded.drops, base = excluded.base, told = excluded.told",
        rusqlite::params![repo, s.line, s.sample, s.count, serde_json::to_string(&s.drops)?, s.base, s.told as i64],
    )?;
    Ok(())
}

/// main may have merged a candidate, which ends the streak: clear it now rather than waiting for
/// the next drop to notice the base moved.
fn clear_streak(forge: &Forge, repo: &str) {
    if let Ok(c) = db(forge) {
        let _ = c.execute("DELETE FROM queue_streak WHERE repo = ?1", [repo]);
    }
}

/// Count one drop toward its repo's streak (mf-7iv). A drop with no failure summary, a different
/// line, or one after main moved starts or ends a streak; the third in a row is told once.
#[cfg(test)]
fn record_drop(forge: &Forge, name: &str, repo: &Path, e: &Entry, more: &serde_json::Value) {
    let refs = crate::refs::BareRefs::new(repo);
    record_drop_with(forge, name, &refs, e, more);
}

fn record_drop_with(forge: &Forge, name: &str, refs: &dyn Refs, e: &Entry, more: &serde_json::Value) {
    let Ok(c) = db(forge) else { return };
    let old = load_streak(&c, name);
    // A loaded box can fail to read main (mf-7y6): that is no evidence main moved, so a streak
    // already running keeps its base instead of starting again at one. If its first drop could not
    // read main either, its base is empty; the first readable main then sets the base without
    // splitting the streak (a later unreadable read must not have made that look like a move).
    let base = match refs.resolve(MAIN) {
        Ok(Some(m)) => m,
        Ok(None) => old.as_ref().map(|s| s.base.clone()).unwrap_or_default(),
        Err(x) => {
            eprintln!("mf merge queue: reading {name}'s main after a drop: {x:#}; keeping its streak");
            old.as_ref().map(|s| s.base.clone()).unwrap_or_default()
        }
    };
    let Some(sample) = first_failure_line(more) else {
        let _ = c.execute("DELETE FROM queue_streak WHERE repo = ?1", [name]);
        return;
    };
    let line = normalize_line(&sample);
    let old = old.filter(|s| s.line == line && (s.base == base || s.base.is_empty()));
    let mut s = old.unwrap_or(Streak { line, sample, count: 0, drops: vec![], base: base.clone(), told: false });
    if s.base.is_empty() {
        s.base = base;
    }
    s.count += 1;
    s.drops.push(DropRecord {
        run: more.get("run").and_then(|v| v.as_u64()),
        git_ref: e.git_ref.clone(),
        candidate: more.get("candidate").and_then(|v| v.as_str()).map(str::to_string).or_else(|| e.sha.clone()),
    });
    let tell = s.count >= 3 && !s.told;
    if tell {
        s.told = true;
    }
    if let Err(x) = save_streak(&c, name, &s) {
        eprintln!("mf merge queue: keeping {name}'s drop streak: {x:#}");
        return;
    }
    if tell {
        tell_queue_stuck(forge, name, &s);
    }
}

/// Tell the owner (notify.toml) and the repo's main_watchers that one repo's queue keeps dropping
/// candidates on the same line, naming the line, the runs and the candidates.
fn tell_queue_stuck(forge: &Forge, name: &str, s: &Streak) {
    let runs: Vec<u64> = s.drops.iter().filter_map(|d| d.run).collect();
    let candidates: Vec<serde_json::Value> = s.drops.iter().map(|d| serde_json::json!({ "ref": d.git_ref, "candidate": d.candidate })).collect();
    let drop = format!("{} candidates dropped in a row on the same failure line; the cause is probably not the candidates' own", s.count);
    let details = serde_json::json!({ "line": s.sample, "drops": s.count, "runs": runs, "candidates": candidates });
    crate::wake::queue_stuck(&forge.root, name, &drop, details);
    let listed = s
        .drops
        .iter()
        .map(|d| format!("{} ({})", d.git_ref.trim_start_matches("refs/heads/"), d.candidate.as_deref().map(|c| &c[..12.min(c.len())]).unwrap_or("?")))
        .collect::<Vec<_>>()
        .join(", ");
    let runs = s.drops.iter().filter_map(|d| d.run).map(|r| r.to_string()).collect::<Vec<_>>().join(", ");
    crate::notify::send(
        &forge.root,
        crate::notify::Event {
            kind: "queue_stuck",
            repo: name,
            git_ref: MAIN,
            issue: None,
            message: format!("Queue stuck: {name}'s merge queue dropped {} candidates in a row on the same failure line, so the cause is probably not the candidates' own.
{}
runs: {runs}
dropped: {listed}
", s.count, s.sample),
        },
    );
}

/// Why a candidate's run didn't pass, so whoever gets the drop can read the log at once (Wicket,
/// 2026-12-06: two drops whose runs no one could find): the run, each job that didn't pass with
/// what it said, and the command for the log. Also the fields for the queue_dropped message.
fn failed_run(cand: &str, n: Option<&crate::base::CiNote>) -> (String, serde_json::Value) {
    let Some(n) = n else { return (format!("CI didn't pass for its candidate {}", &cand[..12]), serde_json::json!({})) };
    let cut = |s: &str| if s.chars().count() > 160 { format!("{}…", s.chars().take(160).collect::<String>()) } else { s.to_string() };
    let bad: Vec<&crate::base::JobResult> = n.jobs.iter().filter(|j| !matches!(j.status.as_str(), "pass" | "skipped")).collect();
    let said = bad.iter().map(|j| format!("{} {}: {}", j.job, j.status, cut(j.summary.as_deref().unwrap_or("")))).collect::<Vec<_>>().join("; ");
    let why = format!("CI didn't pass for its candidate {}, run {} ({said}); mf ci log {}", &cand[..12], n.run, n.run);
    let jobs: Vec<serde_json::Value> = bad.iter().map(|j| serde_json::json!({ "job": j.job, "status": j.status, "summary": j.summary })).collect();
    (why, serde_json::json!({ "run": n.run, "candidate": cand, "jobs": jobs, "log": format!("mf ci log {}", n.run) }))
}

/// Whether a run's every failing job failed on mf's own setup, not on the job (mf-cgr): a candidate
/// whose run failed only that way says nothing about the candidate, so the queue tests it again
/// rather than dropping it.
///
/// Infrastructure is wider than mf's setup (mf-wbi.1, mf-gdya): a job whose box never started says
/// nothing about the candidate either. mf-gdya review: but only what the job's note says was the
/// infrastructure's (`JobResult::infra`), never any error: a missing LFS object, a box cut off
/// REQUEUE_MAX times or a run that kept stopping the server is the branch's own.
fn mf_setup_only(n: &crate::base::CiNote) -> bool {
    infra_of(n).is_some()
}

/// How a run that didn't pass errored on infrastructure (mf-gdya review), when every job of it that
/// didn't pass did.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Infra {
    /// No code of the branch's ran: mf's own setup, or boxes that never started. Run again for as
    /// long as it errors: the branch can't cause it.
    NotStarted,
    /// A box (and its retry) died after the job had started, which the branch may have done itself
    /// (killing its bootstrap, a fork bomb): run again only `INFRA_BACKOFF_S` times, then a failure.
    Started,
}

fn infra_of(n: &crate::base::CiNote) -> Option<Infra> {
    let bad: Vec<&crate::base::JobResult> = n.jobs.iter().filter(|j| !matches!(j.status.as_str(), "pass" | "skipped")).collect();
    if bad.is_empty() {
        return None;
    }
    let mut kind = Infra::NotStarted;
    for j in bad {
        match j.infra.as_deref() {
            _ if j.mf_setup == Some(true) => {}
            Some("not-started") => {}
            Some(_) => kind = Infra::Started,
            // A note from before the field (runs 9130, 9136, 9239): its never-started words.
            None if j.status == "error" && legacy_not_started(j.summary.as_deref().unwrap_or("")) => {}
            None => return None,
        }
    }
    Some(kind)
}

/// Whether an errored job's summary, from a note written before `JobResult::infra`, says its box
/// never started (mf-gdya review): its spawn failed or timed out, or it never fetched its payload.
/// Read as causes reads it (`ci_causes::legacy_kind`): one classifier for both.
fn legacy_not_started(s: &str) -> bool {
    use crate::ci_causes::{NEVER_STARTED, NO_ROOM, SETUP, START_TIMEOUT};
    matches!(crate::ci_causes::legacy_kind("error", s), SETUP | NEVER_STARTED | START_TIMEOUT | NO_ROOM)
}

/// Queues a run of `e`'s candidate for CI, once: a candidate already in the spool isn't spooled
/// again (the queue steps every few seconds).
fn spool_candidate(forge: &Forge, e: &Entry) -> Result<()> {
    let cand = e.sha.clone().unwrap_or_default();
    let c = crate::store::open(&forge.root.dir)?;
    if crate::store::spool_holds(&c, &e.repo, &cand)? {
        return Ok(());
    }
    let job = crate::hooks::Job { repo: e.repo.clone(), git_ref: e.git_ref.clone(), sha: cand, pushed_by: "mf-queue".into(), on_behalf_of: None, scheduled: vec![], candidate: Some(cand_ref(e)) };
    crate::hooks::spool_job(&forge.root.dir, &job)
}

/// How long a candidate's run may say "queued" or "running" with nothing behind it before the
/// queue spools it again (mf-kf7v).
pub(crate) const ORPHANED_AFTER: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Spools again each candidate whose run has said "queued" or "running" for ORPHANED_AFTER with
/// no spool row, no run of this process's in flight, and no other live worker named on it
/// (mf-kf7v, 2026-12-21: wicket's batch waited hours on run 7736, whose jobs no restart picked up
/// again). A new run of it keeps the jobs that passed.
fn respool_orphans(forge: &Forge, name: &str, ci: &dyn CiResults, q: &[Entry], stack: &[usize], st: &[Option<String>]) -> Result<()> {
    let pending: Vec<(usize, String)> = stack.iter().enumerate().filter(|(k, _)| matches!(st[*k].as_deref(), Some("queued") | Some("running"))).filter_map(|(_, &i)| q[i].sha.clone().map(|s| (i, s))).collect();
    if pending.is_empty() {
        return Ok(());
    }
    let c = crate::store::open(&forge.root.dir)?;
    // Unknown live workers are no evidence that none runs it: respool nothing this step.
    let alive = crate::ci_workers::workers_now(forge).map(|(a, _)| a)?;
    let me = crate::ci_spawn::me();
    for (i, cand) in pending {
        // One candidate that can't be looked at or spooled doesn't hold the others (or the step).
        let one = || -> Result<()> {
            let Some(n) = ci.result(&cand)? else { return Ok(()) };
            let since = chrono::DateTime::parse_from_rfc3339(&n.started).map(|t| chrono::Utc::now().signed_duration_since(t));
            if !since.is_ok_and(|d| d > chrono::Duration::from_std(ORPHANED_AFTER).unwrap_or_default()) {
                return Ok(());
            }
            if crate::store::spool_holds(&c, name, &cand)? || crate::ci_drain::in_flight_now(name, &cand) {
                return Ok(());
            }
            // Another live worker's run is its own to finish.
            if n.worker.as_deref().is_some_and(|w| w != me && alive.iter().any(|a| a == w)) {
                return Ok(());
            }
            eprintln!("mf merge queue: {name}: candidate {} of {} has said {} since {} (run {}) with no run in flight or spooled: spooling it again (mf-kf7v)", &cand[..12.min(cand.len())], q[i].git_ref, n.status, n.started, n.run);
            spool_candidate(forge, &q[i])
        };
        if let Err(e) = one() {
            eprintln!("mf merge queue: {name}: candidate {}: checking whether its run is orphaned: {e:#}", &cand[..12.min(cand.len())]);
        }
    }
    Ok(())
}

/// Whether a run that started at `started` began before `added` (both RFC 3339); unknown is no.
fn started_before(started: &str, added: &str) -> bool {
    match (chrono::DateTime::parse_from_rfc3339(started), chrono::DateTime::parse_from_rfc3339(added)) {
        (Ok(s), Ok(a)) => s < a,
        _ => false,
    }
}

fn step_repo(forge: &Forge, name: &str, refs: &dyn Refs, ci: &dyn CiResults, q: &mut [Entry], idx: &[usize]) -> Result<()> {
    let repo = forge.repo(name).map_err(|x| anyhow::anyhow!("{x:?}"))?;
    let changes = crate::change_requests::MfChangeRequests::new(&forge.root, name, &repo);
    let approvals = crate::approvals::MfApprovals::new(&forge.root);
    let seams = QueueSeams { refs, ci, changes: &changes, approvals: &approvals };
    step_repo_with(forge, name, &seams, q, idx)
}

/// A candidate's CI as the queue counts it. A failure from a run that started before the entry
/// was queued is no verdict on it (mf-hss, 2026-12-06: a branch requeued after its run died of an
/// infrastructure fault, on a main that hadn't moved, got the same candidate and was dropped
/// again at once): it is run again, as if it had none.
///
/// A run that errored on infrastructure (every job that didn't pass errored or failed on mf's own
/// setup: `mf_setup_only`) is `INFRA` (mf-gdya): no verdict on its candidate, which is run again as
/// itself, never searched or dropped for it.
///
/// `died`: how many times its entry's candidate was run again for a box that died after its job
/// started, which bounds such a run (`Infra::Started`).
fn ci_status_of(ci: &dyn CiResults, sha: &str, added: &str, died: u32) -> Result<Option<String>> {
    let n = ci.result(sha)?;
    Ok(n.filter(|n| n.sha == sha).filter(|n| n.status != "superseded").filter(|n| !(matches!(n.status.as_str(), "fail" | "error") && started_before(&n.started, added))).map(|n| queue_status(&n, died).to_string()))
}

/// A candidate whose run errored on infrastructure, as the queue counts it (mf-gdya).
pub(crate) const INFRA: &str = "infra";

/// A candidate's run's status as the queue counts it: its note's, but `INFRA` for a run that
/// errored on infrastructure (mf-gdya). A real failure beside an error is a failure. A run whose box
/// died after starting is `INFRA` only while its candidate was run again fewer than
/// `INFRA_BACKOFF_S` times (`died`, counted apart from not-started runs): after that it is the failure it may be (mf-gdya review),
/// searched for in a batch and dropped alone.
fn queue_status(n: &CiNote, died: u32) -> &str {
    if !matches!(n.status.as_str(), "fail" | "error") {
        return n.status.as_str();
    }
    match infra_of(n) {
        Some(Infra::NotStarted) => INFRA,
        Some(Infra::Started) if (died as usize) < INFRA_BACKOFF_S.len() => INFRA,
        _ => n.status.as_str(),
    }
}

/// The waits before an errored candidate's first, second and third run again (mf-gdya, coordinator
/// 2026-12-23): a gateway blip has time to clear. After those, every `infra_retry_s` (.mf/config.toml).
const INFRA_BACKOFF_S: [u64; 3] = [60, 180, 540];

/// How often a candidate that errored on infrastructure more than `INFRA_BACKOFF_S` times is run
/// again, unless .mf/config.toml says `infra_retry_s` (mf-gdya): it is never dropped or searched for
/// it, and never waits on a person.
pub(crate) const INFRA_RETRY_S: u64 = 900;

/// An entry whose candidate's run errored on infrastructure (mf-gdya: run 9130's gateway spawn timed
/// out and the batch was searched): run again as the same candidate, after INFRA_BACKOFF_S and then
/// every infra_retry_s, never searched or dropped for it. Its reason says what it waits for. The
/// first run again tells the queuer and the owner (`queue_requeued`).
fn retry_infra(forge: &Forge, name: &str, ci: &dyn CiResults, repo: &Path, e: &mut Entry) -> Result<()> {
    let Some(cand) = e.sha.clone() else { return Ok(()) };
    let Some(n) = ci.result(&cand)?.filter(|n| n.sha == cand) else { return Ok(()) };
    let (_, more) = failed_run(&cand, Some(&n));
    let said = infra_said(&n);
    let c = crate::store::open(&forge.root.dir)?;
    let tries = INFRA_BACKOFF_S.len() as u32;
    if crate::store::spool_holds(&c, name, &cand)? || crate::ci_drain::in_flight_now(name, &cand) {
        e.why = format!("its run errored on infrastructure (run {}: {said}); run again, {} of {tries}: waiting for a CI slot", n.run, e.retests.max(1));
        return Ok(());
    }
    let now = chrono::Utc::now().timestamp();
    // When the queue first saw this run errored, kept in mf.db so a restart doesn't wait again.
    let (_, seen) = crate::store::queue_failure_seen(&c, name, &format!("{cand}#infra-run-{}", n.run), now)?;
    let every = crate::repoconf::RepoConfig::load_or_default(repo).infra_retry_s.unwrap_or(INFRA_RETRY_S).max(1);
    let wait = INFRA_BACKOFF_S.get(e.retests as usize).copied().unwrap_or(every);
    let at = seen + wait as i64;
    let errored = e.retests + 1;
    if now < at {
        let when = chrono::DateTime::from_timestamp(at, 0).map(|t| t.format("%H:%M UTC").to_string()).unwrap_or_default();
        e.why = if e.retests < tries {
            format!("its run errored on infrastructure (run {}: {said}); not searched or dropped for that: run again at {when}, {} of {tries}", n.run, e.retests + 1)
        } else {
            format!("held: errored on infrastructure {errored} times (last run {}: {said}); next try at {when}, or on main moving, or an owner's `mf queue release --rerun -m <why>`", n.run)
        };
        return Ok(());
    }
    e.retests += 1;
    if matches!(infra_of(&n), Some(Infra::Started)) {
        e.died += 1;
    }
    spool_candidate(forge, e)?;
    e.why = if e.retests <= tries {
        format!("its run errored on infrastructure (run {}: {said}); not searched or dropped for that: run again, {} of {tries}", n.run, e.retests)
    } else {
        format!("held: errored on infrastructure {errored} times (last run {}: {said}); run again now, every {} min while it errors", n.run, every.div_ceil(60))
    };
    if e.retests == 1 {
        // Said once to the queuer and the owner: it is requeued by itself, nothing to do yet.
        let sha = e.head.clone().or(e.sha.clone()).unwrap_or_default();
        let mut body = more;
        body["why"] = json!(e.why);
        body["requeued"] = json!(true);
        crate::wake::queue_notice(&forge.root, "queue_requeued", name, &e.git_ref, &sha, &e.by, body);
    }
    Ok(())
}

/// What an errored run's failing jobs say, short (mf-gdya).
fn infra_said(n: &CiNote) -> String {
    let cut = |s: &str| if s.chars().count() > 160 { format!("{}…", s.chars().take(160).collect::<String>()) } else { s.to_string() };
    n.jobs.iter().filter(|j| !matches!(j.status.as_str(), "pass" | "skipped")).map(|j| format!("{} {}: {}", j.job, j.status, cut(j.summary.as_deref().unwrap_or("")))).collect::<Vec<_>>().join("; ")
}

/// Loads the batch size, keeping one whose candidates a restart left in flight.
fn start_batch(
    forge: &Forge,
    name: &str,
    repo: &Path,
    q: &[Entry],
    idx: &[usize],
    settings: &crate::repoconf::MergeQueueSettings,
) -> Result<BatchSize> {
    let mut batch = load_batch_size_for(forge, name, repo, settings)?;
    if batch.current.is_none() && idx.iter().any(|&i| q[i].open() && q[i].state == "rebased") {
        batch.current = Some(batch.size);
        save_batch_size(forge, name, &batch)?;
    }
    Ok(batch)
}

/// The batch as it stands: from the front, the entries whose candidates stack on main and on each
/// other, with what CI said of each. Drops entries whose branch is gone or already on main.
fn standing_chain(
    forge: &Forge,
    name: &str,
    seams: &QueueSeams,
    repo: &Path,
    q: &mut [Entry],
    idx: &[usize],
    main: Option<&str>,
) -> Result<Vec<(usize, String, Option<String>)>> {
    let refs = seams.refs;
    let mut chain: Vec<(usize, String, Option<String>)> = vec![];
    let mut below = main.map(str::to_string);
    let mut heads: Vec<(String, String)> = vec![];
    for &i in idx {
        let e = &mut q[i];
        if !e.open() {
            continue;
        }
        let Some(head) = refs.resolve(&e.git_ref)? else {
            drop_entry(forge, name, seams, repo, e, None, "the branch is gone".into());
            continue;
        };
        if let Some(m) = main
            && git::is_ancestor(repo, &head, m)?
        {
            set_ref(refs, &cand_ref(e), None);
            e.state = "merged".into();
            e.why = "already on main".into();
            continue;
        }
        let stacked = e.state == "rebased" && e.head.as_deref() == Some(head.as_str()) && e.base.is_some() && e.base == below;
        let Some(cand) = e.sha.clone().filter(|_| stacked) else {
            // Held by one below (mf-l8hc): no candidate of its own, and no end to the chain.
            if e.state == "queued" && held_by(repo, &head, &heads).is_some() {
                continue;
            }
            break;
        };
        heads.push((head, e.git_ref.clone()));
        chain.push((i, cand.clone(), ci_status_of(seams.ci, &cand, &e.added, e.died)?));
        below = Some(cand);
    }
    Ok(chain)
}

/// A pass covers everything below it (it holds them): merges the front up to the highest pass.
/// Returns how many merged, updating `main`.
#[allow(clippy::too_many_arguments)]
fn merge_passing_batch(
    forge: &Forge,
    name: &str,
    seams: &QueueSeams,
    repo: &Path,
    q: &mut [Entry],
    chain: &[(usize, String, Option<String>)],
    top: usize,
    main: &mut Option<String>,
    batch: &mut BatchSize,
    settings: &crate::repoconf::MergeQueueSettings,
) -> Result<usize> {
    let (refs, ci, changes, approvals) = (seams.refs, seams.ci, seams.changes, seams.approvals);
    // Look at every entry the covering pass would merge BEFORE the first merge (mf-bi3l): if one
    // is blocked by a counting reviewer's changes or unreadable reviews, only entries below it
    // with a pass of their own can merge; the covering pass may have passed only because of the
    // blocked entry. Unreadable reviews wait, never merge or drop on a guess.
    let mut blocked = None;
    for (k, (i, _, _)) in chain[..=top].iter().enumerate() {
        let e = &q[*i];
        let head = refs.resolve(&e.git_ref)?.unwrap_or_default();
        match queued_changes(forge, repo, e, &head) {
            Ok((_, None)) => {}
            Ok((_, Some((by, said)))) => {
                blocked = Some((k, Some((by, said)), None));
                break;
            }
            Err(x) => {
                blocked = Some((k, None, Some(x)));
                break;
            }
        }
    }
    let limit = match &blocked {
        Some((b, _, _)) => (0..*b).rev().find(|&k| chain[k].2.as_deref() == Some("pass")),
        None => Some(top),
    };
    if let Some((b, change, err)) = blocked {
        let e = &mut q[chain[b].0];
        if let Some((by, said)) = change {
            let head = refs.resolve(&e.git_ref)?.unwrap_or_default();
            let why = changes_dropped_why(&head, &by, &said);
            drop_with(forge, name, seams, repo, e, Some(&head), why, json!({ "reviewer": by }));
        } else if let Some(x) = err {
            e.why = format!("its reviews can't be read ({x}); waiting to try again");
        }
    }
    let mut merged = 0;
    let Some(limit) = limit else { return Ok(merged) };
    let covering = ci.result(&chain[limit].1)?;
    for (i, cand, st) in &chain[..=limit] {
        let e = &mut q[*i];
        let head = refs.resolve(&e.git_ref)?.unwrap_or_default();
        // Check again right before this merge: a verdict can land after the pre-scan (accepted
        // as a window of moments once earlier entries in this step have merged).
        let seen = match queued_changes(forge, repo, e, &head) {
            Ok((seen, None)) => seen,
            Ok((_, Some((by, said)))) => {
                let why = changes_dropped_why(&head, &by, &said);
                drop_with(forge, name, seams, repo, e, Some(&head), why, json!({ "reviewer": by }));
                break;
            }
            Err(x) => {
                e.why = format!("its reviews can't be read ({x}); waiting to try again");
                break;
            }
        };
        // Covered by the pass: the gate reads each commit's own note, so it gets one saying
        // which run passed with it in.
        if st.as_deref() != Some("pass")
            && let Some(n) = &covering
        {
            let mut own = n.clone();
            own.sha = cand.clone();
            own.git_ref = e.git_ref.clone();
            own.summary = Some(format!("passed with its batch: run {} tested {}, which holds it", n.run, &chain[limit].1[..12]));
            ci.write(&own)?;
        }
        // The refusal's request is about what lands, cand, not the branch's head before the
        // swap. When they differ, the candidate was never accepted into the queue: nobody has
        // accepted any review on it, so every review already on cand counts as after this
        // request (seen 0 on cand; mf-bi3l review round 8), and `at` is taken before the swap so
        // a changes between the swap and the refusal is not read as before the request. When
        // cand == head, the per-merge check's own mark (`seen`) is used.
        let (when_green_seen, when_green_at) = if *cand == head {
            (Some(seen), None)
        } else {
            let at = crate::base::now();
            (Some(ReviewMark { sha: cand.clone(), seen: 0 }), Some(at))
        };
        if *cand != head {
            refs.swap(&e.git_ref, Some(cand), Some(&head), "mf merge queue: the tested candidate")?;
        }
        let p = entry_principal(e);
        let before = main.clone();
        match forge.merge_with(&p, &e.repo, &e.git_ref, approvals, changes, refs, Some(&head)) {
            Ok(_) => {
                apply_verdict(forge, name, batch, settings, true, Some(&head))?;
                set_ref(refs, &cand_ref(e), None);
                e.state = "merged".into();
                e.why = format!("merged {}", &cand[..12]);
                *main = Some(cand.clone());
                merged += 1;
                clear_streak(forge, name);
                let with = e.git_ref.clone();
                land_held(forge, name, repo, refs, changes, q, &with, &head, cand, before.as_deref());
            }
            // What lands is the candidate, checked against main (mf-o17n). When main changed a
            // protected file the branch changes too, the squash merged them and the signed change
            // is not this one: merge_with asked for the merged version. The candidate queues by
            // itself once that is approved, rather than stay dropped with only the refusal.
            // Told apart by merge_with's own `approval` object (waiting or expired), never by wording.
            Err(crate::base::Error::Refused(v)) if matches!(v["approval"]["state"].as_str(), Some("waiting" | "expired")) => {
                let w = WhenGreen { repo: name.into(), git_ref: e.git_ref.clone(), sha: cand.clone(), by: e.by.clone(), on_behalf_of: e.on_behalf_of.clone(), at: when_green_at.unwrap_or_else(crate::base::now), seen: when_green_seen };
                let requeue = match record_when_green(forge, &w) {
                    Ok(()) => "; it queues by itself once approved",
                    Err(x) => {
                        eprintln!("mf merge queue: {name}: recording {}'s passkey request: {x:#}", e.git_ref);
                        ""
                    }
                };
                // The link is for whoever is told of the drop: the words leave it out.
                let why = format!("the merge was refused: {}{requeue}", refusal_words(&crate::base::Error::Refused(v.clone())));
                drop_with(forge, name, seams, repo, e, Some(cand), why, json!({ "url": v["approval"]["url"] }));
                break;
            }
            Err(x) => {
                if let crate::base::Error::Internal(x) = &x {
                    eprintln!("mf merge queue: {name}: merging {}: {x:#}", e.git_ref);
                }
                drop_entry(forge, name, seams, repo, e, Some(cand), format!("the merge was refused: {}", refusal_words(&x)));
                break;
            }
        }
    }
    Ok(merged)
}

/// A failure directly on a pass (or on main) is that branch's own: drops it alone. A run that
/// errored on infrastructure or failed only on mf's own setup (mf-cgr) is no verdict on the
/// candidate and never comes here: it is `INFRA`, run again by `retry_infra` (mf-gdya). Returns the
/// index being retested, if any (none now: kept for the wordings).
#[allow(clippy::too_many_arguments)]
fn drop_failed_front(
    forge: &Forge,
    name: &str,
    seams: &QueueSeams,
    repo: &Path,
    q: &mut [Entry],
    chain: &[(usize, String, Option<String>)],
    merged: usize,
    batch: &mut BatchSize,
    settings: &crate::repoconf::MergeQueueSettings,
) -> Result<Option<usize>> {
    let rest = &chain[merged.min(chain.len())..];
    if let Some(f) = rest.iter().position(|(_, _, st)| matches!(st.as_deref(), Some("fail") | Some("error")))
        && f == 0
        && q[rest[0].0].open()
    {
        let (i, cand, _) = &rest[0];
        let note = seams.ci.result(cand)?.filter(|n| &n.sha == cand);
        let (why, more) = failed_run(cand, note.as_ref());
        let e = &mut q[*i];
        // Its box died after starting more times than it is run again for (mf-gdya review).
        let why = match note.as_ref().and_then(infra_of) {
            Some(Infra::Started) => format!("its box died after its job started on {} runs, so it is read as its own failure (it may kill its box itself): {why}", e.died + 1),
            _ => why,
        };
        // Named as the failure (alone, or by the search): the branches sharing its files hear
        // of it (mf-gey1), unless its run died of infrastructure.
        let nearby = note.as_ref().filter(|n| !infra_only(n)).map(|n| failed_tests_how(forge, name, cand, n));
        let head = e.head.clone().or_else(|| e.approved.clone()).unwrap_or_default();
        apply_verdict(forge, name, batch, settings, false, Some(&head))?;
        let judged = e.head.clone();
        drop_with(forge, name, seams, repo, e, judged.as_deref(), why, more);
        if let Some(how) = nearby {
            crate::wake::queue_failed_nearby(&forge.root, name, &e.git_ref, &head, how);
        }
    }
    Ok(None)
}

/// Whether a failed run says nothing about its candidate (mf-gey1): every failing job failed on
/// mf's own setup or errored (mf_setup_only), or its box died (out of memory, stopped, its timeout).
fn infra_only(n: &crate::base::CiNote) -> bool {
    let died = |s: &str| s.starts_with("its box ended without a status") || s.starts_with("timed out after");
    let bad: Vec<&crate::base::JobResult> = n.jobs.iter().filter(|j| !matches!(j.status.as_str(), "pass" | "skipped")).collect();
    !bad.is_empty() && bad.iter().all(|j| j.mf_setup == Some(true) || j.status == "error" || died(j.summary.as_deref().unwrap_or("")))
}

/// The most failed tests a `queue_failed_nearby` notice names.
const NEARBY_TESTS: usize = 20;

/// How a candidate's run failed, for the branches sharing its files (mf-gey1): the tests that failed
/// (its jobs', when no test report named any), the run, and the command to read it. Never the log.
fn failed_tests_how(forge: &Forge, name: &str, cand: &str, n: &crate::base::CiNote) -> serde_json::Value {
    let mut tests: Vec<String> = crate::prior_failures::queue_failed_tests(&forge.root.dir, name, cand).unwrap_or_default().into_iter().map(|t| t.test).collect();
    if tests.is_empty() {
        tests = n.jobs.iter().filter(|j| !matches!(j.status.as_str(), "pass" | "skipped")).map(|j| j.job.clone()).collect();
    }
    let more = tests.len().saturating_sub(NEARBY_TESTS);
    tests.truncate(NEARBY_TESTS);
    json!({ "how": "tests", "run": n.run, "tests": tests, "more_tests": more, "read": format!("mf ci log {}", n.run) })
}

/// One open entry's candidate: kept while it still stands on `base`, rebuilt where it doesn't.
/// Returns `Err(files)` when the branch conflicts with main.
/// Why `head` is not what was queued, if it isn't: the entry stores the head it accepted, and a
/// branch that moved since stays only if the new head is that one rebased (the same patch-id over
/// whatever main is now: a base that moved under it is no new head) or was pushed by a token that
/// may merge. Anything else was never reviewed or tested on its own, so the entry drops and the
/// branch needs a review of its new head (mf-14i7). An entry from before this column stores its
/// build head, or the head it was queued on if never built, else the head it has now.
fn unaccepted_head(forge: &Forge, name: &str, repo: &Path, e: &mut Entry, head: &str, main: Option<&str>) -> Option<String> {
    let queued_on = e.sha.clone().filter(|_| e.state == "queued");
    let accepted = match e.approved.clone().or_else(|| e.head.clone()).or(queued_on) {
        Some(a) => a,
        None => {
            e.approved = Some(head.to_string());
            return None;
        }
    };
    if accepted == head {
        e.approved = Some(accepted);
        return None;
    }
    let trusted = !crate::push_pending::distrusts(&forge.root.dir, name, &e.git_ref, head)
        && crate::store::open(&forge.root.dir).and_then(|c| crate::store::merger_head(&c, name, &e.git_ref, head)).unwrap_or(false);
    let same = same_patch_heads(repo, main, &accepted, head);
    if trusted || same {
        e.approved = Some(head.to_string());
        // A same-patch rebase appends the new head: its standing changes carry over until that
        // reviewer approves the new head. A different patch from a token that may merge is a new
        // review state (only verdicts on the new head count).
        if same {
            append_review_head(forge, e.id, Some(&accepted), head);
        } else {
            reset_review_heads(forge, e.id, head, Some(0));
        }
        return None;
    }
    let short = &head[..12.min(head.len())];
    // Approved since (mf-4ep3): the new head is accepted as `mf merge --queue` would take it, on a
    // reviewer's (or an owner's) approval of exactly it and its own CI green. Its protected
    // paths are checked after this, as for any moved head (the caller's passkey check).
    if let Some(app) = approval_of(forge, repo, head) {
        let app_mark = app.mark.for_head(head).map(|seen| ReviewMark { sha: head.to_string(), seen });
        let ci = crate::ci_results::CiNotes::new(forge, repo);
        return match own_ci(&ci, e.git_ref.trim_start_matches("refs/heads/"), head) {
            Ok(OwnCi::Pass) => {
                e.approved = Some(head.to_string());
                if same {
                    append_review_head(forge, e.id, Some(&accepted), head);
                } else {
                    reset_review_heads(forge, e.id, head, app_mark.as_ref().map(|m| m.seen));
                }
                None
            }
            Ok(OwnCi::Failed(why)) => Some(format!("its head moved to {short} after it was queued; {} approved it, but {why}", app.by)),
            Ok(OwnCi::Pending(why)) => {
                // Queued when green: the request queues the approved head by itself once its CI passes.
                let w = WhenGreen { repo: name.into(), git_ref: e.git_ref.clone(), sha: head.to_string(), by: e.by.clone(), on_behalf_of: e.on_behalf_of.clone(), at: crate::base::now(), seen: app_mark };
                if let Err(x) = record_when_green(forge, &w) {
                    eprintln!("mf merge queue: {name}: recording {}'s approved head: {x:#}", e.git_ref);
                }
                Some(format!("its head moved to {short} after it was queued; {} approved it, and {why}: it queues by itself once green", app.by))
            }
            Err(x) => {
                eprintln!("mf merge queue: {name}: reading {}'s CI at {short}: {x:#}", e.git_ref);
                Some(format!("its head moved to {short} after it was queued; {} approved it, but its own CI can't be read", app.by))
            }
        };
    }
    Some(format!("its head moved to {short} after it was queued, and the new commits were never reviewed: a token that may not merge pushed them; ask for a review of the new head"))
}

/// An approval of exactly `head` that lets the queue take it (mf-4ep3): one of the repo's
/// `reviewers` (main's `.mf/config.toml`) or an owner, with the verdicts on it approved (no
/// "changes" standing). The review count comes from this same read (mf-bi3l): a verdict landing
/// after it is after the mark and cannot be hidden by recording a later count.
struct Approval {
    by: String,
    mark: ReviewMark,
}

fn approval_of(forge: &Forge, repo: &Path, head: &str) -> Option<Approval> {
    let reviews = forge.reviews(repo, head).ok()?;
    if !crate::base::approved(&reviews, head) {
        return None;
    }
    let conf = crate::repoconf::RepoConfig::load_or_default(repo);
    let by = reviews.iter().rev().find(|r| r.sha == head && r.verdict == "approve" && (conf.reviewers.contains(&r.actor) || r.role == Role::Owner))?.actor.clone();
    Some(Approval { by, mark: ReviewMark { sha: head.to_string(), seen: reviews.len() as i64 } })
}

/// Whether `old` and `new` have the same own patch against `main` (a rebase carries reviews).
fn same_patch_heads(repo: &Path, main: Option<&str>, old: &str, new: &str) -> bool {
    match (git::carried_patch_id(repo, main, old), git::carried_patch_id(repo, main, new)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// The review count on `head` and the commit it was read from, for the queue's mark (mf-bi3l);
/// None when they can't be read (the mark is then left absent and the time fallback applies).
/// Used when a fresh queue/request has no check read of its own (add_locked); never after
/// queued_changes or when_green_reviews for the same head, whose mark is passed along.
fn review_mark(forge: &Forge, repo: &Path, head: &str) -> Option<ReviewMark> {
    forge.reviews(repo, head).ok().map(|v| ReviewMark { sha: head.to_string(), seen: v.len() as i64 })
}

/// Replaces an entry's review baselines with one head and its already-seen review count (a
/// different-patch new state or an approval read); None leaves no baseline (fallback queue time).
fn reset_review_heads(forge: &Forge, entry_id: i64, head: &str, seen: Option<i64>) {
    if entry_id <= 0 {
        return;
    }
    let res = (|| -> Result<()> {
        let c = db(forge)?;
        let tx = c.unchecked_transaction()?;
        tx.execute("DELETE FROM queue_review_seen WHERE entry = ?1", [entry_id])?;
        if let Some(n) = seen {
            tx.execute("INSERT INTO queue_review_seen (entry, head, seen, ord) VALUES (?1, ?2, ?3, 0)", rusqlite::params![entry_id, head, n])?;
        }
        tx.commit()?;
        Ok(())
    })();
    if let Err(e) = res {
        eprintln!("mf merge queue: recording the review mark for entry {entry_id}: {e:#}");
    }
}

/// Appends a same-patch migrated head to an entry's baselines (seen 0: its reviews are after
/// queueing), leaving the earlier heads and their standing verdicts in place (mf-bi3l). An entry
/// from before marks (no row at all) first records its old accepted head with seen -1, the
/// timestamp fallback to when it was queued, so that head's changes are not forgotten.
fn append_review_head(forge: &Forge, entry_id: i64, old_head: Option<&str>, head: &str) {
    if entry_id <= 0 {
        return;
    }
    let res = (|| -> Result<()> {
        let c = db(forge)?;
        // Reads, then writes (mf-xhe0).
        let tx = crate::store::write_tx(&c)?;
        let had: i64 = tx.query_row("SELECT COUNT(*) FROM queue_review_seen WHERE entry = ?1", [entry_id], |r| r.get(0))?;
        #[cfg(test)]
        tests::between_read_and_write();
        if had == 0 && let Some(o) = old_head && o != head {
            tx.execute("INSERT INTO queue_review_seen (entry, head, seen, ord) VALUES (?1, ?2, -1, 0)", rusqlite::params![entry_id, o])?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO queue_review_seen (entry, head, seen, ord)
             SELECT ?1, ?2, 0, COALESCE(MAX(ord) + 1, 0) FROM queue_review_seen WHERE entry = ?1",
            rusqlite::params![entry_id, head],
        )?;
        tx.commit()?;
        Ok(())
    })();
    if let Err(e) = res {
        eprintln!("mf merge queue: recording the review mark for entry {entry_id}: {e:#}");
    }
}

/// An entry's accepted review heads in acceptance order, with how many reviews each already had
/// when queued/accepted. Empty for an entry from before marks.
fn review_heads(forge: &Forge, entry_id: i64) -> std::result::Result<Vec<(String, i64)>, String> {
    let c = db(forge).map_err(|x| format!("{x:?}"))?;
    let mut st = c
        .prepare("SELECT head, seen FROM queue_review_seen WHERE entry = ?1 ORDER BY ord, rowid")
        .map_err(|x| format!("{x:?}"))?;
    let rows = st
        .query_map([entry_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|x| format!("{x:?}"))?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|x| format!("{x:?}"))
}

fn review_said(r: &crate::base::Review) -> String {
    let comments = r.comments.as_deref().unwrap_or("").trim();
    comments.lines().next().unwrap_or("").trim().to_string()
}

struct CountingVerdict {
    actor: String,
    after: bool,
    verdict: String,
    said: String,
}

/// Whether a verdict can stop a branch the queue holds or waits for: one of the repo's `reviewers`
/// or an owner (mf-bi3l); where main names no reviewers, anybody's (mf-u7z0), since only those who
/// may give verdicts on the repo can write one. Not what makes an approval count (`approval_of`).
fn verdict_counts(conf: &crate::repoconf::RepoConfig, actor: &str, role: Role) -> bool {
    conf.reviewers.is_empty() || conf.reviewers.iter().any(|a| a == actor) || role == Role::Owner
}

/// What a "changes" just given on `sha` does to a branch the queue holds, or waits to queue when
/// green (mf-u7z0); None when it does neither.
pub(crate) fn changes_effect(forge: &Forge, repo_name: &str, repo: &Path, full: &str, sha: &str, actor: &str, role: Role) -> Option<String> {
    let queued = queued_refs(&forge.root, repo_name).contains(full);
    if !queued && !when_green_for(forge, repo_name, full).ok().flatten().is_some_and(|w| w.sha == sha) {
        return None;
    }
    let branch = full.trim_start_matches("refs/heads/");
    let state = if queued { "is in the merge queue" } else { "is waiting to be queued when green" };
    let conf = crate::repoconf::RepoConfig::load_or_default(repo);
    Some(if !verdict_counts(&conf, actor, role) {
        format!("{branch} {state}, and this verdict does not stop it: only {} (the repo's reviewers) or an owner can", conf.reviewers.join(", "))
    } else if queued {
        format!("{branch} {state}: this verdict takes it out before it merges")
    } else {
        format!("{branch} {state}: this verdict cancels that")
    })
}

/// The counting reviewer whose latest verdict on `sha` is "changes", given at `since` (unix
/// seconds) or later. Err when main's config, which says whose verdicts count, can't be read:
/// the caller ends nothing on a guess (mf-elq1).
pub(crate) fn changes_after(repo_dir: &Path, reviews: &[crate::base::Review], sha: &str, since: i64) -> Result<Option<String>> {
    // With no changes to weigh, a broken config is no doubt: the merge that repairs it must be
    // signable.
    if !reviews.iter().any(|r| r.sha == sha && r.verdict == "changes") {
        return Ok(None);
    }
    let conf = crate::repoconf::RepoConfig::load(repo_dir)?;
    let added = chrono::DateTime::from_timestamp(since, 0).map(|t| t.fixed_offset());
    let mut latest = vec![];
    collect_counting(&mut latest, reviews, sha, None, false, &conf, added);
    Ok(latest.into_iter().find(|v| v.verdict == "changes" && v.after).map(|v| v.actor))
}

/// Ends the passkey requests that ask for nothing any more (mf-elq1). While FILE is held by
/// another, none ends for being held by nothing: the next pass does that.
pub fn sweep_asks(forge: &Forge) -> Result<()> {
    crate::merge_asks::sweep(&forge.root, || FILE.try_lock().ok())
}

fn collect_counting(
    latest: &mut Vec<CountingVerdict>,
    reviews: &[crate::base::Review],
    expected: &str,
    baseline: Option<i64>,
    all_after: bool,
    conf: &crate::repoconf::RepoConfig,
    added: Option<chrono::DateTime<chrono::FixedOffset>>,
) {
    for (i, r) in reviews.iter().enumerate() {
        if r.sha != expected || !matches!(r.verdict.as_str(), "approve" | "changes") {
            continue;
        }
        if !verdict_counts(conf, &r.actor, r.role) {
            continue;
        }
        let after = if all_after {
            true
        } else {
            match baseline {
                Some(n) if n >= 0 && n as usize <= reviews.len() => i >= n as usize,
                _ => match (chrono::DateTime::parse_from_rfc3339(&r.at), added) {
                    (Ok(a), Some(b)) => a >= b,
                    _ => true,
                },
            }
        };
        let verdict = CountingVerdict {
            actor: r.actor.clone(),
            after,
            verdict: r.verdict.clone(),
            said: review_said(r),
        };
        if let Some(k) = latest.iter().position(|v| v.actor == verdict.actor) {
            latest[k] = verdict;
        } else {
            latest.push(verdict);
        }
    }
}

/// A counting reviewer's "changes" on `e`'s queued head line that still stands and came after the
/// entry was queued (mf-bi3l): (reviewer, first line of the comment). A same-patch moved head
/// carries the old head's verdicts until that reviewer approves the new head; a different-patch
/// state has only its own head's reviews. A later approval by the same reviewer clears changes,
/// by `base::approved`'s rule; a non-counting verdict changes nothing. Err when the reviews can't
/// be read: the caller waits, never merges or drops on a guess.
fn queued_changes(forge: &Forge, repo: &Path, e: &Entry, head: &str) -> std::result::Result<(ReviewMark, Option<(String, String)>), String> {
    let conf = crate::repoconf::RepoConfig::load_or_default(repo);
    let added = chrono::DateTime::parse_from_rfc3339(&e.added).ok();
    let marks = review_heads(forge, e.id)?;
    let mut latest: Vec<CountingVerdict> = vec![];
    // The current head's review count comes from the same read that is judged here (mf-bi3l
    // round 4): a caller that records a mark must not re-read after this check.
    let head_count = if marks.is_empty() {
        let reviews = forge.reviews(repo, head).map_err(|x| x.to_string())?;
        let count = reviews.len() as i64;
        collect_counting(&mut latest, &reviews, head, None, false, &conf, added);
        count
    } else {
        // Accepted review heads in acceptance order; a same-patch rebase appends its head so
        // its own verdicts come after the earlier heads, latest per reviewer deciding.
        let mut head_count = None;
        for (mh, seen) in &marks {
            let reviews = forge.reviews(repo, mh).map_err(|x| x.to_string())?;
            if mh == head {
                head_count = Some(reviews.len() as i64);
            }
            collect_counting(&mut latest, &reviews, mh, Some(*seen), false, &conf, added);
        }
        match head_count {
            Some(count) => count,
            None => {
                let reviews = forge.reviews(repo, head).map_err(|x| x.to_string())?;
                let count = reviews.len() as i64;
                collect_counting(&mut latest, &reviews, head, None, false, &conf, added);
                count
            }
        }
    };
    let mark = ReviewMark { sha: head.to_string(), seen: head_count };
    for v in latest {
        if v.verdict == "changes" && v.after {
            return Ok((mark, Some((v.actor, v.said))));
        }
    }
    Ok((mark, None))
}

/// Why the merge refused a queued branch, in the words its drop is said in: on the queue page, in
/// `mf queue`, to its agent and in the audit log. Never the refusal's JSON or an error's debug form;
/// an error of mf's own is logged by the caller, not said.
fn refusal_words(x: &crate::base::Error) -> String {
    use crate::base::Error;
    let v = match x {
        Error::Refused(v) => v,
        Error::Internal(_) => return "mf could not merge it because of an error of its own; its log has the details".to_string(),
        x => return x.to_string(),
    };
    let strs = |v: &serde_json::Value| v.as_array().into_iter().flatten().filter_map(|s| s.as_str().map(str::to_string)).collect::<Vec<_>>();
    if matches!(v["approval"]["state"].as_str(), Some("waiting" | "expired")) {
        let user = v["approval"]["user"].as_str().unwrap_or("its owner");
        return format!("it changes human-only paths ({}), so it waits for {user}'s passkey approval", strs(&v["human_only"]).join(", "));
    }
    if let Some(who) = v["approver"].as_str() {
        return format!("{who} refused the passkey approval of its protected files");
    }
    if let Some(open) = v["threads"].as_array() {
        let branch = v["ref"].as_str().unwrap_or_default().trim_start_matches("refs/heads/");
        let mut first: Vec<String> = open.iter().take(3).map(|t| format!("thread {}{}", t["id"].as_str().map(str::to_string).unwrap_or_else(|| t["id"].to_string()), t["at"].as_str().unwrap_or_default())).collect();
        if open.len() > 3 {
            first.push(format!("and {} more", open.len() - 3));
        }
        let (are, hold, them) = if open.len() == 1 { ("review thread is", "holds", "it") } else { ("review threads are", "hold", "them") };
        return format!("{} {are} open and {hold} the merge: {}. Resolve or dismiss {them} (mf review threads {branch} --open), then queue it again", open.len(), first.join(", "));
    }
    let reasons = strs(&v["reasons"]);
    match reasons.is_empty() {
        true => x.to_string(),
        false => reasons.join("; "),
    }
}

fn changes_dropped_why(head: &str, by: &str, said: &str) -> String {
    let short = &head[..12.min(head.len())];
    if said.is_empty() {
        format!("{by} asked for changes on its queued head {short} after it was queued")
    } else {
        format!("{by} asked for changes on its queued head {short} after it was queued: {said}")
    }
}

/// A queued branch's head was just approved (mf-4ep3): the entry takes it now when it is
/// ready as it stands (an approval that counts, its own CI green, no protected path to ask a
/// passkey for); otherwise the entry's turn decides (`unaccepted_head`). True if it took it.
pub fn approved_while_queued(forge: &Forge, repo_name: &str, full: &str, sha: &str) -> Result<bool> {
    let _g = FILE.lock().unwrap();
    let mut q = load(forge)?;
    let Some(e) = q.iter_mut().find(|e| e.open() && e.repo == repo_name && e.git_ref == full) else { return Ok(false) };
    if e.approved.as_deref() == Some(sha) {
        return Ok(false);
    }
    let r = forge.repo(repo_name).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let bare = crate::refs::BareRefs::new(&r);
    let main = bare.resolve(MAIN)?;
    if bare.resolve(full)?.as_deref() != Some(sha) {
        return Ok(false);
    }
    let Some(app) = approval_of(forge, &r, sha) else { return Ok(false) };
    if !matches!(own_ci(&crate::ci_results::CiNotes::new(forge, &r), full.trim_start_matches("refs/heads/"), sha)?, OwnCi::Pass) {
        return Ok(false);
    }
    let user = e.on_behalf_of.clone().unwrap_or_else(|| e.by.clone());
    if passkey_needed(forge, &r, repo_name, full, sha, &user)?.is_some() {
        return Ok(false);
    }
    let old = e.approved.clone().or_else(|| e.head.clone()).or_else(|| e.sha.clone());
    let same = old.as_deref().is_some_and(|o| o != sha && same_patch_heads(&r, main.as_deref(), o, sha));
    e.approved = Some(sha.to_string());
    save_changed(forge, &[&*e])?;
    if same {
        append_review_head(forge, e.id, old.as_deref(), sha);
    } else {
        reset_review_heads(forge, e.id, sha, app.mark.for_head(sha));
    }
    Ok(true)
}

/// The ordinary approval path also renews an existing queue entry when main names no reviewers.
/// This variant records the renewal and automatic effect key together, without adding an entry
/// that was absent or redoing a renewal after a later dequeue.
#[allow(dead_code)] // Called only by the disabled automatic-review worker.
pub(crate) fn approved_while_queued_auto(forge: &Forge, repo: &str, full: &str, sha: &str, by: &str, mark: &ReviewMark, attempt: i64) -> Result<bool> {
    let _guard = FILE.lock().unwrap();
    let _write = forge.write.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::auto_review::reviewer_queue_ready(forge, attempt, repo, full, sha)?;
    let renewal = plan_auto_renewal(forge, repo, full, sha)?;
    let c = db(forge)?;
    let tx = rusqlite::Transaction::new_unchecked(&c, rusqlite::TransactionBehavior::Immediate)?;
    if automatic_effect_replay(&tx, Some(attempt), Some((full, sha)), repo, by)?.is_some() {
        tx.commit()?;
        return Ok(false);
    }
    if let Some(ref renewal) = renewal {
        let changed = tx.execute("UPDATE merge_queue SET approved = ?1 WHERE id = ?2 AND state IN ('queued', 'rebased')", rusqlite::params![sha, renewal.id])?;
        if changed != 1 { bail!("queue entry changed during automatic renewal"); }
        if renewal.same {
            let had: i64 = tx.query_row("SELECT COUNT(*) FROM queue_review_seen WHERE entry = ?1", [renewal.id], |r| r.get(0))?;
            if had == 0 && let Some(old) = renewal.old.as_deref() && old != sha {
                tx.execute("INSERT INTO queue_review_seen (entry, head, seen, ord) VALUES (?1, ?2, -1, 0)", rusqlite::params![renewal.id, old])?;
            }
            tx.execute("INSERT OR IGNORE INTO queue_review_seen (entry, head, seen, ord)
                SELECT ?1, ?2, 0, COALESCE(MAX(ord) + 1, 0) FROM queue_review_seen WHERE entry = ?1", rusqlite::params![renewal.id, sha])?;
        } else {
            tx.execute("DELETE FROM queue_review_seen WHERE entry = ?1", [renewal.id])?;
            if let Some(seen) = mark.for_head(sha) {
                tx.execute("INSERT INTO queue_review_seen (entry, head, seen, ord) VALUES (?1, ?2, ?3, 0)", rusqlite::params![renewal.id, sha, seen])?;
            }
        }
    }
    record_automatic_effect(&tx, Some(attempt))?;
    tx.commit()?;
    if renewal.is_some() { crate::base::mark_queue_dirty(&forge.root.dir, repo); }
    Ok(renewal.is_some())
}

struct AutoRenewal { id: i64, old: Option<String>, same: bool }

fn plan_auto_renewal(forge: &Forge, repo: &str, full: &str, sha: &str) -> Result<Option<AutoRenewal>> {
    let q = load(forge)?;
    let Some(e) = q.iter().find(|e| e.open() && e.repo == repo && e.git_ref == full) else { return Ok(None) };
    if e.approved.as_deref() == Some(sha) { return Ok(None); }
    let r = forge.repo(repo).map_err(|_| anyhow::anyhow!("reviewer repo unavailable"))?;
    let bare = crate::refs::BareRefs::new(&r);
    if bare.resolve(full)?.as_deref() != Some(sha) || approval_of(forge, &r, sha).is_none() { return Ok(None); }
    if !matches!(own_ci(&crate::ci_results::CiNotes::new(forge, &r), full.trim_start_matches("refs/heads/"), sha)?, OwnCi::Pass) { return Ok(None); }
    let user = e.on_behalf_of.as_deref().unwrap_or(&e.by);
    if passkey_needed(forge, &r, repo, full, sha, user)?.is_some() { return Ok(None); }
    let old = e.approved.clone().or_else(|| e.head.clone()).or_else(|| e.sha.clone());
    let main = bare.resolve(MAIN)?;
    let same = old.as_deref().is_some_and(|o| o != sha && same_patch_heads(&r, main.as_deref(), o, sha));
    Ok(Some(AutoRenewal { id: e.id, old, same }))
}

#[allow(clippy::too_many_arguments)]
fn rebuild_candidate(
    repo: &Path,
    refs: &dyn Refs,
    e: &mut Entry,
    head: &str,
    base: &Option<String>,
    main: Option<&str>,
    below: Option<&str>,
    others: &[String],
    pusher: Option<&str>,
    built: &mut dyn FnMut(&str) -> Result<()>,
) -> Result<std::result::Result<String, Vec<String>>> {
    let kept = e.state == "rebased" && e.head.as_deref() == Some(head) && e.base == *base && e.sha.is_some();
    if kept {
        return Ok(Ok(e.sha.clone().unwrap_or_default()));
    }
    let cand = match base {
        None => head.to_string(),
        // Already one commit on its base: its own commit, and its CI counts, unless the repo
        // has `on: merge_queue` workflows its branch runs didn't run.
        Some(b) if one_commit_on(repo, head, b) && !crate::ci::workflow_files(repo, head).is_ok_and(|f| crate::workflow::has_merge_queue(&f)) => head.to_string(),
        Some(b) => match squash(repo, head, b, main, below, others, pusher)? {
            Ok(new) => new,
            Err(files) => return Ok(Err(files)),
        },
    };
    // Before its ref: nothing learns of a candidate before what it holds is recorded (mf-ms8z).
    built(&cand)?;
    // No candidate without its ref: unreferenced, gc could prune it before it lands. The step
    // fails instead, and the next one builds it again (mf-erva).
    swap_retrying(refs, &cand_ref(e), Some(&cand))?;
    e.state = "rebased".into();
    e.head = Some(head.to_string());
    e.base = base.clone();
    // A new candidate has had no infrastructure error yet (mf-gdya).
    if e.sha.as_deref() != Some(cand.as_str()) {
        e.retests = 0;
        e.died = 0;
    }
    e.sha = Some(cand.clone());
    Ok(Ok(cand))
}

/// Each branch the queue has had in `name`, with the head it had it at (mf-3cq4).
fn branch_heads(q: &[Entry], name: &str) -> Vec<(String, String)> {
    q.iter().filter(|e| e.repo == name).filter_map(|e| Some((e.git_ref.clone(), e.head.clone().or_else(|| e.approved.clone())?))).collect()
}

/// The open entries' candidates, stacked on main and each other: kept while they still stand on
/// that, rebuilt where they don't (no CI yet: pick_ci_state decides which run).
#[allow(clippy::too_many_arguments)]
fn rebuild_open_candidates(
    forge: &Forge,
    name: &str,
    seams: &QueueSeams,
    repo: &Path,
    q: &mut [Entry],
    idx: &[usize],
    main: Option<&str>,
    batch: &mut BatchSize,
) -> Result<Vec<usize>> {
    let refs = seams.refs;
    let mut base = main.map(str::to_string);
    // The heads of the entries stacked below, nearest last. A branch may be stacked on any of them,
    // not only the one directly below it (mf-gxe, 2026-12-09: mf-7ki sat on mf-em5 with mf-gc2 and
    // mf-j9m queued between them, and was dropped "conflicts with main"): with only the entry
    // directly below as `below`, its squash brought in changes the entries between already had.
    let mut heads: Vec<(String, String)> = vec![];
    let mut ahead = 0usize;
    let mut stack: Vec<usize> = vec![];
    let known = branch_heads(q, name);
    let cap = batch.current.unwrap_or(batch.size);
    let open: Vec<usize> = idx.iter().copied().filter(|&i| q[i].open()).take(cap).collect();
    if !open.is_empty() && batch.current.is_none() {
        batch.current = Some(batch.size);
    }
    // A batch whose run has started doesn't grow (mf-49m, Alex 2026-12-13): a branch queued since
    // waits for the next batch, so no second run starts beside the first for one more branch.
    // --first only leads the next batch (mf-olrp); unless the queue is held on a red main, where
    // hold.rs runs it alone.
    let spool = crate::store::open(&forge.root.dir)?;
    let mut in_flight = false;
    // What `base` holds beyond main, for each candidate's record (mf-ms8z); None once unknown.
    let mut inputs = Some(vec![]);
    for i in open {
        let e = &mut q[i];
        let held = |head: &String| held_by(repo, head, &heads).is_some();
        if in_flight && e.state == "queued" && !refs.resolve(&e.git_ref)?.as_ref().is_some_and(held) {
            e.why = "waiting for the next batch: the one ahead of it is under test".into();
            continue;
        }
        let Some(head) = refs.resolve(&e.git_ref)? else {
            drop_entry(forge, name, seams, repo, e, None, "the branch is gone".into());
            continue;
        };
        // The head the entry was last checked for, before accepting a new one overwrites it.
        let checked = e.approved.clone().or_else(|| e.head.clone());
        // A head the queue never accepted is not queued (mf-14i7).
        if let Some(why) = unaccepted_head(forge, name, repo, e, &head, main) {
            drop_entry(forge, name, seams, repo, e, Some(&head), why);
            continue;
        }
        // A counting reviewer's changes on the queued head after queueing stops it (mf-bi3l).
        // Unreadable reviews leave it waiting here and block the entries behind it, not drop it.
        let seen = match queued_changes(forge, repo, e, &head) {
            Ok((seen, None)) => seen,
            Ok((_, Some((by, said)))) => {
                let why = changes_dropped_why(&head, &by, &said);
                drop_with(forge, name, seams, repo, e, Some(&head), why, json!({ "reviewer": by }));
                continue;
            }
            Err(x) => {
                e.why = format!("its reviews can't be read ({x}); waiting to try again");
                break;
            }
        };
        // A head that moved onto other human-only files than the approval covers voids it
        // (mf-sxdi.1): the entry drops, and mf asks again and queues it by itself on approval.
        if checked.as_deref().is_some_and(|h| h != head) {
            let user = e.on_behalf_of.clone().unwrap_or_else(|| e.by.clone());
            let needed = match passkey_needed(forge, repo, name, &e.git_ref, &head, &user) {
                Ok(n) => n,
                // Unread is not unprotected (mf-4ep3): a moved head whose protected paths can't be
                // checked is not taken. A failed read ends nothing: the entry waits, still on the
                // head it was checked on, and blocks those behind it. Paths that can never be read
                // are about the change itself.
                Err(x) => {
                    let short = &head[..12.min(head.len())];
                    eprintln!("mf merge queue: {name}: {} at {short}: checking its protected paths: {x:#}", e.git_ref);
                    if never_checkable(repo, &head) {
                        drop_entry(forge, name, seams, repo, e, Some(&head), format!("its head moved to {short} and mf can't check which protected paths it changes: queue it again"));
                        continue;
                    }
                    e.approved = checked;
                    e.why = format!("its head moved to {short} and mf can't check which protected paths it changes; waiting to try again");
                    break;
                }
            };
            if let Some(Needed { paths, cant: Some(why) }) = &needed {
                let short = &head[..12.min(head.len())];
                drop_entry(forge, name, seams, repo, e, Some(&head), format!("its head moved to {short}, which changes human-only paths ({}) and can't be signed: {why}", paths.join(", ")));
                continue;
            }
            if let Some(Needed { paths, .. }) = needed {
                let url = ask_passkey(forge, repo, name, &e.git_ref, &head, &paths, &user, &e.by);
                let w = WhenGreen { repo: name.into(), git_ref: e.git_ref.clone(), sha: head.clone(), by: e.by.clone(), on_behalf_of: e.on_behalf_of.clone(), at: crate::base::now(), seen: Some(seen) };
                if let Err(x) = record_when_green(forge, &w) {
                    eprintln!("mf merge queue: {name}: recording {}'s passkey request: {x:#}", e.git_ref);
                }
                drop_entry(forge, name, seams, repo, e, Some(&head), format!("its head now changes human-only paths ({}) without {user}'s passkey approval: asked again{}; it queues by itself once approved", paths.join(", "), if url.is_empty() { String::new() } else { format!(" at {url}") }));
                continue;
            }
        }
        // An entry ahead holds this whole branch (mf-l8hc): squashed onto that one's candidate it
        // only conflicts with what was changed on top of it. It waits and lands with that one;
        // if that one is dropped, this gets a candidate of its own.
        if let Some(with) = held_by(repo, &head, &heads) {
            set_ref(refs, &cand_ref(e), None);
            e.state = "queued".into();
            (e.head, e.sha, e.base) = (Some(head), None, None);
            e.why = format!("lands with {}", with.trim_start_matches("refs/heads/"));
            continue;
        }
        // The nearest entry below whose head this branch holds: its head is the merge base its
        // squash needs, since everything between is already in `base`'s tree.
        let below = heads.iter().rev().map(|(h, _)| h).find(|h| git::is_ancestor(repo, h, &head).unwrap_or(false));
        let pusher = pusher_of(forge, name, &e.git_ref);
        if let Some(b) = &base
            && drop_unrelated(forge, name, seams, repo, e, b, &head)?
        {
            continue;
        }
        let others: Vec<String> = known.iter().filter(|(r, _)| *r != e.git_ref).map(|(_, h)| h.clone()).collect();
        // What this candidate holds beyond main, recorded if it is built now.
        let mut noted = None;
        let (entry, git_ref) = (e.id, e.git_ref.clone());
        let mut note = |cand: &str| {
            noted = Some(match &base {
                Some(b) => {
                    let source = crate::queue_inputs::Source { git_ref: git_ref.clone(), head: head.clone(), candidate: cand.to_string() };
                    crate::queue_inputs::record(&spool, name, entry, cand, b, source, inputs.clone())?
                }
                None => None,
            });
            Ok(())
        };
        let cand = match rebuild_candidate(repo, refs, e, &head, &base, main, below.map(String::as_str), &others, pusher.as_deref(), &mut note)? {
            Ok(cand) => cand,
            Err(files) => {
                let on = if ahead > 0 { format!(" (with the {ahead} {} ahead of it in the queue)", if ahead == 1 { "branch" } else { "branches" }) } else { String::new() };
                drop_entry(forge, name, seams, repo, e, Some(&head), format!("conflicts with main: {}{on}", files.join(", ")));
                let branch = e.git_ref.trim_start_matches("refs/heads/");
                let how = json!({ "how": "conflicts", "files": files, "read": format!("mf status {branch}") });
                crate::wake::queue_failed_nearby(&forge.root, name, &e.git_ref, &head, how);
                continue;
            }
        };
        inputs = match noted {
            Some(now) => now,
            // Unreadable is unknown here, and stops no step.
            None => crate::queue_inputs::recorded(&spool, repo, name, e.id, &cand).unwrap_or_else(|x| {
                eprintln!("mf merge queue: {name}: reading what {}'s candidate holds: {x:#}", e.git_ref);
                None
            }),
        };
        reuse_head_ci(seams.ci, repo, e, &head, &cand)?;
        base = Some(cand);
        if let Some(c) = e.sha.as_deref() {
            in_flight |= matches!(ci_status_of(seams.ci, c, &e.added, e.died)?.as_deref(), Some("queued") | Some("running")) || crate::store::spool_holds(&spool, name, c)?;
        }
        heads.push((head, e.git_ref.clone()));
        ahead += 1;
        stack.push(i);
    }
    Ok(stack)
}

/// How a drop's reason starts for a branch that shares no commit with main (mf-ie3j).
pub(crate) const UNRELATED: &str = "no common history with main";

/// Drops `e` when its `head` shares no history with `base`: git refuses to merge the two, and as an
/// error that would stop the repo's queue at this entry every step (mf-ie3j). Whether it did.
fn drop_unrelated(forge: &Forge, name: &str, seams: &QueueSeams, repo: &Path, e: &mut Entry, base: &str, head: &str) -> Result<bool> {
    let unrelated = git::merge_bases(repo, base, head)?.is_empty();
    if unrelated {
        drop_entry(forge, name, seams, repo, e, Some(head), format!("{UNRELATED}: rebase its changes onto main and push"));
    }
    Ok(unrelated)
}

/// The entry among `heads` (head, ref; those ahead) whose head holds `head`, nearest the front.
fn held_by<'a>(repo: &Path, head: &str, heads: &'a [(String, String)]) -> Option<&'a str> {
    heads.iter().find(|(h, _)| git::is_ancestor(repo, head, h).unwrap_or(false)).map(|(_, r)| r.as_str())
}

/// Who the queue acts as for `e`.
fn entry_principal(e: &Entry) -> Principal {
    Principal { user: e.on_behalf_of.clone().unwrap_or_else(|| e.by.clone()), role: Role::Agent, agent: e.on_behalf_of.as_ref().map(|_| e.by.clone()), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false }
}

/// `with`'s `head` just merged as `cand` onto `before`: closes the entries whose branch it holds
/// (mf-l8hc), whose commits are on main with it, as their own merge would. Each still has to be what
/// the queue accepted, with no changes asked.
#[allow(clippy::too_many_arguments)]
fn land_held(forge: &Forge, name: &str, repo: &Path, refs: &dyn Refs, changes: &dyn crate::change_requests::ChangeRequests, q: &mut [Entry], with: &str, head: &str, cand: &str, before: Option<&str>) {
    for e in q.iter_mut().filter(|e| e.open() && e.repo == name && e.git_ref != with) {
        // Anything unread leaves the entry open: the next step judges it on its own. No error here,
        // which would lose what the step knows of the merge just made.
        let Ok(Some(own)) = refs.resolve(&e.git_ref) else { continue };
        if !git::is_ancestor(repo, &own, head).unwrap_or(false) || unaccepted_head(forge, name, repo, e, &own, Some(cand)).is_some() || !matches!(queued_changes(forge, repo, e, &own), Ok((_, None))) {
            continue;
        }
        if let Err(x) = refs.swap(&e.git_ref, Some(cand), Some(&own), "mf merge queue: landed with the branch that holds it") {
            eprintln!("mf merge queue: {name}: {} landed with {with}, but its branch can't be moved: {x:#}", e.git_ref);
            continue;
        }
        set_ref(refs, &cand_ref(e), None);
        e.state = "merged".into();
        e.why = format!("landed with {} as {}", with.trim_start_matches("refs/heads/"), &cand[..12]);
        let how = json!({ "head": own, "landed_with": with });
        crate::wake::coordinator::landed_with(forge, name, &e.git_ref, cand);
        forge.close_landed(repo, &entry_principal(e), name, &e.git_ref, cand, before, how, changes, refs);
    }
}

/// Which of the stack's candidates has CI pending/failing, where the last known pass is, and the
/// failure to search for (step 5).
fn pick_ci_state(ci: &dyn CiResults, q: &[Entry], stack: &[usize]) -> Result<(Vec<Option<String>>, usize, Option<usize>)> {
    let st: Vec<Option<String>> = stack.iter().map(|&i| ci_status_of(ci, q[i].sha.as_deref().unwrap_or_default(), &q[i].added, q[i].died)).collect::<Result<_>>()?;
    let lo = st.iter().rposition(|s| s.as_deref() == Some("pass")).map_or(0, |p| p + 1);
    // The top decides (mf-49m): a run below that fails while one above it is still going starts no
    // search; the run above's verdict does. A run below that passes still merges (step 2). A run
    // that errored on infrastructure is run again (mf-gdya): pending, never a failure to search.
    let pending = |s: &Option<String>| matches!(s.as_deref(), Some("queued") | Some("running") | Some(INFRA));
    let fail = st.iter().enumerate().skip(lo).find(|(k, s)| matches!(s.as_deref(), Some("fail") | Some("error")) && !st[k + 1..].iter().any(pending)).map(|(k, _)| k);
    Ok((st, lo, fail))
}

/// Which stack index should run CI now: the top, or the middle of the unproven range when
/// searching for a failure.
fn choose_run(lo: usize, fail: Option<usize>, stack_len: usize) -> Option<usize> {
    match fail {
        // The unproven ones are lo..f: test their middle.
        Some(f) if f > lo => Some(lo + (f - lo - 1) / 2),
        Some(_) => None, // the failure sits on a pass: drop_failed_front drops it next time round
        None => stack_len.checked_sub(1),
    }
}

/// A failed batch is its authors' to own first (mf-26o, Alex 2026-12-12): each branch's owner
/// hears once which run failed, on what, and how to own it (mf own); the search waits
/// claim_wait_s for that before it starts. Returns how long it still waits, if at all.
#[allow(clippy::too_many_arguments)]
fn tell_batch_failure(
    forge: &Forge,
    name: &str,
    seams: &QueueSeams,
    repo: &Path,
    q: &[Entry],
    stack: &[usize],
    lo: usize,
    fail: Option<usize>,
) -> Result<Option<u64>> {
    let mut claiming: Option<u64> = None;
    // Only the top run's failure: the search's own steps below it are no new failure to hear of
    // or to wait on (review of mf-26o).
    if let Some(f) = fail.filter(|&f| f > lo && f + 1 == stack.len()) {
        let cand = q[stack[f]].sha.clone().unwrap_or_default();
        // Kept in mf.db, so a restart neither tells again nor waits again.
        let first = crate::store::queue_failure_seen(&crate::store::open(&forge.root.dir)?, name, &cand, chrono::Utc::now().timestamp())?;
        if first.0 {
            let note = seams.ci.result(&cand)?.filter(|n| n.sha == cand);
            let (said, more) = failed_run(&cand, note.as_ref());
            let branches: Vec<String> = stack[lo..=f].iter().map(|&i| q[i].git_ref.trim_start_matches("refs/heads/").to_string()).collect();
            for &i in &stack[lo..=f] {
                let e = &q[i];
                let branch = e.git_ref.trim_start_matches("refs/heads/");
                let mut body = json!({ "why": said, "branches": branches, "own": format!("mf own {branch} -m \"<why it was yours>\"") });
                if let (Some(b), Some(m)) = (body.as_object_mut(), more.as_object()) {
                    b.extend(m.clone());
                }
                let head = seams.refs.resolve(&e.git_ref).ok().flatten().unwrap_or_default();
                crate::wake::event_quiet(&forge.root, "batch_failed", name, &e.git_ref, &head, body);
            }
        }
        let wait = crate::repoconf::RepoConfig::load_or_default(repo).claim_wait_s;
        let age = (chrono::Utc::now().timestamp() - first.1).max(0) as u64;
        if age < wait {
            claiming = Some(wait - age);
        }
    }
    Ok(claiming)
}

/// How long a batch's test waits: the linger alone, or stretched to a when-green branch's due CI
/// plus 60 s (mf-wbi.5).
#[derive(Debug, Clone)]
struct Linger {
    remaining_s: u64,
    due: Option<String>,
}

/// The branch a repo's batch is waiting a little for, and until when (mf-pg06.8's sentence). The
/// stretch's row outlives a linger that ended early, so it is said only while `batch_linger` would
/// still give it: a queue with no batch under test or --first, and that branch's head still asked
/// for when green with its CI running.
pub(crate) fn lingering_for(forge: &Forge, repo: &str) -> Option<(String, i64)> {
    let read = || -> Result<Option<(String, i64)>> {
        let c = db(forge)?;
        let now = chrono::Utc::now().timestamp();
        let mut st = c.prepare("SELECT git_ref, sha, until FROM linger_stretched WHERE repo = ?1 AND until > ?2 ORDER BY until DESC")?;
        let rows = st.query_map(rusqlite::params![repo, now], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.is_empty() {
            return Ok(None);
        }
        let q: Vec<Entry> = load(forge)?.into_iter().filter(|e| e.repo == repo).collect();
        if q.is_empty() || q.iter().any(|e| e.first) {
            return Ok(None);
        }
        let path = forge.repo(repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let ci = crate::ci_results::CiNotes::new(forge, &path);
        let spool = crate::store::open(&forge.root.dir)?;
        for e in &q {
            if let Some(cand) = e.sha.as_deref()
                && (ci_status_of(&ci, cand, &e.added, e.died)?.is_some() || crate::store::spool_holds(&spool, repo, cand)?)
            {
                return Ok(None);
            }
        }
        // The ordinary linger may outlast the stretch: then nothing waits for that branch.
        let linger = crate::repoconf::RepoConfig::load_or_default(&path).batch_linger_s as i64;
        let normal_until = q.iter().filter_map(|e| rfc3339_time(&e.added)).max().map(|t| t + linger);
        let asked = when_green_requests(forge)?;
        let refs = crate::refs::BareRefs::new(&path);
        for (git_ref, sha, until) in rows {
            if linger == 0 || normal_until.is_some_and(|n| n >= until) || !asked.iter().any(|w| w.repo == repo && w.git_ref == git_ref && w.sha == sha) || refs.resolve(&git_ref)? != Some(sha.clone()) {
                continue;
            }
            if ci.result(&sha)?.is_some_and(|n| n.sha == sha && n.git_ref == git_ref && n.status == "running") {
                return Ok(Some((git_ref.trim_start_matches("refs/heads/").to_string(), until)));
            }
        }
        Ok(None)
    };
    read().unwrap_or_else(|e| {
        eprintln!("mf queue: {repo}: reading what its batch waits for: {e:#}");
        None
    })
}

/// The linger (mf-49m): a batch's first run waits batch_linger_s after its newest branch joined,
/// so branches queued together share one run. --first skips it. A queued branch whose own CI is
/// running and due within min(10 min, a quarter of the repo's typical branch run) stretches it
/// until that CI's expected finish plus 60 s (mf-wbi.5), once per branch head, never past its
/// typical time.
#[allow(clippy::too_many_arguments)]
fn batch_linger(
    forge: &Forge,
    name: &str,
    repo: &Path,
    refs: &dyn Refs,
    ci: &dyn CiResults,
    q: &[Entry],
    stack: &[usize],
    fail: Option<usize>,
    st: &[Option<String>],
) -> Result<Option<Linger>> {
    let linger = crate::repoconf::RepoConfig::load_or_default(repo).batch_linger_s;
    if linger == 0 || stack.is_empty() || fail.is_some() || stack.iter().any(|&i| q[i].first) {
        return Ok(None);
    }
    let now = chrono::Utc::now().timestamp();
    let newest = stack.iter().filter_map(|&i| chrono::DateTime::parse_from_rfc3339(&q[i].added).ok()).max();
    let normal_until = newest.map(|t| t.with_timezone(&chrono::Utc).timestamp() + linger as i64);
    let mut due: Option<(i64, String)> = None;
    // Only before the batch's run starts: an in-flight candidate has nothing left to linger for.
    if st.iter().all(Option::is_none) {
        let c = db(forge)?;
        let typical = crate::store::run_time_typical(&c)?.get(&(name.to_string(), crate::store::RUN_BRANCH)).copied();
        if let Some((_wait, typical_run)) = typical {
            let window = (typical_run / 4).min(600);
            for w in when_green_requests(forge)?.into_iter().filter(|w| w.repo == name) {
                if refs.resolve(&w.git_ref)? != Some(w.sha.clone()) {
                    continue;
                }
                let Some(note) = ci.result(&w.sha)? else { continue };
                if note.sha != w.sha || note.git_ref != w.git_ref || note.status != "running" {
                    continue;
                }
                let existing: Option<i64> = c
                    .query_row(
                        "SELECT until FROM linger_stretched WHERE repo = ?1 AND git_ref = ?2 AND sha = ?3",
                        rusqlite::params![name, &w.git_ref, &w.sha],
                        |r| r.get(0),
                    )
                    .optional()?;
                let until = match existing {
                    Some(until) => {
                        // Its one stretch already ran (or is still the same one).
                        if until <= now {
                            continue;
                        }
                        until
                    }
                    None => {
                        let Ok(started) = chrono::DateTime::parse_from_rfc3339(&note.started) else { continue };
                        let finish = started.timestamp() + typical_run as i64;
                        let left = finish - now;
                        // Never for a run already past its typical time, nor one too far away.
                        if left <= 0 || left as u64 > window {
                            continue;
                        }
                        let until = finish + 60;
                        // The ordinary linger may already cover it; then nothing is stretched.
                        if normal_until.is_some_and(|n| n >= until) {
                            continue;
                        }
                        c.execute(
                            "INSERT OR IGNORE INTO linger_stretched (repo, git_ref, sha, until, at) VALUES (?1, ?2, ?3, ?4, ?5)",
                            rusqlite::params![name, &w.git_ref, &w.sha, until, now],
                        )?;
                        c.execute("DELETE FROM linger_stretched WHERE until < ?1", [now - 30 * 86400])?;
                        until
                    }
                };
                if until > now && due.as_ref().is_none_or(|(best, _)| until > *best) {
                    due = Some((until, w.git_ref.trim_start_matches("refs/heads/").to_string()));
                }
            }
        }
    }
    let normal_left = normal_until.filter(|u| *u > now).map(|u| (u - now) as u64);
    if let Some((until, branch)) = due.filter(|(until, _)| *until > now) {
        let remaining_s = (until - now) as u64;
        if normal_left.is_none_or(|n| remaining_s > n) {
            return Ok(Some(Linger { remaining_s, due: Some(branch) }));
        }
    }
    Ok(normal_left.map(|remaining_s| Linger { remaining_s, due: None }))
}

/// The reason text for one queued branch in its batch, and whether its candidate must be spooled.
#[allow(clippy::too_many_arguments)]
fn entry_reason(
    k: usize,
    n: usize,
    st: Option<&str>,
    lo: usize,
    fail: Option<usize>,
    retesting: Option<usize>,
    i: usize,
    run: Option<usize>,
    claiming: Option<u64>,
    lingering: Option<&Linger>,
    old: &str,
) -> (String, bool) {
    let bisecting = fail.is_some();
    match st {
        _ if claiming.is_some() && fail.is_some_and(|f| k >= lo && k <= f) => (format!("the run of {n} branches failed; its branches' authors have {}s to own the failure (mf own <branch> -m <why>) before the search for it starts", claiming.unwrap_or(0)), false),
        Some("pass") => ("passed with its batch; merging".to_string(), false),
        // retry_infra says what it waits for (mf-gdya).
        Some(INFRA) => (old.to_string(), false),
        Some("fail") | Some("error") if retesting == Some(i) => (old.to_string(), false),
        Some("fail") | Some("error") => (format!("the run of {n} branches failed; finding which branch broke it"), false),
        Some(_) if bisecting => (format!("retesting the first {} of {n} to find which branch broke the batch", k + 1), false),
        Some(_) => (format!("testing in the run of {n} branches"), false),
        None if Some(k) == run && !bisecting && lingering.is_some() => {
            let l = lingering.unwrap();
            let why = match l.due.as_deref() {
                Some(branch) => format!("the run of {n} branches: waiting up to {} min for {branch}, whose CI is due", l.remaining_s.div_ceil(60).max(1)),
                None => format!("the run of {n} branches starts in {}s, once more branches have had a moment to join it", l.remaining_s),
            };
            (why, false)
        }
        // Once: it has no CI note until a worker starts it, and the queue steps every few seconds
        // (2026-12-06: 459 copies of two candidates piled up, and every page that lists the spool
        // took a minute).
        None if Some(k) == run => (if bisecting { format!("retesting the first {} of {n} branches: waiting for a CI slot", k + 1) } else { format!("the run of {n} branches is waiting for a CI slot") }, true),
        None if run.is_some_and(|r| k < r) => (format!("in the run of {n} branches under test"), false),
        None if bisecting => ("waiting while the batch is searched for the branch that broke it".to_string(), false),
        None => (format!("in the run of {n} branches under test"), false),
    }
}

/// Says in each queued branch's row what its batch is doing: testing, searching for the branch
/// that broke it, waiting to own a failure, or lingering for more branches.
#[allow(clippy::too_many_arguments)]
fn set_batch_wordings(
    forge: &Forge,
    stack: &[usize],
    q: &mut [Entry],
    st: &[Option<String>],
    lo: usize,
    fail: Option<usize>,
    retesting: Option<usize>,
    run: Option<usize>,
    claiming: Option<u64>,
    lingering: Option<&Linger>,
) -> Result<()> {
    let n = stack.len();
    // The failed batch run a bisect retest searches (mf-zgot): the top's, or the failure's own
    // when the top has no failure of its own.
    let batch = fail.map(|f| {
        let top = if matches!(st.last().and_then(|s| s.as_deref()), Some("fail" | "error")) { n - 1 } else { f };
        q[stack[top]].sha.clone().unwrap_or_default()
    });
    for (k, &i) in stack.iter().enumerate() {
        let e = &mut q[i];
        // In words about the branch and its batch, never commits or "candidates" (Alex,
        // 2026-12-12: "this copy is just total nonsense"), and short for any size of batch: the
        // batch block on the page lists its branches once.
        let old = e.why.clone();
        let (why, spool) = entry_reason(k, n, st[k].as_deref(), lo, fail, retesting, i, run, claiming, lingering, &old);
        if spool {
            if let (Some(b), Some(cand)) = (&batch, &e.sha)
                && b != cand
                && let Err(err) = crate::prior_failures::record_bisect(&forge.root.dir, &e.repo, cand, b)
            {
                eprintln!("mf merge queue: {}: recording {} as a retest of {}: {err:#}; its jobs get no MF_BISECT", e.repo, &cand[..12.min(cand.len())], &b[..12.min(b.len())]);
            }
            spool_candidate(forge, e)?;
        }
        e.why = why;
    }
    Ok(())
}

/// The batch is over once none of its candidates is left and no run of it is queued or running:
/// records its pass or failure, and sets the next batch's size. While a failure is searched its
/// current size stays.
fn finish_batch(forge: &Forge, name: &str, ci: &dyn CiResults, q: &[Entry], idx: &[usize], batch: &mut BatchSize) -> Result<()> {
    // The batch's size was frozen while it ran; each branch verdict already updated `size` for
    // the next batch (mf-olrp). Only the batch being over releases `current`.
    let spool = crate::store::open(&forge.root.dir)?;
    let mut in_flight = false;
    for &i in idx {
        if !q[i].open() {
            continue;
        }
        let Some(cand) = q[i].sha.as_deref() else { continue };
        if matches!(ci_status_of(ci, cand, &q[i].added, q[i].died)?.as_deref(), Some("queued") | Some("running")) || crate::store::spool_holds(&spool, name, cand)? {
            in_flight = true;
            break;
        }
    }
    let rebased_open = idx.iter().any(|&i| q[i].open() && q[i].state == "rebased");
    if batch.current.is_some() && !rebased_open && !in_flight {
        finish_batch_size(forge, name, batch)?;
    } else {
        // Keep a current batch's frozen size set where this step began it.
        save_batch_size(forge, name, batch)?;
    }
    Ok(())
}

fn step_repo_with(forge: &Forge, name: &str, seams: &QueueSeams, q: &mut [Entry], idx: &[usize]) -> Result<()> {
    let repo = forge.repo(name).map_err(|x| anyhow::anyhow!("{x:?}"))?;
    seams.refs.sync()?;
    let (settings, problems) = settings_with_problems(&repo);
    tell_settings_problems(forge, name, &problems);
    let mut batch = start_batch(forge, name, &repo, q, idx, &settings)?;
    let mut main = seams.refs.resolve(MAIN)?;
    let chain = standing_chain(forge, name, seams, &repo, q, idx, main.as_deref())?;
    let passed = chain.iter().rposition(|(_, _, st)| st.as_deref() == Some("pass"));
    let merged = match passed {
        Some(top) => merge_passing_batch(forge, name, seams, &repo, q, &chain, top, &mut main, &mut batch, &settings)?,
        None => 0,
    };
    // A whole batch that passed: its verdicts updated the next size, and it may start this step.
    if !chain.is_empty() && passed == Some(chain.len() - 1) && merged == chain.len() {
        finish_batch_size(forge, name, &mut batch)?;
    }
    // A failure main shares holds the queue instead of searching it (mf-zy1d); while main's
    // verdict is awaited the search goes on, but nobody is dropped.
    let held = hold::hold_step(forge, name, seams, &repo, q, idx, &chain, merged, main.as_deref(), &mut batch, &settings)?;
    if held == hold::Step::Took {
        return Ok(());
    }
    let retesting = match held {
        hold::Step::NoDrop => None,
        _ => drop_failed_front(forge, name, seams, &repo, q, &chain, merged, &mut batch, &settings)?,
    };
    let stack = rebuild_open_candidates(forge, name, seams, &repo, q, idx, main.as_deref(), &mut batch)?;
    let (st, lo, fail) = pick_ci_state(seams.ci, q, &stack)?;
    // A backstop: its failure never stops the step (the merges, the batch) it backs up.
    if let Err(e) = respool_orphans(forge, name, seams.ci, q, &stack, &st) {
        eprintln!("mf merge queue: {name}: looking for orphaned candidates' runs: {e:#}; none respooled this step");
    }
    let run = choose_run(lo, fail, stack.len());
    let claiming = tell_batch_failure(forge, name, seams, &repo, q, &stack, lo, fail)?;
    let run = if claiming.is_some() { None } else { run };
    let lingering = batch_linger(forge, name, &repo, seams.refs, seams.ci, q, &stack, fail, &st)?;
    set_batch_wordings(forge, &stack, q, &st, lo, fail, retesting, run, claiming, lingering.as_ref())?;
    // The candidate due to run whose run errored on infrastructure runs again as itself (mf-gdya).
    if let Some(k) = run
        && st[k].as_deref() == Some(INFRA)
    {
        retry_infra(forge, name, seams.ci, &repo, &mut q[stack[k]])?;
    }
    if held == hold::Step::NoDrop {
        hold::waiting_front(q, &chain, merged, hold::infra_note(forge, name).as_deref());
    }
    finish_batch(forge, name, seams.ci, q, idx, &mut batch)?;
    Ok(())
}

/// mf serve's queue worker: a step every few seconds.
pub fn spawn(forge: std::sync::Arc<Forge>) {
    std::thread::spawn(move || loop {
        crate::serve_lock::as_leader(|| tick(&forge));
        std::thread::sleep(Duration::from_secs(3));
    });
}

/// One pass of the queue worker.
pub(crate) fn tick(forge: &Forge) {
    if let Err(e) = step(forge) {
        eprintln!("mf merge queue: {e:#}");
    }
    if let Err(e) = sweep_when_green_all(forge) {
        eprintln!("mf merge queue: a --when-green request: {e:#}");
    }
    if let Err(e) = sweep_asks(forge) {
        eprintln!("mf merge queue: the passkey requests: {e:#}");
    }
}

pub mod hold;
pub mod pause;

#[cfg(test)]
mod tests;
