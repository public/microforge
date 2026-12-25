//! Archived branches (mf-dlf.6): a branch mf lands is moved out of `refs/heads/` to
//! `refs/mf/merged/<name>/<sha12>`, so fetches and listings show only live work. The sha in the
//! name keeps a reused branch name from colliding, and nothing reads this namespace for CI, the
//! queue or the page. Restore is plain git: `git push origin refs/mf/merged/<name>/<sha12>:refs/heads/<name>`.
//!
//! A branch is moved only when it still points at the commit that landed, compare-and-swap through
//! the `Refs` seam (mf-01i.1); one pushed since is left alone. `mf archive` (and the maintenance
//! pass) archives only branches mf's own audit says landed, at that landed head.

use crate::base::MAIN;
use crate::config::{Principal, Role, Root};
use crate::git;
use crate::refs::{BareRefs, Refs};
use anyhow::{Context, Result};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The namespace archived merged branches live under.
pub const PREFIX: &str = "refs/mf/merged/";

/// Where `full_ref` (a `refs/heads/...` branch) is archived after landing at `sha`.
pub fn archive_ref(full_ref: &str, sha: &str) -> Option<String> {
    let name = full_ref.strip_prefix("refs/heads/")?;
    if name.is_empty() || full_ref == MAIN || sha.len() < 12 {
        return None;
    }
    Some(format!("{PREFIX}{name}/{}", &sha[..12]))
}

/// Move `full_ref` to its archived ref if it still points at `sha`, compare-and-swap through
/// `refs`. Returns the archived ref, or None when the branch has moved or gone. A branch pushed to
/// since is left alone and no archive ref is kept.
pub fn archive_landed(refs: &dyn Refs, full_ref: &str, sha: &str) -> Result<Option<String>> {
    let Some(archive) = archive_ref(full_ref, sha) else { return Ok(None) };
    if refs.resolve(full_ref)?.as_deref() != Some(sha) {
        return Ok(None);
    }
    let created = match refs.resolve(&archive)? {
        None => {
            refs.swap(&archive, Some(sha), Some(git::ZERO), "mf merge: archive the merged branch")?;
            true
        }
        Some(existing) if existing != sha => {
            anyhow::bail!("{archive} already points at {}, not {}", &existing[..existing.len().min(12)], &sha[..sha.len().min(12)]);
        }
        Some(_) => false,
    };
    match refs.swap(full_ref, None, Some(sha), "mf merge: remove the merged branch") {
        Ok(()) => Ok(Some(archive)),
        Err(e) => {
            if created {
                let _ = refs.swap(&archive, None, Some(sha), "mf merge: undo archive of a branch that moved");
            }
            if refs.resolve(full_ref)?.as_deref() != Some(sha) {
                // The branch moved between our check and the delete: leave it where the push put it.
                Ok(None)
            } else {
                Err(e).with_context(|| format!("archiving {full_ref} at {}", &sha[..12.min(sha.len())]))
            }
        }
    }
}

/// The head a merged branch landed at, from its latest audit merge whose archive ref still
/// exists. Read-only review commands use it so a merged branch's closed review stays readable
/// after the branch is archived (CI, the queue and the page never read archived refs).
///
/// A merge archives the branch before it writes its audit line (mf-27p1): an archive ref of the
/// branch that no audit merge names yet is that merge in flight, and is its head when it is the
/// only one, so the branch never reads as gone in between (which ended `mf wait`).
pub fn archived_head(repo: &Path, full_ref: &str) -> Result<Option<String>> {
    let text = crate::audit_map::read_saying(repo, "archive")?.text;
    let mut found = None;
    let mut named = BTreeSet::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if v["event"] != "merge" || v["ref"].as_str() != Some(full_ref) {
            continue;
        }
        let Some(sha) = v["sha"].as_str() else { continue };
        let Some(archive) = archive_ref(full_ref, sha) else { continue };
        named.insert(archive.clone());
        if git::resolve(repo, &archive)?.as_deref() == Some(sha) {
            found = Some(sha.to_string());
        }
    }
    if found.is_none()
        && let Some(name) = full_ref.strip_prefix("refs/heads/")
    {
        let dir = format!("{PREFIX}{name}/");
        let mut in_flight = git::refs(repo)?.into_iter().filter(|(r, _)| r.strip_prefix(&dir).is_some_and(|s| !s.contains('/')) && !named.contains(r));
        if let (Some((_, sha)), None) = (in_flight.next(), in_flight.next()) {
            found = Some(sha);
        }
    }
    Ok(found)
}

