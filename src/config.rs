//! The data root and the people behind tokens.
//!
//! Layout of `MF_ROOT`:
//!   mf.db             the server's bookkeeping in SQLite (store.rs): tokens, CI's spool, the
//!                     merge queue and run numbers (mf-chb.1); older files are imported once
//!   repos/<name>.git  bare repos
//!   logs/<repo>/<run>.log

use anyhow::{Context, Result, bail};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::path::PathBuf;

pub mod serve;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Owner,
    Agent,
    /// Reads only (mf-gah.1): a token kept as a reader is read-only, as `read_only` makes any.
    Reader,
}

impl Role {
    pub fn parse(s: &str) -> Option<Role> {
        match s {
            "owner" => Some(Role::Owner),
            "agent" => Some(Role::Agent),
            "reader" => Some(Role::Reader),
            _ => None,
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Role::Owner => "owner",
            Role::Agent => "agent",
            Role::Reader => "reader",
        })
    }
}

/// Who is making a request: the person and the role their token carries,
/// and for an agent token that names one, the agent acting for them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Principal {
    pub user: String,
    pub role: Role,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The repos the token may use; None: every repo.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repos: Option<Vec<String>>,
    /// More repos it may only read (mf-hz1.1): `["*"]` for every repo; None: none beyond `repos`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_repos: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
    /// Reads only (GET and HEAD, git fetch): never pushes, merges, publishes or mints.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// The branches it may push (mf-ufy.3); None: any but main.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<Vec<String>>,
    /// A developer's token: answers review threads (never settles one), owns its branch's queue
    /// failure, and never merges, approves, queues or administers (mf-ufy.3).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_merge: bool,
}

/// Actor names mf itself acts under, which code treats specially (a job pushed by `mf-queue` is a
/// merge-queue run): no token or ID token may take one.
pub const RESERVED_ACTORS: [&str; 2] = ["mf-ci", "mf-queue"];

/// Why an agent name may only be given by an owner's own token (None: it is an ordinary name): a
/// runner's (`runner.<profile>`), one mf acts under, or a person's (`people`).
pub fn reserved_actor(agent: &str, people: &[&str]) -> Option<&'static str> {
    if agent.starts_with("runner.") {
        Some("a runner's name: it would be handed that profile's jobs")
    } else if RESERVED_ACTORS.contains(&agent) {
        Some("a name mf acts under")
    } else if people.iter().any(|u| u.eq_ignore_ascii_case(agent)) {
        Some("a person's name: records would attribute its actions to them")
    } else {
        None
    }
}

impl Principal {
    /// Whether this is a person's own owner token: role owner, naming no agent, and neither
    /// read-only nor a developer's (`--no-merge`). What an owner-only act asks for.
    pub fn is_person_owner(&self) -> bool {
        self.role == Role::Owner && self.agent.is_none() && !self.read_only && !self.no_merge
    }

    /// Whether the token may use this repo at all (read or write).
    pub fn may_use(&self, repo: &str) -> bool {
        self.repos.as_ref().is_none_or(|r| r.iter().any(|x| x == repo))
    }

    /// Whether the token may read this repo: one it may use, or one in `read_repos` (mf-hz1.1).
    /// Writing needs `may_use`.
    pub fn may_read(&self, repo: &str) -> bool {
        self.may_use(repo) || self.read_repos.as_ref().is_some_and(|r| r.iter().any(|x| x == "*" || x == repo))
    }

    /// Whether this token reads no repo that `want` (a `read_repos` list) doesn't name, for a
    /// token minted from it: every entry must be a repo it may read (`*` only if it reads all).
    pub fn may_grant_read(&self, want: &[String]) -> bool {
        want.iter().all(|w| if w == "*" { self.repos.is_none() || self.read_repos.as_ref().is_some_and(|r| r.iter().any(|x| x == "*")) } else { self.may_read(w) })
    }

