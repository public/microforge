//! Weekly scrub of the backup and LFS stores (mf-9e8.3): once a week mf re-checks the newest
//! backup that has a signed manifest (picking the newest tarball WITH its `.manifest`, since a
//! backup uploads its tarball before the manifest), its signature, every file it lists and its
//! incremental chain's manifests and tarballs, and rebuilds a random sample of LFS objects from
//! their manifests and chunks, checking each chunk and the whole object against its oid.
//!
//! How much a scrub downloads: the manifest itself, plus every file the manifest lists — its
//! tarball, every package file in the store, and the restore kit (its kits/<backup>/ copies of RESTORE.md, restore.sh,
//! restore-beads.sh and mf.sha256, and tools/mf-<sha256>). That total is the report's `backup_bytes` (and `backup_files`),
//! so a week's backup-side egress can be read from the report; the LFS sample adds the manifests
//! and chunks of up to `LFS_SAMPLE` (8) objects. Nothing is written to disk: each file is streamed
//! from S3 into sha256, so a large store doesn't need a scratch copy on the data root's disk.
//! A scrub fails if the newest signed backup is older than `every_hours` plus
//! `STALE_MARGIN_HOURS`, so backups not running is seen too.
//!
//! A failure is recorded in mf.db (`mf backup status` and `mf lfs status` show it) and alerts the
//! owner through `notify.toml` (`MF_EVENT=scrub_failed`, the report on stdin) and `[wake] owners`.
//! `mf serve` runs it weekly, leader-only, like backups; `mf backup scrub` runs it now.

use crate::backup::{self, BackupConfig};
use crate::config::Root;
use crate::lfs::Lfs;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// How often the scheduled scrub runs.
pub const SCRUB_EVERY_HOURS: u64 = 7 * 24;
/// How many of the store's LFS objects a scrub rebuilds and checks.
pub const LFS_SAMPLE: usize = 8;
/// A signed backup older than `every_hours` plus this many hours fails the scrub: one missed
/// window, and then some, before backups not running is called out.
pub const STALE_MARGIN_HOURS: u64 = 24;
/// mf.db meta key: the last scrub's report (JSON), for `mf lfs status` / `mf backup status`.
const META_REPORT: &str = "backup-scrub";
/// mf.db meta key: when the last scrub was attempted (RFC 3339), for the weekly schedule.
const META_LAST: &str = "backup-scrub-last";

/// One thing a scrub could not verify: the backup or an LFS object, and what failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrubFailure {
    pub what: String,
    pub error: String,
}

/// One scrub's outcome: what was checked and what failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrubReport {
    /// When the scrub ran (RFC 3339 UTC).
    pub at: String,
    pub ok: bool,
    /// The newest backup's file name in the store, when one was found.
    pub newest_backup: Option<String>,
    pub backup_files: u64,
    pub backup_bytes: u64,
    /// Whether mf.toml has an [lfs] table to scrub.
    pub lfs_configured: bool,
    /// LFS objects in the store, how many were sampled and how many verified.
    pub lfs_objects: u64,
    pub lfs_sampled: u64,
    pub lfs_verified: u64,
    pub failures: Vec<ScrubFailure>,
}

impl ScrubReport {
    /// One line for a status command: clean, or every failure named.
    pub fn summary(&self) -> String {
        if self.ok {
            let backup = match &self.newest_backup {
                Some(n) => format!("newest backup {n} ({} file(s), {} bytes) verified", self.backup_files, self.backup_bytes),
                None => "no backup checked".into(),
            };
            let lfs = if self.lfs_configured {
                format!("LFS sample {}/{} verified (store has {} object(s))", self.lfs_verified, self.lfs_sampled, self.lfs_objects)
            } else {
                "no [lfs] configured".into()
            };
            format!("clean at {}: {backup}; {lfs}", self.at)
        } else {
            let listed: Vec<String> = self.failures.iter().map(|f| format!("{}: {}", f.what, f.error)).collect();
            format!("FAILED at {} ({} failure(s)): {}", self.at, self.failures.len(), listed.join("; "))
        }
    }