/// Every branch ref mf's audit log records as landed, with the commits that landed it.
fn recorded_merges(repo: &Path) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let Ok(crate::audit_map::Log { text, .. }) = crate::audit_map::read_saying(repo, "archive") else { return out };
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if v["event"] != "merge" {
            continue;
        }
        let (Some(full), Some(sha)) = (v["ref"].as_str(), v["sha"].as_str()) else { continue };
        if full.starts_with("refs/heads/") && full != MAIN {
            out.entry(full.to_string()).or_default().insert(sha.to_string());
        }
    }
    out
}

/// The one-time pass: archive every branch still in `refs/heads/` that mf's audit records say
/// landed, at the head that landed. Branches never recorded as merged, or pushed to since, stay.
pub fn archive_recorded(root: &Root) -> Result<Vec<(String, String, String)>> {
    let mut out = vec![];
    let mf = Principal { user: "mf".into(), role: Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
    let rd = std::fs::read_dir(root.repos_dir()).with_context(|| format!("reading {}", root.repos_dir().display()))?;
    let mut repos: Vec<_> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "git") && !p.file_name().unwrap().to_string_lossy().starts_with('.')).collect();
    repos.sort();
    for repo in repos {
        let name = repo.file_stem().unwrap().to_string_lossy().to_string();
        let recorded = recorded_merges(&repo);
        if recorded.is_empty() {
            continue;
        }
        let refs = BareRefs::new(&repo);
        for (full, head) in git::branches(&repo)? {
            if !recorded.get(&full).is_some_and(|shas| shas.contains(&head)) {
                continue;
            }
            if let Some(archived) = archive_landed(&refs, &full, &head)? {
                crate::audit::append(&repo, &mf, "archive", json!({ "ref": full, "sha": head, "archived": archived }))?;
                out.push((name.clone(), full, archived));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refs::testing::MemoryRefs;

    #[test]
    fn a_landed_branch_moves_to_its_archived_ref_only_while_it_still_points_at_the_landed_head() {
        let sha = "1111111111111111111111111111111111111111";
        let moved = "2222222222222222222222222222222222222222";
        let refs = MemoryRefs::new();
        refs.put("refs/heads/agent/mf-1-a", sha);
        let archived = archive_landed(&refs, "refs/heads/agent/mf-1-a", sha).unwrap().unwrap();
        assert_eq!(archived, "refs/mf/merged/agent/mf-1-a/111111111111");
        assert_eq!(refs.get("refs/heads/agent/mf-1-a"), None);
        assert_eq!(refs.get(&archived).as_deref(), Some(sha));

        // Pushed to since the recorded landing: never touched, and no archive ref is made.
        let refs = MemoryRefs::new();
        refs.put("refs/heads/agent/mf-2-b", moved);
        assert_eq!(archive_landed(&refs, "refs/heads/agent/mf-2-b", sha).unwrap(), None);
        assert_eq!(refs.get("refs/heads/agent/mf-2-b").as_deref(), Some(moved));
        assert_eq!(refs.get("refs/mf/merged/agent/mf-2-b/111111111111"), None);
        // Main is never archived.
        let refs = MemoryRefs::new();
        refs.put("refs/heads/main", sha);
        assert_eq!(archive_landed(&refs, "refs/heads/main", sha).unwrap(), None);
        assert_eq!(refs.get("refs/heads/main").as_deref(), Some(sha));
    }

    #[test]
    fn a_forge_merge_archives_the_branch_and_records_it_in_the_merge_outcome() {
        let f = crate::testfx::fx();
        let sha = f.commit("agent/mf-1-a", Some("main"), "a");
        f.note_on(&sha, "refs/heads/agent/mf-1-a", "pass", 1, "2026-12-15T10:00:00Z");
        let _ = f.forge.merge(&f.owner, "r", "agent/mf-1-a").unwrap();
        let archive = format!("refs/mf/merged/agent/mf-1-a/{}", &sha[..12]);
        let (log, _) = crate::audit::read(&f.bare).unwrap();
        let merge: serde_json::Value = serde_json::from_str(log.lines().find(|l| l.contains("\"event\":\"merge\"")).unwrap()).unwrap();
        assert_eq!(merge["archived"], archive.as_str(), "{merge}");
        assert_eq!(git::resolve(&f.bare, "refs/heads/agent/mf-1-a").unwrap(), None);
        assert_eq!(git::resolve(&f.bare, &archive).unwrap().as_deref(), Some(sha.as_str()));
        // The branch's outcome carries the same archived ref (and the branch can still be looked up).
        let o = f.forge.outcome("r", Some("agent/mf-1-a"), None).unwrap();
        assert_eq!(o["branches"][0]["merges"][0]["archived"], archive.as_str(), "{o}");
        // Read-only status (what mf wait and watch ask) still answers for the merged branch.
        let st = f.forge.status("r", "agent/mf-1-a").unwrap();
        assert_eq!((st["merged"].as_bool(), st["reasons"][0].as_str()), (Some(true), Some("already merged into main")), "{st}");
    }

    /// BareRefs that, the moment a merge deletes the branch, reads the branch as `mf wait` does.
    struct ReadOnDelete<'a> {
        inner: BareRefs,
        forge: &'a crate::forge::Forge,
        seen: std::sync::Mutex<Vec<String>>,
    }

    impl Refs for ReadOnDelete<'_> {
        fn capabilities() -> crate::adapters::Capabilities {
            BareRefs::capabilities()
        }
        fn resolve(&self, full_ref: &str) -> Result<Option<String>> {
            self.inner.resolve(full_ref)
        }
        fn swap(&self, full_ref: &str, new: Option<&str>, old: Option<&str>, msg: &str) -> Result<()> {
            self.inner.swap(full_ref, new, old, msg)?;
            if new.is_none() && full_ref.starts_with("refs/heads/") {
                let branch = full_ref.strip_prefix("refs/heads/").unwrap();
                let mut seen = self.seen.lock().unwrap();
                seen.push(match self.forge.status("r", branch) {
                    Ok(st) => format!("status merged={}", st["merged"]),
                    Err(e) => format!("status failed: {e}"),
                });
                seen.push(match self.forge.review_show("r", branch) {
                    Ok(_) => "review ok".to_string(),
                    Err(e) => format!("review failed: {e}"),
                });
            }
            Ok(())
        }
        fn sync(&self) -> Result<()> {
            self.inner.sync()
        }
    }

    #[test]
    fn a_merged_branch_reads_as_merged_from_the_moment_it_is_archived() {
        // mf-27p1: CI run 8500's merge waiter (mf wait) ended with an error and no output. A merge
        // moved the branch out of refs/heads/ before it wrote the audit line that finds its
        // archive, so a status or review read in between answered 404 "no branch", which ends a
        // waiter at once.
        let f = crate::testfx::fx();
        let sha = f.commit("agent/mf-1-a", Some("main"), "a");
        f.note_on(&sha, "refs/heads/agent/mf-1-a", "pass", 1, "2026-12-15T10:00:00Z");
        let refs = ReadOnDelete { inner: BareRefs::new(&f.bare), forge: &f.forge, seen: Default::default() };
        let approvals = crate::approvals::MfApprovals::new(&f.forge.root);
        let changes = crate::change_requests::MfChangeRequests::new(&f.forge.root, "r", &f.bare);
        f.forge.merge_with(&f.owner, "r", "agent/mf-1-a", &approvals, &changes, &refs, None).unwrap();
        assert_eq!(*refs.seen.lock().unwrap(), vec!["status merged=true".to_string(), "review ok".to_string()]);
    }

    fn sh(d: &Path, args: &[&str]) -> String {
        let o = std::process::Command::new("git")
            .current_dir(d)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    #[test]
    fn the_archive_pass_takes_only_branches_audit_says_landed_at_the_head_that_landed() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        let repo = root.repos_dir().join("r.git");
        sh(d.path(), &["init", "-q", "--bare", repo.to_str().unwrap()]);
        let work = d.path().join("w");
        std::fs::create_dir_all(&work).unwrap();
        sh(&work, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join("f"), "one").unwrap();
        sh(&work, &["add", "-A"]);
        sh(&work, &["commit", "-q", "-m", "one"]);
        let landed = sh(&work, &["rev-parse", "HEAD"]);
        std::fs::write(work.join("f"), "two").unwrap();
        sh(&work, &["commit", "-q", "-am", "two"]);
        let unmerged = sh(&work, &["rev-parse", "HEAD"]);
        sh(&work, &["push", "-q", repo.to_str().unwrap(), "main:refs/heads/main"]);

        // The audit records one merge of refs/heads/agent/mf-1-a at `landed`.
        let mf = Principal { user: "alex".into(), role: Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        crate::audit::append(&repo, &mf, "merge", json!({ "ref": "refs/heads/agent/mf-1-a", "sha": landed })).unwrap();
        // A branch still at that landed head is archived.
        sh(&repo, &["update-ref", "refs/heads/agent/mf-1-a", &landed]);
        // A branch with the same recorded name pushed past the landed head stays.
        sh(&repo, &["update-ref", "refs/heads/agent/mf-1-pushed", &landed]);
        crate::audit::append(&repo, &mf, "merge", json!({ "ref": "refs/heads/agent/mf-1-pushed", "sha": landed })).unwrap();
        sh(&repo, &["update-ref", "refs/heads/agent/mf-1-pushed", &unmerged]);
        // A branch nobody recorded as merged stays, even if its head is already on main.
        sh(&repo, &["update-ref", "refs/heads/agent/mf-1-unrecorded", &landed]);
        // A genuinely unmerged branch stays.
        sh(&repo, &["update-ref", "refs/heads/agent/mf-1-unmerged", &unmerged]);

        let done = archive_recorded(&root).unwrap();
        assert_eq!(done.len(), 1, "{done:?}");
        assert_eq!(done[0], ("r".into(), "refs/heads/agent/mf-1-a".into(), format!("refs/mf/merged/agent/mf-1-a/{}", &landed[..12])));
        assert_eq!(git::resolve(&repo, "refs/heads/agent/mf-1-a").unwrap(), None);
        assert_eq!(git::resolve(&repo, &done[0].2).unwrap().as_deref(), Some(landed.as_str()));
        assert_eq!(git::resolve(&repo, "refs/heads/agent/mf-1-pushed").unwrap().as_deref(), Some(unmerged.as_str()));
        assert_eq!(git::resolve(&repo, "refs/heads/agent/mf-1-unrecorded").unwrap().as_deref(), Some(landed.as_str()));
        assert_eq!(git::resolve(&repo, "refs/heads/agent/mf-1-unmerged").unwrap().as_deref(), Some(unmerged.as_str()));
        // The archive event is folded into the merge's outcome for that branch.
        let o = crate::forge::Forge::new(root.clone()).outcome("r", Some("agent/mf-1-a"), None).unwrap();
        assert_eq!(o["branches"][0]["merges"][0]["archived"], done[0].2.as_str(), "{o}");
        // A second run is a no-op.
        assert!(archive_recorded(&root).unwrap().is_empty());
    }
}
