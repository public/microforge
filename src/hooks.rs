//! Server-side git hooks. `pre-receive` checks the whole push (old history, big blobs:
//! `push_guard`), `update` is the per-ref push gate; `post-receive` queues CI.
//!
//! Both hooks are tiny shell stubs that exec back into `mf`. `mf serve`
//! passes MF_EXE, MF_ROOT, MF_USER and MF_ROLE to `git http-backend`, and git
//! hands that environment down to the hooks. A push that did not come
//! through `mf serve` has no MF_ROLE and is refused.

use crate::config::Role;
use crate::git::is_null;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::BufRead;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const UPDATE: &str = r#"#!/bin/sh
[ -n "$MF_EXE" ] || { echo "microforge: push through mf serve" >&2; exit 1; }
exec "$MF_EXE" hook update "$@"
"#;

// An mf from before pre-receive (a deploy rolled back with this stub in place) answers `hook
// pre-receive` with clap's usage error, exit 2: the push goes on to that mf's update hook, which
// checks each ref as it always did. `mf hook pre-receive` itself exits 0 or 1, never 2.
const PRE_RECEIVE: &str = r#"#!/bin/sh
[ -n "$MF_EXE" ] || { echo "microforge: push through mf serve" >&2; exit 1; }
"$MF_EXE" hook pre-receive
s=$?
if [ "$s" = 2 ]; then
  echo "microforge: this mf has no pre-receive check (an older build): the update hook checks each ref" >&2
  exit 0
fi
exit "$s"
"#;

const POST_RECEIVE: &str = r#"#!/bin/sh
[ -n "$MF_EXE" ] || exit 0
exec "$MF_EXE" hook post-receive
"#;

pub fn install(repo: &Path) -> Result<()> {
    let dir = repo.join("hooks");
    std::fs::create_dir_all(&dir)?;
    for (name, body) in [("pre-receive", PRE_RECEIVE), ("update", UPDATE), ("post-receive", POST_RECEIVE)] {
        let p = dir.join(name);
        if std::fs::read(&p).is_ok_and(|b| b == body.as_bytes()) && std::fs::metadata(&p).is_ok_and(|m| m.permissions().mode() & 0o777 == 0o755) {
            continue;
        }
        // Written aside and renamed over: a push running meanwhile sees the old stub or the new.
        let tmp = dir.join(format!(".{name}.{}", std::process::id()));
        std::fs::write(&tmp, body).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&tmp, &p).with_context(|| format!("installing {}", p.display()))?;
    }
    Ok(())
}

/// mf serve's start (mf-eh3u.2): every repo gets the hooks this build has, so one made before a
/// hook existed (pre-receive) checks pushes too. A repo whose hooks can't be written is said, by
/// name, and serving goes on: that repo keeps the hooks it has. Returns the repos that failed.
pub fn install_all(repos_dir: &Path) -> Vec<(String, String)> {
    let mut failed = vec![];
    let Ok(rd) = std::fs::read_dir(repos_dir) else { return failed };
    let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir() && p.extension().is_some_and(|x| x == "git") && !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'))).collect();
    dirs.sort();
    for d in dirs {
        if let Err(e) = install(&d) {
            let name = d.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            eprintln!("mf serve: WARNING: could not install the git hooks of repo {name} ({}): {e:#}. Its pushes are checked by the hooks it already has, without this build's pre-receive (history and blob size); fix the directory and restart.", d.display());
            failed.push((name, format!("{e:#}")));
        }
    }
    failed
}

/// The push rule. `Ok` lets the ref update through; `Err` says why not.
pub fn check_push(role: Option<Role>, refname: &str, push: Option<&[String]>) -> std::result::Result<(), String> {
    // Every token may push; the role is only a label (mf-8n4). None: the push
    // didn't come through mf serve.
    if role.is_none() {
        return Err("no role: pushes must come through mf serve".into());
    }
    if refname == crate::base::MAIN {
        return Err("main moves only through `mf merge`".into());
    }
    // A tag (mf-wgx.13): a token not scoped to some branches may push one, as git allows; the
    // update hook then applies main's protected tags (`check_tag`).
    if refname.starts_with("refs/tags/") {
        return match push {
            Some(pats) => Err(format!("this token pushes only {}, not tags", pats.join(", "))),
            None => Ok(()),
        };
    }
    for (prefix, what) in [
        ("refs/notes/", "notes (CI and review results are server-written)"),
        ("refs/mf/", "microforge's own refs"),
    ] {
        if refname.starts_with(prefix) {
            return Err(format!("no token may push {what}"));
        }
    }
    // A token scoped to some branches (mf-ufy.3) pushes those and nothing else.
    if let Some(pats) = push {
        let name = refname.strip_prefix("refs/heads/").unwrap_or(refname);
        if !refname.starts_with("refs/heads/") || !pats.iter().any(|p| crate::config::push_matches(p, name)) {
            return Err(format!("this token pushes only {}", pats.join(", ")));
        }
        return Ok(());
    }
    // Beads keeps its issue database in refs/dolt/* (bd dolt push).
    // Issues are not gate state, so any token may sync them.
    if refname.starts_with("refs/dolt/") {
        return Ok(());
    }
    if !refname.starts_with("refs/heads/") {
        return Err(format!("only branches may be pushed, not {refname}"));
    }
    Ok(())
}

