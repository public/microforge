//! Renewing a token that is still in use (mf-hz1.6), with its person's passkey.
//!
//! mf records when each token was last used (`token_use`, at most one write an hour per token:
//! `touch`). Seven days before a token expires, if it was used in the last 30 days, mf asks its
//! person to approve keeping it 90 more days, with a passkey (mf's own approvals), and tells them
//! through their linked wicket identity, as it tells `[wake] owners` (mf-qiix). One reminder
//! follows; with no answer the token expires as before.
//!
//! On approval mf moves the SAME token's expiry: its secret (its hash, so its id) never changes,
//! so nothing is copied or replaced. Only the token's person can approve, since only their passkey
//! signs their approvals; and only an ask mf itself made (recorded here by its id) renews, so no
//! token renews itself or another, whatever approval it asks its person for (`POST
//! /api/approvals`). There is no API that moves a token's expiry.

use crate::config::Root;
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::json;

/// How long before its expiry a token in use is asked about.
pub const ASK_BEFORE_S: i64 = 7 * 86_400;
/// How recently a token must have been used to be asked about.
pub const USED_WITHIN_S: i64 = 30 * 86_400;
/// How much longer an approved token lives, from the expiry it had.
pub const EXTEND_S: i64 = 90 * 86_400;
/// The one reminder: this long after the ask, or a day before the expiry if that is sooner (but
/// never within 12 hours of the ask).
const REMIND_AFTER_S: i64 = 3 * 86_400;
/// How often `touch` writes a token's last use, at most.
const TOUCH_EVERY_S: i64 = 3_600;

/// The tables (from `store::open`'s setup).
pub fn setup(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS token_use (sha256 TEXT PRIMARY KEY, last_used INTEGER NOT NULL);
         -- One renewal ask per token and expiry: the approval mf asked for (claim:… while a pass asks; NULL until an ask could
         -- be made: no passkey yet), when, whether the reminder went out, and when it was renewed.
         CREATE TABLE IF NOT EXISTS token_renewals (sha256 TEXT NOT NULL, expires TEXT NOT NULL, approval TEXT, asked INTEGER NOT NULL, reminded INTEGER NOT NULL DEFAULT 0, renewed INTEGER, PRIMARY KEY (sha256, expires));",
    )
}

fn last_written() -> &'static std::sync::Mutex<std::collections::HashMap<String, i64>> {
    static LAST_WRITTEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, i64>>> = std::sync::OnceLock::new();
    LAST_WRITTEN.get_or_init(Default::default)
}

/// Records that the token with hash `sha256` was used at `now` (unix seconds): written at most
/// once an hour per token, so a busy token doesn't write mf.db on every request. Best effort.
pub fn touch(root: &Root, sha256: &str, now: i64) {
    {
        let mut m = last_written().lock().unwrap();
        if m.get(sha256).is_some_and(|t| now - t < TOUCH_EVERY_S) {
            return;
        }
        m.insert(sha256.to_string(), now);
    }
    let r = crate::store::open(&root.dir).and_then(|c| {
        c.execute("INSERT INTO token_use (sha256, last_used) VALUES (?1, ?2) ON CONFLICT(sha256) DO UPDATE SET last_used = MAX(last_used, excluded.last_used)", params![sha256, now])?;
        Ok(())
    });
    if let Err(e) = r {
        last_written().lock().unwrap().remove(sha256);
        eprintln!("mf: recording a token's use: {e:#}");
    }
}

/// When each token was last used (unix seconds), by hash.
pub fn last_used(c: &Connection) -> Result<std::collections::HashMap<String, i64>> {
    let mut st = c.prepare("SELECT sha256, last_used FROM token_use")?;
    let v = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?.collect::<rusqlite::Result<_>>()?;
    Ok(v)
}

