//! Reviews as refs (mf-t50, Alex 2026-12-09): each review is its own ref, `refs/mf/reviews/<n>`,
//! one commit per event. A commit's first parent is the review's previous event, so
//! `git log --first-parent` is the review's history; its tree is the review as it stands after the
//! event (`review.json`), so the current state is one read. An event about a commit takes that
//! commit as a second parent, which keeps it reachable for as long as the review exists, even
//! after a force-push or the queue's squash.
//!
//! Reviews are numbered, not named after their branch: branch names come back after a merge, and a
//! ref named `agent/foo` would block a later `agent/foo/bar`. `review.json` names the branch; a
//! merge closes the branch's review, and its next event starts a new one. The branch -> review map
//! is read from the refs (`list`), so nothing outside git has to agree with them.
//!
//! Only the server writes these refs, under its write lock; the push hook refuses `refs/mf/*`.
//!
//! They sit alongside `refs/notes/review` for now: every verdict and review request is written to
//! both, and `migrate` copied the notes once (mf-t50.1). Since mf-t50.2 readers read the review
//! refs, falling back to the notes in a repo not yet migrated; the notes stop being written once
//! this has run for a while.

use crate::forge::{Forge, MAIN, Review};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

pub const REVIEWS: &str = "refs/mf/reviews/";
/// Set when a repo's `refs/notes/review` has been copied into review refs (a commit saying how
/// many), and its presence means "never again". A new repo is made with it.
pub const MIGRATED: &str = "refs/mf/reviews-migrated";
const FILE: &str = "review.json";

/// A review as it stands: `review.json` in its ref's newest commit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Doc {
    /// The branch it is a review of (`refs/heads/...`); none for a review of a commit whose branch
    /// was never recorded (a few from 2026-11-27, before the audit log named it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// For a review of a commit with no known branch: that commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    pub opened: String,
    /// Closed by the branch's merge (the commit that landed), or "gone" for a migrated review whose
    /// branch no longer exists. A closed review takes no more events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<String>,
    /// Review requests and verdicts, in the order they were given: what `refs/notes/review` held,
    /// per commit (`sha`).
    #[serde(default)]
    pub verdicts: Vec<Review>,
}

fn git(repo: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("--git-dir").arg(repo);
    c
}

