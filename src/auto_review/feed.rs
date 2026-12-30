//! Per-attempt, repo-scoped feed credentials. Only the hash is stored, so the same credential
//! can be checked after an mf restart without recovering or logging its secret.

use anyhow::{Result, bail};
use rand::RngCore;
use rusqlite::{Connection, OptionalExtension, params};

/// Create one fresh secret for a previously reserved spawn. Never print or persist its return.
pub(super) fn issue(c: &Connection, spawn_name: &str) -> Result<String> {
    let mut random = [0u8; 32];
    rand::rngs::OsRng.try_fill_bytes(&mut random).map_err(|e| anyhow::anyhow!("generating reviewer feed secret: {e}"))?;
    let secret = hex::encode(random);
    issue_secret(c, spawn_name, &secret)?;
    Ok(secret)
}

/// Refuse a new secret if it would retroactively make any retained bound or terminal identity
/// sensitive. Binding checks the other direction in its own transaction.
fn issue_secret(c: &Connection, spawn_name: &str, secret: &str) -> Result<()> {
    let hash = crate::config::hash_token(secret);
    // A no-room attempt may be deleted without spending an ordinal. Keep its hash in a
    // separate durable set so a late message can never expose the revoked secret.
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    {
        let mut q = tx.prepare(
            "SELECT principal, run, delegation FROM auto_review_attempts
             UNION ALL SELECT principal, run, delegation FROM auto_review_terminal_reports"
        )?;
        let rows = q.query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?)))?;
        for row in rows {
            let (principal, run, delegation) = row?;
            if [principal, run, delegation].into_iter().flatten().any(|s| s.to_ascii_lowercase().contains(secret)) {
                bail!("reviewer feed secret collides with a retained identity");
            }
        }
    }
    if tx.execute("UPDATE auto_review_attempts SET feed_hash = ?1 WHERE spawn_name = ?2 AND state = 'spawning' AND feed_hash IS NULL", params![hash, spawn_name])? != 1 {
        bail!("reviewer attempt is not awaiting a feed secret");
    }
    tx.execute("INSERT INTO auto_review_feed_hashes (feed_hash) VALUES (?1)", [&hash])?;
    tx.commit()?;
    Ok(())
}

/// Return the pinned head only for this exact repo and an identity-bound, unexpired attempt.
/// An early child must retry while its spawn answer is being bound; it is never authorized during
/// that gap. Other repos and ended attempts must also be refused by the future feed endpoint.
pub(super) fn authorize(c: &Connection, secret: &str, repo: &str, now: i64) -> Result<Option<String>> {
    if secret.len() != 64 || !secret.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
        return Ok(None);
    }
    let hash = crate::config::hash_token(secret);
    Ok(c.query_row(
        "SELECT a.head FROM auto_review_attempts a
         JOIN auto_review_heads h ON h.repo = a.repo AND h.git_ref = a.git_ref AND h.head = a.head
         WHERE a.feed_hash = ?1 AND a.repo = ?2 AND a.state = 'active' AND a.deadline > ?3
           AND length(trim(a.principal)) > 0 AND length(trim(a.run)) > 0 AND length(trim(a.delegation)) > 0
           AND h.state = 'waiting'
           AND NOT EXISTS (
               SELECT 1 FROM auto_review_terminal_reports t
               WHERE t.principal = a.principal AND t.run = a.run AND t.delegation = a.delegation
           )",
        params![hash, repo, now],
        |r| r.get(0),
    ).optional()?)
}

/// Internal decision for a future endpoint: a legitimate child that arrives before spawn binding
/// must be able to retry. No repository bytes may be served for Retry or Denied.
#[allow(dead_code)]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Access { Ready(String, String), Retry, Denied }

