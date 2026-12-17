//! The merge queue (mf-grr.4, mf-grr.6). main only moves by fast-forward, so sibling
//! branches stop fitting once one of them lands. As GitHub's queue does, each queued branch is
//! tested as a stacked candidate: main, every branch ahead of it in the queue, and it, squashed
//! on the server into one commit (mf-ab8, Alex 2026-12-05: developers merge main into their
//! branches, which a rebase undid): its net change, its first author (others as Co-authored-by),
//! every commit's title and body in order but merges, microforge the committer. A branch that is
//! already one commit on its base is its own candidate. Kept under refs/mf/queue/<id>, up to an
//! adaptive batch size per repo (mf-dd7): a pass grows the next, a failure halves it.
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
    /// queued | rebased | merged | dropped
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
    /// How many times mf has tested the candidate again after a run that failed only on mf's own
    /// setup (mf-cgr): at most once, then a failure like it is the candidate's drop.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retests: u32,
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
}

static FILE: Mutex<()> = Mutex::new(());

fn db(forge: &Forge) -> Result<rusqlite::Connection> {
    db_root(&forge.root)
}

fn db_root(root: &Root) -> Result<rusqlite::Connection> {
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
    // Each repo's adaptive batch size (mf-dd7): the size the next batch starts at, the size of
    // the batch now being searched (kept until that search ends), and whether it has failed yet.
    // The history is the recent pass rate a new repo's first size comes from.
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS queue_batch_size (
            repo TEXT PRIMARY KEY, size INTEGER NOT NULL, current INTEGER, failed INTEGER NOT NULL DEFAULT 0)",
    )?;
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS queue_batch_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT, repo TEXT NOT NULL, at TEXT NOT NULL, size INTEGER NOT NULL, passed INTEGER NOT NULL)",
    )?;
    // Requests to queue a branch once its own CI passes (mf-6ub), one per branch: the head they
    // were made on, who asked, and when.
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS when_green (
            repo TEXT NOT NULL, git_ref TEXT NOT NULL, sha TEXT NOT NULL, by TEXT NOT NULL,
            on_behalf_of TEXT, at TEXT NOT NULL, PRIMARY KEY (repo, git_ref)
        )",
    )?;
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
        "INSERT INTO merge_queue (repo, git_ref, by, on_behalf_of, added, state, why, sha, retests) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        rusqlite::params![e.repo, e.git_ref, e.by, e.on_behalf_of, e.added, e.state, e.why, e.sha, e.retests],
    )?;
    Ok(c.last_insert_rowid())
}

/// The branch refs of `repo` with an open queue entry (mf-wbi.2): the queue owns rebasing them,
/// and tells their owners itself when it drops or retests one (mf-wbi.1).
pub fn queued_refs(root: &Root, repo: &str) -> std::collections::HashSet<String> {
    let Ok(c) = db_root(root) else { return Default::default() };
    let Ok(mut st) = c.prepare("SELECT git_ref FROM merge_queue WHERE repo = ?1 AND state IN ('queued', 'rebased')") else { return Default::default() };
    let rows = match st.query_map([repo], |r| r.get::<_, String>(0)) {
        Ok(rows) => rows,
        Err(_) => return Default::default(),
    };
    rows.filter_map(|r| r.ok()).collect()
}