    /// The report a person or alert reads: what was checked and each failure in full.
    pub fn text(&self) -> String {
        let mut out = format!("scrub at {}: {}\n", self.at, if self.ok { "clean" } else { "FAILED" });
        match &self.newest_backup {
            Some(n) => out.push_str(&format!("  newest backup {n}: {} file(s), {} bytes\n", self.backup_files, self.backup_bytes)),
            None => out.push_str("  newest backup: none found\n"),
        }
        if self.lfs_configured {
            out.push_str(&format!(
                "  LFS sample: {} of {} object(s) verified (store has {} object(s))\n",
                self.lfs_verified, self.lfs_sampled, self.lfs_objects
            ));
        } else {
            out.push_str("  LFS: not configured ([lfs] absent)\n");
        }
        if !self.failures.is_empty() {
            out.push_str("  failures:\n");
            for f in &self.failures {
                out.push_str(&format!("    {}: {}\n", f.what, f.error));
            }
        }
        out
    }
}

/// What `mf backup status` says: the backup schedule and store, the last upload stamp, and the last
/// scrub's report (also in `mf lfs status`).
#[derive(Debug, Clone, Serialize)]
pub struct BackupStatus {
    pub every_hours: u64,
    /// `[backup] at` (UTC HH:MM), when the daily time is set (mf-g6fs).
    pub at: Option<String>,
    /// When the next backup is due (RFC 3339); now when one is due already.
    pub next_due: Option<String>,
    pub keep: usize,
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
    pub last_uploaded: Option<String>,
    /// Warnings from the last backup's CI log pass (unsafe/unreadable logs skipped, a stopped
    /// pass, or a refused mass deletion); none when the last log pass was clean.
    pub last_log_warnings: Option<String>,
    pub last_scrub_at: Option<String>,
    pub last_scrub: Option<ScrubReport>,
}

impl BackupStatus {
    pub fn text(&self) -> String {
        let mut out = match &self.at {
            Some(at) => format!(
                "backups: daily at {at} UTC to s3://{}/{} (prefix {:?}), keeping {}\n",
                self.bucket, self.prefix.trim_end_matches('/'), self.prefix, self.keep
            ),
            None => format!(
                "backups: every {}h to s3://{}/{} (prefix {:?}), keeping {}\n",
                self.every_hours, self.bucket, self.prefix.trim_end_matches('/'), self.prefix, self.keep
            ),
        };
        out.push_str(&format!("endpoint: {}\n", self.endpoint));
        match &self.last_uploaded {
            Some(t) => out.push_str(&format!("last uploaded: {t}\n")),
            None => out.push_str("last uploaded: never\n"),
        }
        if let Some(t) = &self.next_due {
            out.push_str(&format!("next backup due: {t}\n"));
        }
        if let Some(w) = &self.last_log_warnings {
            out.push_str(&format!("last backup CI log warning(s): {w}\n"));
        }
        match &self.last_scrub {
            Some(r) => out.push_str(&format!("last scrub: {}\n", r.summary())),
            None => out.push_str("last scrub: never\n"),
        }
        out
    }
}

/// The last scrub report recorded in mf.db, if any.
pub fn stored(c: &rusqlite::Connection) -> Result<Option<ScrubReport>> {
    match crate::store::meta_get(c, META_REPORT)? {
        None => Ok(None),
        Some(s) => Ok(Some(serde_json::from_str(&s).with_context(|| format!("parsing mf.db meta {META_REPORT}"))?)),
    }
}

/// Whether the weekly scrub is due at `now`: never run, or `SCRUB_EVERY_HOURS` since the last
/// attempt (a failed scrub counts as attempted, so it alerts weekly rather than every five minutes).
pub fn due(root: &Root, now: chrono::DateTime<chrono::Utc>) -> Result<bool> {
    let c = crate::store::open(&root.dir)?;
    let Some(last) = crate::store::meta_get(&c, META_LAST)? else { return Ok(true) };
    let Ok(t) = chrono::DateTime::parse_from_rfc3339(last.trim()) else { return Ok(true) };
    Ok(now.signed_duration_since(t.with_timezone(&chrono::Utc)) >= chrono::Duration::hours(SCRUB_EVERY_HOURS as i64))
}