fn run(mut c: Command) -> Result<String> {
    let out = c.output().context("running git")?;
    if !out.status.success() {
        bail!("{:?}: {}", c.get_args().collect::<Vec<_>>(), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn with_stdin(mut c: Command, input: &[u8]) -> Result<String> {
    let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("running git")?;
    child.stdin.take().unwrap().write_all(input)?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("{:?}: {}", c.get_args().collect::<Vec<_>>(), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Every review in `repo`: (number, its ref's commit, the review), by number.
pub fn list(repo: &Path) -> Result<Vec<(u64, String, Doc)>> {
    let mut c = git(repo);
    c.args(["for-each-ref", "--format=%(refname) %(objectname)", REVIEWS]);
    let refs: Vec<(u64, String)> = run(c)?
        .lines()
        .filter_map(|l| {
            let (name, sha) = l.split_once(' ')?;
            Some((name.strip_prefix(REVIEWS)?.parse().ok()?, sha.to_string()))
        })
        .collect();
    if refs.is_empty() {
        return Ok(vec![]);
    }
    // One process for every review's file, however many there are.
    let mut c = git(repo);
    c.args(["cat-file", "--batch"]);
    let input: String = refs.iter().map(|(_, s)| format!("{s}:{FILE}\n")).collect();
    let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("running git cat-file")?;
    child.stdin.take().unwrap().write_all(input.as_bytes())?;
    let out = child.wait_with_output()?;
    let mut rest: &[u8] = &out.stdout;
    let mut v = vec![];
    for (n, sha) in refs {
        let nl = rest.iter().position(|b| *b == b'\n').context("short cat-file output")?;
        let header = String::from_utf8_lossy(&rest[..nl]).to_string();
        rest = &rest[nl + 1..];
        let size: usize = header.rsplit(' ').next().and_then(|s| s.parse().ok()).with_context(|| format!("review {n}: {header}"))?;
        let doc: Doc = serde_json::from_slice(&rest[..size]).with_context(|| format!("review {n}'s {FILE}"))?;
        rest = &rest[size + 1..];
        v.push((n, sha, doc));
    }
    v.sort_by_key(|(n, ..)| *n);
    Ok(v)
}

/// Every reviewed commit's requests and verdicts, in the order given (review by review, then each
/// review's own order), from the review refs; none until the repo's notes have been copied there.
pub fn by_commit(repo: &Path) -> Result<Option<std::collections::HashMap<String, Vec<Review>>>> {
    if crate::git::resolve(repo, MIGRATED)?.is_none() {
        return Ok(None);
    }
    let mut m: std::collections::HashMap<String, Vec<Review>> = Default::default();
    for (_, _, d) in list(repo)? {
        for r in d.verdicts {
            m.entry(r.sha.clone()).or_default().push(r);
        }
    }
    Ok(Some(m))
}

/// One commit's requests and verdicts from the review refs, as `by_commit`.
pub fn for_commit(repo: &Path, sha: &str) -> Result<Option<Vec<Review>>> {
    Ok(by_commit(repo)?.map(|mut m| m.remove(sha).unwrap_or_default()))
}

/// A commit of the review `doc` after the event `msg`, on `prev`, with `code` (a commit the event
/// is about, if the repo has it) as its second parent; dated `at`, by `actor`.
fn commit(repo: &Path, prev: Option<&str>, code: Option<&str>, doc: &Doc, msg: &str, actor: &str, at: &str) -> Result<String> {
    let mut c = git(repo);
    c.args(["hash-object", "-w", "--stdin"]);
    let blob = with_stdin(c, serde_json::to_string_pretty(doc)?.as_bytes())?;
    let mut c = git(repo);
    c.arg("mktree");
    let tree = with_stdin(c, format!("100644 blob {blob}\t{FILE}\n").as_bytes())?;
    let code = code.filter(|s| has_commit(repo, s));
    // A review's first parent is always its previous event: a new review starts from a root commit
    // of its own, so `--first-parent` never walks into the code's history.
    let prev = match (prev, code) {
        (None, Some(_)) => {
            let mut c = git(repo);
            c.arg("mktree");
            let empty = with_stdin(c, b"")?;
            Some(raw_commit(repo, &empty, &[], "review opened", actor, at)?)
        }
        (p, _) => p.map(str::to_string),
    };
    let parents: Vec<&str> = prev.iter().map(String::as_str).chain(code).collect();
    raw_commit(repo, &tree, &parents, msg, actor, at)
}

fn raw_commit(repo: &Path, tree: &str, parents: &[&str], msg: &str, actor: &str, at: &str) -> Result<String> {
    let mut c = git(repo);
    c.args(["commit-tree", tree, "-m", msg]);
    for p in parents {
        c.args(["-p", p]);
    }
    let email = format!("{actor}@microforge");
    c.env("GIT_AUTHOR_NAME", actor).env("GIT_AUTHOR_EMAIL", &email).env("GIT_AUTHOR_DATE", at);
    c.env("GIT_COMMITTER_NAME", "microforge").env("GIT_COMMITTER_EMAIL", "microforge@microforge").env("GIT_COMMITTER_DATE", at);
    run(c)
}

fn has_commit(repo: &Path, sha: &str) -> bool {
    git(repo).args(["cat-file", "-e", &format!("{sha}^{{commit}}")]).output().is_ok_and(|o| o.status.success())
}

fn message(r: &Review) -> Result<String> {
    Ok(format!("{} {}\n\n{}", r.verdict, &r.sha[..12.min(r.sha.len())], serde_json::to_string(r)?))
}

/// Records a verdict or review request on `branch`'s open review, opening one if it has none.
/// A no-op until the repo's notes have been migrated (the migration copies them, this one with
/// them). The caller holds the forge's write lock, as for the note it writes beside it.
pub fn record(repo: &Path, branch: &str, r: &Review) -> Result<()> {
    if crate::git::resolve(repo, MIGRATED)?.is_none() {
        return Ok(());
    }
    let all = list(repo)?;
    let open = all.iter().rev().find(|(_, _, d)| d.closed.is_none() && d.branch.as_deref() == Some(branch));
    let (n, prev, mut doc) = match open {
        Some((n, sha, d)) => (*n, Some(sha.clone()), d.clone()),
        None => (all.last().map_or(1, |(n, ..)| n + 1), None, Doc { branch: Some(branch.into()), commit: None, opened: r.at.clone(), closed: None, verdicts: vec![] }),
    };
    doc.verdicts.push(r.clone());
    let new = commit(repo, prev.as_deref(), Some(&r.sha), &doc, &message(r)?, &r.actor, &r.at)?;
    crate::git::update_ref(repo, &format!("{REVIEWS}{n}"), &new, prev.as_deref().unwrap_or(""), "mf review")?;
    Ok(())
}

/// Closes `branch`'s open review: it merged as `landed`. The branch's next review event opens a
/// new review. A no-op with no open review, or before the migration.
pub fn close(repo: &Path, branch: &str, landed: &str, actor: &str) -> Result<()> {
    if crate::git::resolve(repo, MIGRATED)?.is_none() {
        return Ok(());
    }
    let Some((n, prev, mut doc)) = list(repo)?.into_iter().rev().find(|(_, _, d)| d.closed.is_none() && d.branch.as_deref() == Some(branch)) else { return Ok(()) };
    doc.closed = Some(landed.into());
    let at = crate::forge::now();
    let new = commit(repo, Some(&prev), Some(landed), &doc, &format!("merged {}\n\n{{\"merged\":\"{landed}\"}}", &landed[..12.min(landed.len())]), actor, &at)?;
    crate::git::update_ref(repo, &format!("{REVIEWS}{n}"), &new, &prev, "mf review: merged")?;
    Ok(())
}

/// The branch a reviewed commit was reviewed on, for the migration: its CI note's branch (a review
/// request needs green CI on the commit), or, where main's run has since replaced that note, the
/// audit log's review event for the commit.
fn branch_of(repo: &Path, sha: &str, audit: &std::collections::HashMap<String, String>) -> Option<String> {
    let ci = crate::git::note_show(repo, crate::forge::CI_NOTES, sha).ok().flatten();
    let from_ci = ci.and_then(|n| serde_json::from_str::<serde_json::Value>(&n).ok()).and_then(|v| v["ref"].as_str().map(str::to_string)).filter(|r| r.starts_with("refs/heads/") && r != MAIN);
    from_ci.or_else(|| audit.get(sha).cloned())
}

/// Copies `repo`'s `refs/notes/review` into review refs, once: one review per branch (or per
/// commit, where no branch is known), its verdicts in the order they were given. Builds every
/// commit first, then creates every ref and the marker in one transaction, so a kill part-way
/// leaves nothing and a second run does nothing. The notes are left as they are.
pub fn migrate(repo: &Path) -> Result<usize> {
    if crate::git::resolve(repo, MIGRATED)?.is_some() {
        return Ok(0);
    }
    let mut c = git(repo);
    c.args(["notes", &format!("--ref={}", crate::forge::REVIEW_NOTES), "list"]);
    let noted: Vec<String> = run(c).unwrap_or_default().lines().filter_map(|l| l.split_whitespace().nth(1).map(str::to_string)).collect();
    // The audit log's review events: commit -> branch.
    let mut audit = std::collections::HashMap::new();
    if let Ok((log, _)) = crate::audit::read(repo) {
        for l in log.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(l) else { continue };
            if v["event"] == "review" {
                if let (Some(s), Some(r)) = (v["sha"].as_str(), v["ref"].as_str()) {
                    audit.entry(s.to_string()).or_insert_with(|| r.to_string());
                }
            }
        }
    }
    // Group each commit's verdicts by branch, keeping each note's own order.
    let mut groups: Vec<(Option<String>, Option<String>, Vec<Review>)> = vec![];
    for sha in &noted {
        let Some(body) = crate::git::note_show(repo, crate::forge::REVIEW_NOTES, sha)? else { continue };
        let rs: Vec<Review> = serde_json::from_str(&body).with_context(|| format!("review note on {sha}"))?;
        match branch_of(repo, sha, &audit) {
            Some(b) => match groups.iter_mut().find(|(gb, ..)| gb.as_deref() == Some(b.as_str())) {
                Some(g) => g.2.extend(rs),
                None => groups.push((Some(b), None, rs)),
            },
            None => groups.push((None, Some(sha.clone()), rs)),
        }
    }
    let main = crate::git::resolve(repo, MAIN)?;
    let mut tx = String::new();
    for (i, (branch, commit_of, mut rs)) in groups.into_iter().enumerate() {
        // In the order given: by time, a note's own order kept where times are equal.
        rs.sort_by(|a, b| a.at.cmp(&b.at));
        let tip = match &branch {
            Some(b) => crate::git::resolve(repo, b)?,
            None => None,
        };
        let merged = |s: &str| main.as_deref().is_some_and(|m| crate::git::is_ancestor(repo, s, m).unwrap_or(false));
        let closed = match (&branch, &tip) {
            (None, _) => Some(commit_of.clone().unwrap_or_default()),
            (Some(_), None) => Some("gone".to_string()),
            (Some(_), Some(t)) if merged(t) => Some(t.clone()),
            _ => None,
        };
        let mut doc = Doc { branch: branch.clone(), commit: commit_of.clone(), opened: rs.first().map(|r| r.at.clone()).unwrap_or_default(), closed: None, verdicts: vec![] };
        let mut prev: Option<String> = None;
        let last = rs.len();
        for (k, r) in rs.into_iter().enumerate() {
            doc.verdicts.push(r.clone());
            if k + 1 == last {
                doc.closed = closed.clone();
            }
            prev = Some(commit(repo, prev.as_deref(), Some(&r.sha), &doc, &message(&r)?, &r.actor, &r.at)?);
        }
        if let Some(p) = prev {
            tx.push_str(&format!("create {REVIEWS}{} {p}\n", i + 1));
        }
    }
    let n = tx.lines().count();
    // The marker is a commit of its own (an empty repo has nothing else to point at).
    let mut c = git(repo);
    c.arg("mktree");
    let empty = with_stdin(c, b"")?;
    let mark = raw_commit(repo, &empty, &[], &format!("review notes copied into {n} review ref(s)"), "microforge", &crate::forge::now())?;
    tx.push_str(&format!("create {MIGRATED} {mark}\n"));
    let mut c = git(repo);
    c.args(["update-ref", "--stdin"]);
    with_stdin(c, tx.as_bytes())?;
    Ok(n)
}

/// Migrates every repo's review notes, under the write lock (so no verdict lands between reading
/// the notes and creating the refs). Logged; a repo that fails is tried again on the next start.
pub fn migrate_all(forge: &Forge) {
    let _g = forge.write.lock().unwrap();
    for name in forge.repo_list().unwrap_or_default() {
        let Ok(repo) = forge.repo(&name) else { continue };
        match migrate(&repo) {
            Ok(0) => {}
            Ok(n) => eprintln!("mf: {name}: review notes copied into {n} review ref(s) under {REVIEWS}"),
            Err(e) => eprintln!("mf: {name}: copying review notes into review refs: {e:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testfx::{Fx, fx};

    /// A branch from main with green CI on its head, as a review request needs.
    fn green(f: &Fx, branch: &str, file: &str) -> String {
        let sha = f.commit(branch, Some("main"), file);
        f.note_on(&sha, &format!("refs/heads/{branch}"), "pass", 1, "2026-12-09T09:00:00Z");
        sha
    }

    /// The notes as they are, whatever the store holds.
    fn notes(f: &Fx, sha: &str) -> Vec<Review> {
        crate::git::note_show(&f.bare, crate::forge::REVIEW_NOTES, sha).unwrap().map(|n| serde_json::from_str(&n).unwrap()).unwrap_or_default()
    }

    /// A repo as it was before review refs: no marker, reviews only as notes.
    fn old_repo(f: &Fx) {
        let mut c = git(&f.bare);
        c.args(["update-ref", "-d", MIGRATED]);
        run(c).unwrap();
    }

    #[test]
    fn the_migration_copies_each_branchs_verdicts_in_order_once_and_leaves_the_notes() {
        let f = fx();
        old_repo(&f);
        let a = green(&f, "agent/a", "a");
        let b = green(&f, "agent/b", "b");
        f.forge.request_review(&f.owner, "r", "agent/a").unwrap();
        f.forge.review(&f.owner, "r", "agent/a", "changes", Some("1. rename it".into())).unwrap();
        f.forge.request_review(&f.owner, "r", "agent/a").unwrap();
        f.forge.review(&f.owner, "r", "agent/a", "approve", None).unwrap();
        f.forge.review(&f.owner, "r", "agent/b", "approve", None).unwrap();
        assert!(list(&f.bare).unwrap().is_empty(), "nothing is recorded on review refs before the migration");
        let notes_before = crate::git::resolve(&f.bare, crate::forge::REVIEW_NOTES).unwrap();

        assert_eq!(migrate(&f.bare).unwrap(), 2);
        let all = list(&f.bare).unwrap();
        let of = |b: &str| all.iter().find(|(_, _, d)| d.branch.as_deref() == Some(b)).unwrap().2.clone();
        assert_eq!(of("refs/heads/agent/a").verdicts, notes(&f, &a), "same verdicts, same order: verdict_since_request depends on it");
        assert_eq!(of("refs/heads/agent/b").verdicts, notes(&f, &b));
        assert!(of("refs/heads/agent/a").closed.is_none(), "an unmerged branch's review stays open");
        // History: one commit per verdict, each with the reviewed commit as its second parent.
        let head = &all.iter().find(|(_, _, d)| d.branch.as_deref() == Some("refs/heads/agent/a")).unwrap().1;
        let mut c = git(&f.bare);
        c.args(["rev-list", "--first-parent", "--count", head]);
        assert_eq!(run(c).unwrap(), "5", "the review's own root, then one commit per verdict");
        let mut c = git(&f.bare);
        c.args(["rev-parse", &format!("{head}^2")]);
        assert_eq!(run(c).unwrap(), a);

        // Once: a second run copies nothing and moves nothing; the notes are as they were.
        assert_eq!(migrate(&f.bare).unwrap(), 0);
        assert_eq!(list(&f.bare).unwrap(), all);
        assert_eq!(crate::git::resolve(&f.bare, crate::forge::REVIEW_NOTES).unwrap(), notes_before);
    }

    #[test]
    fn after_the_migration_verdicts_go_to_both_and_a_merge_closes_the_branchs_review() {
        let f = fx();
        assert!(crate::git::resolve(&f.bare, MIGRATED).unwrap().is_some(), "a new repo starts on review refs");
        assert_eq!(migrate(&f.bare).unwrap(), 0);
        let a = green(&f, "agent/a", "a");
        f.forge.request_review(&f.owner, "r", "agent/a").unwrap();
        f.forge.review(&f.owner, "r", "agent/a", "approve", None).unwrap();
        let all = list(&f.bare).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].2.verdicts, notes(&f, &a), "written to both");
        f.forge.merge(&f.owner, "r", "agent/a").unwrap();
        assert_eq!(list(&f.bare).unwrap()[0].2.closed.as_deref(), Some(a.as_str()), "closed by its merge, naming what landed");
        // The name comes back for new work: its review is a new one.
        let a2 = f.commit("agent/a", Some("main"), "a2");
        f.note_on(&a2, "refs/heads/agent/a", "pass", 2, "2026-12-09T10:00:00Z");
        f.forge.request_review(&f.owner, "r", "agent/a").unwrap();
        let all = list(&f.bare).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!((all[1].0, all[1].2.verdicts.len(), all[1].2.closed.is_none()), (2, 1, true));
    }

    #[test]
    fn a_reviewed_commit_with_no_known_branch_is_its_own_closed_review() {
        // Four approvals of 2026-11-27 were given on main before anything named their branch.
        let f = fx();
        old_repo(&f);
        let sha = crate::git::resolve(&f.bare, MAIN).unwrap().unwrap();
        f.note_on(&sha, MAIN, "pass", 1, "2026-11-27T23:12:05Z");
        let r = Review { verdict: "approve".into(), actor: "alex".into(), role: crate::config::Role::Owner, on_behalf_of: None, sha: sha.clone(), at: "2026-11-27T23:12:05Z".into(), comments: Some("Reviewed.".into()) };
        crate::git::note_write(&f.bare, crate::forge::REVIEW_NOTES, &sha, &serde_json::to_string(&vec![r.clone()]).unwrap()).unwrap();
        assert_eq!(migrate(&f.bare).unwrap(), 1);
        let d = list(&f.bare).unwrap().remove(0).2;
        assert_eq!((d.branch, d.commit.as_deref(), d.closed.as_deref(), d.verdicts), (None, Some(sha.as_str()), Some(sha.as_str()), vec![r]));
    }

    #[test]
    fn a_branch_found_only_in_the_audit_log_is_still_its_reviews_branch() {
        // Main's run replaces a merged commit's CI note, so the note no longer names the branch.
        let f = fx();
        old_repo(&f);
        let a = green(&f, "agent/a", "a");
        f.forge.request_review(&f.owner, "r", "agent/a").unwrap();
        f.note_on(&a, MAIN, "pass", 9, "2026-12-09T11:00:00Z");
        assert_eq!(migrate(&f.bare).unwrap(), 1);
        assert_eq!(list(&f.bare).unwrap()[0].2.branch.as_deref(), Some("refs/heads/agent/a"));
    }
}

/// Runs the migration on a copy of a real repo (MF_REVIEW_MIGRATE_REPO, a `git clone --mirror`),
/// twice, and checks every migrated verdict list against its notes. Not part of the suite: run by
/// hand before a deploy, `cargo test --bin mf migrates_a_real_repo -- --ignored --nocapture`.
#[cfg(test)]
mod real {
    use super::*;

    #[test]
    #[ignore]
    fn migrates_a_real_repo() {
        let Ok(dir) = std::env::var("MF_REVIEW_MIGRATE_REPO") else { return };
        let repo = Path::new(&dir);
        let t0 = std::time::Instant::now();
        let n = migrate(repo).unwrap();
        println!("{dir}: {n} review(s) in {:?}", t0.elapsed());
        assert_eq!(migrate(repo).unwrap(), 0, "once");
        let all = list(repo).unwrap();
        let mut c = git(repo);
        c.args(["notes", &format!("--ref={}", crate::forge::REVIEW_NOTES), "list"]);
        let mut checked = 0;
        for l in run(c).unwrap().lines() {
            let sha = l.split_whitespace().nth(1).unwrap();
            let want: Vec<Review> = serde_json::from_str(&crate::git::note_show(repo, crate::forge::REVIEW_NOTES, sha).unwrap().unwrap()).unwrap();
            let got: Vec<Review> = all.iter().flat_map(|(_, _, d)| d.verdicts.iter().filter(|r| r.sha == sha).cloned()).collect();
            assert_eq!(got, want, "{sha}");
            checked += 1;
        }
        let open = all.iter().filter(|(_, _, d)| d.closed.is_none()).count();
        let orphan = all.iter().filter(|(_, _, d)| d.branch.is_none()).count();
        println!("{dir}: {checked} reviewed commit(s) match their notes; {} reviews, {open} open, {orphan} with no branch", all.len());
        // What the queue page pays: every review at once, against the notes' batched read.
        let t = std::time::Instant::now();
        let m = by_commit(repo).unwrap().unwrap();
        let refs_took = t.elapsed();
        let shas: Vec<String> = m.keys().cloned().collect();
        let t = std::time::Instant::now();
        let n = crate::git::notes_for(repo, crate::forge::REVIEW_NOTES, &shas).unwrap();
        println!("{dir}: all reviews from review refs {refs_took:?}, from notes {:?} ({} commits)", t.elapsed(), n.len());
    }
}
