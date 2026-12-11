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
use std::path::{Path, PathBuf};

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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
    /// Reads only (GET and HEAD, git fetch): never pushes, merges, publishes or mints.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// The branches it may push (mf-ufy.3); None: any but main.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<Vec<String>>,
    /// A developer's token: never merges, approves or administers (mf-ufy.3).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_merge: bool,
}

impl Principal {
    /// Whether the token may use this repo at all (read or write).
    pub fn may_use(&self, repo: &str) -> bool {
        self.repos.as_ref().is_none_or(|r| r.iter().any(|x| x == repo))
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
    /// A developer's token (mf-ufy.3): it pushes, runs CI and asks for review, and never merges,
    /// approves, tags, publishes, mints or administers.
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
        Lookup::Valid(Principal { user: t.user.clone(), role: t.role, agent: t.agent.clone(), repos: t.repos.clone(), expires: t.expires.clone(), read_only: t.read_only || t.role == Role::Reader, push: t.push.clone(), no_merge: t.no_merge })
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

/// One table of the config file, e.g. `serve` or `ci`.
pub fn section(path: &Path, name: &str) -> Result<toml::Value> {
    let name_ = name;
    optional_section(path, name_)?.with_context(|| format!("{}: no [{name}] table", path.display()))
}

/// One table of the config file, or None if it has none (for optional ones, like [backup], [lfs]).
pub fn optional_section(path: &Path, name: &str) -> Result<Option<toml::Value>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {} (mf config example prints one to start from)", path.display()))?;
    let mut doc: toml::Table = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    for key in doc.keys() {
        if !["serve", "ci", "backup", "lfs", "release", "import", "maintenance", "retention", "web", "beads", "wake"].contains(&key.as_str()) {
            bail!("{}: unknown table [{key}] (only [serve], [ci], [backup], [lfs], [release], [import], [maintenance], [retention], [web], [beads] and [wake])", path.display());
        }
    }
    Ok(doc.remove(name))
}

/// `[serve]`: where mf listens. Every field but TLS is required; TLS is all three or none.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Serve {
    pub listen: String,
    pub tls_listen: Option<String>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// Requests handled at once; more get 503 until one ends (mf-gah.4).
    #[serde(default = "Limits::default_requests")]
    pub max_requests: usize,
    /// The largest git push body, in MiB: it's spooled to disk under the data root first.
    #[serde(default = "Limits::default_push_mib")]
    pub max_push_mib: u64,
    /// Live (unexpired) tokens one person may hold.
    #[serde(default = "Limits::default_tokens")]
    pub max_tokens: usize,
    /// Tokens one person may mint through the API in an hour.
    #[serde(default = "Limits::default_mints")]
    pub mints_per_hour: usize,
    /// Seconds a client has to send a request's headers (and finish a TLS handshake); a kept-alive
    /// connection idle this long closes (mf-gah.9).
    #[serde(default = "Serve::default_header_timeout")]
    pub header_timeout_s: u64,
    /// Seconds a body may stall, either way, before the request fails.
    #[serde(default = "Serve::default_io_timeout")]
    pub io_timeout_s: u64,
    /// Connections at once, per listener; past it, new ones are closed at once.
    #[serde(default = "Serve::default_max_conns")]
    pub max_conns: usize,
}

/// What one server takes on at once, from `[serve]` (mf-gah.4).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    pub max_requests: usize,
    pub max_push: u64,
    pub max_tokens: usize,
    pub mints_per_hour: usize,
}

impl Limits {
    fn default_requests() -> usize {
        64
    }
    fn default_push_mib() -> u64 {
        2048
    }
    fn default_tokens() -> usize {
        100
    }
    fn default_mints() -> usize {
        30
    }
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            max_requests: Limits::default_requests(),
            max_push: Limits::default_push_mib() << 20,
            max_tokens: Limits::default_tokens(),
            mints_per_hour: Limits::default_mints(),
        }
    }
}

impl Serve {
    fn default_header_timeout() -> u64 {
        30
    }
    fn default_io_timeout() -> u64 {
        300
    }
    fn default_max_conns() -> usize {
        512
    }

    pub fn timeouts(&self) -> crate::http::Timeouts {
        crate::http::Timeouts {
            header: std::time::Duration::from_secs(self.header_timeout_s),
            io: std::time::Duration::from_secs(self.io_timeout_s),
            max_conns: self.max_conns,
        }
    }

