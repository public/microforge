//! What becomes of a passkey request for a merge (mf-elq1).
//!
//! It has no end time. It stays open while its branch and protected files are as they were asked
//! about and something still waits for it. Whether it does is worked out from the repo and mf.db
//! (`standing`), so a stop of mf between an event and its write leaves nothing open for ever and
//! nothing signable that shouldn't be; `ended` only records what was found. A git, review or
//! database read that fails ends nothing and signs nothing.
//!
//! The rows are the `approvals` table's. An ended one keeps `state = 'waiting'` with `expires` at
//! the moment it ended, so an older mf reads it as expired and asks again, never as refused.

use crate::config::Root;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use std::path::PathBuf;

/// `expires` of an open merge request: the year 9999.
pub(crate) const NO_END: i64 = 253_402_300_799;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

pub(crate) fn db(root: &Root) -> Result<Connection> {
    crate::merge_queue::db_root(root)
}

/// A row of `approvals`.
pub(crate) struct Ask {
    pub id: String,
    pub user: String,
    pub action: String,
    pub asked_by: String,
    pub state: String,
    pub created: i64,
    pub expires: i64,
    /// `merge` or `text`, by the code that made it; None for a row from before the column.
    pub kind: Option<String>,
    pub ended: Option<String>,
    pub ended_why: Option<String>,
    /// Whether a queue entry or a `--when-green` request has held its branch at its commit.
    pub held: bool,
}

/// What a merge request's action names.
pub(crate) struct Merge {
    pub git_ref: String,
    pub sha: String,
    pub repo: String,
    pub digest: String,
}

pub(crate) fn parse(action: &str) -> Option<Merge> {
    let (git_ref, sha, repo, digest) = crate::policy::parse_merge_action(action)?;
    Some(Merge { git_ref, sha, repo, digest })
}

impl Ask {
    /// The merge this asks about. A free-text request that only reads like one is none.
    pub fn merge(&self) -> Option<Merge> {
        if self.kind.as_deref() == Some("text") { None } else { parse(&self.action) }
    }

    /// Open in the table: waiting, not ended, its time not up.
    pub fn live(&self) -> bool {
        self.state == "waiting" && self.ended.is_none() && self.expires > now()
    }
}

const COLS: &str = "id, user, action, asked_by, state, created, expires, kind, ended, ended_why, held";

fn ask_row(r: &Row<'_>) -> rusqlite::Result<Ask> {
    Ok(Ask {
        id: r.get(0)?,
        user: r.get(1)?,
        action: r.get(2)?,
        asked_by: r.get(3)?,
        state: r.get(4)?,
        created: r.get(5)?,
        expires: r.get(6)?,
        kind: r.get(7)?,
        ended: r.get(8)?,
        ended_why: r.get(9)?,
        held: r.get::<_, Option<i64>>(10)?.unwrap_or(0) != 0,
    })
}

pub(crate) fn load(c: &Connection, id: &str) -> rusqlite::Result<Option<Ask>> {
    c.query_row(&format!("SELECT {COLS} FROM approvals WHERE id = ?1"), [id], ask_row).optional()
}

/// The open rows, newest first; `user`'s only when given.
pub(crate) fn live(c: &Connection, user: Option<&str>) -> rusqlite::Result<Vec<Ask>> {
    let mut st = c.prepare(&format!(
        "SELECT {COLS} FROM approvals WHERE state = 'waiting' AND ended IS NULL AND expires > ?1 AND (?2 IS NULL OR user = ?2) ORDER BY created DESC, rowid DESC"
    ))?;
    st.query_map(params![now(), user], ask_row)?.collect()
}

/// The open request for `a`'s branch and person other than `a`: where an old link leads.
pub(crate) fn current(c: &Connection, a: &Ask) -> Option<String> {
    let m = a.merge()?;
    live(c, Some(&a.user)).ok()?.into_iter().find(|o| o.id != a.id && o.merge().is_some_and(|n| n.repo == m.repo && n.git_ref == m.git_ref)).map(|o| o.id)
}

