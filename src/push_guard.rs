//! The whole-push checks of the `pre-receive` hook (mf-eh3u.2): history from before a rewrite,
//! and blobs too big for git.
//!
//! **History.** When a repo's history is rewritten (mf-eh3u: microforge's code commits lose
//! `target-b5a/` and dolt), an old clone still holds the old commits, and one push of them, to any
//! ref, brings the old history back. The rewrite script writes the repo's *frontier*: the old
//! commits whose id changed while all their parents kept theirs. A commit descends from old
//! history exactly when it descends from one of them (an unchanged commit's ancestors are all
//! unchanged, so no frontier commit is ever an ancestor of one). The list sits in the server's
//! config, never in a branch's `.mf/`:
//!
//! ```toml
//! [history.microforge]
//! frontier_file = "/home/mf/history/microforge.frontier"   # relative: to mf.toml's directory
//! map = "deploy/history/commit-map.txt on main"             # optional: where the old -> new list is, named in the refusal
//! ```
//!
//! No `[history.<repo>]`, or an empty file, is no history check. A table or file that doesn't
//! read refuses every push to that repo, and only that one. We never test for the old root: the
//! first 106 commits of main keep their ids, so the old root is an ancestor of the new main too.
//!
//! **Blobs.** A push may not add a blob over `[push] max_blob_mb` (default 50, in MB; 0 turns the
//! check off): GitHub refuses files over 100 MB and warns from 50, and one such file in history
//! is a history rewrite to get rid of. Only blobs the push adds count: what any ref here already
//! reaches is never checked again, so a branch that still carries a big file main has passes. A
//! repo that needs a bigger file keeps it in Git LFS (the pointer is small), or outside git as an
//! mf package. Beads' `refs/dolt/*` are exempt: dolt's table files are its database, not source.
//!
//! pre-receive runs once for the whole push, with its objects in quarantine: a refusal refuses
//! every ref of it, and the objects never land. Any git error refuses too.
//!
//! An mf from before this hook (a deploy rolled back) has no `mf hook pre-receive`: the stub then
//! lets the push on, to the update hook, which checks each ref as it did before. That is clap's
//! usage error, exit 2, which `mf hook pre-receive` itself never exits with.

use crate::config::Root;
use crate::git::is_null;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The default limit on one blob a push adds, in MB (10^6 bytes, as `ls -l` and GitHub count).
pub const DEFAULT_MAX_BLOB_MB: f64 = 50.0;

/// A repo's history guard: its frontier commits, and the map package its refusal names.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Frontier {
    pub commits: Vec<String>,
    pub map: Option<String>,
    pub file: Option<PathBuf>,
}

/// The repo's frontier from the server config. `Ok` with no commits is no history check; `Err`
/// (an unreadable table or file) refuses this repo's pushes, and no other repo's.
pub fn frontier(root: &Root, repo: &str) -> Result<Frontier, String> {
    if !root.config.exists() {
        return Ok(Frontier::default());
    }
    let section = crate::config::serve::optional_section(&root.config, "history").map_err(|e| format!("{e:#}"))?;
    let Some(section) = section else { return Ok(Frontier::default()) };
    let cfg = root.config.display();
    let table = section.as_table().ok_or_else(|| format!("{cfg}: [history] must be a table of [history.<repo>]"))?;
    let Some(t) = table.get(repo) else { return Ok(Frontier::default()) };
    let t = t.as_table().ok_or_else(|| format!("{cfg}: [history.{repo}] must be a table"))?;
    for k in t.keys() {
        if !["frontier_file", "map"].contains(&k.as_str()) {
            return Err(format!("{cfg}: [history.{repo}]: unknown key {k:?} (only frontier_file and map)"));
        }
    }
    let file = t.get("frontier_file").and_then(|v| v.as_str()).ok_or_else(|| format!("{cfg}: [history.{repo}] needs frontier_file = \"<path>\""))?;
    let map = match t.get("map") {
        None => None,
        Some(v) => Some(v.as_str().ok_or_else(|| format!("{cfg}: [history.{repo}] map is a string"))?.to_string()),
    };
    let mut path = PathBuf::from(file);
    if path.is_relative() {
        path = root.config.parent().unwrap_or(Path::new(".")).join(path);
    }
    let text = std::fs::read_to_string(&path).map_err(|e| format!("[history.{repo}] frontier_file {}: {e}", path.display()))?;
    Ok(Frontier { commits: parse_frontier(&text).map_err(|e| format!("[history.{repo}] frontier_file {}: {e}", path.display()))?, map, file: Some(path) })
}

