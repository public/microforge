//! Server-side git hooks. `update` is the push gate; `post-receive` queues CI.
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

const POST_RECEIVE: &str = r#"#!/bin/sh
[ -n "$MF_EXE" ] || exit 0
exec "$MF_EXE" hook post-receive
"#;

pub fn install(repo: &Path) -> Result<()> {
    let dir = repo.join("hooks");
    std::fs::create_dir_all(&dir)?;
    for (name, body) in [("update", UPDATE), ("post-receive", POST_RECEIVE)] {
        let p = dir.join(name);
        std::fs::write(&p, body)?;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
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

/// A pushed tag (mf-wgx.13, Alex 2026-12-03: as GitHub's tag rulesets). A plain tag is plain git:
/// made, moved or deleted. A protected one (main's policy, `v*` by default) is made only by an
/// owner's token, checked as `mf tag create` checks one (on main, a signed build of its version,
/// no release yet), and never moved or deleted. A tag a release holds is locked either way.
fn check_tag(role: Option<Role>, refname: &str, old: &str, new: &str) -> std::result::Result<(), String> {
    let name = refname.trim_start_matches("refs/tags/");
    let root = std::env::var("MF_ROOT").map_err(|_| "MF_ROOT not set".to_string())?;
    let repo = repo_name().map_err(|e| format!("{e:#}"))?;
    let here = std::env::current_dir().map_err(|e| e.to_string())?;
    let forge = crate::forge::Forge::new(crate::config::Root::new(PathBuf::from(&root)));
    let protected = crate::policy::tag_protected(&here, name);
    if forge.tag_locked(&repo, name) {
        return Err(format!("{name} is a release's tag: never moved, deleted or reused"));
    }
    if !is_null(old) {
        if protected {
            return Err(format!("{name} is a protected tag ({}): never {}", crate::policy::PATH, if is_null(new) { "deleted" } else { "moved" }));
        }
        return Ok(());
    }
    if !protected {
        return Ok(());
    }
    if role != Some(Role::Owner) {
        return Err(format!("{name} is a protected tag ({}): only an owner's token makes one", crate::policy::PATH));
    }
    if std::env::var("MF_NO_MERGE").is_ok_and(|v| v == "1") {
        return Err("this token never merges, so it tags nothing".into());
    }
    let out = std::process::Command::new("git").args(["rev-parse", "--verify", "--quiet", &format!("{new}^{{commit}}")]).output().map_err(|e| e.to_string())?;
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || sha.is_empty() {
        return Err("a tag names a commit".into());
    }
    forge.tag_plan(&repo, name, &sha).map(|_| ()).map_err(|e| match e {
        crate::base::Error::Refused(v) => v["error"].as_str().unwrap_or("refused").to_string(),
        e => format!("{e:?}"),
    })
}

/// The repo this hook runs in: hooks run inside the bare `<name>.git`.
fn repo_name() -> Result<String> {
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
        c.arg(new).args(["--not", "--all"]);
    } else {
        c.arg(format!("{old}..{new}"));
    }
    let out = c.output().map_err(|e| format!("git rev-list: {e}"))?;
    if !out.status.success() {
        return Err(format!("git rev-list: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let (oid, path) = l.split_once(' ').unwrap_or((l, ""));
            Some((oid.to_string(), (!path.is_empty()).then(|| path.to_string())))
        })
        .collect())
}

/// Run a git command whose input is its stdin (many object ids, not one per process), collecting
/// its output. The writer is a thread so a big input and a big output cannot deadlock each other.
fn git_with_input(repo: &Path, args: &[&str], input: &str) -> std::result::Result<std::process::Output, String> {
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
        if let [oid, "blob", size] = f[..] {
            if size.parse::<u64>().is_ok_and(|n| n < crate::lfs::POINTER_MAX) {
                small.push((oid.to_string(), paths.get(oid).copied().map(str::to_string)));
                read.push_str(oid);
                read.push('\n');
            }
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
fn check_lfs_push(refname: &str, old: &str, new: &str) -> std::result::Result<(), String> {
    let root = std::env::var("MF_ROOT").map_err(|_| "MF_ROOT not set".to_string())?;
    let here = std::env::current_dir().map_err(|e| e.to_string())?.canonicalize().map_err(|e| e.to_string())?;
    let repo = repo_name().map_err(|e| format!("{e:#}"))?;
    check_lfs(&hook_root(&root, std::env::var_os("MF_CONFIG")), &here, &repo, refname, old, new)
}

/// The server's data root and config file as the hook is told them: mf serve may name its config
/// outside the data root (`--config`, as mf on wicket does: /workspace/mf.toml), and then
/// `<root>/mf.toml` isn't there. Without MF_CONFIG (an older server), the data root's own.
fn hook_root(root: &str, config: Option<std::ffi::OsString>) -> crate::config::Root {
    let mut r = crate::config::Root::new(PathBuf::from(root));
    if let Some(c) = config.filter(|c| !c.is_empty()) {
        r.config = PathBuf::from(c);
    }
    r
}

/// `mf hook update <ref> <old> <new>`: exit status decides the push.
pub fn run_update(refname: &str, old: &str, new: &str) -> i32 {
    let role = std::env::var("MF_ROLE").ok().and_then(|r| Role::parse(&r));
    // Scoped (mf-ufy.3); a scope that doesn't parse refuses everything.
    let push: Option<Vec<String>> = match std::env::var("MF_PUSH").ok().filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => Some(serde_json::from_str(&s).unwrap_or_else(|_| vec![String::new()])),
    };
    let checked = check_push(role, refname, push.as_deref()).and_then(|()| {
        if refname.starts_with("refs/tags/") {
            check_tag(role, refname, old, new)
        } else if refname.starts_with("refs/heads/") {
            check_lfs_push(refname, old, new)
        } else {
            Ok(())
        }
    });
    match checked {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("microforge: refusing {refname}: {why}");
            1
        }
    }
}

/// One queued CI job, as a file in the spool.
#[derive(Debug, Serialize, Deserialize)]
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
}

