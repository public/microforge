//! Thin wrappers over the `git` binary. All state lives in refs, so this is
//! the whole storage layer.

use anyhow::{Context, Result, bail};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

pub const ZERO: &str = "0000000000000000000000000000000000000000";

fn git(repo: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("--git-dir").arg(repo);
    // The server writes notes and refs as itself, not as any user.
    c.env("GIT_AUTHOR_NAME", "microforge")
        .env("GIT_AUTHOR_EMAIL", "mf@localhost")
        .env("GIT_COMMITTER_NAME", "microforge")
        .env("GIT_COMMITTER_EMAIL", "mf@localhost");
    c
}

fn run(mut c: Command) -> Result<String> {
    let out = c.stderr(Stdio::piped()).output().context("running git")?;
    if !out.status.success() {
        bail!("git failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn init_bare(repo: &Path) -> Result<()> {
    let out = Command::new("git")
        .args(["init", "--bare", "--quiet", "-b", "main"])
        .arg(repo)
        .output()?;
    if !out.status.success() {
        bail!("git init failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Turn a branch name (`agent/x` or `refs/heads/agent/x`) into a full ref,
/// refusing anything git would not accept as a branch.
pub fn branch_ref(name: &str) -> Result<String> {
    let short = name.strip_prefix("refs/heads/").unwrap_or(name);
    if short.is_empty() || short.starts_with('-') {
        bail!("invalid branch name {name:?}");
    }
    let full = format!("refs/heads/{short}");
    let ok = Command::new("git")
        .args(["check-ref-format", &full])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        bail!("invalid branch name {name:?}");
    }
    Ok(full)
}

/// Turn a tag name into `refs/tags/<name>`, refusing anything git would not
/// accept as a tag, or that could read as an option.
pub fn tag_ref(name: &str) -> Result<String> {
    if name.is_empty() || name.starts_with('-') || name.starts_with("refs/") {
        bail!("invalid tag name {name:?}");
    }
    let full = format!("refs/tags/{name}");
    let ok = Command::new("git").args(["check-ref-format", &full]).status().map(|s| s.success()).unwrap_or(false);
    if !ok {
        bail!("invalid tag name {name:?}");
    }
    Ok(full)
}

/// Make an annotated tag `name` on `sha`, its tagger microforge. Fails if
/// the tag exists: tags never move.
pub fn tag_create(repo: &Path, name: &str, sha: &str, message: &str) -> Result<()> {
    let mut child = git(repo)
        .args(["tag", "-a", "-F", "-", "--", name, sha])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(message.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("git tag failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Every tag: (name, the commit it names, its message's first line; empty
/// for a lightweight tag), in version order.
pub fn tags(repo: &Path) -> Result<Vec<(String, String, String)>> {
    let mut c = git(repo);
    c.args(["for-each-ref", "--sort=version:refname", "--format=%(refname:strip=2)%09%(objectname)%09%(*objectname)%09%(contents:subject)", "refs/tags/"]);
    Ok(run(c)?
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.splitn(4, '\t').collect();
            let commit = if f.get(2).is_some_and(|s| !s.is_empty()) { f[2] } else { f.get(1)? };
            Some((f[0].to_string(), commit.to_string(), f.get(3).unwrap_or(&"").to_string()))
        })
        .collect())
}

/// The commit a full ref points at, or None if the ref does not exist.
pub fn resolve(repo: &Path, full_ref: &str) -> Result<Option<String>> {
    let out = git(repo)
        .args(["rev-parse", "--verify", "--quiet", &format!("{full_ref}^{{commit}}")])
        .output()?;
    if out.status.success() {
        Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_string()))
    } else {
        Ok(None)
    }
}

pub fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let st = git(repo)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .status()?;
    match st.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!("git merge-base failed"),
    }
}

/// Move a ref, but only if it still has the value we checked (`ZERO` = must not exist).
pub fn update_ref(repo: &Path, full_ref: &str, new: &str, old: &str, msg: &str) -> Result<()> {
    let mut c = git(repo);
    c.args(["update-ref", "-m", msg, full_ref, new, old]);
    run(c).map(|_| ())
}

pub fn note_show(repo: &Path, notes_ref: &str, sha: &str) -> Result<Option<String>> {
    let out = git(repo)
        .args(["notes", "--ref", notes_ref, "show", sha])
        .stderr(Stdio::null())
        .output()?;
    if out.status.success() {
        Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_string()))
    } else {
        Ok(None)
    }
}

