//! Where a package's files and versions are kept (mf-chb.6): the local directory under
//! `MF_ROOT/packages`, behind a store trait so an object store or a read replica can serve
//! them later without changing the package rules in packages.rs or the CI publisher.
//!
//! The local store keeps exactly the layout mf has always used:
//!   MF_ROOT/packages/<repo>/<package>/<version>/<file>
//!   MF_ROOT/packages/<repo>/<package>/<version>/version.json
//! with `.uploads/` for bodies still arriving and `.lock` for the host-wide version lock.

use crate::base::{Error, Result};
use crate::packages::{VersionInfo, valid_name};
use std::io::Read;
use std::path::{Path, PathBuf};

/// The packages' storage. The only implementation today is `LocalPackageStore`, the directory
/// under MF_ROOT/packages; a later S3 or replica implementation can implement this trait.
pub trait PackageStore: Send + Sync {
    /// The repo names that have a package directory.
    fn repos(&self) -> Result<Vec<String>>;
    /// The package names in a repo.
    fn packages(&self, repo: &str) -> Result<Vec<String>>;
    /// A package's version records, from its version.json files.
    fn versions(&self, repo: &str, package: &str) -> Result<Vec<VersionInfo>>;
    /// One version's record, or None when it doesn't exist.
    fn version(&self, repo: &str, package: &str, version: &str) -> Result<Option<VersionInfo>>;
    /// Write a version's record, atomically.
    fn save_version(&self, repo: &str, package: &str, version: &str, v: &VersionInfo) -> Result<()>;
    /// A temporary file on the store's staging area for an upload body.
    fn stage(&self, repo: &str) -> Result<tempfile::NamedTempFile>;
    /// Put a staged file at repo/package/version/file, replacing nothing (the caller checked).
    fn put_file(&self, repo: &str, package: &str, version: &str, file: &str, staged: &Path) -> Result<()>;
    /// Open one package file for reading.
    fn open_file(&self, repo: &str, package: &str, version: &str, file: &str) -> Result<Box<dyn Read + Send>>;
    /// Remove a whole version's files and record.
    fn remove_version(&self, repo: &str, package: &str, version: &str) -> Result<()>;
    /// Every stored file under packages/, as relative paths (`repo/package/version/file`), for backup.
    fn files(&self) -> Result<Vec<String>>;
    /// Open a stored file by its relative path from `files()`.
    fn open_rel(&self, rel: &str) -> Result<Box<dyn Read + Send>>;
    /// Hold the store's lock for a repo's version records across operations and processes.
    fn lock_repo(&self, repo: &str) -> Result<Box<dyn PackageLock>>;
}

/// A held package lock; dropping it lets another process in.
pub trait PackageLock {}

impl PackageLock for std::fs::File {}

/// The local directory under MF_ROOT/packages, mf's only package store for now.
pub struct LocalPackageStore {
    /// MF_ROOT/packages
    dir: PathBuf,
}

impl LocalPackageStore {
    pub fn new(data_root: &Path) -> LocalPackageStore {
        LocalPackageStore { dir: data_root.join("packages") }
    }

    fn repo_dir(&self, repo: &str) -> PathBuf {
        self.dir.join(repo)
    }

    fn version_dir(&self, repo: &str, package: &str, version: &str) -> PathBuf {
        self.repo_dir(repo).join(package).join(version)
    }

