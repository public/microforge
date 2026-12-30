//! Recovery scan for review requests. A scan finds work missed by event delivery; it does not
//! authorize a spawn or a verdict. Both must recheck current state when they act.

use anyhow::Result;
use rusqlite::Connection;

/// Scan one repo using only its current main configuration. On error no assumptions are made
/// about missing branches or reviews: in particular this function never cancels attempts.
#[allow(dead_code)] // The disabled reviewer worker will call this at startup and periodically.
pub(super) fn requests(forge: &crate::forge::Forge, c: &Connection, repo_name: &str) -> Result<usize> {
    let repo = forge.repo(repo_name).map_err(|_| anyhow::anyhow!("reviewer repo unavailable"))?;
    let config = crate::repoconf::RepoConfig::load(&repo)?;
    if config.auto_reviewer_count.unwrap_or(0) == 0 { return Ok(0); }
    let Some(main) = crate::git::resolve(&repo, crate::base::MAIN)? else { return Ok(0) };
    let mut ready = Vec::new();
    for (git_ref, head) in crate::git::branches(&repo)? {
        match eligible(forge, &repo, &config, &main, &git_ref, &head) {
            Ok(Some((request_id, since, reason))) => ready.push((git_ref, head, request_id, since, reason)),
            Ok(None) => {},
            Err(_) => eprintln!("mf: automatic review skipped unreadable branch {repo_name:?} {git_ref:?}"),
        }
    }
    let mut added = 0;
    for (git_ref, head, request_id, since, reason) in ready {
        if let Some(reason) = reason {
            c.execute("INSERT OR IGNORE INTO auto_review_heads (repo,git_ref,head,request_id,since,state,reason)
                VALUES (?1,?2,?3,?4,?5,'skipped',?6)", rusqlite::params![repo_name,git_ref,head,request_id,since,reason])?;
        } else {
            added += usize::from(super::storage::enqueue(c, repo_name, &git_ref, &head, &request_id, since)?);
            c.execute("UPDATE auto_review_heads SET state = 'waiting', reason = NULL
                WHERE repo = ?1 AND git_ref = ?2 AND head = ?3 AND state = 'skipped'", rusqlite::params![repo_name,git_ref,head])?;
        }
    }
    Ok(added)
}

/// Invalidate work whose pinned branch has moved, whose review has closed or been answered, or
/// whose developer opted out. The returned child names must be stopped by the worker; an unclear
/// child stays in `stopping` until it is found or reaches its deadline.
#[allow(dead_code)] // The disabled reviewer worker calls this on scans and restart.
pub(super) fn reconcile(forge: &crate::forge::Forge, c: &Connection, repo_name: &str) -> Result<Vec<super::storage::ExpiredAttempt>> {
    let repo = forge.repo(repo_name).map_err(|_| anyhow::anyhow!("reviewer repo unavailable"))?;
    let heads: Vec<(String, String, String, String)> = {
        let mut q = c.prepare("SELECT git_ref, head, state, request_id FROM auto_review_heads
            WHERE repo = ?1 AND state IN ('waiting', 'own_reviewer', 'cancelled')")?;
        let rows = q.query_map([repo_name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let main = crate::git::resolve(&repo, crate::base::MAIN)?;
    let mut stop = Vec::new();
    for (git_ref, head, state, request_id) in heads {
        let stale = (|| -> Result<bool> {
            Ok(state != "waiting" || crate::git::resolve(&repo, &git_ref)?.as_deref() != Some(head.as_str())
                || review_ended(&repo, &git_ref, &head, &request_id)?
                || main.as_ref().map(|main| crate::git::is_ancestor(&repo, &head, main)).transpose()?.unwrap_or(false))
        })();
        match stale {
            Ok(true) => stop.extend(super::storage::cancel_head(c, repo_name, &git_ref, &head)?),
            Ok(false) => {},
            Err(_) => eprintln!("mf reviewer: {repo_name} {git_ref}: could not recheck review state"),
        }
    }
    Ok(stop)
}

fn review_ended(repo: &std::path::Path, git_ref: &str, head: &str, request_id: &str) -> Result<bool> {
    let Some((number, _, doc)) = crate::review::of_branch(repo, git_ref)? else { return Ok(true) };
    let request_matches = doc.verdicts.iter().rev().find(|r| r.sha == head && r.verdict == "request")
        .is_some_and(|r| format!("{number}:{}", r.at) == request_id);
    let main = crate::git::resolve(repo, crate::base::MAIN)?;
    Ok(!request_matches || doc.closed.is_some() || is_draft(&doc, head)
        || doc.verdicts.iter().any(|r| r.sha == head && matches!(r.verdict.as_str(), "approve" | "changes"))
        || carried_changes(repo, main.as_deref(), head, &doc)?)
}

pub(super) fn is_draft(doc: &crate::review::Doc, head: &str) -> bool {
    doc.verdicts.iter().rev().filter(|r| r.sha == head)
        .find(|r| matches!(r.verdict.as_str(), "draft" | "undraft" | "request"))
        .is_some_and(|r| r.verdict == "draft")
}

pub(super) fn carried_changes(repo: &std::path::Path, main: Option<&str>, head: &str, doc: &crate::review::Doc) -> Result<bool> {
    let current = doc.verdicts.iter().filter(|r| r.sha == head).cloned().collect();
    if crate::review::carried_verdicts(repo, head, main, current, &doc.verdicts)?
        .iter().any(|r| r.verdict == "changes" && r.carried_from.is_some())
    {
        return Ok(true);
    }
    // Carry-over treats a comparison it cannot make as "not the same patch". An unattended
    // verdict must not: an actor's standing CHANGES that can't be compared counts as carried.
    let mut latest = std::collections::BTreeMap::new();
    for r in doc.verdicts.iter().filter(|r| matches!(r.verdict.as_str(), "approve" | "changes")) {
        latest.insert(r.actor.as_str(), r);
    }
    let unreadable = |sha: &str| crate::git::carried_patch_id(repo, main, sha).is_none();
    Ok(latest.values().any(|r| r.verdict == "changes" && r.sha != head
        && !doc.verdicts.iter().any(|v| v.sha == head && v.actor == r.actor && matches!(v.verdict.as_str(), "approve" | "changes"))
        && (unreadable(head) || unreadable(&r.sha))))
}

/// Discover an outstanding request on this exact branch and head; the request timestamp is
/// stable across scans. A caller making a spawn still needs to recheck the live ref under its
/// own synchronization rather than relying on this snapshot.
fn eligible(forge: &crate::forge::Forge, repo: &std::path::Path, config: &crate::repoconf::RepoConfig, main: &str, git_ref: &str, head: &str) -> Result<Option<(String, i64, Option<&'static str>)>> {
    if git_ref == crate::base::MAIN || head == main { return Ok(None); }
    let Some((number, _, doc)) = crate::review::of_branch(repo, git_ref)? else { return Ok(None) };
    if doc.closed.is_some() || is_draft(&doc, head) || carried_changes(repo, Some(main), head, &doc)? { return Ok(None); }
    // A fresh request cannot reopen automated review of a head already given any verdict.
    if doc.verdicts.iter().any(|r| r.sha == head && matches!(r.verdict.as_str(), "approve" | "changes")) { return Ok(None); }
    // Never infer a request on a newly pushed head from an earlier commit or another branch.
    let Some(request) = doc.verdicts.iter().rev().find(|r| r.sha == head && matches!(r.verdict.as_str(), "request" | "approve" | "changes")) else { return Ok(None) };
    if request.verdict != "request" || request.actor == "microforge" { return Ok(None); }
    let Ok(since) = chrono::DateTime::parse_from_rfc3339(&request.at) else { return Ok(None) };
    if !matches!(forge.ci_note(repo, head).map_err(|_| anyhow::anyhow!("reviewer CI note unavailable"))?, Some(n) if n.sha == head && n.status == "pass") { return Ok(None); }
    if crate::git::is_ancestor(repo, head, main)? { return Ok(None); }
    let reason = if super::eligibility::kept_home(repo, git_ref, main, head).is_some() {
        Some("branch kept home")
    } else if super::eligibility::page_change(repo, main, head, &config.auto_reviewer_page_globs)?.is_some() {
        Some("branch changes a visible page")
    } else {
        None
    };
    Ok(Some((format!("{number}:{}", request.at), since.timestamp(), reason)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ci(f: &crate::testfx::Fx, branch: &str, head: &str, status: &str) {
        let note = serde_json::from_value(json!({"status": status, "run": 1, "sha": head,
            "ref": format!("refs/heads/{branch}"), "started": "2026-12-01T00:00:00Z", "log": "test", "jobs": []})).unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
    }

    #[test]
    fn reconcile_stops_moved_closed_and_opted_out_reviewers() {
        let f = crate::testfx::fx();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        super::super::storage::init(&c).unwrap();
        let mut heads = Vec::new();
        for branch in ["agent/moved", "agent/closed", "agent/own", "agent/keep", "agent/reopen"] {
            let head = f.commit(branch, Some("main"), &format!("{}.txt", branch.replace('/', "-")));
            f.forge.request_review(&f.owner, "r", branch, None, None).unwrap();
            let git_ref = format!("refs/heads/{branch}");
            let (number, _, doc) = crate::review::of_branch(&f.bare, &git_ref).unwrap().unwrap();
            let request = format!("{number}:{}", doc.verdicts.last().unwrap().at);
            super::super::storage::enqueue(&c, "r", &git_ref, &head, &request, 1).unwrap();
            super::super::storage::reserve_with_limit(&c, "r", &git_ref, &head, branch, 100, 5).unwrap();
            super::super::storage::bind(&c, branch, "p", branch, "d").unwrap();
            heads.push((git_ref, head));
        }
        f.commit("agent/moved", Some("agent/moved"), "new.txt");
        crate::review::close(&f.bare, &heads[1].0, &heads[1].1, "reviewer").unwrap();
        super::super::storage::own_reviewer(&c, "r", &heads[2].0, &heads[2].1, 3).unwrap();
        crate::review::close(&f.bare, &heads[4].0, &heads[4].1, "reviewer").unwrap();
        // Reopen directly: Forge deduplicates ordinary requests on the same commit's note.
        let mut new_request = crate::review::of_branch(&f.bare, &heads[4].0).unwrap().unwrap().2.verdicts[0].clone();
        new_request.at = "2026-12-30T10:00:00Z".into();
        crate::review::record(&f.bare, &heads[4].0, &new_request).unwrap();
        let mut stopped: Vec<_> = reconcile(&f.forge, &c, "r").unwrap().into_iter().map(|x| x.name).collect();
        stopped.sort();
        assert_eq!(stopped, vec!["agent/closed", "agent/moved", "agent/own", "agent/reopen"]);
        assert_eq!(reconcile(&f.forge, &c, "r").unwrap().len(), 4, "unconfirmed stops remain for retry");
        assert!(super::super::storage::confirm_stopped(&c, "agent/moved", "agent/moved").unwrap());
        assert_eq!(reconcile(&f.forge, &c, "r").unwrap().len(), 3);
        assert_eq!(c.query_row("SELECT state FROM auto_review_heads WHERE git_ref = ?1", [&heads[2].0], |r| r.get::<_, String>(0)).unwrap(), "own_reviewer", "cancelling does not erase opt-out");
        assert_eq!(c.query_row("SELECT state FROM auto_review_attempts WHERE spawn_name = 'agent/keep'", [], |r| r.get::<_, String>(0)).unwrap(), "active");
    }

    #[test]
    fn same_patch_carried_changes_excludes_a_fresh_request() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), ".mf/config.toml", "auto_reviewer_count = 1\n");
        f.commit("agent/x", Some("main"), "x.txt");
        f.forge.request_review(&f.owner, "r", "agent/x", None, None).unwrap();
        f.forge.review(&f.owner, "r", "agent/x", "changes", Some("fix it".into())).unwrap();
        f.commit("main", Some("main"), "unrelated.txt");
        let head = f.commit("agent/x", Some("main"), "x.txt");
        f.forge.request_review(&f.owner, "r", "agent/x", None, None).unwrap();
        ci(&f, "agent/x", &head, "pass");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        super::super::storage::init(&c).unwrap();
        assert_eq!(requests(&f.forge, &c, "r").unwrap(), 0);
    }

    #[test]
    fn unreadable_branch_does_not_block_other_requests() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), ".mf/config.toml", "auto_reviewer_count = 1\nauto_reviewer_page_globs = ['assets/**']\n");
        let good = f.commit("agent/good", Some("main"), "good.txt");
        f.git(&["checkout", "-q", "--orphan", "agent/unrelated"]);
        f.git(&["commit", "-q", "--allow-empty", "-m", "unrelated root"]);
        let bad = f.publish("agent/unrelated");
        for (branch, head) in [("agent/good", &good), ("agent/unrelated", &bad)] {
            f.forge.request_review(&f.owner, "r", branch, None, None).unwrap();
            ci(&f, branch, head, "pass");
        }
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        super::super::storage::init(&c).unwrap();
        assert_eq!(requests(&f.forge, &c, "r").unwrap(), 1);
        let only: String = c.query_row("SELECT git_ref FROM auto_review_heads WHERE state = 'waiting'", [], |r| r.get(0)).unwrap();
        assert_eq!(only, "refs/heads/agent/good");
    }

    #[test]
    fn draft_excludes_and_cancels_requested_head() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), ".mf/config.toml", "auto_reviewer_count = 1\n");
        let head = f.commit("agent/draft", Some("main"), "draft.txt");
        f.forge.request_review(&f.owner, "r", "agent/draft", None, None).unwrap();
        ci(&f, "agent/draft", &head, "pass");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        super::super::storage::init(&c).unwrap();
        assert_eq!(requests(&f.forge, &c, "r").unwrap(), 1);
        super::super::storage::reserve_with_limit(&c, "r", "refs/heads/agent/draft", &head, "draft-child", 100, 1).unwrap();
        super::super::storage::bind(&c, "draft-child", "p", "run", "d").unwrap();
        f.forge.review_draft(&f.owner, "r", "agent/draft", true).unwrap();
        assert_eq!(requests(&f.forge, &c, "r").unwrap(), 0);
        let stopped = reconcile(&f.forge, &c, "r").unwrap();
        assert_eq!(stopped.len(), 1);
        assert_eq!(stopped[0].name, "draft-child");

        // Asked for again: the head waits again, and one attempt is left once the first child stopped.
        f.forge.request_review(&f.owner, "r", "agent/draft", None, None).unwrap();
        assert_eq!(requests(&f.forge, &c, "r").unwrap(), 1);
        let again = || super::super::storage::reserve_with_limit(&c, "r", "refs/heads/agent/draft", &head, "again", 200, 1).unwrap();
        assert!(!again(), "not while the first child is stopping");
        assert!(super::super::storage::confirm_stopped(&c, "draft-child", "run").unwrap());
        assert!(again());
    }

    #[test]
    fn a_developers_request_after_green_is_distinct_from_mfs_own() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "auto_reviewer_count = 1\nreviewers = ['reviewer']\n");
        let branch = "agent/x";
        let git_ref = "refs/heads/agent/x";
        let head = f.commit(branch, Some("main"), "x.txt");
        ci(&f, branch, &head, "pass");
        assert!(f.forge.auto_request_review("r", git_ref, &head).unwrap());
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        super::super::storage::init(&c).unwrap();
        assert_eq!(requests(&f.forge, &c, "r").unwrap(), 0, "CI's request alone starts no reviewer");
        let explicit = f.forge.request_review(&f.owner, "r", branch, None, None).unwrap();
        assert_eq!(explicit["already"], false, "a developer's request after CI must be recorded");
        assert_eq!(requests(&f.forge, &c, "r").unwrap(), 1);
        assert_eq!(f.forge.request_review(&f.owner, "r", branch, None, None).unwrap()["already"], true);
        assert_eq!(requests(&f.forge, &c, "r").unwrap(), 0, "duplicate requests start nothing new");
    }

    #[test]
    fn scan_finds_only_green_requested_heads_and_keeps_opt_out_across_rescan() {
        let f = crate::testfx::fx();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        super::super::storage::init(&c).unwrap();
        let off = f.commit("agent/off", Some("main"), "off.txt");
        f.forge.request_review(&f.owner, "r", "agent/off", None, None).unwrap();
        ci(&f, "agent/off", &off, "pass");
        assert_eq!(requests(&f.forge, &c, "r").unwrap(), 0, "off by default");
        f.commit_file("main", Some("main"), ".mf/config.toml", "auto_reviewer_count = 1\nauto_reviewer_page_globs = ['assets/**']\n");
        let good = f.commit("agent/good", Some("main"), "good.txt");
        let red = f.commit("agent/red", Some("main"), "red.txt");
        let page = f.commit("agent/page", Some("main"), "assets/screen.css");
        let own = f.commit("agent/own", Some("main"), "own.txt");
        let no_request = f.commit("agent/no-request", Some("main"), "no-request.txt");
        for (branch, head) in [("agent/good", &good), ("agent/red", &red), ("agent/page", &page), ("agent/own", &own), ("agent/no-request", &no_request)] {
            ci(&f, branch, head, if branch == "agent/red" { "fail" } else { "pass" });
            if branch != "agent/no-request" { f.forge.request_review(&f.owner, "r", branch, None, None).unwrap(); }
        }
        super::super::storage::own_reviewer(&c, "r", "refs/heads/agent/own", &own, 42).unwrap();
        assert_eq!(requests(&f.forge, &c, "r").unwrap(), 2); // existing off request and good
        let state: Vec<(String, String)> = c.prepare("SELECT git_ref, state FROM auto_review_heads ORDER BY git_ref").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(state, vec![("refs/heads/agent/good".into(), "waiting".into()), ("refs/heads/agent/off".into(), "waiting".into()), ("refs/heads/agent/own".into(), "own_reviewer".into()), ("refs/heads/agent/page".into(), "skipped".into())]);
        assert_eq!(requests(&f.forge, &c, "r").unwrap(), 0);
        let mut reviewer = f.owner.clone();
        reviewer.role = crate::config::Role::Agent;
        reviewer.agent = Some("reviewer".into());
        f.forge.review(&reviewer, "r", "agent/red", "changes", Some("fix it".into())).unwrap();
        ci(&f, "agent/red", &red, "pass");
        assert_eq!(requests(&f.forge, &c, "r").unwrap(), 0, "answered request is not re-enqueued");
        f.forge.request_review(&f.owner, "r", "agent/red", None, None).unwrap();
        assert_eq!(requests(&f.forge, &c, "r").unwrap(), 0, "a new request does not erase a head's verdict");
        let moved = f.commit("agent/good", Some("agent/good"), "moved.txt");
        ci(&f, "agent/good", &moved, "pass");
        assert_eq!(requests(&f.forge, &c, "r").unwrap(), 0, "a request on a previous head cannot follow a push");
    }
}
