//! Retention (mf-gah.7). Without it nothing mf writes is ever removed: CI logs, a package
//! version per merge to main, and those versions' copies in the backup store, so disk on the
//! data root and in the bucket grows without bound. `[retention]` in mf.toml has mf serve expire,
//! every few hours:
//!
//! - CI logs (`logs/<repo>/<run>-<job>.log`) last written more than `log_days` days ago;
//! - per package, every version but the newest `versions`, unless it's pinned (`mf package
//!   pin`), so the build an installation runs is never expired. Each is audited
//!   (`package_expire`, with its files' sha256), and its files go on mf.db's list for the next
//!   backup to remove from the store. A version fetched within `fetch_days` (default 30) stays
//!   too, since an image may pin it and still download it (mf-3em2), and a package named
//!   `*-release` (what a protected tag released) is never expired (mf-jmjj). A fetch of an
//!   expired version answers 410 and names the version that replaced it.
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
    /// A version fetched within this many days stays, past the newest `versions` (mf-3em2).
    #[serde(default = "default_fetch_days")]
    pub fetch_days: u64,
}

fn default_fetch_days() -> u64 {
    30
}

/// Tagged releases (`<package>-release`, ci_publish.rs) are kept for good (mf-jmjj).
fn is_release(package: &str) -> bool {
    package.ends_with("-release")
}

