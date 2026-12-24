//! A repo's own settings for mf: `.mf/config.toml`, read from `main`'s tree,
//! so a branch can't change how mf treats it. Every field is optional; a repo
//! without the file gets the defaults.
//!
//! ```toml
//! # Branches mf leaves alone: no CI on a push, not in the queue. `*` matches
//! # any run of characters, nothing else is special.
//! ignore_branches = ["__dolt_*", "archive/*"]
//! # Who hears when main goes red, and when it's green again (actors with a linked identity).
//! main_watchers = ["reviewer"]
//! # Whose verdict counts as a reviewer's (not woken by requests: the developer spawns the reviewer).
//! reviewers = ["reviewer"]
//! # Where an issue id in a branch name links: a template with {issue} (mf-gs3).
//! issue_url = "https://beads.example/microforge/{issue}"
//! # What a red main asks of the suspect commits' authors and of the watchers; mf's own wording
//! # when left out ({issue}, {deadline} and {suspects} are filled in).
//! # red_main_author_actions = "If it's yours: claim {issue} and fix or revert it by {deadline}."
//! # red_main_watcher_actions = "If no one claims {issue} by {deadline}, revert {suspects}."
//! ```

use crate::git;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::Path;

pub const PATH: &str = ".mf/config.toml";

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    #[serde(default)]
    pub ignore_branches: Vec<String>,
    /// A job failing on main files a bug on the repo's Beads, or comments on the open one
    /// (mf-pvx.7). Main's file only, as every setting here.
    #[serde(default)]
    pub file_main_failures: bool,
    /// Actors told when main's CI goes red, and green again (Alex, 2026-12-06: wicket's main
    /// failed for seven hours and nobody was told). Whoever queued the merge that made a red main
    /// commit is told too, every time.
    #[serde(default)]
    pub main_watchers: Vec<String>,
    /// Actors whose verdict is a reviewer's (mf-a2w): it counts for the gate, the auto-queue on
    /// approve and the branch's recorded reviewer session. They are not woken by a request: a
    /// branch's own reviewer, spawned by its developer, hears later requests (mf-dlf.8).
    #[serde(default)]
    pub reviewers: Vec<String>,
    /// Where an issue id parsed from a branch name links (mf-gs3): a template with `{issue}`,
    /// e.g. `https://beads.example/microforge/{issue}`. mf knows nothing more of the tracker.
    #[serde(default)]
    pub issue_url: Option<String>,
    /// What a red main's message asks of each commit's author and of the watchers (Alex,
    /// 2026-12-06: the owner fixes or reverts at the front of the queue, no review first). mf's
    /// own wording when unset; {issue}, {deadline} and {suspects} are filled in.
    #[serde(default)]
    pub red_main_author_actions: Option<String>,
    #[serde(default)]
    pub red_main_watcher_actions: Option<String>,
    /// How long the merge queue waits, before a batch's run starts, for more branches to join it
    /// (mf-49m, Alex 2026-12-13): one run for what arrives together instead of a run started and
    /// then overtaken. Stretched for a due `--when-green` branch when set (mf-wbi.5). 0 (the
    /// default) starts at once; --first never waits.
    #[serde(default)]
    pub batch_linger_s: u64,
    /// How long, after a batch's run fails, the merge queue waits for one of its branches' authors
    /// to own the failure (mf own) before it searches for the branch that broke it (mf-26o). Each
    /// author hears of the failure at once either way. 0 (the default) searches at once.
    #[serde(default)]
    pub claim_wait_s: u64,
    /// How often the merge queue runs again a candidate whose run keeps erroring on infrastructure
    /// (its box never started, died twice, no room), after its first three tries 1, 3 and 9 min
    /// apart (mf-gdya). Never dropped or searched for that. Unset: 900 (15 min).
    #[serde(default)]
    pub infra_retry_s: Option<u64>,
}

impl RepoConfig {
    /// `main`'s `.mf/config.toml`, or the defaults when main or the file is absent.
    pub fn load(repo: &Path) -> Result<RepoConfig> {
        match git::read_blob(repo, &format!("{}:{PATH}", crate::base::MAIN))? {
            None => Ok(RepoConfig::default()),
            Some(s) => Self::parse(&s),
        }
    }

    /// `load`, but a broken config logs once per distinct error and falls back to the defaults
    /// instead of failing the queue view, warmer or gate: a bad `.mf/config.toml` must not make
    /// the repo unusable (mf-b38.3 review).
    pub fn load_or_default(repo: &Path) -> RepoConfig {
        use std::sync::{Mutex, OnceLock};
        static LOGGED: OnceLock<Mutex<std::collections::HashMap<std::path::PathBuf, String>>> = OnceLock::new();
        match Self::load(repo) {
            Ok(c) => {
                if let Some(all) = LOGGED.get() {
                    all.lock().unwrap_or_else(|e| e.into_inner()).remove(repo);
                }
                c
            }
            Err(e) => {
                let msg = format!("{e:#}");
                let mut all = LOGGED.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
                if all.get(repo).map(String::as_str) != Some(msg.as_str()) {
                    eprintln!("mf: {}: reading {}: {msg}; using the defaults", repo.display(), PATH);
                    all.insert(repo.to_path_buf(), msg);
                }
                RepoConfig::default()
            }
        }
    }

    pub fn parse(s: &str) -> Result<RepoConfig> {
        toml::from_str(s).with_context(|| format!("{PATH} on main"))
    }

    /// Whether mf leaves this branch alone: `branch` is the name under refs/heads/.
    pub fn ignores(&self, branch: &str) -> bool {
        self.ignore_branches.iter().any(|p| glob(p, branch))
    }

    /// The issue's page, when the repo names where its issues live (mf-gs3).
    pub fn issue_link(&self, issue: &str) -> Option<String> {
        self.issue_url.as_ref().map(|t| t.replace("{issue}", issue))
    }
}

/// `*` matches any run of characters (`/` included); everything else literally.
fn glob(pattern: &str, s: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == s;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !s.starts_with(first) || s.len() < first.len() + last.len() || !s.ends_with(last) {
        return false;
    }
    let mut rest = &s[first.len()..s.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob("__dolt_*", "__dolt_remote_info__"));
        assert!(glob("archive/*", "archive/2025/x"));
        assert!(glob("*-wip", "agent/mf-1-wip"));
        assert!(glob("a*b*c", "a-x-b-y-c"));
        assert!(glob("exact", "exact"));
        assert!(!glob("exact", "exactly"));
        assert!(!glob("__dolt_*", "agent/__dolt_x"));
        assert!(!glob("a*b*c", "a-c-b"));
        assert!(!glob("ab*ba", "aba"), "the two ends may not overlap");
    }

    #[test]
    fn config() {
        let c = RepoConfig::parse("ignore_branches = [\"__dolt_*\"]\n").unwrap();
        assert!(c.ignores("__dolt_remote_info__") && !c.ignores("agent/mf-1-x"));
        assert!(!RepoConfig::default().ignores("anything"));
        assert!(RepoConfig::parse("ignore = []").is_err(), "a misspelt key is an error");
        let c = RepoConfig::parse("issue_url = \"https://beads.example/microforge/{issue}\"\n").unwrap();
        assert_eq!(c.issue_link("mf-7b2").as_deref(), Some("https://beads.example/microforge/mf-7b2"));
        assert_eq!(RepoConfig::default().issue_link("mf-7b2"), None);
    }
}
