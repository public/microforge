//! Git LFS (mf-1l2.1): the batch API git-lfs speaks, whole objects through mf, with an object
//! store (B2, or any S3 store) canonical and a size-capped local cache in front of it.
//!
//!   MF_ROOT/lfs/cache/<aa>/<bb>/<oid>    whole objects; the least recently used go first
//!   lfs/manifests/<oid>                  an object's size and the hashes of its chunks, or a small
//!                                        object's bytes themselves (mf-1l2.13)
//!   lfs/chunks/<aa>/<bb>/<hash>          each zstd-compressed when that is smaller, raw otherwise
//!
//! Clients never talk to the store: they upload to, and download from, mf itself (basic transfer),
//! and mf answers an upload only once the store has it. A manifest lists its chunks, so FastCDC's
//! many arrive later without a format change; every object is one chunk now, content-addressed by
//! its plain sha256 like the rest, so two versions that share a chunk in the store share it. An
//! object of at most `[lfs] inline_max_kb` carries its bytes in the manifest itself instead (when
//! the operator turns that on), so it is one PUT rather than a chunk PUT and a manifest PUT; every
//! object stored before that keeps its chunk.
//!
//! Which repo holds which object is in mf.db (store.rs, `lfs_objects`): the store has objects, not
//! repos, and a repo serves only the oids recorded for it.

use crate::config::Principal;
use crate::base::Error;
use crate::forge::Forge;
use crate::s3::{Client, S3Config};
use anyhow::Context;
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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
    /// How long an unreferenced object stays before a GC pass removes it (mf-1l2.6).
    #[serde(default = "default_gc_grace_days")]
    pub gc_grace_days: u64,
    /// How large an object may be and still be carried in its manifest, in KiB (mf-1l2.13): one
    /// PUT instead of a chunk PUT and a manifest PUT. 0, the default, keeps every object's chunk,
    /// so deploying a build that reads both forms writes nothing new; turn it on (64 is a sensible
    /// cap) once that build has been deployed and stayed, so a rollback can never meet a manifest
    /// it cannot read.
    #[serde(default)]
    pub inline_max_kb: u64,
    /// Where the canonical copies live, under its own key (never the backups').
    pub s3: S3Config,
}

fn default_gc_grace_days() -> u64 {
    14
}

impl LfsConfig {
    /// `[lfs]`, or None when mf.toml has none.
    pub fn load(root: &crate::config::Root) -> anyhow::Result<Option<LfsConfig>> {
        let Some(v) = crate::config::serve::optional_section(&root.config, "lfs")? else { return Ok(None) };
        use anyhow::{Context, bail};
        let c: LfsConfig = v.try_into().with_context(|| format!("{}: [lfs]", root.config.display()))?;
        if c.cache_gb == 0 || c.max_object_mb == 0 {
            bail!("{}: [lfs] cache_gb and max_object_mb must be at least 1", root.config.display());
        }
        Ok(Some(c))
    }
}

/// An object's manifest in the store: its size, and the chunks that make it up in order -- or its
/// own bytes when it is small enough to carry them inline (mf-1l2.13).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Manifest {
    pub oid: String,
    pub size: u64,
    pub chunks: Vec<Chunk>,
    /// The object's bytes in the manifest, base64, for one at most `[lfs] inline_max_kb` when that
    /// is on: then it is one PUT to the store, not a chunk's and a manifest's. Absent for every
    /// other object, and for every manifest written before this (which keeps its chunk).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline: Option<Inline>,
}

/// A small object's bytes carried in its manifest (mf-1l2.13).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Inline {
    /// base64 of the stored bytes: zstd when that is smaller, raw otherwise.
    pub bytes: String,
    pub zstd: bool,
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

/// A chunk no manifest names is swept only once it's this old: an upload puts its chunk, then its
/// manifest, outside the GC lock, and a pass between the two mustn't take the chunk.
const CHUNK_SWEEP_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// An object at most this large carries its bytes in its manifest itself (mf-1l2.13), so it is one
/// PUT to the store instead of a chunk PUT and a manifest PUT. For the many small files of a
/// reference archive (JSON, XML, thumbnails) that second request doubled the cost, and neither
/// payload is large enough for its bytes to matter. A bigger object keeps the chunk form.
///
/// Off by default: `[lfs]`'s `inline_max_kb` is 0 until an operator turns it on, once a build that
/// reads both forms has been deployed and stayed (a rollback can't meet a manifest it can't read).
#[cfg(test)]
const INLINE_MAX_KB: u64 = 64;

/// How many uploads the rolling summary keeps: the "last N" its line and `mf lfs status` report.
const UPLOAD_WINDOW: usize = 100;

/// A summary line goes out at this many uploads, or after this long with uploads in it (a slow
/// trickle still gets measured), whichever comes first.
const UPLOAD_PRINT_EVERY: usize = 100;
const UPLOAD_PRINT_AFTER: std::time::Duration = std::time::Duration::from_secs(60);

/// mf.db's meta key for the last summary a server announced, so `mf lfs status` (which is a
/// process of its own) can show the numbers the server's log last said (mf-1l2.10).
const UPLOAD_META: &str = "lfs-uploads";

/// One upload's steps, in whole milliseconds, rounded up so a step that happened never reads as
/// zero. A step an upload did not take is zero: an object the store already has sends no PUT, and
/// an upload that fails is not recorded at all (its error says why it stopped).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadTimes {
    pub read_hash_ms: u64,
    /// Hashing the chunk and compressing it, before the store gets it.
    pub compress_ms: u64,
    pub chunk_put_ms: u64,
    pub manifest_put_ms: u64,
    /// Waiting for the lock an upload shares with a GC pass.
    pub lock_ms: u64,
    /// mf.db's lookups and the record, under that lock.
    pub record_ms: u64,
    pub cache_ms: u64,
    /// How many PUTs the upload sent: a shared object sends none, a small one inlined in its
    /// manifest (mf-1l2.13) sends no chunk PUT, and a store that lost an object's last holder sends
    /// its chunk and manifest again inside the lock.
    pub chunk_puts: u64,
    pub manifest_puts: u64,
}

/// One step's typical time over the window, in milliseconds: the median and the p90.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadStep {
    pub median_ms: u64,
    pub p90_ms: u64,
}

/// The rolling summary of uploads' steps (mf-1l2.10): the last [`UPLOAD_WINDOW`] uploads, as the
/// stderr line and `mf lfs status` report them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadSummary {
    pub uploads: u64,
    pub read_hash: UploadStep,
    pub compress: UploadStep,
    pub chunk_put: UploadStep,
    pub manifest_put: UploadStep,
    pub lock: UploadStep,
    pub record: UploadStep,
    pub cache: UploadStep,
    pub chunk_puts: u64,
    pub manifest_puts: u64,
}

impl UploadSummary {
    /// The one line an uploading server writes to stderr at the threshold: every step's median and
    /// p90, so the next bottleneck is measured rather than guessed (mf-1l2.10).
    pub fn line(&self) -> String {
        let s = |s: &UploadStep| format!("{}/{}", s.median_ms, s.p90_ms);
        format!(
            "mf lfs: last {} uploads: read+hash {} ms, compress {} ms, chunk PUT {} ms, manifest PUT {} ms, lock {} ms, record {} ms, cache {} ms (medians and p90)",
            self.uploads,
            s(&self.read_hash),
            s(&self.compress),
            s(&self.chunk_put),
            s(&self.manifest_put),
            s(&self.lock),
            s(&self.record),
            s(&self.cache)
        )
    }
}

/// A data root's window of upload times, and when it last printed. One mf serve serves one root, so
/// there is one window in practice; it is keyed by root because unit tests share this process and
/// each forge's uploads must not land in another's summary.
#[derive(Debug)]
struct UploadWindow {
    samples: std::collections::VecDeque<UploadTimes>,
    since_print: usize,
    last_print: std::time::Instant,
    /// The lines this window printed, for a test to see the threshold (the print itself is one
    /// eprintln and changes nothing else).
    #[cfg(test)]
    printed: Vec<String>,
}

impl UploadWindow {
    fn new() -> UploadWindow {
        UploadWindow {
            samples: std::collections::VecDeque::new(),
            since_print: 0,
            last_print: std::time::Instant::now(),
            #[cfg(test)]
            printed: vec![],
        }
    }

    /// Keep this upload's times, and answer the summary to announce when the threshold is reached.
    fn record(&mut self, t: UploadTimes) -> Option<UploadSummary> {
        if self.samples.len() == UPLOAD_WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back(t);
        self.since_print += 1;
        if self.since_print < UPLOAD_PRINT_EVERY && self.last_print.elapsed() < UPLOAD_PRINT_AFTER {
            return None;
        }
        let summary = self.summary();
        self.since_print = 0;
        self.last_print = std::time::Instant::now();
        #[cfg(test)]
        self.printed.push(summary.line());
        Some(summary)
    }

    fn summary(&self) -> UploadSummary {
        let step = |f: fn(&UploadTimes) -> u64| {
            let mut v: Vec<u64> = self.samples.iter().map(f).collect();
            v.sort_unstable();
            // The nearest rank at or above the 90th percentile: the largest sample for a window of
            // a few, so a single slow PUT shows in the p90 and not only in the median.
            let p90 = (v.len() * 9).div_ceil(10).saturating_sub(1).min(v.len().saturating_sub(1));
            UploadStep { median_ms: v.get(v.len() / 2).copied().unwrap_or(0), p90_ms: v.get(p90).copied().unwrap_or(0) }
        };
        UploadSummary {
            uploads: self.samples.len() as u64,
            read_hash: step(|t| t.read_hash_ms),
            compress: step(|t| t.compress_ms),
            chunk_put: step(|t| t.chunk_put_ms),
            manifest_put: step(|t| t.manifest_put_ms),
            lock: step(|t| t.lock_ms),
            record: step(|t| t.record_ms),
            cache: step(|t| t.cache_ms),
            chunk_puts: self.samples.iter().map(|t| t.chunk_puts).sum(),
            manifest_puts: self.samples.iter().map(|t| t.manifest_puts).sum(),
        }
    }
}

/// The process's upload windows: what the stderr line and `mf lfs status` summarise (mf-1l2.10).
/// Each cache directory's size in bytes (its objects, not `.part` files), measured once by a walk
/// and then kept up to date by `cache_put` (2026-12-12: every upload walked and statted the whole
/// cache under its lock, and 12 uploads at once waited up to 140 s each, holding mf's request
/// slots until it refused every request). Forgotten when something else removes cached files (GC),
/// so the next put measures it again.
static CACHE_BYTES: std::sync::Mutex<Option<HashMap<PathBuf, u64>>> = std::sync::Mutex::new(None);

/// A `.part` older than this is a crashed put's leftover; a younger one may be a put still copying.
const PART_STALE: std::time::Duration = std::time::Duration::from_secs(3600);

#[cfg(test)]
thread_local! {
    // How often this thread walked a cache directory (a test's, to see a put doesn't).
    static CACHE_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether a cache file is a put's copy in progress (or a crashed one's leftover).
fn is_part(p: &Path) -> bool {
    p.extension().is_some_and(|x| x == "part")
}

static UPLOADS: std::sync::OnceLock<std::sync::Mutex<HashMap<PathBuf, UploadWindow>>> = std::sync::OnceLock::new();

/// The windows, without a poisoned lock keeping every later upload from being measured.
fn uploads() -> &'static std::sync::Mutex<HashMap<PathBuf, UploadWindow>> {
    UPLOADS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// A duration in whole milliseconds, rounded up, so a step that took any time at all is not a zero.
fn millis(d: std::time::Duration) -> u64 {
    d.as_micros().div_ceil(1000) as u64
}

/// Keep one finished upload's times, and write the summary line when it is due. Its best-effort
/// record in mf.db is what lets `mf lfs status`, a separate process, show the last line's numbers.
fn note_upload(root: &Path, t: UploadTimes) {
    let announced = {
        let mut all = uploads().lock().unwrap_or_else(|e| e.into_inner());
        all.entry(root.to_path_buf()).or_insert_with(UploadWindow::new).record(t)
    };
    let Some(summary) = announced else { return };
    let line = summary.line();
    eprintln!("{line}");
    // Losing this record costs status its last summary, never the upload: the store and mf.db's
    // object record are already written, and the stderr line has gone out.
    if let Ok(c) = crate::store::open(root)
        && let Ok(json) = serde_json::to_string(&summary) {
            let _ = crate::store::meta_set(&c, UPLOAD_META, Some(&json));
        }
}

/// The summary this process has measured for `root`, if it has any uploads yet.
fn measured_uploads(root: &Path) -> Option<UploadSummary> {
    let all = uploads().lock().unwrap_or_else(|e| e.into_inner());
    all.get(root).filter(|w| !w.samples.is_empty()).map(UploadWindow::summary)
}

/// Forget a root's window, so a test can see what a status command in another process reads.
#[cfg(test)]
fn forget_uploads(root: &Path) {
    if let Some(all) = UPLOADS.get() {
        all.lock().unwrap_or_else(|e| e.into_inner()).remove(root);
    }
}

