//! Durable automatic-review state. New tables only: an older mf can ignore them on rollback.
//! Gateway messages are redacted for feed secrets, then recorded before trying to interpret or
//! match them, including reports that race ahead of the spawn reply. Applying a verdict is a
//! separate, repeatable operation.

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

pub(super) fn init(c: &Connection) -> Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS auto_review_heads (
            repo TEXT NOT NULL, git_ref TEXT NOT NULL, head TEXT NOT NULL,
            request_id TEXT NOT NULL, since INTEGER NOT NULL,
            state TEXT NOT NULL, reason TEXT,
            PRIMARY KEY (repo, git_ref, head)
         );
         CREATE TABLE IF NOT EXISTS auto_review_attempts (
            id INTEGER PRIMARY KEY, repo TEXT NOT NULL, git_ref TEXT NOT NULL, head TEXT NOT NULL,
            ordinal INTEGER NOT NULL CHECK (ordinal BETWEEN 1 AND 2),
            spawn_name TEXT NOT NULL UNIQUE, state TEXT NOT NULL,
            principal TEXT, run TEXT, delegation TEXT, deadline INTEGER,
            continued INTEGER NOT NULL DEFAULT 0, feed_hash TEXT UNIQUE, reason TEXT,
            UNIQUE (repo, git_ref, head, ordinal)
         );
         CREATE TABLE IF NOT EXISTS auto_review_feed_hashes (feed_hash TEXT PRIMARY KEY);
         INSERT OR IGNORE INTO auto_review_feed_hashes (feed_hash)
            SELECT feed_hash FROM auto_review_attempts WHERE feed_hash IS NOT NULL;
         CREATE TABLE IF NOT EXISTS auto_review_inbox (
            message_id TEXT PRIMARY KEY, raw TEXT NOT NULL, raw_hash TEXT NOT NULL, received INTEGER NOT NULL,
            redacted INTEGER NOT NULL DEFAULT 0, handled INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS auto_review_decisions (
            attempt_id INTEGER PRIMARY KEY, message_id TEXT NOT NULL UNIQUE,
            operation_id TEXT NOT NULL UNIQUE, verdict TEXT NOT NULL,
            report TEXT NOT NULL, received INTEGER NOT NULL, state TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS auto_review_publications (
            repo TEXT NOT NULL, git_ref TEXT NOT NULL, head TEXT NOT NULL, request_id TEXT NOT NULL,
            attempt_id INTEGER NOT NULL UNIQUE, review_json TEXT NOT NULL, state TEXT NOT NULL,
            PRIMARY KEY (repo, git_ref, head, request_id)
         );
         CREATE TABLE IF NOT EXISTS auto_review_queue_effects (attempt_id INTEGER PRIMARY KEY);
         CREATE TABLE IF NOT EXISTS auto_review_queue_refusals (attempt_id INTEGER PRIMARY KEY);
         CREATE TABLE IF NOT EXISTS auto_review_terminal_reports (
            message_id TEXT NOT NULL, principal TEXT NOT NULL, run TEXT NOT NULL,
            delegation TEXT NOT NULL,
            PRIMARY KEY (message_id, principal, run, delegation)
         );
         CREATE INDEX IF NOT EXISTS auto_review_terminal_identity
            ON auto_review_terminal_reports (principal, run, delegation);
         CREATE TABLE IF NOT EXISTS auto_review_meta (name TEXT PRIMARY KEY);
         CREATE TABLE IF NOT EXISTS auto_review_stopped (spawn_name TEXT PRIMARY KEY);
         CREATE TABLE IF NOT EXISTS auto_review_repo_notes (repo TEXT PRIMARY KEY, reason TEXT NOT NULL);"
    )?;
    backfill_terminal_reports(c)?;
    Ok(())
}

/// An older database may already contain inbox messages. Build the index and mark it complete
/// in one transaction so an interrupted upgrade cannot grant a finished child access on restart.
fn backfill_terminal_reports(c: &Connection) -> Result<()> {
    // Immediate: a transaction that reads first can't wait for another writer, only fail.
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    let done: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM auto_review_meta WHERE name = 'terminal-index-v2')", [], |r| r.get(0))?;
    if !done {
        let mut unparseable = 0usize;
        {
            let mut q = tx.prepare("SELECT message_id, raw FROM auto_review_inbox")?;
            let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (id, raw) = row?;
                match serde_json::from_str(&raw) {
                    Ok(message) => index_terminal(&tx, &id, &message)?,
                    Err(_) => unparseable += 1,
                }
            }
        }
        tx.execute("INSERT INTO auto_review_meta (name) VALUES ('terminal-index-v2')", [])?;
        if unparseable > 0 { eprintln!("mf reviewer: {unparseable} older gateway answers could not be classified for terminal feed revocation; reconciliation is required"); }
    }
    tx.commit()?;
    Ok(())
}

const REDACTED: &str = "[feed secret removed]";

/// Remove matching secrets before any storage or logging, including uppercase and a secret inside
/// a longer hex run. Hashes remain after access ends so late reports and restarts are covered.
fn redact(c: &Connection, raw: &str) -> Result<(String, bool)> {
    let mut q = c.prepare("SELECT feed_hash FROM auto_review_feed_hashes")?;
    let hashes: std::collections::HashSet<String> = q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    if hashes.is_empty() { return Ok((raw.to_owned(), false)); }
    let bytes = raw.as_bytes();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if !bytes[at].is_ascii_hexdigit() { at += 1; continue; }
        let start = at;
        while at < bytes.len() && bytes[at].is_ascii_hexdigit() { at += 1; }
        if at - start < 64 { continue; }
        for i in start..=at - 64 {
            let candidate = raw[i..i + 64].to_ascii_lowercase();
            if hashes.contains(&crate::config::hash_token(&candidate)) {
                if let Some(last) = ranges.last_mut().filter(|last| i <= last.1) {
                    last.1 = i + 64;
                } else {
                    ranges.push((i, i + 64));
                }
            }
        }
    }
    if ranges.is_empty() { return Ok((raw.to_owned(), false)); }
    let mut safe = String::new();
    let mut from = 0;
    for (start, end) in ranges {
        safe.push_str(&raw[from..start]);
        safe.push_str(REDACTED);
        from = end;
    }
    safe.push_str(&raw[from..]);
    Ok((safe, true))
}

fn terminal_sender(from: &serde_json::Value) -> Option<(&str, &str)> {
    if from.get("verified_by")?.as_str()? != "wicket"
        || from.get("relation")?.as_str()? != "your child"
        || from.get("kind")?.as_str()? != "agent"
    {
        return None;
    }
    Some((from.get("id")?.as_str()?, from.get("run")?.as_str()?))
}

/// Terminal turns and a child's run ending deny its bound feed, independently of report text.
/// Only wicket-attributed agent children with the exact principal, run and delegation qualify.
fn terminal_identity(message: &serde_json::Value) -> Option<(&str, &str, &str)> {
    let (principal, run) = terminal_sender(message.get("from")?)?;
    let body = message.get("body")?;
    let status = body.get("status")?.as_str()?;
    match message.get("kind")?.as_str()? {
        "report" if matches!(status, "turn_ended" | "turn_failed") => {},
        "run_finished" if !status.is_empty() => {},
        _ => return None,
    }
    Some((principal, run, body.get("delegation")?.as_str()?))
}

fn index_terminal(c: &Connection, id: &str, message: &serde_json::Value) -> Result<()> {
    if let Some((principal, run, delegation)) = terminal_identity(message) {
        c.execute("INSERT OR IGNORE INTO auto_review_terminal_reports (message_id, principal, run, delegation) VALUES (?1, ?2, ?3, ?4)", params![id, principal, run, delegation])?;
    }
    Ok(())
}

/// The sanitized message and its terminal index are durable together before the next gateway
/// await. A repeated ID is accepted only when its original digest and sanitized bytes match.
pub(super) fn record_message(c: &Connection, raw: &str, received: i64) -> Result<String> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    // JSON can encode a hex digit as a Unicode escape. Normalize that form before
    // redacting, so a decoded report cannot reintroduce a credential.
    let normalized = raw.contains("\\u").then(|| serde_json::from_str::<serde_json::Value>(raw).ok()).flatten()
        .map(|v| v.to_string());
    let (safe, redacted) = redact(&tx, normalized.as_deref().unwrap_or(raw))?;
    let message = serde_json::from_str::<serde_json::Value>(&safe).ok();
    let raw_hash = hex::encode(Sha256::digest(raw.as_bytes()));
    let fallback = format!("sha256:{raw_hash}");
    let id = message.as_ref().and_then(|v| v.get("message_id")).and_then(|v| v.as_str())
        .filter(|id| !id.is_empty() && !(redacted && id.contains(REDACTED))).unwrap_or(&fallback);
    tx.execute("INSERT OR IGNORE INTO auto_review_inbox (message_id, raw, raw_hash, received, redacted) VALUES (?1, ?2, ?3, ?4, ?5)", params![id, safe, raw_hash, received, redacted])?;
    let (saved, saved_hash, was_redacted): (String, String, bool) = tx.query_row("SELECT raw, raw_hash, redacted FROM auto_review_inbox WHERE message_id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    if saved != safe || saved_hash != raw_hash || was_redacted != redacted {
        bail!("gateway message ID {id:?} was reused with different content");
    }
    if let Some(message) = message.as_ref() { index_terminal(&tx, id, message)?; }
    tx.commit()?;
    Ok(id.to_owned())
}

/// Persist before returning a sanitized answer for CI dispatch or logging. The gateway reader
/// retains its original pending answer on any failure; neither an error nor a panic is exposed.
#[allow(dead_code)] // The future gateway sink calls this before dispatch.
pub(super) fn persist_for_dispatch(c: &Connection, raw: &str, received: i64) -> std::result::Result<String, ()> {
    super::panic_scope::run(|| {
        let id = record_message(c, raw, received).ok()?;
        saved_message(c, &id).ok()?
    }).ok().flatten().ok_or(())
}

