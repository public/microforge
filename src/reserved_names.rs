//! Agent names that carry a right of their own, and who may have one: a repo's reviewer, and an
//! agent named as the reader of an archived repository. Rights are held by name, so every place
//! that gives a caller an agent name asks here: minting a token (token_api.rs) and signing in with
//! an OIDC token (oidc.rs).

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
/// name, a reader's its own; an ID token has such a name only as the identity registered for it.
pub fn refused(root: &Root, agent: &str, caller: &Caller) -> Result<Option<String>> {
    if let Caller::Mints(p) = caller
        && p.is_person_owner()
    {
        return Ok(None);
    }
    let (holder, reader) = match crate::token_api::reviewer_in(root, agent) {
        Some(repo) => (format!("a reviewer of {repo}"), false),
        None => match crate::archived_repo::read_by_agent(&crate::store::open(&root.dir)?, agent)? {
            Some(repo) => (format!("a reader of the archived repository {repo}"), true),
            None => return Ok(None),
        },
    };
    Ok(match caller {
        Caller::Mints(p) if reader && p.agent.as_deref() == Some(agent) => None,
        Caller::Mints(_) => {
            let own = if reader { ", or its own," } else { "" };
            Some(format!("the agent name {agent:?} is reserved ({holder}): only an owner's own token{own} may mint a token with it"))
        }
        Caller::SignsIn(sub) => {
            let registered = crate::store::identity(&crate::store::open(&root.dir)?, agent, crate::wake::WICKET)?;
            (registered.as_deref() != Some(*sub)).then(|| format!("an OIDC actor may not be named {agent}: that is {holder}, and {sub} is not the identity registered for it (mf identity add)"))
        }
    })
}