/// The summary lines a root's window has printed, for its threshold test.
#[cfg(test)]
fn printed_upload_lines(root: &Path) -> Vec<String> {
    let all = uploads().lock().unwrap_or_else(|e| e.into_inner());
    all.get(root).map(|w| w.printed.clone()).unwrap_or_default()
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
    /// mf.toml is read on each LFS request, so a config change takes effect without a restart.
    /// The client is this process's for that config (`Client::shared`), not a new one: its
    /// connection pool serves every request, and its connections are reused rather than
    /// handshaked again to the store (mf-1l2.11).
    pub fn for_forge(forge: &Forge) -> Result<Option<Lfs>, Error> {
        Self::for_root(&forge.root)
    }

    /// The same, for a command or a maintenance pass that has only the data root (mf-1l2.6).
    pub fn for_root(root: &crate::config::Root) -> Result<Option<Lfs>, Error> {
        let Some(cfg) = LfsConfig::load(root).map_err(Error::Internal)? else { return Ok(None) };
        let s3 = Client::shared(cfg.s3.clone()).map_err(Error::Internal)?;
        Ok(Some(Lfs::new(cfg, s3, root.dir.clone())))
    }

    pub fn new(cfg: LfsConfig, s3: Client, root: PathBuf) -> Lfs {
        let cache = cfg.cache_gb << 30;
        Lfs { cfg, s3, root, cache }
    }

    fn max_object(&self) -> u64 {
        self.cfg.max_object_mb << 20
    }

    /// How large an object may be and still be carried in its manifest (mf-1l2.13), in bytes; 0 is
    /// off, and keeps every object's chunk.
    fn inline_max(&self) -> u64 {
        self.cfg.inline_max_kb << 10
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
                // It's about to be pushed again, so it is seen now: a GC pass that has already
                // judged it unreferenced finds its record changed and leaves it (mf-1l2.6).
                if self.held(repo, oid)?.is_some() {
                    let c = crate::store::open(&self.root).map_err(Error::Internal)?;
                    crate::store::lfs_touch(&c, oid, &crate::base::now()).map_err(Error::Internal)?;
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
        // The steps are timed apart (mf-1l2.10): the body's read and sha256, the chunk's own work,
        // each PUT, the GC lock's wait, mf.db's record, and the cache copy. A step not taken stays
        // zero, and an upload that fails is not recorded: its error says where it stopped.
        let mut times = UploadTimes::default();
        let started = std::time::Instant::now();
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
        times.read_hash_ms = millis(started.elapsed());
        // The store's writes happen outside the GC lock, so uploads run side by side (under it,
        // they went one at a time: 0.9 MB/s for pen's 54 GB of references). An object some repo
        // already holds is in the store, so its bytes aren't sent again. A pass can't take what this
        // puts: it sweeps no chunk younger than CHUNK_SWEEP_AGE, and deletes manifests only of
        // objects it has records for, which this one gets only below (mf-1l2.6).
        let started = std::time::Instant::now();
        let stored = {
            let c = crate::store::open(&self.root).map_err(Error::Internal)?;
            crate::store::lfs_holders(&c, oid).map_err(Error::Internal)? > 0
        };
        times.record_ms += millis(started.elapsed());
        if !stored {
            self.put_object(oid, got, tmp.path(), &mut times).map_err(Error::Internal)?;
        }
        // The record, under the lock, with a last look: if the object was skipped as stored but a
        // pass has since removed its last holder (and so its manifest), it's put again here.
        let started = std::time::Instant::now();
        crate::store::with_file_lock(&self.gc_lock(), || -> anyhow::Result<()> {
            times.lock_ms = millis(started.elapsed());
            let started = std::time::Instant::now();
            let c = crate::store::open(&self.root)?;
            if crate::store::lfs_held(&c, repo, oid)?.is_some() {
                // Held already: uploaded again because a push is coming, so it is seen now.
                crate::store::lfs_touch(&c, oid, &crate::base::now())?;
                times.record_ms += millis(started.elapsed());
                return Ok(());
            }
            times.record_ms += millis(started.elapsed());
            if stored && crate::store::lfs_holders(&c, oid)? == 0 {
                self.put_object(oid, got, tmp.path(), &mut times)?;
            }
            let started = std::time::Instant::now();
            crate::store::lfs_record(&c, repo, oid, got, &crate::base::now())?;
            times.record_ms += millis(started.elapsed());
            Ok(())
        })
        .map_err(Error::Internal)?;
        let started = std::time::Instant::now();
        self.cache_put(oid, tmp.path())?;
        times.cache_ms = millis(started.elapsed());
        note_upload(&self.root, times);
        Ok(())
    }

    /// Put an object in the store. A small one (at most `[lfs] inline_max_kb`, when that is on)
    /// carries its bytes in its manifest, so it is one PUT (mf-1l2.13); any other puts its
    /// chunk(s), then the manifest that names them, last, so a manifest in the store never lists a
    /// chunk that isn't there yet.
    fn put_object(&self, oid: &str, size: u64, plain: &Path, times: &mut UploadTimes) -> anyhow::Result<()> {
        let inline_max = self.inline_max();
        let manifest = if inline_max > 0 && size <= inline_max {
            // One PUT: the bytes, zstd-compressed when that makes them smaller, base64 in the
            // manifest. At this size the whole object fits in memory as a chunk's would.
            let started = std::time::Instant::now();
            let data = std::fs::read(plain)?;
            let mut packed = Vec::new();
            {
                let mut enc = zstd::stream::write::Encoder::new(&mut packed, 3)?;
                enc.write_all(&data)?;
                enc.finish()?;
            }
            let (bytes, zstd) = if packed.len() < data.len() { (packed, true) } else { (data, false) };
            times.compress_ms += millis(started.elapsed());
            Manifest { oid: oid.to_string(), size, chunks: vec![], inline: Some(Inline { bytes: base64::engine::general_purpose::STANDARD.encode(bytes), zstd }) }
        } else {
            let chunk = self.put_chunk(plain, times)?;
            Manifest { oid: oid.to_string(), size, chunks: vec![chunk], inline: None }
        };
        let mut f = self.tmp()?;
        let body = serde_json::to_vec(&manifest)?;
        f.write_all(&body)?;
        f.as_file().sync_all()?;
        let started = std::time::Instant::now();
        // Its sha256 is of the bytes just written, so the store's copy is signed without reading
        // the file back (mf-1l2.12).
        self.s3
            .put_file_hashed(&self.s3.key(&format!("lfs/manifests/{oid}")), f.path(), &hex::encode(Sha256::digest(&body)))
            .map_err(|e| e.context(format!("putting the manifest of {oid} in the store")))?;
        times.manifest_put_ms += millis(started.elapsed());
        times.manifest_puts += 1;
        Ok(())
    }

    /// One chunk: zstd-compressed when that makes it smaller, raw otherwise, under the sha256 of
    /// its plain bytes. Its own hash and compression are one step (`compress`): the work mf does
    /// between the body arriving and the chunk reaching the store.
    fn put_chunk(&self, plain: &Path, times: &mut UploadTimes) -> anyhow::Result<Chunk> {
        let started = std::time::Instant::now();
        let mut h = Sha256::new();
        let size = std::io::copy(&mut std::fs::File::open(plain)?, &mut h)?;
        let hash = hex::encode(h.finalize());
        let mut packed = self.tmp()?;
        {
            let mut src = std::fs::File::open(plain)?;
            let mut enc = zstd::stream::write::Encoder::new(packed.as_file_mut(), 3)?;
            std::io::copy(&mut src, &mut enc)?;
            enc.finish()?;
        }
        let packed_len = packed.as_file().metadata()?.len();
        let zstd = packed_len < size;
        times.compress_ms += millis(started.elapsed());
        let (path, stored) = if zstd { (packed.path().to_path_buf(), packed) } else { (plain.to_path_buf(), packed) };
        let started = std::time::Instant::now();
        let key = self.s3.key(&chunk_key(&hash));
        // Raw, the bytes put are the chunk's own, whose sha256 is its name: the PUT is signed with
        // that instead of the file being read once more to find it (mf-1l2.12). Compressed, the
        // store's copy is not the chunk's plain bytes, so its sha256 has to be read out of it.
        let put = if zstd { self.s3.put_file(&key, &path) } else { self.s3.put_file_hashed(&key, &path, &hash) };
        put.map_err(|e| e.context(format!("putting chunk {hash} in the store")))?;
        times.chunk_put_ms += millis(started.elapsed());
        times.chunk_puts += 1;
        drop(stored);
        Ok(Chunk { hash, size, zstd })
    }

    /// One object from the source's LFS endpoint (mf-1l2.8): its href streamed to a temporary file
    /// on the data root, checked as it arrives against the size and sha256 its pointer names, then
    /// put in the store (its chunk, then the manifest) as an upload of it would be. Returns its size.
    fn fetch_source_object(&self, batch: &str, href: &str, oid: &str, size: u64, auth: Option<&str>, header: &[(String, String)]) -> anyhow::Result<u64> {
        let url = if href.starts_with("http") { href.to_string() } else { format!("{}{href}", origin_of(batch)) };
        // http(s) only: a href is followed wherever it points, so its scheme can't be one that
        // reaches something other than a web server (a file:// path, say).
        let scheme = url.split_once("://").map(|(s, _)| s.to_ascii_lowercase()).unwrap_or_default();
        if scheme != "http" && scheme != "https" {
            anyhow::bail!("the source's download href is not an http(s) url: {}", url.chars().take(120).collect::<String>());
        }
        let mut req = crate::client::agent(&url).get(&url);
        // The action's own headers, as the source gave them, always (git-lfs sends those).
        for (k, v) in header {
            req = req.set(k, v);
        }
        // The credentials the git url carries go to the source's own host and no other: an absolute
        // href can name any host, and a source (or whoever answers for it) would then be handed the
        // token. git-lfs does the same, sending only the action's header map elsewhere.
        if let Some(a) = auth.filter(|_| origin_of(&url).eq_ignore_ascii_case(&origin_of(batch))) {
            req = req.set("Authorization", a);
        }
        let answer = req.call().with_context(|| format!("GET {url}"))?;
        let mut tmp = self.tmp()?;
        let mut h = Sha256::new();
        let mut n = 0u64;
        let mut body = answer.into_reader();
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let got = body.read(&mut buf)?;
            if got == 0 {
                break;
            }
            n += got as u64;
            if n > size {
                anyhow::bail!("the source sent more than the {size} bytes its pointer names");
            }
            h.update(&buf[..got]);
            tmp.write_all(&buf[..got])?;
        }
        if n != size {
            anyhow::bail!("the source sent {n} bytes, not the {size} its pointer names");
        }
        let sum = hex::encode(h.finalize());
        if sum != oid {
            anyhow::bail!("the bytes the source sent hash to {sum}, not {oid}");
        }
        tmp.as_file().sync_all()?;
        self.put_object(oid, size, tmp.path(), &mut UploadTimes::default())?;
        Ok(n)
    }

    /// The lock an upload and a GC pass share, so the pass never sees an upload's chunk without
    /// the manifest that names it.
    fn gc_lock(&self) -> PathBuf {
        self.root.join("lfs/gc.lock")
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

    /// Read an object's manifest from the store, without downloading any of the object's bytes.
    fn fetch_manifest(&self, oid: &str) -> Result<Manifest, Error> {
        let mtmp = self.tmp()?;
        self.s3
            .get_file(&self.s3.key(&format!("lfs/manifests/{oid}")), mtmp.path())
            .map_err(|e| Error::Internal(e.context(format!("getting the manifest of {oid} from the store"))))?;
        let manifest: Manifest = serde_json::from_reader(std::fs::File::open(mtmp.path())?)
            .map_err(|e: serde_json::Error| Error::Internal(anyhow::Error::from(e).context(format!("the store's manifest of {oid}"))))?;
        if manifest.oid != oid {
            return Err(Error::Internal(anyhow::anyhow!("the store's manifest of {oid} names {} at {} bytes", manifest.oid, manifest.size)));
        }
        Ok(manifest)
    }

    /// Rebuild an object from the store into a temporary file, checking every chunk's sha256 and
    /// the whole's size and sha256 as they arrive.
    fn fetch_object(&self, oid: &str, size: u64) -> Result<tempfile::NamedTempFile, Error> {
        let manifest = self.fetch_manifest(oid)?;
        if manifest.size != size {
            return Err(Error::Internal(anyhow::anyhow!("the store's manifest of {oid} names {} at {} bytes", manifest.oid, manifest.size)));
        }
        self.rebuild_object(oid, size, &manifest)
    }

    /// Rebuild an object from its manifest (whose oid and size the caller checked) and verify its
    /// chunks' hashes and sizes and the whole object's size and sha256 against the oid.
    fn rebuild_object(&self, oid: &str, size: u64, manifest: &Manifest) -> Result<tempfile::NamedTempFile, Error> {
        let mut out = self.tmp()?;
        let mut whole = Sha256::new();
        let mut total = 0u64;
        if let Some(inline) = &manifest.inline {
            // A small object's bytes are in its manifest (mf-1l2.13): one GET, no chunk.
            if !manifest.chunks.is_empty() {
                return Err(Error::Internal(anyhow::anyhow!("the store's manifest of {oid} carries its bytes inline and names chunks too")));
            }
            let stored = base64::engine::general_purpose::STANDARD
                .decode(&inline.bytes)
                .map_err(|e| Error::Internal(anyhow::anyhow!("the store's manifest of {oid}: its bytes are not base64: {e}")))?;
            let mut chunk = Sha256::new();
            let n = if inline.zstd {
                let mut dec = zstd::stream::read::Decoder::new(&stored[..])
                    .map_err(|e: std::io::Error| Error::Internal(anyhow::Error::from(e).context(format!("the bytes in the store's manifest of {oid} are not zstd"))))?;
                copy_both(&mut dec, out.as_file_mut(), &mut chunk, &mut whole)?
            } else {
                copy_both(&mut &stored[..], out.as_file_mut(), &mut chunk, &mut whole)?
            };
            let got = hex::encode(chunk.finalize());
            if n != size || got != oid {
                return Err(Error::Internal(anyhow::anyhow!("the object in the store's manifest of {oid} is {n} bytes with sha256 {got}, not {size} at {oid}")));
            }
            total = n;
        } else {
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
        }
        let got = hex::encode(whole.finalize());
        if total != size || got != oid {
            return Err(Error::Internal(anyhow::anyhow!("the store's chunks of {oid} make {total} bytes with sha256 {got}, not {size} at {oid}")));
        }
        out.as_file().sync_all()?;
        Ok(out)
    }

    /// Rebuild a random sample of the store's LFS objects from their manifests and chunks and
    /// check each chunk and the whole object against its oid (mf-9e8.3). Downloads only the
    /// sample, not the whole store.
    pub fn scrub(&self, sample: usize) -> anyhow::Result<LfsScrub> {
        let prefix = self.s3.key("lfs/manifests/");
        let mut oids: Vec<String> = self
            .s3
            .list(&prefix)?
            .into_iter()
            .filter_map(|k| k.strip_prefix(&prefix).map(str::to_string))
            .filter(|o| valid_oid(o))
            .collect();
        oids.sort();
        oids.dedup();
        let objects = oids.len() as u64;
        use rand::seq::SliceRandom;
        oids.shuffle(&mut rand::thread_rng());
        let chosen: Vec<String> = oids.into_iter().take(sample).collect();
        let mut verified = 0u64;
        let mut failures = vec![];
        for oid in &chosen {
            let checked = (|| -> Result<(), Error> {
                let manifest = self.fetch_manifest(oid)?;
                let out = self.rebuild_object(oid, manifest.size, &manifest)?;
                drop(out);
                Ok(())
            })();
            match checked {
                Ok(()) => verified += 1,
                Err(e) => failures.push(LfsScrubFailure { oid: oid.clone(), error: format!("{e}") }),
            }
        }
        Ok(LfsScrub { objects, sampled: chosen.len() as u64, verified, failures })
    }

    /// Put a whole object in the cache, evicting the least recently used to stay under the cap. An
    /// object larger than the whole cap is not cached: it is served from its temporary file. The
    /// copy is made outside the cache's lock, and under it only the kept size is updated: the cache
    /// is walked only when it is over its cap, and then evicted to 90% of it, so walks are rare.
    fn cache_put(&self, oid: &str, plain: &Path) -> Result<(), Error> {
        let size = std::fs::metadata(plain)?.len();
        if size > self.cache {
            return Ok(());
        }
        let dest = self.cache_path(oid);
        if let Some(d) = dest.parent() {
            std::fs::create_dir_all(d)?;
        }
        // A unique name per put beside its destination, removed if anything below fails.
        let parent = dest.parent().map(Path::to_path_buf).unwrap_or_else(|| self.cache_dir());
        let tmp = tempfile::Builder::new().prefix(&format!("{oid}.")).suffix(".part").tempfile_in(&parent)?.into_temp_path();
        std::fs::copy(plain, &tmp)?;
        let dir = self.cache_dir();
        let done = crate::store::with_file_lock(&self.root.join("lfs/cache.lock"), || {
            let known = CACHE_BYTES.lock().unwrap().as_ref().and_then(|m| m.get(&dir).copied());
            let mut total = match known {
                Some(t) => t,
                None => self.cache_files()?.iter().filter(|(p, ..)| !is_part(p)).map(|(_, n, _)| n).sum(),
            };
            let old = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
            if total.saturating_sub(old) + size > self.cache {
                total = self.make_room(size, &dest)?;
            }
            std::fs::rename(&tmp, &dest)?;
            total = total.saturating_sub(old) + size;
            CACHE_BYTES.lock().unwrap().get_or_insert_with(Default::default).insert(dir.clone(), total);
            Ok(())
        });
        // Renamed away on success; dropped (and so removed) on failure.
        drop(tmp);
        done?;
        Ok(())
    }

    /// Remove the least recently used cached objects until `need` more bytes fit under 90% of the
    /// cap, `keep` aside (it is the file being replaced). Returns the cache's size after, `keep`
    /// left out. A `.part` older than an hour is a crashed put's leftover and goes; a younger one
    /// may be a put still copying, and stays.
    fn make_room(&self, need: u64, keep: &Path) -> anyhow::Result<u64> {
        let now = std::time::SystemTime::now();
        let all = self.cache_files()?;
        for (p, _, t) in &all {
            if is_part(p) && now.duration_since(*t).is_ok_and(|age| age > PART_STALE) {
                std::fs::remove_file(p).ok();
            }
        }
        let mut files: Vec<_> = all.into_iter().filter(|(p, _, _)| !is_part(p) && p != keep).collect();
        let mut total: u64 = files.iter().map(|(_, n, _)| n).sum();
        // To 90% of a real cache, so a full one isn't walked again on the very next put; a tiny
        // one (a test's, bytes) is kept exactly to its cap.
        let target = if self.cache >= 1 << 20 { self.cache / 10 * 9 } else { self.cache };
        if total + need <= target {
            return Ok(total);
        }
        // Oldest first; a file made in the same moment as another goes by its path, so two
        // objects added in one breath (as a test does) still have a fixed order.
        files.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
        for (p, n, _) in files {
            if total + need <= target {
                break;
            }
            if std::fs::remove_file(&p).is_ok() {
                total = total.saturating_sub(n);
            }
        }
        Ok(total)
    }

    /// Every file in the cache with its size and when it was last used.
    fn cache_files(&self) -> anyhow::Result<Vec<(PathBuf, u64, std::time::SystemTime)>> {
        #[cfg(test)]
        CACHE_WALKS.with(|n| n.set(n.get() + 1));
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

    /// What `mf lfs status` says (mf-1l2.5): the cache's size against its cap, the store's object
    /// count and bytes, and the last GC pass. The store's totals are mf.db's records, not a listing
    /// of the store, so this answers on a host whose store is unreachable, and for a restored root
    /// before it serves anything.
    pub fn status(&self) -> anyhow::Result<Status> {
        let c = crate::store::open(&self.root)?;
        // One object two repos hold is one row each and one object in the store: count its oid once.
        let mut store: BTreeMap<String, u64> = BTreeMap::new();
        for r in crate::store::lfs_objects(&c)? {
            store.entry(r.oid).or_insert(r.size);
        }
        // A `.part` is a cache_put that crashed: make_room's count of the cache leaves it out, so
        // the status does too, or it would say the cache is over its cap when it is not.
        let mut cache = CacheUse { objects: 0, bytes: 0, cap: self.cache };
        for (p, n, _) in self.cache_files()? {
            if p.extension().is_some_and(|x| x == "part") {
                continue;
            }
            cache.objects += 1;
            cache.bytes += n;
        }
        // This process measures its own uploads; a status command in another process shows the
        // last summary the server announced, which is the same line its log last said (mf-1l2.10).
        // Without either, status says it has measured no uploads yet.
        let uploads = match measured_uploads(&self.root) {
            Some(s) => Some(s),
            None => crate::store::meta_get(&c, UPLOAD_META)?.and_then(|v| serde_json::from_str(&v).ok()),
        };
        let last_scrub = crate::scrub::stored(&c)?;
        Ok(Status { cache, store: StoreTotals { objects: store.len() as u64, bytes: store.values().sum() }, last_gc: crate::store::lfs_gc_last(&c)?, uploads, last_scrub })
    }

    /// One GC pass at this machine's clock (mf-1l2.6).
    pub fn gc(&self, dry_run: bool) -> anyhow::Result<GcReport> {
        self.gc_at(chrono::Utc::now(), dry_run)
    }

    /// The pass itself, at `now` so a test can put the grace behind it without waiting. It holds
    /// the same lock as an upload's store writes: a chunk is never deleted between an upload
    /// putting it and the manifest that names it (the upload holds the lock across both).
    pub fn gc_at(&self, now: chrono::DateTime<chrono::Utc>, dry_run: bool) -> anyhow::Result<GcReport> {
        let now = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        crate::store::with_file_lock(&self.gc_lock(), || self.gc_locked(&now, dry_run))
    }

    fn gc_locked(&self, now: &str, dry_run: bool) -> anyhow::Result<GcReport> {
        let now_at = parse_time(now)?;
        let grace = chrono::Duration::days(self.cfg.gc_grace_days as i64);
        let c = crate::store::open(&self.root)?;
        let rows = crate::store::lfs_objects(&c)?;
        let repos = self.repo_dirs()?;
        let names: HashSet<String> = repos.iter().map(|(n, _)| n.clone()).collect();
        let mut reachable: HashMap<String, BTreeMap<String, u64>> = HashMap::new();
        for (name, path) in &repos {
            reachable.insert(name.clone(), pointers(path)?);
        }
        let mut by_oid: BTreeMap<String, Vec<crate::store::LfsObject>> = BTreeMap::new();
        for r in rows {
            by_oid.entry(r.oid.clone()).or_default().push(r);
        }
        // What each object's record said when the pass judged it: a batch or upload that finds it
        // held marks it seen, outside this lock, as a push of it is coming (mf-1l2.6).
        let judged: HashMap<String, Vec<(String, String, Option<String>)>> =
            by_oid.iter().map(|(oid, rs)| (oid.clone(), rs.iter().map(|r| (r.repo.clone(), r.added.clone(), r.seen.clone())).collect())).collect();
        let mut report = GcReport { dry_run, grace_days: self.cfg.gc_grace_days, objects: vec![], chunks: vec![], claims: vec![] };
        for (oid, holders) in by_oid {
            // A bad oid cannot name a cache path or a manifest: stop before any deletion, rather
            // than guess at what is safe.
            if !valid_oid(&oid) {
                anyhow::bail!("mf.db has an LFS object with a bad oid {oid:?}");
            }
            let live: Vec<&crate::store::LfsObject> = holders.iter().filter(|r| names.contains(&r.repo)).collect();
            let referenced = live.iter().any(|r| reachable.get(&r.repo).is_some_and(|s| s.contains_key(&oid)));
            if referenced {
                if !dry_run {
                    crate::store::lfs_touch(&c, &oid, now)?;
                }
                // A repo that is gone drops its claim: the object stays for the live repo that
                // still reaches it, and no missing repo can keep it alive forever.
                for r in holders.iter().filter(|r| !names.contains(&r.repo)) {
                    report.claims.push(GcClaim { repo: r.repo.clone(), oid: oid.clone(), why: "the repo no longer exists".into() });
                    if !dry_run {
                        crate::store::lfs_forget_claim(&c, &r.repo, &oid)?;
                    }
                }
                continue;
            }
            // The grace runs from the later of its upload and the last pass that saw any ref
            // reach it. A malformed time deletes nothing: it cannot prove the grace has passed.
            // An object only a gone repo held keeps its row until the grace lets it go: then the
            // row is the only record of when it was last seen, so it is dropped with the object.
            let mut last: Option<chrono::DateTime<chrono::Utc>> = None;
            for r in &holders {
                let t = parse_time(&r.added)?;
                let t = match &r.seen {
                    Some(s) => t.max(parse_time(s)?),
                    None => t,
                };
                last = Some(last.map_or(t, |x| x.max(t)));
            }
            let last = last.expect("an oid has at least one holder");
            if now_at.signed_duration_since(last) < grace {
                continue;
            }
            let held_by: Vec<String> = holders.iter().map(|r| r.repo.clone()).collect();
            let why = if live.is_empty() {
                format!("no repo that held it exists; last uploaded or referenced {}", last.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            } else {
                let live_names: Vec<&str> = live.iter().map(|r| r.repo.as_str()).collect();
                format!(
                    "no ref of {} reaches it; last uploaded or referenced {}, grace {} day(s) passed",
                    live_names.join(", "),
                    last.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    self.cfg.gc_grace_days
                )
            };
            report.objects.push(GcObject { oid: oid.clone(), size: holders[0].size, repos: held_by, why, cached: self.cache_path(&oid).exists() });
        }
        // Its record goes first, in one transaction with a last look at it: if a batch or upload
        // marked it seen since it was judged (a push of it is on its way), it stays this pass.
        // Once the record is gone a batch finds the object not held and has it uploaded again,
        // and that upload waits for this lock. A crash after this leaves a manifest no record
        // names: kept, never an object a ref needs and the store lost (mf-1l2.6).
        #[cfg(test)]
        tests::after_judging(&self.root);
        if !dry_run {
            let mut kept = vec![];
            for o in report.objects.drain(..) {
                let want = judged.get(&o.oid).cloned().unwrap_or_default();
                if crate::store::lfs_forget_if_unchanged(&c, &o.oid, &want)? {
                    kept.push(o);
                }
            }
            report.objects = kept;
        }
        let doomed: BTreeSet<String> = report.objects.iter().map(|o| o.oid.clone()).collect();
        // Manifests first. If this stops part way, no manifest can name a chunk that has gone;
        // the chunks it named are simply unreferenced, and every pass removes those below.
        if !dry_run {
            for oid in &doomed {
                self.s3.delete(&self.s3.key(&format!("lfs/manifests/{oid}"))).with_context(|| format!("deleting the manifest of {oid} from the store"))?;
            }
        }
        let manifest_keys = self.s3.list(&self.s3.key("lfs/manifests/"))?;
        let mut manifests = BTreeMap::new();
        for key in manifest_keys {
            manifests.insert(key.clone(), self.read_manifest(&key)?);
        }
        let mut named: HashMap<String, usize> = HashMap::new();
        for (key, manifest) in &manifests {
            let oid = key.rsplit('/').next().unwrap_or(key);
            // A dry run leaves the doomed manifests in the store, so leave their chunks out of
            // the count as if their deletes had happened.
            if dry_run && doomed.contains(oid) {
                continue;
            }
            for chunk in &manifest.chunks {
                *named.entry(chunk.hash.clone()).or_default() += 1;
            }
        }
        for obj in self.s3.objects(&self.s3.key("lfs/chunks/"))? {
            let key = obj.key;
            let hash = key.rsplit('/').next().unwrap_or(&key).to_string();
            if named.contains_key(&hash) {
                continue;
            }
            // An upload puts its chunk before its manifest, outside this lock: a young chunk may
            // be one whose manifest is on its way. A store that gives no time (a test's) is old.
            if let Ok(at) = parse_time(&obj.modified)
                && now_at.signed_duration_since(at) < chrono::Duration::from_std(CHUNK_SWEEP_AGE).unwrap() {
                    continue;
                }
            report.chunks.push(GcChunk { hash: hash.clone(), why: "no remaining manifest names it".into() });
            if !dry_run {
                self.s3.delete(&key).with_context(|| format!("deleting chunk {hash} from the store"))?;
            }
        }
        // The cache follows the store, and the claim goes only after the manifest is really gone.
        for o in &report.objects {
            if dry_run {
                continue;
            }
            match std::fs::remove_file(self.cache_path(&o.oid)) {
                Ok(()) => {
                    // The kept size no longer holds: the next put measures the cache again.
                    if let Some(m) = CACHE_BYTES.lock().unwrap().as_mut() {
                        m.remove(&self.cache_dir());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("removing {} from the cache", o.oid)),
            }
        }
        // What this pass removed is status's to report (mf-1l2.5), and only now is it known: a
        // record changed while the pass judged it kept its object, so it was not removed. A dry
        // run removed nothing and records nothing, leaving the last real pass as the one to show.
        if !dry_run {
            crate::store::lfs_gc_record(
                &c,
                &crate::store::LfsGc {
                    at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    objects: report.objects.len() as u64,
                    chunks: report.chunks.len() as u64,
                    claims: report.claims.len() as u64,
                    grace_days: self.cfg.gc_grace_days,
                },
            )?;
        }
        Ok(report)
    }

    /// The bare repos under this data root, in name order: the only ones that can still hold a
    /// reference. A repo directory that is gone drops out, and its claims with it.
    fn repo_dirs(&self) -> anyhow::Result<Vec<(String, PathBuf)>> {
        let mut out = vec![];
        let rd = match std::fs::read_dir(self.root.join("repos")) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(anyhow::Error::from(e)),
        };
        for e in rd.flatten() {
            let p = e.path();
            let Some(name) = p.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".git")) else { continue };
            if !name.starts_with('.') && p.is_dir() {
                out.push((name.to_string(), p));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    fn read_manifest(&self, key: &str) -> anyhow::Result<Manifest> {
        let tmp = self.tmp()?;
        self.s3.get_file(key, tmp.path()).with_context(|| format!("reading {key} from the store"))?;
        serde_json::from_reader(std::fs::File::open(tmp.path())?).with_context(|| format!("parsing {key} from the store"))
    }
}

/// The LFS oids any ref of `repo` reaches, with the size each pointer names: every ref (`--all`,
/// so branches, tags, refs/mf/* and refs/notes/*), one rev-list of their objects, one batch-check
/// for sizes, then only the tiny blobs are read and parsed as pointers.
fn pointers(repo: &Path) -> anyhow::Result<BTreeMap<String, u64>> {
    let out = std::process::Command::new("git").arg("--git-dir").arg(repo).args(["rev-list", "--objects", "--all"]).output().with_context(|| format!("listing the refs of {}", repo.display()))?;
    if !out.status.success() {
        anyhow::bail!("git rev-list --objects --all in {}: {}", repo.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    let mut ids = BTreeSet::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let id = line.split_once(' ').map(|(id, _)| id).unwrap_or(line);
        if !id.is_empty() {
            ids.insert(id.to_string());
        }
    }
    let mut found = BTreeMap::new();
    if ids.is_empty() {
        return Ok(found);
    }
    let input: String = ids.iter().map(|id| format!("{id}\n")).collect();
    let checked = git_with_input(repo, &["cat-file", "--batch-check"], &input)?;
    let mut read = String::new();
    for line in String::from_utf8_lossy(&checked).lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if let [oid, "blob", size] = f[..]
            && size.parse::<u64>().is_ok_and(|n| n < POINTER_MAX) {
                read.push_str(oid);
                read.push('\n');
            }
    }
    if read.is_empty() {
        return Ok(found);
    }
    let out = git_with_input(repo, &["cat-file", "--batch"], &read)?;
    let mut r = std::io::BufReader::new(&out[..]);
    for oid in read.lines() {
        let mut head = String::new();
        use std::io::BufRead;
        r.read_line(&mut head)?;
        let f: Vec<&str> = head.split_whitespace().collect();
        let [got, "blob", size] = f[..] else { continue };
        if got != oid {
            anyhow::bail!("git cat-file answered for {got}, not {oid}");
        }
        let n: usize = size.parse()?;
        let mut body = vec![0u8; n + 1]; // and the newline after a batch object
        r.read_exact(&mut body)?;
        body.truncate(n);
        if let Some(p) = parse_pointer(&body) {
            found.insert(p.oid, p.size);
        }
    }
    Ok(found)
}

/// What `mf repo import` brought of a source's LFS objects (mf-1l2.8), for its answer.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize)]
pub struct Imported {
    /// Objects fetched into the store.
    pub objects: u64,
    pub bytes: u64,
    /// Pointers the source gave no object for, or one past this server's cap: named, and left as
    /// pointers (a `git lfs push --all` from the source brings them later).
    pub missing: Vec<String>,
    /// Why nothing was fetched, when it wasn't (no `[lfs]` here).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The objects now in the store, with the size their pointer names: the caller records them
    /// for the new repo once it is really there (`record_imported`), never before.
    #[serde(skip)]
    pub fetched: Vec<(String, u64)>,
}

/// Bring a source repository's LFS objects with it (mf-1l2.8): every pointer the refs just fetched
/// into `repo` hold is read out of that history, and each object fetched from the source's LFS
/// endpoint -- `<git url>/info/lfs`, as git-lfs asks it, with the credentials the url carries --
/// checked against the size and sha256 its pointer names and put in the store. Nothing is recorded
/// for `name` here: the import is still building its repo out of sight, and a claim faced at a repo
/// the data root doesn't list yet is one a GC pass drops as a gone repo's. `record_imported` does
/// that once the repo is in place.
///
/// The pointers decide what comes: the oid and the size are theirs, and an answer that names an
/// object no pointer holds is ignored (named on stderr), as is an answer's idea of a size. A
/// source that gives no object for a pointer leaves it a pointer, named in the answer (a
/// `git lfs push --all` from the source brings it later), as does one past `max_object_mb`. With
/// no `[lfs]` here there is no store: nothing is fetched, the pointers stay pointers, and the
/// answer says so.
pub fn import_objects(forge: &Forge, name: &str, from: &str, repo: &Path) -> anyhow::Result<Imported> {
    // What the refs hold first: a repo with no pointers needs no store and no note about one.
    let pointers = pointers(repo)?;
    if pointers.is_empty() {
        return Ok(Imported::default());
    }
    let Some(lfs) = Lfs::for_forge(forge).map_err(|e| anyhow::anyhow!("{e:?}"))? else {
        return Ok(Imported { note: Some("LFS is not enabled here ([lfs] in mf.toml): this repo's LFS pointers stay pointers".into()), ..Default::default() });
    };
    let (batch, auth) = source_lfs(from);
    let objects: Vec<serde_json::Value> = pointers.iter().map(|(oid, size)| serde_json::json!({ "oid": oid, "size": size })).collect();
    let mut req = crate::client::agent(&batch)
        .post(&batch)
        .set("Accept", "application/vnd.git-lfs+json")
        .set("Content-Type", "application/vnd.git-lfs+json");
    if let Some(a) = &auth {
        req = req.set("Authorization", a);
    }
    let answer = req.send_json(serde_json::json!({ "operation": "download", "transfers": ["basic"], "objects": objects }));
    let answer = match answer {
        Ok(r) => r,
        Err(ureq::Error::Status(code, r)) => anyhow::bail!("{batch}: HTTP {code}: {}", r.into_string().unwrap_or_default().chars().take(300).collect::<String>()),
        Err(e) => return Err(anyhow::Error::from(e).context(format!("asking {batch} for the source's LFS objects"))),
    };
    let body: serde_json::Value = answer.into_json().context("the source's LFS batch answer")?;
    // What the source answered with, by oid: only a href and its headers are taken from it. The
    // objects fetched are the pointers', at the size each pointer names (mf-1l2.8's review): an
    // answer that names an object no pointer holds can't put it in the store, nor record it.
    let answered: std::collections::HashMap<&str, &serde_json::Value> = body["objects"].as_array().into_iter().flatten().filter_map(|o| o["oid"].as_str().map(|oid| (oid, o))).collect();
    let mut out = Imported::default();
    for (oid, size) in &pointers {
        let Some(o) = answered.get(oid.as_str()) else {
            out.missing.push(oid.clone());
            continue;
        };
        let Some(href) = o["actions"]["download"]["href"].as_str() else {
            if o["error"].is_null() {
                eprintln!("mf: import of {name}: the source gave no download for LFS object {oid}");
            }
            out.missing.push(oid.clone());
            continue;
        };
        if *size > lfs.max_object() {
            eprintln!("mf: import of {name}: LFS object {oid} is {size} bytes, past the {} MiB cap here ([lfs] max_object_mb): left a pointer", lfs.cfg.max_object_mb);
            out.missing.push(oid.clone());
            continue;
        }
        // The action's own headers (a signed link, say), and our credentials only on the source's
        // own host: an href may name another one.
        let header: Vec<(String, String)> = o["actions"]["download"]["header"].as_object().into_iter().flatten().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string()))).collect();
        match lfs.fetch_source_object(&batch, href, oid, *size, auth.as_deref(), &header) {
            Ok(n) => {
                out.objects += 1;
                out.bytes += n;
                out.fetched.push((oid.clone(), n));
            }
            Err(e) => {
                eprintln!("mf: import of {name}: LFS object {oid} from {from}: {e:#}");
                out.missing.push(oid.clone());
            }
        }
    }
    for oid in answered.keys().copied() {
        if !pointers.contains_key(oid) {
            eprintln!("mf: import of {name}: the source answered for LFS object {oid}, which no pointer here names: ignored");
        }
    }
    out.missing.sort();
    out.missing.dedup();
    Ok(out)
}

/// Record the objects an import put in the store as the new repo's (mf-1l2.8): only once the repo
/// is in place, under the lock an upload's record takes, so a GC pass sees the repo's refs and its
/// claims together. A claim recorded while the repo is still `.import-<name>-<pid>.git` names a
/// repo the data root doesn't list, and a pass in that window drops it as a gone repo's, leaving
/// the import without it.
pub fn record_imported(forge: &Forge, name: &str, imported: &Imported) -> anyhow::Result<()> {
    if imported.fetched.is_empty() {
        return Ok(());
    }
    let Some(lfs) = Lfs::for_forge(forge).map_err(|e| anyhow::anyhow!("{e:?}"))? else {
        anyhow::bail!("LFS is not enabled here any more ([lfs] in mf.toml): {name}'s LFS objects are in no store");
    };
    let now = crate::base::now();
    crate::store::with_file_lock(&lfs.gc_lock(), || -> anyhow::Result<()> {
        let c = crate::store::open(&lfs.root)?;
        for (oid, size) in &imported.fetched {
            if crate::store::lfs_held(&c, name, oid)?.is_some() {
                // Held already: recorded again because an import brought it once more.
                crate::store::lfs_touch(&c, oid, &now)?;
                continue;
            }
            crate::store::lfs_record(&c, name, oid, *size, &now)?;
        }
        Ok(())
    })
}

/// The source's LFS batch URL and the credentials its git URL carries, as `mf repo import --from`
/// takes it: `<git url>/info/lfs/objects/batch`, and `user:token@` there as Basic auth (git-lfs's
/// own credentials: the token mf's own LFS endpoint wants is the basic password).
fn source_lfs(from: &str) -> (String, Option<String>) {
    let from = from.trim().trim_end_matches('/');
    let (scheme, rest) = from.split_once("://").unwrap_or(("", from));
    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, format!("/{p}")),
        None => (rest, String::new()),
    };
    let (info, host) = match authority.rsplit_once('@') {
        Some((i, h)) => (Some(i), h),
        None => (None, authority),
    };
    let scheme = if scheme.is_empty() { String::new() } else { format!("{scheme}://") };
    let auth = info.map(|i| format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(i)));
    (format!("{scheme}{host}{path}/info/lfs/objects/batch"), auth)
}

