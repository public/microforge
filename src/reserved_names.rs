//! Agent names that carry a right of their own, and who may have one: a repo's reviewer, and an
//! agent named as a reader of an archived repository or of the backup status. Rights are held by
//! name, so every place that gives a caller an agent name asks here: minting a token
//! (token_api.rs) and signing in with an OIDC token (oidc.rs).

use crate::config::{Principal, Root};
use anyhow::Result;

/// How a caller comes by the name.
pub enum Caller<'a> {
    /// It mints a token with the name.
    Mints(&'a Principal),
    /// It signs in with an ID token of this subject.
    SignsIn(&'a str),
}

/// Why `caller` may not have the agent name `agent`, if so. An owner's own token may mint every
/// name, a reader's its own; an ID token has such a name only as the identity an owner
/// registered for it.
pub fn refused(root: &Root, agent: &str, caller: &Caller) -> Result<Option<String>> {
    // Who may have every name, or has this one registered, needs no look at whose it is: a record
    // that can't be read then stops only the others.
    let cleared = match caller {
        Caller::Mints(p) => p.is_person_owner(),
        Caller::SignsIn(sub) => crate::store::identity_registered(&crate::store::open(&root.dir)?, agent, crate::wake::WICKET, sub)?,
    };
    if cleared {
        return Ok(None);
    }
    let reviewers = crate::token_api::Reviewers::read(root)?;
    let (holder, reader) = match reviewers.repo_of(agent) {
        Some(repo) => (format!("a reviewer of {repo}"), false),
        None => match crate::archived_repo::read_by_agent(&crate::store::open(&root.dir)?, agent)? {
            Some(repo) => (format!("a reader of the archived repository {repo}"), true),
            None if crate::scrub::status_read_by_agent(root, agent)? => ("a reader of the backup status".to_string(), true),
            None => return unknown(root, agent, caller, reviewers),
        },
    };
    Ok(match caller {
        Caller::Mints(p) if reader && p.agent.as_deref() == Some(agent) => None,
        Caller::Mints(_) => {
            let own = if reader { ", or its own," } else { "" };
            Some(format!("the agent name {agent:?} is reserved ({holder}): only an owner's own token{own} may mint a token with it"))
        }
        Caller::SignsIn(sub) => Some(format!("an OIDC actor may not be named {agent}: that is {holder}, and {sub} is not the identity registered for it (mf identity add)")),
    })
}

/// As [`refused`], for a name no repo that could be read reserves. Signing in waits for a repo that
/// can't be read, and is asked again each time. A token stays, so a new name for one waits for a file
/// that doesn't parse too; a caller's own name gives it nothing it hasn't.
fn unknown(root: &Root, agent: &str, caller: &Caller, mut all: crate::token_api::Reviewers) -> Result<Option<String>> {
    let p = match caller {
        Caller::SignsIn(_) if all.unread.is_empty() => return Ok(None),
        Caller::SignsIn(_) => return Err(all.unread.remove(0).1),
        Caller::Mints(p) if p.agent.as_deref() == Some(agent) => return Ok(None),
        Caller::Mints(p) => p,
    };
    let parse = all.broken.iter().map(|r| (r, format!("{} of {r} doesn't parse on main", crate::repoconf::PATH)));
    let Some((repo, why)) = all.unread.iter().map(|(r, e)| (r, format!("{e:#}"))).chain(parse).next() else { return Ok(None) };
    eprintln!("mf: {} can't mint a token named {agent}: {why}", p.actor());
    let what = if crate::grants::may_read(root, p, repo) { format!("the reviewers of {repo} are unknown ({} on main)", crate::repoconf::PATH) } else { "some repo's reviewers are unknown".into() };
    Ok(Some(format!("whether the agent name {agent:?} is reserved can't be told while {what}: until that is mended, only an owner's own token may mint a token with a new name")))
}
