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
    // This process's client for the backup's config: a backup's own uploads reuse one connection,
    // and a second backup or a `mf backup list` beside it reuses it too (mf-1l2.11).
    let s3 = Client::shared(c.s3.clone())?;
    s3.put_file(&s3.key(&name), &tarball)?;
    // How to restore, beside the backups rather than inside them: someone starting from nothing
    // but the store's key reads this first (Alex, 2026-12-10).
    let tools = publish_restore_kit(&s3, c, &tools_exe()?)?;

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
    Ok(format!("{name} uploaded; {sent} package file(s) uploaded, {removed} removed; {gone} old tarball(s) removed from the store; {tools}"))
}

/// The guide an agent restores from (deploy/RESTORE.md), filled in with this store's endpoint,
/// bucket, region and prefix.
fn restore_guide(c: &BackupConfig) -> String {
    include_str!("../deploy/RESTORE.md")
        .replace("{{ENDPOINT}}", &c.s3.endpoint)
        .replace("{{BUCKET}}", &c.s3.bucket)
        .replace("{{REGION}}", &c.s3.region)
        .replace("{{PREFIX}}", &c.s3.prefix)
        .replace("{{WRITTEN}}", &chrono::Utc::now().format("%Y-%m-%d %H:%M").to_string())
}

/// The mf a backup puts in the store as tools/mf: this one.
#[cfg(not(test))]
fn tools_exe() -> Result<PathBuf> {
    std::env::current_exe().context("finding mf's own path")
}

/// In tests, a small stand-in, not the whole test binary.
#[cfg(test)]
fn tools_exe() -> Result<PathBuf> {
    Ok(tests::TOOLS_EXE.lock().unwrap().clone().context("a test sets tests::TOOLS_EXE")?)
}

/// Puts what a restore from scratch needs at the top of the store, beside the tarballs: RESTORE.md,
/// restore.sh, and the mf that wrote them as tools/mf with its tools/mf.sha256 (uploaded only when
/// the store's differs, since it is megabytes). Small files are written next to the tarballs first:
/// the client uploads files.
fn publish_restore_kit(s3: &Client, c: &BackupConfig, exe: &Path) -> Result<String> {
    use sha2::Digest;
    let put = |key: &str, body: &[u8]| -> Result<()> {
        let tmp = c.dir.join(format!(".upload-{}", key.replace('/', "_")));
        std::fs::write(&tmp, body)?;
        let r = s3.put_file(&s3.key(key), &tmp);
        std::fs::remove_file(&tmp).ok();
        r
    };
    put("RESTORE.md", restore_guide(c).as_bytes())?;
    put("restore.sh", include_str!("../deploy/restore.sh").as_bytes())?;
    let mut h = sha2::Sha256::new();
    std::io::copy(&mut std::fs::File::open(exe).with_context(|| format!("reading {}", exe.display()))?, &mut h)?;
    let sum = format!("{}  mf\n", hex::encode(h.finalize()));
    let have = c.dir.join(".store-mf.sha256");
    let stored = s3.get_file(&s3.key("tools/mf.sha256"), &have).ok().and_then(|_| std::fs::read_to_string(&have).ok());
    std::fs::remove_file(&have).ok();
    if stored.as_deref() == Some(sum.as_str()) {
        return Ok("restore guide uploaded, tools/mf unchanged".into());
    }
    s3.put_file(&s3.key("tools/mf"), exe)?;
    put("tools/mf.sha256", sum.as_bytes())?;
    Ok("restore guide and tools/mf uploaded".into())
}