    pub fn limits(&self) -> Limits {
        Limits { max_requests: self.max_requests, max_push: self.max_push_mib << 20, max_tokens: self.max_tokens, mints_per_hour: self.mints_per_hour }
    }

    pub fn load(path: &Path) -> Result<Serve> {
        let s: Serve = section(path, "serve")?.try_into().with_context(|| format!("{}: [serve]", path.display()))?;
        let n = [s.tls_listen.is_some(), s.tls_cert.is_some(), s.tls_key.is_some()].iter().filter(|x| **x).count();
        if n != 0 && n != 3 {
            bail!("{}: [serve] tls_listen, tls_cert and tls_key go together", path.display());
        }
        if [s.max_requests as u64, s.max_push_mib, s.max_tokens as u64, s.mints_per_hour as u64, s.header_timeout_s, s.io_timeout_s, s.max_conns as u64].contains(&0) {
            bail!("{}: [serve] max_requests, max_push_mib, max_tokens, mints_per_hour, header_timeout_s, io_timeout_s and max_conns are at least 1", path.display());
        }
        Ok(s)
    }
}

/// A data root from before mf.toml: write one from its ci.toml (if any) and the
/// address mf serve was started with, spelling out the values that server ran
/// with, and set ci.toml aside. Done once; mf.toml is the server's from then on.
pub fn migrate(root: &Root, listen: &str) -> Result<()> {
    let ci_path = root.dir.join("ci.toml");
    let mut ci: toml::Table = match std::fs::read_to_string(&ci_path) {
        Ok(t) => toml::from_str(&t).with_context(|| format!("parsing {}", ci_path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", ci_path.display())),
    };
    // What a server before mf.toml did when ci.toml said nothing.
    let set = |ci: &mut toml::Table, k: &str, v: toml::Value| {
        ci.entry(k.to_string()).or_insert(v);
    };
    set(&mut ci, "sandbox", "bwrap".into());
    set(&mut ci, "jobs", 4.into());
    set(&mut ci, "timeout_s", 1800.into());
    let boxed = matches!(ci.get("sandbox").and_then(|v| v.as_str()), Some("wicket") | Some("spawn"));
    if boxed {
        set(&mut ci, "memory", "1g".into());
        set(&mut ci, "cpus", 1.into());
    }
    if let Some(toml::Value::Table(w)) = ci.get_mut("wicket") {
        w.entry("bin".to_string()).or_insert("wicket".into());
    } else if ci.get("sandbox").and_then(|v| v.as_str()) == Some("wicket") {
        ci.insert("wicket".into(), toml::Value::Table(toml::Table::from_iter([("bin".to_string(), "wicket".into())])));
    }
    let env = ci.entry("env".to_string()).or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if let toml::Value::Table(env) = env {
        env.entry("PATH".to_string()).or_insert("/usr/local/bin:/usr/bin:/bin".into());
        env.entry("HOME".to_string()).or_insert("/tmp".into());
    }
    let mut doc = toml::Table::new();
    doc.insert("serve".into(), toml::Value::Table(toml::Table::from_iter([("listen".to_string(), listen.into())])));
    doc.insert("ci".into(), toml::Value::Table(ci));
    let text = format!(
        "# Written by mf on {} from {} and mf serve's --listen: the values that server ran with, spelled out.\n# This file is the server's config from now on (mf config example shows every field).\n{}",
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        if ci_path.exists() { "ci.toml" } else { "no ci.toml" },
        toml::to_string(&doc)?
    );
    let tmp = root.config.with_extension("toml.new");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &root.config)?;
    if ci_path.exists() {
        std::fs::rename(&ci_path, root.dir.join("ci.toml.migrated"))?;
    }
    Ok(())
}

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
        let agent = opts.agent.as_deref();
        let name_ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
        if !name_ok(user) {
            bail!("user names are letters, digits, '-', '_' or '.'");
        }
        for r in opts.repos.iter().flatten() {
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
            expires: opts.expires.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
            sha256: hash_token(&token),
            created: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            read_only: opts.read_only,
            push: opts.push.clone(),
            no_merge: opts.no_merge,
        })?;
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
        e.tokens.push(TokenEntry { user: "x".into(), role: Role::Agent, agent: None, repos: None, expires: Some("garbage".into()), sha256: hash_token("mf_x"), created: String::new(), read_only: false, push: None, no_merge: false });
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
