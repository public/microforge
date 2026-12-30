//! Guarded, replayable steps of automatic verdict publication. These steps remain dormant until
//! a worker owns them and the complete request-to-verdict path has been tested.

use anyhow::Result;
use rusqlite::Connection;
use super::storage::{self, DocumentOutcome, Publication, PublicationOutcome};

/// Record one previously frozen report. The Forge lock precedes SQLite's write transaction, the
/// same order as --own-reviewer. This function deliberately does not claim the full review path
/// is complete: the worker must still reconcile the review ref and run normal queue side effects.
#[allow(dead_code)] // The automatic reviewer runtime is disabled until those steps are wired.
pub(super) fn note(forge: &crate::forge::Forge, c: &Connection, attempt: &str, review: &crate::base::Review) -> Result<Option<PublicationOutcome>> {
    let _guard = forge.write.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if storage::begin_publication(c, attempt, review)?.is_none() { return Ok(None); }
    storage::publish_with(c, attempt, |p| write_note(forge, p))
}

fn write_note(forge: &crate::forge::Forge, p: &Publication) -> Result<PublicationOutcome> {
    let repo = forge.repo(&p.repo).map_err(|_| anyhow::anyhow!("reviewer repo unavailable"))?;
    if crate::git::resolve(&repo, &p.git_ref)?.as_deref() != Some(p.head.as_str()) { return Ok(PublicationOutcome::Superseded); }
    let main = crate::git::resolve(&repo, crate::base::MAIN)?;
    if let Some(main) = &main && crate::git::is_ancestor(&repo, &p.head, main)? { return Ok(PublicationOutcome::Superseded); }
    let Some((number, review_ref, doc)) = crate::review::of_branch(&repo, &p.git_ref)? else { return Ok(PublicationOutcome::Superseded) };
    let requested = doc.verdicts.iter().rev().find(|r| r.sha == p.head && r.verdict == "request")
        .is_some_and(|r| format!("{number}:{}", r.at) == p.request_id);
    let main = crate::git::resolve(&repo, crate::base::MAIN)?;
    if superseded(&repo, &doc, &p.review, main.as_deref(), requested)? { return Ok(PublicationOutcome::Superseded); }
    let ci_ref = crate::git::resolve(&repo, crate::base::CI_NOTES)?;
    let ci = forge.ci_note(&repo, &p.head).map_err(|_| anyhow::anyhow!("reviewer CI note unavailable"))?;
    if crate::git::resolve(&repo, crate::base::CI_NOTES)? != ci_ref { return Ok(PublicationOutcome::Retry); }
    if !matches!(ci, Some(n) if n.sha == p.head && n.status == "pass") { return Ok(PublicationOutcome::Retry); }
    let review_name = format!("{}{number}", crate::review::REVIEWS);
    let guards = [(p.git_ref.as_str(), Some(p.head.as_str())), (crate::base::MAIN, main.as_deref()),
        (crate::base::CI_NOTES, ci_ref.as_deref()), (review_name.as_str(), Some(review_ref.as_str()))];
    let mut invalid = false;
    let mut conflict = false;
    let result = crate::git::note_update_guarded(&repo, crate::base::REVIEW_NOTES, &p.head, &guards, |cur| {
        let mut reviews: Vec<crate::base::Review> = match cur.as_deref().map(serde_json::from_str) {
            None => vec![],
            Some(Ok(v)) => v,
            Some(Err(_)) => { invalid = true; return None; }
        };
        if reviews.iter().any(|r| other_verdict(r, &p.review)) { conflict = true; return None; }
        if reviews.contains(&p.review) { return None; }
        reviews.push(p.review.clone());
        Some(serde_json::to_string(&reviews).expect("review serialization"))
    })?;
    if invalid { anyhow::bail!("invalid review note"); }
    if conflict { return Ok(PublicationOutcome::Superseded); }
    Ok(match result {
        crate::git::GuardedNote::Written | crate::git::GuardedNote::Unchanged => PublicationOutcome::Recorded,
        crate::git::GuardedNote::GuardChanged => PublicationOutcome::Retry,
    })
}

/// Repair the branch's review ref after the note is recorded, without appending the same event
/// twice or placing it after a newer competing verdict. Queue and other effects still follow.
#[allow(dead_code)]
pub(super) fn document(forge: &crate::forge::Forge, c: &Connection, attempt: &str) -> Result<Option<DocumentOutcome>> {
    let _guard = forge.write.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    storage::repair_with(c, attempt, |p| repair_document(forge, p))
}