    /// The runner profile a runner token serves (mf-chb.9): an agent named `runner.<profile>`.
    /// Such a token may only use the runner API for that profile and fetch its repos.
    pub fn runner_profile(&self) -> Option<&str> {
        self.agent.as_deref().and_then(|a| a.strip_prefix("runner.")).filter(|p| !p.is_empty())
    }

    /// Who acted: the agent's name for a named agent token, else the person.
    pub fn actor(&self) -> String {
        self.agent.clone().unwrap_or_else(|| self.user.clone())
    }

    /// For whom: the person a named agent's token acts for; None when a person
    /// acted themself. Decided by the agent's name, not the token's role label (mf-8n4).
    pub fn on_behalf_of(&self) -> Option<String> {
        self.agent.as_ref().map(|_| self.user.clone())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenEntry {
    pub user: String,
    pub role: Role,
    /// An agent token's agent (`claude`, `wicket-bot`): the actor its records name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The repos it may use; absent: every repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repos: Option<Vec<String>>,
    /// Further repos it may only read (mf-hz1.1); `*`: every repo. Absent: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_repos: Option<Vec<String>>,
    /// When it stops working (RFC 3339); absent: never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
    pub sha256: String,
    pub created: String,
    /// Reads only: GET and HEAD, git fetch. For an installation pulling builds.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// The branches it may push (mf-ufy.3), as patterns like `agent/*`; absent: any but main.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<Vec<String>>,
    /// A developer's token (mf-ufy.3): it pushes, runs CI, asks for review, answers review threads
    /// (open, reply, addressed) and owns its own branch's queue failure; never settles a thread,
    /// merges, approves, queues, tags, publishes, mints or administers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_merge: bool,
}

/// Whether branch `name` (no refs/heads/) matches a push pattern: a trailing `*` stands for the
/// rest of the name, as in a git refspec; anything else is the whole name.
pub fn push_matches(pat: &str, name: &str) -> bool {
    match pat.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix) && name.len() > prefix.len(),
        None => pat == name,
    }
}

impl TokenEntry {
    /// Its id: the first 12 hex digits of its hash, safe to show and log.
    pub fn id(&self) -> &str {
        &self.sha256[..12.min(self.sha256.len())]
    }

    pub fn expired_at(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        // An expiry that doesn't parse counts as passed: fail closed.
        self.expires.as_deref().is_some_and(|e| chrono::DateTime::parse_from_rfc3339(e).map_or(true, |t| t <= now))
    }
}

/// What a token is: a principal, a token that has expired, or no token.
#[derive(Debug, PartialEq)]
pub enum Lookup {
    Valid(Principal),
    Expired(String),
    Unknown,
}

/// Options for a new token.
#[derive(Debug, Default, Clone)]
pub struct NewToken {
    pub agent: Option<String>,
    pub repos: Option<Vec<String>>,
    /// Repos it may only read, beside `repos` (mf-hz1.1); `*` for all.
    pub read_repos: Option<Vec<String>>,
    pub expires: Option<chrono::DateTime<chrono::Utc>>,
    pub read_only: bool,
    pub push: Option<Vec<String>>,
    pub no_merge: bool,
}

/// `30d`, `12h`, `never`, or an RFC 3339 time: when a new token expires,
/// counted from `now`. None: never.
pub fn parse_expiry(s: &str, now: chrono::DateTime<chrono::Utc>) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
    if s == "never" {
        return Ok(None);
    }
    let rel = |unit: char, secs: i64| -> Option<chrono::DateTime<chrono::Utc>> {
        let n: i64 = s.strip_suffix(unit)?.parse().ok().filter(|n| *n > 0)?;
        Some(now + chrono::Duration::seconds(n.checked_mul(secs)?))
    };
    let t = rel('d', 86400)
        .or_else(|| rel('h', 3600))
        .or_else(|| chrono::DateTime::parse_from_rfc3339(s).ok().map(|t| t.with_timezone(&chrono::Utc)))
        .with_context(|| format!("--expires {s:?}: a number of days (30d) or hours (12h), an RFC 3339 time, or never"))?;
    if t <= now {
        bail!("--expires {s:?} is already past");
    }
    Ok(Some(t))
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Users {
    #[serde(default, rename = "token")]
    pub tokens: Vec<TokenEntry>,
}

