//! People (mf-spl.7.3, docs/DESIGN-people.md): who mf knows as a person, by a stable handle.
//!
//! Until now the only notion of a person was the `user` string typed at `mf token add --user`.
//! This keeps a `people` row per person, so a person is something mf holds, not a string a token
//! happens to carry, and later (mf-spl.7.2) a provider login (`person_logins`) binds to it.
//!
//! The first open of mf.db by this build migrates, once (`meta` key `people_migrated`):
//! - every distinct `user` of tokens, passkeys, sessions and approvals becomes an active person;
//!   one with a person's own owner token gets the forge role `admin`;
//! - every other name the records hold (the token log, `identities`, `branch_owner`, grants; each
//!   repo's audit log and reviews once `mf serve` starts, `scan_history`) becomes a **tombstone**:
//!   a reserved handle with no login, so a later person can never be given a name, and with it the
//!   history, that someone else's records carry. A name seen where records name a person
//!   (`user`, `on_behalf_of`) is a person's tombstone and also reserves it as an agent name; a name
//!   seen only as an actor reserves it as a person's handle only, as agents' names are reused.
//!
//! Nothing historical is rewritten: records keep naming `alex`, which is now a handle. One
//! `people_migrated` line in the token log says what was made.

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Where a name was seen in the records: as a person (`user`, `on_behalf_of`) or as an actor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SeenAs {
    Actor,
    Person,
}

impl SeenAs {
    fn as_str(self) -> &'static str {
        match self {
            SeenAs::Actor => "actor",
            SeenAs::Person => "person",
        }
    }
}

/// The tables (from `store::open`'s setup).
pub fn setup(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS people (
            handle        TEXT PRIMARY KEY,
            display_name  TEXT NOT NULL,
            email         TEXT,
            state         TEXT NOT NULL,          -- active | suspended | removed | tombstone
            seen_as       TEXT,                   -- a tombstone's: person | actor
            last_verified INTEGER,
            created       TEXT NOT NULL,
            created_by    TEXT NOT NULL,
            removed_at    TEXT,
            removed_by    TEXT,
            removed_why   TEXT
         );
         CREATE TABLE IF NOT EXISTS person_logins (
            issuer     TEXT NOT NULL,
            sub        TEXT NOT NULL,
            handle     TEXT NOT NULL,
            bound_at   TEXT NOT NULL,
            bound_by   TEXT NOT NULL,
            last_signin TEXT,
            PRIMARY KEY (issuer, sub)
         );
         -- The issuer that first named each ID-token actor (mf-spl.7.3): no other may name it.
         CREATE TABLE IF NOT EXISTS oidc_actors (actor TEXT PRIMARY KEY, issuer TEXT NOT NULL, first_seen TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS forge_roles (
            kind  TEXT NOT NULL,
            scope TEXT NOT NULL,
            name  TEXT NOT NULL,
            role  TEXT NOT NULL,
            PRIMARY KEY (kind, scope, name, role)
         );",
    )
}

/// The issuer of a passkey-only person's login (no provider).
pub const LOCAL: &str = "mf:local";

/// A handle or name as mf records names one: letters, digits, '-', '_' or '.'.
pub fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 100 && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// A person or tombstone row.
#[derive(Debug, Clone, PartialEq)]
pub struct Person {
    pub handle: String,
    pub display_name: String,
    pub state: String,
    pub seen_as: Option<String>,
    pub created: String,
    pub created_by: String,
    pub admin: bool,
}

pub fn get(c: &Connection, handle: &str) -> Result<Option<Person>> {
    let row = c
        .query_row("SELECT handle, display_name, state, seen_as, created, created_by FROM people WHERE handle = ?1 COLLATE NOCASE", [handle], |r| {
            Ok(Person { handle: r.get(0)?, display_name: r.get(1)?, state: r.get(2)?, seen_as: r.get(3)?, created: r.get(4)?, created_by: r.get(5)?, admin: false })
        })
        .optional()?;
    row.map(|mut p| {
        p.admin = is_admin(c, &p.handle)?;
        Ok(p)
    })
    .transpose()
}

pub fn list(c: &Connection) -> Result<Vec<Person>> {
    let mut st = c.prepare("SELECT handle FROM people ORDER BY state = 'tombstone', handle")?;
    let handles: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    handles.iter().filter_map(|h| get(c, h).transpose()).collect()
}