pub(super) fn pending(c: &Connection) -> Result<Vec<(String, String)>> {
    let mut q = c.prepare("SELECT message_id, raw FROM auto_review_inbox WHERE handled = 0 ORDER BY received, rowid")?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Mark only after any durable consequences are complete. Unknown messages can be marked only
/// after attempts have been reconciled, since a report can precede its spawn answer.
pub(super) fn mark_handled(c: &Connection, id: &str) -> Result<bool> {
    Ok(c.execute("UPDATE auto_review_inbox SET handled = 1 WHERE message_id = ?1 AND handled = 0", [id])? == 1)
}

pub(super) fn saved_message(c: &Connection, id: &str) -> Result<Option<String>> {
    Ok(c.query_row("SELECT raw FROM auto_review_inbox WHERE message_id = ?1", [id], |r| r.get(0)).optional()?)
}

/// An authenticated verdict is frozen once per attempt, independently of the gateway's message
/// ID. A repeated report with a new ID must not become a second forge operation. Replay means
/// only that the exact message was frozen earlier, not that it is still eligible to apply: every
/// apply or recovery must recheck opt-out, head, CI, archive and intervening human reviews.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Claim {
    Frozen,
    Replay,
    Ignored,
    Redacted,
    /// The authenticated ended report was late or its gateway time could not be established.
    Expired,
}

/// Every recorded verdict says which run gave it: its actor is only the repo's reviewer name.
pub(super) fn report_header(run: &str) -> String {
    format!("mf's automatic reviewer, run {run}:\n\n")
}

struct PendingAttempt {
    id: i64,
    head: String,
    principal: String,
    run: String,
    delegation: String,
    raw: String,
    received: i64,
    redacted: bool,
    state: String,
    deadline: Option<i64>,
}

// Only wicket's verified envelope time counts; a missing or malformed time fails closed.
fn report_before_deadline(message: &serde_json::Value, deadline: Option<i64>) -> bool {
    let sent = message.get("sent_at").and_then(|v| v.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).map(|t| t.timestamp());
    matches!((sent, deadline), (Some(sent), Some(deadline)) if sent < deadline)
}

pub(super) fn claim_verdict(c: &Connection, name: &str, message_id: &str) -> Result<Claim> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    let claim = claim_verdict_in(&tx, name, message_id)?;
    tx.commit()?;
    Ok(claim)
}

/// The caller owns the transaction, so deadline processing can first freeze every saved report
/// and then expire only the remaining attempts without racing the durable inbox.
fn claim_verdict_in(tx: &Connection, name: &str, message_id: &str) -> Result<Claim> {
    let attempt: Option<PendingAttempt> = tx.query_row(
        "SELECT a.id, a.head, a.principal, a.run, a.delegation, i.raw, i.received, i.redacted, a.state, a.deadline
         FROM auto_review_attempts a JOIN auto_review_inbox i ON i.message_id = ?2
         WHERE a.spawn_name = ?1 AND a.state IN ('active', 'decided')
           AND a.principal IS NOT NULL AND a.run IS NOT NULL AND a.delegation IS NOT NULL",
        params![name, message_id], |r| Ok(PendingAttempt {
            id: r.get(0)?, head: r.get(1)?, principal: r.get(2)?, run: r.get(3)?,
            delegation: r.get(4)?, raw: r.get(5)?, received: r.get(6)?, redacted: r.get(7)?, state: r.get(8)?, deadline: r.get(9)?,
        }),
    ).optional()?;
    let Some(PendingAttempt { id, head, principal, run, delegation, raw, received, redacted, state, deadline }) = attempt else { return Ok(Claim::Ignored) };
    let Ok(message) = serde_json::from_str::<serde_json::Value>(&raw) else { return Ok(Claim::Ignored) };
    let Some((status, report)) = super::report_from(&message, &principal, &run, &delegation) else { return Ok(Claim::Ignored) };
    if state == "decided" {
        let same: Option<()> = tx.query_row(
            "SELECT 1 FROM auto_review_decisions WHERE attempt_id = ?1 AND message_id = ?2", params![id, message_id], |_| Ok(())
        ).optional()?;
        return Ok(if same.is_some() { Claim::Replay } else { Claim::Ignored });
    }
    if redacted {
        return Ok(Claim::Redacted);
    }
    let Some(verdict) = super::verdict(status, report, &head) else { return Ok(Claim::Ignored) };
    // sent_at belongs to wicket's verified envelope, not the child's report body. A queued
    // on-time report may be read after a restart; missing or ambiguous timing cannot approve.
    if !report_before_deadline(&message, deadline) {
        return Ok(Claim::Expired);
    }
    let verdict = match verdict { super::Verdict::Approve => "approve", super::Verdict::Changes => "changes" };
    // The spawn name is unique per attempt and survives recovery. Its digest gives the Git-side
    // operation marker a stable name even if a restored database later reuses a numeric row ID.
    let operation = format!("auto-review:{}", hex::encode(Sha256::digest(name.as_bytes())));
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO auto_review_decisions (attempt_id, message_id, operation_id, verdict, report, received, state)
         SELECT a.id, ?2, ?3, ?4, ?5, ?6, 'frozen' FROM auto_review_attempts a
         JOIN auto_review_heads h ON h.repo = a.repo AND h.git_ref = a.git_ref AND h.head = a.head
         WHERE a.id = ?1 AND a.state = 'active' AND h.state = 'waiting'
           AND a.principal = ?7 AND a.run = ?8 AND a.delegation = ?9",
        params![id, message_id, operation, verdict, format!("{}{report}", report_header(&run)), received, principal, run, delegation],
    )? == 1;
    if inserted {
        if tx.execute("UPDATE auto_review_attempts SET state = 'decided' WHERE id = ?1 AND state = 'active'", [id])? != 1 {
            bail!("review attempt changed while freezing its verdict");
        }
        return Ok(Claim::Frozen);
    }
    Ok(Claim::Ignored)
}

struct PublicationCandidate {
    attempt: i64,
    repo: String,
    git_ref: String,
    head: String,
    request: String,
    state: String,
    verdict: String,
    report: String,
}

/// Save the exact forge review before the first Git write. This is one publication per head and
/// request, not per spawn attempt; retries return the original bytes and cannot change the actor,
/// timestamp, verdict or report. The caller must hold the Forge write lock before entering this
/// transaction, and must recheck opt-out and all live Git/CI guards when actually writing.
#[allow(dead_code)] // The verdict application path is not enabled yet.
pub(super) fn begin_publication(c: &Connection, name: &str, review: &crate::base::Review) -> Result<Option<crate::base::Review>> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    let candidate: Option<PublicationCandidate> = tx.query_row(
        "SELECT a.id, a.repo, a.git_ref, a.head, h.request_id, h.state, d.verdict, d.report
         FROM auto_review_attempts a JOIN auto_review_heads h ON h.repo = a.repo AND h.git_ref = a.git_ref AND h.head = a.head
         JOIN auto_review_decisions d ON d.attempt_id = a.id
         WHERE a.spawn_name = ?1 AND a.state = 'decided' AND d.state = 'frozen'", [name],
        |r| Ok(PublicationCandidate { attempt: r.get(0)?, repo: r.get(1)?, git_ref: r.get(2)?, head: r.get(3)?,
            request: r.get(4)?, state: r.get(5)?, verdict: r.get(6)?, report: r.get(7)? }),
    ).optional()?;
    let Some(PublicationCandidate { attempt, repo, git_ref, head, request, state, verdict, report }) = candidate else { return Ok(None) };
    if !matches!(state.as_str(), "waiting" | "publishing") { return Ok(None); }
    if review.sha != head || review.verdict != verdict || review.comments.as_deref() != Some(report.as_str())
        || review.replaces.is_some() || review.carried_from.is_some() {
        bail!("review does not match its frozen decision");
    }
    let raw = serde_json::to_string(review)?;
    tx.execute("INSERT OR IGNORE INTO auto_review_publications
        (repo, git_ref, head, request_id, attempt_id, review_json, state)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'publishing')", params![repo, git_ref, head, request, attempt, raw])?;
    let saved: Option<String> = tx.query_row("SELECT review_json FROM auto_review_publications
        WHERE repo = ?1 AND git_ref = ?2 AND head = ?3 AND request_id = ?4 AND attempt_id = ?5 AND state = 'publishing'",
        params![repo, git_ref, head, request, attempt], |r| r.get(0)).optional()?;
    let Some(saved) = saved else { return Ok(None) };
    tx.execute("UPDATE auto_review_heads SET state = 'publishing' WHERE repo = ?1 AND git_ref = ?2 AND head = ?3 AND state = 'waiting'", params![repo, git_ref, head])?;
    let saved = serde_json::from_str(&saved)?;
    tx.commit()?;
    Ok(Some(saved))
}

/// The note has been recorded (or already existed), the conditions became stale, or a transient
/// problem left publication to be retried. Queue and notification effects are separate work.
#[allow(dead_code)]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PublicationOutcome { Recorded, Superseded, Retry }

#[allow(dead_code)]
pub(super) struct Publication {
    pub repo: String,
    pub git_ref: String,
    pub head: String,
    pub request_id: String,
    pub review: crate::base::Review,
}