fn repair_document(forge: &crate::forge::Forge, p: &Publication) -> Result<DocumentOutcome> {
    let repo = forge.repo(&p.repo).map_err(|_| anyhow::anyhow!("reviewer repo unavailable"))?;
    if crate::git::resolve(&repo, &p.git_ref)?.as_deref() != Some(p.head.as_str()) { return Ok(DocumentOutcome::Superseded); }
    let main = crate::git::resolve(&repo, crate::base::MAIN)?;
    if let Some(main) = &main && crate::git::is_ancestor(&repo, &p.head, main)? { return Ok(DocumentOutcome::Superseded); }
    let Some((number, previous, doc)) = crate::review::of_branch(&repo, &p.git_ref)? else { return Ok(DocumentOutcome::Superseded) };
    let requested = doc.verdicts.iter().rev().find(|r| r.sha == p.head && r.verdict == "request")
        .is_some_and(|r| format!("{number}:{}", r.at) == p.request_id);
    let main = crate::git::resolve(&repo, crate::base::MAIN)?;
    if superseded(&repo, &doc, &p.review, main.as_deref(), requested)? { return Ok(DocumentOutcome::Superseded); }
    let ci_ref = crate::git::resolve(&repo, crate::base::CI_NOTES)?;
    let ci = forge.ci_note(&repo, &p.head).map_err(|_| anyhow::anyhow!("reviewer CI note unavailable"))?;
    if crate::git::resolve(&repo, crate::base::CI_NOTES)? != ci_ref { return Ok(DocumentOutcome::Retry); }
    if !matches!(ci, Some(n) if n.sha == p.head && n.status == "pass") { return Ok(DocumentOutcome::Retry); }
    let notes_ref = crate::git::resolve(&repo, crate::base::REVIEW_NOTES)?;
    let Some(body) = crate::git::note_show(&repo, crate::base::REVIEW_NOTES, &p.head)? else { return Ok(DocumentOutcome::Retry) };
    let reviews: Vec<crate::base::Review> = serde_json::from_str(&body)?;
    if reviews.iter().any(|r| other_verdict(r, &p.review)) { return Ok(DocumentOutcome::Superseded); }
    if !reviews.contains(&p.review) { return Ok(DocumentOutcome::Retry); }
    let guards = [(p.git_ref.as_str(), Some(p.head.as_str())), (crate::base::MAIN, main.as_deref()),
        (crate::base::CI_NOTES, ci_ref.as_deref()), (crate::base::REVIEW_NOTES, notes_ref.as_deref())];
    if crate::review::record_guarded(&repo, number, &previous, &doc, &p.review, &guards)? {
        Ok(DocumentOutcome::Repaired)
    } else {
        Ok(DocumentOutcome::Retry)
    }
}

/// Complete queue and notification effects after both review representations agree. The caller
/// supplies the internal review identity and it must exactly match the persisted review. This is
/// not a worker: startup recovery and scheduling must invoke it before the feature is enabled.
#[allow(dead_code)]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum EffectOutcome { Complete, Superseded, Retry }

#[allow(dead_code)]
pub(super) fn effects(forge: &crate::forge::Forge, c: &Connection, attempt: &str, principal: &crate::config::Principal) -> Result<Option<EffectOutcome>> {
    let guard = forge.write.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((id, publication)) = storage::pending_effect(c, attempt)? else { return Ok(None) };
    let review = &publication.review;
    if principal.actor() != review.actor || principal.role != review.role || principal.on_behalf_of() != review.on_behalf_of {
        anyhow::bail!("automatic review identity does not match saved review");
    }
    match repair_document(forge, &publication)? {
        DocumentOutcome::Retry => return Ok(Some(EffectOutcome::Retry)),
        DocumentOutcome::Superseded => {
            storage::finish_effect(c, id, false)?;
            return Ok(Some(EffectOutcome::Superseded));
        }
        DocumentOutcome::Repaired => {}
    }
    let repo = forge.repo(&publication.repo).map_err(|_| anyhow::anyhow!("reviewer repo unavailable"))?;
    let reviews = forge.reviews(&repo, &publication.head).map_err(|_| anyhow::anyhow!("reviewer reviews unavailable"))?;
    if reviews.iter().any(|r| other_verdict(r, review)) {
        storage::finish_effect(c, id, false)?;
        return Ok(Some(EffectOutcome::Superseded));
    }
    let Some(position) = reviews.iter().position(|r| r == review) else { return Ok(Some(EffectOutcome::Retry)) };
    let approve = review.verdict == "approve";
    let reviewers = crate::repoconf::RepoConfig::load(&repo)?.reviewers;
    let mark = crate::merge_queue::ReviewMark { sha: publication.head.clone(), seen: (position + 1) as i64 };
    drop(guard); // The queue takes its own lock before its SQLite transaction.
    let refused = if approve { queue_effect(forge, principal, &publication, &mark, id, reviewers.is_empty())? } else { false };
    crate::base::mark_queue_dirty(&forge.root.dir, &publication.repo);
    if !storage::finish_effect(c, id, approve && !refused)? { return Ok(None); }
    forge.audit(&repo, principal, "review", serde_json::json!({ "ref": publication.git_ref, "sha": publication.head, "verdict": review.verdict }));
    notify(forge, &publication, refused)?;
    Ok(Some(EffectOutcome::Complete))
}

