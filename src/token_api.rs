//! Tokens over mf's API (mf-0sm), for an mf whose data root a person can't
//! reach (mf in a wicket box): `POST /api/tokens` mints, `GET /api/tokens`
//! lists, `DELETE /api/tokens/<id>` revokes.
//!
//! A token mints only a token no wider than itself, so holding one never
//! leads to a lasting or broader one:
//! - for the same person, and always for a named agent;
//! - the same repos or fewer (one limited to some repos mints only within them);
//! - expiring no later than itself (a token that never expires may mint one
//!   that never expires; any other must give a time).
//!
//! - read-only if asked (`"read_only": true`), and always when it is read-only
//!   itself; a read-only token mints nothing, since minting is a write.
//!
//! It lists and revokes only its own person's tokens. Every change goes in the
//! token log (`audit.jsonl`), naming the token that made it.

use crate::config::{self, NewToken, Principal, Role, Root};
use crate::base::Error;
use serde_json::{Value, json};

fn bad(s: impl Into<String>) -> Error {
    Error::BadRequest(s.into())
}

/// The new token's limits, as `body` asks and `p` allows.
pub fn limits(p: &Principal, body: &Value, now: chrono::DateTime<chrono::Utc>) -> Result<NewToken, Error> {
    let agent = body.get("agent").and_then(Value::as_str).ok_or_else(|| bad("an agent name is required: a token minted over the API is an agent's"))?;
    if let Some(u) = body.get("user").and_then(Value::as_str)
        && u != p.user {
            return Err(Error::Forbidden(format!("this token mints only for {}, not {u}", p.user)));
        }
    let repos: Option<Vec<String>> = match body.get("repos") {
        None | Some(Value::Null) => p.repos.clone(),
        Some(Value::Array(a)) if !a.is_empty() => {
            let want: Vec<String> = a.iter().map(|v| v.as_str().map(str::to_string).ok_or_else(|| bad("repos are names"))).collect::<Result<_, _>>()?;
            if let Some(mine) = &p.repos
                && let Some(r) = want.iter().find(|r| !mine.contains(r)) {
                    return Err(Error::Forbidden(format!("this token may not use the repo {r:?}, so it can't mint one that does")));
                }
            Some(want)
        }
        Some(_) => return Err(bad("repos is a non-empty list of repo names, or absent for the minting token's own")),
    };
    // The read scope (mf-hz1.1): within what the minting token may read, repos and read_repos.
    let read_repos: Option<Vec<String>> = match body.get("read_repos") {
        None | Some(Value::Null) => p.read_repos.clone(),
        Some(Value::Array(a)) if !a.is_empty() => {
            let want: Vec<String> = a.iter().map(|v| v.as_str().map(str::to_string).ok_or_else(|| bad("read_repos are names, or *"))).collect::<Result<_, _>>()?;
            if want.iter().any(|w| w != "*" && config::valid_repo_name(w).is_err()) || (want.len() > 1 && want.iter().any(|w| w == "*")) {
                return Err(bad("read_repos are repo names, or * alone"));
            }
            if let Some(w) = want.iter().find(|w| !p.may_grant_read(std::slice::from_ref(w))) {
                return Err(Error::Forbidden(format!("this token may not read {}, so it can't mint one that does", if w == "*" { "every repo".to_string() } else { format!("the repo {w:?}") })));
            }
            Some(want)
        }
        Some(_) => return Err(bad("read_repos is a non-empty list of repo names (or *), or absent for the minting token's own")),
    };
    let asked = body.get("expires").and_then(Value::as_str).ok_or_else(|| bad("expires is required: 30d, 12h, an RFC 3339 time, or never"))?;
    let expires = config::parse_expiry(asked, now).map_err(|e| bad(format!("{e:#}")))?;
    let mine = match &p.expires {
        None => None,
        Some(e) => Some(chrono::DateTime::parse_from_rfc3339(e).map_err(|e| Error::Internal(e.into()))?.with_timezone(&chrono::Utc)),
    };
    match (expires, mine) {
        (None, Some(m)) => return Err(Error::Forbidden(format!("this token expires at {}, so it can't mint one that never does", m.to_rfc3339()))),
        (Some(t), Some(m)) if t > m => {
            return Err(Error::Forbidden(format!("this token expires at {}; a token it mints must expire by then", m.to_rfc3339())));
        }
        (Some(t), _) if t <= now => return Err(bad("that expiry is already past")),
        _ => {}
    }
    let read_only = match body.get("read_only") {
        None | Some(Value::Null) => p.read_only,
        Some(Value::Bool(b)) => {
            if p.read_only && !b {
                return Err(Error::Forbidden("this token is read-only, so it can't mint one that writes".into()));
            }
            *b
        }
        Some(_) => return Err(bad("read_only is true or false")),
    };
    // Scopes (mf-ufy.3): a minted token pushes no more than its minter, and merges only if it may.
    let push: Option<Vec<String>> = match body.get("push") {
        None | Some(Value::Null) => p.push.clone(),
        Some(Value::Array(a)) if !a.is_empty() => {
            let want: Vec<String> = a.iter().map(|v| v.as_str().filter(|s| valid_push(s)).map(str::to_string).ok_or_else(|| bad("push patterns are branch names, a trailing * for the rest (agent/*)"))).collect::<Result<_, _>>()?;
            if let Some(mine) = &p.push
                && let Some(w) = want.iter().find(|w| !mine.iter().any(|m| push_within(w, m))) {
                    return Err(Error::Forbidden(format!("this token pushes only {}, so it can't mint one that pushes {w}", mine.join(", "))));
                }
            Some(want)
        }
        Some(_) => return Err(bad("push is a non-empty list of branch patterns, or absent for the minting token's own")),
    };
    let no_merge = match body.get("no_merge") {
        None | Some(Value::Null) => p.no_merge,
        Some(Value::Bool(b)) => {
            if p.no_merge && !b {
                return Err(Error::Forbidden("this token can't merge, so it can't mint one that does".into()));
            }
            *b
        }
        Some(_) => return Err(bad("no_merge is true or false")),
    };
    Ok(NewToken { agent: Some(agent.to_string()), repos, read_repos, expires, read_only, push, no_merge })
}

