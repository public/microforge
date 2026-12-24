//! The hook commands that need the forge: tag checks and releases, and spooling a push's jobs.

use crate::config::Role;
use crate::git::is_null;
use crate::hooks::{Job, check_lfs_push, check_push, repo_name, spool_job};
use anyhow::{Context, Result};
use std::io::BufRead;
use std::path::{Path, PathBuf};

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

/// `mf hook update <ref> <old> <new>`: exit status decides the push.
pub fn run_update(refname: &str, old: &str, new: &str) -> i32 {
    let role = std::env::var("MF_ROLE").ok().and_then(|r| Role::parse(&r));
    // Scoped (mf-ufy.3); a scope that doesn't parse refuses everything.
    let push: Option<Vec<String>> = std::env::var("MF_PUSH").ok().filter(|s| !s.is_empty()).map(|s| serde_json::from_str(&s).unwrap_or_else(|_| vec![String::new()]));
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

/// `mf hook pre-receive`: the whole push's checks (`push_guard`). Exits 0 or 1, never 2 (the
/// stub reads 2 as an mf without this command).
pub fn run_pre_receive() -> i32 {
    let checked = (|| -> std::result::Result<(), String> {
        use std::io::Read;
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input).map_err(|e| format!("reading the pushed refs: {e}"))?;
        let updates = crate::push_guard::parse_updates(&input);
        let root = std::env::var("MF_ROOT").map_err(|_| "MF_ROOT not set".to_string())?;
        let here = std::env::current_dir().map_err(|e| e.to_string())?.canonicalize().map_err(|e| e.to_string())?;
        let repo = repo_name().map_err(|e| format!("{e:#}"))?;
        crate::push_guard::check(&crate::hooks::hook_root(&root, std::env::var_os("MF_CONFIG")), &here, &repo, &updates)
    })();
    match checked {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("microforge: refusing this push: {why}");
            1
        }
    }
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
        crate::base::mark_queue_dirty(&root, &repo);
        // Whether a token that may merge pushed this head (mf-14i7): the queue keeps a queued
        // branch's new head only for that, or a rebase of the head it accepted. Every move or
        // deletion first clears the branch's marks, so a mark is only ever the newest push's.
        // A `--no-merge` token's push, a deletion and an ignored branch leave none.
        let merging = !std::env::var("MF_NO_MERGE").is_ok_and(|v| v == "1") && !user.is_empty() && !is_null(new);
        if merging {
            crate::store::set_merger_head(&crate::store::open(&root)?, &repo, refname, new)?;
        } else {
            crate::store::clear_merger_heads(&crate::store::open(&root)?, &repo, refname)?;
        }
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
        // The wicket caller the server verified for this push (mf-dlf.7), beside the pusher's name.
        record_pusher_caller(&root, &repo, refname, std::env::var("MF_CALLER").ok(), std::env::var("MF_CALLER_SESSION").ok());
        let job = Job { repo: repo.clone(), git_ref: refname.into(), sha: new.into(), pushed_by: user.clone(), on_behalf_of: on_behalf_of.clone(), scheduled: vec![], candidate: None };
        spool_job(&root, &job)?;
        println!("microforge: CI queued for {refname} at {}", &new[..12]);
    }
    Ok(())
}

/// Records the wicket caller the server verified for a push (`MF_CALLER`, `MF_CALLER_SESSION`) as
/// the branch's pusher (mf-dlf.7); nothing when the request carried no good `Wicket-Caller`.
pub(crate) fn record_pusher_caller(root: &std::path::Path, repo: &str, refname: &str, principal: Option<String>, session: Option<String>) {
    let Some(principal) = principal.filter(|p| !p.is_empty()) else { return };
    let session = session.filter(|s| !s.is_empty());
    if let Err(e) = crate::store::open(root).and_then(|c| crate::store::set_branch_caller(&c, repo, refname, "pusher", &principal, session.as_deref(), false)) {
        eprintln!("mf: recording {refname}'s pusher {principal}: {e:#}");
    }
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
