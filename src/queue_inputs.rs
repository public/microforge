//! What a merge queue candidate was built from (mf-ms8z). A candidate is one squashed commit, so
//! its own history doesn't say which branches and commits went into it. The queue records that as
//! it builds each one, and whether a candidate may leave mf is decided on that record alone, not on
//! whatever else the queue holds then.
//!
//! The `queue_inputs` table in mf.db holds a row per candidate, written before the candidate gets
//! its ref, so nothing can ask about one whose record is still to come. A row goes only once its
//! entry has left the queue's kept rows and no waiting or running CI run or box names the commit.
//! An older mf ignores the table. A candidate with no record that fits it (built before this, by an
//! older mf after a rollback, or cut off half way) is judged on every open entry of its queue.

use crate::ci_github::{commits_kept_home, glob};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

/// A branch that went into a candidate, at the head it had then.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Source {
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub head: String,
    /// The candidate it was squashed into: once main has that commit, the branch has landed, and is
    /// no longer something a candidate holds beyond main.
    pub candidate: String,
}

/// A merge queue entry, as the transport decision reads it.
#[derive(Debug, Clone)]
pub struct Row {
    pub git_ref: String,
    /// The branch's head the queue last had; None before it has one.
    pub head: Option<String>,
    pub open: bool,
}

/// What mf knows of one candidate and of its queue.
#[derive(Debug, Clone, Default)]
pub struct Queue {
    /// The queue's entries, the finished ones it still keeps too.
    pub rows: Vec<Row>,
    /// Every branch the candidate holds beyond main, itself included; None when mf can't say.
    pub inputs: Option<Vec<Source>>,
}

fn table(c: &Connection) -> Result<()> {
    c.execute(
        "CREATE TABLE IF NOT EXISTS queue_inputs (repo TEXT NOT NULL, entry INTEGER NOT NULL, candidate TEXT NOT NULL, base TEXT NOT NULL, sources TEXT NOT NULL, PRIMARY KEY (repo, entry, candidate))",
        [],
    )?;
    Ok(())
}

/// Records `candidate` of queue entry `entry`, built on `base` from `source` on top of what `below`
/// holds, and returns all it holds. `below`: what `base` holds beyond main (empty for main itself);
/// None when that is unknown, and then so is this candidate's, and an older record of it goes.
/// The rows nothing can ask for any more go too.
pub(crate) fn record(c: &Connection, repo: &str, entry: i64, candidate: &str, base: &str, source: Source, below: Option<Vec<Source>>) -> Result<Option<Vec<Source>>> {
    table(c)?;
    let sources = below.map(|mut s| {
        s.push(source);
        s
    });
    let tx = c.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM queue_inputs WHERE repo = ?1 AND entry NOT IN (SELECT id FROM merge_queue) AND candidate NOT IN (SELECT sha FROM spool WHERE repo = ?1) AND candidate NOT IN (SELECT sha FROM spawn_boxes WHERE repo = ?1)",
        [repo],
    )?;
    tx.execute("DELETE FROM queue_inputs WHERE repo = ?1 AND entry = ?2 AND candidate = ?3", params![repo, entry, candidate])?;
    if let Some(sources) = &sources {
        tx.execute(
            "INSERT INTO queue_inputs (repo, entry, candidate, base, sources) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![repo, entry, candidate, base, serde_json::to_string(sources)?],
        )?;
    }
    tx.commit()?;
    Ok(sources)
}

/// What `candidate` of `entry` holds, if mf recorded it and the record fits the commit: its base
/// is the candidate's first parent, and it names at least one branch. Err when either can't be
/// read.
pub(crate) fn recorded(c: &Connection, bare: &Path, repo: &str, entry: i64, candidate: &str) -> Result<Option<Vec<Source>>> {
    table(c)?;
    let row: Option<(String, String)> = c
        .query_row("SELECT base, sources FROM queue_inputs WHERE repo = ?1 AND entry = ?2 AND candidate = ?3", params![repo, entry, candidate], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((base, sources)) = row else { return Ok(None) };
    if git(bare, &["rev-parse", "--verify", "--quiet", &format!("{candidate}^")])?.trim() != base {
        return Ok(None);
    }
    Ok(serde_json::from_str::<Vec<Source>>(&sources).ok().filter(|s| !s.is_empty()))
}

/// Reads what is known of the candidate `sha` named by `candidate_ref`. Err when mf.db can't be
/// read: never an empty queue.
pub(crate) fn read(forge: &crate::forge::Forge, bare: &Path, repo: &str, candidate_ref: &str, sha: &str) -> Result<Queue> {
    let entries = crate::merge_queue::load(forge)?;
    let rows = entries.iter().filter(|e| e.repo == repo).map(|e| Row { git_ref: e.git_ref.clone(), head: e.head.clone().or_else(|| e.approved.clone()), open: e.open() }).collect();
    let inputs = match candidate_ref.strip_prefix("refs/mf/queue/").and_then(|id| id.parse().ok()) {
        Some(entry) => recorded(&crate::store::open(&forge.root.dir)?, bare, repo, entry, sha)?,
        None => None,
    };
    Ok(Queue { rows, inputs })
}

fn git(bare: &Path, args: &[&str]) -> Result<String> {
    let o = Command::new("git").arg("--git-dir").arg(bare).args(args).output().context("running git")?;
    if !o.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

fn short_name(git_ref: &str) -> &str {
    git_ref.strip_prefix("refs/heads/").unwrap_or(git_ref)
}

fn home_pattern<'a>(home: &'a [String], git_ref: &str) -> Option<&'a String> {
    home.iter().find(|p| glob(p, short_name(git_ref)))
}