/// A push pattern: a branch name, maybe ending in `*`; never main, never empty.
pub fn valid_push(s: &str) -> bool {
    let name = s.strip_suffix('*').unwrap_or(s);
    !s.is_empty() && s != "*" && s != "main" && !name.contains('*') && !name.starts_with('/') && !name.contains("..") && !s.starts_with("refs/")
}

/// Whether pattern `w` allows no branch that `m` doesn't.
pub(crate) fn push_within(w: &str, m: &str) -> bool {
    match (w.strip_suffix('*'), m.strip_suffix('*')) {
        (_, None) => w == m,
        (Some(wp), Some(mp)) => wp.starts_with(mp),
        (None, Some(_)) => config::push_matches(m, w),
    }
}

fn details(id: &str, user: &str, o: &NewToken, by: &Principal) -> Value {
    json!({
        "token": id, "user": user, "role": Role::Agent.to_string(), "agent": o.agent, "repos": o.repos, "read_repos": o.read_repos,
        "expires": o.expires.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        "read_only": o.read_only, "push": o.push, "no_merge": o.no_merge, "via": "api", "by": by.actor(),
    })
}

/// Only an owner's own token (no agent, not scoped down) may name a token after one of
/// those reserved names.
fn may_use_reserved(p: &Principal) -> bool {
    p.role == Role::Owner && p.agent.is_none() && !p.no_merge && !p.read_only
}

