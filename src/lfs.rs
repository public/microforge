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

mod guard;

use crate::config::Principal;
use crate::base::Error;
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
    /// What a GC pass does (mf-757z): `delete` (the default) removes what no ref reaches; `list`
    /// only writes the list of what it would remove, deleting nothing.
    #[serde(default)]
    pub gc: GcMode,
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

/// `[lfs] gc` (mf-757z): what a GC pass does. `delete` is the default, as before; `list` runs the
/// pass as a listing only, deleting nothing from the store or the records, and writes the list a
/// deleting pass would remove where an operator can read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GcMode {
    #[default]
    Delete,
    List,
}

impl GcMode {
    #[cfg(test)]
    pub fn as_str(self) -> &'static str {
        match self {
            GcMode::Delete => "delete",
            GcMode::List => "list",
        }
    }
}

/// One pass's kind: what `gc_at` runs. `DryRun` is `mf lfs gc --dry-run` (prints its list and
/// records nothing); `List` is `[lfs] gc = "list"` (saves the list and records whether it
/// finished, and deletes nothing); `Delete` is the default, deleting pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PassKind {
    Delete,
    List,
    DryRun,
}

impl PassKind {
    fn as_str(self) -> &'static str {
        match self {
            PassKind::Delete => "delete",
            PassKind::List => "list",
            PassKind::DryRun => "dry-run",
        }
    }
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

/// A chunk no manifest names is swept only once the store says it is this old. What keeps a pass off
/// an upload's chunk is its writer's row (lfs/guard.rs); this is for an mf older than that.
const CHUNK_SWEEP_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// How many manifests a GC pass reads from the store at once (mf-757z): one after another, 120,000
/// over a real connection took longer than the server stayed up between deploys. Small and fixed,
/// so the pass is gentle on the store and its memory stays flat.
const MANIFEST_READERS: usize = 8;

/// A progress line for a long manifest read every this many manifests (mf-757z).
const MANIFEST_PROGRESS: usize = 10_000;