/// A last use as `mf token list` shows it (RFC 3339), or None if never recorded.
pub fn shown(t: Option<&i64>) -> Option<String> {
    t.and_then(|t| chrono::DateTime::from_timestamp(*t, 0)).map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

fn parse(e: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(e).ok().map(|t| t.with_timezone(&chrono::Utc))
}

fn rfc(t: chrono::DateTime<chrono::Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// What the person is asked to approve: which token, whose, and the dates. The passkey signs it.
fn action(t: &crate::config::TokenEntry, old: &str, new: &str) -> String {
    let who = match &t.agent {
        Some(a) => format!("{a}'s token for {}", t.user),
        None => format!("{}'s own token", t.user),
    };
    format!("keep token {} ({who}) 90 more days: its expiry moves from {old} to {new}; the token itself stays the same", t.id())
}

/// A token's renewal ask: the approval asked for (None: no passkey to ask with yet), when, and
/// whether the reminder went out.
struct Asked {
    approval: Option<String>,
    asked: i64,
    reminded: bool,
}

/// One pass (hourly, from `mf serve`): asks about tokens in use that expire within seven days,
/// reminds once, and renews those whose ask was approved. What it did, one line each.
pub fn run_once(root: &Root, now: chrono::DateTime<chrono::Utc>) -> Result<Vec<String>> {
    let c = crate::store::open(&root.dir)?;
    let used = last_used(&c)?;
    let mut said = vec![];
    for t in crate::store::tokens(&c)? {
        // One token's error (mf.db busy, the audit log unwritable) is said and the pass goes on
        // to the others; the next pass tries it again.
        match one(root, &c, &used, &t, now) {
            Ok(line) => said.extend(line),
            Err(e) => said.push(format!("token {}: renewal: {e:#}", t.id())),
        }
    }
    Ok(said)
}

/// A claim on a token's ask, held while one pass asks (`CLAIM_PREFIX` + who), so two passes at
/// once (two `mf serve`s) don't both ask: the second finds the row claimed and leaves it.
const CLAIM_PREFIX: &str = "claim:";
/// A claim older than this is a pass that died mid-ask: another pass may take it over.
const CLAIM_STALE_S: i64 = 600;

fn one(root: &Root, c: &Connection, used: &std::collections::HashMap<String, i64>, t: &crate::config::TokenEntry, now: chrono::DateTime<chrono::Utc>) -> Result<Option<String>> {
    let Some(old) = t.expires.clone() else { return Ok(None) };
    let Some(exp) = parse(&old) else { return Ok(None) };
    if exp <= now || (exp - now).num_seconds() > ASK_BEFORE_S {
        return Ok(None);
    }
    let row: Option<(Option<String>, i64, i64, Option<i64>)> = c
        .query_row("SELECT approval, asked, reminded, renewed FROM token_renewals WHERE sha256 = ?1 AND expires = ?2", params![t.sha256, old], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()?;
    let row = match row {
        Some((_, _, _, Some(_))) => return Ok(None),
        Some((approval, asked, reminded, None)) => Some(Asked { approval, asked, reminded: reminded != 0 }),
        None => None,
    };
    let text = action(t, &old, &rfc(exp + chrono::Duration::seconds(EXTEND_S)));
    match row {
        // Another pass is asking right now.
        Some(Asked { approval: Some(ref id), asked, .. }) if id.starts_with(CLAIM_PREFIX) && now.timestamp() - asked < CLAIM_STALE_S => Ok(None),
        Some(Asked { approval: Some(ref id), asked, reminded }) if !id.starts_with(CLAIM_PREFIX) => follow_up(root, c, t, &text, id, asked, reminded, now),
        // Not asked yet (or no passkey to ask with last time, or a dead pass's claim): only a
        // token used lately.
        _ if !used.get(&t.sha256).is_some_and(|u| now.timestamp() - u <= USED_WITHIN_S) => Ok(None),
        row => {
            let first = row.is_none();
            let held = row.and_then(|r| r.approval);
            ask(root, c, t, &text, first, held.as_deref(), now)
        }
    }
}

/// Claims the token's ask row for this pass: true if this pass holds it (a new row, or one with
/// no ask or with the stale claim `held`), false if another pass got there first.
fn claim(c: &Connection, t: &crate::config::TokenEntry, old: &str, mine: &str, held: Option<&str>, now: i64) -> Result<bool> {
    let n = match held {
        None => {
            let n = c.execute("INSERT OR IGNORE INTO token_renewals (sha256, expires, approval, asked) VALUES (?1, ?2, ?3, ?4)", params![t.sha256, old, mine, now])?;
            if n == 0 {
                c.execute("UPDATE token_renewals SET approval = ?3, asked = ?4 WHERE sha256 = ?1 AND expires = ?2 AND approval IS NULL AND renewed IS NULL", params![t.sha256, old, mine, now])?
            } else {
                n
            }
        }
        Some(h) => c.execute("UPDATE token_renewals SET approval = ?3, asked = ?4 WHERE sha256 = ?1 AND expires = ?2 AND approval = ?5 AND renewed IS NULL", params![t.sha256, old, mine, now, h])?,
    };
    Ok(n == 1)
}

/// Asks the token's person, records the ask and tells them. With no way to ask (no passkey),
/// says so once and asks again on later passes.
fn ask(root: &Root, c: &Connection, t: &crate::config::TokenEntry, text: &str, first: bool, held: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> Result<Option<String>> {
    let old = t.expires.clone().unwrap_or_default();
    let until = parse(&old).map_or(0, |e| e.timestamp());
    let mine = format!("{CLAIM_PREFIX}{}:{}", std::process::id(), crate::passkeys::random_hex(8));
    if !claim(c, t, &old, &mine, held, now.timestamp())? {
        return Ok(None);
    }
    match crate::passkeys::ask_until(root, &t.user, "mf", text, until) {
        Ok(ask) => {
            let id = ask["id"].as_str().unwrap_or_default().to_string();
            c.execute("UPDATE token_renewals SET approval = ?3 WHERE sha256 = ?1 AND expires = ?2 AND approval = ?4", params![t.sha256, old, id, mine])?;
            let url = ask["url"].as_str().unwrap_or("");
            // Told first: an audit log that can't be written is an error of this pass, but
            // doesn't keep the ask from its person.
            let told = tell(root, t, "token_renewal", text, url, &old);
            crate::audit::append_file(&root.audit_path(), "mf", "token_renewal_ask", json!({ "token": t.id(), "user": t.user, "agent": t.agent, "expires": old, "approval": id }))?;
            told?;
            Ok(Some(format!("asked {} to keep token {}", t.user, t.id())))
        }
        Err(e) => {
            // Give the claim back, to ask on a later pass once there is a passkey (the row stays,
            // so this is said once).
            c.execute("UPDATE token_renewals SET approval = NULL WHERE sha256 = ?1 AND expires = ?2 AND approval = ?3", params![t.sha256, old, mine])?;
            if first {
                eprintln!("mf: can't ask {} to keep token {} (expires {old}): {e}", t.user, t.id());
            }
            Ok(None)
        }
    }
}

/// An asked token: renewed if approved, else reminded once.
#[allow(clippy::too_many_arguments)]
fn follow_up(root: &Root, c: &Connection, t: &crate::config::TokenEntry, text: &str, id: &str, asked: i64, reminded: bool, now: chrono::DateTime<chrono::Utc>) -> Result<Option<String>> {
    let old = t.expires.clone().unwrap_or_default();
    match crate::passkeys::approval_state(root, &t.user, text, id) {
        Ok("approved") => Ok(renew(root, id)?.then(|| format!("renewed token {}", t.id()))),
        Ok("waiting") if !reminded => {
            let exp = parse(&old).map_or(0, |e| e.timestamp());
            let remind_at = (asked + REMIND_AFTER_S).min(exp - 86_400).max(asked + 12 * 3_600);
            if now.timestamp() < remind_at {
                return Ok(None);
            }
            // Only the pass that sets it reminds (two passes at once remind once).
            if c.execute("UPDATE token_renewals SET reminded = 1 WHERE sha256 = ?1 AND expires = ?2 AND reminded = 0", params![t.sha256, old])? != 1 {
                return Ok(None);
            }
            let url = crate::passkeys::approval_url(root, id).unwrap_or_default();
            let told = tell(root, t, "token_renewal_reminder", text, &url, &old);
            crate::audit::append_file(&root.audit_path(), "mf", "token_renewal_reminder", json!({ "token": t.id(), "user": t.user, "agent": t.agent, "expires": old, "approval": id }))?;
            told?;
            Ok(Some(format!("reminded {} of token {}", t.user, t.id())))
        }
        _ => Ok(None),
    }
}

/// Tells the token's person (their linked wicket identity) of a renewal ask. Best effort, but
/// never silent: the ask is on their /ui/needs and approval page whatever happens here, and a
/// person with no inbox (no linked identity) is logged, audited and named to `[wake] owners`. With
/// no wicket gateway at all nobody can be told: that is logged, not blamed on the person's inbox.
fn tell(root: &Root, t: &crate::config::TokenEntry, kind: &str, text: &str, url: &str, old: &str) -> Result<()> {
    let reminder = if kind.ends_with("reminder") { "reminder: " } else { "" };
    let msg = format!("{reminder}token {} expires {old}: approve with your passkey to {text}: {url}", t.id());
    let body = json!({
        "kind": kind, "token": t.id(), "user": t.user, "agent": t.agent, "expires": old,
        "approve": url, "why": msg, "text": msg, "message": msg,
    });
    match crate::wake::tell_person(root, &t.user, kind, body) {
        crate::wake::Told::Sent => return Ok(()),
        crate::wake::Told::NoGateway => {
            eprintln!("mf: no [wake] gateway, so nobody is told of {kind} for token {} ({}, expires {old}); its ask waits on their /ui/needs page and at {url}", t.id(), t.user);
            return Ok(());
        }
        crate::wake::Told::NoInbox => {}
    }
    let msg = format!("{} has an expiring token and no inbox: token {} expires {old}; its ask waits on their /ui/needs page and at {url}", t.user, t.id());
    eprintln!("mf: {msg}");
    let line = json!({ "token": t.id(), "user": t.user, "agent": t.agent, "expires": old });
    let body = json!({
        "kind": "token_renewal_no_inbox", "token": t.id(), "user": t.user, "agent": t.agent, "expires": old,
        "approve": url, "why": msg, "text": msg, "message": msg,
    });
    crate::wake::tell_owner(root, "token_renewal_no_inbox", body);
    crate::audit::append_file(&root.audit_path(), "mf", "token_renewal_no_inbox", line)?;
    Ok(())
}

/// Renews the token whose renewal ask is approval `id`, if it is mf's own ask, approved by the
/// token's person, and the token still has the expiry it was asked about: the same token's expiry
/// moves 90 days; its secret is untouched. True if it moved. Called when the approval is given
/// and by each pass. Any other approval (one a token asked for itself) renews nothing.
pub fn renew(root: &Root, id: &str) -> Result<bool> {
    let c = crate::store::open(&root.dir)?;
    let Some((sha, old)) = c
        .query_row("SELECT sha256, expires FROM token_renewals WHERE approval = ?1 AND renewed IS NULL", [id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .optional()?
    else {
        return Ok(false);
    };
    let Some(t) = crate::store::tokens(&c)?.into_iter().find(|t| t.sha256 == sha) else { return Ok(false) };
    if t.expires.as_deref() != Some(old.as_str()) {
        return Ok(false);
    }
    let Some(exp) = parse(&old) else { return Ok(false) };
    let new = rfc(exp + chrono::Duration::seconds(EXTEND_S));
    // The approval must be the token's person's, of exactly this renewal.
    if crate::passkeys::approval_state(root, &t.user, &action(&t, &old, &new), id).ok() != Some("approved") {
        return Ok(false);
    }
    let tx = c.unchecked_transaction()?;
    let moved = tx.execute("UPDATE tokens SET expires = ?1 WHERE sha256 = ?2 AND expires = ?3", params![new, sha, old])?;
    if moved != 1 {
        return Ok(false);
    }
    tx.execute("UPDATE token_renewals SET renewed = ?1 WHERE sha256 = ?2 AND expires = ?3", params![chrono::Utc::now().timestamp(), sha, old])?;
    // The audit line before the commit: if it can't be written the expiry doesn't move (the
    // transaction rolls back), so no expiry moves unrecorded. A commit failing after it leaves a
    // line for a renewal that didn't happen, which the token list shows plainly.
    crate::audit::append_file(&root.audit_path(), &t.user, "token_renew", json!({ "token": t.id(), "user": t.user, "agent": t.agent, "from": old, "to": new, "approval": id }))?;
    tx.commit()?;
    Ok(true)
}

/// Runs a pass every hour, the first at once.
pub fn spawn(root: Root) {
    std::thread::spawn(move || loop {
        match run_once(&root, chrono::Utc::now()) {
            Ok(said) => said.iter().for_each(|s| eprintln!("mf: {s}")),
            Err(e) => eprintln!("mf: token renewals: {e:#}"),
        }
        std::thread::sleep(std::time::Duration::from_secs(3_600));
    });
}

#[cfg(test)]
mod tests;
