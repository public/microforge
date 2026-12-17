//! Retention (mf-gah.7). Without it nothing mf writes is ever removed: CI logs, a package
//! version per merge to main, and those versions' copies in the backup store, so disk on the
//! data root and in the bucket grows without bound. `[retention]` in mf.toml has mf serve expire,
//! every few hours:
//!
//! - CI logs (`logs/<repo>/<run>-<job>.log`) last written more than `log_days` days ago;
//! - per package, every version but the newest `versions`, unless it's pinned (`mf package
//!   pin`), so the build an installation runs is never expired. Each is audited
//!   (`package_expire`, with its files' sha256), and its files go on mf.db's list for the next
//!   backup to remove from the store.
//!
//! Without the table, mf expires nothing and says so at start.

use crate::config::{Principal, Role};
use crate::forge::Forge;
use anyhow::{Context, Result, bail};
use std::time::{Duration, SystemTime};

/// `[retention]` in mf.toml. Every field is required.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetentionConfig {
    /// CI logs last written longer ago than this go.
    pub log_days: u64,
    /// The newest this many versions of each package stay (pinned ones stay as well).
    pub versions: usize,
}

impl RetentionConfig {
    pub fn load(root: &crate::config::Root) -> Result<Option<RetentionConfig>> {
        match crate::config::serve::optional_section(&root.config, "retention")? {
            None => Ok(None),
            Some(v) => {
                let c: RetentionConfig = v.try_into().with_context(|| format!("{}: [retention]", root.config.display()))?;
                if c.log_days == 0 || c.versions == 0 {
                    bail!("{}: [retention] log_days and versions are at least 1", root.config.display());
                }
                Ok(Some(c))
            }
        }
    }
}

/// Who expiry's audit lines name.
fn retention_principal() -> Principal {
    Principal { user: "mf".into(), role: Role::Owner, agent: Some("retention".into()), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false }
}

fn dirs(d: &std::path::Path) -> Vec<(String, std::path::PathBuf)> {
    let mut v: Vec<_> = std::fs::read_dir(d)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
        .filter(|(n, _)| crate::packages::valid_name(n))
        .collect();
    v.sort();
    v
}

/// Expire once, at `now`: what went, for the log.
pub fn run_once(forge: &Forge, c: &RetentionConfig, now: SystemTime) -> Result<String> {
    // Logs.
    let cutoff = now - Duration::from_secs(c.log_days * 86400);
    let mut logs = 0;
    for (_, d) in dirs(&forge.root.logs_dir()) {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("");
            // A job's log, and what it kept from $MF_OUT beside it (mf-pvx.1).
            let (log, out) = (p.is_file() && ext == "log", p.is_dir() && ext == "out");
            if !(log || out) || !e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < cutoff) {
                continue;
            }
            if out {
                std::fs::remove_dir_all(&p).with_context(|| format!("removing {}", p.display()))?;
            } else {
                std::fs::remove_file(&p).with_context(|| format!("removing {}", p.display()))?;
                logs += 1;
            }
        }
    }
    // Package versions.
    let who = retention_principal();
    let mut expired = vec![];
    for repo in forge.packages.repos().map_err(|e| anyhow::anyhow!("{e:?}"))? {
        if forge.repo(&repo).is_err() {
            continue;
        }
        let pins = forge.package_pins(&repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        for package in forge.packages.packages(&repo).map_err(|e| anyhow::anyhow!("{e:?}"))? {
            let versions = forge.package_versions(&repo, &package).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            for v in versions.iter().skip(c.versions) {
                if pins.iter().any(|p| p.package == package && p.version == v.version) {
                    continue;
                }
                let gone = forge.remove_version(&repo, &package, &v.version).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                forge.audit(
                    &forge.repo(&repo).map_err(|e| anyhow::anyhow!("{e:?}"))?,
                    &who,
                    "package_expire",
                    serde_json::json!({ "package": package, "version": v.version, "files": crate::packages::files_json(&gone) }),
                );
                expired.push(format!("{repo}/{package} {}", v.version));
            }
        }
    }
    let mut s = format!("removed {logs} CI log(s) older than {} day(s); expired {} package version(s)", c.log_days, expired.len());
    if !expired.is_empty() {
        s.push_str(&format!(": {}", expired.join(", ")));
    }
    Ok(s)
}

