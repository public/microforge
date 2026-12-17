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
use crate::base::{Error, Result, now};
use crate::forge::Forge;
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
    /// The CI run and commit that published it, when CI did (mf-2wg). A token's upload has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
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

pub(crate) fn files_json(v: &VersionInfo) -> Vec<serde_json::Value> {
    v.files.iter().map(|f| serde_json::json!({ "file": f.name, "sha256": f.sha256 })).collect()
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

    /// The repo's packages: how many versions each has, its newest, and how many are pinned
    /// (mf-2wg's package page).
    pub fn package_list(&self, repo: &str) -> Result<serde_json::Value> {
        let dir = self.packages_dir(repo)?;
        let pins = self.package_pins(repo).unwrap_or_default();
        let mut out = vec![];
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if !valid_name(&name) {
                    continue;
                }
                let mut versions = vec![];
                if let Ok(vd) = std::fs::read_dir(e.path()) {
                    for v in vd.flatten() {
                        if let Ok(Some(info)) = read_version(&v.path()) {
                            versions.push(info);
                        }
                    }
                }
                versions.sort_by_key(|a| std::cmp::Reverse(a.id));
                let pinned = pins.iter().filter(|p| p.package == name).count();
                out.push(serde_json::json!({
                    "package": name,
                    "versions": versions.len(),
                    "newest": versions.first().map(|v| v.version.clone()),
                    "newest_created": versions.first().map(|v| v.created.clone()),
                    "pinned": pinned,
                }));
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
        out.sort_by_key(|a| std::cmp::Reverse(a.id));
        Ok(out)
    }

    pub fn package_version(&self, repo: &str, package: &str, version: &str) -> Result<VersionInfo> {
        read_version(&self.version_dir(repo, package, version)?)?
            .ok_or_else(|| Error::NotFound(format!("no version {version} of package {package}")))
    }

    /// A version as the packages page reads it (mf-2wg): its own record, whether it is pinned,
    /// and whether it carries a signature. Old CI versions get their commit from a 40-hex version.
    pub fn package_version_view(&self, repo: &str, package: &str, version: &str) -> Result<serde_json::Value> {
        let v = self.package_version(repo, package, version)?;
        self.version_view(repo, v)
    }

    /// A package's versions, newest first, each as the page reads it (mf-2wg).
    pub fn package_versions_view(&self, repo: &str, package: &str) -> Result<serde_json::Value> {
        let versions = self.package_versions(repo, package)?;
        versions.into_iter().map(|v| self.version_view(repo, v)).collect::<Result<Vec<_>>>().map(serde_json::Value::Array)
    }

    fn version_view(&self, repo: &str, v: VersionInfo) -> Result<serde_json::Value> {
        let pinned = self.pin_of(repo, &v.package, &v.version)?.is_some();
        let signed = v.files.iter().any(|f| f.name.ends_with(".sig"));
        let commit = v.commit.clone().or_else(|| {
            (v.version.len() == 40 && v.version.bytes().all(|b| b.is_ascii_hexdigit())).then(|| v.version.clone())
        });
        let mut j = serde_json::to_value(&v).map_err(|e| Error::Internal(e.into()))?;
        j["pinned"] = serde_json::json!(pinned);
        j["signed"] = serde_json::json!(signed);
        j["commit"] = serde_json::json!(commit);
        Ok(j)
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
        self.package_upload_meta(p, repo, package, version, file, body, None, None)
    }

    /// An upload that records the CI run and commit that published it (mf-2wg), for the packages
    /// page's "by which run and commit". A token's upload names neither.
    #[allow(clippy::too_many_arguments)]
    pub fn package_upload_meta(&self, p: &Principal, repo: &str, package: &str, version: &str, file: &str, body: &mut dyn Read, run: Option<u64>, commit: Option<&str>) -> Result<FileInfo> {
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
        // Every process on the host shares version.json: hold its lock across the read and write.
        let lockf = self.packages_dir(repo)?.join(".lock");
        let info = crate::store::with_file_lock(&lockf, || Ok(self.record_upload(p, repo, &dir, package, version, file, info, tmp, run, commit)))
            .map_err(Error::Internal)??;
        let details = serde_json::json!({ "package": package, "version": version, "file": file, "size": info.size, "sha256": info.sha256 });
        self.audit(&self.repo(repo)?, p, "package_upload", details);
        Ok(info)
    }

    /// Add an uploaded file to its version's version.json, the file put in place: called with
    /// the packages' lock held.
    #[allow(clippy::too_many_arguments)]
    fn record_upload(&self, p: &Principal, repo: &str, dir: &std::path::Path, package: &str, version: &str, file: &str, info: FileInfo, tmp: tempfile::NamedTempFile, run: Option<u64>, commit: Option<&str>) -> Result<FileInfo> {
        let mut v = match read_version(dir)? {
            // A version is its creator's (mf-gah.2): no one else adds a file to it, a signed build included.
            Some(v) if v.created_by != p.actor() => {
                return Err(Error::Refused(serde_json::json!({
                    "error": format!("{package} {version} was made by {}: only it adds files to it", v.created_by)
                })));
            }
            Some(v) => v,
            // A package main's workflows publish is CI's: a token can't create a version in it, so
            // none can take a version (a commit id) before CI's run publishes it.
            // So is a release package (mf-wgx.13): only a tag makes its versions, from a signed build.
            None if p.user != crate::ci::CI_PUBLISHER && {
                let r = self.repo(repo)?;
                crate::ci::ci_packages(&r).iter().any(|c| c == package) || crate::ci::signed_publishes(&r).iter().any(|s| crate::ci::release_package(&s.package) == package)
            } => {
                return Err(Error::Refused(serde_json::json!({
                    "error": format!("{package} is published by CI from main's workflows: only CI creates its versions")
                })));
            }
            None => VersionInfo {
                package: package.into(),
                version: version.into(),
                id: self.next_package_id()?,
                created: now(),
                created_by: p.actor(),
                on_behalf_of: p.on_behalf_of(),
                run,
                commit: commit.map(str::to_string),
                files: vec![],
            },
        };
        if v.files.iter().any(|f| f.name == file) {
            return Err(Error::Refused(serde_json::json!({
                "error": format!("{package} {version} already has {file}: files never change (delete the version to publish it again)")
            })));
        }
        std::fs::create_dir_all(dir)?;
        tmp.persist(dir.join(file)).map_err(|e| Error::Internal(e.error.into()))?;
        v.files.push(info.clone());
        write_json(&dir.join("version.json"), &v)?;
        Ok(info)
    }

    /// Delete a whole version (an upload cut short, a wrong build). A pinned one stays until
    /// it's unpinned.
    pub fn package_delete(&self, p: &Principal, repo: &str, package: &str, version: &str) -> Result<serde_json::Value> {
        self.version_dir(repo, package, version)?;
        if let Some(pin) = self.pin_of(repo, package, version)? {
            return Err(Error::Refused(serde_json::json!({
                "error": format!("{package} {version} is pinned (by {}, {}): unpin it first (mf package unpin)", pin.by, pin.at),
            })));
        }
        let v = self.remove_version(repo, package, version)?;
        self.audit(&self.repo(repo)?, p, "package_delete", serde_json::json!({ "package": package, "version": version, "files": files_json(&v) }));
        Ok(serde_json::json!({ "deleted": v }))
    }

    /// Remove a version's directory, under the packages lock, and list its files for the next
    /// backup to remove from the store.
    pub(crate) fn remove_version(&self, repo: &str, package: &str, version: &str) -> Result<VersionInfo> {
        let dir = self.version_dir(repo, package, version)?;
        let _g = self.write.lock().unwrap();
        let lockf = self.packages_dir(repo)?.join(".lock");
        let v = crate::store::with_file_lock(&lockf, || {
            Ok((|| -> Result<VersionInfo> {
                let v = read_version(&dir)?.ok_or_else(|| Error::NotFound(format!("no version {version} of package {package}")))?;
                let mut rels: Vec<String> = v.files.iter().map(|f| format!("{repo}/{package}/{version}/{}", f.name)).collect();
                rels.push(format!("{repo}/{package}/{version}/version.json"));
                let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
                crate::store::gone_add(&c, &rels).map_err(Error::Internal)?;
                std::fs::remove_dir_all(&dir)?;
                Ok(v)
            })())
        })
        .map_err(Error::Internal)??;
        Ok(v)
    }

    pub fn pin_of(&self, repo: &str, package: &str, version: &str) -> Result<Option<crate::store::Pin>> {
        let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
        let pins = crate::store::pins(&c, repo).map_err(Error::Internal)?;
        Ok(pins.into_iter().find(|p| p.package == package && p.version == version))
    }

    /// Keep a version from retention, e.g. the build an installation runs (mf-gah.7).
    pub fn package_pin(&self, p: &Principal, repo: &str, package: &str, version: &str) -> Result<serde_json::Value> {
        self.package_version(repo, package, version)?;
        let pin = crate::store::Pin { repo: repo.into(), package: package.into(), version: version.into(), by: p.actor(), at: now() };
        let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
        crate::store::pin(&c, &pin).map_err(Error::Internal)?;
        self.audit(&self.repo(repo)?, p, "package_pin", serde_json::json!({ "package": package, "version": version }));
        Ok(serde_json::json!(pin))
    }

    pub fn package_unpin(&self, p: &Principal, repo: &str, package: &str, version: &str) -> Result<serde_json::Value> {
        self.version_dir(repo, package, version)?;
        let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
        if !crate::store::unpin(&c, repo, package, version).map_err(Error::Internal)? {
            return Err(Error::NotFound(format!("{package} {version} isn't pinned")));
        }
        self.audit(&self.repo(repo)?, p, "package_unpin", serde_json::json!({ "package": package, "version": version }));
        Ok(serde_json::json!({ "unpinned": { "package": package, "version": version } }))
    }

    pub fn package_pins(&self, repo: &str) -> Result<Vec<crate::store::Pin>> {
        self.repo(repo)?;
        let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
        crate::store::pins(&c, repo).map_err(Error::Internal)
    }

    /// The next package id, from mf.db's counter (mf-chb.1): never handed out twice.
    fn next_package_id(&self) -> Result<u64> {
        let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
        crate::store::next_package_id(&c, &self.root.dir).map_err(Error::Internal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packages_views_say_newest_pinned_signed_and_which_ci_run_and_commit() {
        // mf-2wg: what the package pages read: a package's newest and pinned count, a version's
        // pin and signature, and the CI run and commit that published it.
        let f = crate::testfx::fx();
        let commit = "a".repeat(40);
        let mut one = &b"one"[..];
        f.forge.package_upload_meta(&f.owner, "r", "builds", "v1", "app.tar.gz", &mut one, Some(7), Some(&commit)).unwrap();
        let mut sig = &b"sig"[..];
        f.forge.package_upload_meta(&f.owner, "r", "builds", "v1", "app.tar.gz.sig", &mut sig, Some(7), Some(&commit)).unwrap();
        let mut two = &b"two"[..];
        f.forge.package_upload(&f.owner, "r", "builds", "v2", "app.tar.gz", &mut two).unwrap();
        let list = f.forge.package_list("r").unwrap();
        assert_eq!((list[0]["package"].as_str(), list[0]["versions"].as_u64(), list[0]["newest"].as_str(), list[0]["pinned"].as_u64()), (Some("builds"), Some(2), Some("v2"), Some(0)), "{list}");
        let v = f.forge.package_version_view("r", "builds", "v1").unwrap();
        assert_eq!((v["pinned"].as_bool(), v["signed"].as_bool(), v["run"].as_u64(), v["commit"].as_str()), (Some(false), Some(true), Some(7), Some(commit.as_str())), "{v}");
        f.forge.package_pin(&f.owner, "r", "builds", "v1").unwrap();
        let v = f.forge.package_version_view("r", "builds", "v1").unwrap();
        assert_eq!(v["pinned"], true, "{v}");
        let list = f.forge.package_list("r").unwrap();
        assert_eq!(list[0]["pinned"].as_u64(), Some(1), "{list}");
        // A token's upload names no CI run; a 40-hex version is still its commit.
        let vs = f.forge.package_versions_view("r", "builds").unwrap();
        assert_eq!(vs[0]["version"], "v2", "newest first: {vs}");
        assert!(vs[0]["run"].is_null() && vs[0]["commit"].is_null(), "{vs}");
    }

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
