//! The merge queue (mf-grr.4). main only moves by fast-forward, so sibling
//! branches stop fitting once one of them lands. A branch put in a repo's queue
//! is worked in turn: if it is on main's head and green, it fast-forwards; if
//! main has moved, mf rebases it onto main on the server (the author stays as it
//! was; microforge is the committer, Alex's call), updates the branch, and its CI
//! runs again; a conflict or a failed run drops it from the queue with the reason.
//!
//! State: `<root>/merge-queue.json`, one list of entries, worked by one thread.

use crate::config::{Principal, Role};
use crate::forge::{Forge, MAIN};
use crate::git;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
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
}

impl Entry {
    pub fn open(&self) -> bool {
        matches!(self.state.as_str(), "queued" | "rebased")
    }
}

static FILE: Mutex<()> = Mutex::new(());

fn path(forge: &Forge) -> PathBuf {
    forge.root.dir.join("merge-queue.json")
}

pub fn load(forge: &Forge) -> Result<Vec<Entry>> {
    let p = path(forge);
    if !p.exists() {
        return Ok(vec![]);
    }
    let s = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
    serde_json::from_str(&s).with_context(|| format!("parsing {}", p.display()))
}

/// The most finished entries (merged or dropped) the file keeps, newest last.
const KEEP_DONE: usize = 50;

fn save(forge: &Forge, q: &[Entry]) -> Result<()> {
    let done = q.iter().filter(|e| !e.open()).count();
    let mut skip = done.saturating_sub(KEEP_DONE);
    let q: Vec<&Entry> = q
        .iter()
        .filter(|e| {
            if !e.open() && skip > 0 {
                skip -= 1;
                false
            } else {
                true
            }
        })
        .collect();
    let p = path(forge);
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&q)?)?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

/// Put branches in their repo's queue, in this order. One already queued keeps its place.
pub fn add(forge: &Forge, p: &Principal, repo: &str, refs: &[String]) -> Result<Vec<Entry>> {
    let _g = FILE.lock().unwrap();
    let r = forge.repo(repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let mut q = load(forge)?;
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
        let e = Entry {
            repo: repo.into(),
            git_ref: full,
            by: p.actor(),
            on_behalf_of: p.on_behalf_of(),
            added: crate::forge::now(),
            state: "queued".into(),
            why: "waiting its turn".into(),
            sha: Some(sha),
        };
        q.push(e.clone());
        added.push(e);
    }
    save(forge, &q)?;
    Ok(added)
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
    let mut changed = false;
    for name in repos {
        let Some(i) = q.iter().position(|e| e.open() && e.repo == name) else { continue };
        let before = q[i].clone();
        if let Err(e) = step_one(forge, &mut q[i]) {
            q[i].why = format!("{e:#}");
        }
        changed |= q[i] != before;
    }
    if changed {
        save(forge, &q)?;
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
                crate::hooks::spool_job(&forge.root.spool_dir(), &job)?;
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
            let p = Principal { user: e.on_behalf_of.clone().unwrap_or_else(|| e.by.clone()), role: Role::Agent, agent: e.on_behalf_of.as_ref().map(|_| e.by.clone()), repos: None, expires: None, read_only: false };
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
                crate::hooks::spool_job(&forge.root.spool_dir(), &job)?;
            }
            e.why = format!("waiting on CI for {}", &head[..12]);
        }
    }
    Ok(())
}

/// mf serve's queue worker: a step every few seconds.
pub fn spawn(forge: std::sync::Arc<Forge>) {
    std::thread::spawn(move || loop {
        if let Err(e) = step(&forge) {
            eprintln!("mf merge queue: {e:#}");
        }
        std::thread::sleep(Duration::from_secs(3));
    });
}