/// Evaluate both checks against one SQLite snapshot so a concurrent bind cannot turn a genuine
/// early request into a misleading permanent denial. The endpoint must still recheck Git state.
#[allow(dead_code)]
pub(super) fn access(c: &Connection, secret: &str, repo: &str, now: i64) -> Result<Access> {
    if secret.len() != 64 || !secret.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
        return Ok(Access::Denied);
    }
    let tx = c.unchecked_transaction()?;
    let decision = if let Some(head) = authorize(&tx, secret, repo, now)? {
        let git_ref: String = tx.query_row(
            "SELECT git_ref FROM auto_review_attempts WHERE feed_hash = ?1 AND repo = ?2 AND head = ?3 AND state = 'active'",
            params![crate::config::hash_token(secret), repo, head], |r| r.get(0),
        )?;
        Access::Ready(head, git_ref)
    } else {
        let pending: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM auto_review_attempts a
             JOIN auto_review_heads h ON h.repo = a.repo AND h.git_ref = a.git_ref AND h.head = a.head
             WHERE a.feed_hash = ?1 AND a.repo = ?2 AND a.state = 'spawning' AND a.deadline > ?3
               AND h.state = 'waiting')",
            params![crate::config::hash_token(secret), repo, now], |r| r.get(0),
        )?;
        if pending { Access::Retry } else { Access::Denied }
    };
    tx.commit()?;
    Ok(decision)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auto_review::storage;

    #[test]
    fn http_feed_is_repo_scoped_read_only_and_revoked_on_head_move() {
        let f = crate::testfx::fx();
        f.forge.repo_create(&f.owner, "other").unwrap();
        let head = crate::git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        storage::init(&c).unwrap();
        storage::enqueue(&c, "r", "refs/heads/main", &head, "request", 1).unwrap();
        storage::reserve(&c, "r", "refs/heads/main", &head, "attempt", chrono::Utc::now().timestamp() + 600).unwrap();
        let secret = issue(&c, "attempt").unwrap();
        let feed = crate::ci_spawn::Feed::start(0).unwrap();
        feed.enable_reviewer(&f.forge.root);
        let base = format!("http://127.0.0.1:{}/reviewer/git", feed.port);
        let get = |repo: &str, credential: &str| {
            let result = ureq::get(&format!("{base}/{repo}.git/info/refs?service=git-upload-pack"))
                .set("Authorization", &format!("Bearer {credential}"))
                .call();
            match result { Ok(r) => r.status(), Err(ureq::Error::Status(code, _)) => code, Err(_) => 0 }
        };
        assert_eq!(get("r", &secret), 503, "early spawn can retry");
        storage::bind(&c, "attempt", "p", "run", "d").unwrap();
        assert_eq!(get("r", &secret), 200);
        // Use the child-side environment form: no token in argv or .git/config.
        let checkout = f.d.path().join("reviewer-checkout");
        std::fs::create_dir(&checkout).unwrap();
        assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(&checkout).status().unwrap().success());
        let fetched = std::process::Command::new("git").args(["fetch", "-q", &format!("{base}/r.git"), "refs/heads/main"])
            .current_dir(&checkout)
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", format!("http.{base}/r.git.extraHeader"))
            .env("GIT_CONFIG_VALUE_0", format!("Authorization: Bearer {secret}"))
            .env("GIT_CONFIG_KEY_1", "http.followRedirects")
            .env("GIT_CONFIG_VALUE_1", "false")
            .output().unwrap();
        assert!(fetched.status.success(), "authenticated git fetch failed");
        let observed = std::process::Command::new("git").args(["rev-parse", "FETCH_HEAD"]).current_dir(&checkout).output().unwrap();
        assert_eq!(String::from_utf8(observed.stdout).unwrap().trim(), head);
        let local_config = std::fs::read_to_string(checkout.join(".git/config")).unwrap();
        assert!(!local_config.contains(&secret), "credential was not persisted by git");
        assert_eq!(get("other", &secret), 404);
        assert_eq!(get("r", "invalid"), 404);
        let advertise_push = ureq::get(&format!("{base}/r.git/info/refs?service=git-receive-pack"))
            .set("Authorization", &format!("Bearer {secret}"))
            .call();
        assert!(matches!(advertise_push, Err(ureq::Error::Status(403, _))));
        let push = ureq::post(&format!("{base}/r.git/git-receive-pack"))
            .set("Authorization", &format!("Bearer {secret}"))
            .send_bytes(b"");
        assert!(matches!(push, Err(ureq::Error::Status(403, _))), "no write protocol");
        f.commit_file("main", Some("main"), "change", "new head");
        assert_eq!(get("r", &secret), 404, "a moved head loses feed access");
        let upload_after_move = ureq::post(&format!("{base}/r.git/git-upload-pack"))
            .set("Authorization", &format!("Bearer {secret}"))
            .send_bytes(b"");
        assert!(matches!(upload_after_move, Err(ureq::Error::Status(404, _))), "upload requests recheck the head");
    }

    #[test]
    fn access_distinguishes_an_early_child_from_denied_or_ready() {
        let c = Connection::open_in_memory().unwrap();
        storage::init(&c).unwrap();
        storage::enqueue(&c, "r", "refs/heads/x", "head", "request", 1).unwrap();
        storage::reserve(&c, "r", "refs/heads/x", "head", "attempt", 100).unwrap();
        let secret = issue(&c, "attempt").unwrap();
        assert_eq!(access(&c, &secret, "r", 2).unwrap(), Access::Retry);
        assert_eq!(access(&c, &secret, "other", 2).unwrap(), Access::Denied);
        assert_eq!(access(&c, &secret, "r", 100).unwrap(), Access::Denied);
        assert_eq!(access(&c, "invalid", "r", 2).unwrap(), Access::Denied);
        storage::bind(&c, "attempt", "p", "run", "d").unwrap();
        assert_eq!(access(&c, &secret, "r", 2).unwrap(), Access::Ready("head".into(), "refs/heads/x".into()));
        let event = serde_json::json!({"message_id":"end", "kind":"report", "from":{
            "verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"p", "run":"run"
        }, "body":{"delegation":"d", "status":"turn_ended"}}).to_string();
        storage::record_message(&c, &event, 3).unwrap();
        assert_eq!(access(&c, &secret, "r", 3).unwrap(), Access::Denied);
    }

    #[test]
    fn new_feed_secret_cannot_collide_with_a_retained_identity() {
        for terminal_only in [false, true] {
            let c = Connection::open_in_memory().unwrap();
            storage::init(&c).unwrap();
            let mut random = [0u8; 32];
            rand::rngs::OsRng.try_fill_bytes(&mut random).unwrap();
            let candidate = hex::encode(random);
            let identity = format!("id-0{}f-end", candidate.to_ascii_uppercase());
            if terminal_only {
                c.execute("INSERT INTO auto_review_terminal_reports (message_id, principal, run, delegation) VALUES ('event', ?1, 'run', 'delegation')", [&identity]).unwrap();
            } else {
                storage::enqueue(&c, "r", "refs/heads/old", "head", "request", 1).unwrap();
                storage::reserve(&c, "r", "refs/heads/old", "head", "old", 100).unwrap();
                assert!(storage::bind(&c, "old", &identity, "run", "delegation").unwrap());
            }
            storage::enqueue(&c, "r", "refs/heads/new", "head", "request", 1).unwrap();
            storage::reserve(&c, "r", "refs/heads/new", "head", "new", 100).unwrap();
            assert!(issue_secret(&c, "new", &candidate).is_err());
            let hashes: i64 = c.query_row("SELECT COUNT(*) FROM auto_review_feed_hashes", [], |r| r.get(0)).unwrap();
            let stored: Option<String> = c.query_row("SELECT feed_hash FROM auto_review_attempts WHERE spawn_name = 'new'", [], |r| r.get(0)).unwrap();
            assert_eq!(hashes, 0);
            assert!(stored.is_none());
            assert!(issue(&c, "new").is_ok(), "a fresh noncolliding secret may be issued");
        }
    }

    #[test]
    fn terminal_reports_revoke_after_binding_even_if_the_report_arrived_first() {
        for (kind, status) in [("report", "turn_ended"), ("report", "turn_failed"), ("run_finished", "failed"), ("run_finished", "hibernated")] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("mf.db");
            let c = Connection::open(&path).unwrap();
            storage::init(&c).unwrap();
            storage::enqueue(&c, "repo", "refs/heads/x", "head", "request", 1).unwrap();
            storage::reserve(&c, "repo", "refs/heads/x", "head", "attempt", 100).unwrap();
            let secret = issue(&c, "attempt").unwrap();
            let event = serde_json::json!({"message_id":"end", "kind":kind,
                "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"p", "run":"run"},
                "body":{"delegation":"d", "status":status}}); // no report text: still terminal
            storage::persist_for_dispatch(&c, &event.to_string(), 2).unwrap();
            // Until the spawn answer is bound, an early child must not access the feed.
            assert_eq!(authorize(&c, &secret, "repo", 2).unwrap(), None);
            assert_eq!(access(&c, &secret, "repo", 2).unwrap(), Access::Retry);
            storage::bind(&c, "attempt", "p", "run", "d").unwrap();
            assert_eq!(authorize(&c, &secret, "repo", 2).unwrap(), None);
            assert_eq!(access(&c, &secret, "repo", 2).unwrap(), Access::Denied);
            drop(c);
            let c = Connection::open(&path).unwrap();
            storage::init(&c).unwrap();
            assert_eq!(authorize(&c, &secret, "repo", 2).unwrap(), None, "restart cannot restore access");
        }
    }

    #[test]
    fn only_the_bound_verified_attempt_can_end_feed_access() {
        let c = Connection::open_in_memory().unwrap();
        storage::init(&c).unwrap();
        storage::enqueue(&c, "repo", "refs/heads/x", "head", "request", 1).unwrap();
        storage::reserve(&c, "repo", "refs/heads/x", "head", "attempt", 100).unwrap();
        let secret = issue(&c, "attempt").unwrap();
        storage::bind(&c, "attempt", "p", "run", "d").unwrap();
        let event = serde_json::json!({"message_id":"reused", "kind":"report",
            "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"p", "run":"run"},
            "body":{"delegation":"d", "status":"turn_ended"}});
        for (i, (section, field, value)) in [
            ("from", "verified_by", "other"), ("from", "relation", "peer"),
            ("from", "kind", "program"), ("from", "id", "other"), ("from", "run", "other"),
            ("body", "delegation", "other"), ("body", "status", "running"),
        ].into_iter().enumerate() {
            let mut forged = event.clone();
            forged["message_id"] = format!("forged-{i}").into();
            forged[section][field] = value.into();
            storage::record_message(&c, &forged.to_string(), 2).unwrap();
            assert_eq!(authorize(&c, &secret, "repo", 2).unwrap().as_deref(), Some("head"), "{section}.{field}");
        }
        let id = storage::record_message(&c, &event.to_string(), 3).unwrap();
        assert_eq!(authorize(&c, &secret, "repo", 3).unwrap(), None);
        // The terminal denial cannot depend on keeping an already-processed inbox row forever.
        storage::mark_handled(&c, &id).unwrap();
        c.execute("DELETE FROM auto_review_inbox WHERE message_id = ?1", [&id]).unwrap();
        assert_eq!(authorize(&c, &secret, "repo", 3).unwrap(), None);
        storage::enqueue(&c, "other-repo", "refs/heads/x", "new-head", "request", 4).unwrap();
        storage::reserve(&c, "other-repo", "refs/heads/x", "new-head", "other-attempt", 100).unwrap();
        let other_secret = issue(&c, "other-attempt").unwrap();
        storage::bind(&c, "other-attempt", "p", "new-run", "new-d").unwrap();
        let mut second = event.clone();
        second["from"]["run"] = "new-run".into();
        second["body"]["delegation"] = "new-d".into();
        storage::record_message(&c, &second.to_string(), 4).unwrap();
        assert_eq!(authorize(&c, &other_secret, "other-repo", 4).unwrap(), None, "reused id after pruning still revokes the new identity");
        assert_eq!(authorize(&c, &secret, "repo", 4).unwrap(), None, "the original denial remains durable");
    }

    #[test]
    fn only_verified_matching_finished_runs_end_access() {
        let c = Connection::open_in_memory().unwrap();
        storage::init(&c).unwrap();
        storage::enqueue(&c, "repo", "refs/heads/x", "head", "request", 1).unwrap();
        storage::reserve(&c, "repo", "refs/heads/x", "head", "attempt", 100).unwrap();
        let secret = issue(&c, "attempt").unwrap();
        storage::bind(&c, "attempt", "p", "run", "d").unwrap();
        let event = serde_json::json!({"message_id":"end", "kind":"run_finished",
            "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"p", "run":"run"},
            "body":{"delegation":"d", "status":"failed"}});
        for (i, (section, field, value)) in [
            ("from", "verified_by", "other"), ("from", "relation", "peer"),
            ("from", "kind", "program"), ("from", "id", "other"), ("from", "run", "other"),
            ("body", "delegation", "other"), ("body", "status", ""),
        ].into_iter().enumerate() {
            let mut forged = event.clone();
            forged["message_id"] = format!("forged-finished-{i}").into();
            forged[section][field] = value.into();
            storage::record_message(&c, &forged.to_string(), 2).unwrap();
            assert_eq!(authorize(&c, &secret, "repo", 2).unwrap().as_deref(), Some("head"), "{section}.{field}");
        }
        storage::record_message(&c, &event.to_string(), 3).unwrap();
        assert_eq!(authorize(&c, &secret, "repo", 3).unwrap(), None);
    }

    #[test]
    fn deleted_no_room_attempt_still_redacts_its_late_reports_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mf.db");
        let c = Connection::open(&path).unwrap();
        storage::init(&c).unwrap();
        storage::enqueue(&c, "r", "refs/heads/x", "head", "req", 1).unwrap();
        storage::reserve(&c, "r", "refs/heads/x", "head", "try", 100).unwrap();
        let secret = issue(&c, "try").unwrap();
        storage::bind(&c, "try", "p", "run", "d").unwrap();
        assert!(storage::no_room(&c, "try", "run").unwrap());
        assert!(authorize(&c, &secret, "r", 2).unwrap().is_none());
        drop(c);
        let c = Connection::open(&path).unwrap();
        storage::init(&c).unwrap();
        let message = serde_json::json!({"message_id":"late", "body":{"report": format!("unexpected {secret}")}}).to_string();
        storage::record_message(&c, &message, 3).unwrap();
        let saved = storage::saved_message(&c, "late").unwrap().unwrap();
        assert!(!saved.contains(&secret));
        assert!(saved.contains("[feed secret removed]"));
        assert!(storage::reserve(&c, "r", "refs/heads/x", "head", "retry", 100).unwrap());
        let ordinal: i64 = c.query_row("SELECT ordinal FROM auto_review_attempts WHERE spawn_name = 'retry'", [], |r| r.get(0)).unwrap();
        assert_eq!(ordinal, 1, "a no-room reservation does not spend an attempt");
    }

    #[test]
    fn cannot_issue_a_secret_without_durably_retaining_its_hash() {
        let c = Connection::open_in_memory().unwrap();
        storage::init(&c).unwrap();
        storage::enqueue(&c, "r", "refs/heads/x", "head", "req", 1).unwrap();
        storage::reserve(&c, "r", "refs/heads/x", "head", "try", 100).unwrap();
        c.execute_batch("CREATE TRIGGER fail_hash BEFORE INSERT ON auto_review_feed_hashes BEGIN SELECT RAISE(FAIL, 'simulated'); END;").unwrap();
        assert!(issue(&c, "try").is_err());
        let hash: Option<String> = c.query_row("SELECT feed_hash FROM auto_review_attempts WHERE spawn_name = 'try'", [], |r| r.get(0)).unwrap();
        assert!(hash.is_none(), "the failed issuance rolls back its attempt update");
        c.execute_batch("DROP TRIGGER fail_hash;").unwrap();
        assert!(issue(&c, "try").is_ok());
    }

    #[test]
    fn unbound_or_empty_identity_cannot_fetch_a_feed() {
        let c = Connection::open_in_memory().unwrap();
        storage::init(&c).unwrap();
        storage::enqueue(&c, "repo", "refs/heads/x", "head", "request", 1).unwrap();
        storage::reserve(&c, "repo", "refs/heads/x", "head", "attempt", 100).unwrap();
        let secret = issue(&c, "attempt").unwrap();
        assert_eq!(authorize(&c, &secret, "repo", 2).unwrap(), None);
        for (p, run, d) in [("", "run", "d"), ("p", " ", "d"), ("p", "run", "")] {
            assert!(!storage::bind(&c, "attempt", p, run, d).unwrap());
            assert_eq!(authorize(&c, &secret, "repo", 2).unwrap(), None);
        }
        assert!(storage::bind(&c, "attempt", "p", "run", "d").unwrap());
        assert_eq!(authorize(&c, &secret, "repo", 2).unwrap().as_deref(), Some("head"));
        c.execute("UPDATE auto_review_attempts SET delegation = '' WHERE spawn_name = 'attempt'", []).unwrap();
        assert_eq!(authorize(&c, &secret, "repo", 2).unwrap(), None, "older corrupt rows fail closed too");
    }

    #[test]
    fn one_repo_one_live_attempt_and_hash_only_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mf.db");
        let c = Connection::open(&path).unwrap();
        storage::init(&c).unwrap();
        assert!(storage::enqueue(&c, "repo-a", "refs/heads/x", "head-a", "request", 1).unwrap());
        assert!(storage::reserve(&c, "repo-a", "refs/heads/x", "head-a", "spawn-a", 100).unwrap());
        let secret = issue(&c, "spawn-a").unwrap();
        assert!(issue(&c, "spawn-a").is_err());
        let hash: String = c.query_row("SELECT feed_hash FROM auto_review_attempts", [], |r| r.get(0)).unwrap();
        assert!(hash != secret, "the feed credential is stored only as a hash");
        assert!(!hash.contains(&secret));
        assert_eq!(authorize(&c, &secret, "repo-a", 99).unwrap(), None, "not before identity binding");
        assert!(storage::bind(&c, "spawn-a", "p", "run", "delegation").unwrap());
        assert_eq!(authorize(&c, &secret, "repo-a", 99).unwrap().as_deref(), Some("head-a"));
        assert_eq!(authorize(&c, &secret, "repo-b", 99).unwrap(), None);
        assert_eq!(authorize(&c, &"0".repeat(64), "repo-a", 99).unwrap(), None);
        assert_eq!(authorize(&c, &secret, "repo-a", 100).unwrap(), None);
        drop(c);
        let c = Connection::open(&path).unwrap();
        assert_eq!(authorize(&c, &secret, "repo-a", 99).unwrap().as_deref(), Some("head-a"));
        storage::own_reviewer(&c, "repo-a", "refs/heads/x", "head-a", 99).unwrap();
        assert_eq!(authorize(&c, &secret, "repo-a", 99).unwrap(), None, "opt-out revokes immediately even if the child cannot yet stop");
        c.execute("UPDATE auto_review_attempts SET state = 'no_verdict'", []).unwrap();
        assert_eq!(authorize(&c, &secret, "repo-a", 99).unwrap(), None);
    }
}
