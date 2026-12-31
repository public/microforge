//! Grants, not accounts (mf-hz1.2): mf keeps "this principal has this role on this repo".
//!
//! A principal is the actor mf's records name (a token's agent, else its person; later a wicket
//! identity or `passkey:<person>`). Four roles, each including the one before:
//!   read      fetch and read the API
//!   write     push branches (its patterns, `agent/*` by default), run CI, request review
//!   maintain  approve, review verdicts, merge and queue merges, own a failed batch
//!   admin     the repo's settings, its grants, tags, identities; acts as an owner there. Only a
//!             token whose role is owner takes it: an agent's token is capped at maintain.
//!
//! A request's principal is resolved against its grants once, at the door (`resolve`): the role
//! sets the per-request fields every later check already reads (`read_only`, `no_merge`, `push`,
//! owner). A principal with no grant at all keeps its token's legacy flags, so nothing a grant
//! doesn't cover is widened (a principal mf holds no grant and no token for, an ID token's person,
//! keeps its own flags everywhere: nothing records what it may do); tokens are migrated to grants when the database opens, and a new
//! token writes its grant (`for_token`).

use crate::base::Error;
use crate::config::{Principal, Role, Root, TokenEntry};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum GrantRole {
    Read,
    Write,
    Maintain,
    Admin,
}

