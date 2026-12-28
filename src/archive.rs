//! Archived branches (mf-dlf.6, mf-nrbh): branches leave `refs/heads/` under two namespaces:
//! `refs/mf/merged/<name>/<sha12>` for branches mf landed, and `refs/mf/archived/<name>/<sha12>`
//! for branches archived by hand. Nothing reads either namespace for CI, the queue or the page.
//! Landed branches restore with plain git; manual archives restore with `mf archive --restore`.
//!
//! This file holds the shared archive metadata and the landed-branch pass: a branch moves only
//! while it still points at the commit that landed, compare-and-swap through the `Refs` seam
//! (mf-01i.1); one pushed since is left alone, and `mf archive` (and maintenance) archives only
//! branches mf's own audit says landed, at that landed head. `by_hand.rs` holds manual archive and
//! restore, the `--in-main`/`--replaced` lists and their cleanup.

mod by_hand;
pub use by_hand::*;

#[cfg(test)]
pub(crate) fn test_serial() -> std::sync::MutexGuard<'static, ()> {
    by_hand::test_serial()
}

#[cfg(test)]
pub(crate) fn set_failing_cleanup_step(step: Option<&'static str>) {
    *by_hand::FAIL_CLEANUP_STEP_ALWAYS.lock().unwrap_or_else(|e| e.into_inner()) = step;
}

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
/// The namespace branches archived by hand live under. Landed branches keep `refs/mf/merged/`.
pub const ARCHIVED_PREFIX: &str = "refs/mf/archived/";
/// The longest archive reason kept, in characters.
pub const MAX_REASON: usize = 500;

fn ref_in(prefix: &str, full_ref: &str, sha: &str) -> Option<String> {
    let name = full_ref.strip_prefix("refs/heads/")?;
    if name.is_empty() || full_ref == MAIN || sha.len() < 12 {
        return None;
    }
    Some(format!("{prefix}{name}/{}", &sha[..12]))
}

/// Where `full_ref` (a `refs/heads/...` branch) is archived after landing at `sha`.
pub fn archive_ref(full_ref: &str, sha: &str) -> Option<String> {
    ref_in(PREFIX, full_ref, sha)
}

/// Where a branch archived by hand at `sha` lives.
pub fn archived_ref(full_ref: &str, sha: &str) -> Option<String> {
    ref_in(ARCHIVED_PREFIX, full_ref, sha)
}

/// Trim and check an archive reason: plain single-line text, 1..=MAX_REASON characters.
pub fn clean_reason(why: &str) -> Result<String> {
    let why = why.trim();
    if why.is_empty() {
        anyhow::bail!("archive needs a reason (-m)");
    }
    if why.chars().any(char::is_control) {
        anyhow::bail!("archive reason is plain text without control characters");
    }
    if why.chars().count() > MAX_REASON {
        anyhow::bail!("archive reason is too long ({} characters, at most {MAX_REASON})", why.chars().count());
    }
    Ok(why.to_string())
}

/// What happened to a compare-and-swap archive move, so callers can tell a branch that stayed
/// where it was from one whose fate after a failed delete cannot be read.
pub(super) enum MoveOutcome {
    Moved(String),
    /// The branch moved to another head before the delete: nothing was archived.
    NotMoved,
    /// The delete failed and the branch still stands at the commit; the archive ref was undone
    /// where this call made it, so the branch is enough.
    DeleteFailed(anyhow::Error),
    /// The delete failed and reading whether the branch still stands failed too: the archive ref
    /// was kept (never leave both gone) and the caller must keep its pending cleanup.
    BranchUnreadable(anyhow::Error),
}

/// Move `full_ref` to its archived ref if it still points at `sha`, compare-and-swap through
/// `refs`. Returns the archived ref, or None when the branch has moved or gone. A branch pushed to
/// since is left alone and no archive ref is kept.
pub fn archive_landed(refs: &dyn Refs, full_ref: &str, sha: &str) -> Result<Option<String>> {
    let Some(archive) = archive_ref(full_ref, sha) else { return Ok(None) };
    match move_to(refs, full_ref, sha, &archive, "mf merge")? {
        MoveOutcome::Moved(a) => Ok(Some(a)),
        MoveOutcome::NotMoved => Ok(None),
        MoveOutcome::DeleteFailed(e) | MoveOutcome::BranchUnreadable(e) => Err(e),
    }
}