/// Queue a CI job: a row in the server's database (mf-chb.1), so every process on the host
/// (this hook, mf serve, the shell's mf) queues and claims through one transaction.
pub fn spool_job(root: &Path, job: &Job) -> Result<()> {
    let c = crate::store::open(root)?;
    crate::store::spool_add(&c, job)?;
    // A queue row's CI state is part of the page's copy (mf-g5o): rebuild it soon.
    crate::forge::mark_queue_dirty(root, &job.repo);
    Ok(())
}

/// `mf hook post-receive`: one spool file per updated branch head.
pub fn run_post_receive() -> Result<()> {
    let root = PathBuf::from(std::env::var("MF_ROOT").context("MF_ROOT not set")?);

    // Hooks run inside the bare repo.
    let cwd = std::env::current_dir()?.canonicalize()?;
    let repo = cwd
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".git"))
        .context("hook not running inside <name>.git")?
        .to_string();
    let user = std::env::var("MF_ACTOR").or_else(|_| std::env::var("MF_USER")).unwrap_or_default();
    let on_behalf_of = std::env::var("MF_ON_BEHALF_OF").ok().filter(|s| !s.is_empty());
    // main's .mf/config.toml: branches it ignores get no CI. A broken file
    // ignores nothing, and says so.
    let conf = crate::repoconf::RepoConfig::load(&cwd).unwrap_or_else(|e| {
        println!("microforge: {e:#}: ignoring no branches");
        crate::repoconf::RepoConfig::default()
    });
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let parts: Vec<&str> = line.split_whitespace().collect();
        let [old, new, refname] = parts[..] else { continue };
        // A protected tag, made by push and checked by the update hook (mf-wgx.13): its builds
        // released now. Any other tag is plain git.
        if let Some(name) = refname.strip_prefix("refs/tags/") {
            if is_null(old) && !is_null(new) && crate::policy::tag_protected(&cwd, name) {
                release_pushed_tag(&root, &repo, name, new, &user, on_behalf_of.as_deref());
            }
            continue;
        }
        if !refname.starts_with("refs/heads/") {
            continue;
        }
        // Any branch move or deletion changes the queue, whether or not it queues CI: the page's
        // copy is rebuilt next pass (mf-g5o).
        crate::forge::mark_queue_dirty(&root, &repo);
        if is_null(new) {
            continue;
        }
        if conf.ignores(refname.trim_start_matches("refs/heads/")) {
            println!("microforge: {refname} is ignored ({}): no CI", crate::repoconf::PATH);
            continue;
        }
        // Who owns the branch now (mf-7b2.4): its last pusher, whom mf tells of its CI and review.
        if !user.is_empty() {
            crate::store::set_branch_owner(&crate::store::open(&root)?, &repo, refname, &user)?;
        }
        let job = Job { repo: repo.clone(), git_ref: refname.into(), sha: new.into(), pushed_by: user.clone(), on_behalf_of: on_behalf_of.clone(), scheduled: vec![] };
        spool_job(&root, &job)?;
        println!("microforge: CI queued for {refname} at {}", &new[..12]);
    }
    Ok(())
}