/// Recheck the saved event while FILE and Forge.write are held, immediately before queue
/// mutation. This closes the gap after the worker's initial check; failures leave effects pending.
pub(super) fn queue_ready(forge: &crate::forge::Forge, id: i64, repo: &str, full: &str, sha: &str) -> Result<()> {
    let c = crate::store::open(&forge.root.dir)?;
    let name: String = c.query_row("SELECT spawn_name FROM auto_review_attempts WHERE id = ?1", [id], |r| r.get(0))?;
    let Some((saved_id, publication)) = storage::pending_effect(&c, &name)? else { anyhow::bail!("automatic review is no longer current") };
    if saved_id != id || publication.repo != repo || publication.git_ref != full || publication.head != sha {
        anyhow::bail!("automatic review queue target changed");
    }
    if repair_document(forge, &publication)? != DocumentOutcome::Repaired {
        anyhow::bail!("automatic review is not ready for queue effects");
    }
    let path = forge.repo(repo).map_err(|_| anyhow::anyhow!("reviewer repo unavailable"))?;
    let reviews = forge.reviews(&path, sha).map_err(|_| anyhow::anyhow!("reviewer reviews unavailable"))?;
    if !reviews.contains(&publication.review) || reviews.iter().any(|r| other_verdict(r, &publication.review)) {
        anyhow::bail!("automatic review was superseded");
    }
    Ok(())
}

fn notify(forge: &crate::forge::Forge, publication: &Publication, refused: bool) -> Result<()> {
    let review = &publication.review;
    if review.verdict == "changes" {
        crate::wake::review_changes(&forge.root, &publication.repo, &publication.git_ref, &publication.head, &review.actor, review.comments.as_deref().unwrap_or(""));
    } else {
        let queued = crate::merge_queue::queued_refs(&forge.root, &publication.repo).contains(&publication.git_ref)
            || crate::merge_queue::when_green_for(forge, &publication.repo, &publication.git_ref)?.is_some_and(|w| w.sha == publication.head);
        let fields = serde_json::json!({ "verdict": review.verdict, "by": review.actor });
        if queued && !refused { crate::wake::event_quiet(&forge.root, "review", &publication.repo, &publication.git_ref, &publication.head, fields); }
        else { crate::wake::event(&forge.root, "review", &publication.repo, &publication.git_ref, &publication.head, fields); }
    }
    Ok(())
}