pub(super) fn archive_branch_detailed(refs: &dyn Refs, full_ref: &str, sha: &str) -> Result<MoveOutcome> {
    let Some(archive) = archived_ref(full_ref, sha) else { return Ok(MoveOutcome::NotMoved) };
    move_to(refs, full_ref, sha, &archive, "mf archive")
}

/// Delete the branch's archive ref after the branch was restored, but never leave neither ref:
/// if the branch is not at `sha` afterwards (a delete raced it, or the archive delete removed
/// the branch by mistake), the archive ref is put back and the restore fails.
fn remove_archive_keeping_branch(refs: &dyn Refs, full_ref: &str, archive: &str, sha: &str, what: &str) -> Result<()> {
    if refs.resolve(full_ref)?.as_deref() != Some(sha) {
        anyhow::bail!("{} is not at {} after restoring; kept {archive}", full_ref.trim_start_matches("refs/heads/"), &sha[..12.min(sha.len())]);
    }
    let removed = refs.swap(archive, None, Some(sha), what);
    let branch = refs.resolve(full_ref);
    let put_back = |why: &str| -> anyhow::Error {
        let back = if refs.resolve(archive).ok().flatten().is_none() {
            refs.swap(archive, Some(sha), Some(git::ZERO), "mf archive: keep the archive after a failed restore")
                .map_err(|e| anyhow::anyhow!("putting {archive} back failed: {e:#}"))
        } else {
            Ok(())
        };
        match back {
            Ok(()) => anyhow::anyhow!("{why}; kept {archive} at {}", &sha[..12.min(sha.len())]),
            Err(e) => anyhow::anyhow!("{why}; {e:#}"),
        }
    };
    match branch {
        Ok(Some(s)) if s == sha => match removed {
            Ok(()) => Ok(()),
            Err(e) => {
                // The swap may have done the delete before reporting an error; a gone archive
                // with the branch standing at the commit is a finished restore.
                if refs.resolve(archive)?.is_none() {
                    Ok(())
                } else {
                    Err(e).with_context(|| format!("removing archive {archive}"))
                }
            }
        },
        Ok(_) => Err(put_back(&format!("restoring {} did not leave the branch at {}", full_ref.trim_start_matches("refs/heads/"), &sha[..12.min(sha.len())]))),
        Err(e) => Err(put_back(&format!("reading {} after restoring failed: {e:#}", full_ref.trim_start_matches("refs/heads/")))),
    }
}

pub(super) fn move_to(refs: &dyn Refs, full_ref: &str, sha: &str, archive: &str, what: &str) -> Result<MoveOutcome> {
    if refs.resolve(full_ref)?.as_deref() != Some(sha) {
        return Ok(MoveOutcome::NotMoved);
    }
    let created = match refs.resolve(archive)? {
        None => {
            refs.swap(archive, Some(sha), Some(git::ZERO), &format!("{what}: archive the branch"))?;
            true
        }
        Some(existing) if existing != sha => {
            anyhow::bail!("{archive} already points at {}, not {}", &existing[..existing.len().min(12)], &sha[..sha.len().min(12)]);
        }
        Some(_) => false,
    };
    match refs.swap(full_ref, None, Some(sha), &format!("{what}: remove the archived branch")) {
        Ok(()) => Ok(MoveOutcome::Moved(archive.to_string())),
        Err(e) => match refs.resolve(full_ref) {
            Ok(None) => {
                // The delete happened even though its command reported a failure: the branch is
                // gone, the archive ref is the only ref left, so finish as a success.
                Ok(MoveOutcome::Moved(archive.to_string()))
            }
            Ok(Some(cur)) if cur == sha => {
                // The branch still stands at this commit: undo a ref this call created. If it
                // was a pre-existing archive ref, it stays as it was.
                let undo = if created {
                    refs.swap(archive, None, Some(sha), &format!("{what}: undo archive of a branch that stayed")).err()
                } else {
                    None
                };
                match undo {
                    Some(u) => Ok(MoveOutcome::DeleteFailed(anyhow::anyhow!("{e:#}; undoing {archive} failed: {u:#}"))),
                    None => Ok(MoveOutcome::DeleteFailed(e)),
                }
            }
            Ok(Some(_)) => {
                // The branch moved between our check and the delete: leave it where the push put
                // it and undo the archive ref made for the old commit.
                if created
                    && let Err(undo) = refs.swap(archive, None, Some(sha), &format!("{what}: undo archive of a branch that moved"))
                {
                    eprintln!("mf: {what}: undoing {archive} after the branch moved failed: {undo:#}");
                }
                Ok(MoveOutcome::NotMoved)
            }
            Err(read_err) => Ok(MoveOutcome::BranchUnreadable(anyhow::anyhow!(
                "removing {} failed ({e:#}) and reading whether it still exists failed ({read_err:#}); kept the archive ref {archive}",
                full_ref.trim_start_matches("refs/heads/")
            ))),
        },
    }
}