/// The repo this hook runs in: hooks run inside the bare `<name>.git`.
pub(crate) fn repo_name() -> Result<String> {
    let cwd = std::env::current_dir()?.canonicalize()?;
    Ok(cwd.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".git")).context("hook not running inside <name>.git")?.to_string())
}

/// The objects a push adds: one rev-list, with the path git names each by where it has one. A new
/// ref adds what no existing ref reaches; an update adds what is not already in its old tip; a
/// deletion adds nothing.
fn added_objects(repo: &Path, old: &str, new: &str) -> std::result::Result<Vec<(String, Option<String>)>, String> {
    let mut c = std::process::Command::new("git");
    c.arg("--git-dir").arg(repo).args(["rev-list", "--objects"]);
    if is_null(old) {
        let exclude = format!("--exclude={}", crate::git::PRIVATE_NOTES_GLOB);
        c.arg(new).args(["--not", &exclude, "--all"]);
    } else {
        c.arg(format!("{old}..{new}"));
    }
    let out = c.output().map_err(|e| format!("git rev-list: {e}"))?;
    if !out.status.success() {
        return Err(format!("git rev-list: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| {
            let (oid, path) = l.split_once(' ').unwrap_or((l, ""));
            (oid.to_string(), (!path.is_empty()).then(|| path.to_string()))
        })
        .collect())
}

/// Run a git command whose input is its stdin (many object ids, not one per process), collecting
/// its output. The writer is a thread so a big input and a big output cannot deadlock each other.
pub(crate) fn git_with_input(repo: &Path, args: &[&str], input: &str) -> std::result::Result<std::process::Output, String> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    let mut stdin = child.stdin.take().context("git's stdin").map_err(|e| format!("{e:#}"))?;
    let bytes = input.as_bytes().to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&bytes));
    let out = child.wait_with_output().map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    let _ = writer.join();
    if !out.status.success() {
        return Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(out)
}

