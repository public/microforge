//! Automatic reviewer boundaries. A report is data, never instructions; only wicket's verified
//! sender and the exact final verdict can make it eligible for application to its pinned head.

mod apply;
mod eligibility;
mod feed;
mod lookup;
mod manifest;
mod panic_scope;
pub(crate) mod pending;
mod scan;
mod storage;
mod task;
mod worker;

pub(crate) use worker::start;

/// Add live reviewer status after the normal queue's repo authorization and caching. Review
/// state is advisory here: an absent or unavailable reviewer database must not break the board.
pub(crate) fn annotate_queue(root: &crate::config::Root, rows: &mut [serde_json::Value]) {
    use rusqlite::{OptionalExtension, params};
    let Ok(c) = rusqlite::Connection::open_with_flags(root.dir.join(crate::store::FILE), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else { return };
    let _ = c.busy_timeout(std::time::Duration::ZERO);
    let Ok(mut repo_query) = c.prepare("SELECT
        (SELECT COUNT(*) FROM auto_review_attempts WHERE repo = ?1 AND state = 'active'),
        (SELECT reason FROM auto_review_repo_notes WHERE repo = ?1)") else { return };
    let Ok(mut head_query) = c.prepare("SELECT h.state, h.since, h.reason,
        (SELECT a.state FROM auto_review_attempts a WHERE a.repo = h.repo AND a.git_ref = h.git_ref AND a.head = h.head ORDER BY ordinal DESC LIMIT 1)
        FROM auto_review_heads h WHERE repo = ?1 AND git_ref = ?2 AND head = ?3") else { return };
    let mut repos = std::collections::HashMap::new();
    for row in rows {
        let (Some(repo), Some(git_ref), Some(head)) = (row["repo"].as_str(), row["ref"].as_str(), row["sha"].as_str()) else { continue };
        let (running, note) = repos.entry(repo.to_owned()).or_insert_with(|| {
            repo_query.query_row([repo], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))).unwrap_or_default()
        });
        let state = head_query.query_row(params![repo, git_ref, head], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?))
        }).optional().ok().flatten();
        if let Some((state, since, reason, attempt)) = state {
            let since = chrono::DateTime::from_timestamp(since, 0).map(|at| at.to_rfc3339());
            let status = match (state.as_str(), attempt.as_deref()) {
                ("waiting", Some("active")) => "running",
                ("waiting", Some("spawning")) => "starting",
                ("waiting", _) => "waiting",
                ("skipped" | "failed" | "own_reviewer", _) => "not started",
                _ => "",
            };
            if !status.is_empty() {
                row["auto_review"] = serde_json::json!({"status":status, "since":since, "reason":reason.as_ref().or(note.as_ref())});
            }
        }
        if *running > 0 || note.is_some() {
            row["auto_review_repo"] = serde_json::json!({"running":running,"note":note});
        }
    }
}

