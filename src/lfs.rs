//! Git LFS (mf-1l2.1): the batch API git-lfs speaks, whole objects through mf, with an object
//! store (B2, or any S3 store) canonical and a size-capped local cache in front of it.
//!
//!   MF_ROOT/lfs/cache/<aa>/<bb>/<oid>    whole objects; the least recently used go first
//!   lfs/manifests/<oid>                  an object's size and the hashes of its chunks
//!   lfs/chunks/<aa>/<bb>/<hash>          each zstd-compressed when that is smaller, raw otherwise
//!
//! Clients never talk to the store: they upload to, and download from, mf itself (basic transfer),
//! and mf answers an upload only once the store has it. A manifest lists its chunks, so FastCDC's
//! many arrive later without a format change; every object is one chunk now, content-addressed by
//! its plain sha256 like the rest, so two versions that share a chunk in the store share it.
//!
//! Which repo holds which object is in mf.db (store.rs, `lfs_objects`): the store has objects, not
//! repos, and a repo serves only the oids recorded for it.

use crate::config::Principal;
use crate::forge::{Error, Forge};
use crate::s3::{Client, S3Config};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// How long a batch's hrefs are good for. git-lfs follows them at once; the window only has to
/// cover a slow transfer, and an href that leaks is useless soon after.
pub const EXPIRES_IN: u64 = 900;

/// `[lfs]` in mf.toml: the store, and the local cache in front of it. No `[lfs]`: LFS is off.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LfsConfig {
    /// The local cache's cap, in GiB: past it, the least recently used objects go first.
    pub cache_gb: u64,
    /// The largest one object may be, in MiB.
    pub max_object_mb: u64,
    /// Where the canonical copies live, under its own key (never the backups').
    pub s3: S3Config,
}

impl LfsConfig {
    /// `[lfs]`, or None when mf.toml has none.
    pub fn load(root: &crate::config::Root) -> anyhow::Result<Option<LfsConfig>> {
        let Some(v) = crate::config::optional_section(&root.config, "lfs")? else { return Ok(None) };
        use anyhow::{Context, bail};
        let c: LfsConfig = v.try_into().with_context(|| format!("{}: [lfs]", root.config.display()))?;
        if c.cache_gb == 0 || c.max_object_mb == 0 {
            bail!("{}: [lfs] cache_gb and max_object_mb must be at least 1", root.config.display());
        }
        Ok(Some(c))
    }
}

/// An object's manifest in the store: its size, and the chunks that make it up in order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Manifest {
    pub oid: String,
    pub size: u64,
    pub chunks: Vec<Chunk>,
}

/// One chunk of an object. One per object now; FastCDC's many later.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Chunk {
    /// The sha256 of the chunk before decompression: what the store's key names it by.
    pub hash: String,
    /// Its size before decompression.
    pub size: u64,
    /// Whether the stored file is zstd (it is stored raw when zstd makes it no smaller).
    pub zstd: bool,
}

pub struct Lfs {
    cfg: LfsConfig,
    s3: Client,
    /// The data root: the cache and the temporary files are on its volume, never /tmp.
    root: PathBuf,
    /// The cache's cap in bytes, from `cache_gb` (kept apart so a test can hold a small one).
    pub(crate) cache: u64,
}

impl Lfs {
    /// The store this server's config names, or None when mf.toml has no [lfs].
    ///
    /// Read (and the S3 client built) on each LFS request rather than kept for the process: a
    /// config change takes effect without a restart, and only LFS requests pay for it.
    pub fn for_forge(forge: &Forge) -> Result<Option<Lfs>, Error> {
        let Some(cfg) = LfsConfig::load(&forge.root).map_err(Error::Internal)? else { return Ok(None) };
        let s3 = Client::new(cfg.s3.clone()).map_err(Error::Internal)?;
        Ok(Some(Lfs::new(cfg, s3, forge.root.dir.clone())))
    }

    pub fn new(cfg: LfsConfig, s3: Client, root: PathBuf) -> Lfs {
        let cache = cfg.cache_gb << 30;
        Lfs { cfg, s3, root, cache }
    }

    fn max_object(&self) -> u64 {
        self.cfg.max_object_mb << 20
    }

    pub fn cache_path(&self, oid: &str) -> PathBuf {
        self.root.join("lfs/cache").join(&oid[..2]).join(&oid[2..4]).join(oid)
    }

    fn cache_dir(&self) -> PathBuf {
        self.root.join("lfs/cache")
    }

