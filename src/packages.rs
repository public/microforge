//! Packages: files a repo's owner publishes by version, such as signed builds
//! and release archives, for installations to download.
//!
//!   MF_ROOT/packages/<repo>/<package>/<version>/<file>
//!   MF_ROOT/packages/<repo>/<package>/<version>/version.json
//!
//! version.json says when the version was made and by whom, and each file's
//! size and sha256. `id` orders versions by when they were made. Files never
//! change once uploaded: a wrong version is deleted whole and published again.

use crate::config::Principal;
use crate::forge::{Error, Forge, Result, now};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// The most one file may be.
pub const MAX_FILE: u64 = 2 << 30;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileInfo {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionInfo {
    pub package: String,
    pub version: String,
    pub id: u64,
    pub created: String,
    pub created_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<String>,
    pub files: Vec<FileInfo>,
}

/// A package, version or file name: letters, digits, `.`, `_` and `-`, not
/// starting with `.`, at most 128 bytes. Nothing in it needs URL encoding.
pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

fn check(what: &str, s: &str) -> Result<()> {
    if valid_name(s) {
        Ok(())
    } else {
        Err(Error::BadRequest(format!("{what} {s:?}: letters, digits, '.', '_' or '-', not starting with '.'")))
    }
}

fn read_version(dir: &Path) -> Result<Option<VersionInfo>> {
    match std::fs::read(dir.join("version.json")) {
        Ok(b) => Ok(Some(serde_json::from_slice(&b).map_err(|e| Error::Internal(e.into()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn write_json(path: &Path, v: &impl Serialize) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(v).map_err(|e| Error::Internal(e.into()))?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

impl Forge {
    fn packages_dir(&self, repo: &str) -> Result<PathBuf> {
        self.repo(repo)?;
        Ok(self.root.dir.join("packages").join(repo))
    }

    fn version_dir(&self, repo: &str, package: &str, version: &str) -> Result<PathBuf> {
        check("package", package)?;
        check("version", version)?;
        Ok(self.packages_dir(repo)?.join(package).join(version))
    }

    /// The repo's packages and how many versions each has.
    pub fn package_list(&self, repo: &str) -> Result<serde_json::Value> {
        let dir = self.packages_dir(repo)?;
        let mut out = vec![];
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if !valid_name(&name) {
                    continue;
                }
                let n = std::fs::read_dir(e.path()).map(|r| r.flatten().filter(|v| v.path().join("version.json").is_file()).count()).unwrap_or(0);
                out.push(serde_json::json!({ "package": name, "versions": n }));
            }
        }
        out.sort_by(|a, b| a["package"].as_str().cmp(&b["package"].as_str()));
        Ok(serde_json::Value::Array(out))
    }

    /// A package's versions, newest first.
    pub fn package_versions(&self, repo: &str, package: &str) -> Result<Vec<VersionInfo>> {
        check("package", package)?;
        let dir = self.packages_dir(repo)?.join(package);
        let mut out = vec![];
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                if let Some(v) = read_version(&e.path())? {
                    out.push(v);
                }
            }
        }
        out.sort_by(|a, b| b.id.cmp(&a.id));
        Ok(out)
    }

    pub fn package_version(&self, repo: &str, package: &str, version: &str) -> Result<VersionInfo> {
        read_version(&self.version_dir(repo, package, version)?)?
            .ok_or_else(|| Error::NotFound(format!("no version {version} of package {package}")))
    }

    /// A file to download: its path and size.
    pub fn package_file(&self, repo: &str, package: &str, version: &str, file: &str) -> Result<(PathBuf, u64)> {
        check("file", file)?;
        let v = self.package_version(repo, package, version)?;
        let f = v.files.iter().find(|f| f.name == file).ok_or_else(|| Error::NotFound(format!("{package} {version} has no file {file}")))?;
        Ok((self.version_dir(repo, package, version)?.join(file), f.size))
    }

    /// Store an uploaded file. The body goes to a temporary file first, so the
    /// forge's lock is held only to check and rename, not while it arrives.
    pub fn package_upload(&self, p: &Principal, repo: &str, package: &str, version: &str, file: &str, body: &mut dyn Read) -> Result<FileInfo> {
        if p.role != crate::config::Role::Owner {
            return Err(Error::Forbidden("only an owner may publish packages".into()));
        }
        check("file", file)?;
        if file == "version.json" {
            return Err(Error::BadRequest("version.json is microforge's own".into()));
        }
        let dir = self.version_dir(repo, package, version)?;
        let tmp_dir = self.packages_dir(repo)?.join(".uploads");
        std::fs::create_dir_all(&tmp_dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(&tmp_dir)?;
        let mut hash = Sha256::new();
        let mut size = 0u64;
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = body.read(&mut buf)?;
            if n == 0 {
                break;
            }
            size += n as u64;
            if size > MAX_FILE {
                return Err(Error::BadRequest(format!("{file} is larger than {MAX_FILE} bytes")));
            }
            hash.update(&buf[..n]);
            tmp.write_all(&buf[..n])?;
        }
        tmp.as_file().sync_all()?;
        let info = FileInfo { name: file.into(), size, sha256: hex::encode(hash.finalize()) };

        let _g = self.write.lock().unwrap();
        let mut v = match read_version(&dir)? {
            Some(v) => v,
            None => VersionInfo {
                package: package.into(),
                version: version.into(),
                id: self.next_package_id()?,
                created: now(),
                created_by: p.actor(),
                on_behalf_of: p.on_behalf_of(),
                files: vec![],
            },
        };
        if v.files.iter().any(|f| f.name == file) {
            return Err(Error::Refused(serde_json::json!({
                "error": format!("{package} {version} already has {file}: files never change (delete the version to publish it again)")
            })));
        }
        std::fs::create_dir_all(&dir)?;
        tmp.persist(dir.join(file)).map_err(|e| Error::Internal(e.error.into()))?;
        v.files.push(info.clone());
        write_json(&dir.join("version.json"), &v)?;
        let details = serde_json::json!({ "package": package, "version": version, "file": file, "size": info.size, "sha256": info.sha256 });
        self.audit(&self.repo(repo)?, p, "package_upload", details);
        Ok(info)
    }

    /// Delete a whole version (an upload cut short, a wrong build).
    pub fn package_delete(&self, p: &Principal, repo: &str, package: &str, version: &str) -> Result<serde_json::Value> {
        if p.role != crate::config::Role::Owner {
            return Err(Error::Forbidden("only an owner may delete packages".into()));
        }
        let dir = self.version_dir(repo, package, version)?;
        let _g = self.write.lock().unwrap();
        let v = read_version(&dir)?.ok_or_else(|| Error::NotFound(format!("no version {version} of package {package}")))?;
        std::fs::remove_dir_all(&dir)?;
        let files: Vec<_> = v.files.iter().map(|f| serde_json::json!({ "file": f.name, "sha256": f.sha256 })).collect();
        self.audit(&self.repo(repo)?, p, "package_delete", serde_json::json!({ "package": package, "version": version, "files": files }));
        Ok(serde_json::json!({ "deleted": v }))
    }

    /// Called with the write lock held.
    fn next_package_id(&self) -> Result<u64> {
        let dir = self.root.dir.join("packages");
        std::fs::create_dir_all(&dir)?;
        let p = dir.join("next-id");
        let n: u64 = std::fs::read_to_string(&p).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(1);
        std::fs::write(&p, (n + 1).to_string())?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for ok in ["wicket-main", "0123abcd", "wicket-0.0.1-abc-x86_64-linux.tar.gz.sig", "v1.2.3"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", ".hidden", "..", "a/b", "a b", "%2e", "v1+meta", &"x".repeat(129)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }
}