/// The reviewers every repo's `.mf/config.toml` on main names.
pub(crate) struct Reviewers {
    /// Each repo and its reviewers, by the repo's name.
    named: Vec<(String, Vec<String>)>,
    /// The repos whose file doesn't parse, without the archived ones: they have no reviewers until
    /// it is mended.
    pub(crate) broken: Vec<String>,
    /// The repos whose file, or whether they are archived, can't be read, and why.
    pub(crate) unread: Vec<(String, anyhow::Error)>,
}

impl Reviewers {
    /// An error when the repos can't be listed. A file that doesn't parse is kept apart from one
    /// that can't be read: whoever lands on one repo's main can write the first.
    pub(crate) fn read(root: &Root) -> anyhow::Result<Reviewers> {
        use anyhow::Context;
        let dir = root.repos_dir();
        let mut names = vec![];
        for e in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let name = e.with_context(|| format!("reading {}", dir.display()))?.file_name();
            names.extend(name.to_str().and_then(|n| n.strip_suffix(".git")).map(String::from));
        }
        names.sort();
        let mut all = Reviewers { named: vec![], broken: vec![], unread: vec![] };
        for n in names {
            let Ok(path) = root.repo_path(&n) else { continue };
            let text = match crate::git::read_blob(&path, &format!("{}:{}", crate::base::MAIN, crate::repoconf::PATH)) {
                Ok(t) => t.unwrap_or_default(),
                // Removed since the directory was listed. Nothing less than absent will do: one that
                // can't be reached still has its reviewers.
                Err(_) if path.symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) => continue,
                Err(e) => {
                    let e = e.context(format!("reading the reviewers of {n}"));
                    all.unread.push((n, e));
                    continue;
                }
            };
            match crate::repoconf::RepoConfig::parse_lenient(&text) {
                Ok((c, _)) => all.named.push((n, c.reviewers)),
                Err(_) => match crate::archived_repo::marker(&root.dir, &n) {
                    // No one reviews in an archived repository, and its file can't be mended. Its
                    // readers are in its marker.
                    Ok(Some(_)) => {}
                    Ok(None) => all.broken.push(n),
                    Err(e) => all.unread.push((n, e)),
                },
            }
        }
        Ok(all)
    }

    /// The first repo that names `agent` a reviewer: a token minted with that name would be
    /// recorded and woken as the reviewer. Every repo counts, not only the new token's.
    pub(crate) fn repo_of(&self, agent: &str) -> Option<&str> {
        self.named.iter().find(|(_, r)| r.iter().any(|a| a == agent)).map(|(n, _)| n.as_str())
    }
}

/// `POST /api/tokens`: the new token, once, with its id and limits.
pub fn mint(root: &Root, caps: &config::serve::Limits, p: &Principal, own_token: &str, body: &Value) -> Result<Value, Error> {
    let now = chrono::Utc::now();
    let mut o = limits(p, body, now)?;
    // The minter's grants cap the new token on every repo it covers (mf-hz1.2): minting never
    // raises a grant, whatever flags the body asks for.
    crate::grants::clamp_mint(root, p, &mut o)?;
    let users = root.users()?;
    let people: Vec<&str> = users.tokens.iter().map(|t| t.user.as_str()).collect();
    if let (Some(a), false) = (o.agent.as_deref(), may_use_reserved(p))
        && let Some(why) = config::reserved_actor(a, &people)
    {
        return Err(Error::Forbidden(format!("the agent name {a:?} is reserved ({why}): only an owner's own token may mint a token with it")));
    }
    if let Some(a) = o.agent.as_deref()
        && let Some(why) = crate::reserved_names::refused(root, a, &crate::reserved_names::Caller::Mints(p))?
    {
        return Err(Error::Forbidden(why));
    }
    // Caps (mf-gah.4): a leaked or looping agent token can't fill the store with tokens.
    let mine: Vec<_> = users.tokens.iter().filter(|t| t.user == p.user && !t.expired_at(now)).collect();
    if mine.len() >= caps.max_tokens {
        return Err(Error::TooMany(format!(
            "{} holds {} live tokens, the most [serve] max_tokens allows: revoke some first (mf token list)",
            p.user,
            mine.len()
        )));
    }
    let c = crate::store::open(&root.dir)?;
    if let Err(n) = crate::store::take_mint(&c, &p.user, now.timestamp(), caps.mints_per_hour)? {
        return Err(Error::TooMany(format!(
            "{} made {n} tokens in the last hour, the most [serve] mints_per_hour allows: try again later",
            p.user
        )));
    }
    let token = root.add_token_minted(&p.user, Role::Agent, &o).map_err(|e| bad(format!("{e:#}")))?;
    let hash = config::hash_token(&token);
    if !own_token.is_empty() {
        crate::store::record_minter(&c, &hash, own_token).map_err(Error::Internal)?;
    }
    let id = hash[..12].to_string();
    crate::audit::append_file(&root.audit_path(), &p.actor(), "token_add", details(&id, &p.user, &o, p))?;
    Ok(json!({
        "token": token, "id": id, "user": p.user, "agent": o.agent, "repos": o.repos, "read_repos": o.read_repos,
        "expires": o.expires.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)), "read_only": o.read_only,
    }))
}