/// Run the single Git-note action while the SQLite write transaction protects the developer's
/// opt-out. The caller holds the Forge write lock first, matching the request path's lock order.
/// A crash after Git but before SQLite commit replays the exact saved review; the Git callback
/// must detect that exact event and recheck head, open review, CI and intervening verdicts.
#[allow(dead_code)] // The verdict application path is not enabled yet.
pub(super) fn publish_with<F>(c: &Connection, name: &str, action: F) -> Result<Option<PublicationOutcome>>
where F: FnOnce(&Publication) -> Result<PublicationOutcome> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    let row: Option<(i64, String, String, String, String, String)> = tx.query_row(
        "SELECT p.attempt_id, p.repo, p.git_ref, p.head, p.request_id, p.review_json FROM auto_review_publications p
         JOIN auto_review_attempts a ON a.id = p.attempt_id
         JOIN auto_review_heads h ON h.repo = p.repo AND h.git_ref = p.git_ref AND h.head = p.head
         WHERE a.spawn_name = ?1 AND p.state = 'publishing' AND h.state = 'publishing'", [name],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
    ).optional()?;
    let Some((attempt, repo, git_ref, head, request_id, raw)) = row else { return Ok(None) };
    let publication = Publication { repo, git_ref, head, request_id, review: serde_json::from_str(&raw)? };
    let outcome = action(&publication)?;
    let state = match outcome {
        PublicationOutcome::Recorded => Some("recorded"),
        PublicationOutcome::Superseded => Some("superseded"),
        PublicationOutcome::Retry => None,
    };
    if let Some(state) = state {
        tx.execute("UPDATE auto_review_publications SET state = ?1 WHERE attempt_id = ?2 AND state = 'publishing'", params![state, attempt])?;
        tx.execute("UPDATE auto_review_decisions SET state = ?1 WHERE attempt_id = ?2 AND state = 'frozen'", params![state, attempt])?;
        tx.execute("UPDATE auto_review_heads SET state = ?1 WHERE state = 'publishing' AND EXISTS
            (SELECT 1 FROM auto_review_attempts a WHERE a.id = ?2 AND a.repo = auto_review_heads.repo
             AND a.git_ref = auto_review_heads.git_ref AND a.head = auto_review_heads.head)", params![state, attempt])?;
    }
    tx.commit()?;
    Ok(Some(outcome))
}

/// The branch review ref is repaired, the original review was superseded, or repair needs retry.
#[allow(dead_code)]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum DocumentOutcome { Repaired, Superseded, Retry }

/// Repair the review document while serializing against opt-out. The caller holds the Forge
/// lock and checks all live Git state again; `Repaired` still requires the normal queue effects.
#[allow(dead_code)]
pub(super) fn repair_with<F>(c: &Connection, name: &str, action: F) -> Result<Option<DocumentOutcome>>
where F: FnOnce(&Publication) -> Result<DocumentOutcome> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    let row: Option<(i64, String, String, String, String, String)> = tx.query_row(
        "SELECT p.attempt_id, p.repo, p.git_ref, p.head, p.request_id, p.review_json FROM auto_review_publications p
         JOIN auto_review_attempts a ON a.id = p.attempt_id
         JOIN auto_review_heads h ON h.repo = p.repo AND h.git_ref = p.git_ref AND h.head = p.head
         WHERE a.spawn_name = ?1 AND p.state = 'recorded' AND h.state = 'recorded'", [name],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
    ).optional()?;
    let Some((attempt, repo, git_ref, head, request_id, raw)) = row else { return Ok(None) };
    let publication = Publication { repo, git_ref, head, request_id, review: serde_json::from_str(&raw)? };
    let outcome = action(&publication)?;
    let state = match outcome {
        DocumentOutcome::Repaired => Some("effects_pending"),
        DocumentOutcome::Superseded => Some("superseded"),
        DocumentOutcome::Retry => None,
    };
    if let Some(state) = state {
        tx.execute("UPDATE auto_review_publications SET state = ?1 WHERE attempt_id = ?2 AND state = 'recorded'", params![state, attempt])?;
        tx.execute("UPDATE auto_review_decisions SET state = ?1 WHERE attempt_id = ?2 AND state = 'recorded'", params![state, attempt])?;
        tx.execute("UPDATE auto_review_heads SET state = ?1 WHERE state = 'recorded' AND EXISTS
            (SELECT 1 FROM auto_review_attempts a WHERE a.id = ?2 AND a.repo = auto_review_heads.repo
             AND a.git_ref = auto_review_heads.git_ref AND a.head = auto_review_heads.head)", params![state, attempt])?;
    }
    tx.commit()?;
    Ok(Some(outcome))
}

/// A pending publication's exact saved review and queue-effect key. The queue path rechecks its
/// state transactionally: this read alone does not authorize an effect.
#[allow(dead_code)]
pub(super) fn pending_effect(c: &Connection, name: &str) -> Result<Option<(i64, Publication)>> {
    let row: Option<(i64, String, String, String, String, String)> = c.query_row(
        "SELECT p.attempt_id, p.repo, p.git_ref, p.head, p.request_id, p.review_json FROM auto_review_publications p
         JOIN auto_review_attempts a ON a.id = p.attempt_id
         JOIN auto_review_heads h ON h.repo = p.repo AND h.git_ref = p.git_ref AND h.head = p.head
         WHERE a.spawn_name = ?1 AND p.state = 'effects_pending' AND h.state = 'effects_pending'", [name],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
    ).optional()?;
    row.map(|(id, repo, git_ref, head, request_id, raw)| Ok((id, Publication {
        repo, git_ref, head, request_id, review: serde_json::from_str(&raw)?,
    }))).transpose()
}

/// Claim completion once, only while the exact publication still owns the head. A subsequent
/// best-effort wake can be lost on a crash but cannot be sent twice by concurrent replayers.
#[allow(dead_code)]
pub(super) fn finish_effect(c: &Connection, attempt: i64, queue_required: bool) -> Result<bool> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    if queue_required {
        let recorded: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM auto_review_queue_effects WHERE attempt_id = ?1)", [attempt], |r| r.get(0))?;
        if !recorded { bail!("automatic review queue effect is not recorded"); }
    }
    let changed = tx.execute("UPDATE auto_review_publications SET state = 'complete'
        WHERE attempt_id = ?1 AND state = 'effects_pending' AND EXISTS
        (SELECT 1 FROM auto_review_heads h WHERE h.repo = auto_review_publications.repo
         AND h.git_ref = auto_review_publications.git_ref AND h.head = auto_review_publications.head
         AND h.state = 'effects_pending')", [attempt])?;
    if changed == 1 {
        tx.execute("UPDATE auto_review_decisions SET state = 'complete' WHERE attempt_id = ?1 AND state = 'effects_pending'", [attempt])?;
        tx.execute("UPDATE auto_review_heads SET state = 'complete' WHERE state = 'effects_pending' AND EXISTS
            (SELECT 1 FROM auto_review_attempts a WHERE a.id = ?1 AND a.repo = auto_review_heads.repo
             AND a.git_ref = auto_review_heads.git_ref AND a.head = auto_review_heads.head)", [attempt])?;
    }
    tx.commit()?;
    Ok(changed == 1)
}

/// Freeze all matching saved reports before marking any inbox entries handled. A child may report
/// before its spawn answer is bound, so unmatched entries stay until every in-flight spawn is
/// resolved. Reservation and this transaction serialize: a future child cannot report before its
/// reservation exists. The decision and handled flag commit together and can be replayed safely.
#[allow(dead_code)] // The reviewer worker invokes this after a read, bind, and restart.
pub(super) fn freeze_pending(c: &Connection) -> Result<usize> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    let frozen = freeze_pending_in(&tx)?;
    tx.commit()?;
    Ok(frozen)
}

