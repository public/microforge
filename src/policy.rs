//! A repo's merge policy (mf-spl.1): `.mf/policy.toml`, always read from main as it is, never
//! from the branch under test. Today it names human-only paths (mf-spl.6, Alex 2026-12-02): a
//! merge that changes one needs a person's passkey approval of exactly that merge (mf-ys9.1).
//! Everything else merges on green CI as before.
//!
//! ```toml
//! human_only = [".mf/workflows/**", "deploy/wicket/program/release.toml"]
//! ```
//!
//! The policy file is always human-only itself, so a branch can't loosen the rule it merges under.
//!
//! It also names protected tags (mf-wgx.13, Alex 2026-12-03, as GitHub's tag rulesets do):
//! `protected_tags = ["v*"]` (the default when unset; `[]` protects none). A protected tag is made
//! only by an owner's token, never moves and is never deleted, and making one releases the
//! commit's signed build. Every other tag is plain git: any token that pushes branches may push,
//! move or delete it.

use crate::base::{Error, MAIN};
use std::path::Path;

pub const PATH: &str = ".mf/policy.toml";

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    #[serde(default)]
    human_only: Vec<String>,
    protected_tags: Option<Vec<String>>,
    /// A branch with review threads still open or addressed (not resolved or dismissed) can't
    /// merge (mf-t50.5). Off unless set.
    #[serde(default)]
    unresolved_threads_hold: bool,
}

/// Whether main's policy holds merges on unresolved review threads. A policy that doesn't parse
/// holds them (as it protects every tag): a broken policy never loosens a rule.
pub fn unresolved_threads_hold(repo: &Path) -> bool {
    match crate::git::read_blob(repo, &format!("{MAIN}:{PATH}")) {
        Ok(Some(text)) => toml::from_str::<Policy>(&text).map_or(true, |p| p.unresolved_threads_hold),
        Ok(None) => false,
        Err(_) => true,
    }
}

/// The protected tag patterns on main (mf-wgx.13): the policy's, `v*` when it names none. A
/// policy that doesn't parse protects every tag.
pub fn protected_tags(repo: &Path) -> Vec<String> {
    match crate::git::read_blob(repo, &format!("{MAIN}:{PATH}")) {
        Ok(Some(text)) => match toml::from_str::<Policy>(&text) {
            Ok(p) => p.protected_tags.unwrap_or_else(|| vec!["v*".into()]),
            Err(_) => vec!["**".into()],
        },
        Ok(None) => vec!["v*".into()],
        Err(_) => vec!["**".into()],
    }
}

/// Whether tag `name` is protected on main.
pub fn tag_protected(repo: &Path, name: &str) -> bool {
    protected_tags(repo).iter().any(|p| matches(p, name))
}

/// The version a tag names, `v0.0.2` -> `0.0.2`, when it names one (a `v` and a digit).
pub fn tag_version(name: &str) -> Option<&str> {
    name.strip_prefix('v').filter(|v| v.starts_with(|c: char| c.is_ascii_digit()))
}

/// Whether a build's file is that version (mf-wgx.13, Wicket): its name carries it as one
/// dash-separated part, as `wicket-0.0.2-<commit>-x86_64-linux.tar.gz` does.
pub fn file_is_version(file: &str, version: &str) -> bool {
    file.split('-').any(|part| part == version)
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

/// A digest of what a merge of `sha` changes in `paths` against `main`: each path with its blob in
/// main and in `sha`. mf computes it from the repo itself, never from what a page or a caller says,
/// and it goes into the action a person signs (mf-sxdi.2), so the signature covers the protected
/// change, not only the commit's name: a protected blob that changes makes another action.
pub fn protected_digest(repo: &Path, main: Option<&str>, sha: &str, paths: &[String]) -> String {
    use sha2::{Digest, Sha256};
    let blob = |c: Option<&str>, p: &str| c.and_then(|c| crate::git::blob_id(repo, c, p).ok().flatten()).unwrap_or_else(|| "none".into());
    let mut h = Sha256::new();
    let mut sorted: Vec<&String> = paths.iter().collect();
    sorted.sort();
    for p in sorted {
        h.update(format!("{p}\0{}\0{}\n", blob(main, p), blob(Some(sha), p)));
    }
    hex::encode(h.finalize())
}

/// The exact action a person approves to let such a merge through: it names the commit, the
/// protected paths and `digest` (`protected_digest`) of their change.
pub fn merge_action(repo: &str, git_ref: &str, sha: &str, paths: &[String], digest: &str) -> String {
    let shown: Vec<&str> = paths.iter().take(20).map(String::as_str).collect();
    let more = if paths.len() > shown.len() { format!(" and {} more", paths.len() - shown.len()) } else { String::new() };
    format!("merge {git_ref} at {sha} into main of {repo}, changing human-only paths: {}{more} (diff {digest})", shown.join(", "))
}

/// The ref, commit, repo and diff digest an action made by `merge_action` names.
pub fn parse_merge_action(action: &str) -> Option<(String, String, String, String)> {
    let rest = action.strip_prefix("merge ")?;
    let (git_ref, rest) = rest.split_once(" at ")?;
    let (sha, rest) = rest.split_once(" into main of ")?;
    let (repo, rest) = rest.split_once(", changing human-only paths: ")?;
    let digest = rest.rsplit_once("(diff ")?.1.strip_suffix(')')?;
    (sha.len() >= 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) && digest.len() == 64).then(|| (git_ref.to_string(), sha.to_string(), repo.to_string(), digest.to_string()))
}