/// mf serve's retention loop: an hour after start (time to pin what a new server would expire), then every six hours.
pub fn spawn(forge: std::sync::Arc<Forge>, c: RetentionConfig) {
    std::thread::spawn(move || {
        let mut wait = Duration::from_secs(3600);
        loop {
            std::thread::sleep(wait);
            crate::serve_lock::as_leader(|| match run_once(&forge, &c, SystemTime::now()) {
                Ok(s) => eprintln!("mf retention: {s}"),
                Err(e) => eprintln!("mf retention: {e:#}"),
            });
            wait = Duration::from_secs(6 * 3600);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner() -> Principal {
        Principal { user: "alex".into(), role: Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false }
    }

    #[test]
    fn old_logs_and_versions_past_the_newest_go_and_pinned_ones_stay() {
        let d = tempfile::tempdir().unwrap();
        let root = crate::config::Root::new(d.path());
        root.ensure().unwrap();
        let forge = Forge::new(root);
        forge.repo_create(&owner(), "proj").unwrap();
        for v in ["v1", "v2", "v3", "v4"] {
            forge.package_upload(&owner(), "proj", "builds", v, "mf", &mut format!("build {v}").as_bytes()).unwrap();
        }
        forge.package_pin(&owner(), "proj", "builds", "v1").unwrap();
        // A pinned version isn't deleted by hand either, until it's unpinned.
        assert!(matches!(forge.package_delete(&owner(), "proj", "builds", "v1"), Err(crate::base::Error::Refused(_))));
        let logs = forge.root.logs_dir().join("proj");
        std::fs::create_dir_all(&logs).unwrap();
        for (n, age_days) in [("1-ci_test.log", 10), ("2-ci_test.log", 1)] {
            let f = std::fs::File::create(logs.join(n)).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(age_days * 86400)).unwrap();
        }
        // An old job's $MF_OUT goes with its log.
        std::fs::create_dir_all(logs.join("1-ci_test.out/x")).unwrap();
        std::fs::File::open(logs.join("1-ci_test.out")).unwrap().set_modified(SystemTime::now() - Duration::from_secs(10 * 86400)).unwrap();
        let c = RetentionConfig { log_days: 7, versions: 2 };
        let said = run_once(&forge, &c, SystemTime::now()).unwrap();
        assert!(said.contains("removed 1 CI log") && said.contains("expired 1 package version(s): proj/builds v2"), "{said}");
        assert!(!logs.join("1-ci_test.log").exists() && logs.join("2-ci_test.log").exists());
        assert!(!logs.join("1-ci_test.out").exists());
        let left: Vec<_> = forge.package_versions("proj", "builds").unwrap().into_iter().map(|v| v.version).collect();
        assert_eq!(left, ["v4", "v3", "v1"]);
        // Its files are listed for the backup to remove from the store, and the expiry is audited.
        let gone = crate::store::gone(&crate::store::open(d.path()).unwrap()).unwrap();
        assert_eq!(gone, ["proj/builds/v2/mf", "proj/builds/v2/version.json"]);
        let audit = forge.audit_show("proj").map_err(|e| format!("{e:?}")).unwrap().to_string();
        assert!(audit.contains("\"package_expire\"") && audit.contains("\"version\":\"v2\"") && audit.contains("\"sha256\""), "{audit}");
        // Once more: nothing else goes.
        assert!(run_once(&forge, &c, SystemTime::now()).unwrap().contains("expired 0"));
        // Unpinned, v1 is past the newest two and goes next time.
        forge.package_unpin(&owner(), "proj", "builds", "v1").unwrap();
        assert!(run_once(&forge, &c, SystemTime::now()).unwrap().contains("proj/builds v1"));
    }
}
