//! A repo's merge policy (mf-spl.1): `.mf/policy.toml`, always read from main as it is, never
//! from the branch under test. Today it names human-only paths (mf-spl.6, Alex 2026-12-02): a
//! merge that changes one needs a person's passkey approval of exactly that merge (mf-ys9.1).
//! Everything else merges on green CI as before.
//!
//! ```toml
//! human_only = [".mf/workflows/**", "deploy/wicket/program/release.toml", "deploy/wicket/deploy.sh",
//!                "deploy/wicket/mf.yaml", "deploy/wicket/build.sh", "deploy/verify-release.sh",
//!                "deploy/release-signing.pub", "deploy/wicket/program/github.toml"]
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
    matches_bytes(pat, path.as_bytes())
}

/// `matches` on a path's exact bytes, which need not be UTF-8.
fn matches_bytes(pat: &str, path: &[u8]) -> bool {
    fn segs(p: &[&str], s: &[&[u8]]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some(&"**"), _) => segs(&p[1..], s) || (!s.is_empty() && segs(p, &s[1..])),
            (Some(a), Some(b)) => seg(a.as_bytes(), b) && segs(&p[1..], &s[1..]),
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
    let s: Vec<&[u8]> = path.split(|b| *b == b'/').collect();
    segs(&p, &s)
}

/// The human-only patterns on main: the policy's, and the policy file itself. A policy that
/// doesn't parse holds every merge that would change it (and only those), saying why.
pub(crate) fn human_only(repo: &Path) -> Result<Vec<String>, Error> {
    let mut pats = vec![PATH.to_string()];
    if let Some(text) = crate::git::read_blob(repo, &format!("{MAIN}:{PATH}"))? {
        let p: Policy = toml::from_str(&text).map_err(|e| Error::Refused(serde_json::json!({ "error": format!("main's {PATH} doesn't parse, so no merge is checked against it: {e}") })))?;
        pats.extend(p.human_only);
    }
    Ok(pats)
}

/// Where a merge of `sha` onto `main` is compared from to find its protected change (mf-o17n):
/// the same commit for the paths, the digest a person signs and the diff they are shown.
///
/// - No main yet: the empty tree.
/// - The one merge base of main and `sha`: what the branch itself changes, so a branch based
///   before a change to a protected file doesn't read as reverting it. That is what a three-way
///   merge from that base lands in those files. When `sha` holds main (a fast-forward, which is
///   all that ever lands: `merge_with` refuses anything else, and the queue moves a branch to its
///   candidate on main first) that base is main itself, so a landing is checked against exactly
///   what lands.
/// - No merge base, or several (a criss-cross, where git merges from a virtual base): main, as a
///   two-dot diff, which may ask when nothing changes but never misses a change.
///
/// A git that fails is an error, never a base (and so never "no protected paths").
pub fn protected_base(repo: &Path, main: Option<&str>, sha: &str) -> Result<String, Error> {
    let Some(main) = main else { return Ok(crate::git::EMPTY_TREE.to_string()) };
    let bases = crate::git::merge_bases(repo, main, sha)?;
    Ok(match bases.as_slice() {
        [one] => one.clone(),
        _ => main.to_string(),
    })
}

/// The human-only paths a merge of `sha` onto `main` would change, in order: those `sha` changes
/// since `protected_base`.
pub fn human_only_changes(repo: &Path, main: Option<&str>, sha: &str) -> Result<Vec<String>, Error> {
    let pats = human_only(repo)?;
    let from = protected_base(repo, main, sha)?;
    let mut paths = vec![];
    let mut unreadable: Vec<String> = vec![];
    for raw in crate::git::changed_path_bytes(repo, &from, sha)? {
        if !pats.iter().any(|p| matches_bytes(p, &raw)) {
            continue;
        }
        match String::from_utf8(raw) {
            Ok(p) => paths.push(p),
            Err(e) => unreadable.push(e.into_bytes().escape_ascii().to_string()),
        }
    }
    // A protected name that isn't UTF-8 can't be named in a signed action or looked up by it
    // (mf-o17n review): such a merge is held, saying which. One that isn't protected is no matter.
    if !unreadable.is_empty() {
        return Err(Error::Refused(serde_json::json!({
            "error": format!("merge refused: it changes human-only paths whose names aren't UTF-8, which mf can't ask a passkey for: {}", unreadable.join(", ")),
            "sha": sha, "unreadable_paths": unreadable,
        })));
    }
    Ok(paths)
}

