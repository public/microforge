//! Seam 1 (mf-01i.1): refs that live elsewhere.
//!
//! The merge queue reads a ref's commit, compare-and-swaps a ref, and syncs its working copy
//! through this trait. mf's bare repo is the first adapter: the local repo is where its refs
//! live, so syncing it changes nothing. A host whose refs live elsewhere keeps the local bare
//! repo's objects and refs in step in `sync`.

use crate::adapters::Capabilities;
use crate::git;
use anyhow::Result;
use std::path::{Path, PathBuf};

pub trait Refs {
    /// What this adapter guarantees about refs and pushes (mf-01i.3).
    fn capabilities() -> Capabilities where Self: Sized;

    /// The commit a full ref points at, or None when it does not exist. A read that failed for
    /// another reason is an error, not a missing ref (mf-7y6).
    fn resolve(&self, full_ref: &str) -> Result<Option<String>>;

    /// Set or delete a full ref. `new` None deletes it; `old` Some(sha) makes the change a
    /// compare-and-swap (git's null id means the ref must not exist), while None writes without
    /// checking the old value (the queue's private candidate refs).
    fn swap(&self, full_ref: &str, new: Option<&str>, old: Option<&str>, msg: &str) -> Result<()>;

    /// Bring the local working copy in step with wherever the refs really live.
    fn sync(&self) -> Result<()>;
}

/// mf's own adapter: the bare repo itself.
#[derive(Clone)]
pub struct BareRefs {
    repo: PathBuf,
}

impl BareRefs {
    pub fn new(repo: &Path) -> Self {
        Self { repo: repo.to_path_buf() }
    }
}

impl Refs for BareRefs {
    fn capabilities() -> Capabilities {
        Capabilities { gates_pushes: true, only_we_land: true, ..Default::default() }
    }

    fn resolve(&self, full_ref: &str) -> Result<Option<String>> {
        git::resolve(&self.repo, full_ref)
    }

    fn swap(&self, full_ref: &str, new: Option<&str>, old: Option<&str>, msg: &str) -> Result<()> {
        match (new, old) {
            (Some(new), Some(old)) => git::update_ref(&self.repo, full_ref, new, old, msg),
            (Some(new), None) => git::set_ref(&self.repo, full_ref, new, msg),
            (None, Some(old)) => git::delete_ref_if(&self.repo, full_ref, old, msg),
            (None, None) => git::delete_ref(&self.repo, full_ref, msg),
        }
    }

    fn sync(&self) -> Result<()> {
        // mf's bare repo is the source of truth: its working copy is already in step.
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    /// An in-memory `Refs` for queue tests: refs by full name, with swap checks kept as the trait
    /// promises.
    #[derive(Default)]
    pub struct MemoryRefs {
        refs: RefCell<BTreeMap<String, String>>,
        pub syncs: Cell<usize>,
        pub swaps: Cell<usize>,
    }

    impl MemoryRefs {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn put(&self, full_ref: &str, sha: &str) {
            self.refs.borrow_mut().insert(full_ref.to_string(), sha.to_string());
        }

        pub fn get(&self, full_ref: &str) -> Option<String> {
            self.refs.borrow().get(full_ref).cloned()
        }
    }

    /// An in-memory `Refs` for tests replacing a host with no push gate (mf-01i.3).
    pub struct PlainRefs(pub MemoryRefs);

    impl PlainRefs {
        pub fn new() -> Self {
            Self(MemoryRefs::new())
        }

        pub fn put(&self, full_ref: &str, sha: &str) {
            self.0.put(full_ref, sha);
        }

        pub fn get(&self, full_ref: &str) -> Option<String> {
            self.0.get(full_ref)
        }
    }

    impl Refs for PlainRefs {
        fn capabilities() -> Capabilities {
            Capabilities::default()
        }

        fn resolve(&self, full_ref: &str) -> Result<Option<String>> {
            self.0.resolve(full_ref)
        }

        fn swap(&self, full_ref: &str, new: Option<&str>, old: Option<&str>, msg: &str) -> Result<()> {
            self.0.swap(full_ref, new, old, msg)
        }

        fn sync(&self) -> Result<()> {
            self.0.sync()
        }
    }

    impl Refs for MemoryRefs {
    fn capabilities() -> Capabilities {
        Capabilities { gates_pushes: true, only_we_land: true, ..Default::default() }
    }

        fn resolve(&self, full_ref: &str) -> Result<Option<String>> {
            Ok(self.get(full_ref))
        }

        fn swap(&self, full_ref: &str, new: Option<&str>, old: Option<&str>, _msg: &str) -> Result<()> {
            let mut refs = self.refs.borrow_mut();
            if let Some(old) = old {
                let want = if git::is_null(old) { None } else { Some(old) };
                let now = refs.get(full_ref).map(String::as_str);
                if now != want {
                    anyhow::bail!("{full_ref}: expected {}, found {}", want.unwrap_or("nothing"), now.unwrap_or("nothing"));
                }
            }
            match new {
                Some(sha) => {
                    refs.insert(full_ref.to_string(), sha.to_string());
                }
                None => {
                    refs.remove(full_ref);
                }
            }
            self.swaps.set(self.swaps.get() + 1);
            Ok(())
        }

        fn sync(&self) -> Result<()> {
            self.syncs.set(self.syncs.get() + 1);
            Ok(())
        }
    }
}