/// `u`'s scheme and host, for a href the source gave relative to it.
fn origin_of(u: &str) -> String {
    match u.split_once("://") {
        Some((s, rest)) => format!("{s}://{}", rest.split('/').next().unwrap_or_default()),
        None => String::new(),
    }
}

/// What one GC pass removed, or would remove with `--dry-run` (mf-1l2.6).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct GcReport {
    pub dry_run: bool,
    pub grace_days: u64,
    pub objects: Vec<GcObject>,
    pub chunks: Vec<GcChunk>,
    pub claims: Vec<GcClaim>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct GcObject {
    pub oid: String,
    pub size: u64,
    pub repos: Vec<String>,
    pub why: String,
    pub cached: bool,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct GcChunk {
    pub hash: String,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct GcClaim {
    pub repo: String,
    pub oid: String,
    pub why: String,
}

impl GcReport {
    /// A short line for a log: what this pass did, or would do.
    pub fn summary(&self) -> String {
        format!(
            "{} {} object(s), {} chunk(s), {} stale claim(s), grace {} day(s)",
            if self.dry_run { "would remove" } else { "removed" },
            self.objects.len(),
            self.chunks.len(),
            self.claims.len(),
            self.grace_days
        )
    }

    /// What would go and why, one line each, for `mf lfs gc` and `--dry-run`.
    pub fn text(&self) -> String {
        let mut lines = vec![];
        for c in &self.claims {
            lines.push(format!("{} claim {} -> {} ({})", if self.dry_run { "would drop" } else { "dropped" }, c.repo, c.oid, c.why));
        }
        for o in &self.objects {
            let cache = if o.cached { if self.dry_run { "; its cache copy would go" } else { "; its cache copy went" } } else { "" };
            lines.push(format!("{} object {} ({} bytes; held by {}{}): {}", if self.dry_run { "would delete" } else { "deleted" }, o.oid, o.size, o.repos.join(", "), cache, o.why));
        }
        for ch in &self.chunks {
            lines.push(format!("{} chunk {} ({})", if self.dry_run { "would delete" } else { "deleted" }, ch.hash, ch.why));
        }
        if lines.is_empty() {
            format!("nothing to remove (grace {} day(s))", self.grace_days)
        } else {
            if self.dry_run {
                lines.push(format!("dry run: nothing was deleted; {}", self.summary()));
            }
            lines.join("\n")
        }
    }
}

/// A GC pass for a command or mf serve's maintenance loop: None when mf.toml has no [lfs].
pub fn gc_pass(root: &crate::config::Root, dry_run: bool) -> anyhow::Result<Option<GcReport>> {
    // A data root without mf.toml (a maintenance run on a test root, or before setup) has no
    // [lfs], just as it has no [backup]: that is not an error for a scheduled pass.
    if !root.config.exists() {
        return Ok(None);
    }
    let Some(lfs) = Lfs::for_root(root).map_err(|e| anyhow::anyhow!("{e:?}"))? else { return Ok(None) };
    Ok(Some(lfs.gc(dry_run)?))
}

/// What `mf lfs status` says (mf-1l2.5): the cache against its cap, the store's totals from mf.db,
/// the last GC pass, and the upload summary (mf-1l2.10).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Status {
    pub cache: CacheUse,
    pub store: StoreTotals,
    pub last_gc: Option<crate::store::LfsGc>,
    /// The last uploads' step times: this process's window, or the last summary another process
    /// (the server) announced. None until an upload has been measured.
    pub uploads: Option<UploadSummary>,
    /// The last weekly scrub's report (mf-9e8.3), from mf.db: the newest backup and the LFS
    /// sample it re-checked, and any failures. None until a scrub has run.
    pub last_scrub: Option<crate::scrub::ScrubReport>,
}

/// One LFS scrub sample's outcome (mf-9e8.3): objects in the store, how many were sampled,
/// verified, and each failure's oid with what failed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LfsScrub {
    pub objects: u64,
    pub sampled: u64,
    pub verified: u64,
    pub failures: Vec<LfsScrubFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LfsScrubFailure {
    pub oid: String,
    pub error: String,
}

/// The whole objects the cache holds and their bytes, and the cap it keeps them under.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct CacheUse {
    pub objects: u64,
    pub bytes: u64,
    pub cap: u64,
}

