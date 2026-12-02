//! A repo's merge policy (mf-spl.1): `.mf/policy.toml`, always read from main as it is, never
//! from the branch under test. Today it names human-only paths (mf-spl.6, Alex 2026-12-02): a
//! merge that changes one needs a person's passkey approval of exactly that merge (mf-ys9.1).
//! Everything else merges on green CI as before.
//!
//! ```toml
//! human_only = [".mf/workflows/**", "deploy/wicket/program/mf.toml"]
//! ```
//!
//! The policy file is always human-only itself, so a branch can't loosen the rule it merges under.

use crate::forge::{Error, MAIN};
use std::path::Path;

pub const PATH: &str = ".mf/policy.toml";

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    #[serde(default)]
    human_only: Vec<String>,
}

/// Whether `path` matches `pat`: `**` any number of path segments, `*` within one segment,
/// anything else literally.
pub fn matches(pat: &str, path: &str) -> bool {
    fn segs(p: &[&str], s: &[&str]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some(&"**"), _) => segs(&p[1..], s) || (!s.is_empty() && segs(p, &s[1..])),
            (Some(a), Some(b)) => seg(a.as_bytes(), b.as_bytes()) && segs(&p[1..], &s[1..]),
            _ => false,
        }
    }
    fn seg(p: &[u8], s: &[u8]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some(b'*'), _) => seg(&p[1..], s) || (!s.is_empty() && seg(p, &s[1..])),
            (Some(a), Some(b)) => a == b && seg(&p[1..], &s[1..]),
            _ => false,
        }
    }
    let p: Vec<&str> = pat.trim_matches('/').split('/').collect();
    let s: Vec<&str> = path.split('/').collect();
    segs(&p, &s)
}

/// The human-only patterns on main: the policy's, and the policy file itself. A policy that
/// doesn't parse holds every merge that would change it (and only those), saying why.
fn human_only(repo: &Path) -> Result<Vec<String>, Error> {
    let mut pats = vec![PATH.to_string()];
    if let Some(text) = crate::git::read_blob(repo, &format!("{MAIN}:{PATH}"))? {
        let p: Policy = toml::from_str(&text).map_err(|e| Error::Refused(serde_json::json!({ "error": format!("main's {PATH} doesn't parse, so no merge is checked against it: {e}") })))?;
        pats.extend(p.human_only);
    }
    Ok(pats)
}

/// The human-only paths a merge of `sha` onto `main` would change, in order.
pub fn human_only_changes(repo: &Path, main: Option<&str>, sha: &str) -> Result<Vec<String>, Error> {
    let pats = human_only(repo)?;
    let from = main.unwrap_or(crate::git::EMPTY_TREE);
    Ok(crate::git::changed_paths(repo, from, sha)?.into_iter().filter(|f| pats.iter().any(|p| matches(p, f))).collect())
}

/// The exact action a person approves to let such a merge through.
pub fn merge_action(repo: &str, git_ref: &str, sha: &str, paths: &[String]) -> String {
    let shown: Vec<&str> = paths.iter().take(20).map(String::as_str).collect();
    let more = if paths.len() > shown.len() { format!(" and {} more", paths.len() - shown.len()) } else { String::new() };
    format!("merge {git_ref} at {sha} into main of {repo}, changing human-only paths: {}{more}", shown.join(", "))
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn patterns_match_paths_by_segment() {
        assert!(matches(".mf/workflows/**", ".mf/workflows/ci.yml"));
        assert!(matches(".mf/workflows/**", ".mf/workflows/a/b.yml"));
        assert!(!matches(".mf/workflows/**", ".mf/workflowsx/ci.yml"));
        assert!(matches("deploy/*/program/mf.toml", "deploy/wicket/program/mf.toml"));
        assert!(!matches("deploy/*/program/mf.toml", "deploy/a/b/program/mf.toml"));
        assert!(matches("**/mf.toml", "mf.toml") && matches("**/mf.toml", "a/b/mf.toml"));
        assert!(matches(".mf/policy.toml", ".mf/policy.toml") && !matches(".mf/policy.toml", ".mf/policy.toml.x"));
        assert!(matches("*.yml", "ci.yml") && !matches("*.yml", "a/ci.yml"));
    }
}
