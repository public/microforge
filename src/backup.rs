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
    let mut have: std::collections::HashSet<String> = s3.list(&pk_prefix)?.into_iter().collect();
    // Files of versions deleted or expired since (mf-gah.7) leave the store first: only those
    // mf.db lists, so a data root that lost its packages never empties the store's copies. One
    // published again since under the same name is uploaded afresh below.
    let db = crate::store::open(&root.dir)?;
    let mut removed = 0;
    for rel in crate::store::gone(&db)? {
        let key = format!("{pk_prefix}{rel}");
        if have.remove(&key) {
            s3.delete(&key)?;
            removed += 1;
        }
        crate::store::gone_done(&db, &rel)?;
    }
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
    Ok(format!("{name} uploaded; {sent} package file(s) uploaded, {removed} removed; {gone} old tarball(s) removed from the store"))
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
                crate::serve_lock::as_leader(|| match run_once(&root, &c) {
                    Ok(done) => {
                        eprintln!("mf backup: {done}");
                        std::fs::write(&stamp, chrono::Utc::now().to_rfc3339()).ok();
                    }
                    Err(e) => eprintln!("mf backup: {e:#}"),
                });
            }
            std::thread::sleep(Duration::from_secs(300));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    /// Just enough of S3 (path style) for a backup: list, put, get, delete. Signatures go unchecked.
    fn fake_s3() -> (String, Arc<Mutex<BTreeMap<String, Vec<u8>>>>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        let objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::default();
        let o = objects.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let url = req.url().to_string();
                let (path, query) = url.split_once('?').unwrap_or((&url, ""));
                let key = path.trim_start_matches('/').split_once('/').map(|(_, k)| crate::server::percent_decode(k)).unwrap_or_default();
                let mut m = o.lock().unwrap();
                let resp = match req.method() {
                    tiny_http::Method::Get if query.contains("list-type=2") => {
                        let prefix = query.split('&').find_map(|kv| kv.strip_prefix("prefix=")).map(crate::server::percent_decode).unwrap_or_default();
                        let items: String = m.iter().filter(|(k, _)| k.starts_with(&prefix)).map(|(k, v)| format!("<Contents><Key>{k}</Key><Size>{}</Size></Contents>", v.len())).collect();
                        tiny_http::Response::from_string(format!("<ListBucketResult><IsTruncated>false</IsTruncated>{items}</ListBucketResult>"))
                    }
                    tiny_http::Method::Get => match m.get(&key) {
                        Some(v) => tiny_http::Response::from_data(v.clone()).with_status_code(200),
                        None => tiny_http::Response::from_string("").with_status_code(404),
                    },
                    tiny_http::Method::Put => {
                        let mut b = vec![];
                        req.as_reader().read_to_end(&mut b).unwrap();
                        m.insert(key, b);
                        tiny_http::Response::from_string("")
                    }
                    tiny_http::Method::Delete => {
                        m.remove(&key);
                        tiny_http::Response::from_string("").with_status_code(204)
                    }
                    _ => tiny_http::Response::from_string("").with_status_code(400),
                };
                drop(m);
                let _ = req.respond(resp);
            }
        });
        (url, objects)
    }

    #[test]
    fn a_backup_removes_from_the_store_only_the_files_of_versions_that_went() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let pk = root.dir.join("packages/proj/builds");
        for v in ["v1", "v2"] {
            std::fs::create_dir_all(pk.join(v)).unwrap();
            std::fs::write(pk.join(v).join("mf"), v).unwrap();
        }
        let script = d.path().join("backup.sh");
        std::fs::write(&script, "touch \"$MF_BACKUP_DIR/mf-backup-20261130T000000Z.tar.gz\"\n").unwrap();
        let secret = d.path().join("secret");
        std::fs::write(&secret, "s").unwrap();
        let (endpoint, objects) = fake_s3();
        let c = BackupConfig {
            every_hours: 1,
            script,
            dir: d.path().join("backups"),
            keep_local: 2,
            keep: 2,
            s3: S3Config { endpoint, bucket: "b".into(), region: "r".into(), prefix: "mf/".into(), access_key_id: "k".into(), secret_file: secret, ca_file: None },
        };
        let said = run_once(&root, &c).unwrap();
        assert!(said.contains("2 package file(s) uploaded, 0 removed"), "{said}");
        // v1 goes (expired or deleted); a file the data root merely lacks stays in the store.
        std::fs::remove_dir_all(pk.join("v1")).unwrap();
        std::fs::remove_dir_all(pk.join("v2")).unwrap();
        crate::store::gone_add(&crate::store::open(&root.dir).unwrap(), &["proj/builds/v1/mf".into()]).unwrap();
        let said = run_once(&root, &c).unwrap();
        assert!(said.contains("0 package file(s) uploaded, 1 removed"), "{said}");
        let keys: Vec<String> = objects.lock().unwrap().keys().filter(|k| k.starts_with("mf/packages/")).cloned().collect();
        assert_eq!(keys, ["mf/packages/proj/builds/v2/mf"]);
        assert!(crate::store::gone(&crate::store::open(&root.dir).unwrap()).unwrap().is_empty());
        // Published again under the same name, it's uploaded afresh, not left stale.
        std::fs::create_dir_all(pk.join("v2")).unwrap();
        std::fs::write(pk.join("v2/mf"), "v2 again").unwrap();
        crate::store::gone_add(&crate::store::open(&root.dir).unwrap(), &["proj/builds/v2/mf".into()]).unwrap();
        run_once(&root, &c).unwrap();
        assert_eq!(objects.lock().unwrap()["mf/packages/proj/builds/v2/mf"], b"v2 again");
    }
}
