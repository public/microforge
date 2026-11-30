//! Backups to S3 (mf-7b2.8), for an mf that can't reach another machine by ssh
//! (mf in a wicket box): `[backup]` in mf.toml. mf runs deploy/backup.sh (the
//! same tarball as on a host, restored by deploy/restore.sh), uploads the newest
//! tarball and any package files the store lacks (their files never change),
//! and keeps the newest `keep` tarballs there. No `[backup]`: mf backs nothing up
//! itself (a host runs backup.sh from its own timer).

use crate::config::Root;
use crate::s3::{Client, S3Config};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// `[backup]` in mf.toml. Every field is required.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupConfig {
    /// How often mf serve makes one.
    pub every_hours: u64,
    /// deploy/backup.sh (shipped beside mf in a box).
    pub script: PathBuf,
    /// Where tarballs are made, on the data root's disk.
    pub dir: PathBuf,
    /// Tarballs kept in `dir`.
    pub keep_local: u32,
    /// Tarballs kept in the store.
    pub keep: usize,
    pub s3: S3Config,
}

impl BackupConfig {
    /// `[backup]`, or None when the file has none.
    pub fn load(root: &Root) -> Result<Option<BackupConfig>> {
        match crate::config::optional_section(&root.config, "backup")? {
            None => Ok(None),
            Some(v) => {
                let c: BackupConfig = v.try_into().with_context(|| format!("{}: [backup]", root.config.display()))?;
                if c.every_hours == 0 || c.keep == 0 {
                    bail!("{}: [backup] every_hours and keep must be at least 1", root.config.display());
                }
                Ok(Some(c))
            }
        }
    }
}

/// One backup: the tarball, uploaded; new package files, uploaded; old tarballs in the store, removed.
/// Returns what it did, for the log.
pub fn run_once(root: &Root, c: &BackupConfig) -> Result<String> {
    std::fs::create_dir_all(&c.dir)?;
    let out = Command::new("sh")
        .arg(&c.script)
        .env("MF_ROOT", &root.dir)
        // backup.sh snapshots mf.db with this same binary (mf db snapshot).
        .env("MF", std::env::current_exe().context("finding mf's own path")?)
        .env("MF_BACKUP_DIR", &c.dir)
        .env("MF_BACKUP_KEEP", c.keep_local.to_string())
        .env_remove("MF_BACKUP_DEST")
        .output()
        .with_context(|| format!("running {}", c.script.display()))?;
    if !out.status.success() {
        bail!("{} failed: {}", c.script.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    let tarball = newest_tarball(&c.dir)?.context("backup.sh made no tarball")?;
    let name = tarball.file_name().unwrap().to_string_lossy().to_string();
    let s3 = Client::new(c.s3.clone())?;
    s3.put_file(&s3.key(&name), &tarball)?;

    // Package files: uploaded once each (a published file never changes).
    let pk_prefix = s3.key("packages/");
    let have: std::collections::HashSet<String> = s3.list(&pk_prefix)?.into_iter().collect();
    let mut sent = 0;
    for (rel, path) in package_files(&root.dir.join("packages"))? {
        let key = format!("{pk_prefix}{rel}");
        if !have.contains(&key) {
            s3.put_file(&key, &path)?;
            sent += 1;
        }
    }

    // The newest `keep` tarballs stay in the store.
    let mut tarballs: Vec<String> = s3.list(&s3.key("mf-backup-"))?;
    tarballs.sort();
    let gone = tarballs.len().saturating_sub(c.keep);
    for k in &tarballs[..gone] {
        s3.delete(k)?;
    }
    Ok(format!("{name} uploaded; {sent} package file(s) uploaded; {gone} old tarball(s) removed from the store"))
}

/// What the store holds under the prefix: one line per tarball (newest last), then the package files in all.
pub fn list(c: &BackupConfig) -> Result<String> {
    let s3 = Client::new(c.s3.clone())?;
    let mut out = String::new();
    let mut tarballs = s3.objects(&s3.key("mf-backup-"))?;
    tarballs.sort_by(|a, b| a.key.cmp(&b.key));
    for o in &tarballs {
        out.push_str(&format!("{}  {:>12} bytes  {}\n", o.key, o.size, o.modified));
    }
    let packages = s3.objects(&s3.key("packages/"))?;
    let bytes: u64 = packages.iter().map(|o| o.size).sum();
    out.push_str(&format!(
        "{} tarball(s) in s3://{}/{}; {} package file(s), {} bytes\n",
        tarballs.len(),
        c.s3.bucket,
        c.s3.prefix,
        packages.len(),
        bytes
    ));
    Ok(out)
}

/// Download a tarball (the newest, or `name`) and every package file into `into`, for restore.sh.
pub fn fetch(c: &BackupConfig, name: Option<&str>, into: &Path) -> Result<String> {
    let s3 = Client::new(c.s3.clone())?;
    let mut tarballs: Vec<String> = s3.list(&s3.key("mf-backup-"))?;
    tarballs.sort();
    let key = match name {
        Some(n) => s3.key(n),
        None => tarballs.last().cloned().context("the store has no tarball")?,
    };
    if !tarballs.contains(&key) {
        bail!("the store has no {key}");
    }
    let file = key.rsplit('/').next().unwrap_or(&key).to_string();
    let size = s3.get_file(&key, &into.join(&file))?;
    let pk_prefix = s3.key("packages/");
    let mut n = 0;
    let mut bytes = 0;
    for k in s3.list(&pk_prefix)? {
        let rel = k.strip_prefix(&pk_prefix).unwrap_or(&k);
        if rel.split('/').any(|p| p.is_empty() || p == "." || p == "..") {
            bail!("refusing a package key outside packages/: {k}");
        }
        bytes += s3.get_file(&k, &into.join("packages").join(rel))?;
        n += 1;
    }
    Ok(format!("{} ({size} bytes) and {n} package file(s) ({bytes} bytes) in {}", into.join(&file).display(), into.display()))
}

fn newest_tarball(dir: &Path) -> Result<Option<PathBuf>> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().unwrap_or_default().to_string_lossy();
            n.starts_with("mf-backup-") && !n.ends_with(".part") && n.contains(".tar.")
        })
        .collect();
    v.sort();
    Ok(v.pop())
}

/// Every published file under MF_ROOT/packages (relative path, full path), skipping uploads in progress.
fn package_files(dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut out = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let n = e.file_name().to_string_lossy().to_string();
            // mf's own working files beside the packages: uploads in progress, locks, imported counters.
            if n.starts_with('.') || n.ends_with(".tmp") || n.ends_with(".imported") {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(rel) = p.strip_prefix(dir) {
                out.push((rel.to_string_lossy().to_string(), p));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// mf serve's schedule: one backup every `every_hours`, counted from the last
/// that succeeded (`<dir>/last-uploaded`), checked every few minutes.
pub fn spawn(root: Root, c: BackupConfig) {
    std::thread::spawn(move || {
        let stamp = c.dir.join("last-uploaded");
        loop {
            let due = std::fs::metadata(&stamp).and_then(|m| m.modified()).map_or(true, |t| {
                t.elapsed().unwrap_or_default() >= Duration::from_secs(c.every_hours * 3600)
            });
            if due {
                match run_once(&root, &c) {
                    Ok(done) => {
                        eprintln!("mf backup: {done}");
                        std::fs::write(&stamp, chrono::Utc::now().to_rfc3339()).ok();
                    }
                    Err(e) => eprintln!("mf backup: {e:#}"),
                }
            }
            std::thread::sleep(Duration::from_secs(300));
        }
    });
}