/// What the store holds under the prefix: one line per tarball (newest last), then the package files in all.
pub fn list(c: &BackupConfig) -> Result<String> {
    let s3 = Client::shared(c.s3.clone())?;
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
    let s3 = Client::shared(c.s3.clone())?;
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

    /// What tools_exe gives in tests (see it). Set by every test that runs a backup.
    pub(super) static TOOLS_EXE: Mutex<Option<PathBuf>> = Mutex::new(None);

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

    /// One stand-in mf for every test that runs a backup (they run in parallel, and share it).
    fn stand_in_mf() -> PathBuf {
        let mut g = TOOLS_EXE.lock().unwrap();
        g.get_or_insert_with(|| {
            let d = tempfile::tempdir().unwrap().keep();
            std::fs::write(d.join("mf"), b"a stand-in mf").unwrap();
            d.join("mf")
        })
        .clone()
    }

    fn a_config(d: &Path, endpoint: String) -> BackupConfig {
        let script = d.join("backup.sh");
        std::fs::write(&script, "touch \"$MF_BACKUP_DIR/mf-backup-20261130T000000Z.tar.gz\"\n").unwrap();
        let secret = d.join("secret");
        std::fs::write(&secret, "s").unwrap();
        BackupConfig {
            every_hours: 1,
            script,
            dir: d.join("backups"),
            keep_local: 2,
            keep: 2,
            s3: S3Config { endpoint, bucket: "b".into(), region: "r".into(), prefix: "mf/".into(), access_key_id: "k".into(), secret_file: secret, ca_file: None },
        }
    }

    #[test]
    fn a_backup_puts_the_restore_guide_restore_sh_and_mf_at_the_top_of_the_store() {
        // Alex, 2026-12-10: instructions hidden inside a tarball are hard to find when everything
        // else is gone. They go beside the backups, with the mf they need.
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let (endpoint, objects) = fake_s3();
        let c = a_config(d.path(), endpoint.clone());
        stand_in_mf();
        let said = run_once(&root, &c).unwrap();
        assert!(said.contains("restore guide and tools/mf uploaded"), "{said}");
        let o = objects.lock().unwrap().clone();
        let guide = String::from_utf8(o["mf/RESTORE.md"].clone()).unwrap();
        assert!(!guide.contains("{{"), "every placeholder filled: {guide}");
        assert!(guide.contains(&format!("S3='{endpoint}/b/mf/'")) && guide.contains("'aws:amz:r:s3'") && guide.contains("prefix = \"mf/\""), "{guide}");
        assert_eq!(o["mf/restore.sh"], include_bytes!("../deploy/restore.sh"));
        assert_eq!(o["mf/tools/mf"], b"a stand-in mf");
        use sha2::Digest;
        assert_eq!(String::from_utf8(o["mf/tools/mf.sha256"].clone()).unwrap(), format!("{}  mf\n", hex::encode(sha2::Sha256::digest(b"a stand-in mf"))), "as sha256sum -c reads it");
        assert!(!o.keys().any(|k| k.starts_with("mf/.") || k.contains(".upload-")), "no scratch file in the store: {:?}", o.keys());
    }

    #[test]
    fn mf_goes_to_the_store_again_only_when_it_changed() {
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects) = fake_s3();
        let c = a_config(d.path(), endpoint);
        std::fs::create_dir_all(&c.dir).unwrap();
        let s3 = Client::new(c.s3.clone()).unwrap();
        let exe = d.path().join("mf");
        std::fs::write(&exe, "v1").unwrap();
        assert_eq!(publish_restore_kit(&s3, &c, &exe).unwrap(), "restore guide and tools/mf uploaded");
        // Changed in the store behind its back: an unchanged mf isn't uploaded again.
        objects.lock().unwrap().insert("mf/tools/mf".into(), b"left alone".to_vec());
        assert_eq!(publish_restore_kit(&s3, &c, &exe).unwrap(), "restore guide uploaded, tools/mf unchanged");
        assert_eq!(objects.lock().unwrap()["mf/tools/mf"], b"left alone");
        std::fs::write(&exe, "v2").unwrap();
        assert_eq!(publish_restore_kit(&s3, &c, &exe).unwrap(), "restore guide and tools/mf uploaded");
        assert_eq!(objects.lock().unwrap()["mf/tools/mf"], b"v2");
    }

    #[test]
    fn two_backup_listings_reuse_one_connection_to_the_store() {
        // run_once, list and fetch all take the process's client for the config: a backup's own
        // PUTs reuse one connection, and a listing beside it reuses the same keep-alive one
        // rather than handshaking to the store again (mf-1l2.11).
        let d = tempfile::tempdir().unwrap();
        let s3 = crate::testfx::counting_fake_s3();
        let c = a_config(d.path(), s3.url.clone());
        list(&c).unwrap();
        list(&c).unwrap();
        assert_eq!(s3.connections.load(std::sync::atomic::Ordering::SeqCst), 1, "one connection carried both listings' list GETs; a client per call would open one for each");
    }

    #[test]
    fn every_mf_command_in_the_restore_guide_is_one_mf_takes() {
        // The guide is followed by someone with nothing else to go on: a flag renamed in mf must
        // fail here, not on the day of a restore.
        use clap::Parser;
        let guide = include_str!("../deploy/RESTORE.md");
        let mut n = 0;
        for line in guide.lines().map(str::trim) {
            let Some(rest) = line.strip_prefix("./mf ") else { continue };
            let cmd = rest.split(['#', '|', '>', '&']).next().unwrap();
            let args: Vec<&str> = std::iter::once("mf").chain(cmd.split_whitespace()).collect();
            if let Err(e) = crate::Cli::try_parse_from(&args) {
                assert!(matches!(e.kind(), clap::error::ErrorKind::DisplayVersion), "{line}: {e}");
            }
            n += 1;
        }
        assert!(n >= 6, "the guide's mf commands were found: {n}");
    }

    #[test]
    fn the_restore_guides_fetch_config_fetches_the_newest_backup() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let (endpoint, _objects) = fake_s3();
        let c = a_config(d.path(), endpoint);
        stand_in_mf();
        run_once(&root, &c).unwrap();
        // fetch.toml as the guide has it, filled in as for this store, with the reader's $HOME and key.
        let guide = restore_guide(&c);
        let body = guide.split("cat > fetch.toml <<EOF\n").nth(1).unwrap().split("\nEOF\n").next().unwrap();
        let home = d.path().join("home");
        std::fs::create_dir_all(home.join("restore")).unwrap();
        std::fs::write(home.join("restore/s3.secret"), "s").unwrap();
        let toml = body.replace("$HOME", &home.to_string_lossy()).replace("<key ID>", "k");
        let fetch_root = Root { config: home.join("restore/fetch.toml"), ..Root::new(home.join("restore")) };
        std::fs::write(&fetch_root.config, toml).unwrap();
        let b = BackupConfig::load(&fetch_root).unwrap().expect("its [backup]");
        let said = fetch(&b, None, &home.join("restore/fetched")).unwrap();
        assert!(home.join("restore/fetched/mf-backup-20261130T000000Z.tar.gz").is_file(), "{said}");
    }

    #[test]
    fn a_backup_removes_from_the_store_only_the_files_of_versions_that_went() {
        stand_in_mf();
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

    /// A stand-in mf for deploy/backup.sh: `db snapshot --root ROOT DEST` is a copy of mf.db, and
    /// the hooks a restore installs are not used (these tests never push).
    fn stand_in_mf_exe(d: &Path) -> PathBuf {
        let p = d.join("stand-in-mf");
        std::fs::write(&p, "#!/bin/sh\n# db snapshot --root ROOT DEST: what mf db snapshot writes\n[ \"$1\" = db ] && cp \"$4/mf.db\" \"$5\"\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn a_backup_takes_mf_db_with_its_lfs_records_and_not_the_lfs_store_or_cache() {
        // mf-1l2.5: the LFS store is canonical and the cache is a cache, so a tarball holds
        // neither; what it must hold is mf.db's record of which repo holds which oid. backup.sh
        // names its items, so a later change must not sweep MF_ROOT/lfs in.
        let f = crate::testfx::fx();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let oid = "ab".repeat(32);
        crate::store::lfs_record(&c, "r", &oid, 42, "2026-12-01T00:00:00Z").unwrap();
        drop(c);
        // Files where the store's copy and the cache's would be, if a backup swept the root in.
        let cache = f.forge.root.dir.join("lfs/cache").join(&oid[..2]).join(&oid[2..4]);
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join(&oid), b"a cached object, not a backup's").unwrap();
        let bin = stand_in_mf_exe(f.d.path());
        let backups = f.d.path().join("backups");
        let out = Command::new("sh")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/backup.sh"))
            .env("MF_ROOT", &f.forge.root.dir)
            .env("MF", &bin)
            .env("MF_BACKUP_DIR", &backups)
            .env("MF_BACKUP_FORMAT", "gzip")
            .env_remove("MF_BACKUP_DEST")
            .output()
            .unwrap();
        assert!(out.status.success(), "backup.sh: {}", String::from_utf8_lossy(&out.stderr));
        let tarball = std::fs::read_dir(&backups).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with(".tar.gz")).expect("a tarball");
        let names = String::from_utf8(Command::new("tar").arg("tzf").arg(&tarball).output().unwrap().stdout).unwrap();
        assert!(names.lines().any(|n| n.ends_with("/repos/r.bundle")), "{names}");
        assert!(names.lines().any(|n| n.ends_with("/mf.db")), "the LFS records go with mf.db: {names}");
        assert!(!names.lines().any(|n| n.contains("/lfs")), "neither the store nor the cache is in it: {names}");
        // And the record really is in the mf.db the tarball holds.
        let untarred = f.d.path().join("untarred");
        std::fs::create_dir_all(&untarred).unwrap();
        assert!(Command::new("tar").arg("xzf").arg(&tarball).arg("-C").arg(&untarred).status().unwrap().success());
        let dir = std::fs::read_dir(&untarred).unwrap().flatten().map(|e| e.path()).find(|p| p.is_dir()).expect("the backup's directory");
        let c = crate::store::open(&dir).unwrap();
        assert_eq!(crate::store::lfs_held(&c, "r", &oid).unwrap(), Some(42), "the oid's record is in the tarball's mf.db");
    }
}