    /// A temporary file on the data root's disk (a big object never sits in memory).
    fn tmp(&self) -> std::io::Result<tempfile::NamedTempFile> {
        let d = self.root.join("work");
        std::fs::create_dir_all(&d)?;
        tempfile::NamedTempFile::new_in(d)
    }

    fn held(&self, repo: &str, oid: &str) -> Result<Option<u64>, Error> {
        let c = crate::store::open(&self.root)?;
        Ok(crate::store::lfs_held(&c, repo, oid)?)
    }

    /// The batch API's answer (git-lfs's batch.md): the actions each object needs, or the error
    /// one has. `base` is the scheme and host the client reached mf by, for hrefs back to mf.
    pub fn batch(&self, p: &Principal, repo: &str, base: &str, body: &serde_json::Value) -> Result<serde_json::Value, Error> {
        let op = body.get("operation").and_then(serde_json::Value::as_str).unwrap_or_default();
        let upload = match op {
            "upload" => true,
            "download" => false,
            other => return Err(Error::BadRequest(format!("operation {other:?}: upload or download"))),
        };
        // A read-only token reads a repo, LFS objects included, and never adds one (mf-gah.1).
        if upload && p.read_only {
            return Err(Error::Forbidden("this token is read-only: it may download LFS objects, never upload them".into()));
        }
        let objects = body.get("objects").and_then(serde_json::Value::as_array).ok_or_else(|| Error::BadRequest("objects: the batch's list of {oid, size}".into()))?;
        let mut out = vec![];
        for o in objects {
            use serde_json::json;
            let oid = o.get("oid").and_then(serde_json::Value::as_str).unwrap_or_default();
            let size = o.get("size").and_then(serde_json::Value::as_u64).unwrap_or_default();
            if !valid_oid(oid) {
                out.push(json!({ "oid": oid, "size": size, "error": { "code": 422, "message": "oid: 64 lowercase hex digits, the sha256 of the object" } }));
                continue;
            }
            let href = format!("{base}/git/{repo}.git/info/lfs/objects/{oid}");
            if upload {
                if size > self.max_object() {
                    out.push(json!({ "oid": oid, "size": size, "error": { "code": 422, "message": format!("an object is at most {} MiB here ([lfs] max_object_mb)", self.cfg.max_object_mb) } }));
                    continue;
                }
                // The repo already holds it: nothing to send, and the href's size would be a guess.
                if self.held(repo, oid)?.is_some() {
                    out.push(json!({ "oid": oid, "size": size }));
                    continue;
                }
                // Not `authenticated`: git-lfs reads that as "the href needs no credentials" and
                // then sends none, and mf's hrefs are mf's own, where the token is the way in.
                out.push(json!({
                    "oid": oid,
                    "size": size,
                    "actions": {
                        "upload": { "href": format!("{href}?size={size}"), "expires_in": EXPIRES_IN },
                        "verify": { "href": format!("{href}/verify"), "expires_in": EXPIRES_IN },
                    },
                }));
            } else {
                match self.held(repo, oid)? {
                    None => out.push(json!({ "oid": oid, "size": size, "error": { "code": 404, "message": "this repo holds no such object" } })),
                    Some(have) => out.push(json!({
                        "oid": oid,
                        "size": have,
                        "actions": { "download": { "href": href, "expires_in": EXPIRES_IN } },
                    })),
                }
            }
        }
        Ok(serde_json::json!({ "transfer": "basic", "objects": out }))
    }

    /// The verify action's answer: the repo holds this oid at this size, so the client may go on.
    pub fn verify(&self, repo: &str, oid: &str, size: u64) -> Result<serde_json::Value, Error> {
        match self.held(repo, oid)? {
            Some(have) if have == size => Ok(serde_json::json!({})),
            Some(have) => Err(Error::BadRequest(format!("{oid} is {have} bytes here, not the {size} the client verified"))),
            None => Err(Error::NotFound(format!("this repo holds no LFS object {oid}"))),
        }
    }