/// Why a candidate stays home for what went into it (its own name and history are the caller's to
/// check). With a record: a source named in `home`, a commit of a source saying so, or a commit
/// (or its patch) that a source shares with a branch named in `home`. Without one: any open entry
/// of the queue named so or saying so. Anything unread is home.
pub(crate) fn kept_home(bare: &Path, main: Option<&str>, home: &[String], queue: &Queue) -> Option<String> {
    let Some(inputs) = &queue.inputs else {
        for row in queue.rows.iter().filter(|r| r.open) {
            let b = short_name(&row.git_ref);
            if let Some(p) = home_pattern(home, b) {
                return Some(format!("the merge queue holds {b}, kept home ({p})"));
            }
            if let Some(why) = row.head.as_deref().and_then(|h| commits_kept_home(bare, h, main)) {
                return Some(format!("the merge queue holds {b}, and {why}"));
            }
        }
        return None;
    };
    // A branch that landed since is main's own now; one mf can't place stays.
    let inputs: Vec<&Source> = inputs.iter().filter(|s| !main.is_some_and(|m| crate::git::is_ancestor(bare, &s.candidate, m).unwrap_or(false))).collect();
    for s in &inputs {
        let b = short_name(&s.git_ref);
        if let Some(p) = home_pattern(home, b) {
            return Some(format!("it holds {b}, kept home ({p})"));
        }
        if let Some(why) = commits_kept_home(bare, &s.head, main) {
            return Some(format!("it holds {b}, and {why}"));
        }
    }
    match shares_with_home(bare, main, home, &queue.rows, &inputs) {
        Ok(why) => why,
        Err(e) => Some(format!("what it holds can't be compared with the branches kept home: {e:#}")),
    }
}

/// Whether a source has a commit beyond main, or the patch of one, that a branch named in `home`
/// has too: the branches mf has now, and the queue's entries.
fn shares_with_home(bare: &Path, main: Option<&str>, home: &[String], rows: &[Row], inputs: &[&Source]) -> Result<Option<String>> {
    if home.is_empty() {
        return Ok(None);
    }
    let mut kept: Vec<(String, String)> = git(bare, &["for-each-ref", "--format=%(refname) %(objectname)", "refs/heads/"])?
        .lines()
        .filter_map(|l| l.split_once(' ').map(|(r, h)| (r.to_string(), h.to_string())))
        .collect();
    // An entry's head outlives its branch. One git has pruned is in no source's history.
    kept.extend(rows.iter().filter_map(|r| Some((r.git_ref.clone(), r.head.clone()?))).filter(|(_, h)| git(bare, &["cat-file", "-e", &format!("{h}^{{commit}}")]).is_ok()));
    kept.retain(|(r, _)| home_pattern(home, r).is_some());
    kept.sort();
    kept.dedup();
    let not_main = main.map(|m| format!("^{m}"));
    for s in inputs {
        let mut own = vec!["rev-list", "--count", &s.head];
        own.extend(not_main.as_deref());
        let all = git(bare, &own)?;
        for (r, h) in &kept {
            let not_kept = format!("^{h}");
            let range = format!("{h}...{}", s.head);
            let mut log = vec!["log", "--cherry-mark", "--left-right", "--format=%m", &range];
            log.extend(not_main.as_deref());
            let apart = git(bare, &[own.as_slice(), &[not_kept.as_str()]].concat())?;
            if apart != all || git(bare, &log)?.lines().any(|m| m == "=") {
                return Ok(Some(format!("{} shares commits with {}, kept home", short_name(&s.git_ref), short_name(r))));
            }
        }
    }
    Ok(None)
}
