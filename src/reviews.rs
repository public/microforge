//! Seam 5 (mf-01i.2): reviews, a verdict by whom on a head sha.
//!
//! The queue and status read a commit's requests and verdicts through this trait. mf's review
//! refs (and, in an unmigrated repo, its review notes) are the first adapter.

use crate::adapters::Capabilities;
use crate::base::{REVIEW_NOTES, Review};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

pub trait Reviews {
    /// What this adapter guarantees about reviews (mf-01i.3).
    fn capabilities() -> Capabilities where Self: Sized;

    /// The commit's review requests and verdicts, in the order they were given.
    fn verdicts(&self, head: &str) -> Result<Vec<Review>>;
}

/// mf's own adapter: the reviews in the bare repo.
#[derive(Clone)]
pub struct RepoReviews {
    repo: PathBuf,
}

impl RepoReviews {
    pub fn new(repo: &Path) -> Self {
        Self { repo: repo.to_path_buf() }
    }
}

impl Reviews for RepoReviews {
    fn capabilities() -> Capabilities {
        Capabilities::default()
    }

    fn verdicts(&self, head: &str) -> Result<Vec<Review>> {
        if let Some(v) = crate::review::for_commit(&self.repo, head)? {
            return Ok(v);
        }
        match crate::git::note_show(&self.repo, REVIEW_NOTES, head)? {
            None => Ok(vec![]),
            Some(s) => Ok(serde_json::from_str(&s).context("bad review note")?),
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    /// An in-memory `Reviews` for tests: verdicts by head sha.
    #[derive(Default)]
    pub struct MemoryReviews {
        verdicts: RefCell<BTreeMap<String, Vec<Review>>>,
        pub reads: Cell<usize>,
    }

    impl MemoryReviews {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn put(&self, head: &str, verdicts: Vec<Review>) {
            self.verdicts.borrow_mut().insert(head.to_string(), verdicts);
        }
    }

    impl Reviews for MemoryReviews {
    fn capabilities() -> Capabilities {
        Capabilities::default()
    }

        fn verdicts(&self, head: &str) -> Result<Vec<Review>> {
            self.reads.set(self.reads.get() + 1);
            Ok(self.verdicts.borrow().get(head).cloned().unwrap_or_default())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_reviews_serves_a_heads_verdicts() {
        let r = testing::MemoryReviews::new();
        let v: Review = serde_json::from_value(serde_json::json!({
            "verdict": "approve", "actor": "alex", "role": "owner", "sha": "abc", "at": "2026-12-16T00:00:00Z"
        }))
        .unwrap();
        r.put("abc", vec![v.clone()]);
        assert_eq!(r.verdicts("abc").unwrap(), vec![v]);
        assert!(r.verdicts("other").unwrap().is_empty());
        assert_eq!(r.reads.get(), 2);
    }
}
