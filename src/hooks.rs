//! Server-side git hooks. `update` is the push gate; `post-receive` queues CI.
//!
//! Both hooks are tiny shell stubs that exec back into `mf`. `mf serve`
//! passes MF_EXE, MF_ROOT, MF_USER and MF_ROLE to `git http-backend`, and git
//! hands that environment down to the hooks. A push that did not come
//! through `mf serve` has no MF_ROLE and is refused.

use crate::config::Role;
use crate::git::ZERO;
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
    if refname == crate::forge::MAIN {
        return Err("main moves only through `mf merge`".into());
    }
    for (prefix, what) in [
        ("refs/tags/", "tags"),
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

/// `mf hook update <ref> <old> <new>`: exit status decides the push.
pub fn run_update(refname: &str) -> i32 {
    let role = std::env::var("MF_ROLE").ok().and_then(|r| Role::parse(&r));
    // Scoped (mf-ufy.3); a scope that doesn't parse refuses everything.
    let push: Option<Vec<String>> = match std::env::var("MF_PUSH").ok().filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => Some(serde_json::from_str(&s).unwrap_or_else(|_| vec![String::new()])),
    };
    match check_push(role, refname, push.as_deref()) {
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
}

/// Queue a CI job: a row in the server's database (mf-chb.1), so every process on the host
/// (this hook, mf serve, the shell's mf) queues and claims through one transaction.
pub fn spool_job(root: &Path, job: &Job) -> Result<()> {
    let c = crate::store::open(root)?;
    crate::store::spool_add(&c, job)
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
        let [_old, new, refname] = parts[..] else { continue };
        if new == ZERO || !refname.starts_with("refs/heads/") {
            continue;
        }
        if conf.ignores(refname.trim_start_matches("refs/heads/")) {
            println!("microforge: {refname} is ignored ({}): no CI", crate::repoconf::PATH);
            continue;
        }
        let job = Job { repo: repo.clone(), git_ref: refname.into(), sha: new.into(), pushed_by: user.clone(), on_behalf_of: on_behalf_of.clone() };
        spool_job(&root, &job)?;
        println!("microforge: CI queued for {refname} at {}", &new[..12]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_token_pushes_any_branch_but_main() {
        let a = Some(Role::Agent);
        assert!(check_push(a, "refs/heads/agent/mf-1-x", None).is_ok());
        assert!(check_push(a, "refs/heads/main", None).is_err());
        assert!(check_push(a, "refs/heads/feature/x", None).is_ok());
        assert!(check_push(a, "refs/tags/v1", None).is_err());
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
        assert!(check_push(o, "refs/tags/v1", None).is_err());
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
}