/// The commit an approved merge action names (`merge <ref> at <sha> into ...`), if it is for
/// `git_ref` and the rest of it (repo, paths) reads as `action` does with the commit swapped.
pub fn approved_sha<'a>(approved: &'a str, action: &str, git_ref: &str, sha: &str) -> Option<&'a str> {
    let rest = approved.strip_prefix(&format!("merge {git_ref} at "))?;
    let (old, tail) = rest.split_once(' ')?;
    (old != sha && old.len() >= 40 && old.bytes().all(|b| b.is_ascii_hexdigit()) && action == format!("merge {git_ref} at {sha} {tail}")).then_some(old)
}

#[cfg(test)]
mod tests {
    use super::{approved_sha, matches};

    #[test]
    fn a_policy_that_cant_be_read_fails_closed() {
        // mf-zyms: a killed read of main's policy was "no policy", so only .mf/policy.toml was
        // human-only and a change to .mf/workflows/** merged without a passkey.
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), super::PATH, "human_only = [\".mf/workflows/**\"]\nprotected_tags = [\"rel-*\"]\n");
        let main = crate::git::resolve(&f.bare, "refs/heads/main").unwrap();
        let branch = f.commit_file("agent/x", Some("main"), ".mf/workflows/ci.yml", "jobs: {}\n");
        assert_eq!(super::human_only_changes(&f.bare, main.as_deref(), &branch).unwrap(), vec![".mf/workflows/ci.yml".to_string()]);
        assert!(!super::tag_protected(&f.bare, "v1"));
        {
            let _k = crate::git_reads::tests::kill_readers_on_contents(&f.bare);
            assert!(super::human_only_changes(&f.bare, main.as_deref(), &branch).is_err(), "never an empty list of human-only changes");
            assert!(super::unresolved_threads_hold(&f.bare), "a policy that can't be read holds");
            assert!(super::tag_protected(&f.bare, "v1"), "and protects every tag");
        }
    }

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

    #[test]
    fn an_approval_names_its_commit_and_the_rest_must_read_the_same() {
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let old = super::merge_action("mf", "refs/heads/x", &a, &["deploy/m.toml".into()], &"d".repeat(64));
        let new = super::merge_action("mf", "refs/heads/x", &b, &["deploy/m.toml".into()], &"d".repeat(64));
        assert_eq!(approved_sha(&old, &new, "refs/heads/x", &b), Some(a.as_str()));
        // Another branch, repo or set of paths is another action.
        assert_eq!(approved_sha(&old, &new, "refs/heads/y", &b), None);
        let other_paths = super::merge_action("mf", "refs/heads/x", &b, &["deploy/m.toml".into(), ".mf/policy.toml".into()], &"d".repeat(64));
        assert_eq!(approved_sha(&old, &other_paths, "refs/heads/x", &b), None);
        let other_repo = super::merge_action("other", "refs/heads/x", &b, &["deploy/m.toml".into()], &"d".repeat(64));
        assert_eq!(approved_sha(&old, &other_repo, "refs/heads/x", &b), None);
        // The same commit is approval_for's exact match, not a carry-over.
        assert_eq!(approved_sha(&new, &new, "refs/heads/x", &b), None);
    }
}