/// The timestamp a backup's name carries (`mf-backup-YYYYMMDDTHHMMSSZ.tar...`), if it parses.
fn backup_time(name: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let file = name.rsplit('/').next()?;
    let stamp = file.strip_prefix("mf-backup-")?.get(..16)?;
    chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%SZ").ok().map(|t| t.and_utc())
}

/// The newest tarball under the prefix that already has a `.manifest` beside it; a tarball that a
/// backup has uploaded but not yet signed is skipped. Fails if there is none, or if the newest
/// signed one is older than `c.every_hours` plus `STALE_MARGIN_HOURS` at `now`.
fn newest_signed_backup(s3: &crate::s3::Client, c: &BackupConfig, now: chrono::DateTime<chrono::Utc>) -> Result<String> {
    let all = s3.list(&s3.key("mf-backup-"))?;
    let signed: std::collections::HashSet<String> = all
        .iter()
        .filter_map(|k| k.strip_suffix(".manifest").map(str::to_string))
        .filter(|k| backup::is_tarball_key(k))
        .collect();
    let mut tarballs: Vec<String> = all.into_iter().filter(|k| backup::is_tarball_key(k)).collect();
    tarballs.sort();
    let name = tarballs.into_iter().rev().find(|k| signed.contains(k)).context("the store has no tarball with a signed manifest to check")?;
    if let Some(t) = backup_time(&name) {
        let max = chrono::Duration::hours((c.every_hours + STALE_MARGIN_HOURS) as i64);
        if now.signed_duration_since(t) > max {
            anyhow::bail!(
                "newest signed backup {name} is from {} (older than every_hours {}h plus {}h margin)",
                t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                c.every_hours,
                STALE_MARGIN_HOURS
            );
        }
    }
    Ok(name)
}

/// One scrub's checks: the newest signed backup's manifest, signature and every listed file, and
/// an LFS sample rebuilt from manifests and chunks. Every error is collected in the report, so
/// one altered tarball and one altered chunk are both reported and alerted in the same pass.
pub fn once(root: &Root, c: &BackupConfig) -> Result<ScrubReport> {
    once_at(root, c, chrono::Utc::now())
}

fn once_at(root: &Root, c: &BackupConfig, now: chrono::DateTime<chrono::Utc>) -> Result<ScrubReport> {
    let at = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut report = ScrubReport {
        at,
        ok: false,
        newest_backup: None,
        backup_files: 0,
        backup_bytes: 0,
        lfs_configured: false,
        lfs_objects: 0,
        lfs_sampled: 0,
        lfs_verified: 0,
        failures: vec![],
    };

    // The newest signed backup: its manifest and every listed file are streamed from S3 into
    // sha256, nothing written to disk.
    match crate::s3::Client::shared(c.s3.clone()) {
        Err(e) => report.failures.push(ScrubFailure { what: "backup store".into(), error: format!("{e:#}") }),
        Ok(s3) => match newest_signed_backup(&s3, c, now) {
            Err(e) => report.failures.push(ScrubFailure { what: "backup store".into(), error: format!("{e:#}") }),
            Ok(name) => {
                report.newest_backup = Some(name.clone());
                match backup::verify_for_scrub(c, &s3, &name) {
                    Ok(f) => {
                        report.backup_files = f.files;
                        report.backup_bytes = f.bytes;
                    }
                    Err(e) => report.failures.push(ScrubFailure { what: format!("backup {name}"), error: format!("{e:#}") }),
                }
            }
        },
    }

    // A random sample of LFS objects, rebuilt from their manifests and chunks and checked against
    // their oids. Without [lfs] there is no LFS store to scrub.
    match Lfs::for_root(root) {
        Ok(None) => {}
        Ok(Some(lfs)) => {
            report.lfs_configured = true;
            match lfs.scrub(LFS_SAMPLE) {
                Ok(s) => {
                    report.lfs_objects = s.objects;
                    report.lfs_sampled = s.sampled;
                    report.lfs_verified = s.verified;
                    for f in s.failures {
                        report.failures.push(ScrubFailure { what: format!("lfs {}", f.oid), error: f.error });
                    }
                }
                Err(e) => report.failures.push(ScrubFailure { what: "lfs store".into(), error: format!("{e:#}") }),
            }
        }
        Err(e) => report.failures.push(ScrubFailure { what: "lfs config".into(), error: format!("{e}") }),
    }

    report.ok = report.failures.is_empty();
    Ok(report)
}

