//! The merge queue (mf-grr.4). main only moves by fast-forward, so sibling
//! branches stop fitting once one of them lands. A branch put in a repo's queue
//! is worked in turn: if it is on main's head and green, it fast-forwards; if
//! main has moved, mf rebases it onto main on the server (the author stays as it
//! was; microforge is the committer, Alex's call), updates the branch, and its CI
//! runs again; a conflict or a failed run drops it from the queue with the reason.
//!
//! State: the `merge_queue` table in mf.db (mf-chb.1), one row per entry, worked by one thread;
//! an older `<root>/merge-queue.json` is imported once.

use crate::config::{Principal, Role};
use crate::forge::{Forge, MAIN};
use crate::git;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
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
    /// The commit mf is waiting on (its rebase, or the branch's head when queued).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    /// Its row in mf.db (0 before it has one).
    #[serde(skip)]
    pub id: i64,
}

impl Entry {
    pub fn open(&self) -> bool {
        matches!(self.state.as_str(), "queued" | "rebased")
    }
}

static FILE: Mutex<()> = Mutex::new(());

fn db(forge: &Forge) -> Result<rusqlite::Connection> {
    let c = crate::store::open(&forge.root.dir)?;
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_queue (
            id INTEGER PRIMARY KEY AUTOINCREMENT, repo TEXT NOT NULL, git_ref TEXT NOT NULL, by TEXT NOT NULL,
            on_behalf_of TEXT, added TEXT NOT NULL, state TEXT NOT NULL, why TEXT NOT NULL, sha TEXT, first_at INTEGER)",
    )?;
    crate::store::add_column(&c, "merge_queue", "first_at", "INTEGER")?;
    // The file an older mf kept, once.
    let old = forge.root.dir.join("merge-queue.json");
    if old.exists() {
        let s = std::fs::read_to_string(&old).with_context(|| format!("reading {}", old.display()))?;
        let q: Vec<Entry> = serde_json::from_str(&s).with_context(|| format!("parsing {}", old.display()))?;
        let tx = c.unchecked_transaction()?;
        for e in &q {
            insert(&tx, e)?;
        }
        tx.commit()?;
        std::fs::rename(&old, forge.root.dir.join("merge-queue.json.imported"))?;
    }
    Ok(c)
}

fn insert(c: &rusqlite::Connection, e: &Entry) -> Result<i64> {
    c.execute(
        "INSERT INTO merge_queue (repo, git_ref, by, on_behalf_of, added, state, why, sha) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        rusqlite::params![e.repo, e.git_ref, e.by, e.on_behalf_of, e.added, e.state, e.why, e.sha],
    )?;
    Ok(c.last_insert_rowid())
}