pub fn is_admin(c: &Connection, handle: &str) -> Result<bool> {
    Ok(c.query_row("SELECT count(*) FROM forge_roles WHERE kind = 'person' AND scope = '' AND name = ?1 AND role = 'admin'", [handle], |r| r.get::<_, i64>(0))? > 0)
}

/// Why `agent` may not be an agent's name because of the people (None: it may): an active
/// person's handle, or a name the records hold as a person's.
pub fn reserved_for_agent(c: &Connection, agent: &str) -> Result<Option<String>> {
    Ok(get(c, agent)?.and_then(|p| match (p.state.as_str(), p.seen_as.as_deref()) {
        ("tombstone", Some("actor")) => None,
        ("tombstone", _) => Some(format!("{} is a former person's name in mf's records", p.handle)),
        _ => Some(format!("{} is a person", p.handle)),
    }))
}

/// Makes `handle` a person (active), as an operator adding a token for a new person does. A
/// tombstone is never revived here: its history is someone else's. Ok(true) if it was made.
pub fn add(c: &Connection, handle: &str, by: &str) -> Result<bool> {
    if !valid_name(handle) {
        bail!("a person's handle is letters, digits, '-', '_' or '.'");
    }
    match get(c, handle)? {
        Some(p) if p.state == "tombstone" => bail!(
            "{} is a name mf's records already hold (a former {}); a new person can't take it and its history: choose another",
            p.handle,
            p.seen_as.as_deref().unwrap_or("person")
        ),
        Some(p) if p.handle != handle => bail!("{handle} differs from the person {} only in case: use {}", p.handle, p.handle),
        Some(_) => Ok(false),
        None => {
            if agent_tokens(c, handle)? > 0 {
                bail!("{handle} is an agent's name (a token's --agent): a person can't take it");
            }
            insert(c, handle, by)?;
            Ok(true)
        }
    }
}

fn agent_tokens(c: &Connection, name: &str) -> Result<i64> {
    Ok(c.query_row("SELECT count(*) FROM tokens WHERE agent = ?1 COLLATE NOCASE", [name], |r| r.get(0))?)
}

fn insert(c: &Connection, handle: &str, by: &str) -> Result<()> {
    c.execute("INSERT INTO people (handle, display_name, state, created, created_by) VALUES (?1, ?1, 'active', ?2, ?3)", params![handle, now(), by])?;
    c.execute("INSERT OR IGNORE INTO person_logins (issuer, sub, handle, bound_at, bound_by) VALUES (?1, ?2, ?2, ?3, ?4)", params![LOCAL, handle, now(), by])?;
    Ok(())
}

/// Whether a person's own token makes them the forge's admin (mf-spl.7.3 review): an owner token
/// of no agent, unrestricted (every repo, merges, writes), unexpired, and a live admin grant on
/// `*` (the grants are the truth since mf-hz1.2: an owner an admin has lowered isn't one).
fn admin_token(c: &Connection, t: &crate::config::TokenEntry) -> Result<bool> {
    Ok(t.role == crate::config::Role::Owner
        && t.agent.is_none()
        && t.repos.is_none()
        && !t.read_only
        && !t.no_merge
        && !t.expired_at(chrono::Utc::now())
        && crate::grants::admin_everywhere(c, &t.user)?)
}

/// After a person's own token is added on the server's machine: they are the forge's admin if
/// it is an admin token (`admin_token`), as the migration makes today's owners.
pub fn admin_from_token(c: &Connection, t: &crate::config::TokenEntry) -> Result<()> {
    if admin_token(c, t)? {
        make_admin(c, &t.user)?;
    }
    Ok(())
}

/// Records that `handle` (a person) is an admin of the forge.
pub fn make_admin(c: &Connection, handle: &str) -> Result<()> {
    c.execute("INSERT OR IGNORE INTO forge_roles (kind, scope, name, role) VALUES ('person', '', ?1, 'admin')", [handle])?;
    Ok(())
}

