//! Best-effort merge notices on mf's existing Wicket route. Trusted main names the
//! actor; its existing `wicket` identity link supplies the recipient. Claim before
//! sending: we do not replay a refused or ambiguous send.

use crate::base::{CiNote, MAIN};
use crate::config::Root;
use crate::forge::Forge;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::json;

mod checks;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

const PATH: &str = ".mf/coordinator-notices.toml";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    coordinator: Option<String>,
}

impl Config {
    fn parse(s: &str) -> Result<Self> {
        let c: Self = toml::from_str(s)?;
        if c.coordinator.as_deref().is_some_and(|s| s.len() > 200 || !name(s)) {
            bail!("coordinator must be an mf actor name (letters, digits, '-', '_' or '.'), at most 200 bytes");
        }
        Ok(c)
    }
}

fn name(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
}

fn wicket_agent(s: &str) -> bool {
    let Some(path) = s.strip_prefix("spiffe://") else { return false };
    // Wicket agent identities, including the legacy form without a tenant segment.
    match path.split('/').collect::<Vec<_>>().as_slice() {
        [host, "t", tenant, "z", zone, "a", agent] => [host, tenant, zone, agent].into_iter().all(|s| name(s)),
        [host, "z", zone, "a", agent] => [host, zone, agent].into_iter().all(|s| name(s)),
        _ => false,
    }
}

fn coordinator_actor(root: &Root, repo: &str, sha: &str) -> Result<Option<String>> {
    let dir = crate::base::repo(root, repo).map_err(|e| anyhow::anyhow!("{e}"))?;
    let Some(main) = crate::git::resolve(&dir, MAIN)? else { return Ok(None) };
    let Some(s) = crate::git::read_blob(&dir, &format!("{main}:{PATH}"))? else { return Ok(None) };
    let c = Config::parse(&s).with_context(|| format!("{PATH} on main"))?;
    if sha != main && !crate::git::is_ancestor(&dir, sha, &main)? {
        return Ok(None);
    }
    Ok(c.coordinator)
}

// At most one missing/invalid-link diagnostic per (forge root, repo, actor) per
// process. Once full, suppress new keys rather than evicting and logging repeats.
// This never caches the lookup result or affects the durable send-attempt claim.
const WARN_LIMIT: usize = 256;
type WarningKey = (PathBuf, String, String);
static LINK_WARNINGS: LazyLock<Mutex<HashSet<WarningKey>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

fn first_warning(seen: &mut HashSet<WarningKey>, key: WarningKey) -> bool {
    seen.len() < WARN_LIMIT && seen.insert(key)
}

pub(crate) fn merged(forge: &Forge, repo: &str, full_ref: &str, sha: &str, prior: Option<&CiNote>, queue: bool) {
    announce(forge, repo, full_ref, sha, || prepare_merge(forge, repo, sha, prior, queue));
}

/// A branch closed because the one that just merged as `sha` held it. Main's run for `sha` may have
/// started by now, so what was left at the merge can't be read here: its checks are `unknown`, and
/// the notice of the branch that merged has them.
pub(crate) fn landed_with(forge: &Forge, repo: &str, full_ref: &str, sha: &str) {
    announce(forge, repo, full_ref, sha, || prepare(forge, repo, sha, None, || json!({ "state": "unknown" })));
}

fn announce(forge: &Forge, repo: &str, full_ref: &str, sha: &str, notice: impl FnOnce() -> Result<Option<MergeNotice>>) {
    let Some(branch) = full_ref.strip_prefix("refs/heads/").filter(|b| b.starts_with("agent/")) else { return };
    let notice = match notice() {
        Ok(Some(notice)) => notice,
        Ok(None) => return,
        Err(e) => {
            eprintln!("mf: preparing coordinator merge notice for {repo}@{sha}: {e:#}");
            return;
        }
    };
    let (root, repo, branch, sha) = (forge.root.clone(), repo.to_string(), branch.to_string(), sha.to_string());
    if let Err(e) = std::thread::Builder::new().name("coordinator-merged".into()).spawn(move || {
        let forge = Forge::new(root);
        if let Err(e) = send_prepared(&forge, &repo, &branch, &sha, notice, |line| eprintln!("{line}")) {
            eprintln!("mf: coordinator merge notice for {repo}@{sha}: {e:#}");
        }
    }) {
        eprintln!("mf: starting a coordinator merge notice: {e}");
    }
}

struct MergeNotice {
    gateway: String,
    actor: String,
    checks: serde_json::Value,
    prior_run: Option<u64>,
}

// Read local config and checks before spooling; route lookup, claiming and sending stay async.
fn prepare_merge(forge: &Forge, repo: &str, sha: &str, prior: Option<&CiNote>, queue: bool) -> Result<Option<MergeNotice>> {
    prepare(forge, repo, sha, prior.map(|n| n.run), || {
        forge.repo(repo).ok().as_deref().and_then(|dir| checks::at_merge(forge, repo, dir, sha, prior, queue).ok())
            .unwrap_or_else(|| json!({ "state": "unknown" }))
    })
}

fn prepare(forge: &Forge, repo: &str, sha: &str, prior_run: Option<u64>, checks: impl FnOnce() -> serde_json::Value) -> Result<Option<MergeNotice>> {
    let Some(gateway) = super::gateway(&forge.root) else { return Ok(None) };
    let Some(actor) = coordinator_actor(&forge.root, repo, sha)? else { return Ok(None) };
    Ok(Some(MergeNotice { gateway, actor, checks: checks(), prior_run }))
}