/// The person last asked about a merge of `repo`'s `git_ref`.
pub(crate) fn asked_of(root: &Root, repo: &str, git_ref: &str) -> Option<String> {
    let c = db(root).ok()?;
    let mut st = c.prepare("SELECT action, user FROM approvals WHERE substr(action, 1, length(?1)) = ?1 AND kind IS NOT 'text' ORDER BY created DESC, rowid DESC").ok()?;
    let rows = st.query_map([format!("merge {git_ref} at ")], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).ok()?;
    rows.filter_map(Result::ok).find(|(action, _)| parse(action).is_some_and(|m| m.repo == repo)).map(|(_, user)| user)
}

/// Where a request stands now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Standing {
    /// Waiting for the signature, and signable.
    Open,
    Approved,
    Refused,
    /// A free-text request whose hour is over.
    Expired,
    /// The branch's head isn't the commit asked about: not signable until its merge is asked for.
    Parked,
    /// What held it no longer does; the sweep ends it (never anybody else).
    Idle,
    /// The protected change no longer reads as the request says.
    Stale,
    /// mf couldn't read what it needs: nothing ends, nothing is signed.
    Unreadable,
    /// It asks for nothing any more: `replaced`, `merged` or `withdrawn`, and why.
    Ended(String, String),
}

fn ended(kind: &str, why: &str) -> Standing {
    Standing::Ended(kind.into(), why.into())
}

/// Whether anything holds `git_ref` for a merge: a `--when-green` request or an open queue entry.
/// With `sha`, a request counts only for that commit.
fn holds(c: &Connection, repo: &str, git_ref: &str, sha: Option<&str>) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM when_green WHERE repo = ?1 AND git_ref = ?2 AND (?3 IS NULL OR sha = ?3))
             OR EXISTS(SELECT 1 FROM merge_queue WHERE repo = ?1 AND git_ref = ?2 AND state IN ('queued', 'rebased'))",
        params![repo, git_ref, sha],
        |r| r.get(0),
    )
}

/// A `--when-green` request or a queue entry now holds `git_ref` at `sha`: the open requests for
/// exactly that are marked, in the same transaction as the row that holds them.
pub(crate) fn mark_held(c: &Connection, repo: &str, git_ref: &str, sha: &str) -> rusqlite::Result<()> {
    let prefix = format!("merge {git_ref} at {sha} into main of {repo}, ");
    c.execute(
        "UPDATE approvals SET held = 1 WHERE state = 'waiting' AND ended IS NULL AND held IS NOT 1 AND substr(action, 1, length(?1)) = ?1",
        [prefix],
    )?;
    Ok(())
}

/// Logs `line` once in this process: the ticks that find the same thing again say nothing.
pub(crate) fn say_once(line: String) {
    static SAID: std::sync::Mutex<std::collections::BTreeSet<String>> = std::sync::Mutex::new(std::collections::BTreeSet::new());
    if SAID.lock().unwrap_or_else(|e| e.into_inner()).insert(line.clone()) {
        eprintln!("{line}");
    }
}

/// Says once per request and reason why it couldn't be checked.
fn unreadable(a: &Ask, why: &anyhow::Error) -> Standing {
    say_once(format!("mf: passkey request {}: can't check it: {why:#}", a.id));
    Standing::Unreadable
}

/// Where `a` stands. `signing` also works out the protected change again and holds it against the
/// action (several git processes; the sweep doesn't need it, as a changed version ends nothing).
pub(crate) fn standing(root: &Root, c: &Connection, a: &Ask, signing: bool) -> Standing {
    match a.state.as_str() {
        "approved" => return Standing::Approved,
        "waiting" => {}
        _ => return Standing::Refused,
    }
    if let Some(kind) = &a.ended {
        return ended(kind, a.ended_why.as_deref().unwrap_or_default());
    }
    let found = match a.merge() {
        Some(m) => of_merge(root, c, a, &m, signing),
        None if a.expires <= now() => Ok(Standing::Expired),
        // A free-text request that reads like a merge: its signature counts as one by its text, so
        // the protected change is still checked.
        None => match parse(&a.action) {
            Some(m) if signing => repo_of(root, &m).and_then(|d| Ok(if version_fits(&d, a, &m)? { Standing::Open } else { Standing::Stale })),
            _ => Ok(Standing::Open),
        },
    };
    found.unwrap_or_else(|e| unreadable(a, &e))
}

