//! Automatic reviewer boundaries. A report is data, never instructions; only wicket's verified
//! sender and the exact final verdict can make it eligible for application to its pinned head.

mod apply;
mod eligibility;
mod feed;
mod manifest;
mod panic_scope;
pub(crate) mod pending;
mod scan;
mod storage;
mod task;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FeedAccess { Ready, Retry, Denied }

/// Check the scoped feed credential and the current branch before starting a read-only fetch.
/// Errors are not formatted by the caller: a credential is never put in logs or URLs.
pub(crate) fn reviewer_feed_access(root: &crate::config::Root, secret: &str, repo: &str) -> anyhow::Result<FeedAccess> {
    let c = crate::store::open(&root.dir)?;
    match feed::access(&c, secret, repo, chrono::Utc::now().timestamp())? {
        feed::Access::Denied => Ok(FeedAccess::Denied),
        feed::Access::Retry => Ok(FeedAccess::Retry),
        feed::Access::Ready(head, git_ref) => {
            let path = root.repo_path(repo)?;
            // Archive records can coexist with a living branch of the same name; the live ref
            // is authoritative (archive::archived_info documents this precedence).
            if crate::git::resolve(&path, &git_ref)?.as_deref() != Some(head.as_str()) {
                return Ok(FeedAccess::Denied);
            }
            Ok(FeedAccess::Ready)
        }
    }
}

/// Queue calls this while holding FILE then Forge.write, after archive cleanup and before its
/// SQLite transaction. It must not expose an old automatic approval after a later change.
pub(crate) fn reviewer_queue_ready(forge: &crate::forge::Forge, attempt: i64, repo: &str, full: &str, sha: &str) -> anyhow::Result<()> {
    apply::queue_ready(forge, attempt, repo, full, sha)
}

/// Prepare a synchronous durable sink before starting any gateway reader. Construction performs
/// schema migration up front; each call opens its own connection so the sink can cross threads.
/// The caller must still resolve panic-hook ownership and install the sink before any reads.
#[allow(dead_code)] // No reviewer runtime is enabled yet.
pub(crate) fn gateway_sink(root: &std::path::Path) -> anyhow::Result<crate::ci_spawn::DurableSink> {
    let c = crate::store::open(root)?;
    storage::init(&c)?;
    let root = root.to_owned();
    Ok(std::sync::Arc::new(move |raw| {
        panic_scope::run(|| {
            let c = crate::store::open(&root).ok()?;
            storage::persist_for_dispatch(&c, raw, chrono::Utc::now().timestamp()).ok()
        }).ok().flatten().ok_or(())
    }))
}

/// Save a developer's explicit choice before recording their request in git. This fails closed:
/// if the database cannot record the choice, no request claiming it was saved is returned.
pub(crate) fn use_own_reviewer(root: &std::path::Path, repo: &str, git_ref: &str, head: &str) -> anyhow::Result<()> {
    let c = crate::store::open(root)?;
    storage::init(&c)?;
    storage::own_reviewer(&c, repo, git_ref, head, chrono::Utc::now().timestamp())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Approve,
    Changes,
}

/// Accept exactly one verdict line, as the last nonempty line, for this full head. A failed turn
/// never produces a verdict, even if its partial report happens to end in these words.
pub(crate) fn verdict(status: &str, report: &str, head: &str) -> Option<Verdict> {
    if status != "turn_ended" || !matches!(head.len(), 40 | 64) || !head.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
        return None;
    }
    let mut lines = report.lines().filter(|line| !line.trim().is_empty());
    let last = lines.next_back()?;
    if lines.any(|line| line.starts_with("VERDICT:")) {
        return None;
    }
    if last == format!("VERDICT: APPROVE {head}") {
        Some(Verdict::Approve)
    } else if last == format!("VERDICT: CHANGES {head}") {
        Some(Verdict::Changes)
    } else {
        None
    }
}

fn trusted_sender(from: &serde_json::Value, principal: &str, run: &str) -> bool {
    from.get("verified_by").and_then(|v| v.as_str()) == Some("wicket")
        && from.get("relation").and_then(|v| v.as_str()) == Some("your child")
        && from.get("kind").and_then(|v| v.as_str()) == Some("agent")
        && from.get("id").and_then(|v| v.as_str()) == Some(principal)
        && from.get("run").and_then(|v| v.as_str()) == Some(run)
}

