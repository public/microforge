//! Identities (mf-7b2.4): a principal, an actor as mf's records name it (an agent's name or a
//! person), may be known to other providers by other identities: `("dev1", "wicket",
//! "spiffe://…/a/dev1")`. mf uses them to reach the principal there (crate::wake). Only an owner,
//! as a person (not an agent, read-only or no-merge token), links or unlinks one: a link decides
//! whom mf tells of a branch. Any token may list them.

use crate::config::{Principal, Role, Root};
use crate::forge::Error;
use serde_json::{Value, json};

fn may_link(p: &Principal) -> Result<(), Error> {
    if p.role != Role::Owner || p.agent.is_some() || p.read_only || p.no_merge {
        return Err(Error::Forbidden("only an owner, with their own token, links identities".into()));
    }
    Ok(())
}

/// A name as the store keeps it: non-empty, printable, no spaces, at most 200 bytes.
fn name(v: &Value, key: &str) -> Result<String, Error> {
    let s = v.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string();
    if s.is_empty() || s.len() > 200 || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(Error::BadRequest(format!("{key}: a non-empty name without spaces, at most 200 bytes")));
    }
    Ok(s)
}

/// `POST /api/identities` `{actor, provider, subject}`: links (or relinks) one.
pub fn add(root: &Root, p: &Principal, body: &Value) -> Result<Value, Error> {
    may_link(p)?;
    let (actor, provider, subject) = (name(body, "actor")?, name(body, "provider")?, name(body, "subject")?);
    let c = crate::store::open(&root.dir)?;
    crate::store::identity_set(&c, &actor, &provider, &subject)?;
    crate::audit::append_file(&root.audit_path(), &p.actor(), "identity_add", json!({ "actor": actor, "provider": provider, "subject": subject }))?;
    Ok(json!({ "actor": actor, "provider": provider, "subject": subject }))
}

/// `GET /api/identities[?actor=]`.
pub fn list(root: &Root, actor: Option<&str>) -> Result<Value, Error> {
    let c = crate::store::open(&root.dir)?;
    let v: Vec<Value> = crate::store::identities(&c, actor)?.into_iter().map(|(a, p, s, at)| json!({ "actor": a, "provider": p, "subject": s, "added": at })).collect();
    Ok(json!(v))
}

/// `DELETE /api/identities/<actor>/<provider>`.
pub fn remove(root: &Root, p: &Principal, actor: &str, provider: &str) -> Result<Value, Error> {
    may_link(p)?;
    let c = crate::store::open(&root.dir)?;
    if !crate::store::identity_remove(&c, actor, provider)? {
        return Err(Error::NotFound(format!("{actor} has no {provider} identity")));
    }
    crate::audit::append_file(&root.audit_path(), &p.actor(), "identity_remove", json!({ "actor": actor, "provider": provider }))?;
    Ok(json!({ "removed": { "actor": actor, "provider": provider } }))
}