/// What mf.db records the store holds: each object once, however many repos hold it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct StoreTotals {
    pub objects: u64,
    pub bytes: u64,
}

impl Status {
    /// The human text `mf lfs status` prints: what a person reads at a glance, sizes in their unit.
    pub fn text(&self) -> String {
        let mut out = format!("cache: {} of {} in {} object(s)\n", size(self.cache.bytes), size(self.cache.cap), self.cache.objects);
        out.push_str(&format!("store: {} object(s), {}\n", self.store.objects, size(self.store.bytes)));
        match &self.last_gc {
            None => out.push_str("last gc: never\n"),
            Some(g) => out.push_str(&format!("last gc: {} (grace {} day(s)): removed {} object(s), {} chunk(s), {} stale claim(s)\n", g.at, g.grace_days, g.objects, g.chunks, g.claims)),
        }
        match &self.uploads {
            None => out.push_str("uploads: none measured yet\n"),
            Some(u) => {
                out.push_str(&format!("uploads: last {} upload(s), {} chunk PUT(s), {} manifest PUT(s)\n", u.uploads, u.chunk_puts, u.manifest_puts));
                for (name, s) in [
                    ("read+hash", &u.read_hash),
                    ("compress", &u.compress),
                    ("chunk PUT", &u.chunk_put),
                    ("manifest PUT", &u.manifest_put),
                    ("lock", &u.lock),
                    ("record", &u.record),
                    ("cache", &u.cache),
                ] {
                    out.push_str(&format!("  {name}: {} ms median, {} ms p90\n", s.median_ms, s.p90_ms));
                }
            }
        }
        match &self.last_scrub {
            None => out.push_str("last scrub: never\n"),
            Some(r) => out.push_str(&format!("last scrub: {}\n", r.summary())),
        }
        out
    }
}

/// A byte count as a person reads it: the unit that leaves it under 1024, to one decimal.
fn size(n: u64) -> String {
    let mut v = n as f64;
    for unit in ["bytes", "KiB", "MiB", "GiB", "TiB"] {
        if unit == "TiB" || v < 1024.0 {
            return if unit == "bytes" { format!("{n} bytes") } else { format!("{v:.1} {unit}") };
        }
        v /= 1024.0;
    }
    unreachable!("the units end with TiB")
}

/// `mf lfs status`: None when mf.toml has no [lfs], as for a GC pass.
pub fn status_pass(root: &crate::config::Root) -> anyhow::Result<Option<Status>> {
    if !root.config.exists() {
        return Ok(None);
    }
    let Some(lfs) = Lfs::for_root(root).map_err(|e| anyhow::anyhow!("{e}"))? else { return Ok(None) };
    Ok(Some(lfs.status()?))
}

/// `mf lfs download`: one object a repo holds, from the cache or rebuilt from the store, written to
/// `out`; its size. A restored root checks its store this way (mf-1l2.5).
pub fn download_to(root: &crate::config::Root, repo: &str, oid: &str, out: &Path) -> anyhow::Result<u64> {
    let lfs = Lfs::for_root(root).map_err(|e| anyhow::anyhow!("{e}"))?.ok_or_else(|| anyhow::anyhow!("mf.toml has no [lfs]"))?;
    let (mut f, size) = lfs.download(repo, oid).map_err(|e| anyhow::anyhow!("{e}"))?;
    // Written beside `out` and renamed, so a download that stops part way leaves no half object
    // where a full one is expected.
    if let Some(d) = out.parent() {
        std::fs::create_dir_all(d)?;
    }
    let part = out.with_extension("part");
    std::io::copy(&mut f, &mut std::fs::File::create(&part)?)?;
    std::fs::rename(&part, out)?;
    Ok(size)
}

/// A time in mf.db. A bad one aborts the pass before anything is deleted: never guess that the
/// grace has passed.
fn parse_time(s: &str) -> anyhow::Result<chrono::DateTime<chrono::Utc>> {
    Ok(chrono::DateTime::parse_from_rfc3339(s)
        .with_context(|| format!("parsing the time {s:?} in mf.db"))?
        .with_timezone(&chrono::Utc))
}