/// `GET /api/tokens`: this person's tokens, no secrets.
pub fn list(root: &Root, p: &Principal) -> Result<Value, Error> {
    let now = chrono::Utc::now();
    let users = root.users()?;
    let used = crate::token_renewal::last_used(&crate::store::open(&root.dir)?)?;
    let v: Vec<Value> = users
        .tokens
        .iter()
        .filter(|t| t.user == p.user)
        .map(|t| json!({ "id": t.id(), "user": t.user, "role": t.role, "agent": t.agent, "repos": t.repos, "read_repos": t.read_repos, "created": t.created, "expires": t.expires, "expired": t.expired_at(now), "read_only": t.read_only, "push": t.push, "no_merge": t.no_merge, "last_used": crate::token_renewal::shown(used.get(&t.sha256)) }))
        .collect();
    Ok(json!(v))
}

/// `DELETE /api/tokens/<id>`: one of this person's tokens. Only the person's own owner token
/// revokes any of them; any other token (an agent's) revokes only itself and the tokens it minted
/// (`own_token` is the hash of the token that asked).
pub fn revoke(root: &Root, p: &Principal, own_token: &str, id: &str) -> Result<Value, Error> {
    let users = root.users()?;
    let id = id.to_ascii_lowercase();
    let theirs = users.tokens.iter().filter(|t| t.sha256.starts_with(&id)).all(|t| t.user == p.user);
    if !theirs {
        return Err(Error::Forbidden(format!("{id} is not one of {}'s tokens", p.user)));
    }
    if !p.is_person_owner() {
        // Anyone else revokes only itself and the tokens it minted.
        let c = crate::store::open(&root.dir).map_err(Error::Internal)?;
        for t in users.tokens.iter().filter(|t| t.sha256.starts_with(&id)) {
            let mine = !own_token.is_empty() && (t.sha256 == own_token || crate::store::minter_of(&c, &t.sha256).map_err(Error::Internal)?.as_deref() == Some(own_token));
            if !mine {
                return Err(Error::Forbidden("only an owner's own token may revoke another token; this one may revoke only itself and the tokens it minted".into()));
            }
        }
    }
    let gone = root.revoke_token(&id).map_err(|e| bad(format!("{e:#}")))?;
    let d = json!({ "token": gone.id(), "user": gone.user, "role": gone.role.to_string(), "agent": gone.agent, "via": "api", "by": p.actor() });
    crate::audit::append_file(&root.audit_path(), &p.actor(), "token_revoke", d)?;
    Ok(json!({ "revoked": gone.id(), "user": gone.user, "agent": gone.agent }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(repos: Option<Vec<&str>>, expires: Option<&str>) -> Principal {
        Principal {
            user: "alex".into(),
            role: Role::Agent,
            agent: Some("lead".into()),
            repos: repos.map(|r| r.into_iter().map(String::from).collect()),
            read_repos: None,
            expires: expires.map(String::from),
            read_only: false,
            push: None,
            no_merge: false,
        }
    }

    #[test]
    fn an_agent_revokes_only_its_own_token_and_an_owner_any_of_the_persons() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        let owner_tok = root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let mk = |a: &str| root.add_token("alex", Role::Agent, &NewToken { agent: Some(a.into()), ..Default::default() }).unwrap();
        let (a1, a2) = (mk("a1"), mk("a2"));
        let h = config::hash_token;
        let owner = Principal { role: Role::Owner, agent: None, ..who(None, None) };
        let agent = who(None, None);
        // An agent token can't revoke the owner's token, nor another agent's.
        for victim in [&owner_tok, &a2] {
            assert!(matches!(revoke(&root, &agent, &h(&a1), &h(victim)[..12]), Err(Error::Forbidden(m)) if m.contains("only itself")));
        }
        assert!(root.users().unwrap().tokens.len() == 3, "nothing was revoked");
        // It can revoke a token it minted, but not one another token minted.
        let a3 = mk("a3");
        let a4 = mk("a4");
        let c = crate::store::open(&root.dir).unwrap();
        crate::store::record_minter(&c, &h(&a3), &h(&a1)).unwrap();
        crate::store::record_minter(&c, &h(&a4), &h(&a2)).unwrap();
        assert!(matches!(revoke(&root, &agent, &h(&a1), &h(&a4)[..12]), Err(Error::Forbidden(_))), "a token it didn't mint");
        assert!(revoke(&root, &agent, &h(&a1), &h(&a3)[..12]).is_ok(), "one it minted");
        // And itself.
        assert!(revoke(&root, &agent, &h(&a1), &h(&a1)[..12]).is_ok());
        // The owner's own token revokes any of the person's.
        assert!(revoke(&root, &owner, &h(&owner_tok), &h(&a2)[..12]).is_ok());
        // An owner role with an agent's name is not the person.
        let named = Principal { agent: Some("claude".into()), ..owner.clone() };
        assert!(matches!(revoke(&root, &named, &h(&a1), &h(&owner_tok)[..12]), Err(Error::Forbidden(_))));
    }

    #[test]
    fn reserved_names_are_for_an_owners_own_token() {
        let people = ["alex", "mf"];
        for n in ["runner.deploy-home1", "runner.x", "mf-ci", "mf-queue", "alex", "Alex", "mf"] {
            assert!(config::reserved_actor(n, &people).is_some(), "{n}");
        }
        for n in ["dev1", "runner", "my-runner.x", "mf-ci2"] {
            assert!(config::reserved_actor(n, &people).is_none(), "{n}");
        }
        let owner = Principal { role: Role::Owner, agent: None, ..who(None, None) };
        assert!(may_use_reserved(&owner));
        for p in [who(None, None), Principal { agent: Some("claude".into()), ..owner.clone() }, Principal { role: Role::Agent, ..owner.clone() }, Principal { no_merge: true, ..owner.clone() }, Principal { read_only: true, ..owner.clone() }] {
            assert!(!may_use_reserved(&p), "{p:?}");
        }
    }

    #[test]
    fn mint_refuses_reserved_names_unless_an_owners_own_token_asks() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let caps = config::serve::Limits::default();
        let owner = Principal { role: Role::Owner, agent: None, ..who(None, None) };
        let dev = Principal { no_merge: true, ..who(None, None) };
        let agent_role = Principal { role: Role::Agent, agent: None, ..owner.clone() };
        for name in ["runner.deploy-home1", "mf-ci", "mf-queue", "alex"] {
            let body = json!({ "agent": name, "expires": "1d" });
            for p in [&dev, &agent_role, &who(None, None)] {
                assert!(matches!(mint(&root, &caps, p, "tok", &body), Err(Error::Forbidden(m)) if m.contains("reserved")), "{name} by {p:?}");
            }
        }
        assert!(mint(&root, &caps, &who(None, None), "tok", &json!({ "agent": "dev2", "expires": "1d" })).is_ok(), "an ordinary name");
        let made = mint(&root, &caps, &owner, "tok", &json!({ "agent": "runner.x", "expires": "1d" })).unwrap();
        assert_eq!(made["agent"], "runner.x");
    }

    #[test]
    fn a_backup_readers_name_is_reserved() {
        use crate::reserved_names::{Caller, refused};
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        std::fs::write(&root.config, "[wake]\nbackup_readers = [\"watcher\"]\n").unwrap();
        let caps = config::serve::Limits::default();
        let body = json!({ "agent": "watcher", "expires": "1d" });
        let owner = Principal { role: Role::Owner, agent: None, ..who(None, None) };
        let other = Principal { agent: Some("other".into()), ..who(None, None) };
        for p in [&who(None, None), &other] {
            assert!(matches!(mint(&root, &caps, p, "tok", &body), Err(Error::Forbidden(m)) if m.contains("a reader of the backup status")), "{p:?}");
        }
        for p in [&owner, &Principal { agent: Some("watcher".into()), ..who(None, None) }] {
            let made = mint(&root, &caps, p, "tok", &body);
            assert!(made.is_ok(), "{p:?}: {:?}", made.err());
        }
        // Signing in with an OIDC token asks the same.
        let (sub, c) = ("spiffe://forge.example.com/a/watcher", crate::store::open(&root.dir).unwrap());
        assert!(refused(&root, "watcher", &Caller::SignsIn(sub)).unwrap().is_some());
        crate::store::identity_set(&c, "watcher", crate::wake::WICKET, sub).unwrap();
        assert!(refused(&root, "watcher", &Caller::SignsIn(sub)).unwrap().is_none());
    }

    #[test]
    fn a_new_name_waits_while_a_repos_reviewers_are_unknown() {
        let f = crate::testfx::fx();
        let root = &f.forge.root;
        let caps = config::serve::Limits::default();
        let owner = Principal { role: Role::Owner, agent: None, ..who(None, None) };
        let asks = |p: &Principal, agent: &str| mint(root, &caps, p, "tok", &json!({ "agent": agent, "expires": "1d" }));
        f.commit_file("main", Some("main"), ".mf/config.toml", "reviewers = [\"rev-bot\"\n");
        assert!(matches!(asks(&who(None, None), "rev-bot"), Err(Error::Forbidden(m)) if m.contains("the reviewers of r are unknown")));
        assert!(asks(&who(None, None), "lead").is_ok(), "its own name, for a renewal");
        assert!(asks(&owner, "dev2").is_ok());
        f.commit_file("main", Some("main"), ".mf/config.toml", "reviewers = [\"rev-bot\"]\n");
        assert!(asks(&who(None, None), "dev2").is_ok());
        // A repo that is there but can't be reached is not one that is gone.
        let r = root.repo_path("far").unwrap();
        std::os::unix::fs::symlink(root.dir.join("unmounted"), &r).unwrap();
        assert!(matches!(asks(&who(None, None), "dev3"), Err(Error::Forbidden(m)) if m.contains("far")));
        assert!(asks(&who(None, None), "lead").is_ok());
        // The repo is named only to who may see it.
        assert!(matches!(asks(&who(Some(vec!["r"]), None), "dev3"), Err(Error::Forbidden(m)) if m.contains("reserved") && !m.contains("far")));
        let signs_in = || crate::reserved_names::refused(root, "dev3", &crate::reserved_names::Caller::SignsIn("x"));
        assert!(signs_in().is_err_and(|e| format!("{e:#}").contains("the reviewers of far")));
        std::fs::remove_file(&r).unwrap();
        assert!(signs_in().unwrap().is_none());
    }

    #[test]
    fn mint_refuses_a_name_a_repo_lists_as_a_reviewer() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), ".mf/config.toml", "reviewers = [\"rev-bot\"]\n");
        let root = &f.forge.root;
        let caps = config::serve::Limits::default();
        let owner = Principal { role: Role::Owner, agent: None, ..who(None, None) };
        let body = json!({ "agent": "rev-bot", "expires": "1d" });
        // Even a token confined to another repo can't mint the name.
        for p in [who(None, None), who(Some(vec!["other"]), None)] {
            let body = if p.repos.is_some() { json!({ "agent": "rev-bot", "repos": ["other"], "expires": "1d" }) } else { body.clone() };
            assert!(matches!(mint(root, &caps, &p, "tok", &body), Err(Error::Forbidden(m)) if m.contains("reviewer")), "{p:?}");
        }
        assert!(mint(root, &caps, &who(None, None), "tok", &json!({ "agent": "dev2", "expires": "1d" })).is_ok());
        assert!(mint(root, &caps, &owner, "tok", &body).is_ok(), "an owner's own token may");
    }

    #[test]
    fn scopes_are_asked_for_or_inherited_and_never_widened() {
        let dev = || Principal { push: Some(vec!["agent/*".into()]), no_merge: true, ..who(None, None) };
        let t = limits(&dev(), &json!({ "agent": "sub", "expires": "1d" }), now()).unwrap();
        assert_eq!((t.push.as_deref(), t.no_merge), (Some(&["agent/*".to_string()][..]), true), "inherited");
        assert!(limits(&dev(), &json!({ "agent": "s", "expires": "1d", "push": ["agent/wk-*"] }), now()).is_ok(), "narrower");
        assert!(limits(&dev(), &json!({ "agent": "s", "expires": "1d", "push": ["agent/wk-1"] }), now()).is_ok(), "one branch under it");
        assert!(matches!(limits(&dev(), &json!({ "agent": "s", "expires": "1d", "push": ["other/*"] }), now()), Err(Error::Forbidden(_))));
        assert!(matches!(limits(&dev(), &json!({ "agent": "s", "expires": "1d", "push": ["agen*"] }), now()), Err(Error::Forbidden(_))), "wider by a shorter prefix");
        assert!(matches!(limits(&dev(), &json!({ "agent": "s", "expires": "1d", "no_merge": false }), now()), Err(Error::Forbidden(_))));
        let any = limits(&who(None, None), &json!({ "agent": "r", "expires": "1d", "push": ["agent/*"] }), now()).unwrap();
        assert_eq!((any.push.is_some(), any.no_merge), (true, false), "a reviewer: scoped push, may merge");
        for bad in ["", "*", "main", "refs/heads/x", "a*b*", "../x"] {
            assert!(limits(&who(None, None), &json!({ "agent": "r", "expires": "1d", "push": [bad] }), now()).is_err(), "{bad:?}");
        }
    }

    fn now() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-11-28T12:00:00Z").unwrap().with_timezone(&chrono::Utc)
    }

    #[test]
    fn an_unlimited_token_mints_an_agent_token_within_what_it_asks() {
        let o = limits(&who(None, None), &json!({ "agent": "a1", "repos": ["wicket"], "expires": "30d" }), now()).unwrap();
        assert_eq!(o.agent.as_deref(), Some("a1"));
        assert_eq!(o.repos, Some(vec!["wicket".to_string()]));
        assert_eq!(o.expires.unwrap().to_rfc3339(), "2026-12-28T12:00:00+00:00");
        assert!(limits(&who(None, None), &json!({ "agent": "a1", "expires": "never" }), now()).unwrap().expires.is_none());
    }

    #[test]
    fn a_token_never_mints_a_wider_one() {
        let e = |p: Principal, b: Value| format!("{:?}", limits(&p, &b, now()).unwrap_err());
        // An agent name is required.
        assert!(e(who(None, None), json!({ "expires": "1d" })).contains("agent name is required"));
        // Another person.
        assert!(e(who(None, None), json!({ "agent": "a", "user": "bob", "expires": "1d" })).contains("only for alex"));
        // Repos outside its own.
        assert!(e(who(Some(vec!["wicket"]), None), json!({ "agent": "a", "repos": ["microforge"], "expires": "1d" })).contains("may not use the repo"));
        // Later than its own expiry, or never.
        let p = || who(None, Some("2026-12-01T00:00:00Z"));
        assert!(e(p(), json!({ "agent": "a", "expires": "30d" })).contains("must expire by then"));
        assert!(e(p(), json!({ "agent": "a", "expires": "never" })).contains("never does"));
        // An expiry is always given.
        assert!(e(who(None, None), json!({ "agent": "a" })).contains("expires is required"));
    }

    #[test]
    fn read_only_is_asked_for_or_inherited_and_never_dropped() {
        let ro = || Principal { read_only: true, ..who(None, None) };
        assert!(limits(&who(None, None), &json!({ "agent": "f", "expires": "1d", "read_only": true }), now()).unwrap().read_only);
        assert!(!limits(&who(None, None), &json!({ "agent": "f", "expires": "1d" }), now()).unwrap().read_only);
        assert!(limits(&ro(), &json!({ "agent": "f", "expires": "1d" }), now()).unwrap().read_only, "inherited");
        let e = format!("{:?}", limits(&ro(), &json!({ "agent": "f", "expires": "1d", "read_only": false }), now()).unwrap_err());
        assert!(e.contains("read-only"), "{e}");
    }

    #[test]
    fn a_read_scope_is_inherited_and_a_minted_token_never_reads_more() {
        let e = |p: &Principal, b: Value| format!("{:?}", limits(p, &b, now()).unwrap_err());
        let dev = || Principal { read_repos: Some(vec!["*".into()]), ..who(Some(vec!["wicket"]), None) };
        let t = limits(&dev(), &json!({ "agent": "s", "expires": "1d" }), now()).unwrap();
        assert_eq!((t.repos, t.read_repos), (Some(vec!["wicket".to_string()]), Some(vec!["*".to_string()])), "inherited");
        assert!(limits(&dev(), &json!({ "agent": "s", "expires": "1d", "read_repos": ["other"] }), now()).is_ok(), "narrower");
        // Reads only what it reads: its repos, its read_repos, never more.
        let some = || Principal { read_repos: Some(vec!["a".into()]), ..who(Some(vec!["w"]), None) };
        assert!(limits(&some(), &json!({ "agent": "s", "expires": "1d", "read_repos": ["a", "w"] }), now()).is_ok());
        assert!(e(&some(), json!({ "agent": "s", "expires": "1d", "read_repos": ["b"] })).contains("may not read"));
        assert!(e(&some(), json!({ "agent": "s", "expires": "1d", "read_repos": ["*"] })).contains("every repo"));
        assert!(e(&who(Some(vec!["w"]), None), json!({ "agent": "s", "expires": "1d", "read_repos": ["*"] })).contains("every repo"));
        // A token for every repo may give any read scope.
        assert!(limits(&who(None, None), &json!({ "agent": "s", "expires": "1d", "repos": ["w"], "read_repos": ["*"] }), now()).is_ok());
        assert!(e(&who(None, None), json!({ "agent": "s", "expires": "1d", "read_repos": ["*", "a"] })).contains("alone"));
    }

    #[test]
    fn a_limited_token_passes_its_limits_on() {
        let o = limits(&who(Some(vec!["wicket"]), Some("2026-12-01T00:00:00Z")), &json!({ "agent": "a", "expires": "1d" }), now()).unwrap();
        assert_eq!(o.repos, Some(vec!["wicket".to_string()]), "absent repos: the minting token's own");
        assert_eq!(o.expires.unwrap().to_rfc3339(), "2026-11-29T12:00:00+00:00");
    }
}