impl RetentionConfig {
    pub fn load(root: &crate::config::Root) -> Result<Option<RetentionConfig>> {
        match crate::config::serve::optional_section(&root.config, "retention")? {
            None => Ok(None),
            Some(v) => {
                let c: RetentionConfig = v.try_into().with_context(|| format!("{}: [retention]", root.config.display()))?;
                if c.log_days == 0 || c.versions == 0 || c.fetch_days == 0 {
                    bail!("{}: [retention] log_days, versions and fetch_days are at least 1", root.config.display());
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

/// One scheduled pass: at the confirmed time, or nothing (clock.rs).
fn pass(forge: &Forge, c: &RetentionConfig) -> Result<String> {
    match crate::clock::confirm(&forge.root) {
        Ok(now) => run_once(forge, c, now.into()),
        Err(why) => Ok(format!("nothing expired: {why}")),
    }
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
    // Clean-pass records older than the logs they belong to go with them (mf-v7q1).
    let cutoff_s = cutoff.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    if let Ok(c) = crate::store::open(&forge.root.dir)
        && let Err(e) = crate::store::clean_passes_prune(&c, cutoff_s)
    {
        eprintln!("mf retention: pruning clean-pass records: {e:#}");
    }
    // Package versions.
    let fetch_cutoff = now.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) - (c.fetch_days * 86400) as i64;
    let who = retention_principal();
    let mut expired = vec![];
    for repo in forge.packages.repos().map_err(|e| anyhow::anyhow!("{e:?}"))? {
        if forge.repo(&repo).is_err() {
            continue;
        }
        let pins = forge.package_pins(&repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        for package in forge.packages.packages(&repo).map_err(|e| anyhow::anyhow!("{e:?}"))? {
            if is_release(&package) {
                continue;
            }
            let versions = forge.package_versions(&repo, &package).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            for v in versions.iter().skip(c.versions) {
                if pins.iter().any(|p| p.package == package && p.version == v.version) {
                    continue;
                }
                let fetched = forge.package_fetched_at(&repo, &package, &v.version).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                if fetched.is_some_and(|t| t >= fetch_cutoff) {
                    continue;
                }
                let gone = forge.expire_version(&repo, &package, &v.version).map_err(|e| anyhow::anyhow!("{e:?}"))?;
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
            crate::serve_lock::as_leader(|| match pass(&forge, &c) {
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
        // Clean-pass records age out with the run's logs (mf-v7q1).
        let c = crate::store::open(d.path()).unwrap();
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs() as i64;
        crate::store::clean_pass_add(&c, "proj", "tree1", 1, "ci/test", None, "old", 1, now - 10 * 86400).unwrap();
        crate::store::clean_pass_add(&c, "proj", "tree2", 2, "ci/test", None, "new", 2, now - 86400).unwrap();
        let c = RetentionConfig { log_days: 7, versions: 2, fetch_days: 30 };
        let said = run_once(&forge, &c, SystemTime::now()).unwrap();
        assert!(said.contains("removed 1 CI log") && said.contains("expired 1 package version(s): proj/builds v2"), "{said}");
        assert!(!logs.join("1-ci_test.log").exists() && logs.join("2-ci_test.log").exists());
        assert!(!logs.join("1-ci_test.out").exists());
        let kept: i64 = crate::store::open(d.path()).unwrap().query_row("SELECT COUNT(*) FROM clean_passes WHERE test = 'new'", [], |r| r.get(0)).unwrap();
        assert_eq!(kept, 1, "an old clean pass goes with the logs, a recent one stays");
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

    fn setup(versions: &[&str], package: &str) -> (tempfile::TempDir, Forge) {
        let d = tempfile::tempdir().unwrap();
        let root = crate::config::Root::new(d.path());
        root.ensure().unwrap();
        let forge = Forge::new(root);
        forge.repo_create(&owner(), "proj").unwrap();
        for v in versions {
            forge.package_upload(&owner(), "proj", package, v, "mf", &mut format!("build {v}").as_bytes()).unwrap();
        }
        (d, forge)
    }

    #[test]
    fn a_version_fetched_within_the_window_stays_and_an_expired_one_answers_410_naming_its_replacement() {
        // mf-3em2: images pin a version and still fetch it.
        let (d, forge) = setup(&["v1", "v2", "v3", "v4"], "builds");
        // v1 was fetched just now; v2 was last fetched 40 days ago.
        forge.package_file("proj", "builds", "v1", "mf").unwrap();
        let c = crate::store::open(d.path()).unwrap();
        crate::store::fetched_mark(&c, "proj", "builds", "v2", crate::forge::tests_now_secs() - 40 * 86400).unwrap();
        let cfg = RetentionConfig { log_days: 7, versions: 2, fetch_days: 30 };
        let said = run_once(&forge, &cfg, SystemTime::now()).unwrap();
        assert!(said.contains("expired 1 package version(s): proj/builds v2"), "{said}");
        let left: Vec<_> = forge.package_versions("proj", "builds").unwrap().into_iter().map(|v| v.version).collect();
        assert_eq!(left, ["v4", "v3", "v1"]);
        // Fetching the expired version: 410, naming v4.
        match forge.package_file("proj", "builds", "v2", "mf") {
            Err(crate::base::Error::Gone(v)) => {
                assert_eq!(v["replaced_by"], "v4");
                assert!(v["error"].as_str().unwrap().contains("expired") && v["error"].as_str().unwrap().contains("v4"), "{v}");
            }
            other => panic!("expected 410, got {:?}", other.map(|_| ())),
        }
        // A version that never existed stays a plain 404.
        assert!(matches!(forge.package_file("proj", "builds", "v9", "mf"), Err(crate::base::Error::NotFound(_))));
        // Past the window, v1 goes too.
        let later = SystemTime::now() + Duration::from_secs(31 * 86400);
        assert!(run_once(&forge, &cfg, later).unwrap().contains("proj/builds v1"));
    }

    #[test]
    fn a_scheduled_pass_whose_time_is_not_confirmed_expires_nothing_and_says_why() {
        // mf-lal1: a clock weeks ahead expired package versions and nearly every CI log.
        let (d, forge) = setup(&["v1", "v2", "v3", "v4"], "builds");
        let logs = forge.root.logs_dir().join("proj");
        std::fs::create_dir_all(&logs).unwrap();
        let log = logs.join("1-ci_test.log");
        std::fs::File::create(&log).unwrap().set_modified(SystemTime::now() - Duration::from_secs(10 * 86400)).unwrap();
        let cfg = RetentionConfig { log_days: 7, versions: 2, fetch_days: 30 };
        let clock = |url: &str| std::fs::write(d.path().join("mf.toml"), format!("[clock]\nurl = \"{url}\"\n")).unwrap();
        // The server says 27 days ago: to it, this clock is ahead. Then no answer at all.
        for (url, why) in [(crate::clock::tests::time_server(200, 27 * 86400, None), "ahead of"), ("http://127.0.0.1:1".to_string(), "no answer")] {
            clock(&url);
            assert_eq!(forge.root.config, d.path().join("mf.toml"));
            let said = pass(&forge, &cfg).unwrap();
            assert!(said.starts_with("nothing expired: ") && said.contains(why), "{said}");
            assert!(log.exists());
            assert_eq!(forge.package_versions("proj", "builds").unwrap().len(), 4);
        }
        clock(&crate::clock::tests::time_server(200, 0, None));
        let said = pass(&forge, &cfg).unwrap();
        assert!(said.contains("removed 1 CI log") && said.contains("expired 2 package version(s)"), "{said}");
    }

    #[test]
    fn release_packages_keep_every_version_past_the_count_while_plain_ones_expire() {
        // mf-jmjj: tagged releases (<package>-release) never expire.
        let (_d, forge) = setup(&["1.0", "1.1", "1.2", "1.3"], "wicket-release");
        for v in ["v1", "v2", "v3", "v4"] {
            forge.package_upload(&owner(), "proj", "wicket-main", v, "mf", &mut format!("build {v}").as_bytes()).unwrap();
        }
        let cfg = RetentionConfig { log_days: 7, versions: 2, fetch_days: 30 };
        let said = run_once(&forge, &cfg, SystemTime::now()).unwrap();
        assert!(said.contains("expired 2 package version(s)") && said.contains("proj/wicket-main v1") && said.contains("proj/wicket-main v2"), "{said}");
        assert_eq!(forge.package_versions("proj", "wicket-release").unwrap().len(), 4);
        assert_eq!(forge.package_versions("proj", "wicket-main").unwrap().len(), 2);
    }
}