    /// An upload streaming in: to a temporary file on the data root's disk, checked against the
    /// size the batch named and its sha256 (a mismatch keeps nothing), then put in the store and
    /// cached. Answers only once the store has the object: that copy is the canonical one.
    pub fn upload(&self, repo: &str, oid: &str, size: u64, body: &mut dyn Read) -> Result<(), Error> {
        if !valid_oid(oid) {
            return Err(Error::BadRequest(format!("oid {oid:?}: 64 lowercase hex digits, the sha256 of the object")));
        }
        let max = self.max_object();
        if size > max {
            return Err(Error::TooLarge(format!("an object is at most {} MiB here ([lfs] max_object_mb)", self.cfg.max_object_mb)));
        }
        let mut tmp = self.tmp()?;
        let mut hash = Sha256::new();
        let mut got = 0u64;
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = body.read(&mut buf).map_err(|e| match e.kind() {
                std::io::ErrorKind::TimedOut => Error::BadRequest(format!("the upload stalled: {e}")),
                _ => Error::Internal(e.into()),
            })?;
            if n == 0 {
                break;
            }
            got += n as u64;
            if got > size {
                return Err(Error::BadRequest(format!("the upload is longer than the {size} bytes the batch named: nothing kept")));
            }
            hash.update(&buf[..n]);
            tmp.write_all(&buf[..n])?;
        }
        if got != size {
            return Err(Error::BadRequest(format!("the upload was {got} bytes, not the {size} the batch named: nothing kept")));
        }
        let sum = hex::encode(hash.finalize());
        if sum != oid {
            return Err(Error::BadRequest(format!("the upload's sha256 is {sum}, not the oid {oid}: nothing kept")));
        }
        tmp.as_file().sync_all()?;
        // Already held here: the store has it, so a second upload of the same bytes sends nothing.
        if self.held(repo, oid)?.is_none() {
            self.put_object(oid, got, tmp.path())?;
            let c = crate::store::open(&self.root)?;
            crate::store::lfs_record(&c, repo, oid, got, &crate::forge::now())?;
        }
        self.cache_put(oid, tmp.path())?;
        Ok(())
    }

    /// Put an object in the store: its chunk(s), then the manifest that names them, last, so a
    /// manifest in the store never lists a chunk that isn't there yet.
    fn put_object(&self, oid: &str, size: u64, plain: &Path) -> Result<(), Error> {
        let chunk = self.put_chunk(plain)?;
        let manifest = Manifest { oid: oid.to_string(), size, chunks: vec![chunk] };
        let mut f = self.tmp()?;
        serde_json::to_writer(&mut f, &manifest).map_err(|e| Error::Internal(e.into()))?;
        f.as_file().sync_all()?;
        self.s3
            .put_file(&self.s3.key(&format!("lfs/manifests/{oid}")), f.path())
            .map_err(|e| Error::Internal(e.context(format!("putting the manifest of {oid} in the store"))))
    }

    /// One chunk: zstd-compressed when that makes it smaller, raw otherwise, under the sha256 of
    /// its plain bytes.
    fn put_chunk(&self, plain: &Path) -> Result<Chunk, Error> {
        let mut h = Sha256::new();
        let size = std::io::copy(&mut std::fs::File::open(plain)?, &mut h)?;
        let hash = hex::encode(h.finalize());
        let mut packed = self.tmp()?;
        {
            let mut src = std::fs::File::open(plain)?;
            let mut enc = zstd::stream::write::Encoder::new(packed.as_file_mut(), 3).map_err(|e| Error::Internal(e.into()))?;
            std::io::copy(&mut src, &mut enc)?;
            enc.finish().map_err(|e| Error::Internal(e.into()))?;
        }
        let packed_len = packed.as_file().metadata()?.len();
        let zstd = packed_len < size;
        let (path, stored) = if zstd { (packed.path().to_path_buf(), packed) } else { (plain.to_path_buf(), packed) };
        self.s3
            .put_file(&self.s3.key(&chunk_key(&hash)), &path)
            .map_err(|e| Error::Internal(e.context(format!("putting chunk {hash} in the store"))))?;
        drop(stored);
        Ok(Chunk { hash, size, zstd })
    }

    /// The object, from the cache when it is there, otherwise rebuilt from the store (its
    /// manifest, then its chunks, decompressed and checked against the oid) and kept. Answers only
    /// for an oid the repo holds.
    pub fn download(&self, repo: &str, oid: &str) -> Result<(std::fs::File, u64), Error> {
        if !valid_oid(oid) {
            return Err(Error::BadRequest(format!("oid {oid:?}: 64 lowercase hex digits, the sha256 of the object")));
        }
        let size = self.held(repo, oid)?.ok_or_else(|| Error::NotFound(format!("this repo holds no LFS object {oid}")))?;
        let cached = self.cache_path(oid);
        if std::fs::metadata(&cached).is_ok_and(|m| m.len() == size) {
            self.touch(&cached);
            return Ok((std::fs::File::open(&cached)?, size));
        }
        let tmp = self.fetch_object(oid, size)?;
        // Opened before it could be cached, evicted or removed: the answer is this file.
        let f = tmp.reopen()?;
        self.cache_put(oid, tmp.path())?;
        Ok((f, size))
    }

    /// Rebuild an object from the store into a temporary file, checking every chunk's sha256 and
    /// the whole's size and sha256 as they arrive.
    fn fetch_object(&self, oid: &str, size: u64) -> Result<tempfile::NamedTempFile, Error> {
        let mtmp = self.tmp()?;
        self.s3
            .get_file(&self.s3.key(&format!("lfs/manifests/{oid}")), mtmp.path())
            .map_err(|e| Error::Internal(e.context(format!("getting the manifest of {oid} from the store"))))?;
        let manifest: Manifest = serde_json::from_reader(std::fs::File::open(mtmp.path())?)
            .map_err(|e: serde_json::Error| Error::Internal(anyhow::Error::from(e).context(format!("the store's manifest of {oid}"))))?;
        if manifest.oid != oid || manifest.size != size {
            return Err(Error::Internal(anyhow::anyhow!("the store's manifest of {oid} names {} at {} bytes", manifest.oid, manifest.size)));
        }
        let mut out = self.tmp()?;
        let mut whole = Sha256::new();
        let mut total = 0u64;
        for c in &manifest.chunks {
            if !valid_oid(&c.hash) {
                return Err(Error::Internal(anyhow::anyhow!("the store's manifest of {oid} names a bad chunk hash {:?}", c.hash)));
            }
            let stored = self.tmp()?;
            self.s3
                .get_file(&self.s3.key(&chunk_key(&c.hash)), stored.path())
                .map_err(|e| Error::Internal(e.context(format!("getting chunk {} of {oid} from the store", c.hash))))?;
            let mut f = std::fs::File::open(stored.path())?;
            let mut chunk = Sha256::new();
            let n = if c.zstd {
                let mut dec = zstd::stream::read::Decoder::new(f)
                    .map_err(|e: std::io::Error| Error::Internal(anyhow::Error::from(e).context(format!("chunk {} of {oid} is not zstd", c.hash))))?;
                copy_both(&mut dec, out.as_file_mut(), &mut chunk, &mut whole)?
            } else {
                copy_both(&mut f, out.as_file_mut(), &mut chunk, &mut whole)?
            };
            let got = hex::encode(chunk.finalize());
            if n != c.size || got != c.hash {
                return Err(Error::Internal(anyhow::anyhow!("chunk {} of {oid} in the store is {n} bytes with sha256 {got}, not {} at {}", c.hash, c.hash, c.size)));
            }
            total += n;
        }
        let got = hex::encode(whole.finalize());
        if total != size || got != oid {
            return Err(Error::Internal(anyhow::anyhow!("the store's chunks of {oid} make {total} bytes with sha256 {got}, not {size} at {oid}")));
        }
        out.as_file().sync_all()?;
        Ok(out)
    }

    /// Put a whole object in the cache, evicting the least recently used to stay under the cap. An
    /// object larger than the whole cap is not cached: it is served from its temporary file.
    fn cache_put(&self, oid: &str, plain: &Path) -> Result<(), Error> {
        let size = std::fs::metadata(plain)?.len();
        if size > self.cache {
            return Ok(());
        }
        let dest = self.cache_path(oid);
        crate::store::with_file_lock(&self.root.join("lfs/cache.lock"), || {
            self.make_room(size, &dest)?;
            if let Some(d) = dest.parent() {
                std::fs::create_dir_all(d)?;
            }
            let tmp = dest.with_extension("part");
            std::fs::copy(plain, &tmp)?;
            std::fs::rename(&tmp, &dest)?;
            Ok(())
        })?;
        Ok(())
    }

    /// Remove the least recently used cached objects until `need` more bytes fit, `keep` aside (it
    /// is the file being written: its own room is made by replacing it).
    fn make_room(&self, need: u64, keep: &Path) -> anyhow::Result<()> {
        // A `.part` is one cache_put's file, written under this same lock: one here is a crash's
        // leftover, so it goes rather than counting against the cap.
        let all = self.cache_files()?;
        for (p, _, _) in &all {
            if p.extension().is_some_and(|x| x == "part") {
                std::fs::remove_file(p).ok();
            }
        }
        let mut files: Vec<_> = all.into_iter().filter(|(p, _, _)| p.extension().is_none_or(|x| x != "part")).collect();
        let mut total: u64 = files.iter().map(|(_, n, _)| n).sum();
        if keep.exists() {
            total = total.saturating_sub(files.iter().filter(|(p, _, _)| p == keep).map(|(_, n, _)| n).sum::<u64>());
            files.retain(|(p, _, _)| p != keep);
        }
        if total + need <= self.cache {
            return Ok(());
        }
        // Oldest first; a file made in the same moment as another goes by its path, so two
        // objects added in one breath (as a test does) still have a fixed order.
        files.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
        for (p, n, _) in files {
            if total + need <= self.cache {
                break;
            }
            if std::fs::remove_file(&p).is_ok() {
                total = total.saturating_sub(n);
            }
        }
        Ok(())
    }

    /// Every file in the cache with its size and when it was last used.
    fn cache_files(&self) -> anyhow::Result<Vec<(PathBuf, u64, std::time::SystemTime)>> {
        let mut out = vec![];
        let mut stack = vec![self.cache_dir()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                let Ok(m) = e.metadata() else { continue };
                if m.is_dir() {
                    stack.push(p);
                } else {
                    out.push((p, m.len(), m.modified().unwrap_or(std::time::UNIX_EPOCH)));
                }
            }
        }
        Ok(out)
    }

    /// Say an object was just used: the cache evicts the least recently used first.
    fn touch(&self, path: &Path) {
        if let Ok(f) = std::fs::File::options().write(true).open(path) {
            let _ = f.set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::now()));
        }
    }
}