/// Alert the owner of a failed scrub through notify.toml (waited for, so a command that exits at
/// once still delivers it) and [wake] owners.
fn alert(root: &Root, report: &ScrubReport) {
    let text = report.text();
    crate::notify::send_wait(
        root,
        crate::notify::Event {
            kind: "scrub_failed",
            repo: "",
            git_ref: "",
            issue: None,
            message: text.clone(),
        },
    );
    crate::wake::tell_owner(
        root,
        "scrub_failed",
        serde_json::json!({
            "kind": "scrub_failed",
            "at": report.at,
            "summary": report.summary(),
            "failures": report.failures,
            "text": text,
        }),
    );
}

/// Run one scrub, record its report and the attempt time in mf.db, and alert the owner when it
/// failed. Always returns the report (a failure of the checks is in it, not an error).
pub fn attempt(root: &Root, c: &BackupConfig) -> ScrubReport {
    let report = match once(root, c) {
        Ok(r) => r,
        Err(e) => ScrubReport {
            at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            ok: false,
            newest_backup: None,
            backup_files: 0,
            backup_bytes: 0,
            lfs_configured: false,
            lfs_objects: 0,
            lfs_sampled: 0,
            lfs_verified: 0,
            failures: vec![ScrubFailure { what: "scrub".into(), error: format!("{e:#}") }],
        },
    };
    let saved = (|| -> Result<()> {
        let db = crate::store::open(&root.dir)?;
        crate::store::meta_set(&db, META_REPORT, Some(&serde_json::to_string(&report)?))?;
        crate::store::meta_set(&db, META_LAST, Some(&report.at))?;
        Ok(())
    })();
    if let Err(e) = saved {
        eprintln!("mf scrub: saving the report to mf.db: {e:#}");
    }
    if !report.ok {
        alert(root, &report);
    }
    eprintln!("mf scrub: {}", report.summary());
    report
}

/// Run a scrub at `now` only if one is due (the weekly schedule's step, testable without waiting).
pub fn if_due(root: &Root, c: &BackupConfig, now: chrono::DateTime<chrono::Utc>) -> Result<Option<ScrubReport>> {
    if !due(root, now)? {
        return Ok(None);
    }
    Ok(Some(attempt(root, c)))
}

/// mf serve's weekly scrub: leader-only, checked every few minutes like backups and maintenance.
pub fn spawn(root: Root, c: BackupConfig) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(300));
        crate::serve_lock::as_leader(|| match if_due(&root, &c, chrono::Utc::now()) {
            Ok(Some(_)) => {}
            Ok(None) => {}
            Err(e) => eprintln!("mf scrub: reading the schedule: {e:#}"),
        });
    });
}