pub fn load(forge: &Forge) -> Result<Vec<Entry>> {
    let c = db(forge)?;
    let mut st = c.prepare("SELECT id, repo, git_ref, by, on_behalf_of, added, state, why, sha FROM merge_queue
         ORDER BY CASE WHEN state = 'rebased' THEN 0 WHEN first_at IS NOT NULL THEN 1 ELSE 2 END, first_at DESC, id")?;
    let v = st
        .query_map([], |r| {
            Ok(Entry { id: r.get(0)?, repo: r.get(1)?, git_ref: r.get(2)?, by: r.get(3)?, on_behalf_of: r.get(4)?, added: r.get(5)?, state: r.get(6)?, why: r.get(7)?, sha: r.get(8)? })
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
        tx.execute("UPDATE merge_queue SET state = ?1, why = ?2, sha = ?3 WHERE id = ?4", rusqlite::params![e.state, e.why, e.sha, e.id])?;
    }
    tx.execute(
        "DELETE FROM merge_queue WHERE state NOT IN ('queued', 'rebased') AND id NOT IN
           (SELECT id FROM merge_queue WHERE state NOT IN ('queued', 'rebased') ORDER BY id DESC LIMIT ?1)",
        [KEEP_DONE],
    )?;
    tx.commit()?;
    Ok(())
}

/// Put branches in their repo's queue, in this order. One already queued keeps its place.
pub fn add(forge: &Forge, p: &Principal, repo: &str, refs: &[String]) -> Result<Vec<Entry>> {
    let _g = FILE.lock().unwrap();
    let r = forge.repo(repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let q = load(forge)?;
    let c = db(forge)?;
    let tx = c.unchecked_transaction()?;
    let mut added = vec![];
    for b in refs {
        let full = if b.starts_with("refs/") { b.clone() } else { format!("refs/heads/{b}") };
        if full == MAIN {
            bail!("main can't be queued");
        }
        let sha = git::resolve(&r, &full)?.with_context(|| format!("no branch {b}"))?;
        if q.iter().any(|e| e.open() && e.repo == repo && e.git_ref == full) {
            continue;
        }
        if added.iter().any(|e: &Entry| e.git_ref == full) {
            continue;
        }
        let mut e = Entry {
            repo: repo.into(),
            git_ref: full,
            by: p.actor(),
            on_behalf_of: p.on_behalf_of(),
            added: crate::forge::now(),
            state: "queued".into(),
            why: "waiting its turn".into(),
            sha: Some(sha),
            id: 0,
        };
        e.id = insert(&tx, &e)?;
        added.push(e);
    }
    tx.commit()?;
    Ok(added)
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

/// Rebase `sha` onto `main` in a worktree of the bare repo: the new head, or the conflicting files.
fn rebase(repo: &Path, work: &Path, sha: &str, main: &str) -> Result<std::result::Result<String, Vec<String>>> {
    std::fs::create_dir_all(work)?;
    let dir = tempfile::Builder::new().prefix("mf-rebase-").tempdir_in(work)?;
    let wt = dir.path().join("wt");
    let g = |args: &[&str], cwd: Option<&Path>| -> std::process::Output {
        let mut c = std::process::Command::new("git");
        if let Some(d) = cwd {
            c.arg("-C").arg(d);
        } else {
            c.arg("--git-dir").arg(repo);
        }
        // microforge commits the rebase; each commit keeps its own author.
        c.env("GIT_COMMITTER_NAME", "microforge").env("GIT_COMMITTER_EMAIL", "mf@localhost").env_remove("GIT_AUTHOR_NAME").env_remove("GIT_AUTHOR_EMAIL");
        c.args(args).output().expect("running git")
    };
    let o = g(&["worktree", "add", "--detach", "--quiet", &wt.to_string_lossy(), sha], None);
    if !o.status.success() {
        bail!("git worktree add: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    let result = (|| {
        let o = g(&["-c", "core.hooksPath=/dev/null", "rebase", "--quiet", main], Some(&wt));
        if !o.status.success() {
            let c = g(&["diff", "--name-only", "--diff-filter=U"], Some(&wt));
            let files: Vec<String> = String::from_utf8_lossy(&c.stdout).lines().map(str::to_string).collect();
            g(&["rebase", "--abort"], Some(&wt));
            return Ok(Err(if files.is_empty() { vec![String::from_utf8_lossy(&o.stderr).trim().to_string()] } else { files }));
        }
        let h = g(&["rev-parse", "HEAD"], Some(&wt));
        Ok(Ok(String::from_utf8_lossy(&h.stdout).trim().to_string()))
    })();
    g(&["worktree", "remove", "--force", &wt.to_string_lossy()], None);
    g(&["worktree", "prune"], None);
    result
}

/// One step of each repo's queue: its first open entry, moved as far as it can go now.
pub fn step(forge: &Forge) -> Result<()> {
    let _g = FILE.lock().unwrap();
    let mut q = load(forge)?;
    let repos: Vec<String> = {
        let mut r: Vec<String> = q.iter().filter(|e| e.open()).map(|e| e.repo.clone()).collect();
        r.dedup();
        r
    };
    let mut changed = vec![];
    for name in repos {
        let Some(i) = q.iter().position(|e| e.open() && e.repo == name) else { continue };
        let before = q[i].clone();
        if let Err(e) = step_one(forge, &mut q[i]) {
            q[i].why = format!("{e:#}");
        }
        if q[i] != before {
            changed.push(i);
        }
    }
    if !changed.is_empty() {
        save_changed(forge, &changed.iter().map(|&i| &q[i]).collect::<Vec<_>>())?;
    }
    Ok(())
}

fn step_one(forge: &Forge, e: &mut Entry) -> Result<()> {
    let repo = forge.repo(&e.repo).map_err(|x| anyhow::anyhow!("{x:?}"))?;
    let drop = |e: &mut Entry, why: String| {
        e.state = "dropped".into();
        e.why = why;
    };
    let Some(head) = git::resolve(&repo, &e.git_ref)? else {
        drop(e, "the branch is gone".into());
        return Ok(());
    };
    let main = git::resolve(&repo, MAIN)?;
    if let Some(m) = &main {
        if git::is_ancestor(&repo, &head, m)? {
            e.state = "merged".into();
            e.why = "already on main".into();
            return Ok(());
        }
    }
    // Someone pushed to the branch since mf last looked: start again from there.
    if e.sha.as_deref() != Some(head.as_str()) {
        e.sha = Some(head.clone());
        e.state = "queued".into();
    }
    let fits = match &main {
        None => true,
        Some(m) => git::is_ancestor(&repo, m, &head)?,
    };
    if !fits {
        let m = main.clone().unwrap();
        match rebase(&repo, &forge.root.work_dir(), &head, &m)? {
            Err(files) => drop(e, format!("conflicts with main: {}", files.join(", "))),
            Ok(new) => {
                git::update_ref(&repo, &e.git_ref, &new, &head, "mf merge queue: rebased onto main")?;
                let job = crate::hooks::Job { repo: e.repo.clone(), git_ref: e.git_ref.clone(), sha: new.clone(), pushed_by: "mf-queue".into(), on_behalf_of: None };
                crate::hooks::spool_job(&forge.root.dir, &job)?;
                e.sha = Some(new.clone());
                e.state = "rebased".into();
                e.why = format!("rebased onto main {}; waiting on CI for {}", &m[..12], &new[..12]);
            }
        }
        return Ok(());
    }
    let ci = forge.ci_note(&repo, &head).map_err(|x| anyhow::anyhow!("{x:?}"))?;
    match ci.as_ref().filter(|n| n.sha == head).map(|n| n.status.as_str()) {
        Some("pass") => {
            let p = Principal { user: e.on_behalf_of.clone().unwrap_or_else(|| e.by.clone()), role: Role::Agent, agent: e.on_behalf_of.as_ref().map(|_| e.by.clone()), repos: None, expires: None, read_only: false, push: None, no_merge: false };
            match forge.merge(&p, &e.repo, &e.git_ref) {
                Ok(_) => {
                    e.state = "merged".into();
                    e.why = format!("merged {}", &head[..12]);
                }
                Err(x) => drop(e, format!("the merge was refused: {x:?}")),
            }
        }
        Some("fail") | Some("error") => drop(e, format!("CI didn't pass for {}", &head[..12])),
        Some(_) => e.why = format!("waiting on CI for {}", &head[..12]),
        None => {
            // Never run (or run for an older head): ask for it once.
            if !e.why.starts_with("waiting on CI") {
                let job = crate::hooks::Job { repo: e.repo.clone(), git_ref: e.git_ref.clone(), sha: head.clone(), pushed_by: "mf-queue".into(), on_behalf_of: None };
                crate::hooks::spool_job(&forge.root.dir, &job)?;
            }
            e.why = format!("waiting on CI for {}", &head[..12]);
        }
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

    #[test]
    fn first_goes_behind_the_entry_in_ci_and_ahead_of_the_rest() {
        let d = tempfile::tempdir().unwrap();
        let root = crate::config::Root::new(d.path());
        root.ensure().unwrap();
        let forge = Forge::new(root);
        let owner = Principal { user: "alex".into(), role: crate::config::Role::Owner, agent: None, repos: None, expires: None, read_only: false, push: None, no_merge: false };
        forge.repo_create(&owner, "r").unwrap();
        let c = db(&forge).unwrap();
        for (b, state) in [("a", "rebased"), ("b", "queued"), ("c", "queued"), ("d", "merged")] {
            let e = Entry { repo: "r".into(), git_ref: format!("refs/heads/agent/{b}"), by: "x".into(), on_behalf_of: None, added: String::new(), state: state.into(), why: String::new(), sha: None, id: 0 };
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
}
