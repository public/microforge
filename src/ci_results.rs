//! Seam 4 (mf-01i.1): CI results for a commit.
//!
//! The merge queue reads a sha's CI result and writes one when a passing run covers another
//! candidate through this trait. mf's notes in `refs/notes/ci` are the first adapter.

use crate::adapters::Capabilities;
use crate::base::CiNote;
use crate::forge::Forge;
use anyhow::Result;
use std::path::{Path, PathBuf};

pub trait CiResults {
    /// What this adapter guarantees about CI results (mf-01i.3).
    fn capabilities() -> Capabilities where Self: Sized;

    /// The commit's CI note, if it has one.
    fn result(&self, sha: &str) -> Result<Option<CiNote>>;

    /// Write the commit's CI note.
    fn write(&self, note: &CiNote) -> Result<()>;
}

/// mf's own adapter: the CI notes on the bare repo.
#[derive(Clone)]
pub struct CiNotes<'a> {
    forge: &'a Forge,
    repo: PathBuf,
}

impl<'a> CiNotes<'a> {
    pub fn new(forge: &'a Forge, repo: &Path) -> Self {
        Self { forge, repo: repo.to_path_buf() }
    }
}

impl CiResults for CiNotes<'_> {
    fn capabilities() -> Capabilities {
        Capabilities::default()
    }

    fn result(&self, sha: &str) -> Result<Option<CiNote>> {
        self.forge.ci_note(&self.repo, sha).map_err(|e| anyhow::anyhow!("{e:?}"))
    }

    fn write(&self, note: &CiNote) -> Result<()> {
        self.forge.write_ci_note(&self.repo, note).map_err(|e| anyhow::anyhow!("{e:?}"))
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    /// An in-memory `CiResults` for queue tests: notes by sha, no git.
    #[derive(Default)]
    pub struct MemoryCi {
        notes: RefCell<BTreeMap<String, CiNote>>,
        pub reads: Cell<usize>,
        pub writes: Cell<usize>,
    }

    impl MemoryCi {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn put(&self, note: CiNote) {
            self.notes.borrow_mut().insert(note.sha.clone(), note);
        }

        pub fn get(&self, sha: &str) -> Option<CiNote> {
            self.notes.borrow().get(sha).cloned()
        }
    }

    impl CiResults for MemoryCi {
    fn capabilities() -> Capabilities {
        Capabilities::default()
    }

        fn result(&self, sha: &str) -> Result<Option<CiNote>> {
            self.reads.set(self.reads.get() + 1);
            Ok(self.get(sha))
        }

        fn write(&self, note: &CiNote) -> Result<()> {
            self.writes.set(self.writes.get() + 1);
            self.notes.borrow_mut().insert(note.sha.clone(), note.clone());
            Ok(())
        }
    }
}