/// Who changed tokens: they are changed on the server's machine, so the
/// person is that machine's user.
pub fn shell_actor() -> String {
    format!("shell:{}", std::env::var("USER").unwrap_or_else(|_| "?".into()))
}

pub fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// Compare two strings without leaking where they differ.
fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Users {
    /// The principal a token acts as, if it is known and hasn't expired.
    #[cfg(test)]
    pub fn lookup(&self, token: &str) -> Option<Principal> {
        match self.find(token, chrono::Utc::now()) {
            Lookup::Valid(p) => Some(p),
            _ => None,
        }
    }

    pub fn find(&self, token: &str, now: chrono::DateTime<chrono::Utc>) -> Lookup {
        let h = hash_token(token);
        let Some(t) = self.tokens.iter().find(|t| ct_eq(&t.sha256, &h)) else { return Lookup::Unknown };
        if t.expired_at(now) {
            return Lookup::Expired(t.expires.clone().unwrap_or_default());
        }
        Lookup::Valid(Principal { user: t.user.clone(), role: t.role, agent: t.agent.clone(), repos: t.repos.clone(), read_repos: t.read_repos.clone(), expires: t.expires.clone(), read_only: t.read_only || t.role == Role::Reader, push: t.push.clone(), no_merge: t.no_merge })
    }
}

#[derive(Debug, Clone)]
pub struct Root {
    pub dir: PathBuf,
    /// The server's config file: `<dir>/mf.toml` unless `--config` names another.
    pub config: PathBuf,
}

/// The server's config file's name in its data root.
pub const CONFIG_FILE: &str = "mf.toml";

impl Root {
    pub fn new(dir: impl Into<PathBuf>) -> Root {
        let dir = dir.into();
        Root { config: dir.join(CONFIG_FILE), dir }
    }

    /// Create the directory layout if it is missing.
    pub fn ensure(&self) -> Result<()> {
        for d in [self.repos_dir(), self.spool_dir(), self.logs_dir()] {
            std::fs::create_dir_all(&d).with_context(|| format!("creating {}", d.display()))?;
        }
        Ok(())
    }

    /// The token changes' audit log (a repo's own is in its refs/mf/audit).
    pub fn audit_path(&self) -> PathBuf {
        self.dir.join("audit.jsonl")
    }
    pub fn repos_dir(&self) -> PathBuf {
        self.dir.join("repos")
    }
    pub fn spool_dir(&self) -> PathBuf {
        self.dir.join("spool")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.dir.join("logs")
    }
    /// CI jobs' working directories: on the data root's disk, not /tmp (often a
    /// small tmpfs), and swept at startup of what a stopped server left.
    pub fn work_dir(&self) -> PathBuf {
        self.dir.join("work")
    }

    pub fn repo_path(&self, name: &str) -> Result<PathBuf> {
        valid_repo_name(name)?;
        Ok(self.repos_dir().join(format!("{name}.git")))
    }

    /// Read on every request, so token changes apply without a restart. From mf.db (mf-chb.1);
    /// a users.toml there is imported once on the first open.
    pub fn users(&self) -> Result<Users> {
        let c = crate::store::open(&self.dir)?;
        Ok(Users { tokens: crate::store::tokens(&c)? })
    }

    /// Mint a token, store only its hash, and return the token itself once.
    pub fn add_token(&self, user: &str, role: Role, opts: &NewToken) -> Result<String> {
        self.add_token_with(user, role, opts, true)
    }

    /// A token minted over the API (mf-hz1.2): its principal gets grants only if it is new to mf
    /// and never more than the minter holds; an existing principal's grants are never raised.
    pub fn add_token_minted(&self, user: &str, role: Role, opts: &NewToken) -> Result<String> {
        self.add_token_with(user, role, opts, false)
    }