fn repo_of(root: &Root, m: &Merge) -> Result<PathBuf> {
    crate::base::repo(root, &m.repo).map_err(|e| anyhow::anyhow!("repo {}: {e:?}", m.repo))
}

fn version_fits(dir: &std::path::Path, a: &Ask, m: &Merge) -> Result<bool> {
    let main = crate::git::resolve(dir, crate::base::MAIN)?;
    let said = |e: crate::base::Error| anyhow::anyhow!("{e:?}");
    let paths = crate::policy::human_only_changes(dir, main.as_deref(), &m.sha).map_err(said)?;
    if paths.is_empty() {
        return Ok(false);
    }
    let digest = crate::policy::protected_digest(dir, main.as_deref(), &m.sha, &paths).map_err(said)?;
    Ok(crate::policy::merge_action(&m.repo, &m.git_ref, &m.sha, &paths, &digest) == a.action)
}

fn of_merge(root: &Root, c: &Connection, a: &Ask, m: &Merge, signing: bool) -> Result<Standing> {
    // Gone only when the directory surely is: one that can't be looked at is a read error.
    if root.repo_path(&m.repo).is_ok_and(|p| matches!(p.try_exists(), Ok(false))) {
        return Ok(ended("withdrawn", "that repo is gone"));
    }
    let dir = repo_of(root, m)?;
    let main = crate::git::resolve(&dir, crate::base::MAIN).context("reading main")?;
    let head = crate::git::resolve(&dir, &m.git_ref).context("reading the branch")?;
    // Merged before gone: a merged branch is archived. Only this request's own commit counts, as
    // branch names are used again.
    if let Some(main) = &main
        && crate::git::resolve(&dir, &m.sha)?.is_some()
        && crate::git::is_ancestor(&dir, &m.sha, main)?
    {
        return Ok(ended("merged", "its commit is on main"));
    }
    let landed: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM merge_queue WHERE repo = ?1 AND git_ref = ?2 AND state = 'merged' AND (sha = ?3 OR head = ?3 OR approved = ?3))",
        params![m.repo, m.git_ref, m.sha],
        |r| r.get(0),
    )?;
    if landed {
        return Ok(ended("merged", "the merge queue merged it"));
    }
    let Some(head) = head else {
        if !crate::git::ref_absent(&dir, &m.git_ref)? {
            anyhow::bail!("the branch's commit can't be read");
        }
        return Ok(ended("withdrawn", "the branch is gone"));
    };
    if a.expires <= now() {
        // A row from before mf-elq1 whose hour ran out: not brought back.
        return Ok(match current(c, a) {
            Some(_) => ended("replaced", "a newer request stands for this branch"),
            None => ended("withdrawn", "it was asked before requests stayed open, and its time ran out"),
        });
    }
    if head != m.sha {
        return Ok(Standing::Parked);
    }
    if a.held {
        if !holds(c, &m.repo, &m.git_ref, None)? {
            return Ok(Standing::Idle);
        }
    } else {
        // Nothing but this request waits (a direct `mf merge`): a reviewer's changes since it
        // was asked end it. What is queued or waits for CI is judged by the queue.
        let reviews = crate::reviews::Reviews::verdicts(&crate::reviews::RepoReviews::new(&dir), &m.sha)?;
        if let Some(by) = crate::merge_queue::changes_after(&dir, &reviews, &m.sha, a.created)? {
            return Ok(ended("withdrawn", &format!("{by} asked for changes")));
        }
    }
    Ok(if !signing || version_fits(&dir, a, m)? { Standing::Open } else { Standing::Stale })
}