impl GrantRole {
    pub fn parse(s: &str) -> Option<GrantRole> {
        Some(match s {
            "read" => GrantRole::Read,
            "write" => GrantRole::Write,
            "maintain" => GrantRole::Maintain,
            "admin" => GrantRole::Admin,
            _ => return None,
        })
    }
    pub fn as_str(self) -> &'static str {
        match self {
            GrantRole::Read => "read",
            GrantRole::Write => "write",
            GrantRole::Maintain => "maintain",
            GrantRole::Admin => "admin",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Grant {
    pub principal: String,
    /// A repo, or `*` for every repo.
    pub repo: String,
    pub role: GrantRole,
    /// The branches a write or maintain grant may push; None: any but main.
    pub push: Option<Vec<String>>,
    pub expires: Option<String>,
    pub created_by: String,
    pub created: String,
}

impl Grant {
    pub fn json(&self) -> Value {
        json!({ "principal": self.principal, "repo": self.repo, "role": self.role.as_str(), "push": self.push, "expires": self.expires, "created_by": self.created_by, "created": self.created })
    }
    fn expired(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        self.expires.as_deref().is_some_and(|e| chrono::DateTime::parse_from_rfc3339(e).map_or(true, |t| t <= now))
    }
}

/// The table, and the one-time migration of tokens into grants. Called when the database opens.
pub fn setup(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS grants (principal TEXT NOT NULL, repo TEXT NOT NULL, role TEXT NOT NULL, push TEXT, expires TEXT, created_by TEXT NOT NULL, created TEXT NOT NULL, PRIMARY KEY (principal, repo))",
    )
}

/// Every existing token's equivalent grants, once (recorded in `meta`).
pub fn migrate(c: &Connection) -> anyhow::Result<()> {
    const DONE: &str = "grants_migrated";
    let done = |c: &Connection| -> rusqlite::Result<bool> { c.query_row("SELECT count(*) FROM meta WHERE key = ?1", [DONE], |r| r.get::<_, i64>(0)).map(|n| n > 0) };
    if done(c)? {
        return Ok(());
    }
    c.execute_batch("BEGIN IMMEDIATE")?;
    let r = (|| -> anyhow::Result<()> {
        if done(c)? {
            return Ok(());
        }
        for t in crate::store::tokens(c)? {
            for_token(c, &t)?;
        }
        c.execute("INSERT INTO meta (key, value) VALUES (?1, ?2)", params![DONE, chrono::Utc::now().to_rfc3339()])?;
        Ok(())
    })();
    match r {
        Ok(()) => c.execute_batch("COMMIT").map_err(Into::into),
        Err(e) => {
            let _ = c.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// The grants a token's flags amount to: (repo, role, push).
pub fn of_token(t: &TokenEntry) -> Vec<(String, GrantRole, Option<Vec<String>>)> {
    let role = if t.role == Role::Owner {
        GrantRole::Admin
    } else if t.read_only || t.role == Role::Reader {
        GrantRole::Read
    } else if t.no_merge {
        GrantRole::Write
    } else {
        GrantRole::Maintain
    };
    let push = (role == GrantRole::Write || role == GrantRole::Maintain).then(|| t.push.clone()).flatten();
    let mut v: Vec<(String, GrantRole, Option<Vec<String>>)> = match &t.repos {
        None => vec![("*".into(), role, push)],
        Some(rs) => rs.iter().map(|r| (r.clone(), role, push.clone())).collect(),
    };
    for r in t.read_repos.iter().flatten() {
        if !v.iter().any(|(x, ..)| x == r) {
            v.push((r.clone(), GrantRole::Read, None));
        }
    }
    v
}

/// The key a principal's grants are held under (mf-spl.7.3): a person's is `person:<handle>`, an
/// agent's its bare name (agents' names carry no ':'), so a person and an agent never share
/// grants, whatever they are called.
pub fn key(agent: Option<&str>, user: &str) -> String {
    match agent {
        Some(a) => a.to_string(),
        None => format!("{PERSON}{user}"),
    }
}

/// The prefix of a person's grant key.
pub const PERSON: &str = "person:";

/// The key of the principal a request acts as.
pub fn key_of(p: &Principal) -> String {
    key(p.agent.as_deref(), &p.user)
}

/// Records a token's grants (the highest role per repo wins when its principal has several).
pub fn for_token(c: &Connection, t: &TokenEntry) -> anyhow::Result<()> {
    let who = key(t.agent.as_deref(), &t.user);
    for (repo, role, push) in of_token(t) {
        merge(c, &Grant { principal: who.clone(), repo, role, push, expires: None, created_by: "token".into(), created: chrono::Utc::now().to_rfc3339() })?;
    }
    Ok(())
}

/// Adds a grant unless the principal already holds an equal or higher one on that repo; an
/// equal one's push patterns widen to both.
fn merge(c: &Connection, g: &Grant) -> anyhow::Result<()> {
    match get(c, &g.principal, &g.repo)? {
        Some(old) if old.role > g.role => Ok(()),
        Some(old) if old.role == g.role => {
            let push = match (&old.push, &g.push) {
                (Some(a), Some(b)) => Some(a.iter().chain(b).fold(Vec::new(), |mut v: Vec<String>, x| {
                    if !v.contains(x) {
                        v.push(x.clone());
                    }
                    v
                })),
                _ => None,
            };
            put(c, &Grant { push, ..old })
        }
        _ => put(c, g),
    }
}

/// The bare-name row kept beside a person's grant (mf-spl.7.3 review): the previous build reads a
/// person's grants by their bare name, so until a later bead drops it every write and removal of
/// `person:<h>` is mirrored there, and a rollback finds each person's grants as they were. None for
/// an agent's key, and for a person whose name is also an agent's (possible before mf-spl.7.3):
/// that bare row is the agent's own. The new build reads a person only under `person:<h>`, and no
/// new agent can take a person's name, so nothing new reads the mirror.
fn legacy_twin(c: &Connection, principal: &str) -> anyhow::Result<Option<String>> {
    let Some(h) = principal.strip_prefix(PERSON) else { return Ok(None) };
    let agents: i64 = c.query_row("SELECT count(*) FROM tokens WHERE agent = ?1", [h], |r| r.get(0))?;
    Ok((agents == 0).then(|| h.to_string()))
}

/// Whether person `handle` holds a live admin grant on every repo (`*`): under their person key,
/// or their bare name before the grants are typed (the people migration runs first).
pub fn admin_everywhere(c: &Connection, handle: &str) -> anyhow::Result<bool> {
    for k in [key(None, handle), handle.to_string()] {
        if let Some(g) = get(c, &k, "*")? {
            return Ok(g.role == GrantRole::Admin && !g.expired(chrono::Utc::now()));
        }
    }
    Ok(false)
}

pub(crate) fn put(c: &Connection, g: &Grant) -> anyhow::Result<()> {
    put_one(c, g)?;
    if let Some(bare) = legacy_twin(c, &g.principal)? {
        put_one(c, &Grant { principal: bare, ..g.clone() })?;
    }
    Ok(())
}

fn put_one(c: &Connection, g: &Grant) -> anyhow::Result<()> {
    c.execute(
        "INSERT INTO grants (principal, repo, role, push, expires, created_by, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(principal, repo) DO UPDATE SET role = excluded.role, push = excluded.push, expires = excluded.expires, created_by = excluded.created_by, created = excluded.created",
        params![g.principal, g.repo, g.role.as_str(), g.push.as_ref().map(|p| serde_json::to_string(p).unwrap()), g.expires, g.created_by, g.created],
    )?;
    Ok(())
}

fn from_row(r: &rusqlite::Row) -> rusqlite::Result<Grant> {
    let role: String = r.get(2)?;
    Ok(Grant {
        principal: r.get(0)?,
        repo: r.get(1)?,
        // An unreadable role is the weakest one: fail closed.
        role: GrantRole::parse(&role).unwrap_or(GrantRole::Read),
        push: r.get::<_, Option<String>>(3)?.and_then(|s| serde_json::from_str(&s).ok()),
        expires: r.get(4)?,
        created_by: r.get(5)?,
        created: r.get(6)?,
    })
}

const COLS: &str = "principal, repo, role, push, expires, created_by, created";

fn get(c: &Connection, principal: &str, repo: &str) -> anyhow::Result<Option<Grant>> {
    let mut st = c.prepare(&format!("SELECT {COLS} FROM grants WHERE principal = ?1 AND repo = ?2"))?;
    Ok(st.query_map(params![principal, repo], from_row)?.next().transpose()?)
}

/// A principal's grants (every repo), or every grant on one repo (`principal` None).
pub fn list(c: &Connection, repo: Option<&str>, principal: Option<&str>) -> anyhow::Result<Vec<Grant>> {
    let mut st = c.prepare(&format!("SELECT {COLS} FROM grants WHERE (?1 IS NULL OR repo = ?1) AND (?2 IS NULL OR principal = ?2) ORDER BY repo, principal"))?;
    Ok(st.query_map(params![repo, principal], from_row)?.collect::<rusqlite::Result<Vec<_>>>()?)
}

type Rights = (GrantRole, Option<Vec<String>>);

/// What mf holds for a principal.
enum Held {
    /// No grant and no token (an ID token's person, say): its own flags decide. Documented, not
    /// widened: the grants can't say anything about someone mf keeps no record of.
    Legacy,
    /// Tokens but no grant: access removed.
    Revoked,
    /// Its grants, expired ones too (an expired grant on a repo still shadows `*`).
    Grants(Vec<Grant>),
}

fn held(c: &Connection, who: &str) -> anyhow::Result<Held> {
    let all = list(c, None, Some(who))?;
    if all.is_empty() {
        // Someone with tokens whose grants were all removed has lost their access; only a
        // principal mf holds no token for keeps its own flags.
        let tokens: i64 = match who.strip_prefix(PERSON) {
            Some(person) => c.query_row("SELECT count(*) FROM tokens WHERE agent IS NULL AND user = ?1", [person], |r| r.get(0))?,
            None => c.query_row("SELECT count(*) FROM tokens WHERE agent = ?1", [who], |r| r.get(0))?,
        };
        return Ok(if tokens > 0 { Held::Revoked } else { Held::Legacy });
    }
    Ok(Held::Grants(all))
}

/// Whether mf has no grant and no token for the principal: it is new.
pub fn is_new_principal(c: &Connection, who: &str) -> anyhow::Result<bool> {
    Ok(matches!(held(c, who)?, Held::Legacy))
}

fn best(hits: &[&Grant]) -> Option<Rights> {
    let best = hits.iter().map(|g| g.role).max()?;
    let at: Vec<&&Grant> = hits.iter().filter(|g| g.role == best).collect();
    let push = if at.iter().any(|g| g.push.is_none()) { None } else { Some(at.iter().flat_map(|g| g.push.clone().unwrap_or_default()).collect()) };
    Some((best, push))
}

/// The role on `repo`: a grant on the repo itself beats one on `*` (a principal admin everywhere
/// may be only a reader of one repo), and an expired own grant is no access, not a fall back to
/// `*`. None: no live grant.
fn on_repo(all: &[Grant], repo: &str, now: chrono::DateTime<chrono::Utc>) -> Option<Rights> {
    let own: Vec<&Grant> = all.iter().filter(|g| g.repo == repo).collect();
    let src = if own.is_empty() { all.iter().filter(|g| g.repo == "*").collect() } else { own };
    best(&src.into_iter().filter(|g| !g.expired(now)).collect::<Vec<_>>())
}

/// Sets `p`'s per-request rights for a request on `repo` from its grants, or says why it may not
/// use the repo. Without any grant or token, the principal's own flags decide as they did.
pub fn resolve(root: &Root, p: &mut Principal, repo: &str) -> Result<(), String> {
    // An archived repository's own marker says who reads it, not grants (mf-lmtk).
    let archived = crate::archived_repo::resolve(root, p, repo)?;
    let who = key_of(p);
    let found = crate::store::open(&root.dir).and_then(|c| held(&c, &who));
    match found {
        Err(e) => Err(format!("reading grants: {e:#}")),
        // Its access to mf was removed: from archives too.
        Ok(Held::Revoked) => Err(format!("{who} has no grant on the repo {repo:?}")),
        Ok(_) if archived => {
            p.repos = None;
            p.read_repos = None;
            set_role(p, GrantRole::Read, None);
            Ok(())
        }
        Ok(Held::Legacy) => {
            if !p.may_use(repo) {
                if !p.may_read(repo) {
                    return Err(format!("this token may not use the repo {repo:?}"));
                }
                p.read_only = true;
            }
            Ok(())
        }
        Ok(Held::Grants(all)) => {
            let Some((granted, gpush)) = on_repo(&all, repo, chrono::Utc::now()) else { return Err(format!("{who} has no grant on the repo {repo:?}")) };
            // A token only narrows its principal's grants: its own flags cap the role, so a repo
            // limited, read-only or developer's token of a principal with wider grants (an owner's
            // second token, say) stays what it was minted as.
            let Some((cap, cpush)) = cap(p, repo) else { return Err(format!("this token may not use the repo {repo:?}")) };
            let role = granted.min(cap);
            let push = narrow(gpush, if role >= GrantRole::Write { cpush } else { None });
            p.repos = None;
            p.read_repos = None;
            set_role(p, role, push);
            Ok(())
        }
    }
}

/// The per-request flags a role means. Owner's powers on a repo are an admin's: a lesser grant
/// takes them away there. (An `admin` grant lifts only an owner-role token: an agent's token is
/// capped at maintain.)
fn set_role(p: &mut Principal, role: GrantRole, push: Option<Vec<String>>) {
    p.read_only = role == GrantRole::Read;
    p.no_merge = role == GrantRole::Write;
    p.push = if role >= GrantRole::Write { push } else { None };
    if role < GrantRole::Admin && p.role == Role::Owner {
        p.role = Role::Agent;
    }
    if role == GrantRole::Admin {
        p.role = Role::Owner;
    }
}

/// For a request about no one repo (tokens, identities, creating a repo, lists): the token's
/// flags, capped by the best live grant the principal holds anywhere, and an owner's powers only
/// with an admin grant on `*`. Refused when the principal holds tokens but no live grant.
pub fn resolve_global(root: &Root, p: &mut Principal) -> Result<(), String> {
    let who = key_of(p);
    let found = crate::store::open(&root.dir).and_then(|c| held(&c, &who));
    match found {
        Err(e) => Err(format!("reading grants: {e:#}")),
        Ok(Held::Legacy) => Ok(()),
        Ok(Held::Revoked) => Err(format!("{who} has no grant")),
        Ok(Held::Grants(all)) => {
            let now = chrono::Utc::now();
            let live: Vec<&Grant> = all.iter().filter(|g| !g.expired(now)).collect();
            let Some((any, _)) = best(&live) else { return Err(format!("{who} has no live grant")) };
            let star = on_repo(&all, "*", now).map(|r| r.0);
            let mut role = any.min(cap_flags(p));
            if star != Some(GrantRole::Admin) {
                role = role.min(GrantRole::Maintain);
            }
            // Which branches it pushes and which repos it reaches stay the token's: the repo
            // checks and minting's clamp read the grants per repo.
            let (push, repos, read_repos) = (p.push.clone(), p.repos.clone(), p.read_repos.clone());
            set_role(p, role, push);
            p.repos = repos;
            p.read_repos = read_repos;
            Ok(())
        }
    }
}

/// Creating a repo (maintain) or importing history into one (admin) is a thing about no repo yet:
/// whoever holds grants needs that role on `*`. A principal without grants or tokens keeps its
/// flags (as everywhere).
pub fn require_star(root: &Root, p: &Principal, min: GrantRole) -> Result<(), Error> {
    let who = key_of(p);
    let c = crate::store::open(&root.dir)?;
    match held(&c, &who)? {
        Held::Legacy => Ok(()),
        Held::Revoked => Err(Error::Forbidden(format!("{who} has no grant"))),
        Held::Grants(all) => match on_repo(&all, "*", chrono::Utc::now()) {
            Some((r, _)) if r >= min => Ok(()),
            _ => Err(Error::Forbidden(format!("this needs the {} role on every repo (*), which {who} doesn't hold", min.as_str()))),
        },
    }
}

/// Whether `p` may read `repo`, by its grants (for lists).
pub fn may_read(root: &Root, p: &Principal, repo: &str) -> bool {
    resolve(root, &mut p.clone(), repo).is_ok()
}

/// A minted token is never wider than its minter's grants (mf-hz1.2): on every repo it covers
/// (`*` when unlimited) the minter must hold write or more; a minter that doesn't merge mints
/// no merging token, and the branches it pushes stay within the minter's.
pub fn clamp_mint(root: &Root, p: &Principal, o: &mut crate::config::NewToken) -> Result<(), Error> {
    let covered: Vec<String> = o.repos.clone().unwrap_or_else(|| vec!["*".into()]);
    // A read scope needs some grant on the repo, no more.
    for repo in o.read_repos.iter().flatten() {
        resolve(root, &mut p.clone(), repo).map_err(Error::Forbidden)?;
    }
    for repo in &covered {
        let mut rp = p.clone();
        resolve(root, &mut rp, repo).map_err(Error::Forbidden)?;
        if rp.read_only {
            return Err(Error::Forbidden(format!("{} may only read {repo}, so it can't mint a token for it", p.actor())));
        }
        if rp.no_merge {
            o.no_merge = true;
        }
        if let Some(mine) = rp.push {
            o.push = Some(match o.push.take() {
                None => mine,
                Some(want) => {
                    if let Some(w) = want.iter().find(|w| !mine.iter().any(|m| crate::token_api::push_within(w, m))) {
                        return Err(Error::Forbidden(format!("{} pushes only {} on {repo}, so it can't mint one that pushes {w}", p.actor(), mine.join(", "))));
                    }
                    want
                }
            });
        }
    }
    Ok(())
}

/// What the token's flags alone allow.
fn cap_flags(p: &Principal) -> GrantRole {
    if p.read_only || p.role == Role::Reader {
        GrantRole::Read
    } else if p.no_merge {
        GrantRole::Write
    } else if p.role == Role::Owner {
        GrantRole::Admin
    } else {
        GrantRole::Maintain
    }
}

/// The most the token behind `p` could do on `repo` by its own flags, with the branches it pushes:
/// None when it may not use the repo at all.
fn cap(p: &Principal, repo: &str) -> Option<(GrantRole, Option<Vec<String>>)> {
    if !p.may_read(repo) {
        return None;
    }
    Some(if !p.may_use(repo) || p.read_only || p.role == Role::Reader {
        (GrantRole::Read, None)
    } else if p.no_merge {
        (GrantRole::Write, p.push.clone())
    } else if p.role == Role::Owner {
        (GrantRole::Admin, p.push.clone())
    } else {
        // An agent's token merges and approves, as it always did, but is never an owner's.
        (GrantRole::Maintain, p.push.clone())
    })
}

/// The push patterns left when a grant's and a token's both apply: the token's, as far as the
/// grant allows them.
fn narrow(grant: Option<Vec<String>>, token: Option<Vec<String>>) -> Option<Vec<String>> {
    match (grant, token) {
        (g, None) => g,
        (None, t) => t,
        (Some(g), Some(t)) => {
            let covered = |x: &str| g.iter().any(|y| y == x || y.strip_suffix('*').is_some_and(|pre| x.starts_with(pre)));
            Some(t.into_iter().filter(|x| covered(x)).collect())
        }
    }
}

fn may_manage(p: &Principal) -> Result<(), Error> {
    if p.role != Role::Owner || p.read_only || p.no_merge || p.runner_profile().is_some() {
        return Err(Error::Forbidden("only an owner or the repo's admin manages its grants".into()));
    }
    Ok(())
}

/// The grant key a name given to the grants API means (mf-spl.7.3): `person:<h>` and
/// `agent:<name>` say which; a bare name is a person if it is one of mf's people, else an agent.
fn typed(c: &Connection, given: &str) -> Result<String, Error> {
    if let Some(h) = given.strip_prefix(PERSON) {
        return match crate::people::get(c, h)? {
            Some(p) if p.state == "active" => Ok(key(None, &p.handle)),
            _ => Err(Error::BadRequest(format!("{h} is not one of mf's people (mf person list)"))),
        };
    }
    if let Some(a) = given.strip_prefix("agent:") {
        if a.contains(':') {
            return Err(Error::BadRequest(format!("agent:{a}: an agent's name has no ':'")));
        }
        // A name that is both a person's and an agent's (from before mf-spl.7.3): agent: names
        // the agent's own bare row.
        let agent: i64 = c.query_row("SELECT count(*) FROM tokens WHERE agent = ?1", [a], |r| r.get(0)).map_err(anyhow::Error::from)?;
        if agent == 0
            && let Some(why) = crate::people::reserved_for_agent(c, a)?
        {
            return Err(Error::BadRequest(format!("agent:{a}: {why}")));
        }
        return Ok(a.to_string());
    }
    let agent: i64 = c.query_row("SELECT count(*) FROM tokens WHERE agent = ?1", [given], |r| r.get(0)).map_err(anyhow::Error::from)?;
    Ok(match crate::people::get(c, given)? {
        Some(p) if p.state == "active" && agent > 0 => {
            return Err(Error::BadRequest(format!("{given} is both a person and an agent's name: say person:{given} or agent:{given}")));
        }
        Some(p) if p.state == "active" => key(None, &p.handle),
        _ => given.to_string(),
    })
}

/// Types the grants of people, once (`meta` key `grants_typed`): each bare name that is one of
/// mf's people is copied to `person:<handle>`, and the bare row kept, for a rollback (see
/// `legacy_twin`) and, for a name that is both a person and an agent's (possible before
/// mf-spl.7.3), as the agent's. Grants are state, not history: one `grants_typed` line in the token log lists each.
pub fn type_principals(c: &Connection, dir: &std::path::Path) -> anyhow::Result<()> {
    const DONE: &str = "grants_typed";
    let done = |c: &Connection| -> rusqlite::Result<bool> { c.query_row("SELECT count(*) FROM meta WHERE key = ?1", [DONE], |r| r.get::<_, i64>(0)).map(|n| n > 0) };
    if done(c)? {
        return Ok(());
    }
    c.execute_batch("BEGIN IMMEDIATE")?;
    let r = (|| -> anyhow::Result<Option<Value>> {
        if done(c)? {
            return Ok(None);
        }
        let mut copied = vec![];
        let mut shared = vec![];
        for g in list(c, None, None)? {
            if g.principal.contains(':') {
                continue;
            }
            let Some(person) = crate::people::get(c, &g.principal)?.filter(|p| p.state == "active" && p.handle == g.principal) else { continue };
            let agent: i64 = c.query_row("SELECT count(*) FROM tokens WHERE agent = ?1", [&g.principal], |r| r.get(0))?;
            // Copied, never moved: the bare row stays for the previous build (a rollback), and
            // for a name that is also an agent's, as the agent's own.
            merge(c, &Grant { principal: key(None, &person.handle), ..g.clone() })?;
            let entry = json!({ "principal": g.principal, "repo": g.repo });
            if agent > 0 { shared.push(entry) } else { copied.push(entry) }
        }
        c.execute("INSERT INTO meta (key, value) VALUES (?1, ?2)", params![DONE, chrono::Utc::now().to_rfc3339()])?;
        Ok((!copied.is_empty() || !shared.is_empty()).then(|| json!({ "copied_to_person": copied, "also_an_agents": shared })))
    })();
    match r {
        Ok(said) => {
            c.execute_batch("COMMIT")?;
            if let Some(d) = said {
                crate::audit::append_file(&dir.join("audit.jsonl"), "mf", "grants_typed", d)?;
            }
            Ok(())
        }
        Err(e) => {
            let _ = c.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

fn valid_principal(s: &str) -> bool {
    !s.is_empty() && s.len() <= 200 && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// `POST /api/repos/<repo>/grants` `{principal, role, push?, expires?}`.
pub fn add(root: &Root, p: &Principal, repo: &str, body: &Value) -> Result<Value, Error> {
    may_manage(p)?;
    let principal = body.get("principal").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if !valid_principal(&principal) {
        return Err(Error::BadRequest("principal: a non-empty name without spaces".into()));
    }
    let principal = typed(&crate::store::open(&root.dir)?, &principal)?;
    let role = body.get("role").and_then(Value::as_str).and_then(GrantRole::parse).ok_or_else(|| Error::BadRequest("role: read, write, maintain or admin".into()))?;
    let push = match body.get("push") {
        Some(Value::Array(a)) => {
            let v: Vec<String> = a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect();
            if v.len() != a.len() || v.is_empty() || !v.iter().all(|s| crate::token_api::valid_push(s)) {
                return Err(Error::BadRequest("push: branch patterns like agent/*".into()));
            }
            Some(v)
        }
        // A write grant pushes agent branches unless it says otherwise.
        None | Some(Value::Null) if role == GrantRole::Write => Some(vec!["agent/*".into()]),
        None | Some(Value::Null) => None,
        _ => return Err(Error::BadRequest("push: a list of patterns".into())),
    };
    let expires = match body.get("expires").and_then(Value::as_str) {
        Some(e) => crate::config::parse_expiry(e, chrono::Utc::now()).map_err(|e| Error::BadRequest(format!("{e:#}")))?.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        None => None,
    };
    let g = Grant { principal, repo: repo.to_string(), role, push, expires, created_by: p.actor(), created: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true) };
    let c = crate::store::open(&root.dir)?;
    put(&c, &g)?;
    crate::audit::append_file(&root.audit_path(), &p.actor(), "grant_add", g.json())?;
    Ok(g.json())
}

/// `GET /api/repos/<repo>/grants`: anyone who may read the repo sees who may do what on it.
pub fn list_json(root: &Root, repo: &str) -> Result<Value, Error> {
    let c = crate::store::open(&root.dir)?;
    // The grants on every repo (`*`) count for this one too.
    let all = list(&c, None, None)?;
    // A person's bare-name mirror (`legacy_twin`) isn't a grant of its own: not shown.
    let mirror = |g: &Grant| !g.principal.contains(':') && all.iter().any(|o| o.repo == g.repo && o.principal == format!("{PERSON}{}", g.principal)) && legacy_twin(&c, &format!("{PERSON}{}", g.principal)).ok().flatten().is_some();
    Ok(json!(all.iter().filter(|g| (g.repo == repo || g.repo == "*") && !mirror(g)).map(Grant::json).collect::<Vec<_>>()))
}

/// `DELETE /api/repos/<repo>/grants/<principal>`.
pub fn remove(root: &Root, p: &Principal, repo: &str, principal: &str) -> Result<Value, Error> {
    may_manage(p)?;
    let c = crate::store::open(&root.dir)?;
    let principal = &typed(&c, principal)?;
    if c.execute("DELETE FROM grants WHERE principal = ?1 AND repo = ?2", params![principal, repo]).map_err(anyhow::Error::from)? == 0 {
        return Err(Error::NotFound(format!("{principal} has no grant on {repo}")));
    }
    if let Some(bare) = legacy_twin(&c, principal)? {
        c.execute("DELETE FROM grants WHERE principal = ?1 AND repo = ?2", params![bare, repo]).map_err(anyhow::Error::from)?;
    }
    crate::audit::append_file(&root.audit_path(), &p.actor(), "grant_remove", json!({ "principal": principal, "repo": repo }))?;
    Ok(json!({ "removed": { "principal": principal, "repo": repo } }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::NewToken;

    fn root() -> (tempfile::TempDir, Root) {
        let d = tempfile::tempdir().unwrap();
        let r = Root::new(d.path());
        r.ensure().unwrap();
        (d, r)
    }

    fn token(user: &str, agent: Option<&str>, f: impl FnOnce(&mut NewToken)) -> TokenEntry {
        let mut o = NewToken { agent: agent.map(str::to_string), ..Default::default() };
        f(&mut o);
        TokenEntry {
            user: user.into(),
            role: if agent.is_some() { Role::Agent } else { Role::Owner },
            agent: o.agent,
            repos: o.repos,
            read_repos: o.read_repos,
            expires: None,
            sha256: "0".repeat(64),
            created: String::new(),
            read_only: o.read_only,
            push: o.push,
            no_merge: o.no_merge,
        }
    }

    type Want = (&'static str, GrantRole, Option<Vec<String>>);

    #[test]
    fn token_flags_migrate_to_the_equivalent_grants() {
        let s = |v: &[&str]| Some(v.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        let cases: Vec<(TokenEntry, Vec<Want>)> = vec![
            (token("alex", None, |_| {}), vec![("*", GrantRole::Admin, None)]),
            (token("alex", Some("a"), |_| {}), vec![("*", GrantRole::Maintain, None)]),
            (token("alex", Some("a"), |o| o.read_only = true), vec![("*", GrantRole::Read, None)]),
            (token("alex", Some("a"), |o| o.no_merge = true), vec![("*", GrantRole::Write, None)]),
            (
                token("alex", Some("a"), |o| {
                    o.no_merge = true;
                    o.repos = s(&["r1", "r2"]);
                    o.push = s(&["agent/*"]);
                    o.read_repos = s(&["r3"]);
                }),
                vec![("r1", GrantRole::Write, s(&["agent/*"])), ("r2", GrantRole::Write, s(&["agent/*"])), ("r3", GrantRole::Read, None)],
            ),
            (token("alex", Some("a"), |o| o.read_repos = s(&["*"])), vec![("*", GrantRole::Maintain, None)]),
        ];
        for (t, want) in cases {
            let got = of_token(&t);
            let want: Vec<_> = want.into_iter().map(|(r, g, p)| (r.to_string(), g, p)).collect();
            assert_eq!(got, want, "{t:?}");
        }
    }

    #[test]
    fn existing_tokens_get_grants_when_the_database_first_opens_with_them() {
        let (_d, root) = root();
        let c = crate::store::open(&root.dir).unwrap();
        // A token inserted behind the grants' back, as an older build did.
        crate::store::insert_for_test(&c, &token("alex", Some("dev1"), |o| {
            o.no_merge = true;
            o.repos = Some(vec!["r1".into()]);
        }));
        c.execute("DELETE FROM meta WHERE key = 'grants_migrated'", []).unwrap();
        migrate(&c).unwrap();
        migrate(&c).unwrap();
        let g = list(&c, None, Some("dev1")).unwrap();
        assert_eq!(g.len(), 1);
        assert_eq!((g[0].repo.as_str(), g[0].role), ("r1", GrantRole::Write));
    }

    fn principal(agent: &str) -> Principal {
        Principal { user: "alex".into(), role: Role::Agent, agent: Some(agent.into()), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false }
    }

    fn grant(root: &Root, who: &str, repo: &str, role: GrantRole, push: Option<Vec<String>>) {
        let c = crate::store::open(&root.dir).unwrap();
        put(&c, &Grant { principal: who.into(), repo: repo.into(), role, push, expires: None, created_by: "t".into(), created: String::new() }).unwrap();
    }

    #[test]
    fn each_role_sets_exactly_what_it_allows() {
        let (_d, root) = root();
        grant(&root, "r", "r1", GrantRole::Read, None);
        grant(&root, "w", "r1", GrantRole::Write, Some(vec!["agent/*".into()]));
        grant(&root, "m", "r1", GrantRole::Maintain, None);
        grant(&root, "a", "r1", GrantRole::Admin, None);

        let mut p = principal("r");
        resolve(&root, &mut p, "r1").unwrap();
        assert!(p.read_only, "read: no writes");

        let mut p = principal("w");
        resolve(&root, &mut p, "r1").unwrap();
        assert!(!p.read_only && p.no_merge && p.role == Role::Agent, "write: pushes, never merges");
        assert_eq!(p.push, Some(vec!["agent/*".to_string()]));

        let mut p = principal("m");
        resolve(&root, &mut p, "r1").unwrap();
        assert!(!p.read_only && !p.no_merge && p.role == Role::Agent, "maintain: merges, not an owner");

        let mut p = principal("a");
        p.role = Role::Owner;
        p.agent = None;
        p.user = "a".into();
        resolve(&root, &mut p, "r1").unwrap();
        assert!(!p.read_only && !p.no_merge && p.role == Role::Owner, "admin: owner of this repo");
        assert!(may_manage(&p).is_ok());

        // None of them reaches a repo it has no grant on.
        for who in ["r", "w", "m", "a"] {
            let mut p = principal(who);
            assert!(resolve(&root, &mut p, "r2").is_err(), "{who} on r2");
        }
        // Only an admin manages grants.
        for who in ["r", "w", "m"] {
            let mut p = principal(who);
            resolve(&root, &mut p, "r1").unwrap();
            assert!(may_manage(&p).is_err(), "{who} manages grants");
        }
    }

    #[test]
    fn a_star_grant_covers_every_repo_and_a_repos_own_grant_beats_it() {
        let (_d, root) = root();
        grant(&root, "x", "*", GrantRole::Maintain, None);
        grant(&root, "x", "r1", GrantRole::Read, None);
        let mut p = principal("x");
        resolve(&root, &mut p, "r1").unwrap();
        assert!(p.read_only, "the repo's own grant beats the star");
        let mut p = principal("x");
        resolve(&root, &mut p, "r2").unwrap();
        assert!(!p.read_only);
    }

    #[test]
    fn an_expired_grant_grants_nothing() {
        let (_d, root) = root();
        let c = crate::store::open(&root.dir).unwrap();
        put(&c, &Grant { principal: "x".into(), repo: "r1".into(), role: GrantRole::Maintain, push: None, expires: Some("2020-01-01T00:00:00Z".into()), created_by: "t".into(), created: String::new() }).unwrap();
        assert!(resolve(&root, &mut principal("x"), "r1").is_err());
    }

    #[test]
    fn a_principal_without_grants_keeps_its_token_flags() {
        let (_d, root) = root();
        let mut p = principal("nobody");
        p.repos = Some(vec!["r1".into()]);
        resolve(&root, &mut p, "r1").unwrap();
        assert!(resolve(&root, &mut p, "r2").is_err());
    }

    #[test]
    fn admins_add_and_remove_grants_and_others_may_not() {
        let (_d, root) = root();
        let mut owner = principal("boss");
        owner.role = Role::Owner;
        let g = add(&root, &owner, "r1", &json!({ "principal": "dev1", "role": "write" })).unwrap();
        assert_eq!(g["push"], json!(["agent/*"]), "write pushes agent/* by default");
        add(&root, &owner, "r1", &json!({ "principal": "fpdev1", "role": "maintain", "expires": "30d" })).unwrap();
        assert!(add(&root, &owner, "r1", &json!({ "principal": "x", "role": "root" })).is_err());
        assert_eq!(list_json(&root, "r1").unwrap().as_array().unwrap().len(), 2);
        let mut dev = principal("dev1");
        resolve(&root, &mut dev, "r1").unwrap();
        assert!(add(&root, &dev, "r1", &json!({ "principal": "dev1", "role": "admin" })).is_err());
        assert!(remove(&root, &dev, "r1", "dev1").is_err());
        remove(&root, &owner, "r1", "dev1").unwrap();
        assert!(remove(&root, &owner, "r1", "dev1").is_err());
    }

    // --- re-review findings (mf-hz1.2) ---

    fn limits() -> crate::config::serve::Limits {
        Default::default()
    }

    /// What the server does for a request about no one repo.
    fn mint_as(root: &Root, mut p: Principal, body: Value) -> Result<Value, Error> {
        resolve_global(root, &mut p).map_err(Error::Forbidden)?;
        crate::token_api::mint(root, &limits(), &p, "", &body)
    }

    fn mint_body(agent: &str, extra: Value) -> Value {
        let mut b = json!({ "agent": agent, "expires": "1d", "repos": ["r1"] });
        for (k, v) in extra.as_object().unwrap() {
            b[k] = v.clone();
        }
        b
    }

    fn grants_of(root: &Root, who: &str) -> Vec<(String, GrantRole)> {
        let c = crate::store::open(&root.dir).unwrap();
        list(&c, None, Some(who)).unwrap().into_iter().map(|g| (g.repo, g.role)).collect()
    }

    #[test]
    fn finding1_minting_is_capped_by_the_minters_grant_and_never_raises_one() {
        let (_d, root) = root();
        // Tokens whose own flags say maintain, but whose grants (changed later) say less.
        for who in ["reader", "writer", "maint"] {
            root.add_token("alex", Role::Agent, &NewToken { agent: Some(who.into()), repos: Some(vec!["r1".into()]), ..Default::default() }).unwrap();
        }
        grant(&root, "reader", "r1", GrantRole::Read, None);
        grant(&root, "writer", "r1", GrantRole::Write, Some(vec!["agent/*".into()]));
        let p = |who: &str| {
            let mut p = principal(who);
            p.repos = Some(vec!["r1".into()]);
            p
        };
        // A reader mints nothing, even a read-only token.
        assert!(mint_as(&root, p("reader"), mint_body("x1", json!({}))).is_err());
        assert!(mint_as(&root, p("reader"), mint_body("x1", json!({ "read_only": true }))).is_err());
        // A writer can't mint a merging token, by asking or by default; what it gets can't merge.
        assert!(mint_as(&root, p("writer"), mint_body("x2", json!({ "no_merge": false }))).is_err());
        mint_as(&root, p("writer"), mint_body("x2", json!({}))).unwrap();
        assert_eq!(grants_of(&root, "x2"), vec![("r1".to_string(), GrantRole::Write)], "the new principal's grant is the writer's, not maintain");
        let t = crate::store::tokens(&crate::store::open(&root.dir).unwrap()).unwrap().into_iter().find(|t| t.agent.as_deref() == Some("x2")).unwrap();
        assert!(t.no_merge && t.push == Some(vec!["agent/*".to_string()]));
        // Nor push wider than the grant lets it.
        assert!(mint_as(&root, p("writer"), mint_body("x3", json!({ "push": ["release/*"] }))).is_err());
        // Minting for a name that already has grants never raises them.
        mint_as(&root, p("writer"), mint_body("reader", json!({}))).unwrap();
        assert_eq!(grants_of(&root, "reader"), vec![("r1".to_string(), GrantRole::Read)]);
        // A repo the minter holds no grant on is refused; a maintain grant mints a merging token.
        assert!(mint_as(&root, p("writer"), mint_body("x4", json!({ "repos": ["r2"] }))).is_err());
        mint_as(&root, p("maint"), mint_body("x5", json!({ "no_merge": false }))).unwrap();
        assert_eq!(grants_of(&root, "x5"), vec![("r1".to_string(), GrantRole::Maintain)]);
        // A principal whose grants were removed (it still holds tokens) mints nothing, and a
        // minter can't bring it back by minting for its name.
        let c = crate::store::open(&root.dir).unwrap();
        c.execute("DELETE FROM grants WHERE principal = 'writer'", []).unwrap();
        assert!(mint_as(&root, p("writer"), mint_body("x6", json!({}))).is_err());
        mint_as(&root, p("maint"), mint_body("writer", json!({}))).unwrap();
        assert!(grants_of(&root, "writer").is_empty(), "minting revived a removed grant");
    }

    #[test]
    fn finding2_non_repo_requests_read_the_grants_not_the_raw_flags() {
        let (_d, root) = root();
        // An owner token (flags: owner), whose grant on * is lowered to maintain.
        root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let owner = || Principal { user: "alex".into(), role: Role::Owner, agent: None, ..principal("") };
        let mut p = owner();
        resolve_global(&root, &mut p).unwrap();
        assert!(p.role == Role::Owner && require_star(&root, &p, GrantRole::Admin).is_ok());
        grant(&root, "person:alex", "*", GrantRole::Maintain, None);
        let mut p = owner();
        resolve_global(&root, &mut p).unwrap();
        assert!(p.role == Role::Agent, "identities, quarantine and the rest read an owner role: gone");
        assert!(require_star(&root, &p, GrantRole::Admin).is_err(), "import needs admin on *");
        assert!(require_star(&root, &p, GrantRole::Maintain).is_ok(), "create needs maintain on *");
        grant(&root, "person:alex", "*", GrantRole::Write, None);
        let mut p = owner();
        resolve_global(&root, &mut p).unwrap();
        assert!(p.no_merge && require_star(&root, &p, GrantRole::Maintain).is_err());
        grant(&root, "person:alex", "*", GrantRole::Read, None);
        let mut p = owner();
        resolve_global(&root, &mut p).unwrap();
        assert!(p.read_only, "tokens list/revoke and the rest: read only");
        // A repo admin that holds no admin on * is no owner for the non-repo endpoints.
        grant(&root, "person:alex", "*", GrantRole::Read, None);
        grant(&root, "person:alex", "r1", GrantRole::Admin, None);
        let mut p = owner();
        resolve_global(&root, &mut p).unwrap();
        assert!(p.role == Role::Agent && !p.read_only, "an admin of one repo is no owner of mf");
        // Grants gone, tokens still there: no access to any of it.
        let c = crate::store::open(&root.dir).unwrap();
        c.execute("DELETE FROM grants WHERE principal = 'person:alex'", []).unwrap();
        assert!(resolve_global(&root, &mut owner()).is_err());
        assert!(require_star(&root, &owner(), GrantRole::Maintain).is_err());
        assert!(!may_read(&root, &owner(), "r1"), "lists show nothing the grants don't");
    }

    #[test]
    fn finding3_an_expired_repo_grant_is_no_access_not_a_fall_back_to_star() {
        let (_d, root) = root();
        let c = crate::store::open(&root.dir).unwrap();
        grant(&root, "x", "*", GrantRole::Maintain, None);
        put(&c, &Grant { principal: "x".into(), repo: "r1".into(), role: GrantRole::Read, push: None, expires: Some("2020-01-01T00:00:00Z".into()), created_by: "t".into(), created: String::new() }).unwrap();
        assert!(resolve(&root, &mut principal("x"), "r1").is_err(), "r1's own grant expired: no access");
        let mut p = principal("x");
        resolve(&root, &mut p, "r2").unwrap();
        assert!(!p.read_only, "other repos still follow *");
    }

    #[test]
    fn finding4_a_principal_mf_holds_nothing_for_keeps_its_own_flags() {
        let (_d, root) = root();
        // An ID token's person: no grant, no token. Its flags decide, on a repo and on the rest.
        let mut p = principal("oidc-person");
        p.repos = Some(vec!["r1".into()]);
        p.read_only = true;
        resolve(&root, &mut p, "r1").unwrap();
        assert!(p.read_only);
        assert!(resolve(&root, &mut p, "r2").is_err());
        let mut g = principal("oidc-person");
        g.no_merge = true;
        resolve_global(&root, &mut g).unwrap();
        assert!(g.no_merge && !g.read_only);
        assert!(require_star(&root, &g, GrantRole::Admin).is_ok(), "legacy: the flags' own rule, as before");
    }

    #[test]
    fn finding5_admin_lifts_only_an_owner_role_token() {
        let (_d, root) = root();
        grant(&root, "agentx", "r1", GrantRole::Admin, None);
        let mut p = principal("agentx");
        resolve(&root, &mut p, "r1").unwrap();
        assert!(p.role == Role::Agent && may_manage(&p).is_err(), "an agent token is capped at maintain");
        grant(&root, "person:alex", "r1", GrantRole::Admin, None);
        let mut o = Principal { user: "alex".into(), role: Role::Owner, agent: None, ..principal("") };
        resolve(&root, &mut o, "r1").unwrap();
        assert!(may_manage(&o).is_ok());
    }

    #[test]
    fn a_persons_grants_are_held_under_their_person_key_and_migrate_to_it() {
        // mf-spl.7.3: bare names were shared by a person and an agent of the same name.
        let (_d, root) = root();
        root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let c = crate::store::open(&root.dir).unwrap();
        let keys = |c: &Connection| list(c, None, None).unwrap().into_iter().map(|g| g.principal).collect::<Vec<_>>();
        assert_eq!(keys(&c), ["alex", "person:alex"], "a new person's token writes the person key, and its bare mirror for a rollback");
        // Today's mf.db: the bare name, not yet typed.
        c.execute_batch("DELETE FROM grants WHERE principal = 'person:alex'; DELETE FROM meta WHERE key = 'grants_typed';").unwrap();
        put(&c, &Grant { principal: "dev1".into(), repo: "r".into(), role: GrantRole::Write, push: None, expires: None, created_by: "t".into(), created: String::new() }).unwrap();
        type_principals(&c, &root.dir).unwrap();
        let mut k = keys(&c);
        k.sort();
        assert_eq!(k, ["alex", "dev1", "person:alex"], "the person's copied (the bare row kept), the agent's kept");
        let log = std::fs::read_to_string(root.audit_path()).unwrap();
        assert!(log.lines().last().unwrap().contains("grants_typed"), "{log}");
        // The person still resolves by its key; an agent named alex can't be minted.
        let mut p = Principal { user: "alex".into(), role: Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        resolve(&root, &mut p, "r").unwrap();
        assert_eq!(p.role, Role::Owner, "admin on * by the person's grant");
        assert!(root.add_token("bob", Role::Agent, &NewToken { agent: Some("alex".into()), ..Default::default() }).is_err());
        // The API: a bare person's name is their person key; agent: and person: say which.
        let owner = Principal { user: "alex".into(), role: Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        assert_eq!(add(&root, &owner, "r", &json!({ "principal": "alex", "role": "read" })).unwrap()["principal"], "person:alex");
        assert_eq!(add(&root, &owner, "r", &json!({ "principal": "agent:dev2", "role": "read" })).unwrap()["principal"], "dev2");
        assert!(add(&root, &owner, "r", &json!({ "principal": "agent:alex", "role": "read" })).is_err(), "a person's name is no agent's");
        assert!(add(&root, &owner, "r", &json!({ "principal": "person:nobody", "role": "read" })).is_err());
        assert!(add(&root, &owner, "r", &json!({ "principal": "agent:person:alex", "role": "read" })).is_err(), "no ':' in an agent's name");
        assert_eq!(list(&c, Some("r"), Some("alex")).unwrap().len(), 1, "the person's grant mirrored bare");
        let shown = list_json(&root, "r").unwrap();
        assert!(!shown.as_array().unwrap().iter().any(|g| g["principal"] == "alex"), "the mirror isn't listed: {shown}");
        remove(&root, &owner, "r", "alex").unwrap();
        assert!(list(&c, Some("r"), Some("person:alex")).unwrap().is_empty() && list(&c, Some("r"), Some("alex")).unwrap().is_empty(), "removed with its mirror");
    }

    #[test]
    fn after_typing_the_previous_builds_lookup_still_finds_each_persons_grants() {
        // mf-spl.7.3 review (1): the rewrite moved a person's bare grants, so a rollback found
        // tokens and no grant (Revoked) for every person, the only admin included.
        let (_d, root) = root();
        root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let c = crate::store::open(&root.dir).unwrap();
        // Today's mf.db: alex's grants bare, untyped.
        c.execute_batch("DELETE FROM grants WHERE principal = 'person:alex'; DELETE FROM meta WHERE key = 'grants_typed';").unwrap();
        type_principals(&c, &root.dir).unwrap();
        // The previous build: grants by the bare name, else tokens by COALESCE(agent, user).
        let old = |c: &Connection, who: &str| -> Option<GrantRole> {
            let all = list(c, None, Some(who)).unwrap();
            let tokens: i64 = c.query_row("SELECT count(*) FROM tokens WHERE COALESCE(agent, user) = ?1", [who], |r| r.get(0)).unwrap();
            assert!(!all.is_empty() || tokens == 0, "{who}: tokens and no grant is Revoked in the previous build");
            all.iter().find(|g| g.repo == "*").map(|g| g.role)
        };
        assert_eq!(old(&c, "alex"), Some(GrantRole::Admin), "alex still admin on * after a rollback");
        // A grant made by the new build is mirrored too, and so is its removal.
        let owner = Principal { user: "alex".into(), role: Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        root.add_token("sam", Role::Agent, &NewToken::default()).unwrap();
        add(&root, &owner, "r1", &json!({ "principal": "person:sam", "role": "write" })).unwrap();
        assert_eq!(list(&c, Some("r1"), Some("sam")).unwrap().first().map(|g| g.role), Some(GrantRole::Write));
        remove(&root, &owner, "r1", "person:sam").unwrap();
        assert!(list(&c, Some("r1"), Some("sam")).unwrap().is_empty());
        // Typing again does nothing.
        let before = list(&c, None, None).unwrap().len();
        type_principals(&c, &root.dir).unwrap();
        assert_eq!(list(&c, None, None).unwrap().len(), before);
    }
}