    fn rel_path(&self, rel: &str) -> Result<PathBuf> {
        let rel = Path::new(rel);
        if rel.is_absolute() || rel.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
            return Err(Error::BadRequest(format!("{rel:?}: a package path inside packages/")));
        }
        Ok(self.dir.join(rel))
    }

    fn read_version(&self, dir: &Path) -> Result<Option<VersionInfo>> {
        match std::fs::read(dir.join("version.json")) {
            Ok(b) => Ok(Some(serde_json::from_slice(&b).map_err(|e| Error::Internal(e.into()))?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn dirs(&self, dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .filter(|n| valid_name(n))
            .collect();
        names.sort();
        names
    }
}

impl PackageStore for LocalPackageStore {
    fn repos(&self) -> Result<Vec<String>> {
        Ok(self.dirs(&self.dir))
    }

    fn packages(&self, repo: &str) -> Result<Vec<String>> {
        // An error where the list can't be read: an empty one would say no release holds a tag.
        match std::fs::read_dir(self.repo_dir(repo)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(self.dirs(&self.repo_dir(repo))),
        }
    }

    fn versions(&self, repo: &str, package: &str) -> Result<Vec<VersionInfo>> {
        let dir = self.repo_dir(repo).join(package);
        let mut out = vec![];
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                if let Some(v) = self.read_version(&e.path())? {
                    out.push(v);
                }
            }
        }
        Ok(out)
    }

    fn version(&self, repo: &str, package: &str, version: &str) -> Result<Option<VersionInfo>> {
        self.read_version(&self.version_dir(repo, package, version))
    }

    fn save_version(&self, repo: &str, package: &str, version: &str, v: &VersionInfo) -> Result<()> {
        let dir = self.version_dir(repo, package, version);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("version.json");
        let tmp = path.with_extension("json.tmp");
        let body = serde_json::to_vec_pretty(v).map_err(|e| Error::Internal(e.into()))?;
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    fn stage(&self, repo: &str) -> Result<tempfile::NamedTempFile> {
        let dir = self.repo_dir(repo).join(".uploads");
        std::fs::create_dir_all(&dir)?;
        Ok(tempfile::NamedTempFile::new_in(dir)?)
    }

    fn put_file(&self, repo: &str, package: &str, version: &str, file: &str, staged: &Path) -> Result<()> {
        let dir = self.version_dir(repo, package, version);
        std::fs::create_dir_all(&dir)?;
        std::fs::rename(staged, dir.join(file))?;
        Ok(())
    }

    fn open_file(&self, repo: &str, package: &str, version: &str, file: &str) -> Result<Box<dyn Read + Send>> {
        Ok(Box::new(std::fs::File::open(self.version_dir(repo, package, version).join(file))?))
    }

    fn remove_version(&self, repo: &str, package: &str, version: &str) -> Result<()> {
        std::fs::remove_dir_all(self.version_dir(repo, package, version))?;
        Ok(())
    }

    fn files(&self) -> Result<Vec<String>> {
        let mut out = vec![];
        let mut stack = vec![self.dir.clone()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                let n = e.file_name().to_string_lossy().to_string();
                // mf's own working files beside the packages: uploads in progress, locks,
                // imported counters.
                if n.starts_with('.') || n.ends_with(".tmp") || n.ends_with(".imported") {
                    continue;
                }
                if p.is_dir() {
                    stack.push(p);
                } else if let Ok(rel) = p.strip_prefix(&self.dir) {
                    out.push(rel.to_string_lossy().to_string());
                }
            }
        }
        out.sort();
        Ok(out)
    }

    fn open_rel(&self, rel: &str) -> Result<Box<dyn Read + Send>> {
        Ok(Box::new(std::fs::File::open(self.rel_path(rel)?)?))
    }

    fn lock_repo(&self, repo: &str) -> Result<Box<dyn PackageLock>> {
        let dir = self.repo_dir(repo);
        std::fs::create_dir_all(&dir)?;
        let lockf = dir.join(".lock");
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lockf).map_err(|e| Error::Internal(anyhow::Error::new(e).context(format!("opening {}", lockf.display()))))?;
        lock.lock().map_err(|e| Error::Internal(anyhow::Error::new(e).context(format!("locking {}", lockf.display()))))?;
        Ok(Box::new(lock))
    }
}