/// Adds every name in `seen` that isn't a person or a live agent's name as a tombstone (a
/// person's tombstone wins over an actor's). The names made.
fn tombstone(c: &Connection, seen: &BTreeMap<String, SeenAs>, by: &str) -> Result<Vec<String>> {
    let mut made = vec![];
    for (name, as_) in seen {
        if !valid_name(name) || crate::config::RESERVED_ACTORS.contains(&name.as_str()) {
            continue;
        }
        let agent: i64 = c.query_row("SELECT count(*) FROM tokens WHERE agent = ?1", [name], |r| r.get(0))?;
        if agent > 0 && *as_ == SeenAs::Actor {
            continue;
        }
        match get(c, name)? {
            None => {
                c.execute(
                    "INSERT INTO people (handle, display_name, state, seen_as, created, created_by) VALUES (?1, ?1, 'tombstone', ?2, ?3, ?4)",
                    params![name, as_.as_str(), now(), by],
                )?;
                made.push(name.clone());
            }
            Some(p) if p.state == "tombstone" && *as_ == SeenAs::Person && p.seen_as.as_deref() == Some("actor") => {
                c.execute("UPDATE people SET seen_as = 'person' WHERE handle = ?1", [&p.handle])?;
            }
            Some(_) => {}
        }
    }
    Ok(made)
}

fn note(seen: &mut BTreeMap<String, SeenAs>, name: Option<&str>, as_: SeenAs) {
    if let Some(n) = name.filter(|n| !n.is_empty()) {
        let e = seen.entry(n.to_string()).or_insert(as_);
        *e = (*e).max(as_);
    }
}

/// The names an audit log's lines carry: actors (`actor`, `agent`, `by`) and people (`user`,
/// `on_behalf_of`).
fn names_in_log(text: &str, seen: &mut BTreeMap<String, SeenAs>) {
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        for k in ["actor", "agent", "by"] {
            note(seen, v[k].as_str(), SeenAs::Actor);
        }
        for k in ["user", "on_behalf_of"] {
            note(seen, v[k].as_str(), SeenAs::Person);
        }
    }
}

fn single_column(c: &Connection, sql: &str) -> Result<Vec<String>> {
    let mut st = c.prepare(sql)?;
    let v = st.query_map([], |r| r.get::<_, Option<String>>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v.into_iter().flatten().collect())
}

