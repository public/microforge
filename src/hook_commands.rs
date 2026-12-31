//! The hook commands that need the forge: tag checks and releases, and spooling a push's jobs.

use crate::config::Role;
use crate::git::is_null;
use crate::hooks::{Job, check_lfs_push, check_push, repo_name, spool_job};
use crate::push_pending::{Held, Pending};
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
            check_lfs_push(refname, old, new).and_then(|()| {
                let pending = std::env::var("MF_ROOT").ok().and_then(|root| {
                    let repo = repo_name().ok()?;
                    crate::archive::pending_cleanup_blocking_push(Path::new(&root), &repo, refname)
                });
                if let Some(why) = pending {
                    Err(format!(
                        "{} has an unfinished archive cleanup ({why}); try the push again shortly",
                        refname.trim_start_matches("refs/heads/")
                    ))
                } else {
                    Ok(())
                }
            })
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
        crate::archived_repo::refuse_write(Path::new(&root), &repo).map_err(|e| e.to_string())?;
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

/// `mf hook post-receive`: one spool row per updated branch head.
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
    let conf = crate::repoconf::RepoConfig::load_or_default(&cwd);
    // Every branch's debt is on disk before mf.db is touched (mf-zz6b): the refs have moved, so
    // what can't be written now, mf serve does later (push_pending).
    let caller = std::env::var("MF_CALLER").ok().filter(|p| !p.is_empty());
    let caller_session = std::env::var("MF_CALLER_SESSION").ok().filter(|s| !s.is_empty());
    let no_merge = std::env::var("MF_NO_MERGE").is_ok_and(|v| v == "1");
    let mut heads: Vec<(Pending, Result<Held>)> = vec![];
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
        let ignored = !is_null(new) && conf.ignores(refname.trim_start_matches("refs/heads/"));
        if ignored {
            println!("microforge: {refname} is ignored ({}): no CI", crate::repoconf::PATH);
        }
        let queue = !is_null(new) && !ignored;
        let pending = Pending {
            repo: repo.clone(),
            git_ref: refname.into(),
            sha: new.into(),
            pushed_by: user.clone(),
            on_behalf_of: on_behalf_of.clone(),
            merging: !no_merge && !user.is_empty() && !is_null(new),
            queue,
            owner: queue && !user.is_empty(),
            caller: caller.clone().filter(|_| queue),
            caller_session: caller_session.clone(),
            at: crate::base::now(),
        };
        let held = crate::push_pending::write(&root, &pending);
        heads.push((pending, held));
    }
    // Why no run could be queued for an earlier branch of this push, when the database was
    // locked: the later ones don't wait for it again.
    let mut locked: Option<String> = None;
    for (pending, held) in heads {
        record_head(&root, pending, held, &mut locked);
    }
    Ok(())
}

/// Whether `e` is SQLite giving up on a lock.
fn is_locked(e: &anyhow::Error) -> bool {
    e.chain().any(|c| matches!(c.downcast_ref::<rusqlite::Error>(), Some(rusqlite::Error::SqliteFailure(f, _)) if matches!(f.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)))
}

/// Why a write to mf.db was not made, and whether SQLite gave up on a lock.
struct Failed {
    why: String,
    locked: bool,
}

/// `f`, unless an earlier step already waited for a lock in vain (`skip`: what it said).
fn attempt(skip: &Option<String>, f: impl FnOnce() -> Result<()>) -> std::result::Result<(), Failed> {
    if let Some(why) = skip {
        return Err(Failed { why: why.clone(), locked: true });
    }
    f().map_err(|e| Failed { why: format!("{e:#}"), locked: is_locked(&e) })
}