/// A digest of what a merge of `sha` changes in `paths`, computed from the repo, never from
/// what a page or a caller says. It goes into the action a person signs (mf-sxdi.2).
pub fn protected_digest(repo: &Path, main: Option<&str>, sha: &str, paths: &[String]) -> Result<String, Error> {
    let base = protected_base(repo, main, sha)?;
    Ok(protected_change(repo, &base, sha, paths)?.digest)
}

pub(crate) struct ExactMove {
    pub from: String,
    pub to: String,
    pub mode: String,
    pub blob: String,
    /// A boundary move still shows both patches; only protected-to-protected moves are short.
    pub compact: bool,
}

#[derive(Default)]
struct MoveCandidates {
    deleted: Vec<Vec<u8>>,
    added: Vec<Vec<u8>>,
    crosses: bool,
}

pub(crate) struct ProtectedChange {
    pub digest: String,
    pub moves: Vec<ExactMove>,
}

/// The signed tree entries and the exact moves the page can show in place of delete/add pairs.
/// One source for both: the page never infers moves from the patch or from Git's rename heuristics.
pub(crate) fn protected_change(repo: &Path, base: &str, sha: &str, paths: &[String]) -> Result<ProtectedChange, Error> {
    use sha2::{Digest, Sha256};
    use std::collections::{BTreeMap, HashSet};
    let mut h = Sha256::new();
    let mut sorted: Vec<_> = paths.iter().collect();
    sorted.sort_unstable();
    sorted.dedup();
    let protected: HashSet<_> = sorted.iter().map(|p| p.as_bytes()).collect();
    let mut candidates: BTreeMap<String, MoveCandidates> = BTreeMap::new();
    let regular = |e: &str| e.starts_with("100644 blob ") || e.starts_with("100755 blob ");
    for p in sorted {
        // The whole tree entry (mode, type and oid), not only the blob. A path must be absent
        // on the opposite side to pair: never a copy, mode/type change, or replacement.
        let old = crate::git::tree_entry(repo, base, p)?;
        let new = crate::git::tree_entry(repo, sha, p)?;
        match (old.as_deref(), new.as_deref()) {
            (None, None) => return Err(Error::Refused(serde_json::json!({ "error": format!("merge refused: the human-only path {p:?} it changes can't be found on either side of the change"), "sha": sha }))),
            (Some(e), None) if regular(e) => candidates.entry(e.to_string()).or_default().deleted.push(p.as_bytes().to_vec()),
            (None, Some(e)) if regular(e) => candidates.entry(e.to_string()).or_default().added.push(p.as_bytes().to_vec()),
            _ => {}
        }
        let (old, new) = (old.as_deref().unwrap_or("none"), new.as_deref().unwrap_or("none"));
        h.update(format!("{p}\0{old}\0{new}\n"));
    }
    let moves = exact_moves(repo, base, sha, &protected, candidates)?;
    for m in &moves {
        // Also bind the pairing and what can be shown in its place. Only asks whose display
        // changed get a new digest: an open ask with the old digest has to be made anew.
        let tag = if m.compact { "exact-move" } else { "exact-boundary-move" };
        h.update(format!("\0{tag}\0{}\0{}\0{} blob {}\n", m.from, m.to, m.mode, m.blob));
    }
    Ok(ProtectedChange { digest: hex::encode(h.finalize()), moves })
}