/// Records that `a` ended, if `s` says so and the row is still as it was read.
pub(crate) fn settle(c: &Connection, a: &Ask, s: &Standing) -> rusqlite::Result<()> {
    if let Standing::Ended(kind, why) = s
        && a.live()
    {
        c.execute(
            "UPDATE approvals SET ended = ?3, ended_why = ?4, expires = ?5 WHERE id = ?1 AND action = ?2 AND state = 'waiting' AND ended IS NULL AND created = ?6",
            params![a.id, a.action, kind, why, now(), a.created],
        )?;
    }
    Ok(())
}

/// Ends `a`, which was held and is not: looked at again with the queue's lock held by the caller,
/// so nothing is on its way from a `--when-green` request into the queue.
fn withdraw_idle(c: &Connection, a: &Ask, m: &Merge) -> rusqlite::Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    if let Some(now) = load(&tx, &a.id)?
        && now.held
        && !holds(&tx, &m.repo, &m.git_ref, None)?
    {
        settle(&tx, a, &ended("withdrawn", "it is no longer queued or waiting to be"))?;
    }
    tx.commit()
}

/// Ends every open passkey request for `git_ref` when its branch is archived: a withdrawn request,
/// never signable again. Other branches' requests stay.
pub(crate) fn end_archived(root: &Root, repo: &str, git_ref: &str, why: &str) -> Result<()> {
    end_archived_scoped(root, repo, git_ref, None, why)
}

/// As `end_archived`, but when `sha` is Some only asks for that commit end; a new branch of the
/// same name at another commit keeps its own asks. A signed, unused approval of that branch and
/// commit ends too (mf-nrbh round 4): the passkey is not honoured after an archive and restore,
/// while one already used by a merge stays as history.
pub(crate) fn end_archived_scoped(root: &Root, repo: &str, git_ref: &str, sha: Option<&str>, why: &str) -> Result<()> {
    let c = db(root)?;
    for a in live(&c, None)? {
        if let Some(m) = a.merge()
            && m.repo == repo
            && m.git_ref == git_ref
            && sha.is_none_or(|s| m.sha == s)
        {
            settle(&c, &a, &ended("withdrawn", why))?;
        }
    }
    let signed: Vec<Ask> = {
        let mut st = c.prepare(&format!("SELECT {COLS} FROM approvals WHERE state = 'approved' AND ended IS NULL"))?;
        st.query_map([], ask_row)?.collect::<rusqlite::Result<_>>()?
    };
    if signed.is_empty() {
        return Ok(());
    }
    let repo_dir = crate::base::repo(root, repo).map_err(|e| anyhow::anyhow!("{e}"))?;
    let log = crate::audit_map::read(&repo_dir)?;
    let used: std::collections::HashSet<String> = log
        .text
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["event"] == "merge")
        .filter_map(|v| v["approval"].as_str().map(str::to_string))
        .collect();
    for a in signed {
        let Some(m) = a.merge() else { continue };
        if m.repo != repo || m.git_ref != git_ref || !sha.is_none_or(|s| m.sha == s) || used.contains(&a.id) {
            continue;
        }
        // Keep the signature columns and action; as an ended row, old mf reads it as expired and
        // this mf asks for a new approval rather than honouring the old one.
        c.execute(
            "UPDATE approvals SET state = 'waiting', ended = 'withdrawn', ended_why = ?2, expires = ?3 WHERE id = ?1 AND state = 'approved' AND ended IS NULL",
            params![a.id, why, now()],
        )?;
    }
    Ok(())
}