/// Run git with many object ids on stdin, collecting its output (one batch process, not one per).
fn git_with_input(repo: &Path, args: &[&str], input: &str) -> anyhow::Result<Vec<u8>> {
    use std::process::Stdio;
    let mut child = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("git {} in {}", args.join(" "), repo.display()))?;
    let mut stdin = child.stdin.take().context("git's stdin")?;
    let bytes = input.as_bytes().to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&bytes));
    let out = child.wait_with_output()?;
    let _ = writer.join();
    if !out.status.success() {
        anyhow::bail!("git {} in {}: {}", args.join(" "), repo.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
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
        Principal { user: "alex".into(), role: Role::Agent, agent: Some("follower".into()), repos: Some(vec!["r".into()]), read_repos: None, expires: None, read_only: true, push: None, no_merge: false }
    }

    /// An LFS store on the fixture's data root, its cache cap set to `cache` bytes.
    fn lfs(f: &crate::testfx::Fx, s3: &crate::testfx::FakeS3, cache: u64) -> Lfs {
        let cfg = lfs_cfg(f, s3);
        let mut l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        l.cache = cache;
        l
    }

    /// The `[lfs]` this fixture's store would have in mf.toml: its cache cap from `cache_gb`,
    /// and the inline cap on (mf-1l2.13's tests, except the one that tests it is off by default).
    fn lfs_cfg(f: &crate::testfx::Fx, s3: &crate::testfx::FakeS3) -> LfsConfig {
        let secret = f.d.path().join("lfs.secret");
        std::fs::write(&secret, "s").unwrap();
        LfsConfig {
            cache_gb: 1,
            max_object_mb: 8,
            gc_grace_days: 14,
            inline_max_kb: INLINE_MAX_KB,
            s3: S3Config { endpoint: s3.url.clone(), bucket: "b".into(), region: "r".into(), prefix: "mf/".into(), access_key_id: "k".into(), secret_file: secret, ca_file: None },
        }
    }

    /// mf.toml with `[lfs]`, for the code that reads it (`mf lfs status`, a maintenance pass).
    fn write_config(f: &crate::testfx::Fx, cfg: &LfsConfig) {
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[lfs]\ncache_gb = {}\nmax_object_mb = {}\ngc_grace_days = {}\ninline_max_kb = {}\n[lfs.s3]\nendpoint = \"{}\"\nbucket = \"{}\"\nregion = \"{}\"\nprefix = \"{}\"\naccess_key_id = \"{}\"\nsecret_file = \"{}\"\n",
                cfg.cache_gb,
                cfg.max_object_mb,
                cfg.gc_grace_days,
                cfg.inline_max_kb,
                cfg.s3.endpoint,
                cfg.s3.bucket,
                cfg.s3.region,
                cfg.s3.prefix,
                cfg.s3.access_key_id,
                cfg.s3.secret_file.display()
            ),
        )
        .unwrap();
    }

    fn upload(l: &Lfs, repo: &str, body: &[u8]) -> String {
        let oid = sha(body);
        l.upload(repo, &oid, body.len() as u64, &mut Cursor::new(body)).unwrap();
        oid
    }

    /// A body just over the inline cap, for the tests that need the chunk-and-manifest form now
    /// that a small object may be carried in its manifest instead (mf-1l2.13).
    fn large(seed: &str) -> Vec<u8> {
        let mut body = seed.as_bytes().to_vec();
        while body.len() <= (INLINE_MAX_KB << 10) as usize {
            body.extend_from_slice(seed.as_bytes());
        }
        body
    }

    fn later(days: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now() + chrono::Duration::days(days)
    }

    fn pointer(body: &[u8]) -> Vec<u8> {
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n", sha(body), body.len()).into_bytes()
    }

    /// A commit in the fixture's work tree adding `body`'s pointer over main, and its sha. It goes
    /// into no repo until `put_ref` does, so a test can make its only ref a branch, a tag or refs/mf.
    fn pointer_commit(f: &crate::testfx::Fx, body: &[u8]) -> String {
        f.git(&["checkout", "-q", "-B", "ptrwork", "main"]);
        std::fs::write(f.d.path().join("w/ptr.bin"), pointer(body)).unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "a pointer"]);
        f.git(&["rev-parse", "HEAD"])
    }

    fn put_ref(f: &crate::testfx::Fx, repo: &str, refname: &str, sha: &str) {
        let bare = f.forge.repo(repo).unwrap();
        let o = std::process::Command::new("git").arg("--git-dir").arg(&bare).args(["fetch", "-q", "-f"]).arg(f.d.path().join("w")).arg(sha).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let o = std::process::Command::new("git").arg("--git-dir").arg(&bare).args(["update-ref", refname, sha]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }

    fn del_ref(f: &crate::testfx::Fx, repo: &str, refname: &str) {
        let bare = f.forge.repo(repo).unwrap();
        let o = std::process::Command::new("git").arg("--git-dir").arg(&bare).args(["update-ref", "-d", refname]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }

    /// An import as `mf repo import` runs it: the objects fetched into the store, then, with the
    /// repo in place (as the fixture's is), recorded for it.
    fn import(f: &crate::testfx::Fx, name: &str, from: &str, repo: &Path) -> Imported {
        let got = import_objects(&f.forge, name, from, repo).unwrap();
        record_imported(&f.forge, name, &got).unwrap();
        got
    }

    fn has_manifest(s3: &crate::testfx::FakeS3, oid: &str) -> bool {
        s3.objects.lock().unwrap().contains_key(&format!("mf/lfs/manifests/{oid}"))
    }

    fn has_chunk(s3: &crate::testfx::FakeS3, hash: &str) -> bool {
        s3.objects.lock().unwrap().contains_key(&format!("mf/{}", chunk_key(hash)))
    }

    fn set_added(f: &crate::testfx::Fx, oid: &str, at: &str) {
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("UPDATE lfs_objects SET added = ?1 WHERE oid = ?2", rusqlite::params![at, oid]).unwrap();
    }

    /// Every manifest left in the store names chunks the store still has: the invariant a crash
    /// between deleting a manifest and its chunks must not break.
    fn every_manifest_names_chunks_that_are_there(s3: &crate::testfx::FakeS3) {
        let o = s3.objects.lock().unwrap();
        let mut seen = 0;
        for (k, v) in o.iter().filter(|(k, _)| k.starts_with("mf/lfs/manifests/")) {
            let m: Manifest = serde_json::from_slice(v).unwrap();
            for c in &m.chunks {
                assert!(o.contains_key(&format!("mf/{}", chunk_key(&c.hash))), "{k} names chunk {} but it is missing: {:?}", c.hash, o.keys().collect::<Vec<_>>());
            }
            seen += 1;
        }
        assert!(seen > 0, "the store still has a manifest to check: {:?}", o.keys().collect::<Vec<_>>());
    }

    /// Called by a GC pass once it has judged what goes, before it deletes anything (its tests).
    type AfterJudging = Box<dyn Fn(&Path) + Send>;
    static AFTER_JUDGING: std::sync::Mutex<Option<AfterJudging>> = std::sync::Mutex::new(None);

    pub(super) fn after_judging(root: &Path) {
        if let Some(f) = AFTER_JUDGING.lock().unwrap().as_ref() {
            f(root);
        }
    }

    fn writer() -> Principal {
        Principal { read_only: false, agent: Some("dev".into()), ..read_only() }
    }

    /// The Lfs an LFS request gets from mf.toml: what `lfs_route` builds for each request.
    fn routed(f: &crate::testfx::Fx) -> Lfs {
        Lfs::for_forge(&f.forge).unwrap().expect("the fixture's mf.toml has [lfs]")
    }

    /// A stand-in for a source repo's LFS endpoint: answers the batch with a download href for the
    /// objects it has, and serves their bytes, recording what mf asked it for and how it came in.
    fn a_source_lfs(has: Vec<(String, Vec<u8>)>) -> (String, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        let asked = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let log = asked.clone();
        let base2 = base.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let auth = req.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("authorization")).map(|h| h.value.as_str().to_string()).unwrap_or_default();
                let mut body = vec![];
                std::io::Read::read_to_end(req.as_reader(), &mut body).unwrap();
                if req.url().ends_with("/objects/batch") {
                    let want: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    log.lock().unwrap().push(serde_json::json!({ "batch": want, "authorization": auth }));
                    let objects: Vec<serde_json::Value> = want["objects"].as_array().unwrap().iter().map(|o| {
                        let oid = o["oid"].as_str().unwrap_or_default();
                        match has.iter().find(|(h, _)| h == oid) {
                            Some((_, bytes)) => serde_json::json!({ "oid": oid, "size": bytes.len(), "actions": { "download": { "href": format!("{base2}/git/src.git/info/lfs/objects/{oid}") } } }),
                            None => serde_json::json!({ "oid": oid, "size": o["size"], "error": { "code": 404, "message": "the source holds no such object" } }),
                        }
                    }).collect();
                    let answer = serde_json::json!({ "transfer": "basic", "objects": objects }).to_string();
                    let _ = req.respond(tiny_http::Response::from_string(answer));
                } else {
                    let oid = req.url().rsplit('/').next().unwrap_or_default().to_string();
                    log.lock().unwrap().push(serde_json::json!({ "download": oid, "authorization": auth }));
                    match has.iter().find(|(h, _)| *h == oid) {
                        Some((_, bytes)) => {
                            let _ = req.respond(tiny_http::Response::from_data(bytes.clone()));
                        }
                        None => {
                            let _ = req.respond(tiny_http::Response::from_string("no").with_status_code(404));
                        }
                    }
                }
            }
        });
        (base, asked)
    }

    #[test]
    fn an_import_brings_the_sources_lfs_objects_into_the_store_for_the_new_repo() {
        // mf-1l2.8: an imported repo's LFS files came along as pointers, with the bytes left behind.
        // The pointers the imported refs hold are fetched from the source's LFS endpoint (the git
        // url's own /info/lfs, with the credentials it carries), checked, stored and recorded.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let body = b"the reference scan a pointer stands for\n".repeat(50);
        let oid = sha(&body);
        let sha_commit = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/main", &sha_commit);
        let (source, asked) = a_source_lfs(vec![(oid.clone(), body.clone())]);
        let got = import(&f, "r", &format!("http://tok:the-token@{}", source.trim_start_matches("http://")), &f.bare);
        assert_eq!(got, Imported { objects: 1, bytes: body.len() as u64, missing: vec![], note: None, fetched: vec![(oid.clone(), body.len() as u64)] }, "{got:?}");
        // It asked the source's LFS for the oid the pointer names, with the url's credentials.
        let said = asked.lock().unwrap().clone();
        assert_eq!(said[0]["batch"]["operation"], "download", "{said:?}");
        assert_eq!(said[0]["batch"]["objects"][0]["oid"], oid.as_str(), "{said:?}");
        assert_eq!(said[0]["authorization"], format!("Basic {}", {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode("tok:the-token")
        }));
        // The repo holds it, and a clone of the import gets the bytes, not the pointer.
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(crate::store::lfs_held(&c, "r", &oid).unwrap(), Some(body.len() as u64), "recorded for the new repo");
        assert!(has_manifest(&s3, &oid), "in the store");
        let l = routed(&f);
        let (mut file, size) = l.download("r", &oid).unwrap();
        let mut out = vec![];
        file.read_to_end(&mut out).unwrap();
        assert_eq!((size, out), (body.len() as u64, body.clone()), "the object rebuilt from the store");
    }

    #[test]
    fn an_import_leaves_a_pointer_whose_object_the_source_lacks_a_pointer_and_names_it() {
        // The source's history can outlive its objects: the import says which it could not get
        // (a `git lfs push --all` from the source brings them later), rather than failing the code.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let body = b"an object the source has lost\n".to_vec();
        let sha_commit = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/main", &sha_commit);
        let (source, _asked) = a_source_lfs(vec![]);
        let got = import(&f, "r", &source, &f.bare);
        assert_eq!((got.objects, got.missing.clone()), (0, vec![sha(&body)]), "{got:?}");
        assert!(!has_manifest(&s3, &sha(&body)));
    }

    #[test]
    fn an_import_hands_the_urls_credentials_to_the_sources_own_host_and_no_other() {
        // The batch's download href can name any host, and the url's user:token is a credential:
        // it goes only to the source's own host, and the action's own header map goes with the href
        // wherever it points (git-lfs's rule). Otherwise a source, or whoever answers for it, is
        // handed the token by naming its own host in the action.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let body = b"an object served from somewhere else\n".repeat(20);
        let oid = sha(&body);
        let sha_commit = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/main", &sha_commit);
        // The other host: it serves the bytes, and records how it was asked.
        let other = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let other_url = format!("http://127.0.0.1:{}", other.server_addr().to_ip().unwrap().port());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let log = seen.clone();
        let bytes = body.clone();
        std::thread::spawn(move || {
            for req in other.incoming_requests() {
                let auth = req.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("authorization")).map(|h| h.value.as_str().to_string());
                let ticket = req.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("x-source-ticket")).map(|h| h.value.as_str().to_string());
                log.lock().unwrap().push(serde_json::json!({ "url": req.url(), "authorization": auth, "ticket": ticket }));
                let _ = req.respond(tiny_http::Response::from_data(bytes.clone()));
            }
        });
        // The source: its batch answers with a href on the other host, with that host's own header.
        let source = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let source_url = format!("http://127.0.0.1:{}", source.server_addr().to_ip().unwrap().port());
        let href = format!("{other_url}/objects/{oid}");
        std::thread::spawn(move || {
            for mut req in source.incoming_requests() {
                let mut b = vec![];
                std::io::Read::read_to_end(req.as_reader(), &mut b).unwrap();
                let want: serde_json::Value = serde_json::from_slice(&b).unwrap();
                let objects: Vec<serde_json::Value> = want["objects"].as_array().unwrap().iter().map(|o| serde_json::json!({
                    "oid": o["oid"], "size": o["size"],
                    "actions": { "download": { "href": href, "header": { "X-Source-Ticket": "tkt" } } },
                })).collect();
                let _ = req.respond(tiny_http::Response::from_string(serde_json::json!({ "transfer": "basic", "objects": objects }).to_string()));
            }
        });
        let from = format!("http://tok:the-token@{}", source_url.trim_start_matches("http://"));
        let got = import(&f, "r", &from, &f.bare);
        assert_eq!((got.objects, got.missing.len()), (1, 0), "the object came even without our credentials: {got:?}");
        let said = seen.lock().unwrap().clone();
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(said[0]["authorization"], serde_json::Value::Null, "no Authorization to a host that isn't the source's: {said:?}");
        assert_eq!(said[0]["ticket"], "tkt", "the action's own header goes: {said:?}");
    }

    #[test]
    fn an_import_with_no_lfs_here_fetches_nothing_and_says_so() {
        let f = crate::testfx::fx();
        // mf.toml without [lfs]: there is no store to put an object in.
        std::fs::write(&f.forge.root.config, "[serve]\nlisten = \"127.0.0.1:0\"\n").unwrap();
        let body = b"nothing to store it in\n".to_vec();
        let sha_commit = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/main", &sha_commit);
        let got = import(&f, "r", "http://127.0.0.1:9/git/src.git", &f.bare);
        assert!(got.note.as_deref().unwrap_or_default().contains("LFS is not enabled"), "{got:?}");
        assert_eq!((got.objects, got.missing.len()), (0, 0));
    }

    #[test]
    fn an_import_takes_its_objects_from_the_pointers_not_from_the_sources_answer() {
        // The batch's answer is the source's word about what it has: before, mf fetched every oid
        // it named, at the size it named, so a source could put objects no pointer holds in the
        // store and claim them for the new repo. The pointers decide now: which objects come, and
        // what size they must be, so an answer's own sizes decide nothing.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        // Two pointers in one commit: one the source has, one it names but serves short.
        let body = b"the object a pointer names\n".repeat(30);
        let short = b"an object the source serves in part\n".repeat(10);
        let (oid, short_oid) = (sha(&body), sha(&short));
        let extra = b"an object no pointer here names\n".to_vec();
        let extra_oid = sha(&extra);
        f.git(&["checkout", "-q", "-B", "ptrwork", "main"]);
        std::fs::write(f.d.path().join("w/a.bin"), pointer(&body)).unwrap();
        std::fs::write(f.d.path().join("w/b.bin"), pointer(&short)).unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "two pointers"]);
        let sha_commit = f.git(&["rev-parse", "HEAD"]);
        put_ref(&f, "r", "refs/heads/main", &sha_commit);
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        let served = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let log = served.clone();
        let (b1, b2, x) = (body.clone(), short.clone(), extra.clone());
        let (o2, x2) = (short_oid.clone(), extra_oid.clone());
        let base2 = base.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut b = vec![];
                std::io::Read::read_to_end(req.as_reader(), &mut b).unwrap();
                let url = req.url().to_string();
                log.lock().unwrap().push(url.clone());
                if url.ends_with("/objects/batch") {
                    let want: serde_json::Value = serde_json::from_slice(&b).unwrap();
                    // Every object it was asked for at a size of its own choosing, and one more.
                    let mut objects: Vec<serde_json::Value> = want["objects"].as_array().unwrap().iter().map(|o| serde_json::json!({
                        "oid": o["oid"], "size": 1,
                        "actions": { "download": { "href": format!("{base2}/objects/{}", o["oid"].as_str().unwrap_or_default()) } },
                    })).collect();
                    objects.push(serde_json::json!({ "oid": x2, "size": x2.len(), "actions": { "download": { "href": format!("{base2}/objects/{x2}") } } }));
                    let _ = req.respond(tiny_http::Response::from_string(serde_json::json!({ "transfer": "basic", "objects": objects }).to_string()));
                } else {
                    let want = url.rsplit('/').next().unwrap_or_default().to_string();
                    // The one it has in full, the other one byte, the one nobody asked for in full.
                    let bytes = if want == o2 { vec![b2[0]] } else if want == x2 { x.clone() } else { b1.clone() };
                    let _ = req.respond(tiny_http::Response::from_data(bytes));
                }
            }
        });
        let got = import(&f, "r", &base, &f.bare);
        assert_eq!((got.objects, got.bytes), (1, body.len() as u64), "only the pointer's object came: {got:?}");
        assert_eq!(got.missing.clone(), vec![short_oid.clone()], "the one the source served short is named: {got:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(crate::store::lfs_held(&c, "r", &oid).unwrap(), Some(body.len() as u64), "at the pointer's size, not the answer's 1");
        assert_eq!(crate::store::lfs_held(&c, "r", &extra_oid).unwrap(), None, "an object no pointer names is not recorded");
        assert!(!has_manifest(&s3, &extra_oid), "nor put in the store");
        assert!(!has_manifest(&s3, &short_oid), "a short body is not stored for its pointer");
        let asked = served.lock().unwrap().clone();
        assert!(!asked.iter().any(|u| u.ends_with(&format!("/objects/{extra_oid}"))), "nor fetched: {asked:?}");
    }

    /// A repo as an import builds it, out of sight: a bare dir the data root doesn't list, holding
    /// one commit's refs.
    fn an_import_dir(f: &crate::testfx::Fx, name: &str, sha: &str) -> PathBuf {
        let tmp = f.forge.root.repos_dir().join(format!(".import-{name}-{}.git", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let o = std::process::Command::new("git").args(["init", "-q", "--bare"]).arg(&tmp).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let o = std::process::Command::new("git").arg("--git-dir").arg(&tmp).args(["fetch", "-q", "-f"]).arg(f.d.path().join("w")).arg(sha).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let o = std::process::Command::new("git").arg("--git-dir").arg(&tmp).args(["update-ref", "refs/heads/main", sha]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        tmp
    }

    #[test]
    fn a_gc_pass_between_an_imports_fetch_and_its_move_keeps_its_claims() {
        // An import builds its repo out of sight (.import-<name>-<pid>.git), and the data root
        // lists no repo `name` until it is moved into place. A claim recorded before that names a
        // repo that isn't there: a GC pass takes it for a gone repo's and drops it, and the import
        // lands without it. So the objects are fetched first and claimed once the repo is there.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let body = b"an object two repos hold\n".repeat(30);
        let oid = sha(&body);
        let sha_commit = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/main", &sha_commit);
        // A live repo already holds and reaches it, so a pass takes the oid as referenced and drops
        // the claims of the repos it doesn't list.
        let l = routed(&f);
        assert_eq!(upload(&l, "r", &body), oid);
        let tmp = an_import_dir(&f, "imp", &sha_commit);
        let (source, _asked) = a_source_lfs(vec![(oid.clone(), body.clone())]);
        let got = import_objects(&f.forge, "imp", &source, &tmp).unwrap();
        assert_eq!(got.objects, 1, "fetched into the store: {got:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(crate::store::lfs_held(&c, "imp", &oid).unwrap(), None, "nothing claimed for a repo that isn't there yet");
        // The pass that would drop such a claim, in the window before the move.
        assert!(l.gc(false).unwrap().claims.iter().all(|c| c.repo != "imp"));
        // The move, then the claims, as `mf repo import` does it.
        let path = f.forge.root.repo_path("imp").unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        record_imported(&f.forge, "imp", &got).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(crate::store::lfs_held(&c, "imp", &oid).unwrap(), Some(body.len() as u64), "recorded once the repo is in place");
        // And a pass now keeps it: the repo is there and its main reaches the pointer.
        let report = l.gc(false).unwrap();
        assert!(report.claims.is_empty(), "no claim dropped: {report:?}");
        assert_eq!(crate::store::lfs_held(&c, "imp", &oid).unwrap(), Some(body.len() as u64), "the claim is still there after a pass");
    }

    #[test]
    fn the_sources_lfs_url_is_its_own_info_lfs_with_the_urls_credentials() {
        assert_eq!(source_lfs("https://home1.local:20000/git/x.git"), ("https://home1.local:20000/git/x.git/info/lfs/objects/batch".into(), None));
        assert_eq!(source_lfs("https://home1.local:20000/git/x.git/"), ("https://home1.local:20000/git/x.git/info/lfs/objects/batch".into(), None));
        let (url, auth) = source_lfs("https://alex:abc@example.test/git/x.git");
        assert_eq!(url, "https://example.test/git/x.git/info/lfs/objects/batch");
        use base64::Engine;
        assert_eq!(auth, Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode("alex:abc"))), "the token is basic's password, as mf's own endpoint takes it");
        assert_eq!(origin_of("https://h:1/git/x.git/info/lfs/objects/batch"), "https://h:1");
    }

    #[test]
    fn two_uploads_in_a_row_reuse_one_connection_to_the_store() {
        // mf-1l2.11: each request builds an Lfs, and the client behind it is this process's for
        // the config, so its keeping-alive connection carries the next request's PUTs too, rather
        // than a new TCP connection (and, against B2, a new TLS handshake) for every object.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::counting_fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        for body in [b"the first object".as_slice(), b"the second object".as_slice()] {
            upload(&routed(&f), "r", body);
        }
        assert_eq!(s3.puts.load(Ordering::SeqCst), 2, "each small object is one PUT, its manifest carrying it (mf-1l2.13)");
        assert_eq!(s3.connections.load(Ordering::SeqCst), 1, "one connection carried every PUT; a client per request would have opened one for each");
    }

    #[test]
    fn a_changed_store_config_builds_a_new_client() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::counting_fake_s3();
        let mut cfg = lfs_cfg(&f, &s3);
        write_config(&f, &cfg);
        upload(&routed(&f), "r", b"before the change");
        upload(&routed(&f), "r", b"still before the change");
        assert_eq!(s3.connections.load(Ordering::SeqCst), 1, "the same config's client was reused");
        // mf.toml is re-read per request: a changed [lfs.s3] names a different store namespace,
        // and must not keep being served by the old config's client and pool.
        cfg.s3.prefix = "changed/".into();
        write_config(&f, &cfg);
        let body = b"after the change";
        upload(&routed(&f), "r", body);
        let manifest = format!("changed/lfs/manifests/{}", sha(body));
        let keys: Vec<String> = s3.objects.lock().unwrap().keys().cloned().collect();
        assert!(keys.iter().any(|k| k == &manifest), "written under the changed prefix: {keys:?}");
        assert_eq!(s3.connections.load(Ordering::SeqCst), 2, "the changed config built a client, not reused the old one: its pool starts empty, so the PUTs need a connection");
    }

    #[test]
    fn twelve_parallel_uploads_keep_their_connections_for_the_next_batch() {
        // ureq keeps one idle connection per host by default: after twelve uploads at once, the
        // next twelve would handshake eleven times more. The store's client keeps 32, and this
        // store answers only when all twelve requests of a batch wait, so every connection is
        // checked out at once and the count shows what the pool kept (mf-1l2.11).
        let f = crate::testfx::fx();
        let s3 = crate::testfx::holding_fake_s3(12);
        write_config(&f, &lfs_cfg(&f, &s3));
        let batch = |start: usize| {
            let root = f.forge.root.clone();
            let hs: Vec<_> = (0..12)
                .map(|i| {
                    let root = root.clone();
                    std::thread::spawn(move || {
                        let body = format!("object {start} of the batch: {i}");
                        let forge = Forge::new(root);
                        upload(&Lfs::for_forge(&forge).unwrap().unwrap(), "r", body.as_bytes());
                    })
                })
                .collect();
            for h in hs {
                h.join().unwrap();
            }
        };
        batch(0);
        assert_eq!(s3.connections.load(Ordering::SeqCst), 12, "twelve uploads at once opened twelve connections");
        batch(12);
        assert_eq!(s3.connections.load(Ordering::SeqCst), 12, "the second batch reused all twelve; one idle per host would have opened eleven more");
    }

    #[test]
    fn an_object_a_push_brings_back_while_a_pass_runs_is_kept() {
        // A pass judges an object unreferenced past the grace; before it deletes it, a batch for
        // a push that brings it back finds it held (so sends nothing). It must stay: the pushed
        // pointer would otherwise name an object the store just lost (mf-1l2.6).
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("brought back by a push\n");
        let oid = upload(&l, "r", &body);
        let mine = f.forge.root.dir.clone();
        let (oid2, size) = (oid.clone(), body.len());
        let l2 = lfs(&f, &s3, 1 << 20);
        *AFTER_JUDGING.lock().unwrap() = Some(Box::new(move |root| {
            if root == mine.as_path() {
                let b = serde_json::json!({ "operation": "upload", "objects": [{ "oid": oid2, "size": size }] });
                let v = l2.batch(&writer(), "r", "http://mf", &b).unwrap();
                assert!(v["objects"][0]["actions"].is_null(), "held: nothing to send: {v}");
            }
        }));
        let r = l.gc_at(later(15), false);
        *AFTER_JUDGING.lock().unwrap() = None;
        let r = r.unwrap();
        assert!(r.objects.is_empty(), "kept: {}", r.text());
        assert!(has_manifest(&s3, &oid) && has_chunk(&s3, &oid), "still in the store");
        assert_eq!(l.held("r", &oid).unwrap(), Some(body.len() as u64), "still the repo's");
        let (mut f2, n) = l.download("r", &oid).unwrap();
        let mut got = vec![];
        std::io::Read::read_to_end(&mut f2, &mut got).unwrap();
        assert_eq!((got, n), (body.clone(), body.len() as u64));
    }

    #[test]
    fn uploading_an_object_the_repo_holds_marks_it_seen() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"uploaded twice\n".to_vec();
        let oid = upload(&l, "r", &body);
        let seen = || crate::store::lfs_objects(&crate::store::open(&f.forge.root.dir).unwrap()).unwrap().into_iter().find(|r| r.oid == oid).unwrap().seen;
        assert_eq!(seen(), None);
        upload(&l, "r", &body);
        assert!(seen().is_some(), "a second upload means a push of it is coming");
    }

    #[test]
    fn a_record_changed_since_it_was_judged_is_not_dropped() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let oid = upload(&l, "r", b"judged, then seen\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let judged: Vec<(String, String, Option<String>)> = crate::store::lfs_objects(&c).unwrap().into_iter().filter(|r| r.oid == oid).map(|r| (r.repo, r.added, r.seen)).collect();
        crate::store::lfs_touch(&c, &oid, "2026-12-11T00:00:00Z").unwrap();
        assert!(!crate::store::lfs_forget_if_unchanged(&c, &oid, &judged).unwrap(), "changed: kept");
        let now: Vec<(String, String, Option<String>)> = crate::store::lfs_objects(&c).unwrap().into_iter().filter(|r| r.oid == oid).map(|r| (r.repo, r.added, r.seen)).collect();
        assert!(crate::store::lfs_forget_if_unchanged(&c, &oid, &now).unwrap(), "unchanged: dropped");
        assert_eq!(l.held("r", &oid).unwrap(), None);
    }

    #[test]
    fn uploads_write_the_store_outside_the_gc_lock() {
        // Under the lock they went one at a time (0.9 MB/s for pen's references, 2026-12-11): an
        // upload's chunk and manifest reach the store while another holds the lock, and only its
        // record waits for it.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("written while the lock is held\n");
        let oid = sha(&body);
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let lock = l.gc_lock();
        std::thread::scope(|sc| {
            sc.spawn(move || {
                crate::store::with_file_lock(&lock, || -> anyhow::Result<()> {
                    held_tx.send(()).unwrap();
                    let _ = go_rx.recv_timeout(std::time::Duration::from_secs(30));
                    Ok(())
                })
                .unwrap();
            });
            held_rx.recv().unwrap();
            let up = sc.spawn(|| l.upload("r", &oid, body.len() as u64, &mut Cursor::new(&body)).unwrap());
            let t = std::time::Instant::now();
            while !has_manifest(&s3, &oid) {
                assert!(t.elapsed() < std::time::Duration::from_secs(10), "the store was written while the lock was held");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(has_chunk(&s3, &oid));
            assert_eq!(l.held("r", &oid).unwrap(), None, "the record waits for the lock");
            go_tx.send(()).unwrap();
            up.join().unwrap();
        });
        assert_eq!(l.held("r", &oid).unwrap(), Some(body.len() as u64));
    }

    #[test]
    fn a_chunk_no_manifest_names_yet_survives_a_pass_while_it_is_young() {
        // An upload puts its chunk, then its manifest, outside the lock: a pass between them must
        // not take the chunk.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let key = "mf/lfs/chunks/ab/cd/abcdef-a-chunk-on-its-way";
        s3.objects.lock().unwrap().insert(key.into(), b"bytes".to_vec());
        let r = l.gc_at(chrono::Utc::now(), false).unwrap();
        assert!(r.chunks.is_empty() && s3.objects.lock().unwrap().contains_key(key), "young: kept ({})", r.text());
        let r = l.gc_at(later(2), false).unwrap();
        assert_eq!(r.chunks.len(), 1, "a day on, still named by nothing: swept");
        assert!(!s3.objects.lock().unwrap().contains_key(key));
    }

    #[test]
    fn an_unreferenced_object_past_the_grace_goes_completely() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("nobody refers to these bytes\n");
        let oid = upload(&l, "r", &body);
        assert!(l.cache_path(&oid).exists());
        let r = l.gc_at(later(15), false).unwrap();
        assert_eq!(r.objects.iter().map(|o| o.oid.as_str()).collect::<Vec<_>>(), [oid.as_str()], "{}", r.text());
        assert!(!has_manifest(&s3, &oid), "the manifest went");
        assert!(!has_chunk(&s3, &oid), "its only chunk went");
        assert!(!l.cache_path(&oid).exists(), "the cache copy went");
        assert_eq!(l.held("r", &oid).unwrap(), None, "the repo's record went");
    }

    #[test]
    fn an_object_on_any_ref_stays() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let kinds = ["refs/heads/live", "refs/tags/v1", "refs/mf/reviews/1", "refs/notes/ci"];
        let bodies: Vec<Vec<u8>> = kinds.iter().map(|kind| large(&format!("on {kind}\n"))).collect();
        let oids: Vec<String> = kinds.iter().copied().zip(&bodies).map(|(kind, body)| {
            let oid = upload(&l, "r", body);
            let sha = pointer_commit(&f, body);
            put_ref(&f, "r", kind, &sha);
            if kind != "refs/heads/live" {
                // The commit is reachable only from the ref under test, not also a branch.
                del_ref(&f, "r", "refs/heads/ptrwork");
            }
            oid
        }).collect();
        let at = later(15);
        let r = l.gc_at(at, false).unwrap();
        assert!(r.objects.is_empty(), "nothing goes while a ref reaches it: {}", r.text());
        for oid in &oids {
            assert!(has_manifest(&s3, oid), "{oid} stayed");
            assert!(has_chunk(&s3, oid), "{oid}'s chunk stayed");
            assert!(l.cache_path(oid).exists(), "{oid} stayed cached");
            assert_eq!(l.held("r", oid).unwrap(), Some(bodies[oids.iter().position(|x| x == oid).unwrap()].len() as u64));
        }
        // Each pass that found a ref records it, so the grace runs from then.
        let seen = crate::store::lfs_objects(&crate::store::open(&f.forge.root.dir).unwrap()).unwrap();
        assert!(seen.iter().all(|r| r.seen.as_deref() == Some(at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true).as_str())), "{seen:?}");
    }

    #[test]
    fn an_upload_within_the_grace_stays_though_unreferenced() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("too new to delete\n");
        let oid = upload(&l, "r", &body);
        let r = l.gc_at(chrono::Utc::now(), false).unwrap();
        assert!(r.objects.is_empty() && r.chunks.is_empty(), "{}", r.text());
        assert!(has_manifest(&s3, &oid) && has_chunk(&s3, &oid) && l.cache_path(&oid).exists());
        assert_eq!(l.held("r", &oid).unwrap(), Some(body.len() as u64));
        // The same object, after its grace, does go: the upload time is what held it.
        let r = l.gc_at(later(15), false).unwrap();
        assert_eq!(r.objects.len(), 1, "{}", r.text());
        assert!(!has_manifest(&s3, &oid) && !has_chunk(&s3, &oid));
        assert_eq!(l.held("r", &oid).unwrap(), None);
    }

    #[test]
    fn two_repos_keep_an_object_until_neither_references_it() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        f.forge.repo_create(&f.owner, "other").unwrap();
        let body = large("shared by two repos\n");
        let oid = upload(&l, "r", &body);
        upload(&l, "other", &body);
        // Old enough that the grace would allow it, but one repo's ref is enough to keep it.
        set_added(&f, &oid, &(chrono::Utc::now() - chrono::Duration::days(20)).to_rfc3339());
        let sha = pointer_commit(&f, &body);
        put_ref(&f, "other", "refs/heads/main", &sha);
        let at = chrono::Utc::now();
        assert!(l.gc_at(at, false).unwrap().objects.is_empty(), "other holds it, though r does not");
        put_ref(&f, "r", "refs/heads/hold", &sha);
        del_ref(&f, "other", "refs/heads/main");
        assert!(l.gc_at(at + chrono::Duration::days(15), false).unwrap().objects.is_empty(), "r holds it, though other does not");
        del_ref(&f, "r", "refs/heads/hold");
        let r = l.gc_at(at + chrono::Duration::days(30), false).unwrap();
        assert_eq!(r.objects.iter().map(|o| o.oid.as_str()).collect::<Vec<_>>(), [oid.as_str()], "{}", r.text());
        assert!(!has_manifest(&s3, &oid) && !has_chunk(&s3, &oid));
        assert_eq!(l.held("r", &oid).unwrap(), None);
        assert_eq!(l.held("other", &oid).unwrap(), None);
    }

    #[test]
    fn a_deleted_repo_drops_its_claim() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        f.forge.repo_create(&f.owner, "other").unwrap();
        let body = b"claimed by a repo that goes\n".repeat(20);
        let oid = upload(&l, "r", &body);
        upload(&l, "other", &body);
        let sha = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/live", &sha);
        std::fs::remove_dir_all(f.forge.root.repo_path("other").unwrap()).unwrap();
        let r = l.gc_at(later(15), false).unwrap();
        assert_eq!(r.claims.iter().map(|c| (c.repo.as_str(), c.oid.as_str())).collect::<Vec<_>>(), [("other", oid.as_str())], "{}", r.text());
        assert!(r.objects.is_empty(), "r still references it");
        let rows = crate::store::lfs_objects(&crate::store::open(&f.forge.root.dir).unwrap()).unwrap();
        assert_eq!(rows.iter().map(|r| (r.repo.as_str(), r.oid.as_str())).collect::<Vec<_>>(), [("r", oid.as_str())], "the missing repo's claim went");
    }

    #[test]
    fn a_chunk_shared_by_two_manifests_stays_when_one_goes() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let kept = large("the object that stays\n");
        let kept_oid = upload(&l, "r", &kept);
        let commit = pointer_commit(&f, &kept);
        put_ref(&f, "r", "refs/heads/live", &commit);
        // A second manifest naming the first object's chunk, as FastCDC's later shared chunks will.
        let gone_oid = sha(b"the object that goes");
        let m: Manifest = serde_json::from_slice(&s3.objects.lock().unwrap()[&format!("mf/lfs/manifests/{kept_oid}")]).unwrap();
        let other = Manifest { oid: gone_oid.clone(), size: m.size, chunks: m.chunks.clone(), inline: None };
        s3.objects.lock().unwrap().insert(format!("mf/lfs/manifests/{gone_oid}"), serde_json::to_vec(&other).unwrap());
        set_added(&f, &gone_oid, &(chrono::Utc::now() - chrono::Duration::days(20)).to_rfc3339());
        crate::store::lfs_record(&crate::store::open(&f.forge.root.dir).unwrap(), "r", &gone_oid, m.size, &(chrono::Utc::now() - chrono::Duration::days(20)).to_rfc3339()).unwrap();
        let r = l.gc_at(later(15), false).unwrap();
        assert_eq!(r.objects.iter().map(|o| o.oid.as_str()).collect::<Vec<_>>(), [gone_oid.as_str()], "{}", r.text());
        assert!(!has_manifest(&s3, &gone_oid), "the unreferenced manifest went");
        assert!(has_manifest(&s3, &kept_oid), "the referenced one stayed");
        assert!(has_chunk(&s3, &kept_oid), "the chunk both named stayed for the one that remains");
        assert!(r.chunks.is_empty(), "no chunk left alone: {}", r.text());
        assert_eq!(l.held("r", &kept_oid).unwrap(), Some(kept.len() as u64));
        assert_eq!(l.held("r", &gone_oid).unwrap(), None);
    }

    #[test]
    fn a_dry_run_lists_what_the_real_pass_deletes_and_deletes_nothing() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let kept = large("still on a branch\n");
        let kept_oid = upload(&l, "r", &kept);
        let sha = pointer_commit(&f, &kept);
        put_ref(&f, "r", "refs/heads/live", &sha);
        let gone = large("nothing reaches this\n");
        let gone_oid = upload(&l, "r", &gone);
        let at = later(15);
        let would = l.gc_at(at, true).unwrap();
        assert_eq!(would.objects.iter().map(|o| o.oid.as_str()).collect::<Vec<_>>(), [gone_oid.as_str()], "{}", would.text());
        assert_eq!(would.chunks.iter().map(|c| c.hash.as_str()).collect::<Vec<_>>(), [gone_oid.as_str()], "{}", would.text());
        assert!(would.text().contains("would delete object") && would.text().contains("nothing was deleted"), "{}", would.text());
        // Nothing moved: manifest, chunk, cache and the claim are all still there.
        assert!(has_manifest(&s3, &gone_oid) && has_chunk(&s3, &gone_oid) && l.cache_path(&gone_oid).exists());
        assert_eq!(l.held("r", &gone_oid).unwrap(), Some(gone.len() as u64));
        let did = l.gc_at(at, false).unwrap();
        assert_eq!(would.objects, did.objects, "the dry run listed the same objects");
        assert_eq!(would.chunks, did.chunks, "and the same chunks");
        assert!(!has_manifest(&s3, &gone_oid) && !has_chunk(&s3, &gone_oid) && !l.cache_path(&gone_oid).exists());
        assert_eq!(l.held("r", &gone_oid).unwrap(), None);
        assert!(has_manifest(&s3, &kept_oid) && has_chunk(&s3, &kept_oid) && l.cache_path(&kept_oid).exists());
        assert_eq!(l.held("r", &kept_oid).unwrap(), Some(kept.len() as u64));
    }

    #[test]
    fn a_crash_between_the_manifest_and_its_chunks_leaves_no_manifest_naming_a_missing_chunk() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let kept = large("the object that stays\n");
        let kept_oid = upload(&l, "r", &kept);
        let sha = pointer_commit(&f, &kept);
        put_ref(&f, "r", "refs/heads/live", &sha);
        let gone = large("the object whose chunks cannot go\n");
        let gone_oid = upload(&l, "r", &gone);
        let at = later(15);
        *s3.fail_delete.lock().unwrap() = Some("mf/lfs/chunks/".into());
        let e = l.gc_at(at, false).unwrap_err();
        assert!(format!("{e:#}").contains("deleting chunk"), "{e:#}");
        assert!(!has_manifest(&s3, &gone_oid), "its manifest went first");
        assert!(has_chunk(&s3, &gone_oid), "its chunk is an orphan, not a missing chunk");
        every_manifest_names_chunks_that_are_there(&s3);
        // The next pass removes what the crash left, and still keeps the referenced object whole.
        *s3.fail_delete.lock().unwrap() = None;
        l.gc_at(at, false).unwrap();
        assert!(!has_chunk(&s3, &gone_oid), "the orphan chunk went");
        every_manifest_names_chunks_that_are_there(&s3);
        assert!(has_manifest(&s3, &kept_oid) && has_chunk(&s3, &kept_oid));
        assert_eq!(l.held("r", &kept_oid).unwrap(), Some(kept.len() as u64));
        assert_eq!(l.held("r", &gone_oid).unwrap(), None);
    }

    #[test]
    fn the_lfs_gc_command_takes_a_dry_run_and_a_root() {
        use clap::Parser;
        let cli = crate::Cli::try_parse_from(["mf", "lfs", "gc", "--dry-run", "--root", "/data"]).unwrap();
        match cli.cmd {
            crate::Cmd::Lfs { cmd: crate::LfsCmd::Gc { dry_run, root, .. } } => {
                assert!(dry_run);
                assert_eq!(root.as_deref(), Some(std::path::Path::new("/data")));
            }
            _ => panic!("mf lfs gc is a command"),
        }
    }

    #[test]
    fn the_maintenance_pass_runs_lfs_gc_too() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        write_config(&f, &lfs_cfg(&f, &s3));
        let body = large("old and unreferenced\n");
        let oid = upload(&l, "r", &body);
        set_added(&f, &oid, &(chrono::Utc::now() - chrono::Duration::days(20)).to_rfc3339());
        let said = crate::maintenance::run_once(&f.forge.root, &crate::maintenance::MaintenanceConfig { every_hours: 24, prune_days: 0 }).unwrap();
        assert!(said.contains("lfs: removed 1 object(s)"), "{said}");
        // Its chunk is younger than CHUNK_SWEEP_AGE: it goes with the first pass after that.
        assert!(!has_manifest(&s3, &oid) && has_chunk(&s3, &oid) && !l.cache_path(&oid).exists());
        assert_eq!(l.held("r", &oid).unwrap(), None);
    }

    #[test]
    fn status_says_the_cache_against_its_cap_the_stores_totals_and_the_last_gc() {
        // mf-1l2.5: what the cache holds against the cap it must stay under, what the store holds
        // (one object once, from mf.db's records, not a listing), and the last GC pass's outcome.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_cfg(&f, &s3);
        write_config(&f, &cfg);
        let l = lfs(&f, &s3, 1 << 20);
        let one = large("one object, held by one repo\n");
        let shared = large("the object both repos hold\n");
        let one_oid = upload(&l, "r", &one);
        upload(&l, "r", &shared);
        f.forge.repo_create(&f.owner, "other").unwrap();
        upload(&l, "other", &shared);
        let st = status_pass(&f.forge.root).unwrap().unwrap();
        assert_eq!((st.store.objects, st.store.bytes), (2, (one.len() + shared.len()) as u64), "an object two repos hold is one object in the store: {}", st.text());
        assert_eq!((st.cache.objects, st.cache.bytes, st.cache.cap), (2, (one.len() + shared.len()) as u64, cfg.cache_gb << 30), "{}", st.text());
        assert_eq!(st.last_gc, None);
        assert!(st.text().contains("last gc: never"), "{}", st.text());
        // A `.part` is a cache_put that crashed; make_room leaves it out of the cap's count, so the
        // status does too.
        std::fs::write(l.cache_path(&one_oid).with_extension("part"), b"half an object").unwrap();
        assert_eq!(status_pass(&f.forge.root).unwrap().unwrap().cache.bytes, (one.len() + shared.len()) as u64);
        // The store's totals are mf.db's, so status answers with the store unreachable. (A port
        // nothing listens on: a listing would fail rather than this quietly using the records.)
        let live = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = live.local_addr().unwrap().port();
        drop(live);
        let mut down = cfg.clone();
        down.s3.endpoint = format!("http://127.0.0.1:{port}");
        write_config(&f, &down);
        assert_eq!(status_pass(&f.forge.root).unwrap().unwrap().store, st.store, "the store was not asked");
        write_config(&f, &cfg);
        // A dry run removes nothing and is not the last pass status reports.
        assert!(l.gc_at(later(15), true).unwrap().dry_run);
        assert_eq!(status_pass(&f.forge.root).unwrap().unwrap().last_gc, None);
        // A real pass records when it ran and what it removed; the totals follow it.
        let before = chrono::Utc::now() - chrono::Duration::seconds(1);
        let r = l.gc_at(later(15), false).unwrap();
        assert_eq!(r.objects.len(), 2, "{}", r.text());
        let st = status_pass(&f.forge.root).unwrap().unwrap();
        let g = st.last_gc.clone().expect("the pass was recorded");
        assert_eq!((g.objects, g.chunks, g.claims, g.grace_days), (2, 2, 0, cfg.gc_grace_days), "{}", st.text());
        assert!(chrono::DateTime::parse_from_rfc3339(&g.at).unwrap() >= before, "when it ran: {}", g.at);
        assert_eq!((st.store.objects, st.store.bytes, st.cache.objects, st.cache.bytes), (0, 0, 0, 0), "it removed what the pass recorded: {}", st.text());
        assert!(st.text().contains("last gc: ") && st.text().contains("removed 2 object(s)"), "{}", st.text());
    }

    #[test]
    fn a_few_uploads_leave_a_summary_with_every_step_and_their_puts() {
        // mf-1l2.10: the last uploads' time split, so the next bottleneck is measured, not guessed.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let l = lfs(&f, &s3, 1 << 20);
        for i in 0..3 {
            // One large object (a chunk PUT and a manifest PUT) and two small ones (inlined in
            // their manifests): the summary counts both forms' PUTs (mf-1l2.13).
            let body = if i == 0 { large("object for the summary\n") } else { format!("object {i} for the summary\n").repeat(20).into_bytes() };
            upload(&l, "r", &body);
        }
        let u = status_pass(&f.forge.root).unwrap().unwrap().uploads.expect("three uploads were measured");
        assert_eq!((u.uploads, u.chunk_puts, u.manifest_puts), (3, 1, 3), "each upload is counted, with its chunk PUTs and its manifest PUT: the large one has both, the small ones only a manifest");
        // Every step has a median and a p90 over the window, and each reads as a time a local store
        // and tiny bodies could take: not a missing value, and not a minute for one small object.
        for (name, s) in [
            ("read+hash", u.read_hash),
            ("compress", u.compress),
            ("chunk PUT", u.chunk_put),
            ("manifest PUT", u.manifest_put),
            ("lock", u.lock),
            ("record", u.record),
            ("cache", u.cache),
        ] {
            assert!(s.median_ms <= s.p90_ms, "{name}: the p90 is at or past the median: {s:?}");
            assert!(s.p90_ms < 60_000, "{name}: a fake store and tiny bodies take milliseconds: {s:?}");
        }
    }

    #[test]
    fn the_upload_summary_line_goes_out_at_the_hundredth_upload_and_not_before() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let root = f.forge.root.dir.clone();
        let body = |i: usize| format!("summary threshold object {i}\n").repeat(8).into_bytes();
        for i in 0..99 {
            upload(&l, "r", &body(i));
        }
        assert!(printed_upload_lines(&root).is_empty(), "no line before the threshold: {:?}", printed_upload_lines(&root));
        upload(&l, "r", &body(99));
        let lines = printed_upload_lines(&root);
        assert_eq!(lines.len(), 1, "one line at the hundredth upload: {lines:?}");
        let line = &lines[0];
        assert!(line.starts_with("mf lfs: last 100 uploads: "), "{line}");
        for step in ["read+hash", "compress", "chunk PUT", "manifest PUT", "lock", "record", "cache"] {
            assert!(line.contains(&format!("{step} ")), "{step} is in the line: {line}");
        }
        assert!(line.ends_with("(medians and p90)"), "{line}");
        // The count starts again at that line: the next upload is not another line.
        upload(&l, "r", &body(100));
        assert_eq!(printed_upload_lines(&root).len(), 1, "not every upload prints");
    }

    #[test]
    fn lfs_status_shows_the_upload_summary() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let l = lfs(&f, &s3, 1 << 20);
        upload(&l, "r", b"one upload for status\n");
        upload(&l, "r", b"a second upload for status\n");
        let st = status_pass(&f.forge.root).unwrap().unwrap();
        let text = st.text();
        assert!(text.contains("uploads: last 2 upload(s), 0 chunk PUT(s), 2 manifest PUT(s)"), "both small objects are one manifest PUT each: {text}");
        for step in ["read+hash", "compress", "chunk PUT", "manifest PUT", "lock", "record", "cache"] {
            assert!(text.contains(&format!("  {step}: ")) && text.contains(" ms median, ") && text.contains(" ms p90"), "{step} in status: {text}");
        }
        assert_eq!(st.uploads.expect("status carries the summary").uploads, 2);
    }

    #[test]
    fn status_in_another_process_reads_the_last_upload_summary_announced() {
        // `mf lfs status` is a process of its own, so it cannot see the server's window. It shows
        // the summary the server recorded in mf.db when it wrote the line (mf-1l2.10).
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let l = lfs(&f, &s3, 1 << 20);
        let root = f.forge.root.dir.clone();
        for i in 0..100 {
            upload(&l, "r", format!("object {i} announced once\n").as_bytes());
        }
        let live = status_pass(&f.forge.root).unwrap().unwrap().uploads.expect("the server measured its uploads");
        assert_eq!(live.uploads, 100);
        forget_uploads(&root);
        let other = status_pass(&f.forge.root).unwrap().unwrap().uploads.expect("the announced summary is in mf.db");
        assert_eq!(other, live, "the numbers the line last said");
    }

    #[test]
    fn the_lfs_download_command_writes_a_repos_object_from_an_empty_cache() {
        // The check a restore makes (mf-1l2.5): the bytes come from the store, the cache refills,
        // and a repo that does not hold the oid gets nothing.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"an object a restore check downloads\n".repeat(200);
        let oid = upload(&l, "r", &body);
        std::fs::remove_dir_all(f.forge.root.dir.join("lfs")).unwrap();
        let out = f.d.path().join("got/one-object.bin");
        let n = download_to(&f.forge.root, "r", &oid, &out).unwrap();
        assert_eq!((n, sha(&std::fs::read(&out).unwrap())), (body.len() as u64, oid.clone()));
        assert_eq!(sha(&std::fs::read(l.cache_path(&oid)).unwrap()), oid, "the cache refilled");
        f.forge.repo_create(&f.owner, "other").unwrap();
        let elsewhere = f.d.path().join("got/not-mine.bin");
        let e = download_to(&f.forge.root, "other", &oid, &elsewhere).unwrap_err();
        assert!(format!("{e:#}").contains("holds no LFS object"), "{e:#}");
        assert!(!elsewhere.exists(), "nothing written for an object the repo does not hold");
    }

    /// A stand-in mf for deploy/backup.sh and restore.sh: the tarball's mf.db is a copy here, and
    /// the hooks a restore installs are not used (this test never pushes).
    fn stand_in_mf_exe(f: &crate::testfx::Fx) -> PathBuf {
        let p = f.d.path().join("stand-in/mf");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "#!/bin/sh\n# db snapshot --root ROOT DEST: what mf db snapshot writes\n[ \"$1\" = db ] && cp \"$4/mf.db\" \"$5\"\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn deploy_script(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy").join(name)
    }

    #[test]
    fn a_restore_brings_back_a_repo_whose_lfs_objects_download_from_the_same_store() {
        // mf-1l2.5's acceptance: the tarball carries the repo and mf.db's LFS records, not the
        // objects (the store is canonical), and the restored root downloads them with an empty
        // cache from the same bucket.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_cfg(&f, &s3);
        write_config(&f, &cfg);
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"the object a restored repo needs\n".repeat(500);
        let oid = upload(&l, "r", &body);
        let commit = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/main", &commit);
        let bin = stand_in_mf_exe(&f);
        let backups = f.d.path().join("backups");
        let out = std::process::Command::new("sh")
            .arg(deploy_script("backup.sh"))
            .env("MF_ROOT", &f.forge.root.dir)
            .env("MF", &bin)
            .env("MF_BACKUP_DIR", &backups)
            .env("MF_BACKUP_FORMAT", "gzip")
            .env_remove("MF_BACKUP_DEST")
            .output()
            .unwrap();
        assert!(out.status.success(), "backup.sh: {}", String::from_utf8_lossy(&out.stderr));
        let tarball = std::fs::read_dir(&backups).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with(".tar.gz")).expect("a tarball");
        let names = String::from_utf8(std::process::Command::new("tar").arg("tzf").arg(&tarball).output().unwrap().stdout).unwrap();
        assert!(names.lines().any(|n| n.ends_with("/mf.db")), "the LFS records are in it with mf.db: {names}");
        assert!(names.lines().any(|n| n.ends_with("/repos/r.bundle")), "{names}");
        assert!(!names.lines().any(|n| n.contains("/lfs")), "neither an object nor the cache is in it: {names}");
        let restored = f.d.path().join("restored");
        // A local backup.sh tarball has no signed manifest in the store; restore it as unverified.
        let out = std::process::Command::new("sh").arg(deploy_script("restore.sh")).arg("--unverified").arg(&tarball).arg(&restored).env("MF_BIN", &bin).output().unwrap();
        assert!(out.status.success(), "restore.sh: {}", String::from_utf8_lossy(&out.stderr));
        let l2 = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), restored.clone());
        assert!(!l2.cache_path(&oid).exists(), "the restored root's cache is empty");
        let (mut file, size) = l2.download("r", &oid).unwrap();
        let mut got = vec![];
        file.read_to_end(&mut got).unwrap();
        assert_eq!((size, sha(&got)), (body.len() as u64, oid.clone()), "from the store, checked against its oid");
        assert_eq!(sha(&std::fs::read(l2.cache_path(&oid)).unwrap()), oid, "the cache refilled from the store");
        // And the restored repo still holds the pointer at main, so a clone gets the repo too.
        let head = std::process::Command::new("git").arg("--git-dir").arg(restored.join("repos/r.git")).args(["rev-parse", "refs/heads/main"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), commit);
    }

    #[test]
    fn an_upload_is_in_the_store_before_it_is_answered_and_again_sends_nothing() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("hello lfs\n");
        let oid = upload(&l, "r", &body);
        // The store holds the object's chunk and manifest, and mf.db records it for the repo.
        let o = s3.objects.lock().unwrap();
        assert!(o.contains_key(&format!("mf/{}", chunk_key(&oid))), "{:?}", o.keys().collect::<Vec<_>>());
        let m: Manifest = serde_json::from_slice(&o[&format!("mf/lfs/manifests/{oid}")]).unwrap();
        assert_eq!(m, Manifest { oid: oid.clone(), size: body.len() as u64, chunks: vec![Chunk { hash: oid.clone(), size: body.len() as u64, zstd: true }], inline: None });
        drop(o);
        assert_eq!(l.held("r", &oid).unwrap(), Some(body.len() as u64));
        assert_eq!(std::fs::read(l.cache_path(&oid)).unwrap(), body, "cached too");
        // A second upload of the same object sends the store nothing more.
        let puts = s3.puts.load(Ordering::SeqCst);
        upload(&l, "r", &body);
        assert_eq!(s3.puts.load(Ordering::SeqCst), puts, "no further PUT to the store");
    }

    #[test]
    fn a_small_object_is_one_put_carried_in_its_manifest() {
        // mf-1l2.13: a chunk PUT and a manifest PUT for every object doubled the store's requests
        // for the many small files of a reference archive (JSON, XML, thumbnails). An object at or
        // under the `[lfs] inline_max_kb` cap carries its bytes in its manifest, so it is one PUT;
        // a reader and a GC pass take either form.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"a small file of a reference archive\n".repeat(30);
        assert!(body.len() as u64 <= (INLINE_MAX_KB << 10));
        let oid = upload(&l, "r", &body);
        assert_eq!(s3.puts.load(Ordering::SeqCst), 1, "one PUT: its manifest, carrying the object");
        let o = s3.objects.lock().unwrap();
        assert!(!o.contains_key(&format!("mf/{}", chunk_key(&oid))), "no chunk: {:?}", o.keys().collect::<Vec<_>>());
        let m: Manifest = serde_json::from_slice(&o[&format!("mf/lfs/manifests/{oid}")]).unwrap();
        assert!(m.chunks.is_empty(), "no chunk named: {m:?}");
        assert_eq!(m.inline.as_ref().map(|i| i.zstd), Some(true), "its bytes are zstd in the manifest: {m:?}");
        drop(o);
        // A reader rebuilds it from the store alone: the cache emptied first.
        std::fs::remove_dir_all(f.forge.root.dir.join("lfs")).unwrap();
        let (mut file, size) = l.download("r", &oid).unwrap();
        let mut got = vec![];
        file.read_to_end(&mut got).unwrap();
        assert_eq!((size, got), (body.len() as u64, body.clone()), "the object rebuilt from its manifest");
        // A GC pass on an object no ref reaches removes the manifest, and there is no chunk to sweep.
        let r = l.gc_at(later(15), false).unwrap();
        assert_eq!(r.objects.iter().map(|o| o.oid.as_str()).collect::<Vec<_>>(), [oid.as_str()], "{}", r.text());
        assert!(r.chunks.is_empty(), "no chunk to remove: {}", r.text());
        assert!(!has_manifest(&s3, &oid), "the manifest went");
        assert_eq!(l.held("r", &oid).unwrap(), None);
    }

    #[test]
    fn the_inline_cap_is_off_unless_the_config_turns_it_on_and_a_reader_takes_both_forms() {
        // mf-1l2.13's review: a build that reads inline manifests must be safe to deploy before any
        // is written, since a rollback to a build without the reader would find every small object
        // held but unservable. So the writer is off unless mf.toml's [lfs] says otherwise (0, the
        // default); a build with it off writes the chunk form as before, and a reader here takes
        // both forms from one store.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let mut cfg = lfs_cfg(&f, &s3);
        cfg.inline_max_kb = 0;
        // mf.toml with no inline_max_kb at all: the field is absent, and the default is off.
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[lfs]\ncache_gb = 1\nmax_object_mb = 8\n[lfs.s3]\nendpoint = \"{}\"\nbucket = \"b\"\nregion = \"r\"\nprefix = \"mf/\"\naccess_key_id = \"k\"\nsecret_file = \"{}\"\n",
                s3.url,
                cfg.s3.secret_file.display()
            ),
        )
        .unwrap();
        assert_eq!(LfsConfig::load(&f.forge.root).unwrap().unwrap().inline_max_kb, 0, "no [lfs] inline_max_kb: off");
        let off = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let small = b"a small object while the switch is off\n".repeat(20);
        let chunked = upload(&off, "r", &small);
        assert!(has_chunk(&s3, &chunked), "off: the chunk form, as any build before this wrote");
        // On, the same size of object is one PUT in its manifest; both forms read back.
        cfg.inline_max_kb = INLINE_MAX_KB;
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let small2 = b"a small object once the switch is on\n".repeat(20);
        let inlined = upload(&l, "r", &small2);
        let m: Manifest = serde_json::from_slice(&s3.objects.lock().unwrap()[&format!("mf/lfs/manifests/{inlined}")]).unwrap();
        assert!(m.inline.is_some() && m.chunks.is_empty(), "on: one PUT, its manifest carrying it: {m:?}");
        for (oid, body) in [(&chunked, &small), (&inlined, &small2)] {
            std::fs::remove_dir_all(f.forge.root.dir.join("lfs")).unwrap();
            let (mut file, size) = l.download("r", oid).unwrap();
            let mut got = vec![];
            file.read_to_end(&mut got).unwrap();
            assert_eq!((size as usize, &got), (body.len(), body), "the reader takes a chunk manifest and an inline one");
        }
    }

    #[test]
    fn a_manifests_inline_bytes_are_checked_against_the_oid() {
        // The inline form is verified as the chunk form is: a manifest whose bytes don't hash to
        // its oid serves nothing (a store that lost or corrupted it).
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"checked inline bytes\n".repeat(20);
        let oid = upload(&l, "r", &body);
        {
            let mut o = s3.objects.lock().unwrap();
            let key = format!("mf/lfs/manifests/{oid}");
            let mut m: Manifest = serde_json::from_slice(&o[&key]).unwrap();
            let mut wrong = body.clone();
            wrong[0] = b'X';
            m.inline = Some(Inline { bytes: base64::engine::general_purpose::STANDARD.encode(zstd::stream::encode_all(&wrong[..], 3).unwrap()), zstd: true });
            o.insert(key, serde_json::to_vec(&m).unwrap());
        }
        std::fs::remove_dir_all(f.forge.root.dir.join("lfs")).unwrap();
        let e = l.download("r", &oid).unwrap_err();
        assert!(format!("{e:?}").contains("store's manifest") && format!("{e:?}").contains("with sha256"), "the oid check refuses it: {e:?}");
        assert!(!l.cache_path(&oid).exists(), "nothing cached from a body that isn't the object");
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
        let body = large("rebuild me\n");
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
    fn a_put_into_the_cache_doesnt_walk_it_unless_it_is_full() {
        // 2026-12-12: every upload walked and statted the whole cache under its lock, and 12 at
        // once waited up to 140 s each, until mf refused every request. Now the size is kept: a put
        // walks only to measure the cache once, or when it's over its cap (then to 90% of it).
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 2 << 20);
        let walks = || CACHE_WALKS.with(|n| n.get());
        let before = walks();
        for i in 0..30 {
            let mut body = format!("object {i} ").into_bytes();
            body.resize(100 << 10, b'x');
            upload(&l, "r", &body);
        }
        let used = walks() - before;
        let total: u64 = l.cache_files().unwrap().iter().filter(|(p, ..)| !is_part(p)).map(|(_, n, _)| n).sum();
        assert!(total <= l.cache, "the cache holds {total} of {}", l.cache);
        // 30 puts of 100 KiB into 2 MiB: one walk to measure, then one each time it fills (to 90%,
        // so a few), never one per put.
        assert!(used <= 6, "30 puts walked the cache {used} times");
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
    fn zstd_and_raw_bytes_both_read_back_in_a_chunk_and_in_a_manifest() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        // Compressible (zstd wins) and incompressible (stored raw), in both forms: a large object's
        // chunk, and a small one's bytes in its manifest (mf-1l2.13).
        let mut noise = vec![];
        for inline in [false, true] {
            let n = if inline { 40_000 } else { 80_000 };
            let repeats = vec![b'a'; n];
            noise.resize(n, 0);
            rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut noise);
            for (body, want_zstd) in [(&repeats, true), (&noise, false)] {
                let oid = upload(&l, "r", body);
                let m: Manifest = serde_json::from_slice(&s3.objects.lock().unwrap()[&format!("mf/lfs/manifests/{oid}")]).unwrap();
                if inline {
                    let i = m.inline.as_ref().unwrap_or_else(|| panic!("a small object is carried in its manifest: {m:?}"));
                    assert!(m.chunks.is_empty(), "and names no chunk: {m:?}");
                    assert_eq!(i.zstd, want_zstd);
                    let stored = base64::engine::general_purpose::STANDARD.decode(&i.bytes).unwrap();
                    if want_zstd {
                        assert_eq!(&stored[..4], &[0x28, 0xb5, 0x2f, 0xfd], "zstd's magic, and smaller than its object ({} of {})", stored.len(), body.len());
                        assert!(stored.len() < body.len());
                    } else {
                        assert_eq!(&stored, body, "stored raw, as zstd made it no smaller");
                    }
                } else {
                    let chunk = &m.chunks[0];
                    assert_eq!(chunk.zstd, want_zstd);
                    let stored = s3.objects.lock().unwrap()[&format!("mf/{}", chunk_key(&oid))].clone();
                    if want_zstd {
                        assert_eq!(&stored[..4], &[0x28, 0xb5, 0x2f, 0xfd], "zstd's magic, and smaller than its object ({} of {})", stored.len(), body.len());
                        assert!(stored.len() < body.len());
                    } else {
                        assert_eq!(stored, *body, "stored raw, as zstd made it no smaller");
                    }
                }
                // Each reads back to its bytes, from the store (the cache emptied first).
                std::fs::remove_dir_all(f.forge.root.dir.join("lfs")).unwrap();
                let (mut file, size) = l.download("r", &oid).unwrap();
                let mut got = Vec::new();
                file.read_to_end(&mut got).unwrap();
                assert_eq!((size as usize, got), (body.len(), body.clone()));
            }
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