/// Releases a pushed tag's builds (mf-wgx.13) and says so; a failure is said, for a retry, since
/// a push can't be refused once it is in.
fn release_pushed_tag(root: &Path, repo: &str, name: &str, new: &str, user: &str, on_behalf_of: Option<&str>) {
    let sha = std::process::Command::new("git").args(["rev-parse", &format!("{new}^{{commit}}")]).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let forge = crate::forge::Forge::new(crate::config::Root::new(root.to_path_buf()));
    let (who, agent) = match on_behalf_of {
        Some(person) => (person.to_string(), Some(user.to_string())),
        None => (user.to_string(), None),
    };
    let p = crate::config::Principal { user: who, role: Role::Agent, agent, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
    match forge.tag_pushed(&p, repo, name, &sha) {
        Ok(v) => {
            println!("microforge: tagged {name} at {}", &sha[..12.min(sha.len())]);
            for r in v["released"].as_array().into_iter().flatten() {
                println!("microforge: released {} {}", r["package"].as_str().unwrap_or("?"), r["version"].as_str().unwrap_or("?"));
            }
        }
        Err(e) => println!("microforge: tag {name} is in, but releasing its build failed: {e:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::ZERO;
    use sha2::Digest;

    /// A SHA-256 repo's null id is 64 zeros: a new branch there lists from its tip (not a range
    /// from the null id, which git refuses), and a ref that must not exist yet is created.
    #[test]
    fn a_sha256_repos_null_id_is_a_new_ref() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("r.git");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("--git-dir").arg(&repo).args(args).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert!(std::process::Command::new("git").args(["init", "-q", "--bare", "--object-format=sha256"]).arg(&repo).status().unwrap().success());
        let tree = git(&["mktree"]);
        let head = git(&["commit-tree", &tree, "-m", "a"]);
        let null = "0".repeat(64);
        let added = added_objects(&repo, &null, &head).unwrap();
        assert!(added.iter().any(|(oid, _)| *oid == head));
        crate::git::update_ref(&repo, "refs/heads/a", &head, ZERO, "t").unwrap();
        crate::git::update_ref(&repo, "refs/heads/b", &head, &null, "t").unwrap();
        assert!(crate::git::update_ref(&repo, "refs/heads/b", &head, &null, "t").is_err(), "an existing ref is not created again");
        assert!(crate::git::is_null(&null) && crate::git::is_null(ZERO) && !crate::git::is_null(&head) && !crate::git::is_null(""));
    }

    #[test]
    fn any_token_pushes_any_branch_but_main() {
        let a = Some(Role::Agent);
        assert!(check_push(a, "refs/heads/agent/mf-1-x", None).is_ok());
        assert!(check_push(a, "refs/heads/main", None).is_err());
        assert!(check_push(a, "refs/heads/feature/x", None).is_ok());
        assert!(check_push(a, "refs/tags/v1", None).is_ok(), "the update hook decides tags");
        assert!(check_push(a, "refs/notes/ci", None).is_err());
        assert!(check_push(a, "refs/notes/review", None).is_err());
        assert!(check_push(a, "refs/mf/audit", None).is_err());
    }

    #[test]
    fn a_scoped_token_pushes_only_its_branches() {
        let a = Some(Role::Agent);
        let pats = vec!["agent/*".to_string()];
        let p = Some(pats.as_slice());
        assert!(check_push(a, "refs/heads/agent/wk-1-x", p).is_ok());
        assert!(check_push(a, "refs/heads/agent/", p).is_err(), "the prefix alone isn't a branch");
        assert!(check_push(a, "refs/heads/feature/x", p).unwrap_err().contains("pushes only agent/*"));
        assert!(check_push(a, "refs/heads/main", p).is_err());
        assert!(check_push(a, "refs/dolt/data", p).is_err(), "not even Beads' refs");
        assert!(check_push(a, "refs/tags/v1", p).is_err());
        let exact = vec!["release".to_string()];
        assert!(check_push(a, "refs/heads/release", Some(exact.as_slice())).is_ok());
        assert!(check_push(a, "refs/heads/release2", Some(exact.as_slice())).is_err());
    }

    #[test]
    fn owners_cannot_push_main_or_notes_either() {
        let o = Some(Role::Owner);
        assert!(check_push(o, "refs/heads/feature/x", None).is_ok());
        assert!(check_push(o, "refs/heads/agent/x", None).is_ok());
        assert!(check_push(o, "refs/heads/main", None).is_err());
        assert!(check_push(o, "refs/notes/ci", None).is_err());
    }

    #[test]
    fn an_unscoped_token_pushes_tags_and_the_update_hook_applies_protection() {
        // mf-wgx.13: plain git for any unscoped token; check_tag then applies protected tags.
        assert!(check_push(Some(Role::Owner), "refs/tags/v1", None).is_ok());
        assert!(check_push(Some(Role::Agent), "refs/tags/scratch", None).is_ok());
        let pats = vec!["agent/*".to_string()];
        assert!(check_push(Some(Role::Owner), "refs/tags/v1", Some(pats.as_slice())).unwrap_err().contains("not tags"));
        assert!(check_push(None, "refs/tags/v1", None).is_err());
    }

    #[test]
    fn beads_syncs_through_refs_dolt() {
        assert!(check_push(Some(Role::Agent), "refs/dolt/data", None).is_ok());
        assert!(check_push(Some(Role::Owner), "refs/dolt/data", None).is_ok());
        // A token once minted as a reader is a full token now (mf-8n4).
        assert!(check_push(Some(Role::Reader), "refs/dolt/data", None).is_ok());
        assert!(check_push(Some(Role::Reader), "refs/heads/agent/x", None).is_ok());
        assert!(check_push(None, "refs/dolt/data", None).is_err());
    }

    #[test]
    fn no_role_means_no() {
        assert!(check_push(None, "refs/heads/agent/x", None).is_err());
    }

    /// A fixture with [lfs] in its mf.toml, and the store those settings name. The object bytes
    /// are uploaded by the returned `Lfs`, so the fake S3 and mf.db's lfs table are real.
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
        let l = crate::lfs::Lfs::new(cfg.clone(), crate::s3::Client::new(cfg.s3).unwrap(), f.forge.root.dir.clone());
        l
    }

    fn pointer(oid: &str, size: usize) -> String {
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {size}\n")
    }

    /// The fixture's commit is already fetched into its bare repo; a real push's ref is not there
    /// yet when the update hook runs, so take it away to leave exactly the objects the push adds.
    fn unpublish(f: &crate::testfx::Fx, branch: &str) {
        f.git(&["--git-dir", f.bare.to_str().unwrap(), "update-ref", "-d", &format!("refs/heads/{branch}")]);
    }

    #[test]
    fn a_pushed_lfs_pointer_without_its_object_is_refused() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs_fixture(&f, &s3);
        let body = b"the bytes behind the pointer\n".repeat(50);
        let oid = hex::encode(sha2::Sha256::digest(&body));
        let head = f.commit_file("agent/lfs", Some("main"), "data/big.bin", &pointer(&oid, body.len()));
        unpublish(&f, "agent/lfs");
        let refname = "refs/heads/agent/lfs";
        let why = check_lfs(&f.forge.root, &f.bare, "r", refname, ZERO, &head).unwrap_err();
        assert!(why.contains("data/big.bin: "), "names the file: {why}");
        assert!(why.contains(&oid), "names the oid: {why}");
        assert!(why.contains("git lfs push --all origin agent/lfs"), "says how to bring it: {why}");

        // Another repo holding the object is not enough: this repo must hold it.
        f.forge.repo_create(&f.owner, "other").unwrap();
        l.upload("other", &oid, body.len() as u64, &mut std::io::Cursor::new(&body)).unwrap();
        assert!(check_lfs(&f.forge.root, &f.bare, "r", refname, ZERO, &head).is_err());

        // This repo's own upload records it, and then the same push is allowed.
        l.upload("r", &oid, body.len() as u64, &mut std::io::Cursor::new(&body)).unwrap();
        assert!(check_lfs(&f.forge.root, &f.bare, "r", refname, ZERO, &head).is_ok());

        // A deletion adds no objects, and an update is checked by old..new, not by every ref.
        assert!(check_lfs(&f.forge.root, &f.bare, "r", refname, &head, ZERO).is_ok());
        let first = f.commit_file("agent/update", Some("main"), "base.txt", "base");
        let later_oid = hex::encode(sha2::Sha256::digest(b"later missing"));
        let later = f.commit_file("agent/update", None, "later.bin", &pointer(&later_oid, 13));
        let why = check_lfs(&f.forge.root, &f.bare, "r", "refs/heads/agent/update", &first, &later).unwrap_err();
        assert!(why.contains("later.bin: ") && why.contains(&later_oid), "{why}");

        // With no [lfs] at all, pushes are as they were.
        std::fs::write(&f.forge.root.config, "[serve]\nlisten = \"127.0.0.1:1\"\n").unwrap();
        let missing = f.commit_file("agent/other", Some("main"), "big.bin", &pointer(&hex::encode(sha2::Sha256::digest(b"missing")), 7));
        assert!(check_lfs(&f.forge.root, &f.bare, "r", "refs/heads/agent/other", ZERO, &missing).is_ok());
    }

    #[test]
    fn a_blob_past_the_pointer_size_limit_is_never_read_as_one() {
        // An LFS pointer is under 1024 bytes: a bigger blob is filtered by cat-file --batch-check,
        // not read, so text that looks like a pointer cannot refuse a push.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let _l = lfs_fixture(&f, &s3);
        let oid = hex::encode(sha2::Sha256::digest(b"not uploaded"));
        let mut big = pointer(&oid, 7);
        big.push_str(&"#".repeat(crate::lfs::POINTER_MAX as usize));
        assert!(big.len() as u64 > crate::lfs::POINTER_MAX);
        let head = f.commit_file("agent/big", Some("main"), "big.txt", &big);
        unpublish(&f, "agent/big");
        assert!(check_lfs(&f.forge.root, &f.bare, "r", "refs/heads/agent/big", ZERO, &head).is_ok());
    }

    #[test]
    fn the_hook_reads_the_config_it_is_told_else_the_data_roots() {
        let told = hook_root("/volumes/mf", Some("/workspace/mf.toml".into()));
        assert_eq!((told.dir.as_path(), told.config.as_path()), (Path::new("/volumes/mf"), Path::new("/workspace/mf.toml")));
        let older = hook_root("/volumes/mf", None);
        assert_eq!(older.config, Path::new("/volumes/mf/mf.toml"), "an older server sets no MF_CONFIG");
        assert_eq!(hook_root("/r", Some("".into())).config, Path::new("/r/mf.toml"));
    }

}