/// Puts one pushed head in mf.db, saying what it could not; `held` keeps the rest for mf serve.
fn record_head(root: &Path, mut p: Pending, held: Result<Held>, locked: &mut Option<String>) {
    let branch = p.git_ref.trim_start_matches("refs/heads/").to_string();
    // Any branch move or deletion changes the queue, whether or not it queues CI: the page's
    // copy is rebuilt next pass (mf-g5o).
    crate::base::mark_queue_dirty(root, &p.repo);
    // Whether a token that may merge pushed this head (mf-14i7): the queue keeps a queued
    // branch's new head only for that, or a rebase of the head it accepted. Every move or
    // deletion first clears the branch's marks, so a mark is only ever the newest push's.
    // A `--no-merge` token's push, a deletion and an ignored branch leave none. A mark that
    // can't be written stays missing, and one that can't be cleared isn't trusted.
    let marked = attempt(locked, || {
        let c = crate::store::open(root)?;
        match p.merging {
            true => crate::store::set_merger_head(&c, &p.repo, &p.git_ref, &p.sha),
            false => crate::store::clear_merger_heads(&c, &p.repo, &p.git_ref),
        }
    });
    // After a side record found the database locked, only the run is still tried.
    let skip = locked.clone().or_else(|| marked.as_ref().err().filter(|e| e.locked).map(|e| e.why.clone()));
    // A deletion or an ignored branch queues nothing to find the lock again with.
    if !p.queue {
        locked.clone_from(&skip);
    }
    // Who owns the branch now (mf-7b2.4): its last pusher, whom mf tells of its CI and review.
    let owned = match p.owner {
        true => attempt(&skip, || crate::store::set_branch_owner(&crate::store::open(root)?, &p.repo, &p.git_ref, &p.pushed_by)),
        false => Ok(()),
    };
    // The wicket caller the server verified for this push (mf-dlf.7), beside the pusher's name.
    if skip.is_none() && owned.is_ok() && p.caller.is_some() {
        record_pusher_caller(root, &p.repo, &p.git_ref, p.caller.clone(), p.caller_session.clone());
    }
    let short = p.sha[..12.min(p.sha.len())].to_string();
    let mut queued = Ok(());
    if p.queue {
        let job = Job { repo: p.repo.clone(), git_ref: p.git_ref.clone(), sha: p.sha.clone(), pushed_by: p.pushed_by.clone(), on_behalf_of: p.on_behalf_of.clone(), scheduled: vec![], candidate: None };
        queued = attempt(locked, || spool_job(root, &job));
        if let Some(e) = queued.as_ref().err().filter(|e| e.locked) {
            *locked = Some(e.why.clone());
        }
        match (&queued, &held) {
            (Ok(()), _) => println!("microforge: CI queued for {} at {short}", p.git_ref),
            (Err(Failed { why, .. }), Ok(_)) => println!("microforge: {}: CI could not be queued now ({why}); mf will queue it by itself", p.git_ref),
            (Err(Failed { why, .. }), Err(e)) => println!("microforge: {}: CI could not be queued ({why}), nor noted for later ({e:#}): run `mf ci run {branch}`", p.git_ref),
        }
    }
    if let Err(Failed { why, .. }) = &marked {
        match (p.merging, &held) {
            (true, _) => println!("microforge: {}: the merge queue's mark could not be written ({why}): if the branch is in the queue and drops out, queue it again", p.git_ref),
            (false, Ok(_)) => println!("microforge: {}: the merge queue's old mark could not be cleared ({why}); mf ignores it and clears it by itself", p.git_ref),
            (false, Err(e)) => println!("microforge: WARNING: {}: the merge queue's old mark could not be cleared ({why}), nor noted ({e:#}): it may still trust an earlier push of this branch; tell the forge's operator", p.git_ref),
        }
    }
    if let Err(Failed { why, .. }) = &owned {
        println!("microforge: {}: its owner could not be recorded ({why}){}", p.git_ref, if held.is_ok() { "; mf will record it by itself" } else { "" });
    }
    p.queue = queued.is_err();
    p.owner = owned.is_err();
    let Ok(held) = held else { return };
    if !p.queue && !p.owner && (p.merging || marked.is_ok()) {
        held.remove();
    } else if let Err(e) = crate::push_pending::write(root, &p) {
        // The first one stays, and asks for more than is owed: the pass looks before it queues.
        eprintln!("mf: {e:#}");
    }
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
        Err(e) => {
            let why = match e {
                crate::base::Error::Refused(v) => v["error"].as_str().unwrap_or("refused").to_string(),
                e => format!("{e:?}"),
            };
            println!("microforge: tag {name} is in, but releasing its build failed: {why}");
        }
    }
}