/// Copy `r` into `w`, hashing it into both the chunk's hash and the whole object's as it goes.
fn copy_both(r: &mut dyn Read, w: &mut dyn Write, chunk: &mut Sha256, whole: &mut Sha256) -> std::io::Result<u64> {
    let mut buf = vec![0u8; 1 << 16];
    let mut total = 0u64;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            return Ok(total);
        }
        chunk.update(&buf[..n]);
        whole.update(&buf[..n]);
        w.write_all(&buf[..n])?;
        total += n as u64;
    }
}

/// `lfs/chunks/<aa>/<bb>/<hash>`, the store's key for a chunk.
fn chunk_key(hash: &str) -> String {
    format!("lfs/chunks/{}/{}/{hash}", &hash[..2], &hash[2..4])
}

/// A pointer is tiny; a blob at or past this size is not read to see whether it is one.
pub const POINTER_MAX: u64 = 1024;

/// The fields of a Git LFS pointer, the small blob git keeps in place of an object. `size` is the
/// object's size, not the pointer's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pointer {
    pub oid: String,
    pub size: u64,
}

/// Parse the pointer git-lfs writes (`version`, `oid sha256:` and `size`, one per line). Other
/// lines are kept for git-lfs's extensions; all three fields must be there, and the oid must be a
/// sha256, or the blob is just a blob that happens to mention LFS.
pub fn parse_pointer(body: &[u8]) -> Option<Pointer> {
    let text = std::str::from_utf8(body).ok()?;
    let (mut version, mut oid, mut size) = (None, None, None);
    for line in text.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(v) = line.strip_prefix("version ") {
            version = Some(v);
        } else if let Some(v) = line.strip_prefix("oid sha256:") {
            if !valid_oid(v) {
                return None;
            }
            oid = Some(v);
        } else if let Some(v) = line.strip_prefix("size ") {
            size = Some(v.parse::<u64>().ok()?);
        }
    }
    if version != Some("https://git-lfs.github.com/spec/v1") {
        return None;
    }
    Some(Pointer { oid: oid?.to_string(), size: size? })
}