pub fn load(forge: &Forge) -> Result<Vec<Entry>> {
    let c = db(forge)?;
    let mut st = c.prepare("SELECT id, repo, git_ref, by, on_behalf_of, added, state, why, sha, base, head, retests, first_at IS NOT NULL FROM merge_queue
         ORDER BY CASE WHEN state = 'rebased' THEN 0 WHEN first_at IS NOT NULL THEN 1 ELSE 2 END, first_at DESC, id")?;
    let v = st
        .query_map([], |r| {
            Ok(Entry { id: r.get(0)?, repo: r.get(1)?, git_ref: r.get(2)?, by: r.get(3)?, on_behalf_of: r.get(4)?, added: r.get(5)?, state: r.get(6)?, why: r.get(7)?, sha: r.get(8)?, base: r.get(9)?, head: r.get(10)?, retests: r.get::<_, Option<u32>>(11)?.unwrap_or(0), first: r.get(12)? })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

/// The most finished entries (merged or dropped) kept, newest last.
const KEEP_DONE: i64 = 50;

/// Write back the entries `step` changed, each its own row; then forget all but the newest
/// KEEP_DONE finished ones.
fn save_changed(forge: &Forge, changed: &[&Entry]) -> Result<()> {
    let c = db(forge)?;
    let tx = c.unchecked_transaction()?;
    for e in changed {
        tx.execute("UPDATE merge_queue SET state = ?1, why = ?2, sha = ?3, base = ?4, head = ?5, retests = ?6 WHERE id = ?7", rusqlite::params![e.state, e.why, e.sha, e.base, e.head, e.retests, e.id])?;
    }
    tx.execute(
        "DELETE FROM merge_queue WHERE state NOT IN ('queued', 'rebased') AND id NOT IN
           (SELECT id FROM merge_queue WHERE state NOT IN ('queued', 'rebased') ORDER BY id DESC LIMIT ?1)",
        [KEEP_DONE],
    )?;
    tx.commit()?;
    if !changed.is_empty() {
        for name in changed.iter().map(|e| e.repo.as_str()).collect::<std::collections::HashSet<_>>() {
            crate::forge::mark_queue_dirty(&forge.root.dir, name);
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

fn add_inner(forge: &Forge, repo: &str, branches: &[String], force: bool, by: &str, on_behalf_of: Option<&str>, when_green: bool) -> Result<(Vec<Entry>, Vec<WhenGreen>)> {
    let _g = FILE.lock().unwrap();
    let r = forge.repo(repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let refs = crate::refs::BareRefs::new(&r);
    let ci = crate::ci_results::CiNotes::new(forge, &r);
    let q = load(forge)?;
    let c = db(forge)?;
    let tx = c.unchecked_transaction()?;
    let mut added = vec![];
    let mut pending = vec![];
    for b in branches {
        let full = if b.starts_with("refs/") { b.clone() } else { format!("refs/heads/{b}") };
        if full == MAIN {
            bail!("main can't be queued");
        }
        let sha = refs.resolve(&full)?.with_context(|| format!("no branch {b}"))?;
        if q.iter().any(|e| e.open() && e.repo == repo && e.git_ref == full) {
            // It is in the queue: a request to queue it when green has nothing left to do.
            tx.execute("DELETE FROM when_green WHERE repo = ?1 AND git_ref = ?2", rusqlite::params![repo, full])?;
            continue;
        }
        if added.iter().any(|e: &Entry| e.git_ref == full) {
            continue;
        }
        if !force {
            match own_ci(&ci, b, &sha)? {
                OwnCi::Pass => {}
                OwnCi::Pending(_why) if when_green => {
                    let w = WhenGreen {
                        repo: repo.into(),
                        git_ref: full.clone(),
                        sha: sha.clone(),
                        by: by.into(),
                        on_behalf_of: on_behalf_of.map(str::to_string),
                        at: crate::base::now(),
                    };
                    tx.execute(
                        "INSERT INTO when_green (repo, git_ref, sha, by, on_behalf_of, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                         ON CONFLICT(repo, git_ref) DO UPDATE SET sha = excluded.sha, by = excluded.by, on_behalf_of = excluded.on_behalf_of, at = excluded.at",
                        rusqlite::params![w.repo, w.git_ref, w.sha, w.by, w.on_behalf_of, w.at],
                    )?;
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
            sha: Some(sha),
            base: None,
            head: None,
            retests: 0,
            id: 0,
            first: false,
        };
        e.id = insert(&tx, &e)?;
        // Queued now, it needs no request when its CI passes later.
        tx.execute("DELETE FROM when_green WHERE repo = ?1 AND git_ref = ?2", rusqlite::params![repo, full])?;
        added.push(e);
    }
    tx.commit()?;
    if !added.is_empty() || !pending.is_empty() {
        crate::forge::mark_queue_dirty(&forge.root.dir, repo);
    }
    Ok((added, pending))
}

/// Every branch's pending `--when-green` request.
pub fn when_green_requests(forge: &Forge) -> Result<Vec<WhenGreen>> {
    let c = db(forge)?;
    let mut st = c.prepare("SELECT repo, git_ref, sha, by, on_behalf_of, at FROM when_green ORDER BY repo, git_ref")?;
    let v = st
        .query_map([], |r| Ok(WhenGreen { repo: r.get(0)?, git_ref: r.get(1)?, sha: r.get(2)?, by: r.get(3)?, on_behalf_of: r.get(4)?, at: r.get(5)? }))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

/// The request for one branch, if it is still waiting.
pub fn when_green_for(forge: &Forge, repo: &str, git_ref: &str) -> Result<Option<WhenGreen>> {
    let c = db(forge)?;
    Ok(c.query_row(
        "SELECT repo, git_ref, sha, by, on_behalf_of, at FROM when_green WHERE repo = ?1 AND git_ref = ?2",
        rusqlite::params![repo, git_ref],
        |r| Ok(WhenGreen { repo: r.get(0)?, git_ref: r.get(1)?, sha: r.get(2)?, by: r.get(3)?, on_behalf_of: r.get(4)?, at: r.get(5)? }),
    )
    .optional()?)
}

/// Take a request back, only if it is still the same head's.
fn take_when_green(forge: &Forge, repo: &str, git_ref: &str, sha: &str) -> Result<Option<WhenGreen>> {
    let c = db(forge)?;
    let tx = c.unchecked_transaction()?;
    let w = tx
        .query_row(
            "SELECT repo, git_ref, sha, by, on_behalf_of, at FROM when_green WHERE repo = ?1 AND git_ref = ?2 AND sha = ?3",
            rusqlite::params![repo, git_ref, sha],
            |r| Ok(WhenGreen { repo: r.get(0)?, git_ref: r.get(1)?, sha: r.get(2)?, by: r.get(3)?, on_behalf_of: r.get(4)?, at: r.get(5)? }),
        )
        .optional()?;
    if w.is_some() {
        tx.execute("DELETE FROM when_green WHERE repo = ?1 AND git_ref = ?2 AND sha = ?3", rusqlite::params![repo, git_ref, sha])?;
    }
    tx.commit()?;
    Ok(w)
}

/// A run on a branch concluded (mf-6ub): queue a branch whose `--when-green` request named this
/// head when it passed, or lapse the request and tell its requester when it failed.
pub fn when_green_ci(forge: &Forge, repo: &str, git_ref: &str, sha: &str, status: &str) -> Result<Option<Entry>> {
    if !matches!(status, "pass" | "fail" | "error") {
        return Ok(None);
    }
    let Some(w) = when_green_for(forge, repo, git_ref)? else { return Ok(None) };
    if w.sha != sha {
        return Ok(None);
    }
    let Some(w) = take_when_green(forge, repo, git_ref, sha)? else { return Ok(None) };
    crate::forge::mark_queue_dirty(&forge.root.dir, repo);
    match status {
        "pass" => {
            let r = forge.repo(repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let refs = crate::refs::BareRefs::new(&r);
            let head = refs.resolve(git_ref)?;
            if head.as_deref() != Some(sha) {
                crate::wake::when_green_lapsed(&forge.root, &w, "its head moved before its CI passed; ask again on the new head");
                return Ok(None);
            }
            match add_inner(forge, repo, &[git_ref.to_string()], false, &w.by, w.on_behalf_of.as_deref(), false) {
                Ok((mut added, _)) => {
                    crate::forge::mark_queue_dirty(&forge.root.dir, repo);
                    Ok(added.pop())
                }
                Err(e) => {
                    crate::wake::when_green_lapsed(&forge.root, &w, &format!("its CI passed, but mf could not queue it: {e:#}"));
                    Ok(None)
                }
            }
        }
        _ => {
            crate::wake::when_green_lapsed(&forge.root, &w, &format!("its own CI {status} on {}; the request lapses, and mf ci run asks again", &sha[..12.min(sha.len())]));
            Ok(None)
        }
    }
}

/// The queue read's sweep of `--when-green` requests (mf-6ub): apply one whose head already has a
/// concluded CI note (the race with a run concluding, or a verdict a restart lost), and lapse one
/// whose head moved or whose branch is gone, telling its requester. `heads` is the repo's branch
/// ref to head, as the queue read it.
pub fn sweep_when_green(forge: &Forge, repo: &str, heads: &std::collections::HashMap<String, String>) -> Result<()> {
    let r = forge.repo(repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let ci = crate::ci_results::CiNotes::new(forge, &r);
    for w in when_green_requests(forge)?.into_iter().filter(|w| w.repo == repo) {
        let Some(head) = heads.get(&w.git_ref) else {
            if let Some(w) = take_when_green(forge, repo, &w.git_ref, &w.sha)? {
                crate::wake::when_green_lapsed(&forge.root, &w, "its branch is gone; the request lapses");
                crate::forge::mark_queue_dirty(&forge.root.dir, repo);
            }
            continue;
        };
        if head != &w.sha {
            if let Some(w) = take_when_green(forge, repo, &w.git_ref, &w.sha)? {
                crate::wake::when_green_lapsed(&forge.root, &w, &format!("its head moved to {}; ask again on the new head", &head[..12.min(head.len())]));
                crate::forge::mark_queue_dirty(&forge.root.dir, repo);
            }
            continue;
        }
        // Its CI concluded while the request was being recorded (or no run's verdict path reached
        // it): apply that verdict now, rather than show "queues when its CI passes" under green.
        if let Ok(Some(n)) = ci.result(&w.sha)
            && n.sha == w.sha
            && matches!(n.status.as_str(), "pass" | "fail" | "error")
            && let Err(e) = when_green_ci(forge, repo, &w.git_ref, &w.sha, &n.status)
        {
                    eprintln!("mf queue: {repo}: applying a --when-green request: {e:#}");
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
        crate::forge::mark_queue_dirty(&forge.root.dir, repo);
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
fn squash(repo: &Path, head: &str, base: &str, main: Option<&str>, below: Option<&str>) -> Result<std::result::Result<String, Vec<String>>> {
    let git = |args: &[&str]| std::process::Command::new("git").arg("--git-dir").arg(repo).args(args).output().context("running git");
    let below = below.filter(|b| git::is_ancestor(repo, b, head).unwrap_or(false));
    // Stacked: merge onto a throwaway commit holding `base`'s files whose only parent is `below`,
    // so the merge base git finds is `below` (merge-tree's --merge-base needs git 2.40, newer than
    // the git mf runs with). The candidate is made on `base` itself afterwards, from the tree.
    let onto = match below {
        Some(b) => {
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
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        }
        None => base.to_string(),
    };
    let o = git(&["merge-tree", "--write-tree", "--name-only", "--no-messages", &onto, head])?;
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    let mut lines = out.lines();
    let tree = lines.next().unwrap_or("").trim().to_string();
    match o.status.code() {
        Some(0) => {}
        Some(1) => return Ok(Err(lines.filter(|l| !l.is_empty()).map(str::to_string).collect())),
        _ => bail!("git merge-tree: {}", String::from_utf8_lossy(&o.stderr).trim()),
    }
    // The branch's own commits, leaving out any main already has by content (a branch that carried
    // copies of commits since squashed onto main listed them again, mf-cu4).
    // Stacked: only its own commits; the lower branch's are in its own candidate's message.
    let o = match (below, main) {
        (Some(b), _) => git(&["log", "--reverse", "--no-merges", "--format=%H", &format!("{b}..{head}")])?,
        (None, Some(m)) => git(&["log", "--reverse", "--no-merges", "--cherry-pick", "--right-only", "--format=%H", &format!("{m}...{head}")])?,
        (None, None) => git(&["log", "--reverse", "--no-merges", "--format=%H", head])?,
    };
    let commits: Vec<String> = String::from_utf8_lossy(&o.stdout).lines().map(str::to_string).collect();
    let field = |c: &str, f: &str| -> Result<String> { Ok(String::from_utf8_lossy(&git(&["log", "-1", &format!("--format={f}"), c])?.stdout).trim_end().to_string()) };
    let mut msg = String::new();
    let mut authors: Vec<(String, String)> = vec![];
    // The subject is the last commit's title, which says what the branch ended as (Alex, mf-cu4: a
    // first commit's "protocol 37" landed though a later one renumbered it to 36).
    let last = match commits.last() {
        Some(c) => field(c, "%s")?,
        None => String::new(),
    };
    for (k, c) in commits.iter().enumerate() {
        let (subject, body) = (field(c, "%s")?, field(c, "%b")?);
        if k == 0 {
            msg.push_str(&last);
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
        let a = (field(c, "%an")?, field(c, "%ae")?);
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
    let (an, ae) = authors.first().cloned().unwrap_or_else(|| ("microforge".into(), "mf@localhost".into()));
    let mut c = std::process::Command::new("git");
    c.arg("--git-dir").arg(repo).args(["commit-tree", &tree, "-p", base, "-F", "-"]);
    c.env("GIT_AUTHOR_NAME", an).env("GIT_AUTHOR_EMAIL", ae).env("GIT_COMMITTER_NAME", "microforge").env("GIT_COMMITTER_EMAIL", "mf@localhost");
    c.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = c.spawn().context("running git commit-tree")?;
    std::io::Write::write_all(child.stdin.as_mut().context("git commit-tree's stdin")?, msg.as_bytes())?;
    let o = child.wait_with_output()?;
    if !o.status.success() {
        bail!("git commit-tree: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(Ok(String::from_utf8_lossy(&o.stdout).trim().to_string()))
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
/// and isn't queued again: (repo, ref, why). mf queue shows it (mf-ab8): a branch dropped for a
/// conflict otherwise just left the queue.
pub fn drops(forge: &Forge) -> Vec<(String, String, String, String)> {
    let q = load(forge).unwrap_or_default();
    let mut latest: std::collections::HashMap<(String, String), &Entry> = Default::default();
    for e in &q {
        let k = (e.repo.clone(), e.git_ref.clone());
        if latest.get(&k).is_none_or(|o| o.id < e.id) {
            latest.insert(k, e);
        }
    }
    latest.into_values().filter(|e| e.state == "dropped").map(|e| (e.repo.clone(), e.git_ref.clone(), e.why.clone(), e.head.clone().or(e.sha.clone()).unwrap_or_default())).collect()
}

/// Entries per repo stacked into one batch (mf-myo.1), adaptive per repo (mf-dd7): between
/// two and 32, 8 for a repo with no batch history.
const BATCH_MIN: usize = 2;
const BATCH_MAX: usize = 32;
const BATCH_DEFAULT: usize = 8;

#[derive(Debug, Clone)]
struct BatchSize {
    /// The size the next batch starts at.
    size: usize,
    /// The size of the batch now being searched, kept while a failure is searched.
    current: Option<usize>,
    /// Whether a branch of that batch has been dropped.
    failed: bool,
}

/// AIMD: a pass grows the next batch by half, a failure halves it, within the bounds.
fn next_batch_size(size: usize, passed: bool) -> usize {
    if passed { (size + size / 2).min(BATCH_MAX) } else { (size / 2).max(BATCH_MIN) }
}

/// A new repo's first batch size, from the recent pass rate of its batches: a repo whose batches
/// usually pass can test more at once, one whose batches often fail starts smaller because each
/// failure costs a bisection. With no history, 8, the size mf used before this was adaptive.
fn starting_batch_size(forge: &Forge, repo: &str) -> Result<usize> {
    let c = db(forge)?;
    let mut st = c.prepare("SELECT passed FROM queue_batch_history WHERE repo = ?1 ORDER BY id DESC LIMIT 20")?;
    let outcomes: Vec<bool> = st.query_map([repo], |r| Ok(r.get::<_, i64>(0)? != 0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    if outcomes.is_empty() {
        return Ok(BATCH_DEFAULT);
    }
    let passed = outcomes.iter().filter(|p| **p).count();
    let size = ((passed as f64 / outcomes.len() as f64) * BATCH_MAX as f64).round() as usize;
    Ok(size.clamp(BATCH_MIN, BATCH_MAX))
}

fn load_batch_size(forge: &Forge, repo: &str) -> Result<BatchSize> {
    let c = db(forge)?;
    let row: Option<(i64, Option<i64>, i64)> = c
        .query_row("SELECT size, current, failed FROM queue_batch_size WHERE repo = ?1", [repo], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    if let Some((size, current, failed)) = row {
        return Ok(BatchSize {
            size: (size as usize).clamp(BATCH_MIN, BATCH_MAX),
            current: current.map(|n| (n as usize).clamp(BATCH_MIN, BATCH_MAX)),
            failed: failed != 0,
        });
    }
    let size = starting_batch_size(forge, repo)?;
    // The queue page and the step can both be the first to ask; whichever wins, both read one row.
    c.execute("INSERT OR IGNORE INTO queue_batch_size (repo, size, current, failed) VALUES (?1, ?2, NULL, 0)", rusqlite::params![repo, size as i64])?;
    Ok(BatchSize { size, current: None, failed: false })
}

fn save_batch_size(forge: &Forge, repo: &str, s: &BatchSize) -> Result<()> {
    let c = db(forge)?;
    c.execute(
        "INSERT INTO queue_batch_size (repo, size, current, failed) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(repo) DO UPDATE SET size = excluded.size, current = excluded.current, failed = excluded.failed",
        rusqlite::params![repo, s.size as i64, s.current.map(|n| n as i64), s.failed as i64],
    )?;
    Ok(())
}

fn record_batch_size(forge: &Forge, repo: &str, size: usize, passed: bool) -> Result<()> {
    let c = db(forge)?;
    c.execute(
        "INSERT INTO queue_batch_history (repo, at, size, passed) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![repo, chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true), size as i64, passed as i64],
    )?;
    c.execute(
        "DELETE FROM queue_batch_history WHERE repo = ?1 AND id NOT IN
           (SELECT id FROM queue_batch_history WHERE repo = ?1 ORDER BY id DESC LIMIT 20)",
        [repo],
    )?;
    Ok(())
}

/// The size a repo's batch is (or would be): what `mf queue` and the page show.
pub fn batch_size(forge: &Forge, repo: &str) -> usize {
    load_batch_size(forge, repo).map(|s| s.current.unwrap_or(s.size)).unwrap_or(BATCH_DEFAULT)
}

/// Record a finished batch: the size it ran at, and whether it passed. The next batch grows or
/// halves as AIMD says.
fn finish_batch_size(forge: &Forge, repo: &str, s: &mut BatchSize, failed: bool) -> Result<()> {
    let Some(cur) = s.current else { return Ok(()) };
    record_batch_size(forge, repo, cur, !failed)?;
    s.size = next_batch_size(cur, !failed);
    s.current = None;
    s.failed = false;
    save_batch_size(forge, repo, s)?;
    Ok(())
}

/// Where an entry's candidate is kept, so its commit lives while it's tested.
fn cand_ref(e: &Entry) -> String {
    format!("refs/mf/queue/{}", e.id)
}

fn set_ref(refs: &dyn Refs, name: &str, sha: Option<&str>) {
    let _ = refs.swap(name, sha, None, "mf merge queue: candidate");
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
    let mut cands: Vec<(&str, usize, &str, Option<&CiNote>)> = vec![];
    let mut next = vec![];
    for (_, full, place, e) in entries {
        match e.sha.as_deref().filter(|_| e.state == "rebased") {
            Some(cand) => cands.push((full, *place, cand, notes.get(cand).filter(|n| n.sha == cand))),
            None => next.push(json!({ "place": place, "ref": full })),
        }
    }
    let st = |k: usize| cands[k].3.map(|n| n.status.as_str());
    // The bisection step 5 runs, read back from what the candidates' notes say: everything up to
    // the highest pass is known, the first failure above it brackets the rest, and the middle of
    // that is being tested. A failure directly on a pass (or main) is step 3's to drop.
    let lo = (0..cands.len()).rev().find(|&k| st(k) == Some("pass")).map_or(0, |p| p + 1);
    let fail = (lo..cands.len()).find(|&k| matches!(st(k), Some("fail") | Some("error")));
    let run = match fail {
        Some(f) if f > lo => Some(lo + (f - lo - 1) / 2),
        Some(_) => None,
        None => cands.len().checked_sub(1),
    };
    let mut branches = vec![];
    for (k, (full, place, cand, note)) in cands.iter().enumerate() {
        let jobs: Vec<Value> = note.map(|n| n.jobs.iter().map(|j| job_json(repo, n, j)).collect()).unwrap_or_default();
        let state = match st(k) {
            Some("pass") => "passed",
            Some("fail") | Some("error") => "failed",
            Some(s) => s,
            None if Some(k) == run => "testing",
            None => "in the batch",
        };
        branches.push(json!({
            "place": place,
            "ref": full,
            "candidate": cand,
            "ci": st(k),
            "run": note.map(|n| n.run),
            "state": state,
            "jobs": jobs,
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
        json!({ "from": from, "to": { "place": cands[f].1, "ref": cands[f].0 } })
    });
    let suspect = fail.map(|_| json!({ "place": cands[lo].1, "ref": cands[lo].0, "candidate": cands[lo].2 }));
    json!({ "batch": branches, "batch_size": size, "testing": testing, "bisect": bisect, "suspect": suspect, "next": next })
}

/// One job of a candidate's run for the queue page: its own state (a running job whose box hasn't
/// started is queued for room) and its times, waiting and running apart (mf-og6). The live box
/// start comes from the worker while the job runs; the note keeps it once it has ended.
fn job_json(repo: &str, note: &CiNote, j: &crate::base::JobResult) -> Value {
    let box_started = j.box_started.clone().or_else(|| crate::ci::job_box_started(repo, note.run, &j.job));
    let state = match j.status.as_str() {
        "pass" => "passed",
        "fail" | "error" => "failed",
        "running" if box_started.is_none() => "queued for room",
        "running" => "running",
        "queued" => "queued",
        other => other,
    };
    json!({
        "job": j.job,
        "status": j.status,
        "state": state,
        "summary": j.summary,
        "started": j.started,
        "box_started": box_started,
        "waited_s": j.waited_s,
        "ran_s": j.ran_s,
        "duration_s": j.duration_s,
        "run": j.run,
    })
}

/// One step of each repo's queue.
pub fn step(forge: &Forge) -> Result<()> {
    let _g = FILE.lock().unwrap();
    let mut q = load(forge)?;
    let before = q.clone();
    let repos: Vec<String> = {
        let mut r: Vec<String> = q.iter().filter(|e| e.open()).map(|e| e.repo.clone()).collect();
        r.sort();
        r.dedup();
        r
    };
    for name in repos {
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
fn drop_entry(forge: &Forge, name: &str, seams: &QueueSeams, repo: &Path, e: &mut Entry, why: String) {
    drop_with(forge, name, seams, repo, e, why, serde_json::json!({}));
}

/// Drop `e`, telling its owner why, with `more` (a failed run's number and jobs) in the message.
fn drop_with(forge: &Forge, name: &str, seams: &QueueSeams, repo: &Path, e: &mut Entry, why: String, more: serde_json::Value) {
    let refs = seams.refs;
    let changes = seams.changes;
    set_ref(refs, &cand_ref(e), None);
    e.state = "dropped".into();
    e.why = why.clone();
    let sha = refs.resolve(&e.git_ref).ok().flatten().or_else(|| e.head.clone()).unwrap_or_default();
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
    let changes = crate::change_requests::MfChangeRequests::new(forge, repo, &r);
    let approvals = crate::approvals::MfApprovals::new(&forge.root);
    let seams = QueueSeams { refs: &refs, ci: &ci, changes: &changes, approvals: &approvals };
    drop_entry(forge, repo, &seams, &r, e, format!("its author owned the batch's failure: {why}"));
    let e = e.clone();
    save_changed(forge, &[&e])?;
    crate::forge::mark_queue_dirty(&forge.root.dir, repo);
    Ok(e)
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
    let mut after_run = false;
    for raw in line.split_whitespace() {
        let mut tok = raw.to_string();
        if after_run {
            tok = replace_digit_runs(&tok, "<n>");
        }
        tok = replace_run_digits(&tok);
        let core = trim_edges(&tok);
        if is_time(core) {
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
/// Infrastructure is wider than mf's setup (mf-wbi.1): a job that errored rather than failed (its
/// box couldn't start or get room, "gateway spawn: not started", a runner that died) says nothing
/// about the candidate either. Only a job that ran and failed is the candidate's.
fn mf_setup_only(n: &crate::base::CiNote) -> bool {
    let bad: Vec<&crate::base::JobResult> = n.jobs.iter().filter(|j| !matches!(j.status.as_str(), "pass" | "skipped")).collect();
    !bad.is_empty() && bad.iter().all(|j| j.mf_setup == Some(true) || j.status == "error")
}

/// Queues a run of `e`'s candidate for CI, once: a candidate already in the spool isn't spooled
/// again (the queue steps every few seconds).
fn spool_candidate(forge: &Forge, e: &Entry) -> Result<()> {
    let cand = e.sha.clone().unwrap_or_default();
    let c = crate::store::open(&forge.root.dir)?;
    if crate::store::spool_holds(&c, &e.repo, &cand)? {
        return Ok(());
    }
    let job = crate::hooks::Job { repo: e.repo.clone(), git_ref: e.git_ref.clone(), sha: cand, pushed_by: "mf-queue".into(), on_behalf_of: None, scheduled: vec![] };
    crate::hooks::spool_job(&forge.root.dir, &job)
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
    let changes = crate::change_requests::MfChangeRequests::new(forge, name, &repo);
    let approvals = crate::approvals::MfApprovals::new(&forge.root);
    let seams = QueueSeams { refs, ci, changes: &changes, approvals: &approvals };
    step_repo_with(forge, name, &seams, q, idx)
}

fn step_repo_with(forge: &Forge, name: &str, seams: &QueueSeams, q: &mut [Entry], idx: &[usize]) -> Result<()> {
    let repo = forge.repo(name).map_err(|x| anyhow::anyhow!("{x:?}"))?;
    let refs = seams.refs;
    let ci = seams.ci;
    let changes = seams.changes;
    let approvals = seams.approvals;
    refs.sync()?;
    let mut batch = load_batch_size(forge, name)?;
    // Candidates left from a step before a restart are still that batch's: keep its size.
    if batch.current.is_none() && idx.iter().any(|&i| q[i].open() && q[i].state == "rebased") {
        batch.current = Some(batch.size);
        batch.failed = false;
        save_batch_size(forge, name, &batch)?;
    }
    // A candidate's CI as the queue counts it. A failure from a run that started before the entry
    // was queued is no verdict on it (mf-hss, 2026-12-06: a branch requeued after its run died of an
    // infrastructure fault, on a main that hadn't moved, got the same candidate and was dropped
    // again at once): it is run again, as if it had none.
    let ci_of = |sha: &str, added: &str| -> Result<Option<String>> {
        let n = ci.result(sha)?;
        Ok(n.filter(|n| n.sha == sha).filter(|n| n.status != "superseded").filter(|n| !(matches!(n.status.as_str(), "fail" | "error") && started_before(&n.started, added))).map(|n| n.status))
    };
    let mut main = refs.resolve(MAIN)?;
    // 1. The batch as it stands: from the front, the entries whose candidates stack on main and
    //    on each other, with what CI said of each.
    let mut chain: Vec<(usize, String, Option<String>)> = vec![];
    let mut below = main.clone();
    for &i in idx {
        let e = &mut q[i];
        if !e.open() {
            continue;
        }
        let Some(head) = refs.resolve(&e.git_ref)? else {
            drop_entry(forge, name, seams, &repo, e, "the branch is gone".into());
            continue;
        };
        if let Some(m) = &main
            && git::is_ancestor(&repo, &head, m)?
        {
            set_ref(refs, &cand_ref(e), None);
                e.state = "merged".into();
                e.why = "already on main".into();
                continue;
            }
        let stacked = e.state == "rebased" && e.head.as_deref() == Some(head.as_str()) && e.base.is_some() && e.base == below;
        let Some(cand) = e.sha.clone().filter(|_| stacked) else { break };
        chain.push((i, cand.clone(), ci_of(&cand, &e.added)?));
        below = Some(cand);
    }
    // 2. A pass covers everything below it (it holds them): merge the front up to the highest pass.
    let passed = chain.iter().rposition(|(_, _, st)| st.as_deref() == Some("pass"));
    let mut merged = 0;
    if let Some(top) = passed {
        let covering = ci.result(&chain[top].1)?;
        for (i, cand, st) in &chain[..=top] {
            let e = &mut q[*i];
            // Covered by the batch's passing run: the gate reads each commit's own note, so it
            // gets one saying which run passed with it in.
            if st.as_deref() != Some("pass")
                && let Some(n) = &covering {
                    let mut own = n.clone();
                    own.sha = cand.clone();
                    own.git_ref = e.git_ref.clone();
                    own.summary = Some(format!("passed with its batch: run {} tested {}, which holds it", n.run, &chain[top].1[..12]));
                    ci.write(&own)?;
                }
            let head = refs.resolve(&e.git_ref)?.unwrap_or_default();
            if *cand != head {
                refs.swap(&e.git_ref, Some(cand), Some(&head), "mf merge queue: the tested candidate")?;
            }
            let p = Principal { user: e.on_behalf_of.clone().unwrap_or_else(|| e.by.clone()), role: Role::Agent, agent: e.on_behalf_of.as_ref().map(|_| e.by.clone()), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
            match forge.merge_with(&p, &e.repo, &e.git_ref, approvals, changes) {
                Ok(_) => {
                    set_ref(refs, &cand_ref(e), None);
                    e.state = "merged".into();
                    e.why = format!("merged {}", &cand[..12]);
                    main = Some(cand.clone());
                    merged += 1;
                    clear_streak(forge, name);
                }
                Err(x) => {
                    drop_entry(forge, name, seams, &repo, e, format!("the merge was refused: {x:?}"));
                    break;
                }
            }
        }
    }
    // A whole batch that passed: the next one grows by half (mf-dd7), and may start this step.
    if !chain.is_empty() && passed == Some(chain.len() - 1) && merged == chain.len() {
        let failed = batch.failed;
        finish_batch_size(forge, name, &mut batch, failed)?;
    }
    // 3. A failure directly on a pass (or on main) is that branch's own: drop it alone. The ones
    //    above it are rebuilt without it below. A run that failed only on mf's own setup (mf-cgr) is
    //    no verdict on the candidate: it is tested once more before it is dropped, saying why.
    let mut retesting: Option<usize> = None;
    let rest = &chain[merged.min(chain.len())..];
    if let Some(f) = rest.iter().position(|(_, _, st)| matches!(st.as_deref(), Some("fail") | Some("error")))
        && f == 0 {
            let (i, cand, _) = &rest[0];
            let note = ci.result(cand)?.filter(|n| &n.sha == cand);
            let (why, more) = failed_run(cand, note.as_ref());
            let e = &mut q[*i];
            let mf_only = note.as_ref().is_some_and(mf_setup_only);
            if mf_only && e.retests == 0 {
                e.retests = 1;
                e.why = format!("{why}; that is mf's own setup, so its candidate is tested again once");
                spool_candidate(forge, e)?;
                // Said once to the queuer and the owner: it is requeued by itself, nothing to do yet.
                let sha = e.head.clone().or(e.sha.clone()).unwrap_or_default();
                let mut body = more.clone();
                body["why"] = serde_json::json!(e.why);
                body["requeued"] = serde_json::json!(true);
                crate::wake::queue_notice(&forge.root, "queue_requeued", name, &e.git_ref, &sha, &e.by, body);
                retesting = Some(*i);
            } else if mf_only {
                // Its retest hasn't run yet (its row is still in the spool, or a worker has it):
                // wait for that run's verdict, not the old failure's.
                let c = crate::store::open(&forge.root.dir)?;
                if crate::store::spool_holds(&c, &e.repo, cand)? {
                    e.why = format!("{why}; that is mf's own setup, and its retest waits for a worker");
                    retesting = Some(*i);
                } else {
                    drop_with(forge, name, seams, &repo, e, format!("{why}; mf's own setup again after a retest"), more);
                }
            } else {
                drop_with(forge, name, seams, &repo, e, why, more);
            }
        }
    // 4. The open entries' candidates, stacked on main and each other: kept while they still
    //    stand on that, rebuilt where they don't (no CI yet: step 5 decides which run).
    let mut base = main.clone();
    // The heads of the entries stacked below, nearest last. A branch may be stacked on any of them,
    // not only the one directly below it (mf-gxe, 2026-12-09: mf-7ki sat on mf-em5 with mf-gc2 and
    // mf-j9m queued between them, and was dropped "conflicts with main"): with only the entry
    // directly below as `below`, its squash brought in changes the entries between already had.
    let mut heads: Vec<String> = vec![];
    let mut ahead = 0usize;
    let mut stack: Vec<usize> = vec![];
    let cap = batch.current.unwrap_or(batch.size);
    let open: Vec<usize> = idx.iter().copied().filter(|&i| q[i].open()).take(cap).collect();
    if !open.is_empty() && batch.current.is_none() {
        batch.current = Some(batch.size);
        batch.failed = false;
    }
    // A batch whose run has started doesn't grow (mf-49m, Alex 2026-12-13): a branch queued since
    // waits for the next batch, so no second run starts beside the first for one more branch. A
    // branch queued with --first still joins at once.
    let spool = crate::store::open(&forge.root.dir)?;
    let mut in_flight = false;
    for i in open {
        let e = &mut q[i];
        if in_flight && e.state == "queued" && !e.first {
            e.why = "waiting for the next batch: the one ahead of it is under test".into();
            continue;
        }
        let Some(head) = refs.resolve(&e.git_ref)? else {
            drop_entry(forge, name, seams, &repo, e, "the branch is gone".into());
            continue;
        };
        // The nearest entry below whose head this branch holds: its head is the merge base its
        // squash needs, since everything between is already in `base`'s tree.
        let below = heads.iter().rev().find(|h| git::is_ancestor(&repo, h, &head).unwrap_or(false));
        let kept = e.state == "rebased" && e.head.as_deref() == Some(head.as_str()) && e.base == base && e.sha.is_some();
        if !kept {
            let cand = match &base {
                None => head.clone(),
                // Already one commit on its base: its own commit, and its CI counts, unless the repo
                // has `on: merge_queue` workflows its branch runs didn't run.
                Some(b) if one_commit_on(&repo, &head, b) && !crate::ci::workflow_files(&repo, &head).is_ok_and(|f| crate::workflow::has_merge_queue(&f)) => head.clone(),
                Some(b) => match squash(&repo, &head, b, main.as_deref(), below.map(String::as_str))? {
                    Ok(new) => new,
                    Err(files) => {
                        let on = if ahead > 0 { format!(" (with the {ahead} branch(es) ahead of it in the queue)") } else { String::new() };
                        drop_entry(forge, name, seams, &repo, e, format!("conflicts with main: {}{on}", files.join(", ")));
                        continue;
                    }
                },
            };
            set_ref(refs, &cand_ref(e), Some(&cand));
            e.state = "rebased".into();
            e.head = Some(head.clone());
            e.base = base.clone();
            e.sha = Some(cand);
        }
        let cand = e.sha.clone().unwrap_or_default();
        reuse_head_ci(ci, &repo, e, &head, &cand)?;
        base = e.sha.clone();
        if let Some(c) = e.sha.as_deref() {
            in_flight |= matches!(ci_of(c, &e.added)?.as_deref(), Some("queued") | Some("running")) || crate::store::spool_holds(&spool, name, c)?;
        }
        heads.push(head);
        ahead += 1;
        stack.push(i);
    }
    // 5. Which candidate runs CI: the top of the stack; after a failure, halfway between the
    //    highest known pass (or main) and the lowest known failure, until they meet (step 3).
    let st: Vec<Option<String>> = stack.iter().map(|&i| ci_of(q[i].sha.as_deref().unwrap_or_default(), &q[i].added)).collect::<Result<_>>()?;
    let lo = st.iter().rposition(|s| s.as_deref() == Some("pass")).map_or(0, |p| p + 1);
    // The top decides (mf-49m): a run below that fails while one above it is still going starts no
    // search; the run above's verdict does. A run below that passes still merges (step 2).
    let pending = |s: &Option<String>| matches!(s.as_deref(), Some("queued") | Some("running"));
    let fail = st.iter().enumerate().skip(lo).find(|(k, s)| matches!(s.as_deref(), Some("fail") | Some("error")) && !st[k + 1..].iter().any(pending)).map(|(k, _)| k);
    let run = match fail {
        // The unproven ones are lo..f: test their middle.
        Some(f) if f > lo => Some(lo + (f - lo - 1) / 2),
        Some(_) => None, // the failure sits on a pass: step 3 drops it next time round
        None => stack.len().checked_sub(1),
    };
    // A failed batch is its authors' to own first (mf-26o, Alex 2026-12-12): each branch's owner
    // hears once which run failed, on what, and how to own it (mf own); the search waits
    // claim_wait_s for that before it starts. An owned branch is dropped and the rest retested.
    let mut claiming: Option<u64> = None;
    // Only the top run's failure: the search's own steps below it are no new failure to hear of
    // or to wait on (review of mf-26o).
    if let Some(f) = fail.filter(|&f| f > lo && f + 1 == stack.len()) {
        let cand = q[stack[f]].sha.clone().unwrap_or_default();
        // Kept in mf.db, so a restart neither tells again nor waits again.
        let first = crate::store::queue_failure_seen(&crate::store::open(&forge.root.dir)?, name, &cand, chrono::Utc::now().timestamp())?;
        if first.0 {
            let note = ci.result(&cand)?.filter(|n| n.sha == cand);
            let (said, more) = failed_run(&cand, note.as_ref());
            let branches: Vec<String> = stack[lo..=f].iter().map(|&i| q[i].git_ref.trim_start_matches("refs/heads/").to_string()).collect();
            for &i in &stack[lo..=f] {
                let e = &q[i];
                let branch = e.git_ref.trim_start_matches("refs/heads/");
                let mut body = json!({ "why": said, "branches": branches, "own": format!("mf own {branch} -m \"<why it was yours>\"") });
                if let (Some(b), Some(m)) = (body.as_object_mut(), more.as_object()) {
                    b.extend(m.clone());
                }
                let head = refs.resolve(&e.git_ref).ok().flatten().unwrap_or_default();
                crate::wake::event(&forge.root, "batch_failed", name, &e.git_ref, &head, body);
            }
        }
        let wait = crate::repoconf::RepoConfig::load(&repo).map(|c| c.claim_wait_s).unwrap_or(0);
        let age = (chrono::Utc::now().timestamp() - first.1).max(0) as u64;
        if age < wait {
            claiming = Some(wait - age);
        }
    }
    let run = if claiming.is_some() { None } else { run };
    // The linger (mf-49m): a batch's first run waits batch_linger_s after its newest branch joined,
    // so branches queued together share one run. --first skips it.
    let linger = crate::repoconf::RepoConfig::load(&repo).map(|c| c.batch_linger_s).unwrap_or(0);
    let lingering: Option<u64> = (linger > 0 && fail.is_none() && !stack.iter().any(|&i| q[i].first))
        .then(|| stack.iter().filter_map(|&i| chrono::DateTime::parse_from_rfc3339(&q[i].added).ok()).max())
        .flatten()
        .map(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds().max(0) as u64)
        .filter(|&age| age < linger)
        .map(|age| linger - age);
    for (k, &i) in stack.iter().enumerate() {
        let n = stack.len();
        let e = &mut q[i];
        // In words about the branch and its batch, never commits or "candidates" (Alex,
        // 2026-12-12: "this copy is just total nonsense"), and short for any size of batch: the
        // batch block on the page lists its branches once.
        let bisecting = fail.is_some();
        e.why = match st[k].as_deref() {
            _ if claiming.is_some() && fail.is_some_and(|f| k >= lo && k <= f) => format!("the batch of {n} failed; its branches' authors have {}s to own the failure (mf own <branch> -m <why>) before the search for it starts", claiming.unwrap_or(0)),
            Some("pass") => "passed with its batch; merging".to_string(),
            Some("fail") | Some("error") if retesting == Some(i) => e.why.clone(),
            Some("fail") | Some("error") => format!("the batch of {n} failed; finding which branch broke it"),
            Some(_) if bisecting => format!("retesting the first {} of {n} to find which branch broke the batch", k + 1),
            Some(_) => format!("testing the batch of {n}"),
            None if Some(k) == run && !bisecting && lingering.is_some() => format!("the batch of {n}: its test starts in {}s, once more branches have had a moment to join it", lingering.unwrap_or(0)),
            None if Some(k) == run => {
                // Once: it has no CI note until a worker starts it, and the queue steps every few
                // seconds (2026-12-06: 459 copies of two candidates piled up, and every page that
                // lists the spool took a minute).
                spool_candidate(forge, e)?;
                if bisecting { format!("retesting the first {} of {n}: waiting for a CI slot", k + 1) } else { format!("the batch of {n}: its test is waiting for a CI slot") }
            }
            None if run.is_some_and(|r| k < r) => format!("in the batch of {n} under test"),
            None if bisecting => "waiting while the batch is searched for the branch that broke it".to_string(),
            None => format!("in the batch of {n} under test"),
        };
    }
    // The batch is over once none of its candidates is left and no run of it is queued or
    // running: record its pass or failure, and set the next batch's size. While a failure is
    // searched its current size stays.
    let failed = batch.failed || idx.iter().any(|&i| q[i].state == "dropped");
    let spool = crate::store::open(&forge.root.dir)?;
    let mut in_flight = false;
    for &i in idx {
        if !q[i].open() {
            continue;
        }
        let Some(cand) = q[i].sha.as_deref() else { continue };
        if matches!(ci_of(cand, &q[i].added)?.as_deref(), Some("queued") | Some("running")) || crate::store::spool_holds(&spool, name, cand)? {
            in_flight = true;
            break;
        }
    }
    let rebased_open = idx.iter().any(|&i| q[i].open() && q[i].state == "rebased");
    if batch.current.is_some() && !rebased_open && !in_flight {
        finish_batch_size(forge, name, &mut batch, failed)?;
    } else {
        batch.failed = failed;
        save_batch_size(forge, name, &batch)?;
    }
    Ok(())
}

/// mf serve's queue worker: a step every few seconds.
pub fn spawn(forge: std::sync::Arc<Forge>) {
    std::thread::spawn(move || loop {
        crate::serve_lock::as_leader(|| {
            if let Err(e) = step(&forge) {
                eprintln!("mf merge queue: {e:#}");
            }
        });
        std::thread::sleep(Duration::from_secs(3));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;

    #[test]
    fn a_squash_is_titled_by_its_last_commit_and_leaves_out_what_main_has() {
        // mf-cu4: a branch carrying a copy of a commit main already has (by content) lists it no more.
        let d = tempfile::tempdir().unwrap();
        let w = d.path();
        let g = |args: &[&str]| {
            let o = std::process::Command::new("git").arg("-C").arg(w).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        g(&["init", "-q", "-b", "main"]);
        std::fs::write(w.join("a"), "a").unwrap();
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "base"]);
        g(&["checkout", "-q", "-b", "topic"]);
        std::fs::write(w.join("x"), "x").unwrap();
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "already landed elsewhere"]);
        let x = g(&["rev-parse", "HEAD"]);
        std::fs::write(w.join("y"), "y").unwrap();
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "first of its own", "-m", "Its body."]);
        std::fs::write(w.join("z"), "z").unwrap();
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "what it ended as"]);
        let head = g(&["rev-parse", "HEAD"]);
        g(&["checkout", "-q", "main"]);
        g(&["cherry-pick", &x]);
        let main = g(&["rev-parse", "HEAD"]);
        let repo = w.join(".git");
        let cand = squash(&repo, &head, &main, Some(&main), None).unwrap().unwrap();
        let msg = g(&["log", "-1", "--format=%B", &cand]);
        assert!(msg.starts_with("what it ended as\n"), "titled by its last commit: {msg}");
        assert!(msg.contains("first of its own") && msg.contains("Its body."), "{msg}");
        assert!(!msg.contains("already landed elsewhere"), "main has that one: {msg}");
        assert!(msg.contains("2 commits"), "{msg}");
    }

    use crate::testfx::fx;

    /// The queue's helpers on the shared fixture.
    trait Queue {
        fn queue(&self, branch: &str);
        fn entry(&self, branch: &str) -> Entry;
        fn spooled(&self, sha: &str) -> i64;
    }

    impl Queue for crate::testfx::Fx {
        fn queue(&self, branch: &str) {
            add(&self.forge, &self.owner, "r", &[branch.to_string()], true).unwrap();
        }
        fn entry(&self, branch: &str) -> Entry {
            load(&self.forge).unwrap().into_iter().filter(|e| e.git_ref == format!("refs/heads/{branch}")).max_by_key(|e| e.id).unwrap()
        }
        fn spooled(&self, sha: &str) -> i64 {
            db(&self.forge).unwrap().query_row("SELECT COUNT(*) FROM spool WHERE sha = ?1 AND pushed_by = 'mf-queue'", [sha], |r| r.get(0)).unwrap()
        }
    }

    /// Run one queue step for repo "r" through the given seam adapters (in-memory fakes in tests).
    fn step_with_seams(f: &crate::testfx::Fx, refs: &dyn Refs, ci: &dyn CiResults) {
        let _g = FILE.lock().unwrap();
        let mut q = load(&f.forge).unwrap();
        let before = q.clone();
        let idx: Vec<usize> = q.iter().enumerate().filter(|(_, e)| e.open() && e.repo == "r").map(|(i, _)| i).collect();
        if idx.is_empty() {
            return;
        }
        step_repo(&f.forge, "r", refs, ci, &mut q, &idx).unwrap();
        let changed: Vec<&Entry> = q.iter().zip(before.iter()).filter(|(a, b)| a != b).map(|(a, _)| a).collect();
        if !changed.is_empty() {
            save_changed(&f.forge, &changed).unwrap();
        }
    }

    #[test]
    fn a_fake_refs_and_ci_adapter_drive_a_queue_drop() {
        use crate::ci_results::testing::MemoryCi;
        use crate::refs::testing::MemoryRefs;
        let f = fx();
        let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
        let head = f.commit("agent/fake", Some("main"), "fake");
        f.queue("agent/fake");
        let refs = MemoryRefs::new();
        refs.put(MAIN, &main);
        refs.put("refs/heads/agent/fake", &head);
        let ci = MemoryCi::new();
        step_with_seams(&f, &refs, &ci);
        let e = f.entry("agent/fake");
        let cand = e.sha.clone().unwrap();
        assert_eq!(e.state, "rebased", "{e:?}");
        assert!(refs.syncs.get() > 0, "the queue synced through the Refs adapter");
        assert!(ci.reads.get() > 0, "the queue read CI through the CiResults adapter");
        assert_eq!(refs.get(&cand_ref(&e)).as_deref(), Some(cand.as_str()), "the candidate ref lives through the fake");
        let n: CiNote = serde_json::from_value(serde_json::json!({
            "status": "fail", "run": 9, "sha": cand, "ref": "refs/heads/agent/fake",
            "started": "2999-01-01T00:00:00Z", "log": "mf ci log 9",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "fail", "summary": "fake CI failed" }],
        }))
        .unwrap();
        ci.put(n);
        step_with_seams(&f, &refs, &ci);
        let e = f.entry("agent/fake");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert!(e.why.contains("fake CI failed"), "{}", e.why);
        assert_eq!(refs.get(&cand_ref(&e)), None, "the drop removed the candidate through the fake");
        assert_eq!(refs.get("refs/heads/agent/fake").as_deref(), Some(head.as_str()), "the branch was left where it was");
    }

    #[test]
    fn a_plain_fake_refs_adapter_drives_the_queue_and_its_config_lists_the_lost_checks() {
        use crate::adapters::{AdapterSpec, Catalog, RepoAdaptersConfig, resolve};
        use crate::ci_results::testing::MemoryCi;
        use crate::refs::testing::PlainRefs;
        let f = fx();
        let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
        let head = f.commit("agent/plain", Some("main"), "plain");
        f.queue("agent/plain");
        let refs = PlainRefs::new();
        refs.put(MAIN, &main);
        refs.put("refs/heads/agent/plain", &head);
        let ci = MemoryCi::new();
        step_with_seams(&f, &refs, &ci);
        let e = f.entry("agent/plain");
        assert_eq!(e.state, "rebased", "{e:?}");
        assert_eq!(refs.get(&cand_ref(&e)).as_deref(), e.sha.as_deref(), "the plain fake drove the queue step");
        let mut catalog = Catalog::mf();
        catalog.refs = vec![AdapterSpec::new("plain", <PlainRefs as Refs>::capabilities())];
        let cfg = RepoAdaptersConfig { refs: Some("plain".into()), ..Default::default() };
        let r = resolve("r", &cfg, &catalog).unwrap();
        assert_eq!(r.losses, vec!["push-time branch scopes", "LFS pointer check at push", "only mf lands to main"]);
    }

    /// Run one queue step for repo "r" through all four seam adapters.
    fn step_with_queue_seams(f: &crate::testfx::Fx, refs: &dyn Refs, ci: &dyn CiResults, changes: &dyn ChangeRequests, approvals: &dyn Approvals) {
        let _g = FILE.lock().unwrap();
        let mut q = load(&f.forge).unwrap();
        let before = q.clone();
        let idx: Vec<usize> = q.iter().enumerate().filter(|(_, e)| e.open() && e.repo == "r").map(|(i, _)| i).collect();
        if idx.is_empty() {
            return;
        }
        let seams = QueueSeams { refs, ci, changes, approvals };
        step_repo_with(&f.forge, "r", &seams, &mut q, &idx).unwrap();
        let changed: Vec<&Entry> = q.iter().zip(before.iter()).filter(|(a, b)| a != b).map(|(a, _)| a).collect();
        if !changed.is_empty() {
            save_changed(&f.forge, &changed).unwrap();
        }
    }

    #[test]
    fn the_queue_checks_human_only_merges_through_the_approvals_adapter_and_lands_through_changes() {
        use crate::approvals::testing::MemoryApprovals;
        use crate::approvals::{Approval, Proof};
        use crate::change_requests::testing::MemoryChanges;
        let f = fx();
        let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
        let head = f.commit_file("agent/human", Some("main"), ".mf/policy.toml", "human_only = []\n");
        f.note_on(&head, "refs/heads/agent/human", "pass", 41, "2999-01-01T00:00:00Z");
        f.queue("agent/human");
        let refs = crate::refs::BareRefs::new(&f.bare);
        let ci = crate::ci_results::CiNotes::new(&f.forge, &f.bare);
        let changes = MemoryChanges::new();
        let approvals = MemoryApprovals::pending();
        step_with_queue_seams(&f, &refs, &ci, &changes, &approvals);
        step_with_queue_seams(&f, &refs, &ci, &changes, &approvals);
        let e = f.entry("agent/human");
        assert_eq!(e.state, "dropped", "a human-only merge waits for the person's approval: {e:?}");
        assert!(e.why.contains("merge was refused") && e.why.contains("passkey"), "{}", e.why);
        assert_eq!(approvals.asks.borrow().len(), 1, "the queue asked the approvals adapter");
        assert!(approvals.asks.borrow()[0].text.contains("changing human-only paths"), "{:?}", approvals.asks.borrow());
        assert!(changes.landed.borrow().is_empty(), "nothing landed without approval");
        let said = changes.said.borrow();
        assert_eq!(said.len(), 1, "the change request was told why it was dropped");
        assert!(said[0].0 == "refs/heads/agent/human" && said[0].1.contains("merge was refused"), "{said:?}");
        drop(said);
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap().unwrap(), main, "main did not move");

        approvals.set(Approval::Approved(Proof { id: "passkey-proof".into() }));
        f.queue("agent/human");
        step_with_queue_seams(&f, &refs, &ci, &changes, &approvals);
        step_with_queue_seams(&f, &refs, &ci, &changes, &approvals);
        let e = f.entry("agent/human");
        assert_eq!(e.state, "merged", "the approved queue entry lands: {e:?}");
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap().unwrap(), head);
        let landed = changes.landed.borrow();
        assert_eq!(landed.len(), 1, "the change request was told it landed");
        assert_eq!((landed[0].0.as_str(), landed[0].1.as_str(), landed[0].2.as_str()), ("refs/heads/agent/human", head.as_str(), "alex"));
    }

    /// mf-01i.2: forge.merge's human-only check and review closing go through the seam traits,
    /// and the queue reaches the review/change/approval seams only through their traits.
    #[test]
    fn forge_merge_and_the_queue_reach_reviews_changes_and_approvals_through_their_traits() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let forge = std::fs::read_to_string(dir.join("forge.rs")).unwrap();
        let live_forge = forge.split("#[cfg(test)]\nmod tests").next().unwrap_or(&forge);
        for needle in ["passkeys::approval_for", "passkeys::approved_starting", "review::close", "review::for_commit"] {
            assert!(!live_forge.contains(needle), "forge.rs still reaches reviews/approvals directly: {needle}");
        }
        let mq = std::fs::read_to_string(dir.join("merge_queue.rs")).unwrap();
        let live_mq = mq.split("#[cfg(test)]\nmod tests").next().unwrap_or(&mq);
        for needle in ["passkeys::", "crate::review::"] {
            assert!(!live_mq.contains(needle), "merge_queue.rs still reaches reviews/approvals directly: {needle}");
        }
    }

    /// mf-01i.1: the queue resolves/swaps refs and reads/writes CI notes only through the seam
    /// traits (the non-test code is read from disk).
    #[test]
    fn merge_queue_reaches_refs_and_ci_only_through_the_seam_traits() {
        let src = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/merge_queue.rs")).unwrap();
        let live = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(&src);
        for needle in ["git::resolve", "git::update_ref", "forge.ci_note", "forge.write_ci_note"] {
            assert!(!live.contains(needle), "merge_queue.rs still reaches its seams directly: {needle}");
        }
    }

    /// A stand-in wicket gateway: records each `send_message`'s arguments, as wake's own tests do.
    fn stuck_gateway() -> (String, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let got = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let g = got.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(v["params"]["name"], "send_message", "{v}");
                g.lock().unwrap().push(v["params"]["arguments"].clone());
                let answer = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": "routed" }] } }).to_string();
                req.respond(tiny_http::Response::from_string(answer)).unwrap();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), got)
    }

    /// The fixture with a repo whose main_watchers are linked, and a gateway to hear what they do.
    fn stuck_fixture() -> (crate::testfx::Fx, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        let f = fx();
        let (url, got) = stuck_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "main_watchers = [\"reviewer\"]\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "reviewer", crate::wake::WICKET, "spiffe://t/z/wicket-review/a/reviewer").unwrap();
        (f, got)
    }

    fn a_failed_note(f: &crate::testfx::Fx, sha: &str, git_ref: &str, run: u64, summary: &str) {
        let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "fail", "run": run, "sha": sha, "ref": git_ref, "started": "2999-01-01T00:00:00Z",
            "log": format!("mf ci log {run}"),
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "fail", "summary": summary }],
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
    }

    /// Queue one new branch, let its candidate exist, fail its run with `line`, and step until the
    /// queue drops it: the real path from a queue drop through the streak and its alert.
    fn drop_on_line(f: &crate::testfx::Fx, n: usize, run: u64, line: &str) {
        let branch = format!("agent/mf-7iv-{n}");
        let head = f.commit(&branch, Some("main"), &format!("f-{n}"));
        f.queue(&branch);
        step(&f.forge).unwrap();
        let summary = format!("{line} (run {run}, sha {})", &head[..12]);
        a_failed_note(f, &head, &format!("refs/heads/{branch}"), run, &summary);
        step(&f.forge).unwrap();
        let e = f.entry(&branch);
        assert_eq!(e.state, "dropped", "{e:?}");
    }

    fn stuck_messages(got: &std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>, n: usize) -> Vec<serde_json::Value> {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let seen = got.lock().unwrap().clone();
            if seen.len() >= n {
                return seen;
            }
            assert!(std::time::Instant::now() < deadline, "only {} queue_stuck message(s): {seen:?}", seen.len());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn streak_row(f: &crate::testfx::Fx) -> (String, i64, i64) {
        let c = db(&f.forge).unwrap();
        c.query_row("SELECT line, count, told FROM queue_streak WHERE repo = 'r'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
    }

    #[test]
    fn a_failure_line_ignores_runs_shas_times_and_paths_with_ids() {
        // The two shapes of wicket's 2026-12-11 incident: packing's tar line, whose temp path and
        // suffix carry a run and a sha, and cargo deny's advisories line, whose run differs.
        let packing = "packing the job: tar: /tmp/mf-3094/.mf-fetched.tar: file changed as we read it (run 3094, sha 1a2b3c4d, at 2026-12-11T08:22:00Z)";
        let packing2 = "packing the job: tar: /tmp/mf-3350/.mf-fetched.tar: file changed as we read it (run 3350, sha 9f8e7d6c, at 2026-12-11T09:00:00Z)";
        let a = normalize_line(packing);
        let b = normalize_line(packing2);
        assert_eq!(a, b, "run, sha, time and path id are not the failure");
        assert!(a.contains("file changed as we read it"), "{a}");
        assert!(!a.contains("3094") && !a.contains("1a2b3c4d") && !a.contains("2026-12-11"), "{a}");
        let deny = normalize_line("step 2 (cargo deny) failed: advisories FAILED (run 3350)");
        let deny2 = normalize_line("step 2 (cargo deny) failed: advisories FAILED (run 3359)");
        assert_eq!(deny, deny2, "the run number is not the failure");
        assert!(deny.contains("advisories FAILED"), "{deny}");
        assert_eq!(
            normalize_line("step 2 (cargo deny) failed: advisories FAILED, run: 3350"),
            normalize_line("step 2 (cargo deny) failed: advisories FAILED, run: 3359"),
            "a run number after a colon is no part of the failure either"
        );
        assert_ne!(a, deny, "different failures stay different");
    }

    #[test]
    fn a_failed_batch_tells_its_authors_waits_for_one_to_own_it_and_then_retests_without_bisecting() {
        // mf-26o (Alex 2026-12-12): a batch failed on "missing field git", which named mf-zpy, and
        // the search spent about an hour finding it. Its authors hear first, and one owns it.
        let (f, got) = stuck_fixture();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "claim_wait_s = 300\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", crate::wake::WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        let names = ["agent/mf-1-a", "agent/mf-2-b", "agent/mf-3-c"];
        for b in names {
            f.commit(b, Some("main"), b.rsplit('-').next().unwrap());
            crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{b}"), "dev1").unwrap();
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let (a, b, top) = (f.entry(names[0]).sha.unwrap(), f.entry(names[1]).sha.unwrap(), f.entry(names[2]).sha.unwrap());
        a_failed_note(&f, &top, "refs/heads/agent/mf-3-c", 41, "missing field `git` in initializer of `Child`");
        step(&f.forge).unwrap();
        step(&f.forge).unwrap();
        assert_eq!((f.spooled(&a), f.spooled(&b)), (0, 0), "no search while its authors may own it");
        let e = f.entry(names[1]);
        assert!(e.why.contains("own the failure") && e.why.contains("mf own"), "{}", e.why);
        let told: Vec<serde_json::Value> = stuck_messages(&got, 3).into_iter().filter(|m| m["body"]["kind"] == "batch_failed").collect();
        assert_eq!(told.len(), 3, "each branch's owner hears once, however many steps: {told:?}");
        let body = &told[1]["body"];
        assert_eq!(told[1]["to"], "spiffe://t/z/wicket-dev/a/dev1");
        assert!(body["why"].as_str().unwrap_or("").contains("missing field"), "{body}");
        assert_eq!(body["branches"], serde_json::json!(names), "{body}");
        assert!(body["own"].as_str().unwrap_or("").starts_with("mf own agent/mf-"), "{body}");
        // Owned: b goes with its author's reason, and the rest is retested without it, no search.
        let stranger = Principal { user: "eve".into(), role: Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        assert!(own(&f.forge, &stranger, "r", names[1], "mine").is_err(), "only its queuer or an owner");
        // Its author, told of the failure though the reviewer may have queued it, owns it.
        let dev1 = Principal { user: "dev1".into(), role: Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        let dropped = own(&f.forge, &dev1, "r", names[1], "my Child change broke the test").unwrap();
        assert_eq!(dropped.state, "dropped");
        assert!(dropped.why.contains("its author owned the batch's failure: my Child change"), "{}", dropped.why);
        step(&f.forge).unwrap();
        let rebuilt = f.entry(names[2]).sha.unwrap();
        assert_ne!(rebuilt, top, "c is rebuilt without b");
        assert_eq!((f.spooled(&a), f.spooled(&rebuilt)), (0, 1), "the rest is retested as a batch, not searched");
    }

    #[test]
    fn a_search_steps_failures_are_no_new_failure_to_tell_or_wait_on() {
        // mf-26o review: only the top run's failure tells the authors and waits; a failure the
        // search finds below it neither tells again nor waits again.
        let (f, got) = stuck_fixture();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", crate::wake::WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        let names = ["agent/mf-4-a", "agent/mf-5-b", "agent/mf-6-c", "agent/mf-7-d"];
        for b in names {
            f.commit(b, Some("main"), b.rsplit('-').next().unwrap());
            crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{b}"), "dev1").unwrap();
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let sha = |i: usize| f.entry(names[i]).sha.unwrap();
        let (a, b, top) = (sha(0), sha(1), sha(3));
        a_failed_note(&f, &top, "refs/heads/agent/mf-7-d", 51, "d's batch failed");
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&b), 1, "no claim wait: the search starts at once, with the first half");
        // The search's step fails too: the first half has the culprit. No new batch failure.
        a_failed_note(&f, &b, "refs/heads/agent/mf-5-b", 52, "the first half failed too");
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&a), 1, "the search goes on at once");
        std::thread::sleep(Duration::from_millis(500));
        let told = got.lock().unwrap().iter().filter(|m| m["body"]["kind"] == "batch_failed").count();
        assert_eq!(told, 4, "only the top's failure told its four authors");
        // Kept in mf.db: seen again (after a restart), it is no first sighting.
        assert!(!crate::store::queue_failure_seen(&c, "r", &top, 9_999_999_999).unwrap().0, "not told again after a restart");
    }

    #[test]
    fn three_drops_on_one_line_tell_the_repos_watchers_once() {
        let (f, got) = stuck_fixture();
        for i in 0..3 {
            let run = 100 + i as u64;
            drop_on_line(&f, i, run, &format!("packing the job: tar: /tmp/mf-{run}/.mf-fetched.tar: file changed as we read it"));
        }
        let seen = stuck_messages(&got, 1);
        assert_eq!(seen.len(), 1, "the third drop tells once: {seen:?}");
        assert_eq!(seen[0]["to"], "spiffe://t/z/wicket-review/a/reviewer", "{seen:?}");
        let body = &seen[0]["body"];
        assert_eq!((body["kind"].as_str(), body["repo"].as_str(), body["branch"].as_str()), (Some("queue_stuck"), Some("r"), Some("main")), "{body}");
        assert!(body["line"].as_str().unwrap_or("").contains("file changed as we read it"), "{body}");
        assert_eq!(body["runs"], serde_json::json!([100, 101, 102]), "{body}");
        assert_eq!(body["drops"], 3, "{body}");
        assert_eq!(body["candidates"].as_array().unwrap().len(), 3, "{body}");
        assert!(body["summary"].as_str().unwrap_or("").contains("not the candidates' own"), "{body}");
    }

    #[test]
    fn a_stuck_queue_tells_the_owner_through_notify_toml() {
        let (f, _got) = stuck_fixture();
        let out = f.d.path().join("notify.out");
        let script = f.d.path().join("notify.sh");
        std::fs::write(&script, "#!/bin/sh\nprintf '[%s %s]\\n' \"$MF_EVENT\" \"$MF_REPO\" >> \"$1\"\ncat >> \"$1\"\n").unwrap();
        std::fs::write(f.forge.root.dir.join("notify.toml"), format!("command = [\"sh\", {:?}, {:?}]\n", script.to_str().unwrap(), out.to_str().unwrap())).unwrap();
        for i in 0..3 {
            let run = 150 + i as u64;
            drop_on_line(&f, i, run, &format!("packing the job: tar: /tmp/mf-{run}/.mf-fetched.tar: file changed as we read it"));
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let text = loop {
            let text = std::fs::read_to_string(&out).unwrap_or_default();
            if text.contains("[queue_stuck r]") && text.contains("file changed as we read it") && text.contains("runs: 150, 151, 152") {
                break text;
            }
            assert!(std::time::Instant::now() < deadline, "notify.toml got only: {text:?}");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(text.contains("dropped 3 candidates in a row") && text.contains("not the candidates' own"), "{text}");
        assert!(text.contains("agent/mf-7iv-0") && text.contains("agent/mf-7iv-2"), "the candidates are named: {text}");
    }

    #[test]
    fn a_fourth_drop_on_the_same_line_does_not_tell_again() {
        let (f, got) = stuck_fixture();
        for i in 0..3 {
            let run = 200 + i as u64;
            drop_on_line(&f, i, run, &format!("packing the job: tar: /tmp/mf-{run}/.mf-fetched.tar: file changed as we read it"));
        }
        let seen = stuck_messages(&got, 1);
        assert_eq!(seen.len(), 1, "once per streak: {seen:?}");
        // A new server on the same root is a restart: it reads the streak from mf.db and does not
        // tell again on the fourth drop.
        let restarted = Forge::new(f.forge.root.clone());
        let branch = "agent/mf-7iv-restart";
        let head = f.commit(branch, Some("main"), "f-restart");
        add(&restarted, &f.owner, "r", &[branch.to_string()], true).unwrap();
        step(&restarted).unwrap();
        let run = 203;
        a_failed_note(&f, &head, &format!("refs/heads/{branch}"), run, &format!("packing the job: tar: /tmp/mf-{run}/.mf-fetched.tar: file changed as we read it (run {run}, sha {})", &head[..12]));
        step(&restarted).unwrap();
        let e = load(&restarted).unwrap().into_iter().filter(|e| e.git_ref == format!("refs/heads/{branch}")).max_by_key(|e| e.id).unwrap();
        assert_eq!(e.state, "dropped", "{e:?}");
        assert_eq!(got.lock().unwrap().len(), 1, "after a restart the fourth drop keeps quiet");
        let (_, count, told) = streak_row(&f);
        assert_eq!((count, told), (4, 1), "the streak is kept, and already told");
    }

    #[test]
    fn a_merge_between_drops_starts_the_streak_again() {
        let (f, got) = stuck_fixture();
        let line = "packing the job: tar: ./.mf-fetched.tar: file changed as we read it";
        drop_on_line(&f, 0, 300, line);
        drop_on_line(&f, 1, 301, line);
        let good = f.commit("agent/mf-7iv-good", Some("main"), "good");
        f.note_on(&good, "refs/heads/agent/mf-7iv-good", "pass", 400, "2999-01-01T00:00:00Z");
        f.queue("agent/mf-7iv-good");
        step(&f.forge).unwrap();
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/mf-7iv-good").state, "merged");
        // The work tree's main is where the fixture's next branch starts: follow the merge.
        let merged = f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", "main"]);
        f.git(&["checkout", "-q", "-B", "main", &merged]);
        // The two before the merge don't count toward the next streak.
        drop_on_line(&f, 2, 302, line);
        assert_eq!(streak_row(&f).1, 1, "a merge began the streak again");
        drop_on_line(&f, 3, 303, line);
        assert_eq!(streak_row(&f).1, 2);
        assert!(got.lock().unwrap().is_empty(), "two after the merge don't tell yet");
        drop_on_line(&f, 4, 304, line);
        let seen = stuck_messages(&got, 1);
        assert_eq!(seen[0]["body"]["runs"], serde_json::json!([302, 303, 304]), "only the drops after the merge: {:?}", seen[0]);
        assert_eq!(seen[0]["body"]["drops"], 3, "{:?}", seen[0]);
    }

    #[test]
    fn drops_on_different_lines_do_not_count_together() {
        let (f, got) = stuck_fixture();
        let line_a = "packing the job: tar: ./.mf-fetched.tar: file changed as we read it";
        let line_b = "step 2 (cargo deny) failed: advisories FAILED";
        let line_c = "link failed: no space left on device";
        drop_on_line(&f, 0, 500, line_a);
        drop_on_line(&f, 1, 501, line_b);
        drop_on_line(&f, 2, 502, line_c);
        let (kept, count, told) = streak_row(&f);
        assert!(kept.contains("no space left on device"), "{kept}");
        assert_eq!((count, told), (1, 0), "a different line starts a new streak, not a third drop");
        assert!(got.lock().unwrap().is_empty(), "three different lines tell nobody");
        // A run of three on A now does, and names only that run.
        drop_on_line(&f, 3, 503, line_a);
        drop_on_line(&f, 4, 504, line_a);
        assert_eq!(streak_row(&f).1, 2);
        drop_on_line(&f, 5, 505, line_a);
        let seen = stuck_messages(&got, 1);
        assert_eq!(seen[0]["body"]["runs"], serde_json::json!([503, 504, 505]), "{:?}", seen[0]);
        assert_eq!(seen[0]["body"]["drops"], 3, "{:?}", seen[0]);
    }

    #[test]
    fn a_drop_that_cannot_read_main_continues_the_streak_instead_of_splitting_it() {
        // mf-7y6: under load, one drop's main read came back empty, so a run of two on one line
        // looked like a new streak (1) instead of a continuation (2). Make that read fail: a repo
        // whose main cannot be read is no evidence that main moved.
        let f = fx();
        let line = "link failed: no space left on device";
        let c = db(&f.forge).unwrap();
        save_streak(
            &c,
            "r",
            &Streak { line: normalize_line(line), sample: line.into(), count: 1, drops: vec![], base: "the-main-before".into(), told: false },
        )
        .unwrap();
        drop(c);
        let o = std::process::Command::new("git").args(["--git-dir", f.bare.to_str().unwrap(), "update-ref", "-d", MAIN]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let e = Entry { repo: "r".into(), git_ref: "refs/heads/agent/mf-7y6".into(), by: "x".into(), on_behalf_of: None, added: String::new(), state: "dropped".into(), why: String::new(), sha: None, base: None, head: None, retests: 0, id: 0, first: false };
        let more = serde_json::json!({ "run": 506, "jobs": [{ "job": "ci/test", "status": "fail", "summary": line }] });
        record_drop(&f.forge, "r", &f.bare, &e, &more);
        let (kept, count, told) = streak_row(&f);
        assert!(kept.contains("no space left on device"), "{kept}");
        assert_eq!((count, told), (2, 0), "a drop whose main could not be read continues the streak");
    }

    #[test]
    fn a_streak_that_began_before_main_could_be_read_keeps_going_when_it_can() {
        // mf-7y6: if a loaded box cannot read main for the first drop of a streak, its base is
        // empty; when a later read succeeds, that is the first known base, not main moving. The
        // old code compared "" with the new main and started the streak again at one.
        let f = fx();
        let line = "link failed: no space left on device";
        let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
        let o = std::process::Command::new("git").args(["--git-dir", f.bare.to_str().unwrap(), "update-ref", "-d", MAIN]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let e = Entry { repo: "r".into(), git_ref: "refs/heads/agent/mf-7y6".into(), by: "x".into(), on_behalf_of: None, added: String::new(), state: "dropped".into(), why: String::new(), sha: None, base: None, head: None, retests: 0, id: 0, first: false };
        let more = serde_json::json!({ "run": 506, "jobs": [{ "job": "ci/test", "status": "fail", "summary": line }] });
        record_drop(&f.forge, "r", &f.bare, &e, &more);
        assert_eq!(streak_row(&f).1, 1, "the first drop starts the streak with no readable main");
        let o = std::process::Command::new("git").args(["--git-dir", f.bare.to_str().unwrap(), "update-ref", MAIN, &main]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        record_drop(&f.forge, "r", &f.bare, &e, &more);
        let (kept, count, told) = streak_row(&f);
        assert!(kept.contains("no space left on device"), "{kept}");
        assert_eq!((count, told), (2, 0), "the first readable main sets the base without starting the streak again");
    }

    /// The fixture's LFS store, configured by a real [lfs] in its mf.toml and backed by the fake S3.
    fn lfs_fixture(f: &crate::testfx::Fx, s3: &crate::testfx::FakeS3) -> crate::lfs::Lfs {
        let secret = f.d.path().join("lfs.secret");
        std::fs::write(&secret, "s").unwrap();
        std::fs::write(
            f.forge.root.config.clone(),
            format!(
                "[lfs]\ncache_gb = 1\nmax_object_mb = 8\n[lfs.s3]\nendpoint = \"{}\"\nbucket = \"b\"\nregion = \"r\"\nprefix = \"mf/\"\naccess_key_id = \"k\"\nsecret_file = \"{}\"\n",
                s3.url,
                secret.display()
            ),
        )
        .unwrap();
        let cfg = crate::lfs::LfsConfig::load(&f.forge.root).unwrap().unwrap();
        crate::lfs::Lfs::new(cfg.clone(), crate::s3::Client::new(cfg.s3).unwrap(), f.forge.root.dir.clone())
    }

    #[test]
    fn an_lfs_pointer_is_squashed_onto_main_and_its_object_still_downloads_with_no_new_upload() {
        // mf-1l2.2: the queue squashes commits, not LFS objects. The branch's own upload recorded
        // the oid for the repo; the squash moves the pointer blob, and main serves the object.
        let f = fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs_fixture(&f, &s3);
        let body = b"a branch's LFS object\n".repeat(100);
        let oid = hex::encode(sha2::Sha256::digest(&body));
        l.upload("r", &oid, body.len() as u64, &mut std::io::Cursor::new(&body)).unwrap();
        let pointer = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n", body.len());
        f.commit("agent/lfs", Some("main"), "first");
        let head = f.commit_file("agent/lfs", None, "data/big.bin", &pointer);
        let puts = s3.puts.load(std::sync::atomic::Ordering::SeqCst);
        f.queue("agent/lfs");
        step(&f.forge).unwrap();
        let e = f.entry("agent/lfs");
        assert_eq!(e.state, "rebased", "{e:?}");
        let cand = e.sha.unwrap();
        assert_ne!(cand, head, "two commits are squashed into a candidate");
        assert_eq!(crate::git::read_blob(&f.bare, &format!("{cand}:data/big.bin")).unwrap().as_deref(), Some(pointer.as_str()));
        f.note(&cand, "pass", 1, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        let e = f.entry("agent/lfs");
        assert_eq!((e.state.as_str(), e.sha.as_deref()), ("merged", Some(cand.as_str())), "{e:?}");
        let main = f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", "main"]);
        assert_eq!(main, cand, "main holds the squash");
        assert_eq!(crate::git::read_blob(&f.bare, &format!("{main}:data/big.bin")).unwrap().as_deref(), Some(pointer.as_str()));
        assert_eq!(s3.puts.load(std::sync::atomic::Ordering::SeqCst), puts, "the squash and merge upload no object");
        // The cache emptied: what main's pointer names still comes from the store, for this repo.
        std::fs::remove_dir_all(f.forge.root.dir.join("lfs/cache")).unwrap();
        let (mut file, size) = l.download("r", &oid).unwrap();
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut got).unwrap();
        assert_eq!((size as usize, got), (body.len(), body));
    }

    #[test]
    fn a_branch_stacked_on_another_in_one_batch_goes_on_its_candidate_without_conflict() {
        // mf-uar, 2026-12-09: mf-t50.4 (stacked on mf-t50.3) was dropped "conflicts with main" on
        // every try. The lower branch's commits and its squashed candidate brought the same
        // changes twice, and an edit next to them conflicted.
        let f = fx();
        let w = |body: &str| std::fs::write(f.d.path().join("w/f.txt"), body).unwrap();
        f.git(&["checkout", "-q", "main"]);
        w("1\n2\n3\n4\n");
        f.commit("main", None, "m0");
        f.git(&["checkout", "-q", "-B", "agent/a", "main"]);
        w("1\n2a\n3\n4\n");
        f.commit("agent/a", None, "a1");
        w("1\n2b\n3\n4\n");
        f.commit("agent/a", None, "a2");
        f.git(&["checkout", "-q", "-B", "agent/b", "agent/a"]);
        w("1\n2b\n3b\n4\n");
        let b_head = f.commit("agent/b", None, "b1");
        f.queue("agent/a");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let (a, b) = (f.entry("agent/a"), f.entry("agent/b"));
        assert_eq!((a.state.as_str(), b.state.as_str()), ("rebased", "rebased"), "{a:?} {b:?}");
        let (ac, bc) = (a.sha.unwrap(), b.sha.unwrap());
        assert_eq!(f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", &format!("{bc}^")]), ac, "b's candidate sits on a's");
        assert_eq!(crate::git::read_blob(&f.bare, &format!("{bc}:f.txt")).unwrap().as_deref(), Some("1\n2b\n3b\n4\n"));
        assert_eq!(crate::git::read_blob(&f.bare, &format!("{bc}:b1")).unwrap().as_deref(), crate::git::read_blob(&f.bare, &format!("{b_head}:b1")).unwrap().as_deref());
        // Its message is its own commits', not a's again.
        let msg = f.git(&["--git-dir", f.bare.to_str().unwrap(), "log", "-1", "--format=%B", &bc]);
        assert!(msg.starts_with("b1") && !msg.contains("a1") && !msg.contains("a2"), "{msg}");
    }

    #[test]
    fn a_branch_stacked_on_an_earlier_entry_holds_only_its_own_commits() {
        // mf-gxe, 2026-12-09: mf-7ki sat on mf-em5 with mf-gc2 and mf-j9m queued between them, and
        // was dropped "conflicts with main": its squash used only the entry directly below as the
        // merge base, so the changes the entries between already carried came in again.
        let f = fx();
        let w = |body: &str| std::fs::write(f.d.path().join("w/f.txt"), body).unwrap();
        f.git(&["checkout", "-q", "main"]);
        w("1\n2\n3\n4\n");
        f.commit("main", None, "m0");
        f.git(&["checkout", "-q", "-B", "agent/a", "main"]);
        w("1\n2a\n3\n4\n");
        f.commit("agent/a", None, "a1");
        w("1\n2b\n3\n4\n");
        f.commit("agent/a", None, "a2");
        // c is unrelated to a: it branches from main and adds a file of its own.
        f.git(&["checkout", "-q", "-B", "agent/c", "main"]);
        f.commit("agent/c", None, "c1");
        f.git(&["checkout", "-q", "-B", "agent/b", "agent/a"]);
        w("1\n2b\n3b\n4\n");
        f.commit("agent/b", None, "b1");
        f.queue("agent/a");
        f.queue("agent/c");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let (a, c, b) = (f.entry("agent/a"), f.entry("agent/c"), f.entry("agent/b"));
        assert_eq!((a.state.as_str(), c.state.as_str(), b.state.as_str()), ("rebased", "rebased", "rebased"), "{a:?} {c:?} {b:?}");
        let (ac, cc, bc) = (a.sha.unwrap(), c.sha.unwrap(), b.sha.unwrap());
        assert_eq!(f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", &format!("{cc}^")]), ac, "c's candidate sits on a's");
        assert_eq!(f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", &format!("{bc}^")]), cc, "b's candidate sits on c's");
        assert_eq!(crate::git::read_blob(&f.bare, &format!("{bc}:f.txt")).unwrap().as_deref(), Some("1\n2b\n3b\n4\n"));
        // Its message is its own commits', not a's again through c's candidate.
        let msg = f.git(&["--git-dir", f.bare.to_str().unwrap(), "log", "-1", "--format=%B", &bc]);
        assert!(msg.starts_with("b1") && !msg.contains("a1") && !msg.contains("a2"), "{msg}");
    }

    #[test]
    fn a_candidate_with_the_heads_tree_reuses_the_heads_pass() {
        // mf-cnx: a branch that merged main in and added fix-ups is squashed to a candidate with
        // the same files as its head. Its head's passing run tested exactly those files, so the
        // candidate reuses it instead of spending another CI run.
        let f = fx();
        f.commit("agent/b", Some("main"), "b1");
        let head = f.commit("agent/b", None, "b2");
        f.note_on(&head, "refs/heads/agent/b", "pass", 11, "2999-01-01T00:00:00Z");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "rebased", "{e:?}");
        let cand = e.sha.clone().unwrap();
        assert_ne!(cand, head, "two commits are squashed into a candidate");
        assert_eq!(
            f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", &format!("{cand}^{{tree}}")]),
            f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", &format!("{head}^{{tree}}")]),
            "the candidate holds the head's files"
        );
        assert_eq!(f.spooled(&cand), 0, "its head's pass counts: no run of its own");
        let n = f.forge.ci_note(&f.bare, &cand).unwrap().unwrap();
        assert_eq!((n.status.as_str(), n.sha.as_str()), ("pass", cand.as_str()));
        let summary = n.summary.unwrap_or_default();
        assert!(summary.contains(&format!("passed as its branch head {}", &head[..12])) && summary.contains("the same tree"), "{summary}");
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!((e.state.as_str(), e.sha.as_deref()), ("merged", Some(cand.as_str())), "{e:?}");
        assert_eq!(f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", "main"]), cand);
    }

    #[test]
    fn a_merge_queue_only_workflow_keeps_the_candidate_running_even_with_the_heads_tree() {
        // The branch's push didn't run `on: merge_queue` jobs, so its pass says nothing about them.
        let f = fx();
        f.commit("agent/b", Some("main"), "b1");
        let head = f.commit_file("agent/b", None, ".mf/workflows/full.yml", "on:\n  merge_queue: {}\njobs:\n  q:\n    steps:\n      - run: 'true'\n");
        f.note_on(&head, "refs/heads/agent/b", "pass", 12, "2999-01-01T00:00:00Z");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        let cand = e.sha.clone().unwrap();
        assert_eq!(e.state, "rebased", "{e:?}");
        assert_eq!(f.spooled(&cand), 1, "the candidate runs the queue-only jobs its head's push skipped");
        assert!(f.forge.ci_note(&f.bare, &cand).unwrap().is_none(), "no pass was borrowed");
    }

    #[test]
    fn a_candidate_waiting_for_a_worker_is_spooled_once() {
        // 2026-12-06: the queue spooled its candidate again on every step; 459 copies piled up.
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        for _ in 0..5 {
            step(&f.forge).unwrap();
        }
        let e = f.entry("agent/b");
        assert_eq!((e.state.as_str(), e.sha.as_deref()), ("rebased", Some(head.as_str())), "a branch one commit on main is its own candidate: {e:?}");
        assert_eq!(f.spooled(&head), 1);
    }

    #[test]
    fn a_requeued_branch_runs_its_candidate_again_and_a_new_failure_drops_it_naming_the_run() {
        // mf-hss: a failure from before the entry was queued (an infrastructure fault, say) is no
        // verdict on it. One after it is, and the drop names the run, its failing job and the log.
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.note(&head, "fail", 7, "2020-01-01T00:00:00Z");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "rebased", "dropped on the run from before it was queued: {e:?}");
        assert_eq!(f.spooled(&head), 1, "its candidate runs again");
        f.note(&head, "fail", 8, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "dropped");
        assert!(e.why.contains("run 8") && e.why.contains("ci/test fail: step 3 (tests) failed: exit 101") && e.why.contains("mf ci log 8"), "{}", e.why);
    }

    #[test]
    fn a_queued_branchs_row_shows_its_candidates_run_not_its_own() {
        // Alex, 2026-12-06: rows that looked finished sat in the queue for minutes; the queue waits on
        // its candidate's run, so the row shows that one.
        let f = fx();
        f.commit("agent/b", Some("main"), "b1");
        let head = f.commit("agent/b", None, "b2");
        f.note(&head, "pass", 1, "2020-01-01T00:00:00Z");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let cand = f.entry("agent/b").sha.unwrap();
        assert_ne!(cand, head, "two commits are squashed into a candidate");
        f.note(&cand, "running", 2, "2999-01-01T00:00:00Z");
        let q = f.forge.queue(Some("r")).unwrap();
        let row = q.as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/b").unwrap();
        assert_eq!((row["candidate"].as_str(), row["ci"].as_str()), (Some(cand.as_str()), Some("running")), "{row}");
    }

    #[test]
    fn the_sweep_spares_every_candidate_of_a_batch_and_of_its_bisection_and_stops_the_replaced() {
        // mf-b5a review: a batch of 4 has four `rebased` candidates (only the top runs); a failed
        // top starts a search on its first half. Whatever the queue holds as a candidate at each
        // step is spared, and a candidate it no longer holds is stopped.
        let (f, _got) = stuck_fixture();
        let names = ["agent/mf-4-a", "agent/mf-5-b", "agent/mf-6-c", "agent/mf-7-d"];
        for b in names {
            f.commit(b, Some("main"), b.rsplit('-').next().unwrap());
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let sha = |i: usize| f.entry(names[i]).sha.unwrap();
        let (a, b, top) = (sha(0), sha(1), sha(3));
        let stale = "0123456789abcdef0123456789abcdef01234567".to_string();
        type Live = (crate::ci::LiveGuard, std::sync::Arc<std::sync::atomic::AtomicBool>);
        let live = |sha: &str, name: &str| -> Live {
            let (stop, why) = (std::sync::Arc::default(), std::sync::Arc::default());
            (crate::ci::LiveRun::add("r", sha, &format!("refs/heads/{name}"), true, &stop, &why), stop)
        };
        let stopped = |l: &Live| l.1.load(std::sync::atomic::Ordering::SeqCst);
        // A batch of 4: the top's run goes; the three below hold their candidates too.
        let runs = [live(&a, names[0]), live(&b, names[1]), live(&top, names[3]), live(&stale, names[3])];
        crate::ci::cancel_unneeded(&f.forge);
        assert_eq!(runs.each_ref().map(stopped), [false, false, false, true], "a batch's candidates are all current; the stale one is not");
        // The top fails: the search runs the first half (b), and a's and the top's old runs are
        // whatever the queue now holds.
        a_failed_note(&f, &top, "refs/heads/agent/mf-7-d", 61, "the batch failed");
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&b), 1, "the search starts with the first half");
        let held: Vec<String> = names.iter().filter_map(|n| f.entry(n).sha).collect();
        let runs = [live(&a, names[0]), live(&b, names[1]), live(&top, names[3])];
        crate::ci::cancel_unneeded(&f.forge);
        assert!(!stopped(&runs[1]), "the bisect half's run is never stopped");
        for (r, s) in runs.iter().zip([&a, &b, &top]) {
            assert_eq!(stopped(r), !held.contains(s), "{s} is stopped only when no entry holds it as its candidate: {held:?}");
        }
    }

    #[test]
    fn a_replaced_or_dropped_candidates_run_is_stopped_and_the_current_ones_is_not() {
        // mf-b5a: the queue's run of a commit that is no open entry's candidate is stopped; the
        // current candidate's, and main's, never.
        let f = fx();
        f.commit("agent/a", Some("main"), "a");
        f.queue("agent/a");
        step(&f.forge).unwrap();
        let cand = f.entry("agent/a").sha.unwrap();
        let live = |sha: &str, git_ref: &str| {
            let (stop, why) = (std::sync::Arc::default(), std::sync::Arc::default());
            let guard = crate::ci::LiveRun::add("r", sha, git_ref, git_ref != "refs/heads/main", &stop, &why);
            (guard, stop, why)
        };
        let current = live(&cand, "refs/heads/agent/a");
        let old = live("0123456789abcdef0123456789abcdef01234567", "refs/heads/agent/a");
        let main = live("fedcba9876543210fedcba9876543210fedcba98", "refs/heads/main");
        assert_eq!(crate::ci::cancel_unneeded(&f.forge), 1);
        let stopped = |l: &(crate::ci::LiveGuard, std::sync::Arc<std::sync::atomic::AtomicBool>, std::sync::Arc<std::sync::Mutex<Option<String>>>)| l.1.load(std::sync::atomic::Ordering::SeqCst);
        assert!(stopped(&old) && old.2.lock().unwrap().as_deref().is_some_and(|w| w.starts_with("superseded:")));
        assert!(!stopped(&current) && !stopped(&main));
    }

    /// A candidate's CI note, with the jobs the queue page reads.
    fn candidate_note(f: &crate::testfx::Fx, sha: &str, status: &str, run: u64, jobs: serde_json::Value) {
        let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": status, "run": run, "sha": sha, "ref": "refs/heads/agent/x", "started": "2999-01-01T00:00:00Z",
            "log": format!("mf ci log {run}"), "jobs": jobs,
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
    }

    #[test]
    fn a_batch_whose_run_started_takes_no_new_branch_but_one_queued_first() {
        // mf-49m (Alex 2026-12-13): a branch queued while a batch's run goes waits for the next
        // batch instead of starting a second run of the batch beside the first; --first still joins.
        let f = fx();
        for b in ["agent/a", "agent/b"] {
            f.commit(b, Some("main"), b.trim_start_matches("agent/"));
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let b_cand = f.entry("agent/b").sha.unwrap();
        assert_eq!(f.spooled(&b_cand), 1, "the batch's run is asked for");
        f.commit("agent/c", Some("main"), "c");
        f.queue("agent/c");
        step(&f.forge).unwrap();
        let c = f.entry("agent/c");
        assert_eq!((c.state.as_str(), c.why.as_str()), ("queued", "waiting for the next batch: the one ahead of it is under test"), "{c:?}");
        assert_eq!(f.entry("agent/b").sha.unwrap(), b_cand, "the running batch is left as it is");
        f.commit("agent/d", Some("main"), "d");
        f.queue("agent/d");
        first(&f.forge, &f.owner, "r", &["agent/d".to_string()]).unwrap();
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/d").state, "rebased", "--first joins the stack at once");
    }

    #[test]
    fn a_run_below_that_fails_while_the_top_runs_starts_no_search() {
        // mf-49m: the top run decides; a lower run's failure starts no bisection while the top's
        // run still goes. Its pass would still merge (step 2).
        let f = fx();
        for b in ["agent/a", "agent/b", "agent/c"] {
            f.commit(b, Some("main"), b.trim_start_matches("agent/"));
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let (a, b, c) = (f.entry("agent/a").sha.unwrap(), f.entry("agent/b").sha.unwrap(), f.entry("agent/c").sha.unwrap());
        let job = |s: &str| serde_json::json!([{ "job": "ci/test", "runs_on": "rust", "status": s }]);
        candidate_note(&f, &b, "fail", 7, job("fail"));
        candidate_note(&f, &c, "running", 8, job("running"));
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&a), 0, "no search starts while the top's run goes");
        assert!(["agent/a", "agent/b", "agent/c"].iter().all(|x| f.entry(x).state == "rebased"), "nothing dropped yet");
        candidate_note(&f, &c, "fail", 8, job("fail"));
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&a), 1, "the top's failure starts the search");
    }

    #[test]
    fn a_batch_waits_its_linger_for_more_branches_and_first_skips_it() {
        // mf-49m: with batch_linger_s set, a new batch's run waits that long after its newest
        // branch joined; --first doesn't wait.
        let f = fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "batch_linger_s = 300\n");
        f.commit("agent/a", Some("main"), "a");
        f.queue("agent/a");
        step(&f.forge).unwrap();
        let a = f.entry("agent/a");
        assert_eq!(f.spooled(a.sha.as_deref().unwrap()), 0, "it waits");
        assert!(a.why.contains("starts in") && a.why.contains("join"), "{}", a.why);
        first(&f.forge, &f.owner, "r", &["agent/a".to_string()]).ok();
        f.commit("agent/z", Some("main"), "z");
        f.queue("agent/z");
        first(&f.forge, &f.owner, "r", &["agent/z".to_string()]).unwrap();
        step(&f.forge).unwrap();
        let asked: i64 = load(&f.forge).unwrap().iter().filter(|e| e.state == "rebased").map(|e| f.spooled(e.sha.as_deref().unwrap())).sum();
        assert_eq!(asked, 1, "a batch with a --first branch starts at once");
    }

    #[test]
    fn a_branch_joins_the_queue_only_once_its_own_ci_passed_unless_forced() {
        // Alex 2026-12-12: branches whose own CI hadn't run or had failed joined batches, so a batch
        // failed on one branch's own fault and the queue bisected for it.
        let f = fx();
        let job = |s: &str| serde_json::json!([{ "job": "ci/test", "runs_on": "rust", "status": s }]);
        let try_add = |b: &str, force: bool| add(&f.forge, &f.owner, "r", &[b.to_string()], force);
        let none = f.commit("agent/none", Some("main"), "n");
        let err = try_add("agent/none", false).unwrap_err().to_string();
        assert!(err.contains("own CI hasn't run on") && err.contains(&none[..12]), "{err}");
        let running = f.commit("agent/running", Some("main"), "r");
        candidate_note(&f, &running, "running", 11, job("running"));
        let err = try_add("agent/running", false).unwrap_err().to_string();
        assert!(err.contains("still running") && err.contains("run 11") && err.contains("mf ci wait agent/running"), "{err}");
        let failed = f.commit("agent/failed", Some("main"), "f");
        candidate_note(&f, &failed, "fail", 12, job("fail"));
        let err = try_add("agent/failed", false).unwrap_err().to_string();
        assert!(err.contains("own CI failed") && err.contains("run 12: ci/test"), "{err}");
        assert!(load(&f.forge).unwrap().iter().all(|e| !e.open()), "nothing refused was queued");
        let passed = f.commit("agent/passed", Some("main"), "p");
        candidate_note(&f, &passed, "pass", 13, job("pass"));
        assert_eq!(try_add("agent/passed", false).unwrap().len(), 1, "a branch whose own CI passed joins");
        assert_eq!(try_add("agent/failed", true).unwrap().len(), 1, "--force queues it anyway");
    }

    #[test]
    fn a_batch_grows_by_half_after_a_pass_and_halves_after_a_failure() {
        // mf-dd7: AIMD, per repo. A failing batch is searched at its own size; only the next one
        // halves. Here: 2 branches pass (8 -> 12), then a batch of 2 starts at 12, one fails and
        // the search keeps 12, and when the other passes the next is 6.
        let f = fx();
        for b in ["agent/a", "agent/b"] {
            f.commit(b, Some("main"), b.trim_start_matches("agent/"));
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let s = load_batch_size(&f.forge, "r").unwrap();
        assert_eq!((s.size, s.current), (8, Some(8)), "a repo with no history starts at 8: {s:?}");
        for b in ["agent/a", "agent/b"] {
            let cand = f.entry(b).sha.unwrap();
            f.note(&cand, "pass", 1, "2999-01-01T00:00:00Z");
        }
        step(&f.forge).unwrap();
        let s = load_batch_size(&f.forge, "r").unwrap();
        assert_eq!((s.size, s.current), (12, None), "a passing batch grows the next by half: {s:?}");
        assert_eq!(batch_size(&f.forge, "r"), 12);
        for b in ["agent/d", "agent/e"] {
            f.commit(b, Some("main"), b.trim_start_matches("agent/"));
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let s = load_batch_size(&f.forge, "r").unwrap();
        assert_eq!((s.size, s.current), (12, Some(12)), "the next batch starts at 12: {s:?}");
        let d = f.entry("agent/d").sha.unwrap();
        f.note(&d, "fail", 100, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/d").state, "dropped");
        let s = load_batch_size(&f.forge, "r").unwrap();
        assert_eq!((s.size, s.current, s.failed), (12, Some(12), true), "the search keeps its size: {s:?}");
        // e was rebuilt on main when d dropped; its pass ends the batch, and the next is halved.
        let e = f.entry("agent/e").sha.unwrap();
        f.note(&e, "pass", 101, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        let s = load_batch_size(&f.forge, "r").unwrap();
        assert_eq!((s.size, s.current), (6, None), "a failing batch halves the next: {s:?}");
    }

    #[test]
    fn a_new_repos_batch_size_comes_from_its_recent_batch_pass_rate() {
        let f = fx();
        {
            let c = db(&f.forge).unwrap();
            for i in 0..10 {
                c.execute(
                    "INSERT INTO queue_batch_history (repo, at, size, passed) VALUES ('r', '2026-12-12T00:00:00Z', 8, ?1)",
                    [if i < 5 { 1 } else { 0 }],
                )
                .unwrap();
            }
        }
        assert_eq!(starting_batch_size(&f.forge, "r").unwrap(), 16, "half its batches passed: half of 32");
        let s = load_batch_size(&f.forge, "r").unwrap();
        assert_eq!((s.size, s.current), (16, None), "kept in mf.db: {s:?}");
    }

    #[test]
    fn the_queues_answer_carries_the_batch_its_bisection_and_the_next_batch() {
        // mf-jvr (Alex, 2026-12-12): the page couldn't show which branches are tested together,
        // their candidate's commit and run, each job's state and time, what a failed batch is
        // bisecting, or what waits for the next batch.
        let f = fx();
        for b in ["agent/a", "agent/b", "agent/c"] {
            f.commit(b, Some("main"), b.trim_start_matches("agent/"));
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let (a, b, c) = (f.entry("agent/a"), f.entry("agent/b"), f.entry("agent/c"));
        let (ca, cb, cc) = (a.sha.unwrap(), b.sha.unwrap(), c.sha.unwrap());
        // a's candidate passed, c's failed and b's is untested: the bisection tests b's candidate,
        // the lower half of a..c, and b is suspected.
        candidate_note(&f, &ca, "pass", 7, serde_json::json!([{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "waited_s": 574, "ran_s": 71, "duration_s": 645 }]));
        candidate_note(&f, &cc, "fail", 8, serde_json::json!([{ "job": "ci/test", "runs_on": "rust", "status": "fail", "summary": "exit 101" }]));
        // A branch queued after the step has no candidate yet: it waits for the next batch.
        f.commit("agent/d", Some("main"), "d");
        f.queue("agent/d");
        let q = f.forge.queue(Some("r")).unwrap();
        let row = |r: &str| q.as_array().unwrap().iter().find(|b| b["ref"] == format!("refs/heads/{r}")).cloned().unwrap_or_else(|| panic!("no row for {r}"));
        assert!(!row("agent/a")["batch"].is_null(), "the queue's answer carries the batch under test: {}", row("agent/a"));
        let block = row("agent/a")["batch"].clone();
        assert_eq!(block["batch_size"], 8, "the page shows the repo's batch size (mf-dd7): {block}");
        let br = block["batch"].as_array().unwrap();
        assert_eq!(br.iter().map(|e| e["place"].as_u64().unwrap()).collect::<Vec<_>>(), [1, 2, 3], "{block}");
        assert_eq!(br.iter().map(|e| e["ref"].as_str().unwrap()).collect::<Vec<_>>(), ["refs/heads/agent/a", "refs/heads/agent/b", "refs/heads/agent/c"], "its branches in order: {block}");
        assert_eq!(br.iter().map(|e| e["candidate"].as_str().unwrap()).collect::<Vec<_>>(), [ca.as_str(), cb.as_str(), cc.as_str()], "their candidates: {block}");
        // Each job's state and time, waiting and running apart (mf-og6).
        assert_eq!(br[0]["state"], "passed", "{block}");
        let job = &br[0]["jobs"][0];
        assert_eq!((job["job"].as_str(), job["state"].as_str()), (Some("ci/test"), Some("passed")), "{block}");
        assert_eq!((job["waited_s"].as_u64(), job["ran_s"].as_u64()), (Some(574), Some(71)), "{block}");
        assert_eq!(br[2]["state"], "failed", "{block}");
        // The bisection: which half is tested and which branch is suspected.
        assert_eq!((block["testing"]["ref"].as_str(), block["testing"]["half"].as_str(), block["testing"]["state"].as_str()), (Some("refs/heads/agent/b"), Some("lower"), Some("testing")), "{block}");
        assert_eq!((block["bisect"]["from"]["ref"].as_str(), block["bisect"]["from"]["place"].as_u64()), (Some("refs/heads/agent/a"), Some(1)), "{block}");
        assert_eq!((block["bisect"]["to"]["ref"].as_str(), block["bisect"]["to"]["place"].as_u64()), (Some("refs/heads/agent/c"), Some(3)), "{block}");
        assert_eq!((block["suspect"]["ref"].as_str(), block["suspect"]["place"].as_u64()), (Some("refs/heads/agent/b"), Some(2)), "{block}");
        // What waits for the next batch, in order; every queued row carries its repo's block.
        assert_eq!(block["next"], serde_json::json!([{ "place": 4, "ref": "refs/heads/agent/d" }]), "{block}");
        assert_eq!(row("agent/d")["batch"]["next"], block["next"], "the queued branch's row has the block");
        assert_eq!(row("agent/d")["merge_queue"]["state"], "queued", "its own state, waiting its turn");
    }

    #[test]
    fn a_branch_in_the_batch_says_its_own_state_not_that_it_waits_on_the_batch_above() {
        // Alex, 2026-12-12: places 1-7 said "waits for the test of the batch above it" (place 1
        // too) while place 8 said it was testing. Each branch says only its own state now.
        let f = fx();
        for b in ["agent/a", "agent/b", "agent/c", "agent/d"] {
            f.commit(b, Some("main"), b.trim_start_matches("agent/"));
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let q = f.forge.queue(Some("r")).unwrap();
        for row in q.as_array().unwrap().iter().filter(|b| !b["merge_queue"].is_null()) {
            let why = row["merge_queue"]["why"].as_str().unwrap();
            assert!(!why.contains("above it"), "{} says {why}", row["ref"]);
        }
        let at = |place: u64| q.as_array().unwrap().iter().find(|b| b["merge_queue"]["place"] == place).cloned().unwrap();
        assert_eq!(at(1)["merge_queue"]["why"].as_str(), Some("in the batch of 4 under test"), "{}", at(1));
        assert!(at(4)["merge_queue"]["why"].as_str().unwrap().starts_with("the batch of 4"), "the batch's own test is the top's: {}", at(4));
        for row in q.as_array().unwrap().iter().filter(|b| !b["merge_queue"].is_null()) {
            let why = row["merge_queue"]["why"].as_str().unwrap();
            let hash = why.split_whitespace().any(|w| w.len() >= 12 && w.chars().all(|c| c.is_ascii_hexdigit()));
            assert!(!why.contains("candidate") && !hash, "words, not commits: {why}");
        }
    }

    #[test]
    fn first_goes_behind_the_entry_in_ci_and_ahead_of_the_rest() {
        let d = tempfile::tempdir().unwrap();
        let root = crate::config::Root::new(d.path());
        root.ensure().unwrap();
        let forge = Forge::new(root);
        let owner = Principal { user: "alex".into(), role: crate::config::Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        forge.repo_create(&owner, "r").unwrap();
        let c = db(&forge).unwrap();
        for (b, state) in [("a", "rebased"), ("b", "queued"), ("c", "queued"), ("d", "merged")] {
            let e = Entry { repo: "r".into(), git_ref: format!("refs/heads/agent/{b}"), by: "x".into(), on_behalf_of: None, added: String::new(), state: state.into(), why: String::new(), sha: None, base: None, head: None, retests: 0, id: 0, first: false };
            insert(&c, &e).unwrap();
        }
        let moved = first(&forge, &owner, "r", &["agent/c".into(), "agent/a".into(), "agent/d".into()]).unwrap();
        assert_eq!(moved, ["refs/heads/agent/c"], "only a queued entry moves");
        let open: Vec<String> = places(&forge).into_iter().map(|(_, r, n, _)| format!("{n} {r}")).collect();
        assert_eq!(open, ["1 refs/heads/agent/a", "2 refs/heads/agent/c", "3 refs/heads/agent/b"]);
        assert!(forge.audit_show("r").map_err(|e| format!("{e:?}")).unwrap().to_string().contains("merge_queue_first"));
    }

    #[test]
    fn an_old_merge_queue_file_is_imported_once() {
        let d = tempfile::tempdir().unwrap();
        let root = crate::config::Root::new(d.path());
        root.ensure().unwrap();
        let forge = Forge::new(root);
        let old = r#"[{"repo":"r","ref":"refs/heads/agent/x","by":"alex","added":"2026-11-29T10:00:00Z","state":"queued","why":"waiting its turn","sha":"aaaa"},
                      {"repo":"r","ref":"refs/heads/agent/y","by":"alex","added":"2026-11-29T09:00:00Z","state":"merged","why":"merged aaaa"}]"#;
        std::fs::write(d.path().join("merge-queue.json"), old).unwrap();
        let q = load(&forge).unwrap();
        assert_eq!(q.iter().map(|e| (e.git_ref.as_str(), e.state.as_str())).collect::<Vec<_>>(), [("refs/heads/agent/x", "queued"), ("refs/heads/agent/y", "merged")]);
        assert!(!d.path().join("merge-queue.json").exists());
        assert_eq!(load(&forge).unwrap().len(), 2, "imported once");
        // A change step makes is its own row's, nothing else's.
        let mut e = q[0].clone();
        e.state = "dropped".into();
        e.why = "test".into();
        save_changed(&forge, &[&e]).unwrap();
        let q = load(&forge).unwrap();
        assert_eq!((q[0].state.as_str(), q[1].state.as_str()), ("dropped", "merged"));
    }

    /// A failed CI run's note for `sha`: one job with `status`, its summary, and whether its failure
    /// was mf's own setup (mf-cgr).
    fn failed_note(f: &crate::testfx::Fx, sha: &str, run: u64, started: &str, jobs: serde_json::Value) {
        let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "error", "run": run, "sha": sha, "ref": "refs/heads/agent/b", "started": started, "log": format!("mf ci log {run}"), "jobs": jobs,
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
    }

    /// A job that didn't pass, and whether mf's own setup was its failure.
    fn job(status: &str, summary: &str, mf_setup: bool) -> serde_json::Value {
        let mut j = serde_json::json!({ "job": "ci/test", "runs_on": "rust", "status": status, "summary": summary });
        if mf_setup {
            j["mf_setup"] = serde_json::json!(true);
        }
        j
    }

    /// The worker takes the candidate's spooled row and ends, as a run does before its verdict.
    fn worker_takes_the_row(f: &crate::testfx::Fx) {
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let (id, _) = crate::store::spool_claim(&c, "w", i64::MAX).unwrap().unwrap();
        crate::store::spool_done(&c, id).unwrap();
    }

    #[test]
    fn a_candidate_that_failed_only_on_mfs_own_setup_is_tested_again_once_then_dropped() {
        // mf-cgr: "packing the job" is mf's setup, not the job's, yet the queue dropped 69 wicket
        // candidates on it in one night. Such a run is no verdict on the candidate: it is tested
        // once more, and only a second failure like it drops it, saying why.
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&head), 1, "its candidate is tested");
        worker_takes_the_row(&f);
        failed_note(&f, &head, 1, "2999-01-01T00:00:00Z", serde_json::json!([job("error", "mf: packing the job: tar: ./.mf-fetched.tar: file changed as we read it", true)]));
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "rebased", "not dropped on mf's own setup: {e:?}");
        assert_eq!(e.retests, 1, "counted once: {e:?}");
        assert!(e.why.contains("mf's own setup") && e.why.contains("tested again once"), "{}", e.why);
        assert_eq!(f.spooled(&head), 1, "its candidate runs again");
        // While that retest waits in the spool it must not be dropped on the old run's failure.
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "rebased", "not dropped while its retest waits: {e:?}");
        assert!(e.why.contains("retest waits for a worker"), "{}", e.why);
        assert_eq!(f.spooled(&head), 1, "one row, not a second");
        worker_takes_the_row(&f);
        failed_note(&f, &head, 2, "2999-01-02T00:00:00Z", serde_json::json!([job("error", "mf: packing the job: tar: ./.mf-fetched.tar: file changed as we read it", true)]));
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "dropped", "a second one drops it: {e:?}");
        assert!(e.why.contains("run 2") && e.why.contains("mf's own setup again after a retest"), "{}", e.why);
        assert_eq!(f.spooled(&head), 0, "no third test");
    }

    /// The fixture with a gateway, and "alex" (who queues in these tests) and "dev1" (the author)
    /// linked as wicket identities. dev1 asked for review of `branch`.
    fn notice_fixture(branch: &str) -> (crate::testfx::Fx, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        let f = fx();
        let (url, got) = stuck_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, &f.owner.actor(), crate::wake::WICKET, "spiffe://t/z/wicket-review/a/reviewer").unwrap();
        crate::store::identity_set(&c, "dev1", crate::wake::WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        // Someone else pushed it last: the owner is who asked for review, not the last pusher.
        crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), "someone-else").unwrap();
        crate::store::identity_set(&c, "someone-else", crate::wake::WICKET, "spiffe://t/z/x/a/someone-else").unwrap();
        (f, got)
    }

    fn dev1() -> Principal {
        Principal { user: "alex".into(), role: Role::Agent, agent: Some("dev1".into()), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false }
    }

    #[test]
    fn a_conflict_drop_tells_the_queuer_and_the_branchs_owner_through_wicket() {
        // mf-wbi.1: five approved branches sat dropped and no developer heard: the notice went to the
        // token's user. It goes to the agent that queued the branch and the one that asked for review.
        let (f, got) = notice_fixture("agent/mf-9-c");
        f.commit_file("agent/mf-9-c", Some("main"), "c.txt", "mine");
        f.forge.request_review(&dev1(), "r", "agent/mf-9-c", None, None).unwrap();
        f.commit_file("main", Some("main"), "c.txt", "main's");
        f.queue("agent/mf-9-c");
        for _ in 0..3 {
            step(&f.forge).unwrap();
        }
        let e = f.entry("agent/mf-9-c");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert!(e.why.contains("conflicts with main"), "{}", e.why);
        stuck_messages(&got, 2);
        std::thread::sleep(Duration::from_millis(300));
        let mut to: Vec<(String, String)> = got.lock().unwrap().iter().map(|m| (m["to"].as_str().unwrap().to_string(), m["body"]["you"].as_str().unwrap_or("").to_string())).collect();
        to.sort();
        assert_eq!(to, vec![("spiffe://t/z/wicket-dev/a/dev1".to_string(), "owner".to_string()), ("spiffe://t/z/wicket-review/a/reviewer".to_string(), "queuer".to_string())], "{:?}", got.lock().unwrap());
        let b = &got.lock().unwrap()[0]["body"];
        assert_eq!(b["kind"], "queue_dropped");
        assert_eq!(b["owner"], "dev1");
        assert_eq!(b["queued_by"], f.owner.actor());
        assert!(b["why"].as_str().unwrap().contains("conflicts with main"), "{b}");
        assert_eq!(b["told"].as_array().unwrap().len(), 2, "it says who it went to: {b}");
    }

    #[test]
    fn an_infrastructure_drop_is_requeued_once_and_says_so_and_only_a_second_goes_to_the_people() {
        // mf-wbi.1: a job that errored (its box didn't start) is no verdict on the candidate.
        let (f, got) = notice_fixture("agent/mf-8-i");
        let head = f.commit("agent/mf-8-i", Some("main"), "i");
        f.forge.request_review(&dev1(), "r", "agent/mf-8-i", None, None).unwrap();
        f.queue("agent/mf-8-i");
        step(&f.forge).unwrap();
        worker_takes_the_row(&f);
        failed_note(&f, &head, 1, "2999-01-01T00:00:00Z", serde_json::json!([job("error", "gateway spawn: not started", false)]));
        step(&f.forge).unwrap();
        let e = f.entry("agent/mf-8-i");
        assert_eq!((e.state.as_str(), e.retests), ("rebased", 1), "requeued, not dropped: {e:?}");
        assert_eq!(f.spooled(&head), 1, "its candidate runs again");
        let seen = stuck_messages(&got, 2);
        assert!(seen.iter().all(|m| m["body"]["kind"] == "queue_requeued" && m["body"]["requeued"] == true && m["body"]["why"].as_str().unwrap().contains("tested again once")), "{seen:?}");
        worker_takes_the_row(&f);
        failed_note(&f, &head, 2, "2999-01-02T00:00:00Z", serde_json::json!([job("error", "gateway spawn: not started", false)]));
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/mf-8-i").state, "dropped", "a second infra failure drops it");
        let seen = stuck_messages(&got, 4);
        assert_eq!(seen.iter().filter(|m| m["body"]["kind"] == "queue_dropped").count(), 2, "the drop tells the queuer and the owner: {seen:?}");
    }

    #[test]
    fn a_candidates_own_failure_drops_it_at_once_with_no_retest() {
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        worker_takes_the_row(&f);
        failed_note(&f, &head, 3, "2999-01-01T00:00:00Z", serde_json::json!([job("fail", "step 3 (tests) failed: exit 101", false)]));
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert_eq!(e.retests, 0);
        assert!(e.why.contains("run 3") && !e.why.contains("mf's own setup"), "{}", e.why);
        assert_eq!(f.spooled(&head), 0, "no retest");
    }

    #[test]
    fn a_failure_that_is_not_all_mfs_drops_the_candidate_at_once() {
        // One job of mf's and one of the candidate's is the candidate's: as today.
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        worker_takes_the_row(&f);
        failed_note(&f, &head, 4, "2999-01-01T00:00:00Z", serde_json::json!([
            job("error", "mf: packing the job: tar: file changed as we read it", true),
            job("fail", "step 3 (tests) failed: exit 101", false),
        ]));
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert_eq!(e.retests, 0);
        assert_eq!(f.spooled(&head), 0, "no retest");
    }

    #[test]
    fn a_when_green_request_queues_the_head_once_its_own_ci_passes() {
        // mf-6ub: a reviewer who approves a branch whose CI is still running records the request;
        // the branch joins the queue when that head passes, without their asking again.
        let f = fx();
        let sha = f.commit("agent/wg", Some("main"), "wg");
        let (added, pending) = add_when_green(&f.forge, &f.owner, "r", &["agent/wg".to_string()]).unwrap();
        assert!(added.is_empty(), "not queueable yet: {added:?}");
        assert_eq!(pending.len(), 1, "{pending:?}");
        assert_eq!((pending[0].git_ref.as_str(), pending[0].sha.as_str(), pending[0].by.as_str()), ("refs/heads/agent/wg", sha.as_str(), "alex"), "{pending:?}");
        let row = f.forge.queue(Some("r")).unwrap().as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/wg").cloned().unwrap();
        assert_eq!(row["waiting_on"].as_str(), Some("ci"), "the queue says it waits for green: {row}");
        let why = row["why"].as_str().unwrap_or("");
        assert!(why.starts_with("queues when its CI passes (asked by alex at ") && why.ends_with(')'), "{row}");
        let text = crate::client::queue::queue_by_state(&f.forge.queue(Some("r")).unwrap());
        assert!(text.contains("queues when its CI passes"), "the text queue says it too: {text}");
        // A run stopped as unneeded (mf-b5a) is no verdict: the request neither queues nor errors
        // (the queue read's sweep lapses it once the head has moved).
        assert!(when_green_ci(&f.forge, "r", "refs/heads/agent/wg", &sha, "superseded").unwrap().is_none());
        assert_eq!(when_green_requests(&f.forge).unwrap().len(), 1, "the request stays");
        f.note_on(&sha, "refs/heads/agent/wg", "pass", 21, "2026-12-13T20:00:00Z");
        let queued = when_green_ci(&f.forge, "r", "refs/heads/agent/wg", &sha, "pass").unwrap().unwrap();
        assert_eq!((queued.git_ref.as_str(), queued.state.as_str(), queued.sha.as_deref()), ("refs/heads/agent/wg", "queued", Some(sha.as_str())), "{queued:?}");
        assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the request is done");
        let row = f.forge.queue(Some("r")).unwrap().as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/wg").cloned().unwrap();
        assert_eq!(row["waiting_on"], "queue", "{row}");
    }

    #[test]
    fn a_when_green_request_lapses_and_tells_its_requester_when_ci_fails_or_the_head_moves() {
        // mf-6ub: the requester hears when there is nothing to queue, so nobody waits on a request
        // that can never fire. A run's failure lapses it; so does a push to a new head.
        let f = fx();
        let (url, got) = crate::testfx::fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "alex", crate::wake::WICKET, "spiffe://t/z/wicket-review/a/alex").unwrap();
        let sha = f.commit("agent/wg", Some("main"), "wg");
        add_when_green(&f.forge, &f.owner, "r", &["agent/wg".to_string()]).unwrap();
        f.note_on(&sha, "refs/heads/agent/wg", "fail", 22, "2026-12-13T20:00:00Z");
        assert!(when_green_ci(&f.forge, "r", "refs/heads/agent/wg", &sha, "fail").unwrap().is_none());
        assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the failed request lapses");
        let sent = crate::testfx::messages(&got, 1);
        let body = &sent[0]["body"];
        assert_eq!((sent[0]["to"].as_str(), body["kind"].as_str(), body["repo"].as_str(), body["branch"].as_str(), body["sha"].as_str()), (Some("spiffe://t/z/wicket-review/a/alex"), Some("when_green_lapsed"), Some("r"), Some("agent/wg"), Some(sha.as_str())), "{sent:?}");
        assert!(body["why"].as_str().unwrap_or("").contains("CI fail"), "{body}");
        // A second request on a fresh head, then another push: reading the queue lapses it and
        // says why.
        f.commit("agent/wg", None, "wg-fresh");
        add_when_green(&f.forge, &f.owner, "r", &["agent/wg".to_string()]).unwrap();
        f.commit("agent/wg", None, "wg-again");
        let _ = f.forge.queue(Some("r")).unwrap();
        assert!(when_green_requests(&f.forge).unwrap().is_empty(), "a moved head lapses the request");
        let sent = crate::testfx::messages(&got, 2);
        let body = &sent[1]["body"];
        assert_eq!(body["kind"], "when_green_lapsed", "{sent:?}");
        assert!(body["why"].as_str().unwrap_or("").contains("head moved"), "{body}");
    }

    #[test]
    fn a_queue_read_applies_a_when_green_request_whose_ci_already_concluded() {
        // mf-6ub review: a run can conclude while add_inner is between seeing "still running" and
        // committing its request, so the request is written for a head whose CI has already passed
        // and nothing fires it again. The queue read's sweep applies the note it finds, and lapses
        // a failed one. Pass note first, then the request: exactly that order.
        let f = fx();
        let passed = f.commit("agent/wg", Some("main"), "wg");
        f.note_on(&passed, "refs/heads/agent/wg", "pass", 31, "2026-12-13T21:00:00Z");
        let failed = f.commit("agent/wg-fail", Some("main"), "wg-fail");
        f.note_on(&failed, "refs/heads/agent/wg-fail", "fail", 32, "2026-12-13T21:00:00Z");
        let c = db(&f.forge).unwrap();
        for (branch, sha) in [("agent/wg", &passed), ("agent/wg-fail", &failed)] {
            c.execute(
                "INSERT INTO when_green (repo, git_ref, sha, by, on_behalf_of, at) VALUES ('r', ?1, ?2, 'alex', NULL, '2026-12-13T21:01:00Z')",
                rusqlite::params![format!("refs/heads/{branch}"), sha],
            ).unwrap();
        }
        let _ = f.forge.queue(Some("r")).unwrap();
        assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the queue read applied both requests");
        let e = f.entry("agent/wg");
        assert_eq!((e.git_ref.as_str(), e.state.as_str()), ("refs/heads/agent/wg", "queued"), "the passed head was queued: {e:?}");
        assert!(load(&f.forge).unwrap().iter().all(|e| e.git_ref != "refs/heads/agent/wg-fail"), "the failed head was not queued");
    }
}
