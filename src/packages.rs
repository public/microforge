//! Packages: files a repo's owner publishes by version, such as signed builds
//! and release archives, for installations to download.
//!
//!   MF_ROOT/packages/<repo>/<package>/<version>/<file>
//!   MF_ROOT/packages/<repo>/<package>/<version>/version.json
//!
//! version.json says when the version was made and by whom, and each file's
//! size and sha256. `id` orders versions by when they were made. Files never
//! change once uploaded: a wrong version is deleted whole and published again.

use crate::base::{Error, Result};
use serde::{Deserialize, Serialize};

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
    /// The job of that run that began it (mf-6k3t): no other job of the run adds to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    pub files: Vec<FileInfo>,
    /// CI's publish of it hasn't put up all its files and signatures (mf-6k3t): no list shows it
    /// and it is nobody's newest, though a fetch by its version finds it. An older mf ignores this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unfinished: bool,
}

/// A package, version or file name: letters, digits, `.`, `_` and `-`, not
/// starting with `.`, at most 128 bytes. Nothing in it needs URL encoding.
pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

pub(crate) fn check(what: &str, s: &str) -> Result<()> {
    if valid_name(s) {
        Ok(())
    } else {
        Err(Error::BadRequest(format!("{what} {s:?}: letters, digits, '.', '_' or '-', not starting with '.'")))
    }
}

pub(crate) fn files_json(v: &VersionInfo) -> Vec<serde_json::Value> {
    v.files.iter().map(|f| serde_json::json!({ "file": f.name, "sha256": f.sha256 })).collect()
}

#[cfg(test)]
mod tests;