/// One archived version of a branch, as the refs and audit log tell it.
#[derive(Debug, Clone, PartialEq)]
pub struct ArchivedVersion {
    pub sha: String,
    pub archive_ref: String,
    /// A branch archived by hand (`refs/mf/archived/`) rather than by landing (`refs/mf/merged/`).
    pub manual: bool,
    pub by: Option<String>,
    pub role: Option<String>,
    pub on_behalf_of: Option<String>,
    pub at: Option<String>,
    pub why: Option<String>,
    pub seq: u64,
}

/// What is archived for one branch name: the newest version and every version still kept.
#[derive(Debug, Clone, PartialEq)]
pub struct Archived {
    pub current: ArchivedVersion,
    pub versions: Vec<ArchivedVersion>,
}

fn audit_archives(repo: &Path, full_ref: &str) -> BTreeMap<String, ArchivedVersion> {
    let mut out = BTreeMap::new();
    let Ok(log) = crate::audit_map::read_saying(repo, "archive") else { return out };
    for line in log.text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        let meta = |manual: bool, archived_ref: &str| {
            let seq = v["seq"].as_u64().unwrap_or(0);
            (
                archived_ref.to_string(),
                ArchivedVersion {
                    sha: v["sha"].as_str().unwrap_or_default().to_string(),
                    archive_ref: archived_ref.to_string(),
                    manual,
                    by: v["actor"].as_str().map(str::to_string),
                    role: v["role"].as_str().map(str::to_string),
                    on_behalf_of: v["on_behalf_of"].as_str().map(str::to_string),
                    at: v["at"].as_str().map(str::to_string),
                    why: v["why"].as_str().map(str::to_string),
                    seq,
                },
            )
        };
        match v["event"].as_str() {
            Some("branch_archived") if v["ref"].as_str() == Some(full_ref) => {
                if let Some(a) = v["archived"].as_str() {
                    out.insert(a.to_string(), meta(true, a).1);
                }
            }
            Some("merge") if v["ref"].as_str() == Some(full_ref) => {
                if let Some(a) = v["archived"].as_str() {
                    out.entry(a.to_string()).or_insert_with(|| meta(false, a).1);
                }
            }
            _ => {}
        }
    }
    out
}

/// Every archived version of `full_ref` still kept by a ref, with what the audit log says of each.
/// Only `refs/mf/archived/` when `manual`; both namespaces otherwise.
fn archived_versions(repo: &Path, full_ref: &str) -> Result<Vec<ArchivedVersion>> {
    let Some(name) = full_ref.strip_prefix("refs/heads/") else { return Ok(vec![]) };
    if name.is_empty() || full_ref == MAIN {
        return Ok(vec![]);
    }
    let dirs = [(ARCHIVED_PREFIX, true), (PREFIX, false)];
    let mut found = vec![];
    for (prefix, manual) in dirs {
        let dir = format!("{prefix}{name}/");
        for (r, sha) in git::refs(repo)? {
            let Some(tag) = r.strip_prefix(&dir) else { continue };
            if tag.is_empty() || tag.contains('/') || tag.len() != 12 || !tag.bytes().all(|b| b.is_ascii_hexdigit()) || !sha.starts_with(&tag.to_ascii_lowercase()) {
                continue;
            }
            found.push((r, sha, manual));
        }
    }
    if found.is_empty() {
        return Ok(vec![]);
    }
    let audit = audit_archives(repo, full_ref);
    let mut out: Vec<ArchivedVersion> = found
        .into_iter()
        .map(|(archive_ref, sha, manual)| match audit.get(&archive_ref).filter(|a| a.sha == sha) {
            Some(a) => a.clone(),
            None => ArchivedVersion { sha, archive_ref, manual, by: None, role: None, on_behalf_of: None, at: None, why: None, seq: 0 },
        })
        .collect();
    out.sort_by(|a, b| a.seq.cmp(&b.seq).then_with(|| a.archive_ref.cmp(&b.archive_ref)));
    Ok(out)
}