/// A test store that records every call and delegates to a local directory (mf-chb.6): proving
/// package operations go through the trait, and can point at a directory away from the root's.
#[cfg(test)]
pub struct CountingStore {
    inner: LocalPackageStore,
    calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    /// Writes (and `version`, a read) to refuse: (operation, calls of it to let by first, then how many to refuse).
    refuse: std::sync::Mutex<Vec<(&'static str, usize, usize)>>,
    /// `stage` (an upload's start, no lock held) waits until this path exists.
    pub stall: std::sync::Mutex<Option<PathBuf>>,
    /// The call that panics, once. Name one made outside mf's locks (`stage`), or they are poisoned.
    pub panic_at: std::sync::Mutex<Option<&'static str>>,
}

#[cfg(test)]
impl CountingStore {
    pub fn new(data_root: &Path) -> CountingStore {
        CountingStore { inner: LocalPackageStore::new(data_root), calls: Default::default(), refuse: Default::default(), stall: Default::default(), panic_at: Default::default() }
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn hit(&self, name: &str) {
        let panics = self.panic_at.lock().unwrap().take_if(|p| *p == name).is_some();
        assert!(!panics, "{name} panics, as the test asked");
        self.calls.lock().unwrap().push(name.into());
    }

    /// Lets `skip` calls of the write `op` by, then refuses `times` of them as a locked database.
    pub fn refuse(&self, op: &'static str, skip: usize, times: usize) {
        self.refuse.lock().unwrap().push((op, skip, times));
    }

    /// Refuses nothing from here on.
    pub fn heal(&self) {
        self.refuse.lock().unwrap().clear();
    }

    fn write(&self, op: &str) -> Result<()> {
        self.hit(op);
        for r in self.refuse.lock().unwrap().iter_mut().filter(|r| r.0 == op && r.2 > 0) {
            if r.1 > 0 {
                r.1 -= 1;
            } else {
                r.2 -= 1;
                return Err(crate::base::Error::Internal(anyhow::anyhow!("database is locked")));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
impl PackageStore for CountingStore {
    fn repos(&self) -> Result<Vec<String>> {
        self.hit("repos");
        self.inner.repos()
    }

    fn packages(&self, repo: &str) -> Result<Vec<String>> {
        self.hit("packages");
        self.inner.packages(repo)
    }

    fn versions(&self, repo: &str, package: &str) -> Result<Vec<VersionInfo>> {
        self.hit("versions");
        self.inner.versions(repo, package)
    }

    fn version(&self, repo: &str, package: &str, version: &str) -> Result<Option<VersionInfo>> {
        self.write("version")?;
        self.inner.version(repo, package, version)
    }

    fn save_version(&self, repo: &str, package: &str, version: &str, v: &VersionInfo) -> Result<()> {
        self.write("save_version")?;
        self.inner.save_version(repo, package, version, v)
    }

    fn stage(&self, repo: &str) -> Result<tempfile::NamedTempFile> {
        self.hit("stage");
        let stall = self.stall.lock().unwrap().clone();
        while stall.as_ref().is_some_and(|p| !p.exists()) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        self.inner.stage(repo)
    }

    fn put_file(&self, repo: &str, package: &str, version: &str, file: &str, staged: &Path) -> Result<()> {
        self.write("put_file")?;
        self.inner.put_file(repo, package, version, file, staged)
    }

    fn open_file(&self, repo: &str, package: &str, version: &str, file: &str) -> Result<Box<dyn Read + Send>> {
        self.hit("open_file");
        self.inner.open_file(repo, package, version, file)
    }

    fn remove_version(&self, repo: &str, package: &str, version: &str) -> Result<()> {
        self.write("remove_version")?;
        self.inner.remove_version(repo, package, version)
    }

    fn files(&self) -> Result<Vec<String>> {
        self.hit("files");
        self.inner.files()
    }

    fn open_rel(&self, rel: &str) -> Result<Box<dyn Read + Send>> {
        self.hit("open_rel");
        self.inner.open_rel(rel)
    }

    fn lock_repo(&self, repo: &str) -> Result<Box<dyn PackageLock>> {
        self.hit("lock_repo");
        self.inner.lock_repo(repo)
    }
}