/// Where a list-only pass (`[lfs] gc = "list"`) leaves its list, under the data root (mf-757z).
const GC_LIST_FILE: &str = "lfs/gc-list.txt";
/// Where the second-way check of that list leaves its result (mf-757z).
const GC_CHECK_FILE: &str = "lfs/gc-check.txt";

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
    /// Waiting for the lock an upload's record shares with a GC pass (only an older mf's pass
    /// holds it in the way).
    pub lock_ms: u64,
    /// Waiting for a GC pass's delete of this same object to be answered (mf-7ljf).
    #[serde(default)]
    pub mark_ms: u64,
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
    #[serde(default)]
    pub mark: UploadStep,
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
            "mf lfs: last {} uploads: read+hash {} ms, compress {} ms, chunk PUT {} ms, manifest PUT {} ms, lock {} ms, delete wait {} ms, record {} ms, cache {} ms (medians and p90)",
            self.uploads,
            s(&self.read_hash),
            s(&self.compress),
            s(&self.chunk_put),
            s(&self.manifest_put),
            s(&self.lock),
            s(&self.mark),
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
    /// How long after the last line a new one is due even before the count is reached
    /// ([`UPLOAD_PRINT_AFTER`]; a test that counts uploads sets it out of reach, so a loaded
    /// machine's slow minute cannot print a line the test says is not due, mf-5som).
    print_after: std::time::Duration,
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
            print_after: UPLOAD_PRINT_AFTER,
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
        if self.since_print < UPLOAD_PRINT_EVERY && self.last_print.elapsed() < self.print_after {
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
            mark: step(|t| t.mark_ms),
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
/// The name LFS's temporary files in `work/` start with (Lfs::tmp). Before mf-6om1 they were
/// tempfile's default `.tmpXXXXXX`, which the sweep takes too: nothing else of mf's leaves that
/// name at the top of `work/`.
pub const TMP_PREFIX: &str = ".tmp-lfs-";

/// How old a leftover temporary file must be, besides older than this server, before the sweep
/// takes it: an upload of another live process (one that started before this one) still writes
/// or reads its own, and a whole object's transfer is minutes, never an hour.
pub const TMP_SWEEP_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

/// Removes the temporary files a dead mf left at the top of `work` (mf-6om1: 22 GB of them,
/// some from a day before): each entry named `.tmp*` last modified before `before` (this server's
/// start) and at least TMP_SWEEP_AGE before `now`. Files this process has open are newer than
/// its start, so never taken. Returns how many it removed and their bytes.
pub fn sweep_tmp(work: &Path, before: std::time::SystemTime, now: std::time::SystemTime) -> anyhow::Result<(usize, u64)> {
    let Ok(rd) = std::fs::read_dir(work) else { return Ok((0, 0)) };
    let cutoff = now.checked_sub(TMP_SWEEP_AGE).map_or(before, |t| t.min(before));
    let (mut n, mut bytes) = (0, 0);
    for e in rd.flatten() {
        if !e.file_name().to_string_lossy().starts_with(".tmp") {
            continue;
        }
        let Ok(m) = e.path().symlink_metadata() else { continue };
        if !m.modified().is_ok_and(|t| t < cutoff) {
            continue;
        }
        let r = if m.is_dir() { std::fs::remove_dir_all(e.path()) } else { std::fs::remove_file(e.path()) };
        match r {
            Ok(()) => {
                n += 1;
                bytes += m.len();
            }
            // Another sweep (or its own process) took it first.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(anyhow::Error::new(err).context(format!("removing {}", e.path().display()))),
        }
    }
    Ok((n, bytes))
}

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

/// Take the time trigger away from a root's window: its summary line is due on the count alone.
#[cfg(test)]
fn print_on_count_only(root: &Path) {
    uploads().lock().unwrap_or_else(|e| e.into_inner()).entry(root.to_path_buf()).or_insert_with(UploadWindow::new).print_after = std::time::Duration::MAX;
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
    /// How long a writer waits for a GC pass's delete of its object (kept apart for a test).
    mark_wait: std::time::Duration,
}

impl Lfs {
    /// The store this server's config names, or None when mf.toml has no [lfs]. A command or a
    /// maintenance pass with only the data root reads it the same way (mf-1l2.6).
    ///
    /// mf.toml is read on each LFS request, so a config change takes effect without a restart.
    /// The client is this process's for that config (`Client::shared`), not a new one.
    pub fn for_root(root: &crate::config::Root) -> Result<Option<Lfs>, Error> {
        let Some(cfg) = LfsConfig::load(root).map_err(Error::Internal)? else { return Ok(None) };
        let s3 = Client::shared(cfg.s3.clone()).map_err(Error::Internal)?;
        Ok(Some(Lfs::new(cfg, s3, root.dir.clone())))
    }

    pub fn new(cfg: LfsConfig, s3: Client, root: PathBuf) -> Lfs {
        let cache = cfg.cache_gb << 30;
        Lfs { cfg, s3, root, cache, mark_wait: guard::MARK_WAIT }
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

    /// A temporary file on the data root's disk (a big object never sits in memory), named
    /// TMP_PREFIX so a sweep knows it: it goes when dropped, but an mf that dies mid-transfer (a
    /// crash, or a restart's SIGTERM) leaves it, at the object's whole size (mf-6om1).
    fn tmp(&self) -> std::io::Result<tempfile::NamedTempFile> {
        let d = self.root.join("work");
        std::fs::create_dir_all(&d)?;
        tempfile::Builder::new().prefix(TMP_PREFIX).tempfile_in(d)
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
                // judged it unreferenced finds its record changed and leaves it (mf-1l2.6). The
                // mark asks for this repo's row again in the same statement: if a pass dropped it
                // since the first look, the object is asked for.
                if self.held(repo, oid)?.is_some() && {
                    #[cfg(test)]
                    tests::in_pass(tests::Step::BatchFoundHeld);
                    let c = crate::store::open(&self.root).map_err(Error::Internal)?;
                    crate::store::lfs_touch_if_held(&c, repo, oid, &crate::base::now()).map_err(Error::Internal)?
                } {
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
        // The store's writes happen outside any lock, so uploads run side by side (under one,
        // they went one at a time: 0.9 MB/s for pen's 54 GB of references), and none waits for a
        // GC pass. Registering the object first keeps a pass's deletes off it from here on, and
        // waits out one already on its way (lfs/guard.rs, mf-7ljf). An object some repo already
        // holds is in the store, so its bytes aren't sent again: registered, then looked up.
        self.register(oid, &mut times)?;
        let started = std::time::Instant::now();
        let stored = {
            let c = crate::store::open(&self.root).map_err(Error::Internal)?;
            crate::store::lfs_holders(&c, oid).map_err(Error::Internal)? > 0
        };
        times.record_ms += millis(started.elapsed());
        let mut put = !stored;
        if put {
            self.put_object(oid, got, tmp.path(), &mut times).map_err(Error::Internal)?;
        }
        #[cfg(test)]
        tests::before_record(&self.root);
        // The record, in one transaction with a last look at who holds it. The lock is shared
        // with a pass of this mf, which therefore never holds it up; an older mf's pass takes it
        // alone.
        loop {
            let started = std::time::Instant::now();
            let recorded = self
                .with_gc_lock_shared(|| {
                    times.lock_ms += millis(started.elapsed());
                    let c = crate::store::open(&self.root)?;
                    // An older mf's pass registers nothing to look at, and may have deleted the
                    // manifest this put after dropping its record. It held the lock until that
                    // delete was done, so read it back here, and put it again if it's gone
                    // (mf-ut29). Outside the transaction: no network under mf.db's write lock. The
                    // row from before the first PUT still refuses a newer pass's mark.
                    if put && crate::store::lfs_held(&c, repo, oid)?.is_none() && self.read_manifest(&self.s3.key(&format!("lfs/manifests/{oid}"))).is_err() {
                        self.put_object(oid, got, tmp.path(), &mut times)?;
                    }
                    let started = std::time::Instant::now();
                    let recorded = crate::store::in_transaction(&c, || {
                        // Held already: uploaded again because a push is coming, so it is seen now.
                        if crate::store::lfs_held(&c, repo, oid)?.is_some() {
                            crate::store::lfs_touch(&c, oid, &crate::base::now())?;
                        } else if put || crate::store::lfs_holders(&c, oid)? > 0 {
                            crate::store::lfs_record(&c, repo, oid, got, &crate::base::now())?;
                        } else {
                            return Ok(false);
                        }
                        Ok(true)
                    })?;
                    times.record_ms += millis(started.elapsed());
                    Ok(recorded)
                })
                .map_err(Error::Internal)?;
            if recorded {
                break;
            }
            // Skipped as stored, but its last holder has gone since: put it after all.
            self.register(oid, &mut times)?;
            self.put_object(oid, got, tmp.path(), &mut times).map_err(Error::Internal)?;
            put = true;
        }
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
        guard::register(&self.root, oid, self.mark_wait).map_err(|e| anyhow::anyhow!("{e}"))?;
        self.put_object(oid, size, tmp.path(), &mut UploadTimes::default())?;
        Ok(n)
    }

    /// [`guard::register`], its wait for a pass's delete counted in `times`.
    fn register(&self, hash: &str, times: &mut UploadTimes) -> Result<(), Error> {
        times.mark_ms += millis(guard::register(&self.root, hash, self.mark_wait)?);
        Ok(())
    }

    /// The lock an older mf's GC pass holds alone for its whole run, and its uploads' records with
    /// it. A pass and a record of this mf take it shared: they keep an older one out, and never
    /// wait for each other (lfs/guard.rs keeps those apart).
    fn gc_lock(&self) -> PathBuf {
        self.root.join("lfs/gc.lock")
    }

    fn with_gc_lock_shared<T>(&self, f: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        crate::store::with_shared_file_lock(&self.gc_lock(), f)
    }

    /// Held by one pass at a time, a dry run too, for as long as it runs.
    fn pass_lock(&self) -> PathBuf {
        self.root.join("lfs/gc-pass.lock")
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
        // The second-way gc check result and the list it belongs to, if a list pass has been
        // checked (mf-757z).
        let last_gc_check = std::fs::read_to_string(self.gc_check_path()).ok().and_then(|t| gc_check_summary(&t));
        Ok(Status { cache, store: StoreTotals { objects: store.len() as u64, bytes: store.values().sum() }, last_gc: crate::store::lfs_gc_last(&c)?, last_gc_check, uploads, last_scrub })
    }

    /// One GC pass at this machine's clock (mf-1l2.6).
    pub fn gc(&self, dry_run: bool) -> anyhow::Result<GcReport> {
        self.gc_at(chrono::Utc::now(), dry_run)
    }

    /// The pass itself, at `now` so a test can put the grace behind it without waiting. One runs at
    /// a time (the pass lock); uploads and imports go on beside it, and lfs/guard.rs says why it
    /// deletes nothing of theirs. With `[lfs] gc = "list"` the scheduled pass is a listing only
    /// (mf-757z): nothing is deleted and its list is saved under the data root.
    pub fn gc_at(&self, now: chrono::DateTime<chrono::Utc>, dry_run: bool) -> anyhow::Result<GcReport> {
        let now = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let kind = if dry_run {
            PassKind::DryRun
        } else {
            match self.cfg.gc {
                GcMode::Delete => PassKind::Delete,
                GcMode::List => PassKind::List,
            }
        };
        crate::store::with_file_lock(&self.pass_lock(), || {
            // The marks' lock only once nothing is left to wait for: held while an older mf's
            // pass is waited out, it would keep the last pass's marks alive all that while.
            self.with_gc_lock_shared(|| {
                if kind == PassKind::Delete {
                    crate::store::with_file_lock(&guard::marks_lock(&self.root), || self.gc_locked(&now, kind))
                } else {
                    self.gc_locked(&now, kind)
                }
            })
        })
    }

    fn gc_locked(&self, now: &str, kind: PassKind) -> anyhow::Result<GcReport> {
        let now_at = parse_time(now)?;
        let started = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let deleting = kind == PassKind::Delete;
        let c = crate::store::open(&self.root)?;
        let mut report = GcReport {
            dry_run: !deleting,
            list_only: kind == PassKind::List,
            grace_days: self.cfg.gc_grace_days,
            objects: vec![],
            chunks: vec![],
            claims: vec![],
        };
        let began = std::time::Instant::now();
        eprintln!("mf lfs gc: begin: {} pass at {now}", kind.as_str());
        // Mark the pass unfinished before it starts: if mf is killed mid-pass (a deploy, say),
        // status and the saved list must not present it as finished (mf-757z). A dry run records
        // nothing, as before.
        if kind != PassKind::DryRun {
            if kind == PassKind::List {
                // A new list pass removes the old list (and its check result) first: an older
                // complete list must not survive a pass that cannot write its own (mf-757z).
                for p in [self.gc_list_path(), self.gc_check_path()] {
                    match std::fs::remove_file(&p) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e).with_context(|| format!("removing {}", p.display())),
                    }
                }
                self.record_gc(&c, &report, &started, kind, false, Some("the pass is running or was stopped before it finished"))?;
                self.write_gc_list(&report, &started, None, Some("the pass is running or was stopped before it finished"))?;
            } else {
                self.record_gc(&c, &report, &started, kind, false, Some("the pass is running or was stopped before it finished"))?;
            }
        }
        match self.gc_run(&c, now, now_at, kind, &mut report) {
            Ok(()) => {
                let finished = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                if kind == PassKind::List {
                    let path = self.gc_list_path();
                    self.write_gc_list(&report, &started, Some(&finished), None)?;
                    eprintln!("mf lfs gc: list saved to {}", path.display());
                }
                if kind != PassKind::DryRun {
                    self.record_gc(&c, &report, &finished, kind, true, None)?;
                }
                eprintln!("mf lfs gc: done: {} in {:.1}s", report.summary(), began.elapsed().as_secs_f64());
                Ok(report)
            }
            Err(e) => {
                let why = format!("{e:#}");
                let finished = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                eprintln!("mf lfs gc: FAILED after {:.1}s: {why}", began.elapsed().as_secs_f64());
                if kind == PassKind::List {
                    let _ = self.write_gc_list(&report, &started, Some(&finished), Some(&why));
                }
                if kind != PassKind::DryRun {
                    let _ = self.record_gc(&c, &report, &finished, kind, false, Some(&why));
                }
                Err(e)
            }
        }
    }

    fn gc_list_path(&self) -> PathBuf {
        self.root.join(GC_LIST_FILE)
    }

    fn gc_check_path(&self) -> PathBuf {
        self.root.join(GC_CHECK_FILE)
    }

    /// The saved list of a `gc = "list"` pass: one line per object, chunk and claim it would remove
    /// (the same lines `mf lfs gc --dry-run` prints), with a header saying whether the pass
    /// finished. An unfinished pass leaves `complete: false` and its reason, and is no ground for
    /// deleting (mf-757z).
    fn write_gc_list(&self, report: &GcReport, started: &str, finished: Option<&str>, error: Option<&str>) -> anyhow::Result<()> {
        let complete = finished.is_some() && error.is_none();
        let mut out = String::new();
        out.push_str("# mf LFS GC list\n");
        out.push_str("# mode: list (gc = \"list\"); nothing was deleted\n");
        out.push_str(&format!("# complete: {complete}\n"));
        out.push_str(&format!("# started: {started}\n"));
        if let Some(f) = finished {
            out.push_str(&format!("# finished: {f}\n"));
        }
        out.push_str(&format!("# grace_days: {}\n", report.grace_days));
        if complete {
            out.push_str(&format!(
                "# would remove: {} object(s), {} chunk(s), {} stale claim(s)\n",
                report.objects.len(),
                report.chunks.len(),
                report.claims.len()
            ));
        } else if let Some(e) = error {
            out.push_str(&format!("# reason: {}\n", e.replace('\n', " ")));
            out.push_str("# This pass did not finish: the list is incomplete and is no ground for deleting.\n");
        }
        let items = report.item_lines();
        if complete && items.is_empty() {
            out.push_str(&format!("nothing to remove (grace {} day(s))\n", report.grace_days));
        }
        for l in items {
            out.push_str(&l);
            out.push('\n');
        }
        let path = self.gc_list_path();
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let part = path.with_file_name("gc-list.txt.part");
        let mut f = std::fs::File::create(&part).with_context(|| format!("writing {}", part.display()))?;
        f.write_all(out.as_bytes()).with_context(|| format!("writing {}", part.display()))?;
        f.sync_all().with_context(|| format!("syncing {}", part.display()))?;
        drop(f);
        std::fs::rename(&part, &path).with_context(|| format!("renaming {} to {}", part.display(), path.display()))?;
        Ok(())
    }

    fn record_gc(&self, c: &rusqlite::Connection, report: &GcReport, at: &str, kind: PassKind, complete: bool, error: Option<&str>) -> anyhow::Result<()> {
        crate::store::lfs_gc_record(
            c,
            &crate::store::LfsGc {
                at: at.to_string(),
                objects: report.objects.len() as u64,
                chunks: report.chunks.len() as u64,
                claims: report.claims.len() as u64,
                grace_days: self.cfg.gc_grace_days,
                complete,
                error: error.map(str::to_string),
                list_only: kind == PassKind::List,
            },
        )?;
        Ok(())
    }

    /// The pass's work, with the report filled in as it goes so a failure knows what it had found.
    fn gc_run(&self, c: &rusqlite::Connection, now: &str, now_at: chrono::DateTime<chrono::Utc>, kind: PassKind, report: &mut GcReport) -> anyhow::Result<()> {
        let deleting = kind == PassKind::Delete;
        let grace = chrono::Duration::days(self.cfg.gc_grace_days as i64);
        // The DELETEs go once, under one limit: see `s3::OneTry`. Reads and listings below use the
        // client's retries (mf-757z).
        let store = self.s3.once();
        // First: what writers register from here on, this pass leaves.
        let mut pass = guard::Pass::start(c, now_at, !deleting)?;
        if deleting {
            pass.prune(c)?;
        }
        let t = std::time::Instant::now();
        let rows = crate::store::lfs_objects(c)?;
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
        let mut seen: Vec<String> = vec![];
        for (oid, holders) in by_oid {
            // A bad oid cannot name a cache path or a manifest: stop before any deletion, rather
            // than guess at what is safe.
            if !valid_oid(&oid) {
                anyhow::bail!("mf.db has an LFS object with a bad oid {oid:?}");
            }
            let live: Vec<&crate::store::LfsObject> = holders.iter().filter(|r| names.contains(&r.repo)).collect();
            let referenced = live.iter().any(|r| reachable.get(&r.repo).is_some_and(|s| s.contains_key(&oid)));
            if referenced {
                seen.push(oid.clone());
                // A repo that is gone drops its claim: the object stays for the live repo that
                // still reaches it, and no missing repo can keep it alive forever.
                for r in holders.iter().filter(|r| !names.contains(&r.repo)) {
                    report.claims.push(GcClaim { repo: r.repo.clone(), oid: oid.clone(), why: "the repo no longer exists".into() });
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
        eprintln!(
            "mf lfs gc: judge: {} object(s) and {} stale claim(s) to remove in {:.1}s",
            report.objects.len(),
            report.claims.len(),
            t.elapsed().as_secs_f64()
        );
        // Its record goes first, in the transaction of a last look at it: if a batch or upload
        // marked it seen since it was judged (a push of it is on its way), or a writer's row
        // protects it, it stays this pass, record and manifest both. Once the record is gone a
        // batch finds the object not held and has it uploaded again. A crash after this leaves a
        // manifest no record names: kept, never an object a ref needs and the store lost
        // (mf-1l2.6).
        if kind != PassKind::DryRun {
            let t = std::time::Instant::now();
            // A list pass marks referenced objects seen too: the grace a later delete pass relies
            // on must not be lost while listing (mf-757z).
            gc_writes(c, &seen, |oid| crate::store::lfs_touch_forward(c, oid, now))?;
            if deleting {
                let mut dropped: HashSet<(String, String)> = HashSet::new();
                #[cfg(test)]
                tests::in_pass(tests::Step::DroppingClaims);
                gc_writes(c, &report.claims, |g| {
                    // A repo of that name may have been made since the pass looked, and have
                    // claimed the object for itself.
                    if !self.root.join("repos").join(format!("{}.git", g.repo)).is_dir() {
                        crate::store::lfs_forget_claim(c, &g.repo, &g.oid)?;
                        dropped.insert((g.repo.clone(), g.oid.clone()));
                    }
                    Ok(())
                })?;
                report.claims.retain(|g| dropped.contains(&(g.repo.clone(), g.oid.clone())));
            }
            eprintln!("mf lfs gc: marks: {} seen object(s), {} claim(s) dropped in {:.1}s", seen.len(), if deleting { report.claims.len() } else { 0 }, t.elapsed().as_secs_f64());
        }
        #[cfg(test)]
        tests::after_judging(&self.root);
        if !deleting {
            let objects = std::mem::take(&mut report.objects);
            let mut unprotected = vec![];
            for o in objects {
                if !pass.protects(c, &o.oid)? {
                    unprotected.push(o);
                }
            }
            report.objects = unprotected;
        } else {
            let t = std::time::Instant::now();
            let mut forgotten: HashSet<String> = HashSet::new();
            gc_writes(c, &report.objects, |o| {
                let want = judged.get(&o.oid).cloned().unwrap_or_default();
                if !pass.protects(c, &o.oid)? && crate::store::lfs_forget_unchanged_within(c, &o.oid, &want)? {
                    forgotten.insert(o.oid.clone());
                }
                Ok(())
            })?;
            report.objects.retain(|o| forgotten.contains(&o.oid));
            eprintln!("mf lfs gc: records: {} dropped in {:.1}s", report.objects.len(), t.elapsed().as_secs_f64());
        }
        // Manifests first. If this stops part way, no manifest can name a chunk that has gone;
        // the chunks it named are simply unreferenced, and every pass removes those below.
        if deleting {
            let t = std::time::Instant::now();
            let mut deleted: HashSet<String> = HashSet::new();
            for o in &report.objects {
                let key = self.s3.key(&format!("lfs/manifests/{}", o.oid));
                if pass.delete(c, &o.oid, &key, &store).with_context(|| format!("deleting the manifest of {} from the store", o.oid))? {
                    deleted.insert(o.oid.clone());
                }
            }
            pass.finish(c)?;
            report.objects.retain(|o| deleted.contains(&o.oid));
            eprintln!("mf lfs gc: delete manifests: {} deleted in {:.1}s", report.objects.len(), t.elapsed().as_secs_f64());
        }
        let doomed: BTreeSet<String> = report.objects.iter().map(|o| o.oid.clone()).collect();
        #[cfg(test)]
        tests::in_pass(tests::Step::ReadingManifests);
        let t = std::time::Instant::now();
        let manifest_keys = self.s3.list(&self.s3.key("lfs/manifests/"))?;
        eprintln!("mf lfs gc: list manifests: {} key(s) in {:.1}s", manifest_keys.len(), t.elapsed().as_secs_f64());
        let t = std::time::Instant::now();
        let mut named: HashMap<String, usize> = HashMap::new();
        let mut references = 0u64;
        let read = self.read_manifests_each("read manifests", &manifest_keys, |key, manifest| {
            let oid = key.rsplit('/').next().unwrap_or(key);
            // A dry run or a list leaves the doomed manifests in the store, so leave their chunks
            // out of the count as if their deletes had happened.
            if !deleting && doomed.contains(oid) {
                return;
            }
            for chunk in &manifest.chunks {
                *named.entry(chunk.hash.clone()).or_default() += 1;
                references += 1;
            }
        })?;
        eprintln!(
            "mf lfs gc: read manifests: {} manifest(s), {} chunk reference(s), {} named chunk(s) in {:.1}s",
            read,
            references,
            named.len(),
            t.elapsed().as_secs_f64()
        );
        let t = std::time::Instant::now();
        let chunk_objects = self.s3.objects(&self.s3.key("lfs/chunks/"))?;
        let mut unnamed = 0u64;
        for obj in &chunk_objects {
            let key = &obj.key;
            let hash = key.rsplit('/').next().unwrap_or(key);
            if named.contains_key(hash) {
                continue;
            }
            // A young chunk may be one whose manifest is on its way, from an mf that registers
            // nothing. A store that gives no time (a test's) is old.
            if let Ok(at) = parse_time(&obj.modified)
                && now_at.signed_duration_since(at) < chrono::Duration::from_std(CHUNK_SWEEP_AGE).unwrap() {
                    continue;
                }
            unnamed += 1;
            let go = if !deleting {
                !pass.protects(c, hash)? && (doomed.contains(hash) || crate::store::lfs_holders(c, hash)? == 0)
            } else {
                pass.delete(c, hash, key, &store).with_context(|| format!("deleting chunk {hash} from the store"))?
            };
            if go {
                report.chunks.push(GcChunk { hash: hash.to_string(), why: "no remaining manifest names it".into() });
            }
        }
        if deleting {
            pass.finish(c)?;
        }
        eprintln!(
            "mf lfs gc: chunks: {} listed, {} unnamed, {} to remove in {:.1}s",
            chunk_objects.len(),
            unnamed,
            report.chunks.len(),
            t.elapsed().as_secs_f64()
        );
        // The cache follows the store, and the claim goes only after the manifest is really gone.
        if deleting {
            let t = std::time::Instant::now();
            let mut removed = 0usize;
            for o in &report.objects {
                match std::fs::remove_file(self.cache_path(&o.oid)) {
                    Ok(()) => {
                        removed += 1;
                        // The kept size no longer holds: the next put measures the cache again.
                        if let Some(m) = CACHE_BYTES.lock().unwrap().as_mut() {
                            m.remove(&self.cache_dir());
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e).with_context(|| format!("removing {} from the cache", o.oid)),
                }
            }
            eprintln!("mf lfs gc: cache: {} copy(ies) removed in {:.1}s", removed, t.elapsed().as_secs_f64());
        }
        Ok(())
    }

    /// Read every key with a fixed pool of [`MANIFEST_READERS`] threads, each read retried by the
    /// S3 client (mf-757z: a read that passes for a connection, 408, 429 or 5xx is tried again;
    /// one that fails for good stops the rest and is returned with its key). `each` runs on this
    /// thread as each manifest arrives. Returns how many were read.
    fn read_manifests_each(&self, phase: &str, keys: &[String], mut each: impl FnMut(&str, &Manifest)) -> anyhow::Result<usize> {
        if keys.is_empty() {
            return Ok(0);
        }
        let workers = MANIFEST_READERS.min(keys.len());
        let next = std::sync::atomic::AtomicUsize::new(0);
        let stop = std::sync::atomic::AtomicBool::new(false);
        let (tx, rx) = std::sync::mpsc::sync_channel::<(usize, String, anyhow::Result<Manifest>)>(workers * 2);
        let started = std::time::Instant::now();
        std::thread::scope(|scope| -> anyhow::Result<usize> {
            for _ in 0..workers {
                let tx = tx.clone();
                let (next, stop) = (&next, &stop);
                scope.spawn(move || {
                    loop {
                        if stop.load(std::sync::atomic::Ordering::Relaxed) {
                            break;
                        }
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if i >= keys.len() {
                            break;
                        }
                        let key = &keys[i];
                        let r = self.read_manifest(key);
                        if r.is_err() {
                            stop.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        if tx.send((i, key.clone(), r)).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(tx);
            let mut failed: Option<(usize, String, anyhow::Error)> = None;
            let mut done = 0usize;
            for (i, key, r) in rx {
                match r {
                    Ok(m) => {
                        done += 1;
                        if done.is_multiple_of(MANIFEST_PROGRESS) {
                            eprintln!("mf lfs gc: {phase}: {done}/{} in {:.1}s", keys.len(), started.elapsed().as_secs_f64());
                        }
                        each(&key, &m);
                    }
                    Err(e) => {
                        if failed.as_ref().is_none_or(|(j, _, _)| i < *j) {
                            failed = Some((i, key, e));
                        }
                    }
                }
            }
            match failed {
                Some((_, _, e)) => Err(e),
                None => Ok(done),
            }
        })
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

    /// The check's own listing of repos/ (mf-757z): unlike repo_dirs, an entry it cannot read
    /// is an error, because a repo it skips would look clean while its objects are listed for
    /// deletion.
    fn check_repo_dirs(&self) -> anyhow::Result<Vec<(String, PathBuf)>> {
        let dir = self.root.join("repos");
        let mut out = vec![];
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(anyhow::Error::from(e)).with_context(|| format!("listing {}", dir.display())),
        };
        for e in rd {
            let e = e.with_context(|| format!("listing {}", dir.display()))?;
            let p = e.path();
            let file_name = e.file_name();
            let Some(name) = file_name.to_str().and_then(|n| n.strip_suffix(".git")) else { continue };
            if name.is_empty() || name.starts_with('.') {
                continue;
            }
            let md = std::fs::metadata(&p).with_context(|| format!("reading {}", p.display()))?;
            if md.is_dir() {
                out.push((name.to_string(), p));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    fn read_manifest(&self, key: &str) -> anyhow::Result<Manifest> {
        self.read_manifest_by(key, |key, dest| self.s3.get_file(key, dest))
    }

    fn read_manifest_by(&self, key: &str, get: impl FnOnce(&str, &Path) -> anyhow::Result<u64>) -> anyhow::Result<Manifest> {
        let tmp = self.tmp()?;
        get(key, tmp.path()).with_context(|| format!("reading {key} from the store"))?;
        serde_json::from_reader(std::fs::File::open(tmp.path())?).with_context(|| format!("parsing {key} from the store"))
    }
}

/// The LFS oids any ref of `repo` reaches, with the size each pointer names: every ref (`--all`,
/// minus mf's private temporary notes refs), one rev-list of their objects, one batch-check for
/// sizes, then only the tiny blobs are read and parsed as pointers. A failed walk is an error,
/// never "nothing in use": the caller must not delete anything.
pub(crate) fn pointers(repo: &Path) -> anyhow::Result<BTreeMap<String, u64>> {
    let exclude = format!("--exclude={}", crate::git::PRIVATE_NOTES_GLOB);
    let out = std::process::Command::new("git").arg("--git-dir").arg(repo).args(["rev-list", "--objects", &exclude, "--all"]).output().with_context(|| format!("listing the refs of {}", repo.display()))?;
    if !out.status.success() {
        anyhow::bail!("git rev-list --objects {exclude} --all in {}: {}", repo.display(), String::from_utf8_lossy(&out.stderr).trim());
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
pub fn import_objects(root: &crate::config::Root, name: &str, from: &str, repo: &Path) -> anyhow::Result<Imported> {
    // What the refs hold first: a repo with no pointers needs no store and no note about one.
    let pointers = pointers(repo)?;
    if pointers.is_empty() {
        return Ok(Imported::default());
    }
    let Some(lfs) = Lfs::for_root(root).map_err(|e| anyhow::anyhow!("{e:?}"))? else {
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

/// The most records a GC pass writes in one transaction, how long a transaction may run before it
/// takes no more, and how long the pass then stays off mf.db's write lock (mf-yxfb). A waiting
/// writer only polls, at most 100 ms apart, so writes one after another, however short, can keep
/// it out until it gives up.
const GC_BATCH: usize = 500;
const GC_BATCH_TIME: std::time::Duration = std::time::Duration::from_millis(50);
const GC_PAUSE: std::time::Duration = std::time::Duration::from_millis(100);

/// A GC pass's writes to mf.db: `write` for each of `items`, only statements in the database, since
/// each batch of them runs inside one transaction. A slow machine gets smaller batches, not a lock
/// held longer; one statement that stalls is not bounded.
fn gc_writes<T>(c: &rusqlite::Connection, items: &[T], mut write: impl FnMut(&T) -> anyhow::Result<()>) -> anyhow::Result<()> {
    let mut rest = items;
    while !rest.is_empty() {
        let done = crate::store::in_transaction(c, || {
            let began = std::time::Instant::now();
            let mut done = 0;
            for item in rest.iter().take(GC_BATCH) {
                write(item)?;
                done += 1;
                if began.elapsed() >= GC_BATCH_TIME {
                    break;
                }
            }
            Ok(done)
        })?;
        rest = &rest[done..];
        #[cfg(test)]
        tests::at_pause();
        std::thread::sleep(GC_PAUSE);
    }
    Ok(())
}

/// Record the objects an import put in the store as the new repo's (mf-1l2.8): only once the repo
/// is in place, so a GC pass that sees its claims sees its refs. A claim recorded while the repo is
/// still `.import-<name>-<pid>.git` names a repo the data root doesn't list, and a pass in that
/// window drops it as a gone repo's, leaving the import without it.
pub fn record_imported(root: &crate::config::Root, name: &str, imported: &Imported) -> anyhow::Result<()> {
    if imported.fetched.is_empty() {
        return Ok(());
    }
    let Some(lfs) = Lfs::for_root(root).map_err(|e| anyhow::anyhow!("{e:?}"))? else {
        anyhow::bail!("LFS is not enabled here any more ([lfs] in mf.toml): {name}'s LFS objects are in no store");
    };
    let now = crate::base::now();
    lfs.with_gc_lock_shared(|| {
        let c = crate::store::open(&lfs.root)?;
        for (oid, size) in &imported.fetched {
            crate::store::in_transaction(&c, || {
                if crate::store::lfs_held(&c, name, oid)?.is_some() {
                    // Held already: recorded again because an import brought it once more.
                    crate::store::lfs_touch(&c, oid, &now)?;
                    return Ok(());
                }
                crate::store::lfs_record(&c, name, oid, *size, &now)
            })?;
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

/// What one GC pass removed, or would remove with `--dry-run` or `gc = "list"` (mf-1l2.6,
/// mf-757z).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct GcReport {
    pub dry_run: bool,
    /// Whether this was a list-only pass (`[lfs] gc = "list"`); `dry_run` is true for it too.
    pub list_only: bool,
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
    fn counts(&self) -> String {
        format!("{} object(s), {} chunk(s), {} stale claim(s)", self.objects.len(), self.chunks.len(), self.claims.len())
    }

    /// A short line for a log: what this pass did, or would do.
    pub fn summary(&self) -> String {
        let what = if !self.dry_run {
            "removed"
        } else if self.list_only {
            "list only: would remove"
        } else {
            "would remove"
        };
        format!("{what} {}, grace {} day(s)", self.counts(), self.grace_days)
    }

    /// One line each for the objects, chunks and claims that would go (or did).
    fn item_lines(&self) -> Vec<String> {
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
        lines
    }

    /// What would go and why, one line each, for `mf lfs gc` and `--dry-run`.
    pub fn text(&self) -> String {
        let mut lines = self.item_lines();
        if lines.is_empty() {
            let mut s = format!("nothing to remove (grace {} day(s))", self.grace_days);
            if self.list_only {
                s.push_str("\nlist only: nothing was deleted");
            }
            s
        } else {
            if self.dry_run {
                if self.list_only {
                    lines.push(format!("list only: nothing was deleted; would remove {} (grace {} day(s))", self.counts(), self.grace_days));
                } else {
                    lines.push(format!("dry run: nothing was deleted; {}", self.summary()));
                }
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
    if dry_run {
        return Ok(Some(lfs.gc(true)?));
    }
    // The grace is an age: counted only from a confirmed time (clock.rs).
    let now = crate::clock::confirm(root).map_err(|why| anyhow::anyhow!("nothing is removed: {why}"))?;
    Ok(Some(lfs.gc_at(now, false)?))
}

/// The last line of a gc-check result and the list it belongs to, for `mf lfs status`.
fn gc_check_summary(text: &str) -> Option<String> {
    let result = text.lines().rev().find(|l| !l.trim().is_empty())?;
    let field = |name: &str| text.lines().find_map(|l| l.strip_prefix(name).map(str::trim)).unwrap_or("(none)");
    let list = field("list: ");
    let list_started = field("list started: ");
    let list_finished = field("list finished: ");
    Some(format!("{result} (list {list}, started {list_started}, finished {list_finished})"))
}

/// What `mf lfs gc-check` found (mf-757z): the saved list compared with every repository's refs
/// and all their history, by a second way (git only, independent of the pass's rev-list/cat-file
/// scan), and with the chunks named by the manifests of those referenced objects.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct GcCheck {
    pub list: String,
    pub list_started: Option<String>,
    pub list_finished: Option<String>,
    pub started: String,
    pub finished: String,
    pub repos: usize,
    pub refs: usize,
    pub commits: usize,
    pub referenced_objects: usize,
    pub manifests_read: usize,
    pub missing_manifests: Vec<String>,
    pub object_overlap: Vec<String>,
    pub chunk_overlap: Vec<String>,
    /// Why this check is not clean besides an overlap or missing manifest (no repo, a malformed
    /// or incomplete list, a failed git or store call).
    pub problems: Vec<String>,
}

impl GcCheck {
    pub fn clean(&self) -> bool {
        self.problems.is_empty() && self.repos > 0 && self.missing_manifests.is_empty() && self.object_overlap.is_empty() && self.chunk_overlap.is_empty()
    }

    pub fn result_line(&self) -> String {
        if self.clean() {
            return "result: clean".into();
        }
        let mut why = self.problems.clone();
        if !self.missing_manifests.is_empty() {
            why.push(format!("no manifest for referenced object(s): {}", self.missing_manifests.join(", ")));
        }
        if !self.object_overlap.is_empty() {
            why.push(format!("listed object(s) named by refs: {}", self.object_overlap.join(", ")));
        }
        if !self.chunk_overlap.is_empty() {
            why.push(format!("listed chunk(s) named by refs or manifests: {}", self.chunk_overlap.join(", ")));
        }
        if why.is_empty() {
            why.push("not clean".into());
        }
        format!("result: NOT clean: {}", why.join("; "))
    }

    pub fn text(&self) -> String {
        let mut out = String::new();
        out.push_str("# mf LFS GC check\n");
        out.push_str(&format!("list: {}\n", self.list));
        out.push_str(&format!("list started: {}\n", self.list_started.as_deref().unwrap_or("(none)")));
        out.push_str(&format!("list finished: {}\n", self.list_finished.as_deref().unwrap_or("(none)")));
        out.push_str(&format!("check started: {}\n", self.started));
        out.push_str(&format!("check finished: {}\n", self.finished));
        out.push_str(&format!("repos: {}\n", self.repos));
        out.push_str(&format!("refs searched: {}\n", self.refs));
        out.push_str(&format!("commits searched: {}\n", self.commits));
        out.push_str(&format!("objects found: {}\n", self.referenced_objects));
        out.push_str(&format!("manifests read: {}\n", self.manifests_read));
        out.push_str(&format!("referenced objects without a manifest: {}\n", self.missing_manifests.len()));
        for oid in &self.missing_manifests {
            out.push_str(&format!("missing manifest: {oid}\n"));
        }
        out.push_str(&format!("overlap: {} object(s), {} chunk(s)\n", self.object_overlap.len(), self.chunk_overlap.len()));
        for oid in &self.object_overlap {
            out.push_str(&format!("overlap object: {oid}\n"));
        }
        for h in &self.chunk_overlap {
            out.push_str(&format!("overlap chunk: {h}\n"));
        }
        for p in &self.problems {
            out.push_str(&format!("problem: {p}\n"));
        }
        out.push_str(&format!("{}\n", self.result_line()));
        out
    }
}

/// `mf lfs gc-check`: check the list a `[lfs] gc = "list"` pass saved against every repo's refs
/// and the manifests they name (mf-757z). Refuses a saved list that is missing, incomplete or
/// does not match its own counts. Writes the full result beside the list, `lfs/gc-check.txt`.
/// Run by hand until mf-8zv8 gives its scan a memory bound (mf-mj7p): it keeps every commit's
/// diff-tree output in memory, so it needs that memory and not in a box with a small limit.
pub fn gc_check(root: &crate::config::Root) -> anyhow::Result<GcCheck> {
    let lfs = Lfs::for_root(root).map_err(|e| anyhow::anyhow!("{e}"))?.ok_or_else(|| anyhow::anyhow!("mf.toml has no [lfs]"))?;
    Ok(lfs.gc_check())
}

/// Parse the saved list and its own counts. A complete list must have started/finished times, a
/// `would remove` count line, only known non-comment lines, and parsed counts equal to the header
/// (mf-757z). Returns whether the list is structurally complete, and fills report/list sets.
fn parse_gc_list(path: &Path, text: &str, report: &mut GcCheck, listed_objects: &mut BTreeSet<String>, listed_chunks: &mut BTreeSet<String>) -> bool {
    let mut complete = false;
    let mut seen_complete = false;
    let mut reason = String::new();
    let mut header_counts: Option<(usize, usize, usize)> = None;
    let (mut object_n, mut chunk_n, mut claim_n, mut nothing_n) = (0usize, 0usize, 0usize, 0usize);
    for (i, line) in text.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if let Some(v) = line.strip_prefix("# complete: ") {
            complete = v.trim() == "true";
            seen_complete = true;
        } else if let Some(v) = line.strip_prefix("# started: ") {
            report.list_started = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("# finished: ") {
            report.list_finished = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("# reason: ") {
            reason = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("# would remove: ") {
            let parts: Vec<&str> = v.split(", ").collect();
            let count = |p: &str, suffix: &str| p.strip_suffix(suffix).and_then(|n| n.parse::<usize>().ok());
            let parsed = if parts.len() == 3 { count(parts[0], " object(s)").zip(count(parts[1], " chunk(s)")).zip(count(parts[2], " stale claim(s)")).map(|((a, b), c)| (a, b, c)) } else { None };
            match parsed {
                Some(c) => header_counts = Some(c),
                None => report.problems.push(format!("line {}: bad # would remove counts: {line}", i + 1)),
            }
        } else if line.starts_with('#') {
            // Other header comments are fine.
        } else if line.trim().is_empty() {
            report.problems.push(format!("line {}: empty line", i + 1));
        } else if let Some(rest) = line.strip_prefix("would delete object ") {
            object_n += 1;
            let oid = rest.split_whitespace().next().unwrap_or("");
            if valid_oid(oid) {
                listed_objects.insert(oid.to_string());
            } else {
                report.problems.push(format!("line {}: bad object line: {line}", i + 1));
            }
        } else if let Some(rest) = line.strip_prefix("would delete chunk ") {
            chunk_n += 1;
            let h = rest.split_whitespace().next().unwrap_or("");
            if valid_oid(h) {
                listed_chunks.insert(h.to_string());
            } else {
                report.problems.push(format!("line {}: bad chunk line: {line}", i + 1));
            }
        } else if let Some(rest) = line.strip_prefix("would drop claim ") {
            claim_n += 1;
            if !rest.contains(" -> ") {
                report.problems.push(format!("line {}: bad claim line: {line}", i + 1));
            }
        } else if line.starts_with("nothing to remove (grace ") && line.ends_with(')') {
            nothing_n += 1;
        } else {
            report.problems.push(format!("line {}: unknown line: {line}", i + 1));
        }
    }
    if !seen_complete || !complete {
        let why = if reason.is_empty() { String::new() } else { format!(": {reason}") };
        report.problems.push(format!("the saved LFS GC list at {} is incomplete{why}; it is no ground for deleting", path.display()));
        return false;
    }
    if report.list_started.as_deref().is_none_or(str::is_empty) || report.list_finished.as_deref().is_none_or(str::is_empty) {
        report.problems.push("the saved list has no started or finished time".into());
    }
    match header_counts {
        None => report.problems.push("the saved list has no # would remove counts".into()),
        Some((o, c, cl)) => {
            if (object_n, chunk_n, claim_n) != (o, c, cl) {
                report.problems.push(format!(
                    "the saved list's items ({object_n} object(s), {chunk_n} chunk(s), {claim_n} stale claim(s)) do not match its header ({o} object(s), {c} chunk(s), {cl} stale claim(s))"
                ));
            }
            if nothing_n > 0 && object_n + chunk_n + claim_n > 0 {
                report.problems.push("the saved list says both nothing to remove and has items".into());
            }
        }
    }
    report.problems.is_empty()
}

/// One repository's refs and the objects named by pointers anywhere in the trees of every commit
/// they reach, by a second way: git for-each-ref, a commit walk, diff-tree raw changes, and
/// `git grep` over distinct blobs (never the pass's rev-list --objects/cat-file scan).
struct RefScan {
    refs: usize,
    commits: usize,
    objects: BTreeSet<String>,
}

/// The check's own git calls: replacement objects are not applied (a `refs/replace/*` would hide
/// the replaced commit's content), and stderr on a successful call is an error too (for-each-ref
/// only warns about a broken ref and exits 0; mf-757z).
fn check_git_cmd(repo: &Path, args: &[&str]) -> std::process::Command {
    let mut c = std::process::Command::new("git");
    c.arg("--git-dir").arg(repo).args(args).env("GIT_NO_REPLACE_OBJECTS", "1");
    c
}

fn check_git_result(repo: &Path, args: &[&str], out: std::process::Output) -> anyhow::Result<Vec<u8>> {
    let err = String::from_utf8_lossy(&out.stderr);
    let err = err.trim();
    if !out.status.success() || !err.is_empty() {
        anyhow::bail!("git {} in {}: {}", args.join(" "), repo.display(), err);
    }
    Ok(out.stdout)
}

fn check_git_out(repo: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let out = check_git_cmd(repo, args).output().with_context(|| format!("running git {} in {}", args.join(" "), repo.display()))?;
    check_git_result(repo, args, out)
}

/// Feed git many ids on stdin and collect its output, writing stdin from its own thread while
/// wait_with_output drains stdout and stderr. The check's `rev-list --stdin`, `diff-tree --stdin`
/// and `cat-file --batch-check` answer as they read, and the pass's `cat-file --batch-check` and
/// `cat-file --batch` do too: writing a large input first deadlocks once an output pipe fills
/// (mf-757z review). `strict` is the check's result handling (its own git command, stderr empty
/// even on success); the pass keeps its own.
fn git_fed(repo: &Path, mut cmd: std::process::Command, args: &[&str], input: &str, strict: bool) -> anyhow::Result<Vec<u8>> {
    use std::process::Stdio;
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().with_context(|| format!("running git {} in {}", args.join(" "), repo.display()))?;
    let mut stdin = child.stdin.take().context("git's stdin")?;
    let bytes = input.as_bytes().to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&bytes));
    let out = child.wait_with_output().with_context(|| format!("waiting for git {} in {}", args.join(" "), repo.display()))?;
    let written = writer.join().map_err(|_| anyhow::anyhow!("writing git {} in {}: writer thread panicked", args.join(" "), repo.display()))?;
    let result = if strict {
        check_git_result(repo, args, out)
    } else if !out.status.success() {
        Err(anyhow::anyhow!("git {} in {}: {}", args.join(" "), repo.display(), String::from_utf8_lossy(&out.stderr).trim()))
    } else {
        Ok(out.stdout)
    };
    match (result, written) {
        (Ok(out), Ok(())) => Ok(out),
        (Err(e), _) => Err(e),
        (Ok(_), Err(e)) => Err(e).with_context(|| format!("writing git {} in {}", args.join(" "), repo.display())),
    }
}

fn check_git_input(repo: &Path, args: &[&str], input: &str) -> anyhow::Result<Vec<u8>> {
    git_fed(repo, check_git_cmd(repo, args), args, input, true)
}

/// How large a blob the check greps: far above any pointer and above the pass's POINTER_MAX,
/// and bounded so history filled with large plain-git blobs cannot exhaust mf's memory (mf-757z).
const CHECK_GREP_BLOB_MAX: u64 = 64 * 1024;
#[cfg(test)]
const GREP_BATCH: usize = 1;
#[cfg(not(test))]
const GREP_BATCH: usize = 4000;

fn scan_repo_refs(repo: &Path) -> anyhow::Result<RefScan> {
    let refs_out = check_git_out(repo, &["for-each-ref", "--format=%(objecttype) %(objectname) %(refname)"])?;
    let mut refs = 0usize;
    let mut commit_roots = BTreeSet::new();
    let mut tree_oids = BTreeSet::new();
    let mut blob_oids = BTreeSet::new();
    for line in String::from_utf8_lossy(&refs_out).lines() {
        let mut it = line.splitn(3, ' ');
        let ty = it.next().unwrap_or("");
        let oid = it.next().unwrap_or("");
        let name = it.next().unwrap_or("");
        if oid.is_empty() || name.is_empty() {
            anyhow::bail!("unexpected for-each-ref line in {}: {line:?}", repo.display());
        }
        refs += 1;
        match ty {
            "commit" => {
                commit_roots.insert(oid.to_string());
            }
            "tree" => {
                tree_oids.insert(oid.to_string());
            }
            "blob" => {
                blob_oids.insert(oid.to_string());
            }
            "tag" => {
                // Peel an annotated tag to the object it names (possibly another tag).
                let peeled = check_git_out(repo, &["rev-parse", "--verify", &format!("{oid}^{{}}")])?;
                let peeled = String::from_utf8_lossy(&peeled).trim().to_string();
                let kind = check_git_out(repo, &["cat-file", "-t", &peeled])?;
                match String::from_utf8_lossy(&kind).trim() {
                    "commit" => {
                        commit_roots.insert(peeled);
                    }
                    "tree" => {
                        tree_oids.insert(peeled);
                    }
                    "blob" => {
                        blob_oids.insert(peeled);
                    }
                    other => anyhow::bail!("ref {name} in {} peels to unsupported type {other:?}", repo.display()),
                }
            }
            other => anyhow::bail!("ref {name} in {} has unsupported type {other:?}", repo.display()),
        }
    }
    // Every commit every ref reaches (not just its tip).
    let mut commits = BTreeSet::new();
    if !commit_roots.is_empty() {
        let input: String = commit_roots.iter().map(|o| format!("{o}\n")).collect();
        let out = check_git_input(repo, &["rev-list", "--stdin"], &input)?;
        for line in String::from_utf8_lossy(&out).lines() {
            if !line.trim().is_empty() {
                commits.insert(line.trim().to_string());
            }
        }
    }
    // Every blob reachable from those commits' trees: diff-tree against each parent with --root
    // and -m names new and old blobs; an introductory commit shows all of its files.
    let mut blobs = blob_oids.clone();
    if !commits.is_empty() {
        let input: String = commits.iter().map(|o| format!("{o}\n")).collect();
        let out = check_git_input(repo, &["diff-tree", "--stdin", "--root", "-m", "-r", "--no-renames", "--raw", "--no-abbrev"], &input)?;
        for line in String::from_utf8_lossy(&out).lines() {
            let Some(rest) = line.strip_prefix(':') else { continue };
            let Some((meta, _path)) = rest.split_once('\t') else { continue };
            let f: Vec<&str> = meta.split_whitespace().collect();
            if f.len() < 5 {
                continue;
            }
            for (mode, oid) in [(f[0], f[2]), (f[1], f[3])] {
                if mode == "160000" || oid.bytes().all(|b| b == b'0') {
                    continue;
                }
                blobs.insert(oid.to_string());
            }
        }
    }
    // Tree refs: every blob in the tree, recursively.
    for tree in &tree_oids {
        let out = check_git_out(repo, &["ls-tree", "-r", "-z", tree])?;
        for entry in out.split(|b| *b == 0) {
            if entry.is_empty() {
                continue;
            }
            let Some(tab) = entry.iter().position(|b| *b == b'\t') else { continue };
            let meta = String::from_utf8_lossy(&entry[..tab]);
            let f: Vec<&str> = meta.split_whitespace().collect();
            if f.len() >= 3 && f[1] == "blob" {
                blobs.insert(f[2].to_string());
            }
        }
    }
    // Size every distinct blob with the check's own cat-file call: a blob it cannot size is a
    // failed check, and only blobs up to CHECK_GREP_BLOB_MAX are grepped (mf-757z).
    let blob_list: Vec<String> = blobs.into_iter().collect();
    let mut sized = Vec::new();
    if !blob_list.is_empty() {
        let input: String = blob_list.iter().map(|o| format!("{o}\n")).collect();
        let out = check_git_input(repo, &["cat-file", "--batch-check"], &input)?;
        let text = String::from_utf8_lossy(&out);
        let mut lines = text.lines();
        for oid in &blob_list {
            let Some(line) = lines.next() else {
                anyhow::bail!("git cat-file --batch-check in {} gave no size for blob {oid}", repo.display());
            };
            let f: Vec<&str> = line.split_whitespace().collect();
            let size = if f.len() == 3 && f[0] == oid && f[1] == "blob" {
                f[2].parse::<u64>().ok()
            } else {
                None
            };
            let Some(size) = size else {
                anyhow::bail!("git cat-file --batch-check in {} cannot size blob {oid}: {line}", repo.display());
            };
            if size <= CHECK_GREP_BLOB_MAX {
                sized.push(oid.clone());
            }
        }
        if lines.next().is_some() {
            anyhow::bail!("git cat-file --batch-check in {} gave more lines than blobs", repo.display());
        }
    }
    // Search each distinct small blob for a pointer's oid line, in batches, with git grep (not
    // the pass's cat-file batch). Flags keep line numbers, columns and color out of the output
    // whatever git config says; an unexpected output line is a problem, never nothing.
    let mut objects = BTreeSet::new();
    for batch in sized.chunks(GREP_BATCH) {
        let mut args = vec!["grep", "-a", "-h", "-E", "--color=never", "--no-line-number", "--no-column", "-e", "^oid sha256:[0-9a-fA-F]{64}"];
        args.extend(batch.iter().map(String::as_str));
        let out = check_git_cmd(repo, &args).output().with_context(|| format!("running git grep in {}", repo.display()))?;
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim();
        if !err.is_empty() || (!out.status.success() && out.status.code() != Some(1)) {
            anyhow::bail!("git grep in {}: {}", repo.display(), err);
        }
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let Some(h) = line.strip_prefix("oid sha256:") else {
                anyhow::bail!("git grep in {}: unexpected output line: {line}", repo.display());
            };
            let h = h.trim();
            if !valid_oid(h) {
                anyhow::bail!("git grep in {}: unexpected output line: {line}", repo.display());
            }
            objects.insert(h.to_string());
        }
    }
    Ok(RefScan { refs, commits: commits.len(), objects })
}

impl Lfs {
    fn gc_check(&self) -> GcCheck {
        let path = self.gc_list_path();
        let started = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let mut report = GcCheck {
            list: path.display().to_string(),
            list_started: None,
            list_finished: None,
            started,
            finished: String::new(),
            repos: 0,
            refs: 0,
            commits: 0,
            referenced_objects: 0,
            manifests_read: 0,
            missing_manifests: vec![],
            object_overlap: vec![],
            chunk_overlap: vec![],
            problems: vec![],
        };
        let mut listed_objects = BTreeSet::new();
        let mut listed_chunks = BTreeSet::new();
        let valid_list = match std::fs::read_to_string(&path) {
            Ok(text) => parse_gc_list(&path, &text, &mut report, &mut listed_objects, &mut listed_chunks),
            Err(e) => {
                report.problems.push(format!("reading the saved LFS GC list at {}: {e} (run a pass with [lfs] gc = \"list\" first)", path.display()));
                false
            }
        };
        if valid_list {
            let scan = (|| -> anyhow::Result<()> {
                let repos = self.check_repo_dirs()?;
                report.repos = repos.len();
                if repos.is_empty() {
                    report.problems.push(format!("no repository found under {}", self.root.join("repos").display()));
                    return Ok(());
                }
                // List manifests before scanning refs: a manifest that appears later for a
                // referenced object shows as missing (a false NOT clean), never as clean.
                let manifest_keys = self.s3.list(&self.s3.key("lfs/manifests/"))?;
                let mut manifest_by_oid: BTreeMap<String, String> = BTreeMap::new();
                for key in &manifest_keys {
                    let oid = key.rsplit('/').next().unwrap_or(key).to_string();
                    manifest_by_oid.entry(oid).or_insert_with(|| key.clone());
                }
                let mut ref_oids = BTreeSet::new();
                for (_name, dir) in &repos {
                    let r = scan_repo_refs(dir)?;
                    report.refs += r.refs;
                    report.commits += r.commits;
                    ref_oids.extend(r.objects);
                }
                report.referenced_objects = ref_oids.len();
                for oid in &ref_oids {
                    if !manifest_by_oid.contains_key(oid) {
                        report.missing_manifests.push(oid.clone());
                    }
                }
                let keys: Vec<String> = ref_oids.iter().filter_map(|o| manifest_by_oid.get(o).cloned()).collect();
                let mut named_by_refs: HashSet<String> = HashSet::new();
                let read = self.read_manifests_each("check manifests", &keys, |_key, manifest| {
                    for c in &manifest.chunks {
                        named_by_refs.insert(c.hash.clone());
                    }
                })?;
                report.manifests_read = read;
                report.object_overlap = listed_objects.intersection(&ref_oids).cloned().collect();
                report.chunk_overlap = listed_chunks.iter().filter(|h| named_by_refs.contains(*h) || ref_oids.contains(*h)).cloned().collect();
                Ok(())
            })();
            if let Err(e) = scan {
                report.problems.push(format!("{e:#}"));
            }
        }
        report.finished = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let check_path = self.gc_check_path();
        let write = (|| -> anyhow::Result<()> {
            if let Some(d) = check_path.parent() {
                std::fs::create_dir_all(d)?;
            }
            let part = check_path.with_file_name("gc-check.txt.part");
            let mut f = std::fs::File::create(&part)?;
            f.write_all(report.text().as_bytes())?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&part, &check_path)?;
            Ok(())
        })();
        if let Err(e) = write {
            report.problems.push(format!("writing {}: {e:#}", check_path.display()));
        }
        report
    }
}

/// What `mf lfs status` says (mf-1l2.5): the cache against its cap, the store's totals from mf.db,
/// the last GC pass, and the upload summary (mf-1l2.10).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Status {
    pub cache: CacheUse,
    pub store: StoreTotals,
    pub last_gc: Option<crate::store::LfsGc>,
    /// The last line of `lfs/gc-check.txt` (the second-way check's result), when one has run.
    pub last_gc_check: Option<String>,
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
            Some(g) if !g.complete => out.push_str(&format!(
                "last gc: {} (grace {} day(s)): did not finish: {}\n",
                g.at,
                g.grace_days,
                g.error.as_deref().unwrap_or("no reason recorded")
            )),
            Some(g) if g.list_only => out.push_str(&format!(
                "last gc: {} (grace {} day(s)): list only: would remove {} object(s), {} chunk(s), {} stale claim(s)\n",
                g.at, g.grace_days, g.objects, g.chunks, g.claims
            )),
            Some(g) => out.push_str(&format!("last gc: {} (grace {} day(s)): removed {} object(s), {} chunk(s), {} stale claim(s)\n", g.at, g.grace_days, g.objects, g.chunks, g.claims)),
        }
        match &self.last_gc_check {
            None => out.push_str("gc check: never\n"),
            Some(l) => out.push_str(&format!("gc check: {l}\n")),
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
                    ("delete wait", &u.mark),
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
    let mut cmd = std::process::Command::new("git");
    cmd.arg("--git-dir").arg(repo).args(args);
    git_fed(repo, cmd, args, input, false)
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
mod tests;