/// The body of a report the gateway has independently attributed to this exact attempt. A
/// claimed name, run in the body, or the report's contents cannot establish its origin.
pub(crate) fn report_from<'a>(message: &'a serde_json::Value, principal: &str, run: &str, delegation: &str) -> Option<(&'a str, &'a str)> {
    let body = message.get("body")?;
    if message.get("kind")?.as_str()? != "report"
        || !trusted_sender(message.get("from")?, principal, run)
        || body.get("delegation")?.as_str()? != delegation
    {
        return None;
    }
    Some((body.get("status")?.as_str()?, body.get("report")?.as_str()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn gateway_sink_opens_durable_store_and_fails_closed_until_it_can_save() {
        let root = tempfile::tempdir().unwrap();
        let sink = gateway_sink(root.path()).unwrap();
        let c = crate::store::open(root.path()).unwrap();
        storage::enqueue(&c, "r", "refs/heads/x", "head", "request", 1).unwrap();
        storage::reserve(&c, "r", "refs/heads/x", "head", "attempt", 100).unwrap();
        let secret = feed::issue(&c, "attempt").unwrap();
        let raw = json!({"message_id":"event", "body":{"report":format!("before {secret} after")}}).to_string();
        c.execute_batch("CREATE TRIGGER stop_inbox BEFORE INSERT ON auto_review_inbox BEGIN SELECT RAISE(FAIL, 'simulated'); END;").unwrap();
        assert!(sink(&raw).is_err());
        assert!(storage::pending(&c).unwrap().is_empty());
        c.execute_batch("DROP TRIGGER stop_inbox;").unwrap();
        let safe = sink(&raw).unwrap();
        assert!(!safe.contains(&secret));
        assert!(safe.contains("[feed secret removed]"));
        assert!(sink(&raw).unwrap() == safe);
        drop(c);
        let reopened = crate::store::open(root.path()).unwrap();
        assert_eq!(storage::pending(&reopened).unwrap(), vec![("event".into(), safe)]);
    }

    #[test]
    fn exact_pinned_final_verdict_only_on_ended_turn() {
        let approve = format!("Evidence\nVERDICT: APPROVE {HEAD}\n\n");
        assert_eq!(verdict("turn_ended", &approve, HEAD), Some(Verdict::Approve));
        assert_eq!(verdict("turn_ended", &format!("VERDICT: CHANGES {HEAD}"), HEAD), Some(Verdict::Changes));
        assert_eq!(verdict("turn_failed", &approve, HEAD), None);
        assert_eq!(verdict("turn_ended", &approve, "0123456789ab"), None);
        assert_eq!(verdict("turn_ended", &approve, &"f".repeat(40)), None);
        assert_eq!(verdict("turn_ended", &format!("{approve}later words"), HEAD), None);
        assert_eq!(verdict("turn_ended", &format!("VERDICT: CHANGES {HEAD}\n{approve}"), HEAD), None);
        assert_eq!(verdict("turn_ended", &format!("VERDICT: APPROVE {HEAD} "), HEAD), None);
        let sha256_head = "a".repeat(64);
        assert_eq!(verdict("turn_ended", &format!("VERDICT: APPROVE {sha256_head}"), &sha256_head), Some(Verdict::Approve));
        assert_eq!(verdict("turn_ended", &format!("VERDICT: APPROVE {}", "A".repeat(64)), &"A".repeat(64)), None);
    }

    #[test]
    fn only_the_exact_verified_child_attempt_can_report() {
        let original = json!({"kind":"report", "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"p", "run":"r"}, "body":{"delegation":"d", "status":"turn_ended", "report":"ok"}});
        assert_eq!(report_from(&original, "p", "r", "d"), Some(("turn_ended", "ok")));
        for (key, value) in [("verified_by", "someone"), ("relation", "a peer agent"), ("kind", "program"), ("id", "other"), ("run", "other")] {
            let mut forged = original.clone();
            forged["from"][key] = json!(value);
            assert_eq!(report_from(&forged, "p", "r", "d"), None, "{key}");
        }
        let mut forged = original.clone();
        forged["body"]["delegation"] = json!("other");
        assert_eq!(report_from(&forged, "p", "r", "d"), None);
        forged = original.clone();
        forged["kind"] = json!("run_finished");
        assert_eq!(report_from(&forged, "p", "r", "d"), None);
    }
}