/// Every commit with a note under `notes_ref`.
pub fn note_list(repo: &Path, notes_ref: &str) -> Result<Vec<String>> {
    let out = git(repo).args(["notes", "--ref", notes_ref, "list"]).stderr(Stdio::null()).output()?;
    if !out.status.success() {
        return Ok(vec![]); // no notes yet
    }
    Ok(String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.split_whitespace().nth(1)).map(str::to_string).collect())
}

pub fn note_write(repo: &Path, notes_ref: &str, sha: &str, body: &str) -> Result<()> {
    let mut child = git(repo)
        .args(["notes", "--ref", notes_ref, "add", "-f", "-F", "-", sha])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(body.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("git notes failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Commits reachable from `head` but not from `exclude`, newest first.
pub fn rev_list(repo: &Path, head: &str, exclude: Option<&str>, max: usize) -> Result<Vec<String>> {
    let mut c = git(repo);
    c.args(["rev-list", &format!("--max-count={max}"), head]);
    if let Some(x) = exclude {
        c.arg(format!("^{x}"));
    }
    c.arg("--");
    Ok(run(c)?.lines().map(str::to_string).collect())
}

/// Every branch with the commit it points at.
pub fn branches(repo: &Path) -> Result<Vec<(String, String)>> {
    let mut c = git(repo);
    c.args(["for-each-ref", "--format=%(refname) %(objectname)", "refs/heads/"]);
    Ok(run(c)?
        .lines()
        .filter_map(|l| l.split_once(' ').map(|(r, s)| (r.to_string(), s.to_string())))
        .collect())
}

/// Fetch refspecs from `from` into `repo`, with only ordinary transports
/// allowed (never ext::, which runs commands). Runs no hooks.
pub fn fetch_refs(repo: &Path, from: &str, refspecs: &[String]) -> Result<()> {
    if from.starts_with('-') {
        bail!("invalid source {from:?}");
    }
    let mut c = git(repo);
    c.args(["-c", "protocol.allow=never"]);
    for p in ["file", "http", "https", "git", "ssh"] {
        c.args(["-c", &format!("protocol.{p}.allow=always")]);
    }
    c.args(["fetch", "--quiet", "--no-write-fetch-head", from]).args(refspecs);
    run(c).map(|_| ())
}

/// Whether every commit on `branch` not on `upstream` has an equivalent change
/// there already (`git cherry`): its work landed, as a rebased copy perhaps.
pub fn patches_all_in(repo: &Path, upstream: &str, branch: &str) -> Result<bool> {
    let mut c = git(repo);
    c.args(["cherry", upstream, branch]);
    Ok(run(c)?.lines().all(|l| !l.starts_with('+')))
}

/// A blob's text by `<rev>:<path>`, or None if it isn't there.
pub fn read_blob(repo: &Path, spec: &str) -> Result<Option<String>> {
    let out = git(repo).args(["cat-file", "blob", spec]).stderr(Stdio::null()).output()?;
    Ok(out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned()))
}

pub fn write_blob(repo: &Path, data: &[u8]) -> Result<String> {
    let mut child = git(repo)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(data)?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("git hash-object failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A tree holding one file.
pub fn mktree_one(repo: &Path, name: &str, blob: &str) -> Result<String> {
    let mut child = git(repo).arg("mktree").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    child.stdin.take().unwrap().write_all(format!("100644 blob {blob}\t{name}\n").as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("git mktree failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A commit of `tree` on `parent` (none: a root commit), by microforge.
pub fn commit_tree(repo: &Path, tree: &str, parent: Option<&str>, msg: &str) -> Result<String> {
    let mut c = git(repo);
    c.args(["commit-tree", tree, "-m", msg]);
    if let Some(p) = parent {
        c.args(["-p", p]);
    }
    run(c)
}

/// `head` and its first-parent ancestors, oldest first.
pub fn first_parent_chain(repo: &Path, head: &str) -> Result<Vec<String>> {
    let mut c = git(repo);
    c.args(["rev-list", "--first-parent", "--reverse", head, "--"]);
    Ok(run(c)?.lines().map(str::to_string).collect())
}

/// The names in a commit's top tree.
pub fn tree_entries(repo: &Path, commit: &str) -> Result<Vec<String>> {
    let mut c = git(repo);
    c.args(["ls-tree", "--name-only", commit]);
    Ok(run(c)?.lines().map(str::to_string).collect())
}

pub fn tag_count(repo: &Path) -> Result<usize> {
    let mut c = git(repo);
    c.args(["for-each-ref", "--format=x", "refs/tags/"]);
    Ok(run(c)?.lines().count())
}

/// How `branch` stands against `main`, writing nothing a ref names (mf-grr.2): how many of
/// main's commits it lacks, and the files that conflict were it merged now (`git merge-tree
/// --write-tree`, which leaves only unreferenced objects behind).
#[derive(Debug, Clone, PartialEq)]
pub struct MergeState {
    pub behind: u64,
    pub conflicts: Vec<String>,
}

pub fn merge_state(repo: &Path, main: &str, branch: &str) -> Result<MergeState> {
    let behind = count_between(repo, branch, main)?;
    if behind == 0 {
        return Ok(MergeState { behind, conflicts: vec![] });
    }
    let mut c = git(repo);
    c.args(["merge-tree", "--write-tree", "--name-only", "--no-messages", main, branch]);
    let out = c.stderr(Stdio::piped()).output().context("running git merge-tree")?;
    // 0: merges cleanly; 1: conflicts, listed after the tree id; anything else: an error.
    match out.status.code() {
        Some(0) => Ok(MergeState { behind, conflicts: vec![] }),
        Some(1) => {
            let s = String::from_utf8_lossy(&out.stdout);
            let mut files: Vec<String> = s.lines().skip(1).filter(|l| !l.is_empty()).map(str::to_string).collect();
            files.dedup();
            Ok(MergeState { behind, conflicts: files })
        }
        _ => bail!("git merge-tree failed: {}", String::from_utf8_lossy(&out.stderr).trim()),
    }
}

/// How many commits are reachable from `head` but not from `base`.
pub fn count_between(repo: &Path, base: &str, head: &str) -> Result<u64> {
    let mut c = git(repo);
    c.args(["rev-list", "--count", head, &format!("^{base}"), "--"]);
    run(c)?.parse().context("git rev-list --count")
}

#[cfg(test)]
mod merge_state_tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) -> String {
        let o = Command::new("git").current_dir(dir).args(args)
            .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t")
            .output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    #[test]
    fn ready_behind_and_conflicts() {
        let d = tempfile::tempdir().unwrap();
        let w = d.path();
        sh(w, &["init", "-q", "-b", "main"]);
        let commit = |f: &str, body: &str, msg: &str| {
            std::fs::write(w.join(f), body).unwrap();
            sh(w, &["add", f]);
            sh(w, &["commit", "-q", "-m", msg]);
            sh(w, &["rev-parse", "HEAD"])
        };
        commit("a", "1\n", "base");
        sh(w, &["switch", "-q", "-c", "clean"]);
        let clean = commit("b", "x\n", "clean");
        sh(w, &["switch", "-q", "main"]);
        sh(w, &["switch", "-q", "-c", "clash"]);
        let clash = commit("a", "branch\n", "clash");
        sh(w, &["switch", "-q", "main"]);
        let git_dir = w.join(".git");
        assert_eq!(merge_state(&git_dir, "main", &clean).unwrap(), MergeState { behind: 0, conflicts: vec![] });
        commit("a", "main\n", "main moves");
        assert_eq!(merge_state(&git_dir, "main", &clean).unwrap(), MergeState { behind: 1, conflicts: vec![] });
        assert_eq!(merge_state(&git_dir, "main", &clash).unwrap(), MergeState { behind: 1, conflicts: vec!["a".into()] });
    }
}