/// `mf backup status`: the backup store's schedule and last upload, and the last scrub report.
pub fn status(root: &Root, c: &BackupConfig) -> Result<BackupStatus> {
    let db = crate::store::open(&root.dir)?;
    let last_uploaded = std::fs::read_to_string(c.dir.join("last-uploaded")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let last_log_warnings = std::fs::read_to_string(c.dir.join(".backup-logs-status")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let last = last_uploaded.as_deref().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| t.with_timezone(&chrono::Utc));
    let next_due = Some(crate::backup::next_due(c, last, chrono::Utc::now()).to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    Ok(BackupStatus {
        every_hours: c.every_hours,
        at: c.at.clone(),
        next_due,
        keep: c.keep,
        endpoint: c.s3.endpoint.clone(),
        bucket: c.s3.bucket.clone(),
        prefix: c.s3.prefix.clone(),
        last_uploaded,
        last_log_warnings,
        last_scrub_at: crate::store::meta_get(&db, META_LAST)?.map(|s| s.trim().to_string()),
        last_scrub: stored(&db)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::KeyPair;
    use sha2::{Digest, Sha256};
    use std::path::PathBuf;

    fn sha256_hex(b: &[u8]) -> String {
        hex::encode(Sha256::digest(b))
    }

    struct Fixture {
        _d: tempfile::TempDir,
        root: Root,
        c: BackupConfig,
        s3: crate::testfx::FakeS3,
        backup_name: String,
        lfs_oid: String,
        chunk_key: String,
        notify_out: PathBuf,
    }

    fn fixture() -> Fixture {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let s3 = crate::testfx::fake_s3();
        let secret = d.path().join("secret");
        std::fs::write(&secret, "s\n").unwrap();
        let key_path = d.path().join("backup-key.pem");
        let keypair = crate::release::keygen(&key_path).unwrap();
        let public_path = d.path().join("backup-signing.pub");
        std::fs::write(&public_path, crate::backup::public_key_pem(keypair.public_key().as_ref()).unwrap()).unwrap();
        std::fs::write(
            &root.config,
            format!(
                "[lfs]\ncache_gb = 1\nmax_object_mb = 8\n[lfs.s3]\nendpoint = \"{}\"\nbucket = \"b\"\nregion = \"r\"\nprefix = \"lf/\"\naccess_key_id = \"k\"\nsecret_file = \"{}\"\n",
                s3.url,
                secret.display()
            ),
        )
        .unwrap();
        let c = BackupConfig {
            every_hours: 24,
            at: None,
            script: PathBuf::from("/unused"),
            dir: root.dir.join("backups"),
            keep_local: 1,
            keep: 2,
            signing_key_file: Some(key_path),
            signing_public_key_file: Some(public_path),
            s3: crate::s3::S3Config {
                endpoint: s3.url.clone(),
                bucket: "b".into(),
                region: "r".into(),
                prefix: "mf/".into(),
                access_key_id: "k".into(),
                secret_file: secret,
                ca_file: None,
            },
        };

        // The newest backup in the store: a tarball and the manifest listing (and signing) it.
        let backup_name = format!("mf-backup-{}.tar.gz", chrono::Utc::now().format("%Y%m%dT%H%M%SZ"));
        let tarball = b"a backup tarball for the scrub to re-check".to_vec();
        let key = format!("mf/{backup_name}");
        s3.objects.lock().unwrap().insert(key.clone(), tarball.clone());
        let manifest = backup::Manifest {
            v: 1,
            kind: "mf-backup-manifest".into(),
            backup: backup_name.clone(),
            created: "2026-12-16T00:00:00Z".into(),
            base: None,
            files: vec![backup::ManifestFile { key, size: tarball.len() as u64, sha256: sha256_hex(&tarball) }],
        };
        let text = backup::sign_manifest(&keypair, &manifest).unwrap();
        s3.objects.lock().unwrap().insert(format!("mf/{backup_name}.manifest"), text.into_bytes());

        // One LFS object in the store, in its chunk form: manifest and raw chunk.
        let body = b"an LFS object for the weekly scrub to rebuild and check\n".repeat(20);
        let lfs_oid = sha256_hex(&body);
        let chunk_key = format!("lf/lfs/chunks/{}/{}/{}", &lfs_oid[..2], &lfs_oid[2..4], lfs_oid);
        s3.objects.lock().unwrap().insert(chunk_key.clone(), body.clone());
        let m = crate::lfs::Manifest {
            oid: lfs_oid.clone(),
            size: body.len() as u64,
            chunks: vec![crate::lfs::Chunk { hash: lfs_oid.clone(), size: body.len() as u64, zstd: false }],
            inline: None,
        };
        s3.objects.lock().unwrap().insert(format!("lf/lfs/manifests/{lfs_oid}"), serde_json::to_vec(&m).unwrap());

        // notify.toml records each alert in a file, so the test can read it after the scrub returns.
        let notify_out = d.path().join("notify.out");
        let notify_script = d.path().join("notify.sh");
        std::fs::write(&notify_script, "#!/bin/sh\nprintf '[%s]\\n' \"$MF_EVENT\" >> \"$1\"\ncat >> \"$1\"\n").unwrap();
        std::fs::write(
            root.dir.join("notify.toml"),
            format!("command = [\"sh\", {:?}, {:?}]\n", notify_script.to_str().unwrap(), notify_out.to_str().unwrap()),
        )
        .unwrap();
        Fixture { _d: d, root, c, s3, backup_name, lfs_oid, chunk_key, notify_out }
    }

    #[test]
    fn a_clean_store_scrubs_clean_and_shows_in_lfs_and_backup_status() {
        let f = fixture();
        let now = chrono::Utc::now();
        assert!(due(&f.root, now).unwrap(), "never scrubbed: due");
        let r = if_due(&f.root, &f.c, now).unwrap().expect("due on a fresh root");
        assert!(r.ok, "{}", r.text());
        assert_eq!(r.newest_backup.as_deref(), Some(format!("mf/{}", f.backup_name).as_str()));
        assert_eq!(r.backup_files, 1);
        assert!(r.backup_bytes > 0);
        assert_eq!((r.lfs_objects, r.lfs_sampled, r.lfs_verified), (1, 1, 1));
        assert!(r.text().contains("clean"), "{}", r.text());
        assert!(!f.notify_out.exists(), "no alert for a clean scrub");
        let left: Vec<_> = std::fs::read_dir(&f.c.dir).map(|rd| rd.flatten().map(|e| e.file_name()).collect()).unwrap_or_default();
        assert!(left.is_empty(), "the downloaded copy was removed: {left:?}");

        // The schedule: just run, not due; a week on, due.
        assert!(!due(&f.root, now).unwrap(), "just scrubbed: not due");
        assert!(due(&f.root, now + chrono::Duration::hours(SCRUB_EVERY_HOURS as i64 + 1)).unwrap(), "a week on: due");

        let st = status(&f.root, &f.c).unwrap();
        let t = st.text();
        assert!(t.contains("last uploaded: never") && t.contains("last scrub: clean at") && t.contains(&f.backup_name), "{t}");
        assert!(t.contains("backups: every 24h to s3://b/mf ") && t.contains("next backup due: "), "{t}");
        // With a daily time, the schedule line names it and the next one is at that time.
        let mut daily = f.c.clone();
        daily.at = Some("22:00".into());
        let t = status(&f.root, &daily).unwrap().text();
        assert!(t.contains("backups: daily at 22:00 UTC to s3://b/mf ") && t.contains("next backup due: "), "{t}");
        let lfs = crate::lfs::status_pass(&f.root).unwrap().unwrap();
        assert!(lfs.last_scrub.as_ref().is_some_and(|r| r.ok));
        let lt = lfs.text();
        assert!(lt.contains("last scrub: clean at") && lt.contains(&f.backup_name) && lt.contains("1/1"), "{lt}");
    }

    #[test]
    fn a_scrub_reports_an_altered_tarball_and_an_altered_chunk_and_alerts_the_owner() {
        let f = fixture();
        let now = chrono::Utc::now();
        // Altered in the store: the tarball bytes and the LFS chunk.
        {
            let mut o = f.s3.objects.lock().unwrap();
            o.get_mut(&format!("mf/{}", f.backup_name)).unwrap().push(b'x');
            let chunk = o.get_mut(&f.chunk_key).unwrap();
            chunk[0] ^= 0xff;
        }
        let r = attempt(&f.root, &f.c);
        assert!(!r.ok, "both alterations fail the scrub");
        assert_eq!(r.failures.len(), 2, "{}", r.text());
        let text = r.text();
        let backup_fail = r.failures.iter().find(|x| x.what.starts_with("backup ")).unwrap_or_else(|| panic!("{text}"));
        assert!(backup_fail.what.contains(&f.backup_name) && backup_fail.error.contains(&format!("mf/{}", f.backup_name)) && backup_fail.error.contains("sha256"), "{text}");
        let lfs_fail = r.failures.iter().find(|x| x.what == format!("lfs {}", f.lfs_oid)).unwrap_or_else(|| panic!("{text}"));
        assert!(lfs_fail.error.contains(&f.lfs_oid) && lfs_fail.error.contains("sha256"), "{text}");
        assert_eq!((r.lfs_sampled, r.lfs_verified), (1, 0), "{text}");

        // notify.toml heard about both, with the event name and the failures in its message.
        let heard = std::fs::read_to_string(&f.notify_out).unwrap_or_default();
        assert!(heard.contains("[scrub_failed]"), "{heard:?}");
        assert!(heard.contains(&f.backup_name) && heard.contains(&f.lfs_oid) && heard.contains("sha256"), "{heard}");

        // The failure is in mf backup status and mf lfs status.
        let bt = status(&f.root, &f.c).unwrap().text();
        assert!(bt.contains("last scrub: FAILED") && bt.contains(&f.backup_name) && bt.contains(&f.lfs_oid), "{bt}");
        let lt = crate::lfs::status_pass(&f.root).unwrap().unwrap().text();
        assert!(lt.contains("last scrub: FAILED") && lt.contains(&f.backup_name) && lt.contains(&f.lfs_oid), "{lt}");
        // The failed attempt still counts as this week's, so it alerts weekly and not every five minutes.
        assert!(!due(&f.root, chrono::Utc::now()).unwrap());
        assert!(due(&f.root, now + chrono::Duration::hours(SCRUB_EVERY_HOURS as i64 + 1)).unwrap());
    }

    #[test]
    fn a_newest_tarball_without_a_manifest_yet_skips_to_the_signed_one_and_scrubs_clean() {
        // mf-9e8.3 review: a backup uploads its tarball first and its .manifest last; a scrub in
        // that window picks the newest tarball that already has a manifest, not the unfinished one.
        let f = fixture();
        let newer = "mf/mf-backup-20991231T235959Z.tar.gz".to_string();
        f.s3.objects.lock().unwrap().insert(newer, b"uploaded, manifest not yet".to_vec());
        let r = once_at(&f.root, &f.c, chrono::Utc::now()).unwrap();
        assert!(r.ok, "{}", r.text());
        assert_eq!(r.newest_backup.as_deref(), Some(format!("mf/{}", f.backup_name).as_str()));
        assert_eq!(r.backup_files, 1);
        assert!(!f.notify_out.exists(), "no false alert while a backup is in flight");
        // Once the older signed backup is stale, the scrub fails instead of staying quiet.
        let mut o = f.s3.objects.lock().unwrap();
        let old_name = "mf-backup-20200101T000000Z.tar.gz";
        let tarball = o.remove(&format!("mf/{}", f.backup_name)).unwrap();
        let manifest = o.remove(&format!("mf/{}.manifest", f.backup_name)).unwrap();
        o.insert(format!("mf/{old_name}"), tarball);
        o.insert(format!("mf/{old_name}.manifest"), manifest);
        drop(o);
        let r = once_at(&f.root, &f.c, chrono::Utc::now()).unwrap();
        assert!(!r.ok, "stale signed backup fails the scrub: {}", r.text());
        assert!(r.failures.iter().any(|x| x.error.contains("older than every_hours") && x.error.contains(old_name)), "{}", r.text());
    }

    #[test]
    fn lfs_scrub_handles_an_empty_store_and_a_manifest_listing_over_one_s3_page() {
        // mf-9e8.3 review: an empty LFS store scrubs clean, and listing follows pages when the
        // store's manifests exceed one S3 list response (1000 keys here).
        let f = fixture();
        f.s3.objects.lock().unwrap().retain(|k, _| !k.starts_with("lf/lfs/"));
        let r = once(&f.root, &f.c).unwrap();
        assert!(r.ok, "{}", r.text());
        assert!(r.lfs_configured);
        assert_eq!((r.lfs_objects, r.lfs_sampled, r.lfs_verified), (0, 0, 0), "{}", r.text());
        assert!(!f.notify_out.exists());

        use base64::Engine;
        {
            let mut o = f.s3.objects.lock().unwrap();
            for i in 0..1001u32 {
                let body = format!("an inline LFS object {i}\n").into_bytes();
                let oid = sha256_hex(&body);
                let m = crate::lfs::Manifest {
                    oid: oid.clone(),
                    size: body.len() as u64,
                    chunks: vec![],
                    inline: Some(crate::lfs::Inline { bytes: base64::engine::general_purpose::STANDARD.encode(&body), zstd: false }),
                };
                o.insert(format!("lf/lfs/manifests/{oid}"), serde_json::to_vec(&m).unwrap());
            }
        }
        let r = once(&f.root, &f.c).unwrap();
        assert!(r.ok, "{}", r.text());
        assert_eq!(r.lfs_objects, 1001, "every page of the manifests listing is counted");
        assert_eq!((r.lfs_sampled, r.lfs_verified), (LFS_SAMPLE as u64, LFS_SAMPLE as u64), "{}", r.text());
        assert!(!f.notify_out.exists());
    }
}