/// One commit id per line (40 or 64 hex digits); blank lines and `#` comments are skipped.
pub fn parse_frontier(text: &str) -> Result<Vec<String>, String> {
    let mut out = vec![];
    for (i, l) in text.lines().enumerate() {
        let l = l.split('#').next().unwrap_or("").trim();
        if l.is_empty() {
            continue;
        }
        if !(l.len() == 40 || l.len() == 64) || !l.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("line {}: {l:?} is not a full commit id", i + 1));
        }
        out.push(l.to_ascii_lowercase());
    }
    Ok(out)
}

/// The most one added blob may be, in bytes; None is no limit (`max_blob_mb = 0`).
pub fn max_blob_bytes(root: &Root) -> Result<Option<u64>, String> {
    let mb = if !root.config.exists() {
        DEFAULT_MAX_BLOB_MB
    } else {
        match crate::config::serve::optional_section(&root.config, "push").map_err(|e| format!("{e:#}"))? {
            None => DEFAULT_MAX_BLOB_MB,
            Some(v) => {
                let cfg = root.config.display();
                let t = v.as_table().ok_or_else(|| format!("{cfg}: [push] must be a table"))?;
                for k in t.keys() {
                    if k != "max_blob_mb" {
                        return Err(format!("{cfg}: [push]: unknown key {k:?} (only max_blob_mb)"));
                    }
                }
                match t.get("max_blob_mb") {
                    None => DEFAULT_MAX_BLOB_MB,
                    Some(toml::Value::Integer(n)) if *n >= 0 => *n as f64,
                    Some(toml::Value::Float(f)) if *f >= 0.0 && f.is_finite() => *f,
                    Some(v) => return Err(format!("{cfg}: [push] max_blob_mb must be a number of MB, 0 or more, not {v}")),
                }
            }
        }
    };
    Ok((mb > 0.0).then_some((mb * 1_000_000.0) as u64))
}

fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new("git").arg("--git-dir").arg(repo).args(args).output().map_err(|e| format!("git {}: {e}", args.first().unwrap_or(&"")))?;
    if !out.status.success() {
        return Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `cat-file --batch-check` of `names`: each answer line, in order.
fn batch_check(repo: &Path, names: &[String]) -> Result<Vec<String>, String> {
    let input: String = names.iter().map(|n| format!("{n}\n")).collect();
    let out = crate::hooks::git_with_input(repo, &["cat-file", "--batch-check"], &input)?;
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect();
    if lines.len() != names.len() {
        return Err(format!("git cat-file answered {} lines for {} names", lines.len(), names.len()));
    }
    Ok(lines)
}

/// The first of `tips` (any object ids) that descends from a frontier commit, with that commit.
/// Tips that aren't commits or tags of commits carry no history. One rev-list for all tips: from
/// the tips, down to the frontier's parents (which kept their ids), so on an ordinary push it walks
/// the history since the rewrite point, and from an old clone stops at the frontier.
pub fn old_history(repo: &Path, frontier: &[String], tips: &[String]) -> Result<Option<(String, String)>, String> {
    if frontier.is_empty() || tips.is_empty() {
        return Ok(None);
    }
    // The frontier commits this repo holds, pushed objects included: one it doesn't hold, no push
    // can descend from.
    let held: Vec<String> = batch_check(repo, frontier)?
        .into_iter()
        .zip(frontier)
        .filter(|(l, _)| l.split_whitespace().nth(1) == Some("commit"))
        .map(|(_, f)| f.clone())
        .collect();
    if held.is_empty() {
        return Ok(None);
    }
    let peeled: Vec<String> = batch_check(repo, &tips.iter().map(|t| format!("{t}^{{commit}}")).collect::<Vec<_>>())?
        .into_iter()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.get(1) == Some(&"commit")).then(|| f[0].to_string())
        })
        .collect();
    if peeled.is_empty() {
        return Ok(None);
    }
    let mut args = vec!["rev-list".to_string(), "--no-walk".into(), "--parents".into()];
    args.extend(held.iter().cloned());
    let parents: BTreeSet<String> = git(repo, &args.iter().map(String::as_str).collect::<Vec<_>>())?.lines().flat_map(|l| l.split_whitespace().skip(1).map(str::to_string).collect::<Vec<_>>()).collect();
    let mut walk = vec!["rev-list".to_string()];
    walk.extend(peeled.iter().cloned());
    if !parents.is_empty() {
        walk.push("--not".into());
        walk.extend(parents);
    }
    let reached: BTreeSet<String> = git(repo, &walk.iter().map(String::as_str).collect::<Vec<_>>())?.lines().map(str::to_string).collect();
    let Some(f) = held.iter().find(|f| reached.contains(*f)) else { return Ok(None) };
    // Which tip: only now, on a refusal, one is-ancestor per tip.
    for (tip, c) in tips.iter().zip(&peeled) {
        let st = std::process::Command::new("git").arg("--git-dir").arg(repo).args(["merge-base", "--is-ancestor", f, c]).status().map_err(|e| format!("git merge-base: {e}"))?;
        if st.success() {
            return Ok(Some((tip.clone(), f.clone())));
        }
    }
    Ok(Some((tips[0].clone(), f.clone())))
}

/// What a refusal for old history says: what happened, and what to do.
pub fn old_history_refusal(what: &str, tip: &str, f: &str, fr: &Frontier) -> String {
    let carry = match fr.map.as_deref() {
        Some(m) => format!(
            "to carry a branch over, `git rebase --onto <new> <old> <branch>` with <old> the old commit your branch starts from and <new> its new id from the commit map ({m}: old id -> new id, one per line), then push that."
        ),
        // No map: the history was replaced rather than rewritten commit by commit.
        None => "to carry a change over, save it from your old clone as patches (`git format-patch`), apply them in the fresh one (`git am --3way`), then push that.".into(),
    };
    format!(
        "{what} at {} carries this repo's history from before its rewrite: it descends from old commit {}, which the rewrite replaced. \
         Nothing of this push was taken. Make a fresh clone; {carry}",
        &tip[..12.min(tip.len())],
        &f[..12.min(f.len())],
    )
}

/// The first blob over `limit` bytes that pushing `tips` adds (what no ref here reaches yet), with
/// its size and the path git names it by.
pub fn big_blob(repo: &Path, tips: &[String], limit: u64) -> Result<Option<(String, u64, Option<String>)>, String> {
    if tips.is_empty() {
        return Ok(None);
    }
    let mut args = vec!["rev-list", "--objects"];
    args.extend(tips.iter().map(String::as_str));
    let exclude = format!("--exclude={}", crate::git::PRIVATE_NOTES_GLOB);
    args.extend(["--not", &exclude, "--all"]);
    let listed = git(repo, &args)?;
    let mut ids = vec![];
    let mut paths = std::collections::HashMap::new();
    for l in listed.lines() {
        let (oid, path) = l.split_once(' ').unwrap_or((l, ""));
        if !path.is_empty() {
            paths.entry(oid.to_string()).or_insert_with(|| path.to_string());
        }
        ids.push(oid.to_string());
    }
    if ids.is_empty() {
        return Ok(None);
    }
    for l in batch_check(repo, &ids)? {
        let f: Vec<&str> = l.split_whitespace().collect();
        if let [oid, "blob", size] = f[..] {
            let n: u64 = size.parse().map_err(|_| format!("git cat-file's size for {oid}: {size}"))?;
            if n > limit {
                return Ok(Some((oid.to_string(), n, paths.get(oid).cloned())));
            }
        }
    }
    Ok(None)
}