fn queue_effect(forge: &crate::forge::Forge, principal: &crate::config::Principal, p: &Publication, mark: &crate::merge_queue::ReviewMark, id: i64, no_reviewers: bool) -> Result<bool> {
    if no_reviewers {
        crate::merge_queue::approved_while_queued_auto(forge, &p.repo, &p.git_ref, &p.head, &p.review.actor, mark, id)?;
        return Ok(false);
    }
    match crate::merge_queue::add_when_green_auto(forge, principal, &p.repo, &p.git_ref, &p.head, Some(mark.clone()), id) {
        Ok(_) => Ok(false),
        Err(e) if e.downcast_ref::<crate::merge_queue::QueueRefusal>().is_some() => {
            eprintln!("mf: automatic review was recorded but the queue refused it: {e}");
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

fn superseded(repo: &std::path::Path, doc: &crate::review::Doc, review: &crate::base::Review, main: Option<&str>, requested: bool) -> Result<bool> {
    Ok(doc.closed.is_some() || !requested || super::scan::is_draft(doc, &review.sha)
        || super::scan::carried_changes(repo, main, &review.sha, doc)?
        || doc.verdicts.iter().any(|r| other_verdict(r, review)))
}

fn other_verdict(candidate: &crate::base::Review, ours: &crate::base::Review) -> bool {
    candidate.sha == ours.sha && matches!(candidate.verdict.as_str(), "approve" | "changes") && candidate != ours
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn prepare(f: &crate::testfx::Fx) -> (Connection, String, crate::base::Review) {
        prepare_verdict(f, "approve")
    }

    fn prepare_verdict(f: &crate::testfx::Fx, verdict: &str) -> (Connection, String, crate::base::Review) {
        prepare_body(f, verdict, "x.txt")
    }

    fn prepare_body(f: &crate::testfx::Fx, verdict: &str, body: &str) -> (Connection, String, crate::base::Review) {
        let head = f.commit_file("agent/x", Some("main"), "x.txt", body);
        f.forge.request_review(&f.owner, "r", "agent/x", None, None).unwrap();
        let git_ref = "refs/heads/agent/x";
        let (number, _, doc) = crate::review::of_branch(&f.bare, git_ref).unwrap().unwrap();
        let request = format!("{number}:{}", doc.verdicts.last().unwrap().at);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        storage::init(&c).unwrap();
        storage::enqueue(&c, "r", git_ref, &head, &request, 1).unwrap();
        storage::reserve_with_limit(&c, "r", git_ref, &head, "try", 100, 1).unwrap();
        storage::bind(&c, "try", "p", "run", "d").unwrap();
        let report = format!("Evidence\nVERDICT: {} {head}", verdict.to_ascii_uppercase());
        let msg = json!({"message_id":"m", "kind":"report", "sent_at":"1970-01-01T00:00:03Z",
            "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"p", "run":"run"},
            "body":{"delegation":"d", "status":"turn_ended", "report":report}}).to_string();
        storage::record_message(&c, &msg, 4).unwrap();
        storage::freeze_pending(&c).unwrap();
        let review = crate::base::Review { verdict: verdict.into(), actor: "reviewer".into(), role: crate::config::Role::Agent,
            on_behalf_of: None, sha: head.clone(), at: "2026-12-30T10:00:00Z".into(), comments: Some(format!("{}{report}", storage::report_header("run"))), replaces: None, carried_from: None };
        (c, head, review)
    }

    fn ci(f: &crate::testfx::Fx, head: &str, status: &str) {
        let note = serde_json::from_value(json!({"status":status, "run":1, "sha":head, "ref":"refs/heads/agent/x", "started":"2026-12-01T00:00:00Z", "log":"test", "jobs":[]})).unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
    }

    #[test]
    fn carried_human_changes_blocks_verdict_publication() {
        let f = crate::testfx::fx();
        f.commit("agent/x", Some("main"), "x.txt");
        f.forge.request_review(&f.owner, "r", "agent/x", None, None).unwrap();
        f.forge.review(&f.owner, "r", "agent/x", "changes", Some("fix it".into())).unwrap();
        f.commit("main", Some("main"), "unrelated.txt");
        let (c, head, review) = prepare(&f);
        ci(&f, &head, "pass");
        assert_eq!(note(&f.forge, &c, "try", &review).unwrap(), Some(PublicationOutcome::Superseded));
        assert!(!f.forge.reviews(&f.bare, &head).unwrap().contains(&review));
    }

    #[test]
    fn carried_changes_are_rechecked_before_queue_effects() {
        let f = crate::testfx::fx();
        let old = f.commit("agent/x", Some("main"), "x.txt");
        f.forge.request_review(&f.owner, "r", "agent/x", None, None).unwrap();
        f.commit("main", Some("main"), "unrelated.txt");
        let (c, head, review) = prepare(&f);
        ci(&f, &head, "pass");
        note(&f.forge, &c, "try", &review).unwrap();
        document(&f.forge, &c, "try").unwrap();
        let (attempt, _) = storage::pending_effect(&c, "try").unwrap().unwrap();
        let mut changes = review.clone();
        changes.sha = old;
        changes.actor = "human".into();
        changes.verdict = "changes".into();
        crate::review::record(&f.bare, "refs/heads/agent/x", &changes).unwrap();
        assert!(crate::merge_queue::add_when_green_auto(&f.forge, &reviewer(&f), "r", "refs/heads/agent/x", &head, None, attempt).is_err());
        assert!(!crate::merge_queue::queued_refs(&f.forge.root, "r").contains("refs/heads/agent/x"));
    }

    /// A CHANGES on a commit that can't be compared with the head blocks, at the note and the queue.
    #[test]
    fn changes_that_cannot_be_compared_block_publication_and_queue() {
        let unreadable = |f: &crate::testfx::Fx, review: &crate::base::Review| {
            let mut changes = review.clone();
            changes.sha = "1".repeat(40);
            changes.actor = "human".into();
            changes.verdict = "changes".into();
            crate::review::record(&f.bare, "refs/heads/agent/x", &changes).unwrap();
        };
        let f = crate::testfx::fx();
        let (c, head, review) = prepare(&f);
        ci(&f, &head, "pass");
        unreadable(&f, &review);
        assert_eq!(note(&f.forge, &c, "try", &review).unwrap(), Some(PublicationOutcome::Superseded));

        let f = crate::testfx::fx();
        let (c, head, review) = prepare(&f);
        ci(&f, &head, "pass");
        note(&f.forge, &c, "try", &review).unwrap();
        document(&f.forge, &c, "try").unwrap();
        let (attempt, _) = storage::pending_effect(&c, "try").unwrap().unwrap();
        unreadable(&f, &review);
        assert!(crate::merge_queue::add_when_green_auto(&f.forge, &reviewer(&f), "r", "refs/heads/agent/x", &head, None, attempt).is_err());
        assert!(!crate::merge_queue::queued_refs(&f.forge.root, "r").contains("refs/heads/agent/x"));
    }

    #[test]
    fn draft_blocks_publication_and_repair_of_an_inflight_verdict() {
        let f = crate::testfx::fx();
        let (c, head, review) = prepare(&f);
        ci(&f, &head, "pass");
        assert_eq!(note(&f.forge, &c, "try", &review).unwrap(), Some(PublicationOutcome::Recorded));
        f.forge.review_draft(&f.owner, "r", "agent/x", true).unwrap();
        assert_eq!(document(&f.forge, &c, "try").unwrap(), Some(DocumentOutcome::Superseded));
        let doc = crate::review::of_branch(&f.bare, "refs/heads/agent/x").unwrap().unwrap().2;
        assert!(!doc.verdicts.contains(&review));
    }

    #[test]
    fn saved_note_replays_once_and_only_after_green_ci() {
        let f = crate::testfx::fx();
        let (c, head, review) = prepare(&f);
        ci(&f, &head, "fail");
        assert_eq!(note(&f.forge, &c, "try", &review).unwrap(), Some(PublicationOutcome::Retry));
        ci(&f, &head, "pass");
        {
            let _lock = f.forge.write.lock().unwrap();
            assert!(storage::begin_publication(&c, "try", &review).unwrap().is_some());
            assert!(storage::publish_with(&c, "try", |p| {
                assert_eq!(write_note(&f.forge, p)?, PublicationOutcome::Recorded);
                anyhow::bail!("simulated crash after Git")
            }).is_err());
        }
        assert_eq!(note(&f.forge, &c, "try", &review).unwrap(), Some(PublicationOutcome::Recorded));
        let body = crate::git::note_show(&f.bare, crate::base::REVIEW_NOTES, &head).unwrap().unwrap();
        assert_eq!(serde_json::from_str::<Vec<crate::base::Review>>(&body).unwrap().iter().filter(|r| **r == review).count(), 1);
        assert!(note(&f.forge, &c, "try", &review).unwrap().is_none());
        {
            let _lock = f.forge.write.lock().unwrap();
            assert!(storage::repair_with(&c, "try", |p| {
                assert_eq!(repair_document(&f.forge, p)?, DocumentOutcome::Repaired);
                anyhow::bail!("simulated crash after document")
            }).is_err());
        }
        assert_eq!(document(&f.forge, &c, "try").unwrap(), Some(DocumentOutcome::Repaired));
        let doc = crate::review::of_branch(&f.bare, "refs/heads/agent/x").unwrap().unwrap().2;
        assert_eq!(doc.verdicts.iter().filter(|r| **r == review).count(), 1);
        assert!(document(&f.forge, &c, "try").unwrap().is_none());
    }

    #[test]
    fn queue_effect_and_its_marker_commit_together_and_do_not_undo_a_drop() {
        let f = crate::testfx::fx();
        let (c, head, review) = prepare(&f);
        ci(&f, &head, "pass");
        assert_eq!(note(&f.forge, &c, "try", &review).unwrap(), Some(PublicationOutcome::Recorded));
        assert_eq!(document(&f.forge, &c, "try").unwrap(), Some(DocumentOutcome::Repaired));
        let (attempt, pending) = storage::pending_effect(&c, "try").unwrap().unwrap();
        assert_eq!(pending.review, review);
        assert!(storage::finish_effect(&c, attempt, true).is_err(), "the queue must commit before completion");
        let mut principal = f.owner.clone();
        principal.role = crate::config::Role::Agent;
        principal.agent = Some("reviewer".into());
        let git_ref = "refs/heads/agent/x";
        c.execute_batch("CREATE TRIGGER fail_effect BEFORE INSERT ON auto_review_queue_effects BEGIN SELECT RAISE(FAIL, 'simulated'); END;").unwrap();
        assert!(crate::merge_queue::add_when_green_auto(&f.forge, &principal, "r", git_ref, &head, None, attempt).is_err());
        assert_eq!(c.query_row("SELECT COUNT(*) FROM merge_queue WHERE repo = 'r' AND state = 'queued'", [], |r| r.get::<_, i64>(0)).unwrap(), 0, "queue write rolls back with its marker");
        c.execute_batch("DROP TRIGGER fail_effect;").unwrap();
        let (added, _) = crate::merge_queue::add_when_green_auto(&f.forge, &principal, "r", git_ref, &head, None, attempt).unwrap();
        assert_eq!(added.len(), 1);
        c.execute("UPDATE merge_queue SET state = 'dropped' WHERE id = ?1", [added[0].id]).unwrap();
        let (again, pending) = crate::merge_queue::add_when_green_auto(&f.forge, &principal, "r", git_ref, &head, None, attempt).unwrap();
        assert!(again.is_empty() && pending.is_empty(), "replay cannot undo a later drop");
        assert_eq!(c.query_row("SELECT COUNT(*) FROM merge_queue WHERE repo = 'r' AND state = 'queued'", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        assert!(storage::finish_effect(&c, attempt, true).unwrap());
        assert!(!storage::finish_effect(&c, attempt, true).unwrap(), "completion is claimed once");
        assert!(storage::pending_effect(&c, "try").unwrap().is_none());
    }

    fn reviewer(f: &crate::testfx::Fx) -> crate::config::Principal {
        let mut principal = f.owner.clone();
        principal.user = "reviewer".into();
        principal.role = crate::config::Role::Agent;
        principal.agent = None;
        principal
    }

    #[test]
    fn effects_use_the_saved_review_and_queue_once() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"reviewer\"]\n");
        let (c, head, review) = prepare(&f);
        ci(&f, &head, "pass");
        note(&f.forge, &c, "try", &review).unwrap();
        document(&f.forge, &c, "try").unwrap();
        assert!(effects(&f.forge, &c, "try", &f.owner).is_err(), "wrong identity cannot apply effects");
        assert_eq!(effects(&f.forge, &c, "try", &reviewer(&f)).unwrap(), Some(EffectOutcome::Complete));
        assert_eq!(c.query_row("SELECT COUNT(*) FROM merge_queue WHERE repo = 'r' AND state = 'queued'", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        assert_eq!(effects(&f.forge, &c, "try", &reviewer(&f)).unwrap(), None);
    }

    #[test]
    fn unreadable_reviewer_configuration_retries_without_refusing() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"reviewer\"]\n");
        let (c, head, review) = prepare(&f);
        ci(&f, &head, "pass");
        note(&f.forge, &c, "try", &review).unwrap();
        document(&f.forge, &c, "try").unwrap();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "invalid = [\n");
        assert!(effects(&f.forge, &c, "try", &reviewer(&f)).is_err());
        assert!(storage::pending_effect(&c, "try").unwrap().is_some());
        assert_eq!(c.query_row("SELECT COUNT(*) FROM auto_review_queue_refusals", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"reviewer\"]\n");
        assert_eq!(effects(&f.forge, &c, "try", &reviewer(&f)).unwrap(), Some(EffectOutcome::Complete));
    }

    #[test]
    fn refused_queue_renewal_completes_without_retrying() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"someone-else\"]\n");
        let (c, head, review) = prepare(&f);
        ci(&f, &head, "pass");
        note(&f.forge, &c, "try", &review).unwrap();
        document(&f.forge, &c, "try").unwrap();
        let queued = crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/x".into()], true).unwrap();
        let old = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
        c.execute("UPDATE merge_queue SET approved = ?1 WHERE id = ?2", rusqlite::params![old, queued[0].id]).unwrap();
        let (id, _) = storage::pending_effect(&c, "try").unwrap().unwrap();
        let first = crate::merge_queue::add_when_green_auto(&f.forge, &reviewer(&f), "r", "refs/heads/agent/x", &head, None, id).unwrap_err();
        assert!(first.downcast_ref::<crate::merge_queue::QueueRefusal>().is_some());
        assert_eq!(c.query_row("SELECT COUNT(*) FROM auto_review_queue_refusals WHERE attempt_id = ?1", [id], |r| r.get::<_, i64>(0)).unwrap(), 1);
        // Simulate a crash after the refusal; changing the queue cannot make replay accept it.
        c.execute("UPDATE merge_queue SET approved = ?1 WHERE id = ?2", rusqlite::params![head, queued[0].id]).unwrap();
        let replay = crate::merge_queue::add_when_green_auto(&f.forge, &reviewer(&f), "r", "refs/heads/agent/x", &head, None, id).unwrap_err();
        assert!(replay.downcast_ref::<crate::merge_queue::QueueRefusal>().is_some());
        assert_eq!(effects(&f.forge, &c, "try", &reviewer(&f)).unwrap(), Some(EffectOutcome::Complete));
        assert_eq!(c.query_row("SELECT approved FROM merge_queue WHERE id = ?1", [queued[0].id], |r| r.get::<_, String>(0)).unwrap(), head);
        assert_eq!(c.query_row("SELECT COUNT(*) FROM auto_review_queue_effects", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        let audit = crate::audit::read(&f.bare).unwrap().0;
        assert!(audit.lines().filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok()).any(|v| v["event"] == "review" && v["sha"] == head));
        assert_eq!(effects(&f.forge, &c, "try", &reviewer(&f)).unwrap(), None);
    }

    #[test]
    fn unsignable_human_only_change_completes_without_queueing() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"reviewer\"]\n");
        f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\"x.txt\"]\n");
        let (c, head, review) = prepare_body(&f, "approve", &"x".repeat(410_000));
        ci(&f, &head, "pass");
        note(&f.forge, &c, "try", &review).unwrap();
        document(&f.forge, &c, "try").unwrap();
        let (id, _) = storage::pending_effect(&c, "try").unwrap().unwrap();
        let first = crate::merge_queue::add_when_green_auto(&f.forge, &reviewer(&f), "r", "refs/heads/agent/x", &head, None, id).unwrap_err();
        assert!(first.downcast_ref::<crate::merge_queue::QueueRefusal>().is_some());
        // Even if policy later allows it, replay after the persisted refusal never queues it.
        f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = []\n");
        assert_eq!(effects(&f.forge, &c, "try", &reviewer(&f)).unwrap(), Some(EffectOutcome::Complete));
        assert!(!crate::merge_queue::queued_refs(&f.forge.root, "r").contains("refs/heads/agent/x"));
        assert_eq!(c.query_row("SELECT COUNT(*) FROM auto_review_queue_effects", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        let audit = crate::audit::read(&f.bare).unwrap().0;
        assert!(audit.lines().filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok()).any(|v| v["event"] == "review" && v["sha"] == head));
        assert_eq!(effects(&f.forge, &c, "try", &reviewer(&f)).unwrap(), None);
    }

    #[test]
    fn refused_approval_wakes_even_if_an_old_queue_entry_remains() {
        let f = crate::testfx::fx();
        let id = "spiffe://t/z/dev/a/dev1";
        let (url, got, asked) = crate::testfx::fake_gateway_principals(crate::testfx::PrincipalsReply::Answer(json!({
            "principals": [{"id":id, "state":"hibernated"}]
        })));
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let branch = "agent/mf-9-x";
        let full = format!("refs/heads/{branch}");
        let head = f.commit(branch, Some("main"), "x.txt");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", crate::wake::WICKET, id).unwrap();
        crate::store::set_branch_owner(&c, "r", &full, "dev1").unwrap();
        crate::merge_queue::add(&f.forge, &f.owner, "r", &[branch.into()], true).unwrap();
        let review = crate::base::Review { verdict: "approve".into(), actor: "reviewer".into(), role: crate::config::Role::Agent,
            on_behalf_of: None, sha: head.clone(), at: "2026-12-30T10:00:00Z".into(), comments: None, replaces: None, carried_from: None };
        let publication = Publication { repo: "r".into(), git_ref: full, head, request_id: "request".into(), review };
        notify(&f.forge, &publication, true).unwrap();
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "refusal must wake the owner");
        assert_eq!(sent[0]["to"], id);
        assert!(asked.lock().unwrap().is_empty(), "a refusal must not use a quiet notice");
    }

    #[test]
    fn changes_effect_completes_without_queueing() {
        let f = crate::testfx::fx();
        let (c, head, review) = prepare_verdict(&f, "changes");
        ci(&f, &head, "pass");
        note(&f.forge, &c, "try", &review).unwrap();
        document(&f.forge, &c, "try").unwrap();
        assert_eq!(effects(&f.forge, &c, "try", &reviewer(&f)).unwrap(), Some(EffectOutcome::Complete));
        assert_eq!(c.query_row("SELECT COUNT(*) FROM auto_review_queue_effects", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        assert_eq!(effects(&f.forge, &c, "try", &reviewer(&f)).unwrap(), None);
    }

    #[test]
    fn effects_replay_after_queue_commit_respects_later_dequeue() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"reviewer\"]\n");
        let (c, head, review) = prepare(&f);
        ci(&f, &head, "pass");
        note(&f.forge, &c, "try", &review).unwrap();
        document(&f.forge, &c, "try").unwrap();
        let (id, _) = storage::pending_effect(&c, "try").unwrap().unwrap();
        let seen = f.forge.reviews(&f.bare, &head).unwrap().iter().position(|r| r == &review).unwrap() + 1;
        let mark = crate::merge_queue::ReviewMark { sha: head.clone(), seen: seen as i64 };
        let (added, _) = crate::merge_queue::add_when_green_auto(&f.forge, &reviewer(&f), "r", "refs/heads/agent/x", &head, Some(mark), id).unwrap();
        c.execute("UPDATE merge_queue SET state = 'dropped' WHERE id = ?1", [added[0].id]).unwrap();
        assert_eq!(effects(&f.forge, &c, "try", &reviewer(&f)).unwrap(), Some(EffectOutcome::Complete));
        assert_eq!(c.query_row("SELECT COUNT(*) FROM merge_queue WHERE repo = 'r' AND state = 'queued'", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }

    #[test]
    fn effects_without_reviewers_do_not_add_a_new_queue_entry() {
        let f = crate::testfx::fx();
        let (c, head, review) = prepare(&f);
        ci(&f, &head, "pass");
        note(&f.forge, &c, "try", &review).unwrap();
        document(&f.forge, &c, "try").unwrap();
        assert_eq!(effects(&f.forge, &c, "try", &reviewer(&f)).unwrap(), Some(EffectOutcome::Complete));
        assert!(!crate::merge_queue::queued_refs(&f.forge.root, "r").contains("refs/heads/agent/x"));
        assert!(storage::pending_effect(&c, "try").unwrap().is_none());
    }

    #[test]
    fn existing_queue_renewal_is_atomic_and_does_not_revive_a_drop() {
        let f = crate::testfx::fx();
        let (c, head, mut review) = prepare(&f);
        review.role = crate::config::Role::Owner; // The normal path counts owner approvals without configured reviewers.
        ci(&f, &head, "pass");
        note(&f.forge, &c, "try", &review).unwrap();
        document(&f.forge, &c, "try").unwrap();
        let queued = crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/x".into()], false).unwrap();
        let old = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
        c.execute("UPDATE merge_queue SET approved = ?1 WHERE id = ?2", rusqlite::params![old, queued[0].id]).unwrap();
        let (attempt, _) = storage::pending_effect(&c, "try").unwrap().unwrap();
        let mark = crate::merge_queue::ReviewMark { sha: head.clone(), seen: 1 };
        c.execute_batch("CREATE TRIGGER fail_renewal BEFORE INSERT ON auto_review_queue_effects BEGIN SELECT RAISE(FAIL, 'simulated'); END;").unwrap();
        assert!(crate::merge_queue::approved_while_queued_auto(&f.forge, "r", "refs/heads/agent/x", &head, "reviewer", &mark, attempt).is_err());
        assert_eq!(c.query_row("SELECT approved FROM merge_queue WHERE id = ?1", [queued[0].id], |r| r.get::<_, String>(0)).unwrap(), old);
        c.execute_batch("DROP TRIGGER fail_renewal;").unwrap();
        assert!(crate::merge_queue::approved_while_queued_auto(&f.forge, "r", "refs/heads/agent/x", &head, "reviewer", &mark, attempt).unwrap());
        assert_eq!(c.query_row("SELECT approved FROM merge_queue WHERE id = ?1", [queued[0].id], |r| r.get::<_, String>(0)).unwrap(), head);
        c.execute("UPDATE merge_queue SET state = 'dropped' WHERE id = ?1", [queued[0].id]).unwrap();
        assert!(!crate::merge_queue::approved_while_queued_auto(&f.forge, "r", "refs/heads/agent/x", &head, "reviewer", &mark, attempt).unwrap());
        assert!(!crate::merge_queue::queued_refs(&f.forge.root, "r").contains("refs/heads/agent/x"));
    }

    #[test]
    fn queue_rechecks_changes_close_request_ci_and_head_after_publication() {
        for event in ["changes", "close", "request", "ci", "head", "draft"] {
            let f = crate::testfx::fx();
            let (c, head, review) = prepare(&f);
            ci(&f, &head, "pass");
            note(&f.forge, &c, "try", &review).unwrap();
            document(&f.forge, &c, "try").unwrap();
            let (attempt, _) = storage::pending_effect(&c, "try").unwrap().unwrap();
            match event {
                "changes" => { f.forge.review(&f.owner, "r", "agent/x", "changes", Some("fix it".into())).unwrap(); }
                "close" => { crate::review::close(&f.bare, "refs/heads/agent/x", &head, "owner").unwrap(); }
                "request" => {
                    let doc = crate::review::of_branch(&f.bare, "refs/heads/agent/x").unwrap().unwrap().2;
                    let mut request = doc.verdicts.iter().find(|r| r.verdict == "request").unwrap().clone();
                    request.at = "2025-01-01T00:00:00Z".into();
                    crate::review::record(&f.bare, "refs/heads/agent/x", &request).unwrap();
                }
                "ci" => ci(&f, &head, "fail"),
                "head" => { f.commit("agent/x", Some("agent/x"), "new.txt"); }
                "draft" => { f.forge.review_draft(&f.owner, "r", "agent/x", true).unwrap(); }
                _ => unreachable!(),
            }
            let result = crate::merge_queue::add_when_green_auto(&f.forge, &reviewer(&f), "r", "refs/heads/agent/x", &head, None, attempt);
            assert!(result.is_err(), "{event} must block the automatic queue action");
            assert!(!crate::merge_queue::queued_refs(&f.forge.root, "r").contains("refs/heads/agent/x"));
        }
    }

    #[test]
    fn effects_do_not_queue_after_competing_changes() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"reviewer\"]\n");
        let (c, head, review) = prepare(&f);
        ci(&f, &head, "pass");
        note(&f.forge, &c, "try", &review).unwrap();
        document(&f.forge, &c, "try").unwrap();
        f.forge.review(&f.owner, "r", "agent/x", "changes", Some("fix it".into())).unwrap();
        assert_eq!(effects(&f.forge, &c, "try", &reviewer(&f)).unwrap(), Some(EffectOutcome::Superseded));
        assert!(!crate::merge_queue::queued_refs(&f.forge.root, "r").contains("refs/heads/agent/x"));
    }

    #[test]
    fn opting_out_blocks_pending_effect_completion() {
        let f = crate::testfx::fx();
        let (c, head, review) = prepare(&f);
        ci(&f, &head, "pass");
        note(&f.forge, &c, "try", &review).unwrap();
        document(&f.forge, &c, "try").unwrap();
        let (attempt, _) = storage::pending_effect(&c, "try").unwrap().unwrap();
        storage::own_reviewer(&c, "r", "refs/heads/agent/x", &head, 5).unwrap();
        assert!(storage::pending_effect(&c, "try").unwrap().is_none());
        assert!(!storage::finish_effect(&c, attempt, false).unwrap());
    }

    #[test]
    fn competing_verdict_after_note_suppresses_document_repair() {
        let f = crate::testfx::fx();
        let (c, head, review) = prepare(&f);
        ci(&f, &head, "pass");
        assert_eq!(note(&f.forge, &c, "try", &review).unwrap(), Some(PublicationOutcome::Recorded));
        f.forge.review(&f.owner, "r", "agent/x", "changes", Some("fix it".into())).unwrap();
        assert_eq!(document(&f.forge, &c, "try").unwrap(), Some(DocumentOutcome::Superseded));
        let doc = crate::review::of_branch(&f.bare, "refs/heads/agent/x").unwrap().unwrap().2;
        assert!(!doc.verdicts.contains(&review));
        assert_eq!(doc.verdicts.last().unwrap().verdict, "changes");
    }

    #[test]
    fn head_move_and_human_changes_never_get_automatic_verdicts() {
        for moved in [true, false] {
            let f = crate::testfx::fx();
            let (c, head, review) = prepare(&f);
            ci(&f, &head, "pass");
            if moved { f.commit("agent/x", Some("agent/x"), "new.txt"); }
            else { f.forge.review(&f.owner, "r", "agent/x", "changes", Some("fix it".into())).unwrap(); }
            assert_eq!(note(&f.forge, &c, "try", &review).unwrap(), Some(PublicationOutcome::Superseded));
            let note = crate::git::note_show(&f.bare, crate::base::REVIEW_NOTES, &head).unwrap().unwrap();
            assert!(!serde_json::from_str::<Vec<crate::base::Review>>(&note).unwrap().contains(&review));
        }
    }
}
