//! Seam 8 (mf-01i.2): a person's approval of exactly one action.
//!
//! `mf merge` asks through this trait whether a merge of human-only paths was approved. mf's
//! passkeys (the WebAuthn signature kept as proof) are the first adapter.

use crate::adapters::Capabilities;
use crate::base::Result;
use crate::config::Root;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub user: String,
    pub asked_by: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub id: String,
    pub url: String,
    pub user: String,
    pub action: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proof {
    /// The approval's id, whose stored passkey signature is the proof.
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approval {
    Pending { id: String, url: String },
    Approved(Proof),
    Refused(String),
    Expired,
}

/// Whether a protected merge can be signed as things stand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signable {
    Yes,
    /// What the person would sign can't be shown whole: the reason.
    No(String),
    /// It can't be checked now: nothing is signed, and no request is ended for it.
    Unread(String),
}

impl Signable {
    /// Why nothing is signed now, if nothing is.
    pub fn refusal(self) -> Option<String> {
        match self {
            Signable::Yes => None,
            Signable::No(why) | Signable::Unread(why) => Some(why),
        }
    }
}

pub trait Approvals {
    /// What this adapter guarantees about approvals (mf-01i.3).
    fn capabilities() -> Capabilities where Self: Sized;

    /// Ask for `action`, or find the approval already given or waiting for it.
    fn ask(&self, action: &Action) -> Result<Ask>;
    /// Whether `action` can be signed now: all of what it covers can be shown.
    fn signable(&self, action: &str) -> Signable;
    /// The approval's state now.
    fn state(&self, ask: &Ask) -> Result<Approval>;
    /// Earlier approved actions of `user` starting with `prefix`, newest first (for an approval
    /// carried over when the queue rebases a branch, mf-1ta).
    fn approved_starting(&self, user: &str, prefix: &str) -> Result<Vec<(String, String)>>;
    /// Moves a still-waiting ask of `user`'s from `from`'s text to `to`'s (a new head of the same
    /// protected files supersedes it instead of adding a second ask); false if none waits.
    fn retarget(&self, _user: &str, _from: &str, _to: &str) -> Result<bool> {
        Ok(false)
    }
}

/// mf's own adapter: passkey approvals in mf.db.
pub struct MfApprovals<'a> {
    root: &'a Root,
}

impl<'a> MfApprovals<'a> {
    pub fn new(root: &'a Root) -> Self {
        Self { root }
    }
}

impl Approvals for MfApprovals<'_> {
    fn capabilities() -> Capabilities {
        Capabilities { proof: true, ..Default::default() }
    }

    fn ask(&self, action: &Action) -> Result<Ask> {
        match crate::passkeys::approval_for(self.root, &action.user, &action.asked_by, &action.text)? {
            Ok(id) => Ok(Ask { id, url: String::new(), user: action.user.clone(), action: action.text.clone() }),
            Err(ask) => Ok(Ask {
                id: ask["id"].as_str().unwrap_or_default().to_string(),
                url: ask["url"].as_str().unwrap_or_default().to_string(),
                user: ask["user"].as_str().unwrap_or(&action.user).to_string(),
                action: ask["action"].as_str().unwrap_or(&action.text).to_string(),
            }),
        }
    }

    fn signable(&self, action: &str) -> Signable {
        crate::passkeys::merge_signable(self.root, action)
    }

    fn state(&self, ask: &Ask) -> Result<Approval> {
        match crate::passkeys::approval_state(self.root, &ask.user, &ask.action, &ask.id)? {
            "approved" => Ok(Approval::Approved(Proof { id: ask.id.clone() })),
            "waiting" => Ok(Approval::Pending { id: ask.id.clone(), url: ask.url.clone() }),
            "expired" => Ok(Approval::Expired),
            "refused" => Ok(Approval::Refused("refused".into())),
            other => Ok(Approval::Refused(other.to_string())),
        }
    }

    fn approved_starting(&self, user: &str, prefix: &str) -> Result<Vec<(String, String)>> {
        crate::passkeys::approved_starting(self.root, user, prefix)
    }

    fn retarget(&self, user: &str, from: &str, to: &str) -> Result<bool> {
        crate::passkeys::retarget_waiting(self.root, user, from, to)
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// An in-memory `Approvals` for tests: asks recorded, each ask in one chosen state.
    pub struct MemoryApprovals {
        outcome: RefCell<Approval>,
        pub starts: RefCell<Vec<(String, String)>>,
        pub asks: RefCell<Vec<Action>>,
        pub states: Cell<usize>,
        pub signable: RefCell<Signable>,
        next: Cell<usize>,
    }

    impl MemoryApprovals {
        pub fn new(outcome: Approval) -> Self {
            Self { outcome: RefCell::new(outcome), starts: RefCell::new(vec![]), asks: RefCell::new(vec![]), states: Cell::new(0), signable: RefCell::new(Signable::Yes), next: Cell::new(0) }
        }

        pub fn pending() -> Self {
            Self::new(Approval::Pending { id: "ask-0".into(), url: "http://passkey.test/approve/ask-0".into() })
        }

        pub fn set(&self, outcome: Approval) {
            *self.outcome.borrow_mut() = outcome;
        }
    }

    impl Approvals for MemoryApprovals {
    fn capabilities() -> Capabilities {
        Capabilities { proof: true, ..Default::default() }
    }

        fn ask(&self, action: &Action) -> Result<Ask> {
            self.asks.borrow_mut().push(action.clone());
            let n = self.next.get() + 1;
            self.next.set(n);
            Ok(Ask { id: format!("ask-{n}"), url: format!("http://passkey.test/approve/ask-{n}"), user: action.user.clone(), action: action.text.clone() })
        }

        fn signable(&self, _action: &str) -> Signable {
            self.signable.borrow().clone()
        }

        fn state(&self, ask: &Ask) -> Result<Approval> {
            self.states.set(self.states.get() + 1);
            Ok(match &*self.outcome.borrow() {
                Approval::Pending { .. } => Approval::Pending { id: ask.id.clone(), url: ask.url.clone() },
                other => other.clone(),
            })
        }

        fn approved_starting(&self, _user: &str, _prefix: &str) -> Result<Vec<(String, String)>> {
            Ok(self.starts.borrow().clone())
        }
    }
}
