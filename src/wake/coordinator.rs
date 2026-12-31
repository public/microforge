//! Best-effort merge notices on mf's existing Wicket route. Trusted main names the
//! actor; its existing `wicket` identity link supplies the recipient. Claim before
//! sending: we do not replay a refused or ambiguous send.

use crate::base::MAIN;
use crate::config::Root;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::json;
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

pub(crate) fn merged(root: &Root, repo: &str, full_ref: &str, sha: &str) {
    let Some(branch) = full_ref.strip_prefix("refs/heads/").filter(|b| b.starts_with("agent/")) else { return };
    let (root, repo, branch, sha) = (root.clone(), repo.to_string(), branch.to_string(), sha.to_string());
    if let Err(e) = std::thread::Builder::new().name("coordinator-merged".into()).spawn(move || {
        if let Err(e) = send(&root, &repo, &branch, &sha) {
            eprintln!("mf: coordinator merge notice for {repo}@{sha}: {e:#}");
        }
    }) {
        eprintln!("mf: starting a coordinator merge notice: {e}");
    }
}

fn send(root: &Root, repo: &str, branch: &str, sha: &str) -> Result<()> {
    send_with_warning(root, repo, branch, sha, |line| eprintln!("{line}"))
}

fn send_with_warning(root: &Root, repo: &str, branch: &str, sha: &str, warn: impl FnOnce(String)) -> Result<()> {
    let Some(gateway) = super::gateway(root) else { return Ok(()) };
    let Some(actor) = coordinator_actor(root, repo, sha)? else { return Ok(()) };
    let db = crate::store::open(&root.dir)?;
    let to = crate::store::identity(&db, &actor, super::WICKET)?;
    let Some(to) = to.filter(|to| wicket_agent(to)) else {
        let first = first_warning(&mut LINK_WARNINGS.lock().unwrap_or_else(std::sync::PoisonError::into_inner), (root.dir.clone(), repo.into(), actor.clone()));
        if first {
            warn(format!("mf: {repo}: coordinator {actor} has no valid linked Wicket agent identity; merge notice skipped"));
        }
        return Ok(());
    };
    let claimed = claim(&db, repo, branch, sha)?;
    drop(db);
    if claimed {
        let body = json!({ "kind": "merged", "repo": repo, "sha": sha, "branch": branch });
        super::send_each_now(&gateway, &format!("coordinator {repo}@{sha}"), vec![(to, body)]);
    }
    Ok(())
}

fn claim(db: &rusqlite::Connection, repo: &str, branch: &str, sha: &str) -> Result<bool> {
    let key = format!("coordinator-merged:{repo}:{sha}:{branch}");
    Ok(db.execute("INSERT INTO meta(key, value) VALUES (?1, 'claimed') ON CONFLICT(key) DO NOTHING", [&key])? != 0)
}

#[cfg(test)]
mod tests;
