//! Seam 6 (mf-01i.2): change requests, "this branch wants review and merge".
//!
//! A change request can be listed while open, told when it lands, and told a message (as the
//! GitHub adapter comments on a PR it drops). mf's branches and open reviews are the first adapter.

use crate::adapters::Capabilities;
use crate::config::Root;
use anyhow::Result;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub repo: String,
    /// `refs/heads/...`
    pub git_ref: String,
    pub sha: String,
    /// Who acted on it last (the merge's actor when it lands).
    pub actor: String,
    /// Who asked for it (the queue's queuer, for a drop notice, mf-wbi.1).
    pub queued_by: Option<String>,
}

pub trait ChangeRequests {
    /// What this adapter guarantees about change requests (mf-01i.3).
    fn capabilities() -> Capabilities where Self: Sized;

    /// The open change requests.
    #[allow(dead_code)]
    fn open(&self) -> Result<Vec<Change>>;
    /// The change request landed as `at`.
    fn landed(&self, c: &Change, at: &str) -> Result<()>;
    /// Say something on the change request.
    fn say(&self, c: &Change, msg: &str) -> Result<()>;
}

/// mf's own adapter: a branch and its open review ref (if it has one).
pub struct MfChangeRequests<'a> {
    root: &'a Root,
    repo_name: String,
    repo: PathBuf,
}

impl<'a> MfChangeRequests<'a> {
    pub fn new(root: &'a Root, repo_name: &str, repo: &Path) -> Self {
        Self { root, repo_name: repo_name.to_string(), repo: repo.to_path_buf() }
    }
}

impl ChangeRequests for MfChangeRequests<'_> {
    fn capabilities() -> Capabilities {
        Capabilities::default()
    }

    fn open(&self) -> Result<Vec<Change>> {
        let Some(all) = crate::review::if_migrated(&self.repo)? else { return Ok(vec![]) };
        let mut out = vec![];
        for (_, _, doc) in all.into_iter().filter(|(_, _, d)| d.closed.is_none()) {
            let Some(git_ref) = doc.branch else { continue };
            let sha = match crate::git::resolve(&self.repo, &git_ref)? {
                Some(s) => s,
                None => doc.verdicts.last().map(|r| r.sha.clone()).unwrap_or_default(),
            };
            let actor = doc.verdicts.last().map(|r| r.actor.clone()).unwrap_or_default();
            out.push(Change { repo: self.repo_name.clone(), git_ref, sha, actor, queued_by: None });
        }
        Ok(out)
    }

    fn landed(&self, c: &Change, at: &str) -> Result<()> {
        crate::review::close(&self.repo, &c.git_ref, at, &c.actor)
    }

    fn say(&self, c: &Change, msg: &str) -> Result<()> {
        // mf has no separate comment store on a branch: its change-request messages are events
        // to its people. The queue's drop message carries its structured body as JSON.
        match serde_json::from_str::<serde_json::Value>(msg) {
            Ok(body) if body.is_object() => {
                // The agent that queued it and its owner, not the token's user (mf-wbi.1).
                let queued_by = c.queued_by.as_deref().unwrap_or(&c.actor);
                crate::wake::queue_notice(self.root, "queue_dropped", &self.repo_name, &c.git_ref, &c.sha, queued_by, body);
            }
            _ => {
                crate::wake::event(self.root, "change_request_note", &self.repo_name, &c.git_ref, &c.sha, serde_json::json!({ "message": msg }));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::cell::RefCell;

    /// An in-memory `ChangeRequests` for tests.
    #[derive(Default)]
    pub struct MemoryChanges {
        pub open: RefCell<Vec<Change>>,
        pub landed: RefCell<Vec<(String, String, String)>>,
        pub said: RefCell<Vec<(String, String)>>,
    }

    impl MemoryChanges {
        pub fn new() -> Self {
            Self::default()
        }
    }

    impl ChangeRequests for MemoryChanges {
    fn capabilities() -> Capabilities {
        Capabilities::default()
    }

        fn open(&self) -> Result<Vec<Change>> {
            Ok(self.open.borrow().clone())
        }

        fn landed(&self, c: &Change, at: &str) -> Result<()> {
            self.landed.borrow_mut().push((c.git_ref.clone(), at.to_string(), c.actor.clone()));
            Ok(())
        }

        fn say(&self, c: &Change, msg: &str) -> Result<()> {
            self.said.borrow_mut().push((c.git_ref.clone(), msg.to_string()));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests;