    fn add_token_with(&self, user: &str, role: Role, opts: &NewToken, raise: bool) -> Result<String> {
        let agent = opts.agent.as_deref();
        let name_ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
        if !name_ok(user) {
            bail!("user names are letters, digits, '-', '_' or '.'");
        }
        for r in opts.repos.iter().flatten() {
            valid_repo_name(r)?;
        }
        for r in opts.read_repos.iter().flatten().filter(|r| *r != "*") {
            valid_repo_name(r)?;
        }
        if let Some(a) = agent {
            if role != Role::Agent {
                bail!("only an agent token names an agent");
            }
            if !name_ok(a) {
                bail!("agent names are letters, digits, '-', '_' or '.'");
            }
        }
        self.ensure()?;
        let mut bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        let token = format!("mf_{}", hex::encode(bytes));
        let c = crate::store::open(&self.dir)?;
        crate::store::add(&c, &TokenEntry {
            user: user.to_string(),
            role,
            agent: agent.map(str::to_string),
            repos: opts.repos.clone(),
            read_repos: opts.read_repos.clone(),
            expires: opts.expires.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
            sha256: hash_token(&token),
            created: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            read_only: opts.read_only,
            push: opts.push.clone(),
            no_merge: opts.no_merge,
        }, raise)?;
        Ok(token)
    }

    /// Remove the one token whose id starts with `prefix` (at least 8 hex
    /// digits), and return it.
    pub fn revoke_token(&self, prefix: &str) -> Result<TokenEntry> {
        if prefix.len() < 8 || !prefix.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("a token id is at least 8 hex digits (mf token list shows them)");
        }
        let prefix = prefix.to_ascii_lowercase();
        let mut c = crate::store::open(&self.dir)?;
        crate::store::revoke(&mut c, &prefix)
    }
}


