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
    if old != ZERO {
        if protected {
            return Err(format!("{name} is a protected tag ({}): never {}", crate::policy::PATH, if new == ZERO { "deleted" } else { "moved" }));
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
        crate::forge::Error::Refused(v) => v["error"].as_str().unwrap_or("refused").to_string(),
        e => format!("{e:?}"),
    })
}

/// The repo this hook runs in: hooks run inside the bare `<name>.git`.
fn repo_name() -> Result<String> {
    let cwd = std::env::current_dir()?.canonicalize()?;
    Ok(cwd.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".git")).context("hook not running inside <name>.git")?.to_string())
}

/// `mf hook update <ref> <old> <new>`: exit status decides the push.
pub fn run_update(refname: &str, old: &str, new: &str) -> i32 {
    let role = std::env::var("MF_ROLE").ok().and_then(|r| Role::parse(&r));
    // Scoped (mf-ufy.3); a scope that doesn't parse refuses everything.
    let push: Option<Vec<String>> = match std::env::var("MF_PUSH").ok().filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => Some(serde_json::from_str(&s).unwrap_or_else(|_| vec![String::new()])),
    };
    let checked = check_push(role, refname, push.as_deref()).and_then(|()| if refname.starts_with("refs/tags/") { check_tag(role, refname, old, new) } else { Ok(()) });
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
            if old == ZERO && new != ZERO && crate::policy::tag_protected(&cwd, name) {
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
        if new == ZERO {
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
    let p = crate::config::Principal { user: who, role: Role::Agent, agent, repos: None, expires: None, read_only: false, push: None, no_merge: false };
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
}