fn send_prepared(forge: &Forge, repo: &str, branch: &str, sha: &str, notice: MergeNotice, warn: impl FnOnce(String)) -> Result<()> {
    let root = &forge.root;
    let MergeNotice { gateway, actor, checks, prior_run } = notice;
    let db = crate::store::open(&root.dir)?;
    let to = crate::store::identity(&db, &actor, super::WICKET)?;
    let Some(to) = to.filter(|to| wicket_agent(to)) else {
        let first = first_warning(&mut LINK_WARNINGS.lock().unwrap_or_else(std::sync::PoisonError::into_inner), (root.dir.clone(), repo.into(), actor.clone()));
        if first {
            warn(format!("mf: {repo}: coordinator {actor} has no valid linked Wicket agent identity; merge notice skipped"));
        }
        return Ok(());
    };
    drop(db);
    let outstanding = checks["state"] == "outstanding";
    let key = format!("coordinator-merged:{repo}:{sha}:{branch}");
    let Some(sending) = Sending::start(root, &key) else { return Ok(()) };
    let db = crate::store::open(&root.dir)?;
    let claimed = claim(&db, &key, if outstanding { OUTSTANDING } else { CLAIMED })?;
    drop(db);
    if !claimed {
        return Ok(());
    }
    let body = json!({ "kind": "merged", "repo": repo, "sha": sha, "branch": branch, "checks": checks });
    super::send_each_now(&gateway, &format!("coordinator {repo}@{sha}"), vec![(to, body)]);
    drop(sending);
    // A very fast main run can conclude before the merge's attempt, or while it is sending.
    // Check just once here too; the conclusion path shares the same at-most-once claim.
    if outstanding
        && let Ok(dir) = forge.repo(repo)
        && let Some(n) = forge.ci_note(&dir, sha).map_err(|e| anyhow::anyhow!("{e}"))?
        && checks::main_result(&n)
        && prior_run != Some(n.run)
    {
        send_settled(forge, repo, sha, n.run)?;
    }
    Ok(())
}

const CLAIMED: &str = "claimed";
const OUTSTANDING: &str = "claimed:outstanding";

fn claim(db: &rusqlite::Connection, key: &str, value: &str) -> Result<bool> {
    Ok(db.execute("INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO NOTHING", [key, value])? != 0)
}

// Only the in-flight gateway call is coordinated in memory. There is no watcher to lose
// on restart, and no lock is held across a gateway call or shared with the merge/CI paths.
type SendKey = (PathBuf, String);
static SENDING: LazyLock<Mutex<HashSet<SendKey>>> = LazyLock::new(|| Mutex::new(HashSet::new()));
struct Sending(SendKey);

impl Sending {
    fn start(root: &Root, key: &str) -> Option<Self> {
        let at = (root.dir.clone(), key.into());
        if SENDING.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(at.clone()) {
            Some(Self(at))
        } else {
            None
        }
    }

    fn contains(root: &Root, key: &str) -> bool {
        SENDING.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&(root.dir.clone(), key.into()))
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        SENDING.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&self.0);
    }
}

pub(crate) fn settled(root: &Root, repo: &str, note: &CiNote) {
    if !checks::main_result(note) {
        return;
    }
    let (root, repo, sha, run) = (root.clone(), repo.to_owned(), note.sha.clone(), note.run);
    if let Err(e) = std::thread::Builder::new().name("coordinator-settled".into()).spawn(move || {
        if let Err(e) = send_settled(&Forge::new(root), &repo, &sha, run) {
            eprintln!("mf: coordinator checks notice for {repo}@{sha}: {e:#}");
        }
    }) {
        eprintln!("mf: starting a coordinator checks notice: {e}");
    }
}

fn send_settled(forge: &Forge, repo: &str, sha: &str, run: u64) -> Result<()> {
    let root = &forge.root;
    let Some(gateway) = super::gateway(root) else { return Ok(()) };
    // The two bounds match this exact prefix in SQLite's key index; no glob metacharacters
    // from the repo or branch name are interpreted. Legacy/unknown values don't qualify.
    let prefix = format!("coordinator-merged:{repo}:{sha}:");
    let end = format!("coordinator-merged:{repo}:{sha};");
    let db = crate::store::open(&root.dir)?;
    let branches: Vec<String> = {
        let mut q = db.prepare("SELECT key FROM meta WHERE key >= ?1 AND key < ?2 AND value = ?3")?;
        q.query_map([prefix.as_str(), &end, OUTSTANDING], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if branches.is_empty() {
        return Ok(());
    }
    let dir = forge.repo(repo).map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut to = None;
    let mut messages = vec![];
    for key in branches {
        let Some(branch) = key.strip_prefix(&prefix).filter(|b| b.starts_with("agent/")) else { continue };
        if Sending::contains(root, &key) {
            continue;
        }
        let Some(info) = checks::result(forge, repo, &dir, sha, run)? else { break };
        if to.is_none() {
            let Some(actor) = coordinator_actor(root, repo, sha)? else { return Ok(()) };
            to = crate::store::identity(&db, &actor, super::WICKET)?.filter(|s| wicket_agent(s));
        }
        let Some(to) = &to else { return Ok(()) };
        if claim(&db, &format!("coordinator-settled:{repo}:{sha}:{branch}"), CLAIMED)? {
            let body = json!({ "kind": "checks_settled", "repo": repo, "sha": sha, "branch": branch, "checks": info });
            messages.push((to.clone(), body));
        }
    }
    drop(db);
    super::send_each_now(&gateway, &format!("coordinator checks {repo}@{sha}"), messages);
    Ok(())
}

#[cfg(test)]
mod tests;