/// What is archived for `full_ref`, if any ref is kept. A living branch at the same commit is not
/// reported as archived by callers that read the branch first.
pub fn archived_info(repo: &Path, full_ref: &str) -> Result<Option<Archived>> {
    let versions = archived_versions(repo, full_ref)?;
    Ok(versions.last().cloned().map(|current| Archived { current, versions }))
}

/// The head a merged or archived branch is kept at, from its archive ref. Read-only review
/// commands use it so a closed review stays readable after mf moves the live branch out of
/// `refs/heads/` (CI, the queue and the page never read archived refs).
///
/// A merge archives the branch before it writes its audit line (mf-27p1): an archive ref of the
/// branch that no audit merge names yet is that merge in flight, and is its head when it is the
/// only one, so the branch never reads as gone in between (which ended `mf wait`).
pub fn archived_head(repo: &Path, full_ref: &str) -> Result<Option<String>> {
    Ok(archived_info(repo, full_ref)?.map(|a| a.current.sha))
}

/// How an archived branch is described to people and to `mf status`, `mf outcome` and
/// `mf review show`: who archived it, when, why, and the command that brings it back if it was
/// archived by hand. A landed merge is not restored by this command.
pub fn info_json(a: &Archived, repo_name: &str, branch: &str) -> serde_json::Value {
    fn short(sha: &str) -> &str {
        &sha[..12.min(sha.len())]
    }
    let version_json = |v: &ArchivedVersion| {
        json!({
            "sha": v.sha,
            "ref": v.archive_ref,
            "manual": v.manual,
            "by": v.by,
            "role": v.role,
            "on_behalf_of": v.on_behalf_of,
            "at": v.at,
            "why": v.why,
            "restore": v.manual.then(|| format!("mf -R {repo_name} archive --restore {branch}@{}", short(&v.sha))),
        })
    };
    let c = &a.current;
    let mut out = version_json(c);
    out["versions"] = serde_json::Value::Array(a.versions.iter().map(version_json).collect());
    out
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
    fn a_delete_that_reports_failure_after_removing_the_branch_keeps_the_archive_ref() {
        struct DeleteThenFail<'a> {
            inner: MemoryRefs,
            what: &'a str,
            fail_resolve: bool,
            tried: std::cell::Cell<bool>,
        }
        impl Refs for DeleteThenFail<'_> {
            fn capabilities() -> crate::adapters::Capabilities {
                MemoryRefs::capabilities()
            }
            fn resolve(&self, full_ref: &str) -> Result<Option<String>> {
                if self.fail_resolve && self.tried.get() && full_ref == self.what {
                    anyhow::bail!("git show-ref exited 137");
                }
                self.inner.resolve(full_ref)
            }
            fn swap(&self, full_ref: &str, new: Option<&str>, old: Option<&str>, msg: &str) -> Result<()> {
                let r = self.inner.swap(full_ref, new, old, msg);
                if r.is_ok() && full_ref == self.what && new.is_none() {
                    self.tried.set(true);
                    anyhow::bail!("git update-ref exited 137 after deleting {full_ref}");
                }
                r
            }
            fn sync(&self) -> Result<()> {
                self.inner.sync()
            }
        }
        let sha = "1111111111111111111111111111111111111111";
        let archive = "refs/mf/archived/agent/x/111111111111";
        // Manual archive: the branch is gone, the archive ref is kept, and it finishes as success.
        let refs = DeleteThenFail { inner: MemoryRefs::new(), what: "refs/heads/agent/x", fail_resolve: false, tried: std::cell::Cell::new(false) };
        refs.inner.put("refs/heads/agent/x", sha);
        let got = archive_branch(&refs, "refs/heads/agent/x", sha).expect("success despite delete's exit 137");
        assert_eq!(got.as_deref(), Some(archive));
        assert_eq!(refs.inner.get("refs/heads/agent/x"), None);
        assert_eq!(refs.inner.get(archive).as_deref(), Some(sha), "archive ref kept: never both gone");
        // Landed merge uses the same rule.
        let refs = DeleteThenFail { inner: MemoryRefs::new(), what: "refs/heads/agent/m", fail_resolve: false, tried: std::cell::Cell::new(false) };
        refs.inner.put("refs/heads/agent/m", sha);
        let got = archive_landed(&refs, "refs/heads/agent/m", sha).expect("landed archive succeeds despite delete error");
        assert_eq!(got.as_deref(), Some("refs/mf/merged/agent/m/111111111111"));
        assert_eq!(refs.inner.get("refs/heads/agent/m"), None);
        assert_eq!(refs.inner.get("refs/mf/merged/agent/m/111111111111").as_deref(), Some(sha));
        // If the branch still stands where it was, the archive ref made for it is undone.
        struct KeepAndFail<'a> {
            inner: MemoryRefs,
            what: &'a str,
        }
        impl Refs for KeepAndFail<'_> {
            fn capabilities() -> crate::adapters::Capabilities {
                MemoryRefs::capabilities()
            }
            fn resolve(&self, full_ref: &str) -> Result<Option<String>> {
                self.inner.resolve(full_ref)
            }
            fn swap(&self, full_ref: &str, new: Option<&str>, old: Option<&str>, msg: &str) -> Result<()> {
                if full_ref == self.what && new.is_none() {
                    anyhow::bail!("git update-ref failed");
                }
                self.inner.swap(full_ref, new, old, msg)
            }
            fn sync(&self) -> Result<()> {
                self.inner.sync()
            }
        }
        let refs = KeepAndFail { inner: MemoryRefs::new(), what: "refs/heads/agent/y" };
        refs.inner.put("refs/heads/agent/y", sha);
        assert!(archive_branch(&refs, "refs/heads/agent/y", sha).is_err());
        assert_eq!(refs.inner.get("refs/heads/agent/y").as_deref(), Some(sha));
        assert_eq!(refs.inner.get("refs/mf/archived/agent/y/111111111111"), None, "undo made ref cleaned up");
        // If whether the branch stands cannot be read, keep the archive ref (never both gone).
        let refs = DeleteThenFail { inner: MemoryRefs::new(), what: "refs/heads/agent/z", fail_resolve: true, tried: std::cell::Cell::new(false) };
        refs.inner.put("refs/heads/agent/z", sha);
        // The delete fails through the wrapper after removing it, then resolve fails too; keep archive.
        let got = archive_branch(&refs, "refs/heads/agent/z", sha);
        assert!(got.is_err(), "unreadable branch reports the failure: {got:?}");
        assert_eq!(refs.inner.get("refs/mf/archived/agent/z/111111111111").as_deref(), Some(sha), "archive ref kept when the branch cannot be read");
    }

    #[test]
    fn restore_puts_the_archive_ref_back_if_the_branch_is_not_there_after_removing_it() {
        struct RemoveBoth<'a> {
            inner: MemoryRefs,
            branch: &'a str,
            hook: bool,
        }
        impl Refs for RemoveBoth<'_> {
            fn capabilities() -> crate::adapters::Capabilities {
                MemoryRefs::capabilities()
            }
            fn resolve(&self, full_ref: &str) -> Result<Option<String>> {
                self.inner.resolve(full_ref)
            }
            fn swap(&self, full_ref: &str, new: Option<&str>, old: Option<&str>, msg: &str) -> Result<()> {
                let r = self.inner.swap(full_ref, new, old, msg);
                if r.is_ok() && full_ref.starts_with(ARCHIVED_PREFIX) && new.is_none() && self.hook {
                    // A raced delete of the branch with the archive ref removal.
                    let _ = self.inner.swap(self.branch, None, Some("1111111111111111111111111111111111111111"), "raced branch delete");
                }
                r
            }
            fn sync(&self) -> Result<()> {
                self.inner.sync()
            }
        }
        let sha = "1111111111111111111111111111111111111111";
        let archive = "refs/mf/archived/agent/x/111111111111";
        let refs = RemoveBoth { inner: MemoryRefs::new(), branch: "refs/heads/agent/x", hook: true };
        refs.inner.put(archive, sha);
        let v = ArchivedVersion { sha: sha.into(), archive_ref: archive.into(), manual: true, by: None, role: None, on_behalf_of: None, at: None, why: None, seq: 1 };
        let e = restore_archived(&refs, "refs/heads/agent/x", &v).unwrap_err();
        assert!(format!("{e:#}").contains("kept"), "says archive kept: {e:#}");
        assert_eq!(refs.inner.get(archive).as_deref(), Some(sha), "archive ref put back, never both gone");
        // The branch exists at the same commit and the archive removal races its deletion too.
        let refs = RemoveBoth { inner: MemoryRefs::new(), branch: "refs/heads/agent/x", hook: true };
        refs.inner.put(archive, sha);
        refs.inner.put("refs/heads/agent/x", sha);
        let e = restore_archived(&refs, "refs/heads/agent/x", &v).unwrap_err();
        assert!(format!("{e:#}").contains("kept"), "{e:#}");
        assert_eq!(refs.inner.get(archive).as_deref(), Some(sha), "archive ref put back for an existing branch race");
    }

    #[test]
    fn moving_does_not_overwrite_an_archive_ref_at_another_commit() {
        let sha = "1111111111111111111111111111111111111111";
        let other = "2222222222222222222222222222222222222222";
        let refs = MemoryRefs::new();
        refs.put("refs/heads/agent/x", sha);
        refs.put("refs/mf/archived/agent/x/111111111111", other);
        let e = archive_branch(&refs, "refs/heads/agent/x", sha).unwrap_err();
        assert!(format!("{e:#}").contains("already points at"), "{e:#}");
        assert_eq!(refs.get("refs/heads/agent/x").as_deref(), Some(sha), "branch untouched");
        assert_eq!(refs.get("refs/mf/archived/agent/x/111111111111").as_deref(), Some(other), "other archive ref untouched");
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


    #[test]
    fn a_landed_branch_keeps_its_old_status_review_and_outcome_answers_with_only_added_fields() {
        let _serial = test_serial();
        let f = crate::testfx::fx();
        let sha = f.commit("agent/x", Some("main"), "a");
        f.note_on(&sha, "refs/heads/agent/x", "pass", 1, "2026-12-15T10:00:00Z");
        f.forge.request_review(&f.owner, "r", "agent/x", Some("look".into()), None).unwrap();
        f.forge.review_thread(&f.owner, "r", "agent/x", crate::review::Act::Open { anchor: None, body: "fix".into() }).unwrap();
        let _ = f.forge.merge(&f.owner, "r", "agent/x").unwrap();
        assert_eq!(git::resolve(&f.bare, "refs/heads/agent/x").unwrap(), None);
        // The landed branch stays "merged", and the request/threads old readers saw are unchanged.
        let st = f.forge.status("r", "agent/x").unwrap();
        assert_eq!((st["merged"].as_bool(), st["merge"].as_str()), (Some(true), Some("merged")), "{st}");
        assert_eq!(st["reasons"], json!(["already merged into main"]), "{st}");
        assert_eq!(st["requested"].as_bool(), Some(true), "old status kept the landed branch's request: {st}");
        assert!(st["archived"].is_null(), "a landed branch looks as on main, no archive metadata: {st}");
        let rs = f.forge.review_show("r", "agent/x").unwrap();
        assert_eq!((rs["requested"].as_bool(), rs["threads"].as_array().unwrap().len()), (Some(true), 1), "{rs}");
        assert!(rs["archived"].is_null(), "a landed branch's review shows no archive metadata: {rs}");
        let e = archive_manual(&f.forge, &f.owner, "r", "agent/x", "why").unwrap_err();
        assert!(matches!(e, crate::base::Error::BadRequest(ref m) if m.contains("landing merge") && !m.contains("mf archive --restore")), "{e:?}");
        let o = f.forge.outcome("r", Some("agent/x"), None).unwrap();
        let b = &o["branches"][0];
        assert_eq!(b["merges"][0]["archived"].as_str(), Some(format!("refs/mf/merged/agent/x/{}", &sha[..12]).as_str()), "{o}");
        assert_eq!(b["archives"].as_array().unwrap().len(), 0, "landed merge is not a manual archive: {o}");
        assert_eq!(b["archived"]["manual"], false, "{o}");
        assert_eq!(b["queue"].as_array().map(Vec::len), Some(0), "{o}");
        assert_eq!(b["reviews"].as_array().map(Vec::len), Some(1), "{o}");
    }

}