pub fn valid_repo_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 100
        && !name.starts_with('.')
        && !name.ends_with(".git")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if !ok {
        bail!("invalid repo name {name:?}: use letters, digits, '-', '_' or '.'");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// mf-4hc: server settings live in config/serve.rs, not in the module every caller of a
    /// principal imports. Moving one back into config.rs fails this guard.
    #[test]
    fn a_read_scope_reads_more_repos_than_it_writes() {
        let p = |repos: Option<Vec<&str>>, read: Option<Vec<&str>>| Principal {
            user: "alex".into(),
            role: Role::Agent,
            agent: None,
            repos: repos.map(|r| r.into_iter().map(String::from).collect()),
            read_repos: read.map(|r| r.into_iter().map(String::from).collect()),
            expires: None,
            read_only: false,
            push: None,
            no_merge: false,
        };
        let dev = p(Some(vec!["wicket"]), Some(vec!["mf"]));
        assert!(dev.may_use("wicket") && dev.may_read("wicket"));
        assert!(!dev.may_use("mf") && dev.may_read("mf"), "read allowed, write refused on a read-only repo");
        assert!(!dev.may_use("other") && !dev.may_read("other"));
        let all = p(Some(vec!["wicket"]), Some(vec!["*"]));
        assert!(all.may_read("anything") && !all.may_use("anything"));
        // A token with no read scope reads what it uses, as before.
        assert!(!p(Some(vec!["wicket"]), None).may_read("mf"));
        // Minting: no read the minter lacks; `*` only from a reader of everything.
        assert!(dev.may_grant_read(&["mf".into(), "wicket".into()]) && !dev.may_grant_read(&["other".into()]) && !dev.may_grant_read(&["*".into()]));
        assert!(all.may_grant_read(&["*".into()]) && p(None, None).may_grant_read(&["*".into()]));
    }

    #[test]
    fn server_settings_are_in_their_own_module() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let tokens = std::fs::read_to_string(src.join("config.rs")).unwrap();
        let moved = [("pub struct ", "Serve"), ("pub struct ", "Limits"), ("pub fn ", "section"), ("pub fn ", "optional_section"), ("pub fn ", "migrate")];
        for (kind, name) in moved {
            assert!(!tokens.contains(&format!("{kind}{name}")), "config.rs still defines {name}; server settings belong in config/serve.rs");
        }
        let serve = std::fs::read_to_string(src.join("config/serve.rs")).expect("server settings live in src/config/serve.rs");
        for (kind, name) in moved {
            assert!(serve.contains(&format!("{kind}{name}")), "config/serve.rs should define {name}");
        }
    }

    fn named(a: &str) -> NewToken {
        NewToken { agent: Some(a.into()), ..Default::default() }
    }

    #[test]
    fn scoped_and_expiring_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path());
        let now = chrono::Utc::now();
        let soon = parse_expiry("1d", now).unwrap();
        assert!(parse_expiry("never", now).unwrap().is_none());
        assert!(parse_expiry("0d", now).is_err() && parse_expiry("2000-01-01T00:00:00Z", now).is_err() && parse_expiry("soon", now).is_err());
        let t = root.add_token("alex", Role::Agent, &NewToken { repos: Some(vec!["wicket".into()]), expires: soon, ..Default::default() }).unwrap();
        assert!(root.add_token("alex", Role::Agent, &NewToken { repos: Some(vec!["../x".into()]), ..Default::default() }).is_err());
        let users = root.users().unwrap();
        let Lookup::Valid(p) = users.find(&t, now) else { panic!("valid now") };
        assert!(p.may_use("wicket") && !p.may_use("microforge"));
        assert!(matches!(users.find(&t, now + chrono::Duration::days(2)), Lookup::Expired(_)));
        assert_eq!(users.find("mf_nope", now), Lookup::Unknown);
        let id = users.tokens[0].id().to_string();
        assert!(root.revoke_token(&id[..6]).is_err(), "too short an id");
        assert_eq!(root.revoke_token(&id[..8]).unwrap().user, "alex");
        assert_eq!(root.users().unwrap().find(&t, now), Lookup::Unknown);
        // An expiry that doesn't parse fails closed.
        let mut e = root.users().unwrap();
        e.tokens.push(TokenEntry { user: "x".into(), role: Role::Agent, agent: None, repos: None, read_repos: None, expires: Some("garbage".into()), sha256: hash_token("mf_x"), created: String::new(), read_only: false, push: None, no_merge: false });
        assert!(matches!(e.find("mf_x", now), Lookup::Expired(_)));
    }

    #[test]
    fn token_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path());
        let owner = root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let agent = root.add_token("alex", Role::Agent, &NewToken::default()).unwrap();
        let claude = root.add_token("alex", Role::Agent, &named("claude")).unwrap();
        assert!(root.add_token("alex", Role::Owner, &named("claude")).is_err(), "only agent tokens name an agent");
        assert!(root.add_token("alex", Role::Agent, &named("a b")).is_err());
        let users = root.users().unwrap();
        let o = users.lookup(&owner).unwrap();
        assert_eq!((o.role, o.actor(), o.on_behalf_of()), (Role::Owner, "alex".into(), None));
        let a = users.lookup(&agent).unwrap();
        // No agent name: the person acts themself, whatever the role label (mf-8n4).
        assert_eq!((a.role, a.actor(), a.on_behalf_of()), (Role::Agent, "alex".into(), None));
        let c = users.lookup(&claude).unwrap();
        assert_eq!((c.actor(), c.on_behalf_of()), ("claude".into(), Some("alex".into())));
        assert!(users.lookup("mf_nope").is_none());
        let raw = std::fs::read(root.dir.join(crate::store::FILE)).unwrap();
        assert!(!raw.windows(owner.len()).any(|w| w == owner.as_bytes()), "token must not be stored in clear");
    }

    #[test]
    fn repo_names() {
        for good in ["forge", "my-repo", "a.b_c"] {
            assert!(valid_repo_name(good).is_ok(), "{good}");
        }
        for bad in ["", ".hidden", "../x", "a/b", "x.git", "a b"] {
            assert!(valid_repo_name(bad).is_err(), "{bad}");
        }
    }
}