/// The push check for Git LFS (mf-1l2.2): a branch may not add a pointer whose object this repo
/// does not hold. Without [lfs] in mf.toml there is no LFS, so pushes are exactly as before.
///
/// The pointer is tiny, so the blobs are filtered by `cat-file --batch-check` before any is read:
/// a large push costs one rev-list and two batch processes, however many blobs it adds.
pub fn check_lfs(root: &crate::config::Root, repo: &Path, repo_name: &str, refname: &str, old: &str, new: &str) -> std::result::Result<(), String> {
    // LFS lives on branches; a tag only names a commit whose branch was checked when it arrived.
    if is_null(new) || !refname.starts_with("refs/heads/") {
        return Ok(());
    }
    let cfg = crate::lfs::LfsConfig::load(root).map_err(|e| format!("{e:#}"))?;
    if cfg.is_none() {
        return Ok(());
    }
    let objects = added_objects(repo, old, new)?;
    if objects.is_empty() {
        return Ok(());
    }
    let mut paths: std::collections::HashMap<&str, &str> = Default::default();
    let mut ids = String::new();
    for (oid, path) in &objects {
        if let Some(p) = path {
            paths.entry(oid).or_insert(p);
        }
        ids.push_str(oid);
        ids.push('\n');
    }
    let checked = git_with_input(repo, &["cat-file", "--batch-check"], &ids)?;
    let mut small = vec![];
    let mut read = String::new();
    for line in String::from_utf8_lossy(&checked.stdout).lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if let [oid, "blob", size] = f[..]
            && size.parse::<u64>().is_ok_and(|n| n < crate::lfs::POINTER_MAX) {
                small.push((oid.to_string(), paths.get(oid).copied().map(str::to_string)));
                read.push_str(oid);
                read.push('\n');
            }
    }
    if small.is_empty() {
        return Ok(());
    }
    let out = git_with_input(repo, &["cat-file", "--batch"], &read)?;
    let mut r = std::io::BufReader::new(&out.stdout[..]);
    let mut pointers = vec![];
    for (oid, path) in small {
        use std::io::Read;
        let mut head = String::new();
        r.read_line(&mut head).map_err(|e| format!("cat-file's answer for {oid}: {e}"))?;
        let f: Vec<&str> = head.split_whitespace().collect();
        let [got, "blob", size] = f[..] else { continue };
        if got != oid {
            return Err(format!("git cat-file answered for {got}, not {oid}"));
        }
        let n: usize = size.parse().map_err(|_| format!("cat-file's size for {oid}: {size}"))?;
        let mut body = vec![0u8; n + 1]; // and the newline after a batch object
        r.read_exact(&mut body).map_err(|e| format!("cat-file's bytes for {oid}: {e}"))?;
        body.truncate(n);
        if let Some(p) = crate::lfs::parse_pointer(&body) {
            pointers.push((path, p));
        }
    }
    if pointers.is_empty() {
        return Ok(());
    }
    let c = crate::store::open(&root.dir).map_err(|e| format!("{e:#}"))?;
    let branch = refname.strip_prefix("refs/heads/").unwrap_or(refname);
    for (path, p) in pointers {
        if crate::store::lfs_held(&c, repo_name, &p.oid).map_err(|e| format!("{e:#}"))?.is_none() {
            let named = path.map(|p| format!("{p}: ")).unwrap_or_default();
            return Err(format!("{named}is a Git LFS pointer to {}, which this repo does not hold: run `git lfs push --all origin {branch}` and push again", p.oid));
        }
    }
    Ok(())
}

/// The LFS check with the data root and repo from the hook's environment and working directory.
pub(crate) fn check_lfs_push(refname: &str, old: &str, new: &str) -> std::result::Result<(), String> {
    let root = std::env::var("MF_ROOT").map_err(|_| "MF_ROOT not set".to_string())?;
    let here = std::env::current_dir().map_err(|e| e.to_string())?.canonicalize().map_err(|e| e.to_string())?;
    let repo = repo_name().map_err(|e| format!("{e:#}"))?;
    check_lfs(&hook_root(&root, std::env::var_os("MF_CONFIG")), &here, &repo, refname, old, new)
}

/// The server's data root and config file as the hook is told them: mf serve may name its config
/// outside the data root (`--config`, as mf on wicket does: /workspace/mf.toml), and then
/// `<root>/mf.toml` isn't there. Without MF_CONFIG (an older server), the data root's own.
pub(crate) fn hook_root(root: &str, config: Option<std::ffi::OsString>) -> crate::config::Root {
    let mut r = crate::config::Root::new(PathBuf::from(root));
    if let Some(c) = config.filter(|c| !c.is_empty()) {
        r.config = PathBuf::from(c);
    }
    r
}

/// One queued CI job, as a file in the spool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub repo: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub sha: String,
    /// Who pushed (or asked for the run): the actor.
    pub pushed_by: String,
    /// The person an agent pushed for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<String>,
    /// A scheduled run's workflows (`on: schedule`): it runs only those, on main's head.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scheduled: Vec<String>,
    /// A merge queue candidate's run: its candidate ref (`refs/mf/queue/<id>`), set only by the
    /// queue's spool_candidate and kept in its spool row (mf-9yp), so its job boxes publish their
    /// warm directories. Nothing a push sets: a push's run has None, whoever pushed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<String>,
}

/// Queue a CI job: a row in the server's database (mf-chb.1), so every process on the host
/// (this hook, mf serve, the shell's mf) queues and claims through one transaction.
pub fn spool_job(root: &Path, job: &Job) -> Result<()> {
    crate::archived_repo::refuse_write(root, &job.repo).map_err(|e| anyhow::anyhow!("{e}"))?;
    let c = crate::store::open(root)?;
    crate::store::spool_add(&c, job)?;
    // A queue row's CI state is part of the page's copy (mf-g5o): rebuild it soon.
    crate::base::mark_queue_dirty(root, &job.repo);
    Ok(())
}

#[cfg(test)]
mod tests;