/// An LFS oid: the sha256 of the object, in lowercase hex.
pub fn valid_oid(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Principal, Role};
    use crate::s3::Client;
    use std::io::Cursor;
    use std::sync::atomic::Ordering;

    fn sha(b: &[u8]) -> String {
        hex::encode(Sha256::digest(b))
    }

    fn read_only() -> Principal {
        Principal { user: "alex".into(), role: Role::Agent, agent: Some("follower".into()), repos: Some(vec!["r".into()]), expires: None, read_only: true, push: None, no_merge: false }
    }

    /// An LFS store on the fixture's data root, its cache cap set to `cache` bytes.
    fn lfs(f: &crate::testfx::Fx, s3: &crate::testfx::FakeS3, cache: u64) -> Lfs {
        let secret = f.d.path().join("lfs.secret");
        std::fs::write(&secret, "s").unwrap();
        let cfg = LfsConfig {
            cache_gb: 1,
            max_object_mb: 8,
            s3: S3Config { endpoint: s3.url.clone(), bucket: "b".into(), region: "r".into(), prefix: "mf/".into(), access_key_id: "k".into(), secret_file: secret, ca_file: None },
        };
        let mut l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        l.cache = cache;
        l
    }

    fn upload(l: &Lfs, repo: &str, body: &[u8]) -> String {
        let oid = sha(body);
        l.upload(repo, &oid, body.len() as u64, &mut Cursor::new(body)).unwrap();
        oid
    }

    #[test]
    fn an_upload_is_in_the_store_before_it_is_answered_and_again_sends_nothing() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"hello lfs\n".repeat(1000);
        let oid = upload(&l, "r", &body);
        // The store holds the object's chunk and manifest, and mf.db records it for the repo.
        let o = s3.objects.lock().unwrap();
        assert!(o.contains_key(&format!("mf/{}", chunk_key(&oid))), "{:?}", o.keys().collect::<Vec<_>>());
        let m: Manifest = serde_json::from_slice(&o[&format!("mf/lfs/manifests/{oid}")]).unwrap();
        assert_eq!(m, Manifest { oid: oid.clone(), size: body.len() as u64, chunks: vec![Chunk { hash: oid.clone(), size: body.len() as u64, zstd: true }] });
        drop(o);
        assert_eq!(l.held("r", &oid).unwrap(), Some(body.len() as u64));
        assert_eq!(std::fs::read(l.cache_path(&oid)).unwrap(), body, "cached too");
        // A second upload of the same object sends the store nothing more.
        let puts = s3.puts.load(Ordering::SeqCst);
        upload(&l, "r", &body);
        assert_eq!(s3.puts.load(Ordering::SeqCst), puts, "no further PUT to the store");
    }

    #[test]
    fn an_upload_the_store_refuses_is_not_recorded_or_cached() {
        // The store is canonical: an upload mf can't put there is not answered as kept.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        s3.fail_puts.store(true, Ordering::SeqCst);
        let body = b"not kept".to_vec();
        let oid = sha(&body);
        let e = l.upload("r", &oid, body.len() as u64, &mut Cursor::new(&body)).unwrap_err();
        assert!(format!("{e:?}").contains("putting"), "{e:?}");
        assert_eq!(l.held("r", &oid).unwrap(), None);
        assert!(!l.cache_path(&oid).exists(), "nothing cached for an object the store doesn't have");
        assert!(s3.objects.lock().unwrap().is_empty());
    }

    #[test]
    fn a_wrong_size_or_hash_is_refused_and_nothing_is_kept() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"the bytes".to_vec();
        let oid = sha(&body);
        // Another object's oid: the bytes aren't what was asked for.
        let e = l.upload("r", &sha(b"other"), body.len() as u64, &mut Cursor::new(&body)).unwrap_err();
        assert!(format!("{e:?}").contains("sha256"), "{e:?}");
        // Fewer bytes than the batch named.
        let e = l.upload("r", &oid, body.len() as u64 + 5, &mut Cursor::new(&body)).unwrap_err();
        assert!(format!("{e:?}").contains("not the"), "{e:?}");
        // More than it named: refused as it streams, without reading the rest.
        let e = l.upload("r", &oid, 2, &mut Cursor::new(&body)).unwrap_err();
        assert!(format!("{e:?}").contains("longer"), "{e:?}");
        // A bad oid, and an object past max_object_mb.
        assert!(l.upload("r", "nope", 1, &mut Cursor::new(b"x")).is_err());
        let big = vec![0u8; 9 << 20];
        let e = l.upload("r", &sha(&big), big.len() as u64, &mut Cursor::new(&big)).unwrap_err();
        assert!(matches!(e, Error::TooLarge(_)), "{e:?}");
        assert_eq!(l.held("r", &oid).unwrap(), None);
        assert!(s3.objects.lock().unwrap().is_empty(), "the store kept nothing");
        assert!(!l.cache_path(&oid).exists());
    }

    #[test]
    fn a_read_token_downloads_and_never_uploads() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"shared".to_vec();
        let oid = upload(&l, "r", &body);
        let base = "http://mf.test";
        let down = serde_json::json!({ "operation": "download", "objects": [{ "oid": oid, "size": body.len() }] });
        let a = l.batch(&read_only(), "r", base, &down).unwrap();
        assert_eq!(a["transfer"], "basic");
        assert_eq!(a["objects"][0]["actions"]["download"]["href"], format!("{base}/git/r.git/info/lfs/objects/{oid}"));
        assert!(a["objects"][0]["actions"]["download"]["expires_in"].as_u64().is_some());
        // The same token may not ask to upload, and the owner's token may.
        let up = serde_json::json!({ "operation": "upload", "objects": [{ "oid": oid, "size": body.len() }] });
        let e = l.batch(&read_only(), "r", base, &up).unwrap_err();
        assert!(matches!(e, Error::Forbidden(_)), "{e:?}");
        let a = l.batch(&f.owner, "r", base, &up).unwrap();
        // Held already: no upload action (nothing to send), and the size the repo has.
        assert!(a["objects"][0]["actions"].is_null(), "{a}");
        // A new object is given a PUT back to mf, carrying the size the batch named.
        let fresh = b"fresh".to_vec();
        let a = l.batch(&f.owner, "r", base, &serde_json::json!({ "operation": "upload", "objects": [{ "oid": sha(&fresh), "size": fresh.len() }] })).unwrap();
        assert_eq!(a["objects"][0]["actions"]["upload"]["href"], format!("{base}/git/r.git/info/lfs/objects/{}?size={}", sha(&fresh), fresh.len()));
        assert_eq!(a["objects"][0]["actions"]["verify"]["href"], format!("{base}/git/r.git/info/lfs/objects/{}/verify", sha(&fresh)));
        // An object past the cap is an object-level error, not a failed batch.
        let a = l.batch(&f.owner, "r", base, &serde_json::json!({ "operation": "upload", "objects": [{ "oid": sha(&fresh), "size": 9 << 20 }] })).unwrap();
        assert_eq!(a["objects"][0]["error"]["code"], 422, "{a}");
    }

    #[test]
    fn a_repo_serves_only_the_oids_it_holds() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"mine".to_vec();
        let oid = upload(&l, "r", &body);
        f.forge.repo_create(&f.owner, "other").unwrap();
        // The other repo downloads nothing of r's.
        let e = l.download("other", &oid).unwrap_err();
        assert!(matches!(e, Error::NotFound(_)), "{e:?}");
        let a = l.batch(&f.owner, "other", "http://mf.test", &serde_json::json!({ "operation": "download", "objects": [{ "oid": oid, "size": body.len() }] })).unwrap();
        assert_eq!(a["objects"][0]["error"]["code"], 404, "{a}");
        // And r's own download is the bytes.
        let (mut file, size) = l.download("r", &oid).unwrap();
        assert_eq!(size, body.len() as u64);
        let mut got = Vec::new();
        file.read_to_end(&mut got).unwrap();
        assert_eq!(got, body);
        // Verify says what mf holds, and refuses a size it doesn't.
        assert!(l.verify("r", &oid, body.len() as u64).is_ok());
        assert!(l.verify("r", &oid, body.len() as u64 + 1).is_err());
        assert!(l.verify("other", &oid, body.len() as u64).is_err());
    }

    #[test]
    fn a_cache_miss_is_rebuilt_from_the_store_and_kept() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"rebuild me\n".repeat(500);
        let oid = upload(&l, "r", &body);
        // The whole cache gone: the object comes back from the store, checked, and is kept.
        std::fs::remove_dir_all(f.forge.root.dir.join("lfs")).unwrap();
        assert!(!l.cache_path(&oid).exists());
        let (mut file, size) = l.download("r", &oid).unwrap();
        let mut got = Vec::new();
        file.read_to_end(&mut got).unwrap();
        assert_eq!((size, got), (body.len() as u64, body.clone()));
        assert_eq!(std::fs::read(l.cache_path(&oid)).unwrap(), body, "cached again after a miss");
        // A store that lost or corrupted a chunk is refused, not served: the oid is checked.
        s3.objects.lock().unwrap().remove(&format!("mf/{}", chunk_key(&oid)));
        std::fs::remove_dir_all(f.forge.root.dir.join("lfs")).unwrap();
        assert!(l.download("r", &oid).is_err());
        assert!(!l.cache_path(&oid).exists());
    }

    #[test]
    fn the_cache_cap_evicts_the_least_recently_used_first() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 100);
        let bodies: Vec<Vec<u8>> = (0..3).map(|i| format!("object {i} padded to about 50 bytes ......\n").into_bytes()).collect();
        assert!(bodies.iter().all(|b| b.len() <= 100));
        let oids: Vec<String> = bodies.iter().map(|b| upload(&l, "r", b)).collect();
        let total = || -> u64 { l.cache_files().unwrap().iter().filter(|(p, _, _)| p.extension().is_none_or(|x| x != "part")).map(|(_, n, _)| n).sum() };
        // Two fit in 100 bytes; the oldest went.
        assert!(total() <= l.cache, "cache holds {} of 100 bytes", total());
        assert!(!l.cache_path(&oids[0]).exists(), "the first object made room for the third");
        assert!(l.cache_path(&oids[2]).exists());
        // Using the rest does not save it; using one does. The oldest (by when it was last used)
        // goes, which is the second: the first is gone already, and the third is younger.
        let ago = |oid: &str, secs: u64| {
            let p = l.cache_path(oid);
            let f = std::fs::File::options().write(true).open(p).unwrap();
            f.set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs))).unwrap();
        };
        ago(&oids[1], 100);
        ago(&oids[2], 10);
        let fourth = upload(&l, "r", b"a fourth object, its own 50 bytes of content ....\n");
        assert!(total() <= l.cache, "cache holds {} of 100 bytes after the fourth", total());
        assert!(!l.cache_path(&oids[1]).exists(), "the least recently used went");
        assert!(l.cache_path(&oids[2]).exists() && l.cache_path(&fourth).exists());
        // A use makes an object the newest: downloading it keeps it while another goes.
        let _ = l.download("r", &oids[2]).unwrap();
        let fifth = upload(&l, "r", b"a fifth object, its own 50 bytes of content .....\n");
        assert!(total() <= l.cache);
        assert!(l.cache_path(&oids[2]).exists(), "one used a moment ago is not the first to go");
        assert!(!l.cache_path(&fourth).exists());
        assert!(l.cache_path(&fifth).exists());
    }

    #[test]
    fn a_zstd_chunk_and_a_raw_chunk_both_read_back() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        // Compressible (zstd wins) and incompressible (stored raw).
        let repeats = vec![b'a'; 40_000];
        let mut noise = vec![0u8; 40_000];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut noise);
        for (body, want_zstd) in [(&repeats, true), (&noise, false)] {
            let oid = upload(&l, "r", body);
            let stored = s3.objects.lock().unwrap()[&format!("mf/{}", chunk_key(&oid))].clone();
            if want_zstd {
                assert_eq!(&stored[..4], &[0x28, 0xb5, 0x2f, 0xfd], "zstd's magic, and smaller than its object ({} of {})", stored.len(), body.len());
                assert!(stored.len() < body.len());
            } else {
                assert_eq!(stored, *body, "stored raw, as zstd made it no smaller");
            }
            let m: Manifest = serde_json::from_slice(&s3.objects.lock().unwrap()[&format!("mf/lfs/manifests/{oid}")]).unwrap();
            assert_eq!(m.chunks[0].zstd, want_zstd);
            // Each reads back to its bytes, from the store (the cache emptied first).
            std::fs::remove_dir_all(f.forge.root.dir.join("lfs")).unwrap();
            let (mut file, size) = l.download("r", &oid).unwrap();
            let mut got = Vec::new();
            file.read_to_end(&mut got).unwrap();
            assert_eq!((size as usize, got), (body.len(), body.clone()));
        }
    }

    #[test]
    fn only_sha256_hex_oids_are_ones() {
        assert!(valid_oid(&sha(b"x")));
        for bad in ["", "abc", &sha(b"x").to_uppercase(), &"g".repeat(64)] {
            assert!(!valid_oid(bad), "{bad}");
        }
    }

    #[test]
    fn a_pointer_is_the_version_its_sha256_oid_and_its_objects_size() {
        let oid = sha(b"the object");
        let body = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 4096\n");
        assert_eq!(parse_pointer(body.as_bytes()), Some(Pointer { oid: oid.clone(), size: 4096 }));
        // git on Windows may leave CRLF; git-lfs's extension lines do not make it not a pointer.
        let crlf = format!("version https://git-lfs.github.com/spec/v1\r\noid sha256:{oid}\r\nsize 7\r\next-0-foo sha256:{}\r\n", sha(b"x"));
        assert_eq!(parse_pointer(crlf.as_bytes()), Some(Pointer { oid: oid.clone(), size: 7 }));
        // A blob that merely mentions LFS, or has a bad oid or size, is not a pointer.
        for bad in [
            String::new(),
            format!("oid sha256:{oid}\nsize 7\n"),
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 7\n", sha(b"x").to_uppercase()),
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize many\n"),
            format!("version https://git-lfs.github.com/spec/v2\noid sha256:{oid}\nsize 7\n"),
        ] {
            assert_eq!(parse_pointer(bad.as_bytes()), None, "{bad:?}");
        }
    }
}