pub fn big_blob_refusal(oid: &str, size: u64, path: Option<&str>, limit: u64) -> String {
    let what = path.map(|p| format!("{p} ({})", &oid[..12.min(oid.len())])).unwrap_or_else(|| format!("blob {}", &oid[..12.min(oid.len())]));
    format!(
        "{what} is {} MB, over this forge's {} MB limit for one file in git (GitHub refuses files over 100 MB, and one in history takes a rewrite to remove). \
         Nothing of this push was taken. Take it out of the commits that add it (`git rm --cached`, then amend or rebase), and keep it in Git LFS \
         (`git lfs track <path>`, then commit the pointer) or publish it as an mf package; an operator may change [push] max_blob_mb in mf.toml.",
        mb(size),
        mb(limit),
    )
}

fn mb(n: u64) -> String {
    let m = n as f64 / 1_000_000.0;
    if m >= 10.0 { format!("{m:.0}") } else { format!("{m:.3}").trim_end_matches('0').trim_end_matches('.').to_string() }
}

/// One line of pre-receive's input.
#[derive(Debug, Clone)]
pub struct Update {
    pub new: String,
    pub refname: String,
}

pub fn parse_updates(input: &str) -> Vec<Update> {
    input
        .lines()
        .filter_map(|l| {
            let p: Vec<&str> = l.split_whitespace().collect();
            match p[..] {
                [_old, new, r] => Some(Update { new: new.into(), refname: r.into() }),
                _ => None,
            }
        })
        .collect()
}

/// The whole push's checks: `Err` refuses all of it. Deletions carry nothing and pass.
pub fn check(root: &Root, repo: &Path, repo_name: &str, updates: &[Update]) -> Result<(), String> {
    let landing: Vec<&Update> = updates.iter().filter(|u| !is_null(&u.new)).collect();
    if landing.is_empty() {
        return Ok(());
    }
    let fr = frontier(root, repo_name).map_err(|e| format!("this repo's history guard doesn't read, so every push to it is refused until an operator fixes it: {e}"))?;
    if !fr.commits.is_empty() {
        for u in &landing {
            if let Some((tip, f)) = old_history(repo, &fr.commits, std::slice::from_ref(&u.new))? {
                return Err(old_history_refusal(&u.refname, &tip, &f, &fr));
            }
        }
    }
    if let Some(limit) = max_blob_bytes(root)? {
        // Branches and tags: what checkouts and mirrors carry. Beads' refs/dolt hold dolt's table
        // files, its database rather than source.
        let tips: Vec<String> = landing.iter().filter(|u| u.refname.starts_with("refs/heads/") || u.refname.starts_with("refs/tags/")).map(|u| u.new.clone()).collect();
        if let Some((oid, size, path)) = big_blob(repo, &tips, limit)? {
            return Err(big_blob_refusal(&oid, size, path.as_deref(), limit));
        }
    }
    Ok(())
}

/// The merge's own check (mf-eh3u.2): main never moves onto old history, whatever a branch on mf
/// from before the guard holds. `Err` is the refusal, said; a guard that doesn't read refuses too.
pub fn check_merge(root: &Root, repo: &Path, repo_name: &str, refname: &str, sha: &str) -> Result<(), String> {
    let fr = frontier(root, repo_name).map_err(|e| format!("this repo's history guard doesn't read, so nothing merges until an operator fixes it: {e}"))?;
    if let Some((tip, f)) = old_history(repo, &fr.commits, &[sha.to_string()])? {
        return Err(old_history_refusal(refname, &tip, &f, &fr));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