/// Freeze what was saved, then end the attempts whose turn ended without a verdict. One
/// transaction, so a report saved in between cannot be passed over.
pub(super) fn settle(c: &Connection, now: Option<i64>) -> Result<Vec<String>> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    let mut room = Vec::new();
    let mut ended = Vec::new();
    let mut unmatched = 0;
    let binding: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM auto_review_attempts WHERE state = 'spawning')", [], |r| r.get(0))?;
    for (id, raw) in pending(&tx)? {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else { continue };
        if v["kind"] == "report" && !binding {
            let matched: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM auto_review_terminal_reports t
                JOIN auto_review_attempts a ON a.principal = t.principal AND a.run = t.run AND a.delegation = t.delegation
                WHERE t.message_id = ?1 AND a.state IN ('active', 'decided'))", [&id], |r| r.get(0))?;
            unmatched += usize::from(!matched);
        }
        if v["kind"] != "run_finished" { continue; }
        let Some((principal, run)) = terminal_sender(&v["from"]) else { continue };
        let attempt: Option<(String, String)> = tx.query_row("SELECT spawn_name, repo FROM auto_review_attempts
            WHERE run = ?1 AND principal = ?2 AND state = 'active'", params![run, principal], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        let Some((name, repo)) = attempt else { continue };
        if v["body"]["refused_for_room"] == true || v["refused_for_room"] == true {
            if no_room(&tx, &name, run)? { room.push(repo); }
        } else {
            ended.push(name);
        }
    }
    freeze_pending_in(&tx)?;
    for name in ended {
        tx.execute("UPDATE auto_review_attempts SET state = 'no_verdict', reason = 'its run ended without a verdict'
            WHERE spawn_name = ?1 AND state = 'active'", [&name])?;
    }
    tx.execute("UPDATE auto_review_attempts SET state = 'no_verdict', reason = 'its turn ended without a verdict'
        WHERE state = 'active' AND EXISTS (SELECT 1 FROM auto_review_terminal_reports t
            WHERE t.principal = auto_review_attempts.principal AND t.run = auto_review_attempts.run
              AND t.delegation = auto_review_attempts.delegation)", [])?;
    if let Some(now) = now { expire_attempts_in(&tx, now)?; }
    tx.commit()?;
    if unmatched > 0 { eprintln!("mf reviewer: dropped {unmatched} unmatched gateway report(s)"); }
    Ok(room)
}

fn freeze_pending_in(tx: &Connection) -> Result<usize> {
    let matches: Vec<(String, String)> = {
        let mut q = tx.prepare("SELECT a.spawn_name, i.message_id FROM auto_review_inbox i
            JOIN auto_review_terminal_reports t ON t.message_id = i.message_id
            JOIN auto_review_attempts a ON a.principal = t.principal AND a.run = t.run AND a.delegation = t.delegation
            WHERE i.handled = 0 AND a.state IN ('active', 'decided') ORDER BY i.received, i.rowid")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut frozen = 0;
    for (name, id) in matches {
        frozen += usize::from(claim_verdict_in(tx, &name, &id)? == Claim::Frozen);
    }
    // Retain all unmatched entries while a child may still be awaiting its binding.
    tx.execute("UPDATE auto_review_inbox SET handled = 1 WHERE handled = 0
        AND NOT EXISTS (SELECT 1 FROM auto_review_attempts WHERE state = 'spawning')", [])?;
    Ok(frozen)
}

/// An attempt `a` that keeps another from starting for its head: one that is not over, or whose
/// verdict stands or may still be recorded.
pub(super) const HOLDS_HEAD: &str = "a.state NOT IN ('no_verdict', 'cancelled') AND NOT (a.state = 'decided' AND EXISTS
    (SELECT 1 FROM auto_review_decisions d WHERE d.attempt_id = a.id AND d.state = 'superseded'))";

/// The first request for a head owns its original waiting time across duplicate requests and restarts.
/// A cancelled or superseded head that is eligible again (asked for again after a draft, say) waits
/// anew. One whose attempts are spent is then given up on, so its author hears of it.
pub(super) fn enqueue(c: &Connection, repo: &str, git_ref: &str, head: &str, request_id: &str, since: i64) -> Result<bool> {
    if c.execute(
        "INSERT OR IGNORE INTO auto_review_heads (repo, git_ref, head, request_id, since, state) VALUES (?1, ?2, ?3, ?4, ?5, 'waiting')",
        params![repo, git_ref, head, request_id, since],
    )? == 1 { return Ok(true); }
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    let revived = tx.execute(
        "UPDATE auto_review_heads SET state = 'waiting', reason = NULL, request_id = ?4, since = ?5
         WHERE repo = ?1 AND git_ref = ?2 AND head = ?3 AND state IN ('cancelled', 'superseded')",
        params![repo, git_ref, head, request_id, since],
    )? == 1;
    if revived {
        // A request made in the same second has the same id: the old record must not be in the way.
        tx.execute("DELETE FROM auto_review_publications WHERE repo = ?1 AND git_ref = ?2 AND head = ?3 AND state = 'superseded'",
            params![repo, git_ref, head])?;
    }
    tx.commit()?;
    Ok(revived)
}

/// Explicitly opting out is written before the git review request. Once set for this head it is
/// not undone by a duplicate ordinary request; an active attempt must be stopped separately.
pub(super) fn own_reviewer(c: &Connection, repo: &str, git_ref: &str, head: &str, since: i64) -> Result<()> {
    c.execute(
        "INSERT INTO auto_review_heads (repo, git_ref, head, request_id, since, state, reason)
         VALUES (?1, ?2, ?3, '', ?4, 'own_reviewer', 'developer has a reviewer')
         ON CONFLICT (repo, git_ref, head) DO UPDATE SET state = 'own_reviewer', reason = 'developer has a reviewer'",
        params![repo, git_ref, head, since],
    )?;
    Ok(())
}

/// Persist the intent before sending spawn. A spawning/active/ambiguous attempt blocks another
/// spawn; the second ordinal is available only once the first really ran and ended without verdict.
#[cfg(test)]
pub(super) fn reserve(c: &Connection, repo: &str, git_ref: &str, head: &str, name: &str, deadline: i64) -> Result<bool> {
    reserve_with_limit(c, repo, git_ref, head, name, deadline, usize::MAX)
}

/// The configured count is per repository. Count the durable spawn reservations as well as
/// bound children: a restart or an unclear spawn answer must not create an extra reviewer.
/// SQLite executes the count and insert in the same write statement, across connections too.
#[allow(dead_code)] // The scheduler will use this when automatic review is enabled.
pub(super) fn reserve_with_limit(c: &Connection, repo: &str, git_ref: &str, head: &str, name: &str, deadline: i64, limit: usize) -> Result<bool> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    Ok(c.execute(
        &format!("INSERT INTO auto_review_attempts (repo, git_ref, head, ordinal, spawn_name, state, deadline)
         SELECT ?1, ?2, ?3,
             (SELECT COUNT(*) + 1 FROM auto_review_attempts WHERE repo = ?1 AND git_ref = ?2 AND head = ?3),
             ?4, 'spawning', ?5
         WHERE EXISTS (SELECT 1 FROM auto_review_heads WHERE repo = ?1 AND git_ref = ?2 AND head = ?3 AND state = 'waiting')
           AND NOT EXISTS (SELECT 1 FROM auto_review_attempts a WHERE a.repo = ?1 AND a.git_ref = ?2 AND a.head = ?3 AND {HOLDS_HEAD})
           AND (SELECT COUNT(*) FROM auto_review_attempts WHERE repo = ?1 AND git_ref = ?2 AND head = ?3) < 2
           AND (SELECT COUNT(*) FROM auto_review_attempts WHERE repo = ?1 AND state IN ('spawning', 'active', 'stopping')) < ?6"),
        params![repo, git_ref, head, name, deadline, limit],
    )? == 1)
}

/// Pin the wicket-created identity after spawn. Repeating the same answer is safe; a conflicting
/// answer or a late answer for a cancelled attempt may not change its identity.
pub(super) fn bind(c: &Connection, name: &str, principal: &str, run: &str, delegation: &str) -> Result<bool> {
    if [principal, run, delegation].iter().any(|s| s.trim().is_empty()) { return Ok(false); }
    // Sanitizing a terminal envelope's identity would prevent it matching the bound identity.
    // Refuse such a binding instead, without persisting or displaying the candidate identity.
    // The transaction makes this check and the identity write atomic against feed issuance.
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    for identity in [principal, run, delegation] {
        if redact(&tx, identity)?.1 { return Ok(false); }
    }
    let changed = tx.execute(
        "UPDATE auto_review_attempts SET principal = ?1, run = ?2, delegation = ?3,
             state = CASE WHEN state = 'stopping' THEN 'stopping' ELSE 'active' END
         WHERE spawn_name = ?4 AND state IN ('spawning', 'stopping') AND principal IS NULL AND run IS NULL AND delegation IS NULL
           AND NOT EXISTS (SELECT 1 FROM auto_review_attempts WHERE run = ?2 AND spawn_name != ?4)",
        params![principal, run, delegation, name],
    )? == 1;
    let matched = if changed { true } else {
        tx.query_row(
            "SELECT 1 FROM auto_review_attempts WHERE spawn_name = ?1 AND state IN ('active', 'decided', 'no_verdict', 'stopping', 'cancelled') AND principal = ?2 AND run = ?3 AND delegation = ?4",
            params![name, principal, run, delegation], |_| Ok(()),
        ).optional()?.is_some()
    };
    tx.commit()?;
    Ok(matched)
}

/// Invalidate a moved, closed, or opted-out head and return its children to stop. A not-yet-bound
/// spawn remains in `stopping`, occupying capacity and denying its feed until it is found or its
/// deadline passes. Repeating the operation returns the same still-unconfirmed children.
#[allow(dead_code)] // Called by the scheduler after checking current branch state.
pub(super) fn cancel_head(c: &Connection, repo: &str, git_ref: &str, head: &str) -> Result<Vec<ExpiredAttempt>> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    tx.execute("UPDATE auto_review_heads SET state = 'cancelled', reason = 'head moved or review closed'
        WHERE repo = ?1 AND git_ref = ?2 AND head = ?3 AND state = 'waiting'", params![repo, git_ref, head])?;
    tx.execute("UPDATE auto_review_attempts SET state = 'stopping', reason = 'head moved or review closed'
        WHERE repo = ?1 AND git_ref = ?2 AND head = ?3 AND state IN ('spawning', 'active')", params![repo, git_ref, head])?;
    let attempts = {
        let mut q = tx.prepare("SELECT spawn_name, run FROM auto_review_attempts
            WHERE repo = ?1 AND git_ref = ?2 AND head = ?3 AND state = 'stopping' ORDER BY id")?;
        let rows = q.query_map(params![repo, git_ref, head], |r| Ok(ExpiredAttempt { name: r.get(0)?, run: r.get(1)? }))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    tx.commit()?;
    Ok(attempts)
}

/// Release a stopping attempt only after its exact bound run is known to have stopped. An unclear
/// spawn must continue to be looked up until the deadline, rather than freeing capacity early.
#[allow(dead_code)]
pub(super) fn confirm_stopped(c: &Connection, name: &str, run: &str) -> Result<bool> {
    Ok(c.execute("UPDATE auto_review_attempts SET state = 'cancelled' WHERE spawn_name = ?1 AND run = ?2 AND state = 'stopping'", params![name, run])? == 1)
}

/// An expired attempt may still need its known run stopped; an unclear spawn has no run yet.
#[allow(dead_code)]
pub(super) struct ExpiredAttempt { pub name: String, pub run: Option<String> }

/// Freeze saved reports before ending any timed-out attempts. The immediate transaction gives
/// inbox insertion and expiry a definite order: a report already saved is considered first, and
/// a report not yet saved when the deadline is processed may be lost. Unknown spawn outcomes
/// consume an attempt only at the deadline, not at the first failed lookup.
#[cfg(test)]
pub(super) fn expire_attempts(c: &Connection, now: i64) -> Result<Vec<ExpiredAttempt>> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    let expired = expire_attempts_in(&tx, now)?;
    tx.commit()?;
    Ok(expired)
}

fn expire_attempts_in(tx: &Connection, now: i64) -> Result<Vec<ExpiredAttempt>> {
    let candidates: Vec<(String, String)> = {
        let mut q = tx.prepare("SELECT a.spawn_name, i.message_id FROM auto_review_attempts a
            JOIN auto_review_inbox i ON i.handled = 0
            WHERE a.state = 'active' AND a.deadline <= ?1 ORDER BY i.received, i.rowid")?;
        let rows = q.query_map([now], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (name, message_id) in candidates { claim_verdict_in(tx, &name, &message_id)?; }
    let expired = {
        let mut q = tx.prepare("SELECT spawn_name, run FROM auto_review_attempts
            WHERE state IN ('spawning', 'active', 'stopping') AND deadline <= ?1 ORDER BY id")?;
        let rows = q.query_map([now], |r| Ok(ExpiredAttempt { name: r.get(0)?, run: r.get(1)? }))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    tx.execute("UPDATE auto_review_attempts SET state = 'no_verdict', reason = 'attempt deadline passed without a verdict'
        WHERE state IN ('spawning', 'active') AND deadline <= ?1", [now])?;
    tx.execute("UPDATE auto_review_attempts SET state = 'cancelled' WHERE state = 'stopping' AND deadline <= ?1", [now])?;
    Ok(expired)
}

/// A spawn explicitly refused for lack of room never got a run. This is not for an ambiguous
/// error: callers must look that up through the deadline instead. The retained feed hash remains
/// after deleting the reservation, and a later retry must use a fresh name and secret.
#[allow(dead_code)]
pub(super) fn no_room_refused(c: &Connection, name: &str) -> Result<bool> {
    Ok(c.execute("DELETE FROM auto_review_attempts WHERE spawn_name = ?1 AND state = 'spawning'
        AND principal IS NULL AND run IS NULL AND delegation IS NULL", [name])? == 1)
}

/// A confirmed no-room start is not an attempt. Keep the head's original `since`; a new spawn
/// name is chosen when room is next tried. No-room must first be verified by the caller.
pub(super) fn no_room(c: &Connection, name: &str, run: &str) -> Result<bool> {
    Ok(c.execute("DELETE FROM auto_review_attempts WHERE spawn_name = ?1 AND run = ?2 AND state = 'active'", params![name, run])? == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_no_room_releases_only_unbound_spawn_and_keeps_its_feed_hash() {
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        enqueue(&c, "r", "b", "head", "request", 1).unwrap();
        assert!(reserve_with_limit(&c, "r", "b", "head", "first", 100, 1).unwrap());
        let secret = super::super::feed::issue(&c, "first").unwrap();
        assert!(no_room_refused(&c, "first").unwrap());
        assert_eq!(c.query_row("SELECT COUNT(*) FROM auto_review_feed_hashes WHERE feed_hash = ?1", [crate::config::hash_token(&secret)], |r| r.get::<_, i64>(0)).unwrap(), 1);
        assert!(reserve_with_limit(&c, "r", "b", "head", "second", 100, 1).unwrap());
        assert!(bind(&c, "second", "p", "run", "d").unwrap());
        assert!(!no_room_refused(&c, "second").unwrap(), "an active run cannot be erased by a late refusal");
        assert_eq!(c.query_row("SELECT ordinal FROM auto_review_attempts WHERE spawn_name = 'second'", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    }

    #[test]
    fn saved_room_refusal_requires_a_system_end_for_the_bound_run() {
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        enqueue(&c, "r", "b", "head", "request", 13).unwrap();
        assert!(reserve(&c, "r", "b", "head", "review-a", 100).unwrap());
        assert!(bind(&c, "review-a", "p", "run_a", "d-a").unwrap());
        let end = |id: &str, kind: &str, run: &str| serde_json::json!({"message_id":id,"kind":kind,
            "from":{"verified_by":"wicket","relation":"your child","kind":"agent","id":"p","run":run},
            "body":{"refused_for_room":true,"status":"failed","delegation":"d-a"}}).to_string();
        record_message(&c, &end("wrong", "run_finished", "run_b"), 14).unwrap();
        record_message(&c, &end("message", "message", "run_a"), 15).unwrap();
        assert!(settle(&c, None).unwrap().is_empty());
        assert!(!reserve(&c, "r", "b", "head", "early", 100).unwrap());
        record_message(&c, &end("right", "run_finished", "run_a"), 16).unwrap();
        assert_eq!(settle(&c, Some(100)).unwrap(), vec!["r"], "a saved room refusal is processed before the deadline");
        assert!(reserve(&c, "r", "b", "head", "review-b", 100).unwrap());
        assert_eq!(c.query_row("SELECT ordinal FROM auto_review_attempts", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        assert_eq!(c.query_row("SELECT since FROM auto_review_heads", [], |r| r.get::<_, i64>(0)).unwrap(), 13);
    }

    #[test]
    fn reviewer_count_includes_unclear_spawns_across_heads_and_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mf.db");
        let c = Connection::open(&path).unwrap();
        init(&c).unwrap();
        for (repo, branch) in [("r", "a"), ("r", "b"), ("other", "c")] {
            enqueue(&c, repo, branch, "head", "request", 1).unwrap();
        }
        assert!(!reserve_with_limit(&c, "r", "a", "head", "zero", 100, 0).unwrap());
        assert!(reserve_with_limit(&c, "r", "a", "head", "first", 100, 1).unwrap());
        assert!(!reserve_with_limit(&c, "r", "b", "head", "second", 100, 1).unwrap());
        assert!(reserve_with_limit(&c, "other", "c", "head", "other", 1000, 1).unwrap());
        drop(c);
        let c = Connection::open(&path).unwrap();
        init(&c).unwrap();
        assert!(!reserve_with_limit(&c, "r", "b", "head", "second", 100, 1).unwrap(), "unclear spawn still owns its place after restart");
        assert!(bind(&c, "first", "p", "run", "d").unwrap());
        assert!(!reserve_with_limit(&c, "r", "b", "head", "second", 100, 1).unwrap());
        assert!(no_room(&c, "first", "run").unwrap());
        assert!(reserve_with_limit(&c, "r", "b", "head", "second", 100, 1).unwrap());
        assert!(bind(&c, "second", "p", "run2", "d2").unwrap());
        assert_eq!(expire_attempts(&c, 99).unwrap().len(), 0);
        assert_eq!(expire_attempts(&c, 100).unwrap().len(), 1);
        assert!(reserve_with_limit(&c, "r", "b", "head", "retry", 200, 1).unwrap());
        assert!(bind(&c, "retry", "p", "run3", "d3").unwrap());
        assert_eq!(expire_attempts(&c, 200).unwrap().len(), 1);
        assert!(!reserve_with_limit(&c, "r", "b", "head", "third", 100, 1).unwrap());
    }

    #[test]
    fn deadline_freezes_saved_verdict_before_expiring_other_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mf.db");
        let c = Connection::open(&path).unwrap();
        init(&c).unwrap();
        let head = "a".repeat(40);
        enqueue(&c, "r", "refs/heads/x", &head, "request", 1).unwrap();
        reserve(&c, "r", "refs/heads/x", &head, "known", 10).unwrap();
        bind(&c, "known", "p", "run", "d").unwrap();
        let report = serde_json::json!({"message_id":"report", "kind":"report", "sent_at":"1970-01-01T00:00:09Z",
            "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"p", "run":"run"},
            "body":{"delegation":"d", "status":"turn_ended", "report":format!("VERDICT: APPROVE {head}")}});
        record_message(&c, &report.to_string(), 11).unwrap();
        enqueue(&c, "r", "refs/heads/y", &head, "request2", 1).unwrap();
        reserve(&c, "r", "refs/heads/y", &head, "unclear", 10).unwrap();
        drop(c);
        let c = Connection::open(&path).unwrap();
        init(&c).unwrap();
        c.execute_batch("CREATE TRIGGER fail_expiry BEFORE UPDATE OF state ON auto_review_attempts WHEN NEW.state = 'no_verdict' BEGIN SELECT RAISE(FAIL, 'simulated'); END;").unwrap();
        assert!(expire_attempts(&c, 10).is_err());
        assert_eq!(c.query_row("SELECT COUNT(*) FROM auto_review_decisions", [], |r| r.get::<_, i64>(0)).unwrap(), 0, "expiry failure rolls back the frozen decision too");
        c.execute_batch("DROP TRIGGER fail_expiry").unwrap();
        let expired = expire_attempts(&c, 10).unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!((expired[0].name.as_str(), expired[0].run.as_deref()), ("unclear", None));
        assert_eq!(claim_verdict(&c, "known", "report").unwrap(), Claim::Replay);
        assert!(expire_attempts(&c, 11).unwrap().is_empty());
        assert!(reserve(&c, "r", "refs/heads/y", &head, "retry", 20).unwrap());
        assert!(!reserve(&c, "r", "refs/heads/x", &head, "duplicate", 20).unwrap());
    }

    #[test]
    fn terminal_index_is_atomic_and_backfills_existing_inbox() {
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        let raw = serde_json::json!({"message_id":"terminal", "kind":"report",
            "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"p", "run":"run"},
            "body":{"delegation":"d", "status":"turn_failed"}}).to_string();
        c.execute_batch("CREATE TRIGGER stop_terminal BEFORE INSERT ON auto_review_terminal_reports BEGIN SELECT RAISE(FAIL, 'simulated'); END;").unwrap();
        assert!(record_message(&c, &raw, 1).is_err());
        assert!(saved_message(&c, "terminal").unwrap().is_none(), "failed terminal index rolls back inbox");
        c.execute_batch("DROP TRIGGER stop_terminal;").unwrap();
        record_message(&c, &raw, 1).unwrap();
        let ended = serde_json::json!({"message_id":"ended", "kind":"run_finished",
            "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"p", "run":"run"},
            "body":{"delegation":"d", "status":"failed"}}).to_string();
        record_message(&c, &ended, 1).unwrap();
        c.execute("DELETE FROM auto_review_terminal_reports", []).unwrap();
        c.execute("DELETE FROM auto_review_meta WHERE name = 'terminal-index-v2'", []).unwrap();
        c.execute("INSERT INTO auto_review_meta (name) VALUES ('terminal-index-v1')", []).unwrap();
        c.execute_batch("CREATE TRIGGER stop_backfill BEFORE INSERT ON auto_review_terminal_reports BEGIN SELECT RAISE(FAIL, 'simulated'); END;").unwrap();
        assert!(init(&c).is_err(), "backfill failure cannot mark the index complete");
        assert_eq!(c.query_row("SELECT COUNT(*) FROM auto_review_meta WHERE name = 'terminal-index-v2'", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        c.execute_batch("DROP TRIGGER stop_backfill;").unwrap();
        init(&c).unwrap();
        let identity: (String, String, String) = c.query_row("SELECT principal, run, delegation FROM auto_review_terminal_reports WHERE message_id = 'terminal'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(identity, ("p".into(), "run".into(), "d".into()));
        init(&c).unwrap();
        let count: i64 = c.query_row("SELECT count(*) FROM auto_review_terminal_reports", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 2, "v1 inbox is backfilled with both reports and finished runs");
    }

    #[test]
    fn publication_freezes_one_exact_review_and_opt_out_still_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mf.db");
        let c = Connection::open(&path).unwrap();
        init(&c).unwrap();
        let head = "a".repeat(40);
        enqueue(&c, "r", "refs/heads/x", &head, "request", 1).unwrap();
        reserve(&c, "r", "refs/heads/x", &head, "try", 10).unwrap();
        bind(&c, "try", "p", "run", "d").unwrap();
        let report = format!("Evidence\nVERDICT: APPROVE {head}");
        let msg = serde_json::json!({"message_id":"m", "kind":"report", "sent_at":"1970-01-01T00:00:03Z",
            "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"p", "run":"run"},
            "body":{"delegation":"d", "status":"turn_ended", "report":report}}).to_string();
        record_message(&c, &msg, 4).unwrap();
        assert_eq!(freeze_pending(&c).unwrap(), 1);
        let review = crate::base::Review { verdict: "approve".into(), actor: "reviewer".into(), role: crate::config::Role::Agent,
            on_behalf_of: None, sha: head.clone(), at: "2026-12-30T10:00:00Z".into(), comments: Some(format!("{}{report}", report_header("run"))), replaces: None, carried_from: None };
        let mut wrong = review.clone();
        wrong.verdict = "changes".into();
        assert!(begin_publication(&c, "try", &wrong).is_err());
        assert_eq!(c.query_row("SELECT count(*) FROM auto_review_publications", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        assert_eq!(begin_publication(&c, "try", &review).unwrap(), Some(review.clone()));
        drop(c);
        let c = Connection::open(&path).unwrap();
        init(&c).unwrap();
        let mut retry = review.clone();
        retry.at = "2026-12-30T10:01:00Z".into();
        retry.actor = "other".into();
        assert_eq!(begin_publication(&c, "try", &retry).unwrap(), Some(review), "recovery uses the original exact review");
        assert_eq!(c.query_row("SELECT state FROM auto_review_heads", [], |r| r.get::<_, String>(0)).unwrap(), "publishing");
        assert_eq!(publish_with(&c, "try", |_| Ok(PublicationOutcome::Retry)).unwrap(), Some(PublicationOutcome::Retry));
        own_reviewer(&c, "r", "refs/heads/x", &head, 5).unwrap();
        assert!(begin_publication(&c, "try", &retry).unwrap().is_none(), "opt-out suppresses publication even after preparation");
        assert!(publish_with(&c, "try", |_| panic!("opted-out publication must not run")).unwrap().is_none());
    }

    #[test]
    fn note_written_before_sqlite_crash_is_not_appended_twice() {
        let f = crate::testfx::fx();
        let head = f.commit("agent/x", Some("main"), "a.txt");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        init(&c).unwrap();
        let git_ref = "refs/heads/agent/x";
        enqueue(&c, "r", git_ref, &head, "request", 1).unwrap();
        reserve(&c, "r", git_ref, &head, "try", 10).unwrap();
        bind(&c, "try", "p", "run", "d").unwrap();
        let report = format!("Evidence\nVERDICT: APPROVE {head}");
        let msg = serde_json::json!({"message_id":"m", "kind":"report", "sent_at":"1970-01-01T00:00:03Z",
            "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"p", "run":"run"},
            "body":{"delegation":"d", "status":"turn_ended", "report":report}}).to_string();
        record_message(&c, &msg, 4).unwrap();
        freeze_pending(&c).unwrap();
        let review = crate::base::Review { verdict: "approve".into(), actor: "reviewer".into(), role: crate::config::Role::Agent,
            on_behalf_of: None, sha: head.clone(), at: "2026-12-30T10:00:00Z".into(), comments: Some(format!("{}{report}", report_header("run"))), replaces: None, carried_from: None };
        begin_publication(&c, "try", &review).unwrap().unwrap();
        let append = |current: Option<String>| {
            let mut reviews: Vec<crate::base::Review> = current.map(|s| serde_json::from_str(&s).unwrap()).unwrap_or_default();
            if reviews.contains(&review) { return None; }
            reviews.push(review.clone());
            Some(serde_json::to_string(&reviews).unwrap())
        };
        let guards = [(git_ref, Some(head.as_str()))];
        assert!(publish_with(&c, "try", |_| {
            assert_eq!(crate::git::note_update_guarded(&f.bare, crate::base::REVIEW_NOTES, &head, &guards, append)?, crate::git::GuardedNote::Written);
            anyhow::bail!("simulated crash before SQLite commit")
        }).is_err());
        drop(c);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        init(&c).unwrap();
        assert_eq!(publish_with(&c, "try", |saved| {
            assert_eq!(saved.review, review);
            assert_eq!(crate::git::note_update_guarded(&f.bare, crate::base::REVIEW_NOTES, &head, &guards, append)?, crate::git::GuardedNote::Unchanged);
            Ok(PublicationOutcome::Recorded)
        }).unwrap(), Some(PublicationOutcome::Recorded));
        let note = crate::git::note_show(&f.bare, crate::base::REVIEW_NOTES, &head).unwrap().unwrap();
        assert_eq!(serde_json::from_str::<Vec<crate::base::Review>>(&note).unwrap(), vec![review]);
        assert!(publish_with(&c, "try", |_| panic!("completed publication must not run again")).unwrap().is_none());
    }

    #[test]
    fn saved_reports_freeze_after_binding_and_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mf.db");
        let c = Connection::open(&path).unwrap();
        init(&c).unwrap();
        let head = "a".repeat(40);
        enqueue(&c, "r", "refs/heads/x", &head, "req", 1).unwrap();
        reserve(&c, "r", "refs/heads/x", &head, "try", 10).unwrap();
        let msg = serde_json::json!({"message_id":"m", "kind":"report", "sent_at":"1970-01-01T00:00:03Z",
            "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"p", "run":"run"},
            "body":{"delegation":"d", "status":"turn_ended", "report":format!("Evidence\nVERDICT: APPROVE {head}")}}).to_string();
        record_message(&c, &msg, 4).unwrap();
        assert_eq!(freeze_pending(&c).unwrap(), 0);
        assert_eq!(pending(&c).unwrap().len(), 1, "a report ahead of the spawn reply is retained");
        drop(c);
        let c = Connection::open(&path).unwrap();
        init(&c).unwrap();
        assert!(bind(&c, "try", "p", "run", "d").unwrap());
        c.execute_batch("CREATE TRIGGER stop_handled BEFORE UPDATE OF handled ON auto_review_inbox BEGIN SELECT RAISE(FAIL, 'simulated'); END;").unwrap();
        assert!(freeze_pending(&c).is_err());
        assert_eq!(c.query_row("SELECT count(*) FROM auto_review_decisions", [], |r| r.get::<_, i64>(0)).unwrap(), 0, "the verdict and handled flag roll back together");
        c.execute_batch("DROP TRIGGER stop_handled;").unwrap();
        assert_eq!(freeze_pending(&c).unwrap(), 1);
        assert!(pending(&c).unwrap().is_empty());
        drop(c);
        let c = Connection::open(&path).unwrap();
        init(&c).unwrap();
        assert_eq!(freeze_pending(&c).unwrap(), 0);
        assert_eq!(c.query_row("SELECT count(*) FROM auto_review_decisions WHERE state = 'frozen' AND verdict = 'approve'", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    }

    #[test]
    fn raw_message_survives_restart_and_replay_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mf.db");
        let c = Connection::open(&path).unwrap();
        init(&c).unwrap();
        let raw = r#"{"message_id":"m-1","kind":"report","body":{"delegation":"d"}}"#;
        assert_eq!(record_message(&c, raw, 10).unwrap(), "m-1");
        drop(c); // crash after raw save, before the spawn answer or verdict application
        let c = Connection::open(&path).unwrap();
        init(&c).unwrap();
        assert_eq!(pending(&c).unwrap(), vec![("m-1".into(), raw.into())]);
        assert_eq!(record_message(&c, raw, 11).unwrap(), "m-1");
        assert!(record_message(&c, r#"{"message_id":"m-1","kind":"other"}"#, 11).is_err());
        assert_eq!(saved_message(&c, "m-1").unwrap().as_deref(), Some(raw));
        assert!(mark_handled(&c, "m-1").unwrap());
        assert!(!mark_handled(&c, "m-1").unwrap());
        assert!(pending(&c).unwrap().is_empty());
    }

    #[test]
    fn dispatch_only_gets_sanitized_persisted_answers_and_fails_closed() {
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        enqueue(&c, "r", "refs/heads/x", "head", "request", 1).unwrap();
        reserve(&c, "r", "refs/heads/x", "head", "attempt", 100).unwrap();
        let secret = super::super::feed::issue(&c, "attempt").unwrap();
        let raw = serde_json::json!({"message_id":"event", "body":{"report":format!("prefix {secret} suffix")}}).to_string();
        c.execute_batch("CREATE TRIGGER stop_inbox BEFORE INSERT ON auto_review_inbox BEGIN SELECT RAISE(FAIL, 'simulated'); END;").unwrap();
        let mut pending = super::super::pending::Pending::default();
        assert!(pending.put(&raw));
        assert_eq!(pending.deliver(|message| persist_for_dispatch(&c, message, 2)), super::super::pending::Delivery::Blocked);
        assert!(saved_message(&c, "event").unwrap().is_none());
        c.execute_batch("DROP TRIGGER stop_inbox;").unwrap();
        let super::super::pending::Delivery::Saved(safe) = pending.deliver(|message| persist_for_dispatch(&c, message, 3)) else { panic!("delivery remained blocked") };
        assert!(!safe.contains(&secret));
        assert!(safe.contains(REDACTED));
        assert!(saved_message(&c, "event").unwrap().as_deref() == Some(safe.as_str()), "stored and dispatched content agree");
        assert!(persist_for_dispatch(&c, &raw, 4).unwrap() == safe, "retry after commit is idempotent");
        assert!(persist_for_dispatch(&Connection::open_in_memory().unwrap(), &raw, 5).is_err(), "unavailable hashes fail closed");
    }

    #[test]
    fn spawn_intent_blocks_duplicates_and_no_room_keeps_waiting_time() {
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        assert!(enqueue(&c, "r", "refs/heads/x", "head", "req-1", 42).unwrap());
        assert!(!enqueue(&c, "r", "refs/heads/x", "head", "req-2", 99).unwrap());
        assert!(reserve(&c, "r", "refs/heads/x", "head", "try-1", 100).unwrap());
        assert!(!reserve(&c, "r", "refs/heads/x", "head", "try-duplicate", 100).unwrap());
        assert!(bind(&c, "try-1", "p1", "run1", "d1").unwrap());
        assert!(!no_room(&c, "try-1", "another-run").unwrap());
        assert!(no_room(&c, "try-1", "run1").unwrap());
        let since: i64 = c.query_row("SELECT since FROM auto_review_heads", [], |r| r.get(0)).unwrap();
        assert_eq!(since, 42);
        assert!(reserve(&c, "r", "refs/heads/x", "head", "try-2", 200).unwrap());
        assert!(bind(&c, "try-2", "p", "run", "d").unwrap());
        assert!(bind(&c, "try-2", "p", "run", "d").unwrap(), "same answer can be replayed");
        assert!(!bind(&c, "try-2", "p", "other", "d").unwrap(), "a conflicting answer cannot change identity");
        assert!(expire_attempts(&c, 199).unwrap().is_empty());
        let expired = expire_attempts(&c, 200).unwrap();
        assert_eq!((expired[0].name.as_str(), expired[0].run.as_deref()), ("try-2", Some("run")));
        assert!(reserve(&c, "r", "refs/heads/x", "head", "try-3", 300).unwrap());
        assert!(bind(&c, "try-3", "p2", "run2", "d2").unwrap());
        assert_eq!(expire_attempts(&c, 300).unwrap().len(), 1);
        assert!(!reserve(&c, "r", "refs/heads/x", "head", "try-4", 400).unwrap());
    }

    #[test]
    fn cancelled_unclear_spawn_keeps_capacity_until_stopped_or_deadline() {
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        enqueue(&c, "r", "refs/heads/x", "head", "req", 1).unwrap();
        enqueue(&c, "r", "refs/heads/y", "other", "req", 2).unwrap();
        assert!(reserve_with_limit(&c, "r", "refs/heads/x", "head", "unclear", 100, 1).unwrap());
        let secret = super::super::feed::issue(&c, "unclear").unwrap();
        let stopping = cancel_head(&c, "r", "refs/heads/x", "head").unwrap();
        assert_eq!((stopping.len(), stopping[0].name.as_str(), stopping[0].run.as_deref()), (1, "unclear", None));
        assert!(!reserve_with_limit(&c, "r", "refs/heads/y", "other", "next", 200, 1).unwrap());
        assert!(!confirm_stopped(&c, "unclear", "run").unwrap());
        assert!(bind(&c, "unclear", "p", "run", "d").unwrap(), "a late identity is retained for stopping");
        assert!(super::super::feed::authorize(&c, &secret, "r", 3).unwrap().is_none(), "late binding cannot reopen the feed");
        assert!(!confirm_stopped(&c, "unclear", "other").unwrap());
        assert_eq!(cancel_head(&c, "r", "refs/heads/x", "head").unwrap()[0].run.as_deref(), Some("run"));
        assert!(confirm_stopped(&c, "unclear", "run").unwrap());
        assert!(reserve_with_limit(&c, "r", "refs/heads/y", "other", "next", 200, 1).unwrap());
        cancel_head(&c, "r", "refs/heads/y", "other").unwrap();
        assert!(expire_attempts(&c, 199).unwrap().is_empty());
        let expired = expire_attempts(&c, 200).unwrap();
        assert_eq!((expired.len(), expired[0].name.as_str(), expired[0].run.as_deref()), (1, "next", None));
        assert_eq!(c.query_row("SELECT state FROM auto_review_attempts WHERE spawn_name = 'next'", [], |r| r.get::<_, String>(0)).unwrap(), "cancelled");
        assert!(!reserve_with_limit(&c, "r", "refs/heads/x", "head", "no-reopen", 300, 1).unwrap());
    }

    #[test]
    fn a_superseded_head_asked_for_again_waits_anew() {
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        assert!(enqueue(&c, "r", "refs/heads/x", "head", "req", 1).unwrap());
        c.execute("UPDATE auto_review_heads SET state = 'superseded'", []).unwrap();
        assert!(enqueue(&c, "r", "refs/heads/x", "head", "again", 2).unwrap());
        assert!(reserve_with_limit(&c, "r", "refs/heads/x", "head", "next", 100, 1).unwrap());
        assert!(!enqueue(&c, "r", "refs/heads/x", "head", "once more", 3).unwrap(), "a waiting head keeps its time");
    }

    #[test]
    fn binding_rejects_identities_containing_a_retained_feed_secret() {
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        enqueue(&c, "r", "refs/heads/x", "head", "req", 1).unwrap();
        reserve(&c, "r", "refs/heads/x", "head", "try", 100).unwrap();
        let secret = super::super::feed::issue(&c, "try").unwrap();
        let invalid = format!("id-0{}f-end", secret.to_ascii_uppercase());
        for (principal, run, delegation) in [
            (invalid.as_str(), "run", "delegation"),
            ("principal", invalid.as_str(), "delegation"),
            ("principal", "run", invalid.as_str()),
        ] {
            assert!(!bind(&c, "try", principal, run, delegation).unwrap());
            let fields: (Option<String>, Option<String>, Option<String>) = c.query_row(
                "SELECT principal, run, delegation FROM auto_review_attempts WHERE spawn_name = 'try'", [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            ).unwrap();
            assert!(fields.0.is_none() && fields.1.is_none() && fields.2.is_none());
            assert!(super::super::feed::authorize(&c, &secret, "r", 2).unwrap().is_none());
        }
        assert!(bind(&c, "try", "principal", "run", "delegation").unwrap());
        assert!(bind(&c, "try", "principal", "run", "delegation").unwrap());
    }

    #[test]
    fn own_reviewer_blocks_new_attempts_even_after_duplicate_requests() {
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        own_reviewer(&c, "r", "refs/heads/x", "head", 42).unwrap();
        assert!(!enqueue(&c, "r", "refs/heads/x", "head", "duplicate", 99).unwrap());
        assert!(!reserve(&c, "r", "refs/heads/x", "head", "try", 200).unwrap());
        assert!(enqueue(&c, "r", "refs/heads/x", "new-head", "request", 100).unwrap());
        assert!(reserve(&c, "r", "refs/heads/x", "new-head", "try", 200).unwrap());
        own_reviewer(&c, "r", "refs/heads/x", "new-head", 101).unwrap();
        assert!(!reserve(&c, "r", "refs/heads/x", "new-head", "another", 200).unwrap());
    }

    #[test]
    fn verdict_is_frozen_once_after_binding_and_survives_restart() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mf.db");
        let head = "a".repeat(40);
        let c = Connection::open(&path).unwrap();
        init(&c).unwrap();
        enqueue(&c, "r", "refs/heads/x", &head, "req", 1).unwrap();
        reserve(&c, "r", "refs/heads/x", &head, "try", 10).unwrap();
        let secret = super::super::feed::issue(&c, "try").unwrap();
        let report = format!("Evidence\nVERDICT: APPROVE {head}\n");
        let msg = |id: &str, principal: &str, run: &str, delegation: &str, status: &str| json!({
            "message_id": id, "kind": "report", "sent_at":"1970-01-01T00:00:03Z",
            "from": {"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":principal, "run":run},
            "body": {"delegation":delegation, "status":status, "report":report}
        }).to_string();
        let good = msg("m-good", "p", "run", "d", "turn_ended");
        record_message(&c, &good, 4).unwrap();
        assert_eq!(claim_verdict(&c, "try", "m-good").unwrap(), Claim::Ignored, "report may arrive before spawn answer");
        assert!(bind(&c, "try", "p", "run", "d").unwrap());
        assert!(super::super::feed::authorize(&c, &secret, "r", 4).unwrap().is_none(), "an already-stored terminal report closes the feed as soon as its identity is bound");
        for (id, principal, run, delegation, status) in [
            ("wrong-p", "other", "run", "d", "turn_ended"),
            ("wrong-run", "p", "other", "d", "turn_ended"),
            ("wrong-d", "p", "run", "other", "turn_ended"),
            ("failed", "p", "run", "d", "turn_failed"),
        ] {
            record_message(&c, &msg(id, principal, run, delegation, status), 4).unwrap();
            assert_eq!(claim_verdict(&c, "try", id).unwrap(), Claim::Ignored, "{id}");
        }
        assert_eq!(claim_verdict(&c, "try", "m-good").unwrap(), Claim::Frozen);
        assert!(super::super::feed::authorize(&c, &secret, "r", 4).unwrap().is_none(), "freezing the decision revokes its feed atomically");
        assert!(bind(&c, "try", "p", "run", "d").unwrap(), "the original spawn answer can be replayed after the verdict");
        let frozen: (String, String, String, i64, String) = c.query_row(
            "SELECT operation_id, verdict, report, received, state FROM auto_review_decisions", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        ).unwrap();
        assert!(frozen.0.starts_with("auto-review:"));
        assert_eq!((&*frozen.1, &*frozen.2, frozen.3, &*frozen.4), ("approve", format!("{}{report}", report_header("run")).as_str(), 4, "frozen"));
        drop(c);
        let c = Connection::open(&path).unwrap();
        init(&c).unwrap();
        assert_eq!(claim_verdict(&c, "try", "m-good").unwrap(), Claim::Replay);
        record_message(&c, &msg("m-replayed", "p", "run", "d", "turn_ended"), 5).unwrap();
        assert_eq!(claim_verdict(&c, "try", "m-replayed").unwrap(), Claim::Ignored, "a new message ID is not a new decision");
        assert_eq!(c.query_row("SELECT COUNT(*) FROM auto_review_decisions", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    }

    #[test]
    fn only_gateway_timestamp_before_deadline_can_freeze_an_ended_report() {
        use serde_json::json;
        for (sent, has_deadline, expected) in [
            (Some("1970-01-01T00:00:09.999Z"), true, Claim::Frozen),
            (Some("1970-01-01T00:00:10Z"), true, Claim::Expired),
            (Some("1970-01-01T00:00:11Z"), true, Claim::Expired),
            (Some("not-a-time"), true, Claim::Expired),
            (None, true, Claim::Expired),
            (Some("1970-01-01T00:00:09Z"), false, Claim::Expired),
        ] {
            let c = Connection::open_in_memory().unwrap();
            init(&c).unwrap();
            let head = "a".repeat(40);
            enqueue(&c, "r", "refs/heads/x", &head, "req", 1).unwrap();
            reserve(&c, "r", "refs/heads/x", &head, "try", 10).unwrap();
            let secret = super::super::feed::issue(&c, "try").unwrap();
            bind(&c, "try", "p", "run", "d").unwrap();
            if !has_deadline { c.execute("UPDATE auto_review_attempts SET deadline = NULL", []).unwrap(); }
            let mut msg = json!({"message_id":"m", "kind":"report", "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"p", "run":"run"}, "body":{"delegation":"d", "status":"turn_ended", "sent_at":"1970-01-01T00:00:01Z", "report":format!("VERDICT: APPROVE {head}")}});
            if let Some(sent) = sent { msg["sent_at"] = json!(sent); }
            // The event may have been queued before the deadline but read much later.
            record_message(&c, &msg.to_string(), 100).unwrap();
            assert_eq!(claim_verdict(&c, "try", "m").unwrap(), expected, "sent_at={sent:?}");
            assert!(super::super::feed::authorize(&c, &secret, "r", 1).unwrap().is_none(), "either outcome closes the feed");
            let decisions: i64 = c.query_row("SELECT COUNT(*) FROM auto_review_decisions", [], |r| r.get(0)).unwrap();
            assert_eq!(decisions, i64::from(expected == Claim::Frozen));
        }
    }

    #[test]
    fn freezing_and_feed_revocation_roll_back_together() {
        use serde_json::json;
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        let head = "e".repeat(40);
        enqueue(&c, "r", "refs/heads/x", &head, "req", 1).unwrap();
        reserve(&c, "r", "refs/heads/x", &head, "try", 100).unwrap();
        let secret = super::super::feed::issue(&c, "try").unwrap();
        bind(&c, "try", "p", "run", "d").unwrap();
        let msg = json!({"message_id":"m", "kind":"report", "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"p", "run":"run"}, "body":{"delegation":"d", "status":"turn_ended", "report":format!("VERDICT: APPROVE {head}")}}).to_string();
        let mut msg: serde_json::Value = serde_json::from_str(&msg).unwrap();
        msg["sent_at"] = json!("1970-01-01T00:00:02Z");
        record_message(&c, &msg.to_string(), 2).unwrap();
        c.execute_batch("CREATE TRIGGER fail_revocation BEFORE UPDATE OF state ON auto_review_attempts WHEN NEW.state = 'decided' BEGIN SELECT RAISE(FAIL, 'simulated'); END;").unwrap();
        assert!(claim_verdict(&c, "try", "m").is_err());
        assert_eq!(c.query_row("SELECT COUNT(*) FROM auto_review_decisions", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        assert_eq!(c.query_row("SELECT state FROM auto_review_attempts WHERE spawn_name = 'try'", [], |r| r.get::<_, String>(0)).unwrap(), "active", "failed decision transaction rolls back its attempt state");
        assert!(super::super::feed::authorize(&c, &secret, "r", 2).unwrap().is_none(), "the independently durable terminal report still revokes access");
        c.execute_batch("DROP TRIGGER fail_revocation;").unwrap();
        assert_eq!(claim_verdict(&c, "try", "m").unwrap(), Claim::Frozen);
        assert!(super::super::feed::authorize(&c, &secret, "r", 2).unwrap().is_none());
    }

    #[test]
    fn feed_secret_is_removed_before_storage_and_redacted_report_has_no_verdict() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mf.db");
        let head = "c".repeat(64);
        let c = Connection::open(&path).unwrap();
        init(&c).unwrap();
        enqueue(&c, "r", "refs/heads/x", &head, "req", 1).unwrap();
        reserve(&c, "r", "refs/heads/x", &head, "try", 100).unwrap();
        let secret = super::super::feed::issue(&c, "try").unwrap();
        bind(&c, "try", "p", "run", "d").unwrap();
        assert!(super::super::feed::authorize(&c, &secret, "r", 2).unwrap().is_some());
        let report = format!("middle {secret}, embedded f{}c, commit {head}\nVERDICT: APPROVE {head}", secret.to_ascii_uppercase());
        let msg = json!({"message_id":"m-redacted", "kind":"report", "sent_at":"1970-01-01T00:00:03Z", "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"p", "run":"run"}, "body":{"delegation":"d", "status":"turn_ended", "report":report}}).to_string();
        record_message(&c, &msg, 3).unwrap();
        let safe = saved_message(&c, "m-redacted").unwrap().unwrap();
        assert!(!safe.contains(&secret) && !safe.contains(&secret.to_ascii_uppercase()));
        assert_eq!(safe.matches(REDACTED).count(), 2);
        assert!(safe.contains(&format!("f{REDACTED}c")), "only matching secret bytes are removed");
        assert!(safe.contains(&head), "a full commit ID must remain readable");
        drop(c);
        let c = Connection::open(&path).unwrap();
        init(&c).unwrap();
        assert_eq!(claim_verdict(&c, "try", "m-redacted").unwrap(), Claim::Redacted);
        assert!(super::super::feed::authorize(&c, &secret, "r", 4).unwrap().is_none(), "the ended attempt's feed is revoked");
        let state: String = c.query_row("SELECT state FROM auto_review_attempts WHERE spawn_name = 'try'", [], |r| r.get(0)).unwrap();
        assert_eq!(state, "active", "an unclear report waits until the deadline");
        assert_eq!(c.query_row("SELECT COUNT(*) FROM auto_review_decisions", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        assert!(!reserve(&c, "r", "refs/heads/x", &head, "early", 200).unwrap());
        assert_eq!(expire_attempts(&c, 100).unwrap().len(), 1);
        assert!(reserve(&c, "r", "refs/heads/x", &head, "second", 200).unwrap(), "a redacted report spent one attempt at its deadline");
        let bytes = std::fs::read(&path).unwrap();
        assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
        assert!(!bytes.windows(secret.len()).any(|w| w.eq_ignore_ascii_case(secret.as_bytes())));
        // Hashes remain after the attempt closes, so a late message is sanitized after restart too.
        record_message(&c, &json!({"message_id":"late", "text":secret}).to_string(), 5).unwrap();
        assert!(saved_message(&c, "late").unwrap().unwrap().contains(REDACTED));
    }

    #[test]
    fn different_secret_bearing_messages_cannot_collapse_to_one_id() {
        use serde_json::json;
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        enqueue(&c, "r", "refs/heads/a", "a", "req-a", 1).unwrap();
        reserve(&c, "r", "refs/heads/a", "a", "try-a", 100).unwrap();
        let a = super::super::feed::issue(&c, "try-a").unwrap();
        enqueue(&c, "r", "refs/heads/b", "b", "req-b", 1).unwrap();
        reserve(&c, "r", "refs/heads/b", "b", "try-b", 100).unwrap();
        let b = super::super::feed::issue(&c, "try-b").unwrap();
        assert!(a != b, "independent feed secrets must differ");
        let first = json!({"message_id":"same", "text":a}).to_string();
        let second = json!({"message_id":"same", "text":b}).to_string();
        assert_eq!(redact(&c, &first).unwrap().0, redact(&c, &second).unwrap().0, "their sanitized forms deliberately match");
        record_message(&c, &first, 1).unwrap();
        assert!(record_message(&c, &second, 2).is_err(), "the original message digests differ");
        assert_eq!(record_message(&c, &first, 3).unwrap(), "same");
    }

    #[test]
    fn own_reviewer_prevents_a_waiting_report_from_being_frozen() {
        use serde_json::json;
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        let head = "b".repeat(40);
        enqueue(&c, "r", "refs/heads/x", &head, "req", 1).unwrap();
        reserve(&c, "r", "refs/heads/x", &head, "try", 10).unwrap();
        bind(&c, "try", "p", "run", "d").unwrap();
        let msg = json!({"message_id":"m", "kind":"report", "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"p", "run":"run"}, "body":{"delegation":"d", "status":"turn_ended", "report":format!("VERDICT: APPROVE {head}")}}).to_string();
        let mut msg: serde_json::Value = serde_json::from_str(&msg).unwrap();
        msg["sent_at"] = json!("1970-01-01T00:00:02Z");
        record_message(&c, &msg.to_string(), 2).unwrap();
        own_reviewer(&c, "r", "refs/heads/x", &head, 3).unwrap();
        assert_eq!(claim_verdict(&c, "try", "m").unwrap(), Claim::Ignored);
    }

    #[test]
    fn no_message_id_does_not_discard_the_raw_event() {
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        let raw = r#"{"kind":"report"}"#;
        let id = record_message(&c, raw, 3).unwrap();
        assert!(id.starts_with("sha256:"));
        assert_eq!(record_message(&c, raw, 4).unwrap(), id);
        assert_eq!(saved_message(&c, &id).unwrap().as_deref(), Some(raw));
        let malformed = "not-json";
        let malformed_id = record_message(&c, malformed, 5).unwrap();
        assert_eq!(saved_message(&c, &malformed_id).unwrap().as_deref(), Some(malformed));
    }
}