/// The once-only migration from mf.db alone (called by `store::open`; `scan_history` adds what
/// the repos hold). `dir` is the data root, for the token log.
pub fn migrate(c: &Connection, dir: &std::path::Path) -> Result<()> {
    const DONE: &str = "people_migrated";
    let done = |c: &Connection| -> rusqlite::Result<bool> { c.query_row("SELECT count(*) FROM meta WHERE key = ?1", [DONE], |r| r.get::<_, i64>(0)).map(|n| n > 0) };
    if done(c)? {
        return Ok(());
    }
    c.execute_batch("BEGIN IMMEDIATE")?;
    let r = (|| -> Result<Option<Value>> {
        if done(c)? {
            return Ok(None);
        }
        let mut people = BTreeSet::new();
        for sql in ["SELECT user FROM tokens", "SELECT user FROM passkeys", "SELECT user FROM sessions", "SELECT user FROM approvals"] {
            people.extend(single_column(c, sql)?);
        }
        let mut made = vec![];
        let mut skipped = vec![];
        // Names that are both a person's (a token's user) and an agent's (another token's
        // --agent), possible before mf-spl.7.3: the person is made all the same (their own
        // tokens are theirs), and the agent keeps its bare-name grants.
        let mut also_agents = vec![];
        for p in &people {
            // A user string that isn't a valid handle (none should be: tokens check it) is left
            // to the operator, said in the audit line with why.
            if !valid_name(p) {
                skipped.push(json!({ "name": p, "why": "not a valid handle" }));
                continue;
            }
            match get(c, p)? {
                Some(o) if o.handle == *p => {}
                Some(o) => skipped.push(json!({ "name": p, "why": format!("differs from the person {} only in case", o.handle) })),
                None => {
                    insert(c, p, "migration")?;
                    if agent_tokens(c, p)? > 0 {
                        also_agents.push(p.clone());
                    }
                    made.push(p.clone());
                }
            }
        }
        let mut admins = vec![];
        for t in crate::store::tokens(c)? {
            if !admins.contains(&t.user) && admin_token(c, &t)? {
                make_admin(c, &t.user)?;
                admins.push(t.user.clone());
            }
        }
        let mut seen = BTreeMap::new();
        match std::fs::read_to_string(dir.join("audit.jsonl")) {
            Ok(text) => names_in_log(&text, &mut seen),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("reading the token log for its names"),
        }
        for n in single_column(c, "SELECT actor FROM identities")? {
            note(&mut seen, Some(&n), SeenAs::Actor);
        }
        for n in single_column(c, "SELECT actor FROM branch_owner")? {
            note(&mut seen, Some(&n), SeenAs::Actor);
        }
        for n in single_column(c, "SELECT principal FROM grants")? {
            note(&mut seen, Some(&n), SeenAs::Actor);
        }
        let tombstones = tombstone(c, &seen, "migration")?;
        c.execute("INSERT INTO meta (key, value) VALUES (?1, ?2)", params![DONE, now()])?;
        // A fresh data root has nothing to migrate, and says nothing.
        if made.is_empty() && tombstones.is_empty() && skipped.is_empty() {
            return Ok(None);
        }
        Ok(Some(json!({ "people": made, "admins": admins, "tombstones": tombstones, "skipped": skipped, "also_agents": also_agents })))
    })();
    match r {
        Ok(said) => {
            c.execute_batch("COMMIT")?;
            if let Some(d) = said {
                crate::audit::append_file(&dir.join("audit.jsonl"), "mf", "people_migrated", d)?;
            }
            Ok(())
        }
        Err(e) => {
            let _ = c.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// The repos' own records, once (`meta` key `people_history_scanned`), from `mf serve`'s start:
/// each repo's audit log and its reviews' verdicts and thread messages. Names not yet people
/// become tombstones; one `people_history_scanned` line in the token log says which.
pub fn scan_history(root: &crate::config::Root) -> Result<Vec<String>> {
    const DONE: &str = "people_history_scanned";
    let c = crate::store::open(&root.dir)?;
    if c.query_row("SELECT count(*) FROM meta WHERE key = ?1", [DONE], |r| r.get::<_, i64>(0))? > 0 {
        return Ok(vec![]);
    }
    let mut seen = BTreeMap::new();
    let mut repos = vec![];
    for e in std::fs::read_dir(root.repos_dir())?.flatten() {
        let Some(name) = e.file_name().to_str().and_then(|n| n.strip_suffix(".git")).map(str::to_string) else { continue };
        let dir = e.path();
        let (log, _) = crate::audit::read(&dir).with_context(|| format!("reading {name}'s audit log"))?;
        names_in_log(&log, &mut seen);
        for (_, sha, doc) in crate::review::list(&dir).with_context(|| format!("reading {name}'s reviews"))? {
            for v in &doc.verdicts {
                note(&mut seen, Some(&v.actor), SeenAs::Actor);
                note(&mut seen, v.on_behalf_of.as_deref(), SeenAs::Person);
            }
            for t in crate::review::threads(&dir, &sha).with_context(|| format!("reading {name}'s review threads"))? {
                note(&mut seen, Some(&t.opened_by), SeenAs::Person);
                for m in &t.messages {
                    note(&mut seen, Some(&m.by), SeenAs::Actor);
                    note(&mut seen, m.on_behalf_of.as_deref(), SeenAs::Person);
                }
            }
        }
        repos.push(name);
    }
    c.execute_batch("BEGIN IMMEDIATE")?;
    let made = match tombstone(&c, &seen, "migration").and_then(|m| {
        c.execute("INSERT OR IGNORE INTO meta (key, value) VALUES (?1, ?2)", params![DONE, now()])?;
        Ok(m)
    }) {
        Ok(m) => {
            c.execute_batch("COMMIT")?;
            m
        }
        Err(e) => {
            let _ = c.execute_batch("ROLLBACK");
            return Err(e);
        }
    };
    if !made.is_empty() {
        crate::audit::append_file(&root.audit_path(), "mf", "people_history_scanned", json!({ "repos": repos, "tombstones": made }))?;
    }
    Ok(made)
}

/// `mf person list --root`: people first, then tombstones.
pub fn list_json(c: &Connection) -> Result<Value> {
    Ok(json!(list(c)?.into_iter().map(|p| json!({ "handle": p.handle, "display_name": p.display_name, "state": p.state, "seen_as": p.seen_as, "admin": p.admin, "created": p.created, "created_by": p.created_by })).collect::<Vec<_>>()))
}

#[cfg(test)]
mod tests;