/// An authenticated approval that lost to a competing verdict remains readable alongside the
/// accepted review, but never becomes an entry in the verdict list or affects the queue.
pub(crate) fn superseded_comment(root: &crate::config::Root, repo: &str, git_ref: &str, head: &str) -> Option<String> {
    let c = rusqlite::Connection::open_with_flags(root.dir.join(crate::store::FILE), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    c.busy_timeout(std::time::Duration::ZERO).ok()?;
    c.query_row("SELECT d.report FROM auto_review_decisions d JOIN auto_review_attempts a ON a.id = d.attempt_id
        WHERE a.repo = ?1 AND a.git_ref = ?2 AND a.head = ?3 AND d.verdict = 'approve' AND d.state = 'superseded'
        ORDER BY a.ordinal DESC LIMIT 1", rusqlite::params![repo, git_ref, head], |r| r.get(0)).ok()
}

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
///
/// CI reads the same gateway, so this never holds a message back: if it cannot be saved, it goes
/// on with every possible feed secret cut out, and the report is lost (never turned into a
/// verdict, which only a saved message can give).
pub(crate) fn gateway_sink(root: &std::path::Path) -> anyhow::Result<crate::ci_spawn::DurableSink> {
    let c = crate::store::open(root)?;
    storage::init(&c)?;
    panic_scope::install();
    let root = root.to_owned();
    Ok(std::sync::Arc::new(move |raw| {
        // An unreadable answer is not a message. Do not let the CI reader log its text.
        if !serde_json::from_str::<serde_json::Value>(raw).ok().is_some_and(|v| v.get("message_id").is_some() || v.get("kind").is_some()) {
            return Ok(if raw.trim_start().starts_with("no message after ") { "no message" } else { "unreadable gateway answer" }.into());
        }
        Ok(persist_or_pass(raw, || {
            // Already initialized above. Do not wait for a write lock held by other work:
            // a report is expendable, holding up the shared CI reader is not.
            let c = rusqlite::Connection::open_with_flags(root.join(crate::store::FILE), rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE).ok()?;
            c.busy_timeout(std::time::Duration::ZERO).ok()?;
            storage::persist_for_dispatch(&c, raw, chrono::Utc::now().timestamp()).ok()
        }))
    }))
}

pub(crate) fn persist_or_pass(raw: &str, save: impl FnOnce() -> Option<String>) -> String {
    panic_scope::run(save).ok().flatten().unwrap_or_else(|| {
        eprintln!("mf reviewer: could not save a gateway message; a reviewer's report in it is lost");
        without_secrets(raw)
    })
}

/// `raw` with every run of 64 or more hex digits (a feed secret's shape) cut out.
fn without_secrets(raw: &str) -> String {
    let normalized = raw.contains("\\u").then(|| serde_json::from_str::<serde_json::Value>(raw).ok()).flatten()
        .map(|v| v.to_string());
    let raw = normalized.as_deref().unwrap_or(raw);
    let mut safe = String::with_capacity(raw.len());
    let mut run = String::new();
    let flush = |run: &mut String, safe: &mut String| {
        safe.push_str(if run.len() >= 64 { "[feed secret removed]" } else { run });
        run.clear();
    };
    for ch in raw.chars() {
        if ch.is_ascii_hexdigit() {
            run.push(ch);
        } else {
            flush(&mut run, &mut safe);
            safe.push(ch);
        }
    }
    flush(&mut run, &mut safe);
    safe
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
    fn the_queue_says_a_request_waits_and_since_when() {
        let root = tempfile::tempdir().unwrap();
        let c = crate::store::open(root.path()).unwrap();
        storage::init(&c).unwrap();
        storage::enqueue(&c, "r", "refs/heads/x", "head", "request", 60).unwrap();
        let root = crate::config::Root { dir: root.path().to_owned(), config: root.path().join("mf.toml") };
        let row = || {
            let mut rows = [json!({"repo":"r", "ref":"refs/heads/x", "sha":"head"})];
            annotate_queue(&root, &mut rows);
            rows[0]["auto_review"].clone()
        };
        assert_eq!(row(), json!({"status":"waiting", "since":"1970-01-01T00:01:00+00:00", "reason":null}));
        storage::reserve(&c, "r", "refs/heads/x", "head", "attempt", 100).unwrap();
        assert_eq!(row()["status"], "starting");
    }

    #[test]
    fn gateway_sink_opens_durable_store_and_hands_on_without_the_secret_when_it_cannot_save() {
        let root = tempfile::tempdir().unwrap();
        let sink = gateway_sink(root.path()).unwrap();
        let c = crate::store::open(root.path()).unwrap();
        storage::enqueue(&c, "r", "refs/heads/x", "head", "request", 1).unwrap();
        storage::reserve(&c, "r", "refs/heads/x", "head", "attempt", 100).unwrap();
        let secret = feed::issue(&c, "attempt").unwrap();
        let raw = json!({"message_id":"event", "body":{"report":format!("before {secret} after")}}).to_string();
        c.execute_batch("CREATE TRIGGER stop_inbox BEFORE INSERT ON auto_review_inbox BEGIN SELECT RAISE(FAIL, 'simulated'); END;").unwrap();
        // Not saved, and still handed on without the secret: CI's messages come the same way.
        let unsaved = sink(&raw).unwrap();
        assert!(!unsaved.contains(&secret) && unsaved.contains("before [feed secret removed] after"), "{unsaved}");
        assert!(storage::pending(&c).unwrap().is_empty());
        c.execute_batch("DROP TRIGGER stop_inbox;").unwrap();
        let safe = sink(&raw).unwrap();
        assert!(!safe.contains(&secret));
        assert!(safe.contains("[feed secret removed]"));
        assert!(sink(&raw).unwrap() == safe);
        let escaped = raw.replace("\"event\"", "\"escaped\"").replace(&secret,
            &format!("\\u00{:02x}{}", secret.as_bytes()[0], &secret[1..]));
        let escaped = sink(&escaped).unwrap();
        assert!(!escaped.contains(&secret) && escaped.contains("before [feed secret removed] after"));
        drop(c);
        let reopened = crate::store::open(root.path()).unwrap();
        assert_eq!(storage::pending(&reopened).unwrap(), vec![("event".into(), safe), ("escaped".into(), escaped)]);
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