/// One pass over the open merge requests: ends those that ask for nothing any more. The git and
/// review reads are made with no lock; `lock` takes the queue's, only to end one that nothing
/// holds (None while another has it: the next pass does that). Writes only on a change.
pub(crate) fn sweep<G>(root: &Root, mut lock: impl FnMut() -> Option<G>) -> Result<()> {
    let c = db(root)?;
    for a in live(&c, None)? {
        let Some(m) = a.merge() else { continue };
        match standing(root, &c, &a, false) {
            s @ Standing::Ended(..) => settle(&c, &a, &s)?,
            Standing::Idle => {
                if let Some(_file) = lock() {
                    withdraw_idle(&c, &a, &m)?;
                }
            }
            Standing::Unreadable => {}
            // An open row from before mf-elq1, or an older mf's, loses its end time.
            _ if a.expires != NO_END => {
                let held = a.held || holds(&c, &m.repo, &m.git_ref, Some(&m.sha))?;
                c.execute(
                    "UPDATE approvals SET expires = ?2, held = ?3 WHERE id = ?1 AND state = 'waiting' AND ended IS NULL",
                    params![a.id, NO_END, held],
                )?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// What `ask` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Asked {
    Signed(String),
    Waiting(String),
}

/// The open request for `user`'s merge `action`, found or made: there is one per branch. The same
/// version of the protected files keeps its id and takes the new text (a new head); any other open
/// request for the branch ends as replaced, in the same transaction. `id` and `nonce` are used
/// for a new row. A request asked again counts as asked now: only changes a reviewer asks for
/// from here on end it. Ok is the open request's id, unless the text was signed meanwhile: then
/// `Signed`, and nothing is written.
pub(crate) fn ask(c: &Connection, user: &str, asked_by: &str, action: &str, m: &Merge, id: &str, nonce: &[u8]) -> rusqlite::Result<Asked> {
    let tx = rusqlite::Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    let signed: Option<String> = tx
        .query_row("SELECT id FROM approvals WHERE user = ?1 AND action = ?2 AND state = 'approved' ORDER BY created DESC LIMIT 1", params![user, action], |r| r.get(0))
        .optional()?;
    if let Some(id) = signed {
        return Ok(Asked::Signed(id));
    }
    let mine: Vec<(Ask, Merge)> = live(&tx, Some(user))?
        .into_iter()
        .filter_map(|a| a.merge().map(|n| (a, n)))
        .filter(|(_, n)| n.repo == m.repo && n.git_ref == m.git_ref)
        .collect();
    let same = mine.iter().find(|(a, _)| a.action == action).or_else(|| mine.iter().find(|(_, n)| n.digest == m.digest));
    let held = holds(&tx, &m.repo, &m.git_ref, Some(&m.sha))?;
    let t = now();
    let chosen = match same {
        Some((a, _)) => {
            tx.execute("UPDATE approvals SET action = ?2, held = ?3, expires = ?4, kind = 'merge', created = ?5 WHERE id = ?1", params![a.id, action, held, NO_END, t])?;
            a.id.clone()
        }
        None => {
            tx.execute(
                "INSERT INTO approvals (id, user, action, asked_by, nonce, state, created, expires, kind, held) VALUES (?1, ?2, ?3, ?4, ?5, 'waiting', ?6, ?7, 'merge', ?8)",
                params![id, user, action, asked_by, nonce, t, NO_END, held],
            )?;
            id.to_string()
        }
    };
    for (a, _) in mine.iter().filter(|(a, _)| a.id != chosen) {
        tx.execute(
            "UPDATE approvals SET ended = 'replaced', ended_why = 'the protected files changed', expires = ?2 WHERE id = ?1",
            params![a.id, t],
        )?;
    }
    tx.commit()?;
    Ok(Asked::Waiting(chosen))
}

/// Moves `user`'s open request from the text `from` to `to` (a new head of the same protected
/// files, mf-sxdi.1). False when none is open with that text.
pub(crate) fn retarget(c: &Connection, user: &str, from: &str, to: &str) -> rusqlite::Result<bool> {
    let held = match parse(to) {
        Some(m) => holds(c, &m.repo, &m.git_ref, Some(&m.sha))?,
        None => false,
    };
    // The text changes, and with it the time of asking. A free-text request keeps its words.
    let n = c.execute(
        "UPDATE approvals SET action = ?3, expires = ?5, held = ?6, created = ?4
         WHERE user = ?1 AND action = ?2 AND state = 'waiting' AND ended IS NULL AND expires > ?4 AND kind IS NOT 'text'",
        params![user, from, to, now(), NO_END, held],
    )?;
    Ok(n > 0)
}

#[cfg(test)]
mod tests;