fn exact_moves(
    repo: &Path,
    base: &str,
    sha: &str,
    protected: &std::collections::HashSet<&[u8]>,
    mut candidates: std::collections::BTreeMap<String, MoveCandidates>,
) -> Result<Vec<ExactMove>, Error> {
    if candidates.is_empty() {
        return Ok(vec![]);
    }
    for change in crate::git::regular_path_changes(repo, base, sha)? {
        if !protected.contains(change.path.as_slice())
            && let Some(group) = candidates.get_mut(&change.entry)
        {
            // A raw add/delete at a file/directory replacement is not an absent path. Check
            // before counting it or decoding its name, including for non-UTF-8 unprotected paths.
            let opposite = if change.deleted { sha } else { base };
            if crate::git::tree_entry_bytes(repo, opposite, &change.path)?.is_some() {
                continue;
            }
            group.crosses = true;
            let side = if change.deleted { &mut group.deleted } else { &mut group.added };
            side.push(change.path);
        }
    }
    let mut moves = vec![];
    let name = |path: Vec<u8>| String::from_utf8(path).map_err(|e| Error::Refused(serde_json::json!({
        "error": format!("merge refused: an exact move across human-only paths has a name that isn't UTF-8: {}", e.into_bytes().escape_ascii()), "sha": sha,
    })));
    for (entry, mut group) in candidates {
        // Don't guess a boundary crossing when an equal blob could have come from, or gone to,
        // either side of protection. Leave the full protected patch in that case.
        if group.crosses && (group.deleted.len() != 1 || group.added.len() != 1) {
            continue;
        }
        group.deleted.sort_unstable();
        group.added.sort_unstable();
        let (mode, blob) = entry.split_once(" blob ").expect("regular tree entry");
        for (from, to) in group.deleted.into_iter().zip(group.added) {
            let (from, to) = (name(from)?, name(to)?);
            moves.push(ExactMove { from, to, mode: mode.to_string(), blob: blob.to_string(), compact: !group.crosses });
        }
    }
    moves.sort_unstable_by(|a, b| a.to.cmp(&b.to));
    Ok(moves)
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

    const POLICY: &str = "human_only = [\".mf/workflows/**\"]\n";
    const CI: &str = ".mf/workflows/ci.yml";

    /// A repo whose main holds the policy and ci.yml at `v1`; main's sha.
    fn protected_main() -> (crate::testfx::Fx, String) {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), super::PATH, POLICY);
        let m = f.commit_file("main", None, CI, "v1\n");
        (f, m)
    }

    fn changes(f: &crate::testfx::Fx, sha: &str) -> Vec<String> {
        let main = crate::git::resolve(&f.bare, "refs/heads/main").unwrap();
        super::human_only_changes(&f.bare, main.as_deref(), sha).unwrap()
    }

    fn digest(f: &crate::testfx::Fx, sha: &str) -> String {
        let main = crate::git::resolve(&f.bare, "refs/heads/main").unwrap();
        super::protected_digest(&f.bare, main.as_deref(), sha, &[CI.to_string()]).unwrap()
    }

    #[test]
    fn a_branch_based_before_a_protected_change_on_main_changes_no_protected_path() {
        // mf-o17n: mf-4ep3 (no workflow change of its own) asked for a passkey because main had
        // changed both workflows since it branched: main..sha read that as the branch reverting
        // them. Kills: comparing from main (the old two-dot diff) when main isn't in the branch.
        let (f, _) = protected_main();
        let branch = f.commit_file("agent/x", Some("main"), "src/a.rs", "fn a() {}\n");
        f.commit_file("main", Some("main"), CI, "v2\n");
        assert_eq!(changes(&f, &branch), Vec::<String>::new());
        // Its own change to a protected file still counts. Kills: an always-empty list, or
        // comparing the branch with itself.
        let branch2 = f.commit_file("agent/x", Some("agent/x"), CI, "mine\n");
        assert_eq!(changes(&f, &branch2), vec![CI.to_string()]);
    }

    #[test]
    fn a_merge_of_main_that_resolves_a_protected_file_away_from_both_sides_changes_it() {
        // mf-o17n: the branch never touches ci.yml in a commit of its own; it merges main and the
        // merge writes a third version. Kills: counting only the paths of the branch's own
        // (non-merge) commits, and comparing from where the branch first left main.
        let (f, _) = protected_main();
        f.commit_file("agent/x", Some("main"), "src/a.rs", "a\n");
        f.commit_file("main", Some("main"), CI, "v2\n");
        f.git(&["checkout", "-q", "agent/x"]);
        let o = std::process::Command::new("git").arg("-C").arg(f.d.path().join("w")).args(["-c", "user.name=t", "-c", "user.email=t@t", "merge", "-q", "--no-ff", "--no-commit", "main"]).output().unwrap();
        assert!(o.status.success(), "{o:?}");
        let evil = f.commit_file("agent/x", None, CI, "neither\n");
        assert_eq!(f.git(&["rev-list", "--parents", "-n1", "HEAD"]).split(' ').count(), 3, "a merge commit");
        assert_eq!(changes(&f, &evil), vec![CI.to_string()]);
        // A clean merge of main that keeps main's version changes nothing protected.
        let (f, _) = protected_main();
        f.commit_file("agent/y", Some("main"), "src/a.rs", "a\n");
        f.commit_file("main", Some("main"), CI, "v2\n");
        let clean = f.merge_main("agent/y");
        assert_eq!(changes(&f, &clean), Vec::<String>::new());
    }

    #[test]
    fn a_branch_that_merges_main_then_puts_back_an_old_protected_version_changes_it() {
        // mf-o17n: after merging main (ci.yml v2) the branch writes v1 back, the version at its
        // fork point. Kills: comparing from the fork point (v1 there, so "no change") rather than
        // the merge base, which is main's v2 since the merge.
        let (f, _) = protected_main();
        f.commit_file("agent/x", Some("main"), "src/a.rs", "a\n");
        f.commit_file("main", Some("main"), CI, "v2\n");
        f.merge_main("agent/x");
        let back = f.commit_file("agent/x", None, CI, "v1\n");
        assert_eq!(changes(&f, &back), vec![CI.to_string()]);
    }

    #[test]
    fn a_protected_change_below_the_branch_but_not_on_main_still_counts() {
        // mf-o17n: the branch is built on another branch that changed ci.yml and never landed.
        // The merge base is where that other branch left main, so the change is the branch's own.
        // Kills: comparing from the branch's first parent, or from where it left its parent branch.
        let (f, _) = protected_main();
        let other = f.commit_file("agent/other", Some("main"), CI, "theirs\n");
        let branch = f.commit_file("agent/x", Some(&other), "src/a.rs", "a\n");
        f.commit_file("main", Some("main"), "NOTES", "moved\n");
        assert_eq!(changes(&f, &branch), vec![CI.to_string()]);
    }

    #[test]
    fn a_landing_is_checked_against_main_itself() {
        // mf-o17n: what lands is a fast-forward of main; its base is main, so the check is exactly
        // main..candidate. Here the branch was signed for its own change (v1 -> mine), main then
        // changed the same file, and the candidate merged both: the landing sees ci.yml change
        // against main and its digest is not the signed one. A main the branch already holds
        // with no protected change of its own lands nothing protected.
        let (f, _) = protected_main();
        let branch = f.commit_file("agent/x", Some("main"), CI, "mine\nv1\n");
        let signed = digest(&f, &branch);
        let main = f.commit_file("main", Some("main"), CI, "mine\nv1\nmain\n");
        let cand = f.commit_file("agent/x", Some("main"), CI, "mine\nv1\nmain\nmerged\n");
        assert_eq!(super::protected_base(&f.bare, Some(&main), &cand).unwrap(), main);
        assert_eq!(changes(&f, &cand), vec![CI.to_string()]);
        assert_ne!(digest(&f, &cand), signed);
        let plain = f.commit_file("agent/y", Some("main"), "src/b.rs", "b\n");
        assert_eq!(changes(&f, &plain), Vec::<String>::new());
    }

    #[test]
    fn a_branch_with_several_merge_bases_is_compared_with_main() {
        // mf-o17n: a criss-cross. X (on main) leaves ci.yml at v1; Y changes it to v2. main merges
        // Y into X (v2); the branch merges X into Y and writes v1 back. Against X the branch
        // changes nothing protected, yet a merge from git's virtual base (v2) lands v1. Kills:
        // taking one of several bases (here the one that hides the change) instead of main.
        let (f, a) = protected_main();
        let x = f.commit_file("main", None, "x", "x\n");
        let y = f.commit_file("side", Some(&a), CI, "v2\n");
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--no-ff", "-m", "main takes y", "side"]);
        let main = f.publish("main");
        f.git(&["checkout", "-q", "-B", "agent/x", &y]);
        f.git(&["merge", "-q", "--no-ff", "--no-commit", &x]);
        let branch = f.commit_file("agent/x", None, CI, "v1\n");
        let mut bases = crate::git::merge_bases(&f.bare, &main, &branch).unwrap();
        bases.sort();
        let mut want = vec![x.clone(), y.clone()];
        want.sort();
        assert_eq!(bases, want, "two merge bases");
        assert!(crate::git::changed_paths(&f.bare, &x, &branch).unwrap().iter().all(|p| p != CI), "X hides it");
        assert_eq!(super::protected_base(&f.bare, Some(&main), &branch).unwrap(), main);
        assert_eq!(changes(&f, &branch), vec![CI.to_string()]);
    }

    #[test]
    fn a_branch_with_no_history_in_common_with_main_is_compared_with_main() {
        // mf-o17n: an unrelated history has no merge base: compared with main, fail closed. A
        // root commit without ci.yml deletes it. Kills: no base read as the empty tree (nothing
        // deleted) or as no protected change.
        let (f, main) = protected_main();
        f.git(&["checkout", "-q", "--orphan", "agent/x"]);
        f.git(&["rm", "-q", "-r", "-f", "."]);
        let root = f.commit_file("agent/x", None, "README", "unrelated\n");
        assert_eq!(crate::git::merge_bases(&f.bare, &main, &root).unwrap(), Vec::<String>::new());
        assert_eq!(super::protected_base(&f.bare, Some(&main), &root).unwrap(), main);
        assert_eq!(changes(&f, &root), vec![super::PATH.to_string(), CI.to_string()], "both deleted");
    }

    #[test]
    fn a_git_that_fails_finding_the_base_is_an_error_never_no_protected_paths() {
        // mf-o17n: a merge base git can't work out (here a commit that isn't there) is an error,
        // in the paths and in the digest. Kills: merge_bases mapping a failure to "no base"
        // (today's merge_base does), or protected_digest hashing a base it couldn't find.
        let (f, main) = protected_main();
        let gone = "0123456789abcdef0123456789abcdef01234567";
        assert!(crate::git::merge_bases(&f.bare, &main, gone).is_err());
        assert!(super::protected_base(&f.bare, Some(&main), gone).is_err());
        assert!(super::human_only_changes(&f.bare, Some(&main), gone).is_err());
        assert!(super::protected_digest(&f.bare, Some(&main), gone, &[CI.to_string()]).is_err());
    }

    #[test]
    fn the_digest_covers_the_branch_own_protected_change_from_the_same_base() {
        // mf-o17n: the digest pairs the blob at the base the paths came from with the branch's,
        // so what is signed is the change found. Kills: the digest still pairing main's blob
        // (it would move when main changes the file under a stale branch) or only the branch's
        // (it would not move when the base's blob does).
        let (f, a) = protected_main();
        let branch = f.commit_file("agent/x", Some("main"), CI, "mine\n");
        let d = digest(&f, &branch);
        let v1 = crate::git::blob_id(&f.bare, &a, CI).unwrap().unwrap();
        let mine = crate::git::blob_id(&f.bare, &branch, CI).unwrap().unwrap();
        use sha2::{Digest, Sha256};
        assert_eq!(d, hex::encode(Sha256::digest(format!("{CI}\0100644 blob {v1}\0100644 blob {mine}\n"))), "base entry, then branch entry");
        f.commit_file("main", Some("main"), "NOTES", "unrelated\n");
        assert_eq!(digest(&f, &branch), d, "main moving elsewhere changes nothing signed");
        f.commit_file("main", Some("main"), CI, "v2\n");
        assert_eq!(digest(&f, &branch), d, "nor main changing the file: the branch's own change is the same (landing asks again)");
        let again = f.commit_file("agent/x", Some("agent/x"), CI, "mine, again\n");
        assert_ne!(digest(&f, &again), d, "the branch's protected blob is in it");
        // The same blob written on a branch from main's v2 is another change: v2 -> mine.
        let later = f.commit_file("agent/y", Some("main"), CI, "mine\n");
        assert_eq!(crate::git::blob_id(&f.bare, &later, CI).unwrap().unwrap(), mine);
        assert_ne!(digest(&f, &later), d, "the base's blob is in it");
    }

    #[test]
    fn a_mode_or_type_change_with_the_same_blob_is_another_digest_on_either_side() {
        // mf-o17n review: the digest hashes each side's whole tree entry, so an executable bit or a
        // symlink with the same blob is another signed change. Kills: the mode left out on the
        // branch side, or on the base side.
        let (f, _) = protected_main();
        let mine = f.commit_file("agent/x", Some("main"), CI, "mine\n");
        let blob = crate::git::blob_id(&f.bare, &mine, CI).unwrap().unwrap();
        // Branch side: the same base, the same blob, another mode or type.
        let exec = f.commit_entry("agent/exec", Some("main"), "100755", CI, &blob);
        let link = f.commit_entry("agent/link", Some("main"), "120000", CI, &blob);
        let ds = [digest(&f, &mine), digest(&f, &exec), digest(&f, &link)];
        assert!(ds[0] != ds[1] && ds[0] != ds[2] && ds[1] != ds[2], "file, executable and symlink differ: {ds:?}");
        // Base side: the same branch entry, on bases whose ci.yml differs only in mode or type.
        let v1 = crate::git::blob_id(&f.bare, "main", CI).unwrap().unwrap();
        let on = |base_mode: &str, name: &str| {
            let base = f.commit_entry(&format!("base/{name}"), Some("main"), base_mode, CI, &v1);
            let head = f.commit_entry(&format!("agent/{name}"), Some(&base), "100644", CI, &blob);
            assert!(std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", "refs/heads/main", &base]).status().unwrap().success());
            let d = digest(&f, &head);
            assert_eq!(changes(&f, &head), vec![CI.to_string()]);
            d
        };
        let main0 = f.git(&["rev-parse", "main"]);
        let from_file = digest(&f, &mine);
        let from_exec = on("100755", "b1");
        assert!(std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", "refs/heads/main", &main0]).status().unwrap().success());
        let from_link = on("120000", "b2");
        assert!(from_file != from_exec && from_file != from_link && from_exec != from_link, "a base of file, executable or symlink differs: {from_file} {from_exec} {from_link}");
    }

    #[test]
    fn a_protected_name_git_could_read_as_a_pathspec_is_in_the_digest_by_its_content() {
        // mf-o17n review: ":foo" under human_only = ["**"] was looked up as pathspec magic, found
        // on neither side, and its content changed no digest. Each name is changed alone, two
        // ways: the digests differ, and it is the only change found.
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), super::PATH, "human_only = [\"**\"]\n");
        for n in crate::git::literal_path_tests::NAMES {
            f.commit_file("main", Some("main"), n, "one\n");
        }
        let main = crate::git::resolve(&f.bare, "refs/heads/main").unwrap();
        for n in crate::git::literal_path_tests::NAMES {
            let d = |body: &str| {
                let b = f.commit_file("agent/x", Some("main"), n, body);
                assert_eq!(super::human_only_changes(&f.bare, main.as_deref(), &b).unwrap(), vec![n.to_string()], "{n:?}");
                super::protected_digest(&f.bare, main.as_deref(), &b, &[n.to_string()]).unwrap()
            };
            assert_ne!(d("two\n"), d("three\n"), "{n:?}: its content is in the digest");
        }
    }

    #[test]
    fn a_changed_path_found_on_neither_side_is_refused_not_hashed_as_none() {
        // mf-o17n review: every path comes from the change, so none on both sides means it wasn't
        // looked up as it is.
        let (f, _) = protected_main();
        let branch = f.commit_file("agent/x", Some("main"), CI, "mine\n");
        let main = crate::git::resolve(&f.bare, "refs/heads/main").unwrap();
        let err = super::protected_digest(&f.bare, main.as_deref(), &branch, &[".mf/workflows/not-there.yml".to_string()]).unwrap_err();
        assert!(matches!(&err, super::Error::Refused(v) if v["error"].as_str().unwrap_or("").contains("not-there.yml")), "{err:?}");
        assert!(super::protected_digest(&f.bare, main.as_deref(), &branch, &[CI.to_string()]).is_ok());
    }

    #[test]
    fn a_protected_name_that_isnt_utf8_is_refused_by_name_and_an_unprotected_one_is_no_matter() {
        // mf-o17n review: such a name read as U+FFFD, was found on neither side (or as another
        // file that really has that name), and hashed as "none". Refused, naming it; a name that
        // isn't protected doesn't hold the merge.
        use std::os::unix::ffi::OsStrExt;
        let (f, _) = protected_main();
        let main = crate::git::resolve(&f.bare, "refs/heads/main").unwrap();
        let put = |branch: &str, name: &[u8]| {
            f.git(&["checkout", "-q", "-B", branch, "main"]);
            let p = f.d.path().join("w").join(std::ffi::OsStr::from_bytes(name));
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x\n").unwrap();
            f.git(&["add", "-A"]);
            f.git(&["commit", "-q", "-m", "a name"]);
            f.publish(branch)
        };
        let bad = put("agent/bad", b".mf/workflows/b\xffd.yml");
        let err = super::human_only_changes(&f.bare, main.as_deref(), &bad).unwrap_err();
        assert!(matches!(&err, super::Error::Refused(v) if v["error"].as_str().unwrap_or("").contains(r".mf/workflows/b\xffd.yml")), "{err:?}");
        // A real file named with U+FFFD is that file, not a stand-in for the bytes.
        let real = put("agent/real", ".mf/workflows/b\u{fffd}d.yml".as_bytes());
        assert_eq!(super::human_only_changes(&f.bare, main.as_deref(), &real).unwrap(), vec![".mf/workflows/b\u{fffd}d.yml".to_string()]);
        // A non-ASCII name that is UTF-8 is protected by its name as much as any other.
        let uni = put("agent/uni", ".mf/workflows/b\u{fc}ild.yml".as_bytes());
        assert_eq!(super::human_only_changes(&f.bare, main.as_deref(), &uni).unwrap(), vec![".mf/workflows/b\u{fc}ild.yml".to_string()]);
        let before = super::protected_digest(&f.bare, main.as_deref(), &uni, &[".mf/workflows/b\u{fc}ild.yml".to_string()]).unwrap();
        f.git(&["checkout", "-q", "-B", "agent/uni2", "agent/uni"]);
        std::fs::write(f.d.path().join("w/.mf/workflows/b\u{fc}ild.yml"), "y\n").unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "changed"]);
        let uni2 = f.publish("agent/uni2");
        assert_ne!(before, super::protected_digest(&f.bare, main.as_deref(), &uni2, &[".mf/workflows/b\u{fc}ild.yml".to_string()]).unwrap());
        let docs = put("agent/docs", b"docs/b\xffd.md");
        assert_eq!(super::human_only_changes(&f.bare, main.as_deref(), &docs).unwrap(), Vec::<String>::new(), "not protected: no matter");
    }

    #[test]
    fn the_repos_policy_keeps_the_deploy_files_human_only_and_not_all_of_deploy() {
        // The repo's real .mf/policy.toml (not a fixture policy): each of the six deploy files
        // needs the passkey, the rest of deploy/ does not, and the old entries still hold.
        let real = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(super::PATH)).unwrap();
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), super::PATH, &real);
        let main = crate::git::resolve(&f.bare, "refs/heads/main").unwrap();
        for path in ["deploy/wicket/deploy.sh", "deploy/wicket/mf.yaml", "deploy/wicket/build.sh", "deploy/verify-release.sh", "deploy/release-signing.pub", "deploy/wicket/program/github.toml", ".mf/workflows/ci.yml", ".mf/workflows/github/mf.yml", "deploy/wicket/program/release.toml", ".mf/policy.toml"] {
            let sha = f.commit_file("agent/change", Some("main"), path, "changed\n");
            assert_eq!(super::human_only_changes(&f.bare, main.as_deref(), &sha).unwrap(), vec![path.to_string()], "{path} must need the passkey");
        }
        for path in ["deploy/wicket/program/mf.toml", "deploy/wicket/program/mf-start", "deploy/ci-tests.sh", "deploy/backup.sh"] {
            let sha = f.commit_file("agent/change", Some("main"), path, "changed\n");
            assert!(super::human_only_changes(&f.bare, main.as_deref(), &sha).unwrap().is_empty(), "not all of deploy/ is human-only: {path} must merge on green CI");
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
