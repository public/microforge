//! The core every front door calls: the HTTP API, and through it the CLI.
//! Business rules (who may do what, when main may move) live here and in
//! the push hook, nowhere else.

use crate::base::{CI_NOTES, CiNote, Error, MAIN, REVIEW_NOTES, Result, Review, epic_of, issue_of, mark_queue_dirty, now, queue_board_dirty_marker, queue_dirty_marker};
use crate::config::{Principal, Role, Root};
use crate::ci_worker::{CI_PUBLISHER, PublishRequest, Worker, append_log, publish_matches};
use crate::git;
use crate::hooks::Job;
use crate::packages::{FileInfo, MAX_FILE, VersionInfo, check, files_json, valid_name};
use anyhow::Context;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// What `run_artifact` found: a listing, or one file and its size.
pub enum ArtifactAnswer {
    List(Value),
    File(PathBuf, u64),
}

/// A branch's merge state against main, as the queue and status show it (mf-grr.2).
/// What the queue works out about a branch head against a main commit (mf-ys9.4): the same for
/// that pair for good, so worked out once. Keyed by (repo dir, main, head).
#[derive(Clone)]
struct Against {
    all_in: bool,
    merge: Value,
    ahead: Option<u64>,
}

type AgainstKey = (std::path::PathBuf, String, String);
type AgainstMap = std::collections::HashMap<AgainstKey, Against>;

static AGAINST: Mutex<Option<AgainstMap>> = Mutex::new(None);

/// One repo's merge queue view, ready for the page (mf-g5o, mf-cv9): built in the background and
/// replaced whole, with when it was built. The warmer keeps only this view; the whole-repo board
/// is computed on request.
#[derive(Clone)]
struct CachedQueue {
    view: Value,
    started: chrono::DateTime<chrono::Utc>,
    built: chrono::DateTime<chrono::Utc>,
}

static QUEUE_CACHE: Mutex<Option<std::collections::HashMap<PathBuf, CachedQueue>>> = Mutex::new(None);

/// One repo's read-only queue inputs, shared by every actor's default view (mf-cv9 review): built
/// once per git-ref fingerprint (branches, notes, reviews, main) and reused until any ref moves,
/// by every agent's polls. DB state (owners, queue, when-green, spool) and per-actor merge checks
/// are still read per call.
#[derive(Clone)]
struct QueueBase {
    main: Option<String>,
    branches: Vec<(String, String)>,
    conf: crate::repoconf::RepoConfig,
    all_reviews: Option<Vec<(u64, String, crate::review::Doc)>>,
    requests: std::collections::HashMap<String, Request>,
    requested_refs: std::collections::HashSet<String>,
    review_notes: std::collections::HashMap<String, Vec<Review>>,
    threads_open: std::collections::HashMap<String, u32>,
    newest: std::collections::HashMap<String, crate::review::Doc>,
    ci_notes: std::collections::HashMap<String, CiNote>,
    stacked: std::collections::HashMap<String, String>,
}

type QueueBaseMap = std::collections::HashMap<PathBuf, (String, Arc<QueueBase>)>;

static QUEUE_BASE: Mutex<Option<QueueBaseMap>> = Mutex::new(None);

/// Says a repo's cached board answer is out of date; the merge queue view has its own mark.
fn mark_board_dirty(root: &Path, repo: &str) {
    let p = queue_board_dirty_marker(root, repo);
    if let Some(dir) = p.parent()
        && let Err(e) = std::fs::create_dir_all(dir)
    {
        eprintln!("mf queue: marking {repo}'s board dirty: creating {}: {e}", dir.display());
    }
    if let Err(e) = std::fs::write(&p, b"") {
        eprintln!("mf queue: marking {repo}'s board dirty: writing {}: {e}", p.display());
    }
}

/// Removes scratch space; a leftover path does not change the caller's result.
fn remove_dir_best_effort(path: &Path) {
    // best effort because this only clears scratch space, never state a caller relies on.
    if let Err(e) = std::fs::remove_dir_all(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("mf: removing scratch directory {}: {e}", path.display());
    }
}

/// Lists a run's log directory; a missing directory is simply empty, and other read errors are
/// logged because a run whose logs cannot be read must not fail the read itself.
fn log_dir_entries(dir: &Path, what: &str) -> Vec<std::fs::DirEntry> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return vec![],
        Err(e) => {
            eprintln!("mf: {what}: reading {}: {e}", dir.display());
            return vec![];
        }
    };
    rd.filter_map(|e| match e {
        Ok(e) => Some(e),
        Err(e) => {
            eprintln!("mf: {what}: reading {}: {e}", dir.display());
            None
        }
    })
    .collect()
}
/// Takes the merge queue view's flag, so a write that happens during the build marks the repo again.
fn take_queue_dirty(root: &Path, repo: &str) -> bool {
    std::fs::remove_file(queue_dirty_marker(root, repo)).is_ok()
}

/// Takes the whole board's flag, as `take_queue_dirty` for the board's own cache.
fn take_board_dirty(root: &Path, repo: &str) -> bool {
    std::fs::remove_file(queue_board_dirty_marker(root, repo)).is_ok()
}

/// Whether the whole board's cache is marked dirty.
fn board_dirty(root: &Path, repo: &str) -> bool {
    queue_board_dirty_marker(root, repo).exists()
}

/// A repo's queue build in progress (mf-jvr, 2026-12-12): every request for a repo marked dirty
/// started its own 7-12 s build at 8 threads, so under CI's constant marks a few dozen ran at once,
/// starved mf of CPU and filled all 64 request slots (the API answered 503 from 15:03). One build
/// per repo at a time; a request that finds one running waits for it and reads its copy.
/// A build in progress: done, and the waiters' wake-up.
type BuildSlot = Arc<(Mutex<bool>, std::sync::Condvar)>;
static QUEUE_BUILDING: Mutex<Option<std::collections::HashMap<PathBuf, BuildSlot>>> = Mutex::new(None);

/// How many queue builds each repo has had (a test's, to see concurrent reads share one).
#[cfg(test)]
static QUEUE_BUILDS: Mutex<Option<std::collections::HashMap<PathBuf, usize>>> = Mutex::new(None);

/// Runs `build` for `repo` unless a build for it is already running, in which case it waits for
/// that one (up to `wait`) and returns None: the caller reads the copy it left.
fn queue_build_once<T>(repo: &Path, wait: std::time::Duration, build: impl FnOnce() -> T) -> Option<T> {
    let (mine, slot) = {
        let mut g = QUEUE_BUILDING.lock().unwrap();
        let m = g.get_or_insert_with(Default::default);
        match m.get(repo) {
            Some(s) => (false, s.clone()),
            None => {
                let s = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
                m.insert(repo.to_path_buf(), s.clone());
                (true, s)
            }
        }
    };
    if !mine {
        let (done, cv) = &*slot;
        let g = done.lock().unwrap();
        let (_guard, _timed_out) = cv.wait_timeout_while(g, wait, |d| !*d).unwrap();
        return None;
    }
    // Ends the build for waiters however `build` ends.
    struct Finish<'a>(&'a Path, BuildSlot);
    impl Drop for Finish<'_> {
        fn drop(&mut self) {
            if let Some(m) = QUEUE_BUILDING.lock().unwrap().as_mut() {
                m.remove(self.0);
            }
            *self.1 .0.lock().unwrap() = true;
            self.1 .1.notify_all();
        }
    }
    let _finish = Finish(repo, slot);
    #[cfg(test)]
    {
        *QUEUE_BUILDS.lock().unwrap().get_or_insert_with(Default::default).entry(repo.to_path_buf()).or_default() += 1;
    }
    Some(build())
}

/// A build slot claimed synchronously, before a background build thread is spawned (mf-cv9
/// review): repeated readers of a dirty board see the claim and spawn nothing. Dropping it
/// releases the slot and wakes any waiter, however the build ends.
struct BuildClaim {
    key: PathBuf,
    slot: BuildSlot,
}

impl Drop for BuildClaim {
    fn drop(&mut self) {
        if let Some(m) = QUEUE_BUILDING.lock().unwrap().as_mut() {
            m.remove(&self.key);
        }
        *self.slot.0.lock().unwrap() = true;
        self.slot.1.notify_all();
    }
}

fn claim_build_slot(key: &Path) -> Option<BuildClaim> {
    let mut g = QUEUE_BUILDING.lock().unwrap();
    let m = g.get_or_insert_with(Default::default);
    if m.contains_key(key) {
        return None;
    }
    let slot: BuildSlot = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    m.insert(key.to_path_buf(), slot.clone());
    Some(BuildClaim { key: key.to_path_buf(), slot })
}

/// The board's own single-flight key, separate from the merge queue view's: a board read never
/// waits behind the warmer's merge-queue build (mf-cv9 review).
fn board_build_key(repo: &Path) -> PathBuf {
    repo.join(".board-build")
}

/// Tests' per-key gauge of board builds: now in flight, peak in flight, total builds.
#[cfg(test)]
#[derive(Clone, Copy, Default)]
struct BoardBuildTest {
    now: usize,
    peak: usize,
    done: usize,
}

#[cfg(test)]
static BOARD_BUILD_TEST: Mutex<Option<std::collections::HashMap<PathBuf, BoardBuildTest>>> = Mutex::new(None);

/// Tests' explicit hold point inside a board build: the build signals that it reached the point
/// and waits until the test releases it, so ordering assertions need no wall-clock delays.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum BoardTestHoldAt {
    Before,
    After,
}

#[cfg(test)]
struct BoardTestHoldSpec {
    entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

#[cfg(test)]
struct BoardTestHold {
    key: (PathBuf, BoardTestHoldAt),
    entered: std::sync::mpsc::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
}

#[cfg(test)]
type BoardTestHolds = std::collections::HashMap<(PathBuf, BoardTestHoldAt), Arc<BoardTestHoldSpec>>;

#[cfg(test)]
static BOARD_TEST_HOLDS: Mutex<Option<BoardTestHolds>> = Mutex::new(None);

#[cfg(test)]
fn board_test_hold(repo: &Path, at: BoardTestHoldAt) -> BoardTestHold {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let spec = Arc::new(BoardTestHoldSpec { entered: Mutex::new(Some(entered_tx)), release: Mutex::new(release_rx) });
    let key = (board_build_key(repo), at);
    BOARD_TEST_HOLDS.lock().unwrap().get_or_insert_with(Default::default).insert(key.clone(), spec);
    BoardTestHold { key, entered: entered_rx, release: release_tx }
}

#[cfg(test)]
impl BoardTestHold {
    fn wait_entered(&self) {
        self.entered
            .recv_timeout(std::time::Duration::from_secs(300))
            .expect("the board build did not reach the test hold");
    }

    fn release(self) {}
}

#[cfg(test)]
impl Drop for BoardTestHold {
    fn drop(&mut self) {
        let _ = self.release.send(());
        if let Some(m) = BOARD_TEST_HOLDS.lock().unwrap().as_mut() {
            m.remove(&self.key);
        }
    }
}

#[cfg(test)]
fn board_test_hold_enter(repo: &Path, at: BoardTestHoldAt) {
    let spec = BOARD_TEST_HOLDS.lock().unwrap().as_ref().and_then(|m| m.get(&(board_build_key(repo), at))).cloned();
    if let Some(spec) = spec {
        if let Some(tx) = spec.entered.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let _ = spec.release.lock().unwrap().recv();
    }
}

#[cfg(test)]
fn board_test_snapshot(repo: &Path) -> (usize, usize, usize) {
    let key = board_build_key(repo);
    BOARD_BUILD_TEST.lock().unwrap().as_ref().and_then(|m| m.get(&key)).map_or((0, 0, 0), |b| (b.now, b.peak, b.done))
}

#[cfg(test)]
fn board_test_reset(repo: &Path) {
    let key = board_build_key(repo);
    BOARD_BUILD_TEST.lock().unwrap().get_or_insert_with(Default::default).remove(&key);
}

#[cfg(test)]
struct BoardBuildGauge(PathBuf);
#[cfg(test)]
impl BoardBuildGauge {
    fn enter(key: &Path) -> Self {
        let mut g = BOARD_BUILD_TEST.lock().unwrap();
        let b = g.get_or_insert_with(Default::default).entry(key.to_path_buf()).or_default();
        b.now += 1;
        b.peak = b.peak.max(b.now);
        b.done += 1;
        Self(key.to_path_buf())
    }
}
#[cfg(test)]
impl Drop for BoardBuildGauge {
    fn drop(&mut self) {
        if let Some(b) = BOARD_BUILD_TEST.lock().unwrap().as_mut().and_then(|m| m.get_mut(&self.0)) {
            b.now -= 1;
        }
    }
}

/// Runs a board build closure with the tests' in-flight gauge and delay hook. The caller must
/// own the board's build slot (board_build_once or a BuildClaim).
fn board_build_now<T>(_repo: &Path, build: impl FnOnce() -> T) -> T {
    #[cfg(test)]
    let _gauge = BoardBuildGauge::enter(&board_build_key(_repo));
    #[cfg(test)]
    board_test_hold_enter(_repo, BoardTestHoldAt::Before);
    let out = build();
    #[cfg(test)]
    board_test_hold_enter(_repo, BoardTestHoldAt::After);
    out
}

/// Runs one repo's board build at most at a time, without sharing the merge view's build slot.
fn board_build_once<T>(repo: &Path, wait: std::time::Duration, build: impl FnOnce() -> T) -> Option<T> {
    let key = board_build_key(repo);
    queue_build_once(&key, wait, || board_build_now(repo, build))
}

fn board_is_building(repo: &Path) -> bool {
    queue_is_building(&board_build_key(repo))
}

fn queue_cached(repo: &Path) -> Option<CachedQueue> {
    QUEUE_CACHE.lock().unwrap().as_ref().and_then(|m| m.get(repo)).cloned()
}

fn queue_cache_put(repo: &Path, view: Value, started: chrono::DateTime<chrono::Utc>, built: chrono::DateTime<chrono::Utc>) {
    let mut g = QUEUE_CACHE.lock().unwrap();
    let m = g.get_or_insert_with(Default::default);
    // A build that started earlier can end later: keep the newer snapshot rather than the later end.
    if m.get(repo).is_some_and(|old| old.started > started) {
        return;
    }
    if m.len() > 1000 {
        m.clear(); // temp roots in tests that are gone: a real server has few repos
    }
    m.insert(repo.to_path_buf(), CachedQueue { view, started, built });
}

/// The whole-repo board's own short-lived copy (mf-cv9): `mf queue --all` is never warmed, but
/// concurrent all=1 reads share one build (queue_build_once) and then this copy for a few seconds,
/// so a burst of readers costs one build, not one per request.
#[derive(Clone)]
struct CachedBoard {
    items: Vec<Value>,
    started: chrono::DateTime<chrono::Utc>,
    built: chrono::DateTime<chrono::Utc>,
    /// The last rebuild failed: what is shown is older than it should be (mf-pg06.8).
    failed: bool,
}

static BOARD_CACHE: Mutex<Option<std::collections::HashMap<PathBuf, CachedBoard>>> = Mutex::new(None);

fn board_cached(repo: &Path) -> Option<CachedBoard> {
    BOARD_CACHE.lock().unwrap().as_ref().and_then(|m| m.get(repo)).cloned()
}

fn board_cache_put(repo: &Path, items: Vec<Value>, started: chrono::DateTime<chrono::Utc>, built: chrono::DateTime<chrono::Utc>) {
    let mut g = BOARD_CACHE.lock().unwrap();
    let m = g.get_or_insert_with(Default::default);
    if m.get(repo).is_some_and(|old| old.started > started) {
        return;
    }
    if m.len() > 1000 {
        m.clear();
    }
    m.insert(repo.to_path_buf(), CachedBoard { items, started, built, failed: false });
}

fn board_cache_failed(repo: &Path) {
    if let Some(c) = BOARD_CACHE.lock().unwrap().as_mut().and_then(|m| m.get_mut(repo)) {
        c.failed = true;
    }
}

/// A cached board's rows, each saying how old they are.
fn aged(c: CachedBoard, age: i64) -> Vec<Value> {
    let stale = stale_since(&c);
    let mut rows = c.items;
    for o in rows.iter_mut().filter_map(Value::as_object_mut) {
        o.insert("queue_age_s".into(), json!(age));
        if let Some(since) = &stale {
            o.insert("stale_since".into(), json!(since));
        }
    }
    rows
}

/// Since when a board is old, when its rebuild failed: the time the copy shown was built.
fn stale_since(c: &CachedBoard) -> Option<String> {
    c.failed.then(|| c.built.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

fn queue_is_building(repo: &Path) -> bool {
    QUEUE_BUILDING.lock().unwrap().as_ref().is_some_and(|m| m.contains_key(repo))
}

/// Works out what isn't known yet of `shas` against `main`, `threads` branches at a time.
fn fill_against(repo: &std::path::Path, main: &str, shas: &[String], threads: usize) {
    let todo: Vec<&String> = {
        let g = AGAINST.lock().unwrap();
        shas.iter().filter(|s| g.as_ref().is_none_or(|c| !c.contains_key(&(repo.to_path_buf(), main.to_string(), (*s).clone())))).collect()
    };
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|sc| {
        for _ in 0..threads.min(todo.len()) {
            sc.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let Some(sha) = todo.get(i) else { break };
                if let Err(e) = against(repo, main, sha) {
                    eprintln!("mf queue: working out {} against {main} in {}: {e:#}", sha, repo.display());
                }
            });
        }
    });
}

/// One pass of the merge-queue view warmer over every repo.
fn warm_merge_views(forge: &Forge) {
    let names = match forge.live_repos() {
        Ok(names) => names,
        Err(e) => {
            eprintln!("mf queue: listing repos to warm: {e:#}");
            return;
        }
    };
    for name in names {
        if let Err(e) = forge.warm_queue(&name) {
            eprintln!("mf queue: warming {name}: {e:?}");
        }
    }
}

/// One pass of the whole-board warmer over every repo.
fn warm_boards(forge: &Forge) {
    let names = match forge.live_repos() {
        Ok(names) => names,
        Err(e) => {
            eprintln!("mf queue: listing repos to warm: {e:#}");
            return;
        }
    };
    for name in names {
        if let Err(e) = forge.warm_board(&name) {
            eprintln!("mf queue: warming {name}'s board: {e:?}");
        }
    }
}

/// Keeps each repo's merge queue view ready (mf-g5o, mf-cv9; Alex, 2026-12-09: anything over 1 s
/// is too slow): every few seconds it builds the copy the queue page serves when a write path has
/// marked the repo dirty (or the copy isn't there yet), so a request after mf starts, main moves or
/// a branch is pushed reads it instead of working out every branch's merge state (2.2 s for the
/// live repos, cold). The whole-board copy (also read by mf-83s's watch hub through queue_known)
/// has its own thread and loop, so a board build never delays the merge queue view's refresh.
pub fn spawn_queue_warmer(forge: std::sync::Arc<Forge>) {
    let merge = forge.clone();
    std::thread::spawn(move || loop {
        warm_merge_views(&merge);
        std::thread::sleep(std::time::Duration::from_secs(3));
    });
    std::thread::spawn(move || loop {
        warm_boards(&forge);
        std::thread::sleep(std::time::Duration::from_secs(3));
    });
}

/// What is already worked out for `(repo, main, sha)`, without computing it: the cold known-only
/// queue answer (bf-83s's watch hub before the first warm copy) leaves the rest pending.
fn against_known(repo: &std::path::Path, main: &str, sha: &str) -> Option<Against> {
    AGAINST.lock().unwrap().as_ref().and_then(|m| m.get(&(repo.to_path_buf(), main.to_string(), sha.to_string())).cloned())
}

fn against(repo: &std::path::Path, main: &str, sha: &str) -> Result<Against> {
    let key = (repo.to_path_buf(), main.to_string(), sha.to_string());
    if let Some(a) = AGAINST.lock().unwrap().as_ref().and_then(|m| m.get(&key)) {
        return Ok(a.clone());
    }
    let all_in = git::patches_all_in(repo, main, sha)?;
    let ahead = match git::count_between(repo, main, sha) {
        Ok(n) => Some(n),
        Err(e) => {
            eprintln!("mf queue: counting commits between {main} and {sha} in {}: {e:#}", repo.display());
            None
        }
    };
    let a = Against { all_in, merge: if all_in { json!({}) } else { merge_json(repo, Some(main), sha) }, ahead };
    let mut g = AGAINST.lock().unwrap();
    let m = g.get_or_insert_with(Default::default);
    if m.len() > 20_000 {
        m.clear(); // old mains' answers: never asked for again
    }
    m.insert(key, a.clone());
    Ok(a)
}

fn merge_json(repo: &std::path::Path, main: Option<&str>, sha: &str) -> Value {
    let Some(m) = main else { return json!({ "merge": "no main yet" }) };
    match git::merge_state(repo, m, sha) {
        Ok(s) if s.behind == 0 => json!({ "merge": "ready", "behind": 0 }),
        Ok(s) if s.conflicts.is_empty() => json!({ "merge": "behind", "behind": s.behind }),
        Ok(s) => json!({ "merge": "conflicts", "behind": s.behind, "conflicts": s.conflicts }),
        Err(e) => json!({ "merge": "unknown", "error": format!("{e:#}") }),
    }
}

/// A branch's unanswered review request as the queue reads it (mf-a2w, mf-nqs): when it was made,
/// on which commit, and with the author's note.
#[derive(Clone)]
struct Request {
    at: String,
    sha: String,
    note: Option<String>,
}

/// How many git-upload-pack POSTs may run at once (mf-u7x9): each full clone's pack-objects
/// memory, with one pack thread and a 16m delta base cache, stays within mf's box.
pub(crate) const CLONE_SLOTS: usize = 6;

/// The clone gate: at most [`CLONE_SLOTS`] git-upload-pack POSTs run at once. Another waits for a
/// slot, up to the caller's bound; pushes, pages and the API never take it.
pub(crate) struct CloneGate {
    active: Mutex<usize>,
    cv: Condvar,
    waiting: std::sync::atomic::AtomicUsize,
}

/// A held clone slot: dropping it frees the slot for the next waiting clone.
pub(crate) struct CloneSlot {
    gate: Arc<CloneGate>,
}

struct CloneWaiting<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for CloneWaiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl CloneGate {
    fn new() -> Self {
        CloneGate { active: Mutex::new(0), cv: Condvar::new(), waiting: Default::default() }
    }

    /// Take a slot, waiting at most `wait`; None if all six stayed busy for the whole wait.
    pub(crate) fn acquire(self: &Arc<Self>, wait: Duration) -> Option<CloneSlot> {
        let deadline = Instant::now() + wait;
        let mut n = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if *n >= CLONE_SLOTS {
            self.waiting.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _waiting = CloneWaiting(&self.waiting);
            while *n >= CLONE_SLOTS {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return None;
                }
                let (guard, timeout) = self.cv.wait_timeout(n, left).unwrap_or_else(|e| e.into_inner());
                n = guard;
                if timeout.timed_out() && *n >= CLONE_SLOTS {
                    return None;
                }
            }
        }
        *n += 1;
        Some(CloneSlot { gate: self.clone() })
    }

    #[cfg(test)]
    pub(crate) fn active(&self) -> usize {
        *self.active.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for CloneSlot {
    fn drop(&mut self) {
        let mut n = self.gate.active.lock().unwrap_or_else(|e| e.into_inner());
        *n = n.saturating_sub(1);
        self.gate.cv.notify_one();
    }
}

pub struct Forge {
    pub root: Root,
    /// Where package files and version records live (mf-chb.6): the local directory under
    /// MF_ROOT/packages today, behind the store trait.
    pub(crate) packages: Arc<dyn crate::package_store::PackageStore>,
    /// Serialises the server's own writes (notes, main). Pushes are guarded
    /// by git's ref locking; this covers read-check-write sequences.
    pub(crate) write: Mutex<()>,
    /// One release of a commit's held files at a time, by (repo, sha) (mf-6k3t).
    pub(crate) releasing: HeldLocks,
    /// Held publishes whose record couldn't be read: (tries, when the next is due, in ms).
    pub(crate) publish_unread: Mutex<std::collections::HashMap<PathBuf, (u32, u64)>>,
    /// The waits between the later tries of a held publish (mf-6k3t); after the last, it gives up.
    pub(crate) publish_later: Vec<Duration>,
    /// How long a run asks a package store it can't read before it says so (mf-hvgm).
    pub(crate) store_patience: Duration,
    /// `[serve]`'s limits; the defaults outside `mf serve`.
    pub limits: crate::config::serve::Limits,
    /// Requests being handled now, against `limits.max_requests`.
    pub(crate) busy: std::sync::atomic::AtomicUsize,
    /// git-upload-pack POSTs running now (mf-u7x9), at most [`CLONE_SLOTS`] at once.
    pub(crate) clones: Arc<CloneGate>,
    /// How long a git-upload-pack POST waits for a clone slot before a 503: `[serve]
    /// io_timeout_s` (300 s by default), the longest a request body may stall either way.
    pub(crate) upload_wait: Duration,
}


const STORE_PATIENCE: Duration = Duration::from_secs(60);

type HeldLocks = Arc<Mutex<std::collections::HashMap<(String, String), Arc<Mutex<()>>>>>;

/// What tagging a commit will release (mf-wgx.13): checked by `Forge::tag_plan`.
pub struct TagPlan {
    releases: Vec<TagRelease>,
}

struct TagRelease {
    package: String,
    built: String,
    release: String,
    version: crate::packages::VersionInfo,
}

impl Forge {
    pub fn new(root: Root) -> Forge {
        let packages = Arc::new(crate::package_store::LocalPackageStore::new(&root.dir));
        Forge { root, packages, write: Mutex::new(()), releasing: Default::default(), publish_unread: Default::default(), publish_later: later_waits(), store_patience: STORE_PATIENCE, limits: Default::default(), busy: Default::default(), clones: Arc::new(CloneGate::new()), upload_wait: Duration::from_secs(crate::config::serve::DEFAULT_IO_TIMEOUT_S) }
    }

    /// A Forge on `root` with a store other than the local directory, for tests of the seam (mf-chb.6).
    #[cfg(test)]
    pub(crate) fn with_package_store(root: Root, packages: Arc<dyn crate::package_store::PackageStore>) -> Forge {
        Forge { root, packages, write: Mutex::new(()), releasing: Default::default(), publish_unread: Default::default(), publish_later: later_waits(), store_patience: STORE_PATIENCE, limits: Default::default(), busy: Default::default(), clones: Arc::new(CloneGate::new()), upload_wait: Duration::from_secs(crate::config::serve::DEFAULT_IO_TIMEOUT_S) }
    }

    pub fn repo(&self, name: &str) -> Result<PathBuf> {
        crate::base::repo(&self.root, name)
    }

    /// A repo to write to, or act on: `repo`, unless it is archived (mf-lmtk).
    pub(crate) fn repo_to_write(&self, name: &str) -> Result<PathBuf> {
        crate::archived_repo::refuse_write(&self.root.dir, name)?;
        self.repo(name)
    }

    /// `repo_list` without the archived repositories (mf-lmtk): what background work and the queue
    /// go through.
    pub fn live_repos(&self) -> Result<Vec<String>> {
        Ok(crate::archived_repo::leave_out(&self.root.dir, self.repo_list()?))
    }

    pub fn repo_list(&self) -> Result<Vec<String>> {
        let repos_dir = self.root.repos_dir();
        let mut names: Vec<String> = std::fs::read_dir(&repos_dir)?
            .filter_map(|e| match e {
                Ok(e) => Some(e),
                Err(e) => {
                    eprintln!("mf repo list: reading {}: {e}", repos_dir.display());
                    None
                }
            })
            .filter_map(|e| e.file_name().to_str()?.strip_suffix(".git").map(str::to_string))
            .filter(|n| !n.starts_with('.')) // imports in progress
            .collect();
        names.sort();
        Ok(names)
    }

    /// Record an event in the repo's audit log, with the write lock held. The
    /// action it records has happened, so a failure to record is reported,
    /// not returned: the response's `audit` is then null.
    pub(crate) fn audit(&self, repo: &std::path::Path, p: &Principal, event: &str, details: Value) -> Value {
        match crate::audit::append(repo, p, event, details) {
            Ok(line) => line["seq"].clone(),
            Err(e) => {
                eprintln!("mf audit: {} {event}: {e:#}", repo.display());
                Value::Null
            }
        }
    }

    /// The repo's audit log, each line parsed, and whether it verifies.
    pub fn audit_show(&self, repo_name: &str) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let (text, head) = crate::audit::read(&repo)?;
        let lines: Vec<Value> = text
            .lines()
            .filter_map(|l| match serde_json::from_str(l) {
                Ok(v) => Some(v),
                Err(e) => {
                    eprintln!("mf audit: {}: unreadable line: {e}", repo.display());
                    None
                }
            })
            .collect();
        let (verified, line_head) = match crate::audit::verify_repo(&repo, None) {
            Ok(c) => (json!(true), json!(c.head)),
            Err(e) => (json!(format!("{e:#}")), Value::Null),
        };
        Ok(json!({ "repo": repo_name, "head": head, "line_head": line_head, "verified": verified, "lines": lines }))
    }

    pub fn repo_create(&self, p: &Principal, name: &str) -> Result<Value> {
        // The token's own flags cap it here, as a ceiling: the repo has no grants yet, and the
        // route's `require_star` (maintain on `*`) is the grant check (mf-3z5b).
        if !p.may_use(name) {
            return Err(Error::Forbidden(format!("this token may not use the repo {name:?}")));
        }
        let path = self.root.repo_path(name).map_err(|e| Error::BadRequest(e.to_string()))?;
        if path.exists() {
            return Err(Error::BadRequest(format!("repo {name:?} already exists")));
        }
        // Made out of sight, then moved into place, so that no one finds it half made.
        let tmp = tempfile::Builder::new().prefix(&format!(".create-{name}-")).tempdir_in(self.root.repos_dir()).map_err(|e| Error::Internal(e.into()))?;
        let made = tmp.path().join("new.git");
        git::init_bare(&made)?;
        // Reviews start on review refs: there are no notes to copy (mf-t50.2).
        crate::review::migrate(&made).map_err(Error::Internal)?;
        crate::hooks::install(&made)?;
        std::fs::rename(&made, &path).map_err(|e| match e.kind() {
            std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::AlreadyExists => Error::BadRequest(format!("repo {name:?} already exists")),
            _ => Error::Internal(anyhow::Error::from(e).context(format!("moving the new repo to {}", path.display()))),
        })?;
        let _g = self.write.lock().unwrap();
        let audit = self.audit(&path, p, "repo_create", json!({ "repo": name }));
        Ok(json!({ "name": name, "created": true, "audit": audit }))
    }

    /// Bring an existing project in, once: main (required), all tags and the
    /// named branches, fetched server-side into a new repo. No token can push
    /// main or tags, so this owner-only import is the one way history arrives;
    /// from then on the gate applies.
    pub fn repo_import(&self, p: &Principal, name: &str, from: &str, branches: &[String]) -> Result<Value> {
        // A ceiling from the token's flags; the grant check is the route's `require_star` (admin on `*`).
        if !p.may_use(name) {
            return Err(Error::Forbidden(format!("this token may not use the repo {name:?}")));
        }
        let path = self.root.repo_path(name).map_err(|e| Error::BadRequest(e.to_string()))?;
        if path.exists() {
            return Err(Error::BadRequest(format!("repo {name:?} already exists: import is for new repos")));
        }
        // Over https only, unless mf.toml's [import] allows more (mf-gah.3): file would read any
        // repo the server can (others in MF_ROOT among them, round a token's repo limits), and
        // ssh would use the server's own keys.
        let allowed = import_transports(&self.root).map_err(Error::Internal)?;
        match git::transport_of(from) {
            Some(t) if allowed.iter().any(|a| a == t) => {}
            Some(t) => {
                return Err(Error::Forbidden(format!(
                    "importing over {t} isn't allowed here: only {} (mf.toml [import] transports = [...] allows more)",
                    allowed.join(", ")
                )))
            }
            None => return Err(Error::BadRequest(format!("{from:?} isn't a source mf imports from: use an https:// URL"))),
        }
        let mut refspecs = vec!["+refs/heads/main:refs/heads/main".to_string(), "+refs/tags/*:refs/tags/*".to_string()];
        for b in branches {
            let full = git::branch_ref(b).map_err(|e| Error::BadRequest(e.to_string()))?;
            if full != MAIN {
                refspecs.push(format!("+{full}:{full}"));
            }
        }
        // Build it out of sight, then move it into place, so a failed or
        // half-done import never shows up as a repo.
        let tmp = self.root.repos_dir().join(format!(".import-{name}-{}.git", std::process::id()));
        remove_dir_best_effort(&tmp);
        let mut lfs = crate::lfs::Imported::default();
        let mut landed = false;
        let result = (|| -> anyhow::Result<()> {
            git::init_bare(&tmp)?;
            git::fetch_refs(&tmp, from, &refspecs, &allowed)?;
            if git::resolve(&tmp, MAIN)?.is_none() {
                anyhow::bail!("the source has no main branch");
            }
            // The source's LFS objects come with its refs (mf-1l2.8): fetched into the store here,
            // while the repo is out of sight, and recorded for `name` once it is in place (a claim
            // for a repo the data root doesn't list yet is one a GC pass drops as a gone repo's).
            lfs = crate::lfs::import_objects(&self.root, name, from, &tmp)?;
            crate::hooks::install(&tmp)?;
            // Marked as on review refs, with any review notes it brought copied in (mf-t50.2).
            crate::review::migrate(&tmp)?;
            std::fs::rename(&tmp, &path)?;
            landed = true;
            crate::lfs::record_imported(&self.root, name, &lfs)?;
            Ok(())
        })();
        if let Err(e) = result {
            remove_dir_best_effort(&tmp);
            if landed {
                remove_dir_best_effort(&path);
            }
            return Err(Error::BadRequest(format!("import failed: {e:#}")));
        }
        let main = git::resolve(&path, MAIN)?;
        let imported: Vec<String> = git::branches(&path)?.into_iter().map(|(r, _)| r).collect();
        let lfs_said = match (&lfs.note, lfs.objects, lfs.missing.len()) {
            (Some(note), ..) => format!(": {note}"),
            (None, 0, _) => String::new(),
            (None, n, 0) => format!(", {n} LFS object(s)"),
            (None, n, m) => format!(", {n} LFS object(s) ({m} the source no longer has)"),
        };
        eprintln!("mf: {} imported {name} from {from} (main {}){lfs_said}", p.user, main.as_deref().unwrap_or("?"));
        {
            let _g = self.write.lock().unwrap();
            let details = json!({ "repo": name, "from": from, "main": main, "branches": imported, "tags": git::tag_count(&path)? });
            self.audit(&path, p, "repo_import", details);
        }
        Ok(json!({
            "name": name, "imported": true, "from": from, "by": p.user,
            "main": main, "branches": imported, "tags": git::tag_count(&path)?, "lfs": lfs,
        }))
    }

    fn head(&self, repo: &std::path::Path, branch: &str) -> Result<(String, String)> {
        let full = git::branch_ref(branch).map_err(|e| Error::BadRequest(e.to_string()))?;
        match git::resolve(repo, &full)? {
            Some(sha) => Ok((full, sha)),
            None => Err(Error::NotFound(format!("no branch {branch:?}"))),
        }
    }

    /// Read-only review lookups also find a merged branch under its archive ref, so its closed
    /// review stays readable after mf moves the live branch out of `refs/heads/` (mf-dlf.6).
    fn review_head(&self, repo: &std::path::Path, branch: &str) -> Result<(String, String)> {
        let full = git::branch_ref(branch).map_err(|e| Error::BadRequest(e.to_string()))?;
        if let Some(sha) = git::resolve(repo, &full)? {
            return Ok((full, sha));
        }
        match crate::archive::archived_head(repo, &full)? {
            Some(sha) => Ok((full, sha)),
            None => Err(Error::NotFound(format!("no branch {branch:?}"))),
        }
    }

    /// One commit's CI as people should read it (queued while it waits in the spool).
    pub fn ci_of(&self, repo_name: &str, sha: &str) -> Result<Option<CiNote>> {
        let repo = self.repo(repo_name)?;
        Ok(self.ci_seen(repo_name, self.ci_note(&repo, sha)?, sha, &self.spooled()?))
    }

    /// How long a run of this kind usually waits for its first box, and then runs itself
    /// (mf-lhk): the CI run page says what is left from the same medians the queue page uses.
    pub fn run_typical(&self, repo_name: &str, git_ref: &str, candidate: bool) -> Option<(u64, u64)> {
        let kind = if git_ref == MAIN {
            crate::store::RUN_MAIN
        } else if candidate {
            crate::store::RUN_QUEUE
        } else {
            crate::store::RUN_BRANCH
        };
        let c = match crate::store::open(&self.root.dir) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("mf: run timing for {repo_name}: opening the store: {e:#}");
                return None;
            }
        };
        match crate::store::run_time_typical(&c) {
            Ok(typical) => typical.get(&(repo_name.to_string(), kind)).copied(),
            Err(e) => {
                eprintln!("mf: run timing for {repo_name}: {e:#}");
                None
            }
        }
    }

    pub fn ci_note(&self, repo: &std::path::Path, sha: &str) -> Result<Option<CiNote>> {
        match git::note_show(repo, CI_NOTES, sha)? {
            None => Ok(None),
            Some(s) => Ok(Some(serde_json::from_str(&s).context("bad CI note")?)),
        }
    }

    /// A commit's review requests and verdicts, in order: from its review refs once the repo's
    /// notes are copied there (mf-t50.2), else from `refs/notes/review`.
    pub fn reviews(&self, repo: &std::path::Path, sha: &str) -> Result<Vec<Review>> {
        crate::reviews::Reviews::verdicts(&crate::reviews::RepoReviews::new(repo), sha).map_err(Error::from)
    }

    /// Reviews on `full`'s head `sha`, with an approval carried from an earlier commit whose own
    /// diff has the same patch-id (mf-wbi.6).
    fn reviews_for(&self, repo: &std::path::Path, full: &str, sha: &str, main: Option<&str>) -> Result<Vec<Review>> {
        match crate::review::reviews_for_head(repo, full, sha, main)? {
            Some(v) => Ok(v),
            None => self.reviews(repo, sha),
        }
    }

    /// `reviews` for many commits: the review refs read once, or each commit's note.
    fn reviews_by_commit<'a>(&'a self, repo: &'a std::path::Path) -> Result<impl Fn(&str) -> Result<Vec<Review>> + 'a> {
        let store = crate::review::by_commit(repo)?;
        Ok(move |sha: &str| match &store {
            Some(m) => Ok(m.get(sha).cloned().unwrap_or_default()),
            None => self.reviews(repo, sha),
        })
    }

    /// Runs `f`, a long poll's sleep, without holding a request slot (mf-i3lj): a waiter takes
    /// none of the `max_requests` the server's other requests need. Its slot is taken back after,
    /// past the cap if need be: the request is already being answered.
    pub(crate) fn unslotted<T>(&self, f: impl FnOnce() -> T) -> T {
        use std::sync::atomic::Ordering::SeqCst;
        struct Back<'a>(&'a std::sync::atomic::AtomicUsize, bool);
        impl Drop for Back<'_> {
            fn drop(&mut self) {
                if self.1 {
                    self.0.fetch_add(1, SeqCst);
                }
            }
        }
        // Outside a dispatched request (a test calling the API directly) there is none to give up.
        let held = self.busy.try_update(SeqCst, SeqCst, |b| b.checked_sub(1)).is_ok();
        let _back = Back(&self.busy, held);
        f()
    }

    /// Finish a pending archive cleanup for `full` before a new branch's review or queue event.
    /// Names with no pending row take no archive lock and do nothing.
    fn finish_archive_cleanup(&self, repo_name: &str, full: &str) -> Result<()> {
        crate::archive::finish_pending_cleanup_for(self, repo_name, full).map_err(|e| {
            Error::BadRequest(format!("{} has an unfinished archive cleanup: {e:#}", full.trim_start_matches("refs/heads/")))
        })
    }

    pub fn write_ci_note(&self, repo: &std::path::Path, note: &CiNote) -> Result<()> {
        let _g = self.write.lock().unwrap();
        self.write_ci_note_locked(repo, note)
    }

    /// Reads a commit's CI note, lets `change` alter it and writes it if it says it did, with no
    /// other writer in between. The note and whether it was written; None where there is none.
    pub(crate) fn update_ci_note(&self, repo: &std::path::Path, sha: &str, change: impl FnOnce(&mut CiNote) -> bool) -> Result<Option<(CiNote, bool)>> {
        let _g = self.write.lock().unwrap();
        let Some(mut note) = self.ci_note(repo, sha)? else { return Ok(None) };
        let changed = change(&mut note);
        if changed {
            self.write_ci_note_locked(repo, &note)?;
        }
        Ok(Some((note, changed)))
    }

    fn write_ci_note_locked(&self, repo: &std::path::Path, note: &CiNote) -> Result<()> {
        // Every run says who ran it (mf-wtcx): imported ones are "github", on their own ref.
        let mut body = serde_json::to_value(note).unwrap();
        body["source"] = "mf".into();
        git::note_write(repo, CI_NOTES, &note.sha, &body.to_string())?;
        if let Some(name) = repo.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".git")) {
            mark_queue_dirty(&self.root.dir, name);
            crate::ci_evidence::note_written(&self.root.dir, name, repo, note);
        }
        Ok(())
    }

    /// A branch's (or bead's) whole outcome history (mf-em5): heads, CI runs, reviews, queue
    /// entries and drops, merges, main failures and later reverts, from refs and mf.db.
    pub fn outcome(&self, repo_name: &str, target: Option<&str>, since: Option<&str>) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let queue = crate::merge_queue::load(self).unwrap_or_default();
        crate::outcome::of(&self.root.dir, &repo, repo_name, queue, target, since)
    }

    /// Everything the gate looks at for a branch, and whether it would pass.
    pub fn status(&self, repo_name: &str, branch: &str) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let full = git::branch_ref(branch).map_err(|e| Error::BadRequest(e.to_string()))?;
        let live = git::resolve(&repo, &full)?;
        let (sha, archived) = match live {
            Some(sha) => (sha, None),
            None => match crate::archive::archived_info(&repo, &full)? {
                Some(a) => (a.current.sha.clone(), Some(a)),
                None => return Err(Error::NotFound(format!("no branch {branch:?}"))),
            },
        };
        let ci = self.ci_seen(repo_name, self.ci_note(&repo, &sha)?, &sha, &self.spooled()?);
        let main = git::resolve(&repo, MAIN)?;
        let reviews = self.reviews_for(&repo, &full, &sha, main.as_deref())?;
        let reasons = gate_reasons(&repo, &sha, ci.as_ref(), main.as_deref())?;
        let merged = match &main {
            Some(m) => git::is_ancestor(&repo, &sha, m)?,
            None => false,
        };
        let manual_archived = archived.as_ref().is_some_and(|a| a.current.manual);
        let shown_archived = archived.as_ref().filter(|a| a.current.manual);
        let reasons = if let Some(a) = &archived {
            let c = &a.current;
            if merged && !c.manual {
                vec!["already merged into main".to_string()]
            } else {
                let who = match (&c.by, &c.on_behalf_of) {
                    (Some(b), Some(o)) if b != o => format!("{b} for {o}"),
                    (Some(b), _) => b.clone(),
                    _ => "unknown".to_string(),
                };
                let why = c.why.as_deref().map(|w| format!(": {w}")).unwrap_or_default();
                let back = if c.manual {
                    format!("; restore with `mf -R {repo_name} archive --restore {branch}@{}`", &sha[..12.min(sha.len())])
                } else {
                    String::new()
                };
                vec![format!("archived by {who}{why}{back}")]
            }
        } else if merged {
            vec!["already merged into main".to_string()]
        } else {
            reasons
        };
        // Has an owner answered since the latest request (or with none made)?
        // Decided by order in the note, not by timestamps.
        let on_head: Vec<&Review> = reviews.iter().filter(|r| r.sha == sha).collect();
        let last_request = on_head.iter().rposition(|r| r.verdict == "request");
        let last_verdict = on_head.iter().rposition(|r| is_owner_verdict(r));
        let unanswered_verdict = match (last_verdict, last_request) {
            (Some(v), Some(q)) => v > q,
            (Some(_), None) => true,
            _ => false,
        };
        let merge = if manual_archived {
            json!({ "merge": "archived" })
        } else if merged {
            json!({ "merge": "merged" })
        } else {
            merge_json(&repo, main.as_deref(), &sha)
        };
        let archived_json = shown_archived.map(|a| crate::archive::info_json(a, repo_name, branch));
        Ok(json!({
            "merged": merged,
            "repo": repo_name,
            "ref": full,
            "merge": merge["merge"],
            "behind": merge["behind"],
            "conflicts": merge["conflicts"],
            "issue": issue_of(&full),
            "sha": sha,
            "main": main,
            "ci": ci,
            "reviews": reviews,
            "approved": approved(&reviews, &sha),
            "verdict": owner_verdict(&reviews, &sha),
            "requested": !manual_archived && reviews.iter().any(|r| r.verdict == "request" && r.sha == sha),
            "verdict_since_request": unanswered_verdict,
            "mergeable": reasons.is_empty(),
            "archived": archived_json,
            "reasons": reasons,
        }))
    }

    #[cfg(test)]
    pub fn approve(&self, p: &Principal, repo_name: &str, branch: &str) -> Result<Value> {
        self.review_with_queue(p, repo_name, branch, "approve", None, false)
    }

    #[cfg(test)]
    pub fn review(
        &self,
        p: &Principal,
        repo_name: &str,
        branch: &str,
        verdict: &str,
        comments: Option<String>,
    ) -> Result<Value> {
        self.review_with_queue(p, repo_name, branch, verdict, comments, false)
    }

    /// `record_verdict` on whatever commit the branch is at, for tests.
    #[cfg(test)]
    pub(crate) fn review_with_queue(&self, p: &Principal, repo_name: &str, branch: &str, verdict: &str, comments: Option<String>, no_queue: bool) -> Result<Value> {
        self.record_verdict(p, repo_name, branch, verdict, comments, no_queue, None)
    }

    /// Record a verdict on the branch's head commit. The latest verdict from
    /// each reviewer is the one that counts. With `no_queue`: an approve in a repo that names reviewers also asks the merge
    /// queue to queue the approved head when its own CI passes (mf-wbi.4), unless opted out.
    /// `expected` is the commit the reviewer read (mf-usez): with another at the branch's head,
    /// nothing is recorded or queued.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_verdict(
        &self,
        p: &Principal,
        repo_name: &str,
        branch: &str,
        verdict: &str,
        comments: Option<String>,
        no_queue: bool,
        expected: Option<&str>,
    ) -> Result<Value> {
        if !matches!(verdict, "approve" | "changes") {
            return Err(Error::BadRequest("verdict must be approve or changes".into()));
        }
        let comments = comments.filter(|c| !c.trim().is_empty());
        if verdict == "changes" && comments.is_none() {
            return Err(Error::BadRequest("say what to change: changes need comments".into()));
        }
        let repo = self.repo(repo_name)?;
        let (full, sha) = self.head(&repo, branch)?;
        // The verdict below is written for this `sha`, whatever the branch does meanwhile, so
        // comparing it is enough: a later push gets no verdict from here.
        if let Some(want) = expected
            && want != sha
        {
            return Err(Error::Refused(json!({
                "error": format!("{full} is at {sha}, not at {want}: no verdict was recorded. Read the new commits, then review again"),
                "ref": full, "sha": sha, "expected": want,
            })));
        }
        self.finish_archive_cleanup(repo_name, &full)?;
        let _g = self.write.lock().unwrap();
        let review = Review {
            verdict: verdict.into(),
            actor: p.actor(),
            role: p.role,
            on_behalf_of: p.on_behalf_of(),
            sha: sha.clone(),
            at: now(),
            comments,
            replaces: None,
            carried_from: None,
        };
        // Appended to the note as it is when written (compare-and-swap, mf-chb.2): another
        // writer's verdict is never lost.
        let mut bad = None;
        git::note_update(&repo, REVIEW_NOTES, &sha, |cur| {
            let mut reviews: Vec<Review> = match cur.as_deref().map(serde_json::from_str) {
                None => vec![],
                Some(Ok(r)) => r,
                Some(Err(e)) => {
                    bad = Some(e.to_string());
                    return None;
                }
            };
            reviews.push(review.clone());
            Some(serde_json::to_string(&reviews).unwrap())
        })?;
        if let Some(e) = bad {
            return Err(Error::Internal(anyhow::anyhow!("bad review note: {e}")));
        }
        // And on the branch's review ref (mf-t50.1): readers move there once the two agree.
        if let Err(e) = crate::review::record(&repo, &full, &review) {
            eprintln!("mf: {repo_name}: recording the verdict on {full}'s review ref: {e:#}");
        }
        // An approve's queue request takes its mark from the approval's own place in the list
        // forge.reviews reads (mf-bi3l round 5): a verdict written after this is after the mark.
        // If that read fails, leave the mark absent (the request-time fallback): the note can be
        // ahead of the review refs, so its count would hide a later changes on the refs
        // (mf-bi3l review round 7).
        let approval_seen: Option<crate::merge_queue::ReviewMark> = if verdict == "approve" {
            match self.reviews(&repo, &sha) {
                Ok(v) => Some(crate::merge_queue::ReviewMark { sha: sha.clone(), seen: v.len() as i64 }),
                Err(e) => {
                    eprintln!("mf: {repo_name}: reading {full}'s reviews after recording {}: {e:#}; its queue request uses the request time", p.actor());
                    None
                }
            }
        } else {
            None
        };
        let audit = self.audit(&repo, p, "review", json!({ "ref": full, "sha": sha, "verdict": verdict }));
        self.record_review_caller(p, repo_name, &full, verdict);
        mark_queue_dirty(&self.root.dir, repo_name);
        // Do not hold the write lock across the merge queue's own lock (mf-wbi.4).
        drop(_g);
        // A queued branch's new head, approved: its entry takes it (mf-4ep3), as the queue would at
        // its turn, so the queue page shows the head it will build.
        let mut queues_branch = false;
        if verdict == "approve" {
            match crate::merge_queue::approved_while_queued(self, repo_name, &full, &sha) {
                Ok(true) => queues_branch = true,
                Ok(false) => {}
                Err(e) => eprintln!("mf: {repo_name}: approving {full}: its queue entry: {e:#}"),
            }
        }
        let mut moved = None;
        if verdict == "approve" && !no_queue {
            let conf = crate::repoconf::RepoConfig::load_or_default(&repo);
            if !conf.reviewers.is_empty() {
                // A branch whose merge changes human-only paths is held by the queue until its
                // passkey approval exists (mf-sxdi.1): the request below asks for it, and queues
                // the branch by itself once it is given.
                match crate::merge_queue::add_when_green_approved(self, p, repo_name, &full, &sha, approval_seen) {
                    Ok((added, pending)) => queues_branch |= !added.is_empty() || !pending.is_empty(),
                    Err(e) => {
                        // Nothing was recorded or queued: the notice must not say it is queued.
                        if let Some(m) = e.downcast_ref::<crate::merge_queue::BranchMoved>() {
                            queues_branch = false;
                            moved = Some(format!("approved {full} at {}, but {m}", &sha[..12.min(sha.len())]));
                        } else {
                            eprintln!("mf: {repo_name}: approving {full}: queueing when green: {e:#}");
                        }
                    }
                }
            }
        }
        // What it does to the branch in the queue (mf-u7z0), read before anyone is told of it.
        let mut queue = (verdict == "changes").then(|| crate::merge_queue::changes_effect(self, repo_name, &repo, &full, &sha, &review.actor, review.role)).flatten();
        // An approval that holds back from queueing undoes no earlier request (mf-bpnl): say what
        // still stands, so the reviewer can withdraw it.
        if verdict == "approve" && no_queue {
            match crate::merge_queue::still_asked(self, repo_name, &full, &sha) {
                Ok(said) => queue = said,
                Err(e) => eprintln!("mf: {repo_name}: approving {full}: its queue request: {e:#}"),
            }
        }
        if verdict == "changes" {
            crate::wake::review_changes(&self.root, repo_name, &full, &sha, &p.actor(), review.comments.as_deref().unwrap_or(""));
        } else if queues_branch {
            crate::wake::event_quiet(&self.root, "review", repo_name, &full, &sha, json!({ "verdict": verdict, "by": p.actor() }));
        } else {
            crate::wake::event(&self.root, "review", repo_name, &full, &sha, json!({ "verdict": verdict, "by": p.actor() }));
        }
        // The approval of the commit that was reviewed stays recorded; the branch moved before
        // its request could be recorded, so the answer says plainly that the new head needs its
        // own review (mf-bi3l review round 8).
        if let Some(m) = moved {
            return Err(Error::BadRequest(m));
        }
        let mut out = json!({ "repo": repo_name, "ref": full, "sha": sha, "review": review, "audit": audit });
        if let Some(q) = queue {
            out["queue"] = json!(q);
        }
        Ok(out)
    }

    /// An approval of an earlier commit of the same branch whose human-only change is this one's
    /// (mf-1ta, mf-wbi.6): the merge queue rebases a branch onto a newer main, and a rebase over
    /// commits that don't change its own diff lands the same files the person approved. The
    /// branch's own diff against its merge base must have the same patch-id, and every human-only
    /// path must hold the same tree entry (mode, type and object) in the approved and rebased trees; anything else asks again.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn approval_carried_over(&self, repo: &Path, p: &Principal, full: &str, sha: &str, main: Option<&str>, human_only: &[String], action: &str, approvals: &dyn crate::approvals::Approvals) -> Result<Option<String>> {
        match approvals.signable(action) {
            crate::approvals::Signable::Yes => {}
            crate::approvals::Signable::No(_) => return Ok(None),
            crate::approvals::Signable::Unread(why) => return Err(Error::Internal(anyhow::anyhow!("{why}"))),
        }
        let Some(now_patch) = git::carried_patch_id(repo, main, sha) else { return Ok(None) };
        for (id, approved) in approvals.approved_starting(&p.user, &format!("merge {full} at "))? {
            let Some(old) = crate::policy::approved_sha(&approved, action, full, sha) else { continue };
            if !matches!(git::resolve(repo, old), Ok(Some(_))) {
                continue;
            }
            if git::carried_patch_id(repo, main, old).as_deref() != Some(now_patch.as_str()) {
                continue;
            }
            let mut same_trees = true;
            for path in human_only {
                match (git::tree_entry(repo, old, path), git::tree_entry(repo, sha, path)) {
                    (Ok(a), Ok(b)) if a == b => {}
                    _ => {
                        same_trees = false;
                        break;
                    }
                }
            }
            if same_trees {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// Fast-forward main to the branch head, only if the gate passes.
    pub fn merge(&self, p: &Principal, repo_name: &str, branch: &str) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let approvals = crate::approvals::MfApprovals::new(&self.root);
        let changes = crate::change_requests::MfChangeRequests::new(&self.root, repo_name, &repo);
        let refs = crate::refs::BareRefs::new(&repo);
        self.merge_with(p, repo_name, branch, &approvals, &changes, &refs, None)
    }

    /// What main moving to `sha` does for a branch that landed in it: its Beads record, its
    /// archive, the audit entry (`how`, completed here), its review closed and the owner's merge
    /// notice. The coordinator's is the caller's: only a merge can tell what checks remain (mf-kpq6).
    /// For the branch merged, and for one the queue closes because that one held it (mf-l8hc).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn close_landed(&self, repo: &std::path::Path, p: &Principal, repo_name: &str, full: &str, sha: &str, previous_main: Option<&str>, mut how: Value, changes: &dyn crate::change_requests::ChangeRequests, refs: &dyn crate::refs::Refs) -> Value {
        // Record the merge for its Beads comment and close now, directly after main moved and
        // before archiving or the audit (mf-vz3g): a restart right after this merge still posts
        // and closes once. A failure here is one log line and the merge still answers as merged.
        crate::issues::record_merge(&self.root, repo_name, full, sha, &p.actor(), previous_main, chrono::Utc::now().timestamp());
        let archived = match crate::archive::archive_landed(refs, full, sha) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("mf: archiving {full} after merge: {e:#}");
                None
            }
        };
        how["ref"] = json!(full);
        how["sha"] = json!(sha);
        how["previous_main"] = json!(previous_main);
        how["archived"] = json!(archived);
        let audit = self.audit(repo, p, "merge", how);
        // The branch's review is closed: its name's next review starts a new one (mf-t50.1).
        let change = crate::change_requests::Change { repo: repo_name.to_string(), git_ref: full.to_string(), sha: sha.to_string(), actor: p.actor(), queued_by: None };
        if let Err(e) = changes.landed(&change, sha) {
            eprintln!("mf: {repo_name}: closing {full}'s review ref: {e:#}");
        }
        crate::wake::merged(&self.root, repo_name, full, sha, &p.actor(), previous_main);
        audit
    }

    /// `merge` through the given approvals and change-request adapters (the merge queue passes
    /// its own, so tests can drive it with fakes). The branch is archived through `refs` (mf-dlf.6).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn merge_with(&self, p: &Principal, repo_name: &str, branch: &str, approvals: &dyn crate::approvals::Approvals, changes: &dyn crate::change_requests::ChangeRequests, refs: &dyn crate::refs::Refs, head: Option<&str>) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let (full, sha) = self.head(&repo, branch)?;
        if full == MAIN {
            return Err(Error::BadRequest("cannot merge main into itself".into()));
        }
        let _g = self.write.lock().unwrap();
        let ci = self.ci_note(&repo, &sha)?;
        let main = git::resolve(&repo, MAIN)?;
        let reasons = gate_reasons(&repo, &sha, ci.as_ref(), main.as_deref())?;
        if !reasons.is_empty() {
            return Err(Error::Refused(json!({
                "error": "merge refused", "ref": full, "sha": sha, "reasons": reasons
            })));
        }
        // Main never moves onto history from before a rewrite (mf-eh3u.2), whatever a branch
        // pushed before the push guard holds: checked here, under the lock and before anything
        // (a passkey approval) is used, so the queue's candidates, which land through here, are too.
        if let Err(why) = crate::push_guard::check_merge(&self.root, &repo, repo_name, &full, &sha) {
            return Err(Error::Refused(json!({ "error": "merge refused", "ref": full, "sha": sha, "reasons": [why] })));
        }
        // Unresolved review threads hold the merge where main's policy says so (mf-t50.5).
        if crate::policy::unresolved_threads_hold(&repo)
            && let Some((_, at, _)) = crate::review::of_branch(&repo, &full)?.filter(|(_, _, d)| d.closed.is_none())
        {
            let open: Vec<(String, Value)> = crate::review::threads(&repo, &at)?
                .into_iter()
                .filter(|t| matches!(t.state.as_str(), "open" | "addressed"))
                .map(|t| {
                    let at = t
                        .anchor
                        .as_ref()
                        .map(|a| match a.lines {
                            Some([n, _]) => format!(" on {}:{n}", a.path),
                            None => format!(" on {}", a.path),
                        })
                        .unwrap_or_default();
                    let said = t.messages.first().and_then(|m| m.body.as_deref()).and_then(|b| b.lines().next()).unwrap_or("");
                    (format!("thread {} is {}{at}: {said}", t.id, t.state), json!({ "id": t.id, "at": at }))
                })
                .collect();
            if !open.is_empty() {
                let (mut reasons, threads): (Vec<String>, Vec<Value>) = open.into_iter().unzip();
                reasons.push(format!("this repo's policy holds merges on unresolved threads: resolve or dismiss them (mf review threads {} --open)", full.trim_start_matches("refs/heads/")));
                return Err(Error::Refused(json!({ "error": "merge refused", "ref": full, "sha": sha, "reasons": reasons, "threads": threads })));
            }
        }
        // Human-only paths (mf-spl.1, mf-spl.6): a merge changing one needs the person's passkey
        // approval of exactly this merge; the policy is main's, never the branch's.
        let human_only = crate::policy::human_only_changes(&repo, main.as_deref(), &sha)?;
        let mut approval = None;
        if !human_only.is_empty() {
            let digest = crate::policy::protected_digest(&repo, main.as_deref(), &sha, &human_only)?;
            let action_text = crate::policy::merge_action(repo_name, &full, &sha, &human_only, &digest);
            if let Some(why) = approvals.signable(&action_text).refusal() {
                return Err(Error::Refused(json!({
                    "error": why.clone(), "ref": full, "sha": sha, "human_only": human_only,
                    "reasons": [why],
                })));
            }
            let carried = self.approval_carried_over(&repo, p, &full, &sha, main.as_deref(), &human_only, &action_text, approvals)?;
            let found: std::result::Result<String, Value> = match carried {
                Some(id) => Ok(id),
                None => {
                    let action = crate::approvals::Action { user: p.user.clone(), asked_by: p.actor(), text: action_text };
                    let ask = approvals.ask(&action)?;
                    match approvals.state(&ask)? {
                        crate::approvals::Approval::Approved(proof) => Ok(proof.id),
                        crate::approvals::Approval::Pending { id, url } => Err(json!({
                            "id": id, "user": action.user, "action": action.text, "url": url, "state": "waiting"
                        })),
                        crate::approvals::Approval::Expired => Err(json!({
                            "id": ask.id, "user": action.user, "action": action.text, "url": ask.url, "state": "expired"
                        })),
                        crate::approvals::Approval::Refused(why) => {
                            return Err(Error::Refused(json!({ "error": format!("approval refused: {why}"), "approver": p.user })));
                        }
                    }
                }
            };
            match found {
                Ok(id) => approval = Some(id),
                Err(ask) => {
                    return Err(Error::Refused(json!({
                        "error": format!("merge waits for {}'s passkey approval: it changes human-only paths", p.user),
                        "ref": full, "sha": sha, "human_only": human_only,
                        "reasons": [format!("changes human-only paths ({}): approve it with your passkey at {}, then merge again", human_only.join(", "), ask["url"].as_str().unwrap_or("?"))],
                        "approval": ask,
                    })));
                }
            }
        }
        let old = main.clone().unwrap_or_else(|| git::ZERO.to_string());
        if old != sha {
            crate::archived_repo::reset::disarm(&self.root, repo_name)?;
        }
        git::update_ref(&repo, MAIN, &sha, &old, &format!("mf merge {full} by {}", p.user))?;
        mark_queue_dirty(&self.root.dir, repo_name);
        // Main as it was before this merge (mf-spl.6): the workflows a publishing job on main
        // runs from, so a branch can't change what gets signed by merging.
        if let Some(m) = &main
            && let Err(e) = git::update_ref(&repo, &crate::ci_publish::base_ref(&sha), m, git::ZERO, "mf merge: main before")
        {
            eprintln!("mf merge: recording main before {}: {e:#}", &sha[..12]);
        }
        let how = json!({ "head": head.unwrap_or(&sha), "human_only": human_only, "approval": approval });
        let audit = self.close_landed(&repo, p, repo_name, &full, &sha, main.as_deref(), how, changes, refs);
        // Snapshot the checks after main-before is recorded and before main CI is spooled.
        crate::wake::coordinator::merged(self, repo_name, &full, &sha, ci.as_ref(), head.is_some());
        // Main's own jobs (a build filtered to main) run now; jobs that already
        // passed for this commit are not run again.
        let job = crate::hooks::Job { repo: repo_name.into(), git_ref: MAIN.into(), sha: sha.clone(), pushed_by: p.actor(), on_behalf_of: p.on_behalf_of(), scheduled: vec![], candidate: None };
        if let Err(e) = crate::hooks::spool_job(&self.root.dir, &job) {
            eprintln!("mf merge: queueing main's run: {e:#}");
        }
        let issue = issue_of(&full);
        // An approved branch main just moved past hears from its owner wake-up (mf-wbi.2).
        crate::wake::main_moved(&self.root, repo_name, &sha, main.as_deref(), Some(&full));
        // Mirrors configured with on_merge push off the merge's path (mf-msg): the merge never
        // waits for a remote, and a failed push is recorded and retried on the schedule.
        crate::mirror::after_merge(&self.root, repo_name);
        Ok(json!({ "repo": repo_name, "ref": full, "issue": issue, "merged": sha, "previous_main": main, "audit": audit }))
    }

    /// A commit as an installation asks about it: its full id, whether it is
    /// on main (main's head or an ancestor) and how many commits behind main's
    /// head, and, with `since`, whether it descends from (or is) that commit;
    /// and its CI note, if it has one.
    /// A commit named by its id (4 to 40 hex digits) or `main`; nothing else,
    /// so no ref syntax reaches git.
    fn rev(&self, repo: &std::path::Path, s: &str) -> Result<Option<String>> {
        if s == "main" {
            return Ok(git::resolve(repo, MAIN)?);
        }
        if !((4..=40).contains(&s.len()) && s.chars().all(|c| c.is_ascii_hexdigit())) {
            return Err(Error::BadRequest(format!("{s:?}: a commit id (4 to 40 hex digits) or main")));
        }
        Ok(git::resolve(repo, &s.to_ascii_lowercase())?)
    }

    pub fn commit(&self, repo_name: &str, rev: &str, since: Option<&str>) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let lookup = |s: &str| self.rev(&repo, s);
        let sha = lookup(rev)?.ok_or_else(|| Error::NotFound(format!("no commit {rev} (unknown or ambiguous)")))?;
        let main = git::resolve(&repo, MAIN)?;
        let on_main = match &main {
            Some(m) => git::is_ancestor(&repo, &sha, m)?,
            None => false,
        };
        let behind = match (&main, on_main) {
            (Some(m), true) => Some(git::count_between(&repo, &sha, m)?),
            _ => None,
        };
        let descends = match since {
            None => None,
            Some(b) => Some(match lookup(b)? {
                Some(base) => git::is_ancestor(&repo, &base, &sha)?,
                None => false,
            }),
        };
        let ci = self.ci_note(&repo, &sha)?;
        Ok(json!({
            "repo": repo_name, "sha": sha, "main": main, "on_main": on_main,
            "behind_main": behind, "since": since, "descends": descends, "ci": ci,
        }))
    }

    /// The newest review on the branch: on its head, or on an earlier commit
    /// since main (what an agent reads after pushing fixes).
    pub fn review_show(&self, repo_name: &str, branch: &str) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let (full, head) = self.review_head(&repo, branch)?;
        let archived_info = if git::resolve(&repo, &full)?.is_none() {
            crate::archive::archived_info(&repo, &full)?
        } else {
            None
        };
        let manual_archived = archived_info.as_ref().is_some_and(|a| a.current.manual);
        let archived = archived_info.as_ref().filter(|a| a.current.manual).map(|a| crate::archive::info_json(a, repo_name, branch));
        let main = git::resolve(&repo, MAIN)?;
        let mut commits = git::rev_list(&repo, &head, main.as_deref(), 500)?;
        // A merged branch has no commits beyond main; its head still has its reviews.
        if commits.first() != Some(&head) {
            commits.insert(0, head.clone());
        }
        // The threads still to act on, beside the verdict (mf-t50.3): what an agent reads.
        // An archived branch's review is closed: its request and open threads no longer count.
        let open = if manual_archived {
            vec![]
        } else {
            match crate::review::of_branch(&repo, &full)? {
                // A review closed because its branch was archived no longer shows its threads; a
                // landed branch's closed review keeps showing what it always showed.
                Some((_, _, doc)) if doc.closed.as_deref() == Some("archived") => vec![],
                Some((_, at, _)) => with_now(&repo, &head, crate::review::threads(&repo, &at)?.into_iter().filter(|t| matches!(t.state.as_str(), "open" | "addressed")).collect())?,
                _ => vec![],
            }
        };
        // Read once: a walk back over many commits reads one map, not every review per commit.
        let all = self.reviews_by_commit(&repo)?;
        let on_head = match crate::review::reviews_for_head(&repo, &full, &head, main.as_deref())? {
            Some(v) => v,
            None => all(&head)?,
        };
        // Review asked for on the head and not answered since (by order, as `status`): the review
        // page's "review requested" (mf-t50.6).
        let requested = !manual_archived
            && match (on_head.iter().rposition(|r| r.verdict == "request"), on_head.iter().rposition(is_owner_verdict)) {
                (Some(q), Some(v)) => q > v,
                (Some(_), None) => true,
                _ => false,
            };
        // Only an owner's verdict is a review; requests are not. A carried approval is a review
        // of this head (mf-wbi.6), so it is answered here before walking back.
        if let Some(latest) = on_head.iter().rev().find(|r| is_owner_verdict(r)) {
            return Ok(json!({
                "repo": repo_name, "ref": full, "head": head,
                "reviewed": head, "for_head": true, "commits_since": 0,
                "review": latest, "threads": open, "requested": requested,
                "archived": archived,
            }));
        }
        for (i, sha) in commits.iter().enumerate() {
            let reviews = all(sha)?;
            // Only an owner's verdict is a review; requests are not.
            if let Some(latest) = reviews.iter().rev().find(|r| is_owner_verdict(r)) {
                return Ok(json!({
                    "repo": repo_name, "ref": full, "head": head,
                    "reviewed": sha, "for_head": i == 0, "commits_since": i,
                    "review": latest, "threads": open, "requested": requested,
                    "archived": archived,
                }));
            }
        }
        Ok(json!({ "repo": repo_name, "ref": full, "head": head, "review": null, "threads": open, "requested": requested, "archived": archived }))
    }

    /// The branch's changes against main, as `git diff main...<branch>` (from where they part), for
    /// the review page (mf-t50.6): see `diff::diff`, cut at `diff::LIMITS`.
    pub fn diff(&self, repo_name: &str, branch: &str) -> Result<Value> {
        self.diff_within(repo_name, branch, &crate::diff::LIMITS)
    }

    pub(crate) fn diff_within(&self, repo_name: &str, branch: &str, lim: &crate::diff::Limits) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let (full, head) = self.head(&repo, branch)?;
        let main = git::resolve(&repo, MAIN)?;
        let base = match &main {
            Some(m) => git::merge_base(&repo, m, &head)?.unwrap_or_else(|| crate::diff::EMPTY_TREE.to_string()),
            None => crate::diff::EMPTY_TREE.to_string(),
        };
        let mut v = crate::diff::diff(&repo, &base, &head, lim)?;
        v["repo"] = json!(repo_name);
        v["ref"] = json!(full);
        v["head"] = json!(head);
        v["main"] = json!(main);
        v["base"] = json!(base);
        Ok(v)
    }

    /// Does `act` on the branch's review threads (mf-t50.3): opens a thread on lines of a file or
    /// the whole branch, replies, marks addressed, resolves, dismisses or reopens one. The branch's
    /// owner hears of it as they hear of verdicts.
    pub fn review_thread(&self, p: &Principal, repo_name: &str, branch: &str, act: crate::review::Act) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let (full, sha) = self.head(&repo, branch)?;
        self.finish_archive_cleanup(repo_name, &full)?;
        let _g = self.write.lock().unwrap();
        let actor = p.actor();
        let behalf = p.on_behalf_of();
        let who = crate::review::Who { actor: &actor, user: &p.user, on_behalf_of: behalf.as_deref(), owner: p.role == Role::Owner };
        let t = crate::review::act(&repo, &full, &sha, &who, act).map_err(|e| Error::BadRequest(format!("{e:#}")))?;
        let last = t.messages.last().map(|m| m.kind.clone()).unwrap_or_default();
        let audit = self.audit(&repo, p, "review_thread", json!({ "ref": full, "sha": sha, "thread": t.id, "kind": last, "state": t.state }));
        mark_queue_dirty(&self.root.dir, repo_name);
        crate::wake::event(&self.root, "review_thread", repo_name, &full, &sha, json!({ "thread": t.id, "kind": last, "state": t.state, "by": actor }));
        Ok(json!({ "repo": repo_name, "ref": full, "sha": sha, "thread": t, "audit": audit }))
    }

    /// The branch's review threads (its open review's, else its last one's): all, or only those
    /// still to act on (open and addressed).
    pub fn review_threads(&self, repo_name: &str, branch: &str, open_only: bool) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let (full, head) = self.review_head(&repo, branch)?;
        let Some((n, at, doc)) = crate::review::of_branch(&repo, &full)? else {
            return Ok(json!({ "repo": repo_name, "ref": full, "head": head, "review": null, "threads": [] }));
        };
        let threads: Vec<crate::review::Thread> = if doc.closed.as_deref() == Some("archived") || (open_only && doc.closed.is_some()) {
            vec![]
        } else {
            crate::review::threads(&repo, &at)?.into_iter().filter(|t| !open_only || matches!(t.state.as_str(), "open" | "addressed")).collect()
        };
        Ok(json!({ "repo": repo_name, "ref": full, "head": head, "review": n, "closed": doc.closed, "threads": with_now(&repo, &head, threads)? }))
    }

    /// Has review been requested on any commit of this branch since main?
    pub fn ever_requested(&self, repo: &std::path::Path, head: &str) -> Result<bool> {
        let main = git::resolve(repo, MAIN)?;
        let all = self.reviews_by_commit(repo)?;
        for sha in git::rev_list(repo, head, main.as_deref(), 200)? {
            if all(&sha)?.iter().any(|r| r.verdict == "request") {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the person who was asked about `full`'s merge has signed what `sha`'s needs
    /// (mf-elq1). False when nobody was asked or it can't be told.
    pub(crate) fn passkey_signed(&self, repo_name: &str, repo: &std::path::Path, full: &str, sha: &str) -> bool {
        let Some(user) = crate::merge_asks::asked_of(&self.root, repo_name, full) else { return false };
        matches!(crate::merge_queue::passkey_needed(self, repo, repo_name, full, sha, &user), Ok(None))
    }

    /// `GET /api/needs` (mf-ys9.2): what the dashboard needs beyond the queue: the approvals
    /// waiting for this person's passkey, and each repo's main and its CI.
    pub fn needs(&self, p: &Principal) -> Result<Value> {
        // Only requests that still stand (mf-elq1): one per branch, and none that can't be signed.
        let approvals: Vec<Value> = match crate::passkeys::waiting_for(&self.root, &p.user) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("mf: reading waiting approvals for {}: {e:#}; showing none", p.user);
                Vec::new()
            }
        }
        .into_iter()
        // A merge ask names its repo: one the token's grants don't let it read isn't listed
        // (mf-3z5b). Other asks are free text with no repo to judge by.
        .filter(|a| merge_ask_repo(a["action"].as_str().unwrap_or("")).is_none_or(|r| crate::grants::may_read(&self.root, p, r)))
        .collect();
        let mut mains = vec![];
        for name in self.live_repos()?.into_iter().filter(|r| crate::grants::may_read(&self.root, p, r)) {
            let repo = self.repo(&name)?;
            let Some(sha) = git::resolve(&repo, MAIN)? else { continue };
            let ci = self.ci_note(&repo, &sha)?.filter(|n| n.sha == sha);
            mains.push(json!({
                "repo": name,
                "sha": sha,
                "status": ci.as_ref().map(|n| n.status.clone()),
                "warning_count": ci.as_ref().map(|n| n.warning_count()).unwrap_or(0),
                "summary": ci.as_ref().and_then(|n| n.summary.clone()),
                "run": ci.as_ref().map(|n| n.run),
            }));
        }
        Ok(json!({ "user": p.user, "approvals": approvals, "mains": mains }))
    }

    /// The whole queue board, built now (the tests' view; the API reads `queue_fresh` for `--all`).
    #[cfg(test)]
    pub fn queue(&self, only: Option<&str>) -> Result<Value> {
        self.queue_with(only, 8, None, None, false)
    }

    /// A detached handle for a background board build: shares the data root, not this `Forge`'s
    /// write lock or request counter.
    fn detached(&self) -> Forge {
        Forge { root: Root { dir: self.root.dir.clone(), config: self.root.config.clone() }, packages: self.packages.clone(), write: Mutex::new(()), releasing: self.releasing.clone(), publish_unread: Default::default(), publish_later: self.publish_later.clone(), store_patience: self.store_patience, limits: self.limits, busy: Default::default(), clones: self.clones.clone(), upload_wait: self.upload_wait }
    }

    /// Builds one repo's whole board into its cache. Takes its dirty mark before building so a
    /// write during the build marks it again.
    fn build_board(&self, name: &str, path: &Path, fill_threads: usize) -> Result<Vec<Value>> {
        // best effort because taking the mark only controls when the cache next rebuilds.
        take_board_dirty(&self.root.dir, name);
        let started = chrono::Utc::now();
        let items = self.queue_with(Some(name), fill_threads, None, None, false).inspect_err(|_| board_cache_failed(path))?.as_array().cloned().unwrap_or_default();
        board_cache_put(path, items.clone(), started, chrono::Utc::now());
        Ok(items)
    }

    /// Starts one background board rebuild if none is running (the first reader after a dirty
    /// mark, or the warmer at low priority). The build slot is claimed here, before the thread
    /// is spawned, so a burst of dirty readers starts one thread, not one each.
    fn kick_board_build(&self, name: &str, path: &Path, fill_threads: usize) {
        if board_is_building(path) {
            return;
        }
        let Some(claim) = claim_build_slot(&board_build_key(path)) else { return };
        let forge = self.detached();
        let (name, path) = (name.to_string(), path.to_path_buf());
        std::thread::spawn(move || {
            let _claim = claim;
            let built = board_build_now(&path, || forge.build_board(&name, &path, fill_threads).map(|_| ()).inspect_err(|_| mark_board_dirty(&forge.root.dir, &name)));
            if let Err(e) = built {
                eprintln!("mf queue: building {name}'s board: {e}");
            }
        });
    }

    /// Rebuilds a repo's board in the warmer when a write marked it dirty, no copy exists, or the
    /// copy is 30 s old. Runs at low priority (2 fill threads), never waited on by requests.
    fn warm_board(&self, name: &str) -> Result<bool> {
        let path = self.root.repo_path(name).map_err(|e| Error::BadRequest(e.to_string()))?;
        let stale = board_cached(&path).is_none_or(|c| (chrono::Utc::now() - c.built).num_seconds() >= 30);
        if !board_dirty(&self.root.dir, name) && !stale {
            return Ok(false);
        }
        match board_build_once(&path, std::time::Duration::ZERO, || self.build_board(name, &path, 2)) {
            None => Ok(false),
            Some(Ok(_)) => Ok(true),
            Some(Err(e)) => {
                mark_board_dirty(&self.root.dir, name);
                Err(e)
            }
        }
    }

    /// The whole-repo board for `mf queue --all` and the branches page (mf-cv9): the last copy
    /// is served at once with its `queue_age_s`; a dirty or stale copy is rebuilt in the
    /// background (one build per repo), and the reader never waits for it. Only a cold read (no
    /// copy yet) builds synchronously, guarded by the same one-build slot with a bounded wait;
    /// if another cold build is still running after that, this read fails 503 rather than
    /// starting an unguarded build.
    pub fn queue_fresh(&self, only: Option<&str>) -> Result<Value> {
        let repos = match only {
            Some(r) => {
                self.repo(r)?;
                vec![r.to_string()]
            }
            None => self.live_repos()?,
        };
        let mut items = vec![];
        for name in repos {
            let path = self.root.repo_path(&name).map_err(|e| Error::BadRequest(e.to_string()))?;
            if let Some(c) = board_cached(&path) {
                let age = (chrono::Utc::now() - c.built).num_seconds().max(0);
                if board_dirty(&self.root.dir, &name) || age >= 30 {
                    self.kick_board_build(&name, &path, 2);
                }
                items.append(&mut aged(c, age));
                continue;
            }
            // Cold: no copy yet. One guarded build (up to BOARD_READ_WAIT) or a fast 503.
            const BOARD_READ_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
            let built = board_build_once(&path, BOARD_READ_WAIT, || {
                self.build_board(&name, &path, 8).inspect_err(|_| mark_board_dirty(&self.root.dir, &name))
            });
            match built {
                Some(Ok(mut rows)) => {
                    for row in rows.iter_mut() {
                        if let Some(o) = row.as_object_mut() {
                            o.insert("queue_age_s".into(), json!(0));
                        }
                    }
                    items.append(&mut rows);
                }
                Some(Err(e)) => return Err(e),
                None => match board_cached(&path) {
                    Some(c) => {
                        let age = (chrono::Utc::now() - c.built).num_seconds().max(0);
                        items.append(&mut aged(c, age));
                    }
                    None => return Err(Error::Unavailable(format!("{name}'s queue board is still being built: retry shortly"))),
                },
            }
        }
        Ok(json!(items))
    }

    /// One repo's read-only queue inputs, from the cache while its git refs are unchanged, else
    /// built once for all callers.
    fn repo_base(&self, name: &str, repo: &Path) -> Result<Arc<QueueBase>> {
        let fingerprint = crate::git::ref_fingerprint(repo)?;
        let cached = |fp: &str| QUEUE_BASE.lock().unwrap().as_ref().and_then(|m| m.get(repo)).filter(|(f, _)| f == fp).map(|(_, b)| b.clone());
        if let Some(b) = cached(&fingerprint) {
            return Ok(b);
        }
        // One base build per repo: concurrent readers of different actors wait for it instead of
        // each scanning branches, notes and reviews. A write during it changes the stamp or refs;
        // the next call builds again.
        let key = repo.join(".queue-base");
        for _ in 0..2 {
            if let Some(b) = cached(&fingerprint) {
                return Ok(b);
            }
            let built = queue_build_once(&key, std::time::Duration::from_secs(10), || -> Result<Arc<QueueBase>> {
                let b = Arc::new(self.build_queue_base(name, repo)?);
                let mut g = QUEUE_BASE.lock().unwrap();
                let m = g.get_or_insert_with(Default::default);
                if m.len() > 1000 {
                    m.clear();
                }
                m.insert(repo.to_path_buf(), (fingerprint.clone(), b.clone()));
                Ok(b)
            });
            if let Some(r) = built {
                return r;
            }
        }
        // The builder failed or was cancelled: try one base read, else report no answer rather
        // than build without the guard.
        cached(&fingerprint).ok_or_else(|| Error::Unavailable(format!("{name}'s queue inputs are still being built: retry shortly")))
    }

    fn build_queue_base(&self, name: &str, repo: &Path) -> Result<QueueBase> {
        let main = crate::git::resolve(repo, MAIN)?;
        let conf = crate::repoconf::RepoConfig::load_or_default(repo);
        let all_branches: Vec<(String, String)> = match &main {
            Some(m) => crate::git::branches_not_merged(repo, m)?,
            None => crate::git::branches(repo)?,
        }
        .into_iter()
        .filter(|(full, _)| full != MAIN && !conf.ignores(full.trim_start_matches("refs/heads/")))
        .collect();
        let all_reviews = crate::review::if_migrated(repo)?;
        let mut requests: std::collections::HashMap<String, Request> = Default::default();
        for (_, _, d) in all_reviews.iter().flatten().filter(|(_, _, d)| d.closed.is_none()) {
            let Some(branch) = d.branch.as_deref() else { continue };
            let last_request = d.verdicts.iter().rposition(|r| r.verdict == "request");
            let last_verdict = d.verdicts.iter().rposition(is_owner_verdict);
            if let Some(q) = last_request
                && last_verdict.is_none_or(|v| q > v)
            {
                let r = &d.verdicts[q];
                requests.insert(branch.to_string(), Request { at: r.at.clone(), sha: r.sha.clone(), note: r.comments.clone() });
            }
        }
        let requested_refs: std::collections::HashSet<String> = requests.keys().cloned().collect();
        let threads_open = all_reviews.as_deref().map(crate::review::threads_open_of).unwrap_or_default();
        let newest: std::collections::HashMap<String, crate::review::Doc> = all_reviews
            .iter()
            .flatten()
            .filter(|(_, _, d)| d.closed.as_deref() != Some("archived"))
            .filter_map(|(_, _, d)| Some((d.branch.clone()?, d.clone())))
            .collect();
        let shas: Vec<String> = all_branches.iter().map(|(_, s)| s.clone()).collect();
        let ci_notes_raw = crate::git::notes_for(repo, CI_NOTES, &shas)?;
        let mut ci_notes: std::collections::HashMap<String, CiNote> = Default::default();
        for (sha, n) in ci_notes_raw {
            ci_notes.insert(sha, serde_json::from_str(&n).context("bad CI note")?);
        }
        let mut review_notes: std::collections::HashMap<String, Vec<Review>> = match all_reviews.as_deref().map(crate::review::verdicts_of) {
            Some(m) => m,
            None => crate::git::notes_for(repo, REVIEW_NOTES, &shas)?.into_iter().map(|(k, n)| Ok((k, serde_json::from_str(&n).context("bad review note")?))).collect::<anyhow::Result<_>>()?,
        };
        for (full, sha) in &all_branches {
            let current = review_notes.get(sha).cloned().unwrap_or_default();
            if let Some(doc) = newest.get(full).filter(|d| d.closed.is_none())
                && let Err(e) = crate::review::carried_verdicts(repo, sha, main.as_deref(), current, &doc.verdicts).map(|eff| {
                    review_notes.insert(sha.clone(), eff);
                })
            {
                eprintln!("mf: {name}: carrying approvals to {full}: {e:#}");
            }
        }
        let stacked = match &main {
            Some(m) if all_branches.len() > 1 => crate::git::stacked_heads(repo, m, &all_branches)?,
            _ => Default::default(),
        };
        Ok(QueueBase { main, branches: all_branches, conf, all_reviews, requests, requested_refs, review_notes, threads_open, newest, ci_notes, stacked })
    }

    /// The whole board from its warm copy (mf-83s's watch hub reads this once a second, never
    /// queue_fresh): rows carry numeric `queue_age_s` once the warmer has built the copy; before
    /// that, a cold known-only answer with pending rows and a null age, as before (mf-cv9 review).
    pub fn queue_known(&self, only: Option<&str>) -> Result<Value> {
        let repos = match only {
            Some(r) => {
                self.repo(r)?;
                vec![r.to_string()]
            }
            None => self.live_repos()?,
        };
        let mut items = vec![];
        for name in repos {
            let path = self.root.repo_path(&name).map_err(|e| Error::BadRequest(e.to_string()))?;
            let Some(c) = board_cached(&path) else {
                let cold = self.queue_with(Some(&name), 0, None, None, true)?;
                if let Some(rows) = cold.as_array() {
                    for mut i in rows.clone() {
                        if let Some(o) = i.as_object_mut() {
                            o.insert("queue_age_s".into(), json!(null));
                        }
                        items.push(i);
                    }
                }
                continue;
            };
            let age = (chrono::Utc::now() - c.built).num_seconds().max(0);
            for mut i in c.items {
                if let Some(o) = i.as_object_mut() {
                    o.insert("queue_age_s".into(), json!(age));
                }
                items.push(i);
            }
        }
        Ok(json!(items))
    }

    /// `mf queue` for one asker: the merge queue's open branches, the branches the asker owns
    /// (its token's actor in `branch_owner`), and other authors' branches with an open review
    /// request (so reviewers keep their work list), with merge checks only for the asker's own
    /// branches (mf-cv9). The merge queue's own rows never wait on a per-branch merge check.
    pub fn queue_for(&self, only: Option<&str>, actor: &str) -> Result<Value> {
        self.queue_with(only, 8, Some(actor), None, false)
    }

    /// The branches a reviewer should look at now (mf-dlf.3): current head green with no verdict,
    /// plus branches whose review request is still unanswered, oldest first, drafts, queued and
    /// merged branches left out. Built from `queue_fresh`'s cached board (mf-cv9), so a sweep never
    /// starts an unguarded whole-board build; rows can be up to 30 s stale (`queue_age_s`).
    pub fn queue_needs_review(&self, only: Option<&str>) -> Result<Value> {
        let v = self.queue_fresh(only)?;
        let mut items: Vec<Value> = v
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|i| i["needs_review"] == true && i["merge_queue"].is_null())
            .collect();
        // Oldest wait first: an unanswered request since it was asked, a green unrequested head
        // since its passing CI run started. Ties keep the queue's deterministic repo/ref order.
        items.sort_by(|a, b| a["review_since"].as_str().unwrap_or("").cmp(b["review_since"].as_str().unwrap_or("")));
        Ok(json!(items))
    }

    /// The branches of one issue (or epic), for `mf resolve` (mf-cv9): no other branch's merge
    /// state is worked out, so resolving an id does not build the whole board.
    pub fn queue_issue(&self, only: Option<&str>, issue: &str) -> Result<Value> {
        self.queue_with(only, 8, None, Some(issue), false)
    }

    /// One repo's merge queue as the page draws it (mf-cv9): only the queue's own state, places,
    /// batch, its run and the next batch; no branch's merge state against main is computed.
    fn merge_queue_view(&self, name: &str) -> Result<Value> {
        let repo = self.repo(name)?;
        let entries: Vec<(String, String, usize, crate::merge_queue::Entry)> = crate::merge_queue::places(self).into_iter().filter(|(r, ..)| r == name).collect();
        let shas: Vec<String> = entries.iter().filter_map(|(_, _, _, e)| e.sha.clone()).collect();
        let notes_map: std::collections::HashMap<String, CiNote> = match shas.is_empty() {
            true => Default::default(),
            false => git::notes_for(&repo, CI_NOTES, &shas)?
                .into_iter()
                .filter_map(|(s, n)| match serde_json::from_str::<CiNote>(&n) {
                    Ok(note) if note.sha == s => Some((s, note)),
                    Ok(_) => None,
                    Err(e) => {
                        eprintln!("mf queue: {name}: unreadable CI note for {s}: {e}");
                        None
                    }
                })
                .collect(),
        };
        // The queue's own sentences (mf-pg06.8), and how long its jobs usually take.
        let queued_at = crate::store::open(&self.root.dir).and_then(|c| crate::store::spool_since(&c)).unwrap_or_default();
        let gather = crate::waiting::gather::Repo::read(self, name, queued_at, self.spooled()?);
        let mut batch = crate::merge_queue::batch_block(name, &entries, &notes_map, crate::merge_queue::batch_size(self, name));
        crate::merge_queue::attach_usual(&mut batch, gather.usual());
        crate::merge_queue::attach_held_since(self, name, &mut batch);
        let conf = crate::repoconf::RepoConfig::load_or_default(&repo);
        let all_reviews = crate::review::if_migrated(&repo)?;
        let threads_open = all_reviews.as_deref().map(crate::review::threads_open_of).unwrap_or_default();
        let mut places = vec![];
        for (_, full, place, e) in &entries {
            let issue = issue_of(full);
            let issue_url = issue.as_deref().and_then(|i| conf.issue_link(i));
            let cand = e.sha.clone().filter(|_| e.state == "rebased");
            let ci = e.sha.as_ref().and_then(|s| notes_map.get(s)).map(|n| n.status.clone());
            let warning_count = e.sha.as_ref().and_then(|s| notes_map.get(s)).map(|n| n.warning_count()).unwrap_or(0);
            places.push(json!({
                "repo": name,
                "ref": full,
                "place": place,
                "state": e.state,
                "why": e.why,
                "sha": e.sha,
                "candidate": cand,
                "ci": ci,
                "warning_count": warning_count,
                "merge_queue": { "place": place, "state": e.state, "why": e.why },
                "issue": issue,
                "issue_url": issue_url,
                "threads_open": threads_open.get(full).copied().unwrap_or(0),
                "by": e.by,
                "on_behalf_of": e.on_behalf_of,
                "added": e.added,
                "head": e.head,
            }));
        }
        let run = batch
            .get("testing")
            .and_then(|t| t.get("ref"))
            .and_then(Value::as_str)
            .and_then(|git_ref| batch.get("batch").and_then(Value::as_array)?.iter().find(|b| b["ref"] == git_ref).cloned())
            .unwrap_or(Value::Null);
        let next = batch.get("next").cloned().unwrap_or_else(|| json!([]));
        let main = git::resolve(&repo, MAIN)?;
        Ok(json!({
            "repo": name,
            "waits": gather.top(main.as_deref()),
            "paused": crate::merge_queue::pause::paused(&self.root, name),
            "places": places,
            "batch": batch,
            "run": run,
            "next": next,
            "queue_age_s": null,
        }))
    }

    /// Builds a repo's merge queue view in the background, replacing the copy the page serves
    /// (mf-g5o, mf-cv9): when there is no copy yet, a write path marked the repo dirty, or it is
    /// 30 s old.
    fn warm_queue(&self, name: &str) -> Result<bool> {
        let path = self.root.repo_path(name).map_err(|e| Error::BadRequest(e.to_string()))?;
        let dirty = take_queue_dirty(&self.root.dir, name);
        // Also rebuilt when 30 s old: what no write path marks (a job's box starting, the time a
        // run has waited) still shows within half a minute.
        let fresh = queue_cached(&path).is_some_and(|c| (chrono::Utc::now() - c.built).num_seconds() < 30);
        if !dirty && fresh {
            return Ok(false);
        }
        // Two at a time: this is never waited on, and leaves the box's CPUs to requests and CI.
        // One build per repo at a time (mf-jvr): a request's build already running leaves a copy.
        let built = queue_build_once(&path, std::time::Duration::ZERO, || {
            let started = chrono::Utc::now();
            self.merge_queue_view(name).map(|view| queue_cache_put(&path, view, started, chrono::Utc::now()))
        });
        match built {
            None => Ok(false),
            Some(Ok(())) => Ok(true),
            Some(Err(e)) => {
                // Taking the flag before the build lost nothing: a write during it sets it again.
                // This build failed, though, so keep it dirty for the next pass.
                mark_queue_dirty(&self.root.dir, name);
                Err(e)
            }
        }
    }

    /// The merge queue view from the copies the warmer built (the queue page): no git or database
    /// work on the request when a copy is there, and the view says how old its repo's copy is. A
    /// repo not built yet (mf just started, or a new repo) is worked out once, on this request;
    /// that is only the merge queue's own state, with no per-branch merge checks.
    pub fn merge_queue_known(&self, only: Option<&str>) -> Result<Value> {
        let repos = match only {
            Some(r) => {
                self.repo(r)?;
                vec![r.to_string()]
            }
            // A directory listing, not git or the database: just enough to find a repo not built yet.
            None => self.live_repos()?,
        };
        let mut out = vec![];
        for name in repos {
            let path = self.root.repo_path(&name).map_err(|e| Error::BadRequest(e.to_string()))?;
            let view = match queue_cached(&path) {
                Some(c) => {
                    let age = (chrono::Utc::now() - c.built).num_seconds().max(0);
                    let mut v = c.view;
                    if let Some(o) = v.as_object_mut() {
                        o.insert("queue_age_s".into(), json!(age));
                    }
                    v
                }
                None => self.merge_queue_view(&name)?,
            };
            let mut view = view;
            // What each branch waits for, from the board's copy (mf-pg06.8): no work on this
            // request. Absent until the board has been built once.
            if let (Some(board), Some(o)) = (board_cached(&path), view.as_object_mut()) {
                let rows: Vec<Value> = board.items.iter().filter(|i| i["waits"].as_array().is_some_and(|w| !w.is_empty())).map(|i| json!({ "ref": i["ref"], "waits": i["waits"] })).collect();
                o.insert("branches".into(), json!(rows));
                if let Some(since) = stale_since(&board) {
                    o.insert("stale_since".into(), json!(since));
                }
            }
            out.push(view);
        }
        if only.is_some() {
            Ok(out.pop().unwrap_or(Value::Null))
        } else {
            Ok(json!(out))
        }
    }

    /// Every unmerged branch and who it is waiting on: the owner (review,
    /// merge), CI, or the agent (fix CI, address changes, rebase, request).
    fn queue_with(&self, only: Option<&str>, fill_threads: usize, actor: Option<&str>, issue_filter: Option<&str>, known_only: bool) -> Result<Value> {
        let repos = match only {
            Some(r) => {
                self.repo(r)?;
                vec![r.to_string()]
            }
            None => self.live_repos()?,
        };
        let mut items = vec![];
        let spooled = self.spooled()?;
        // When each waiting commit was queued, and when a running one started: the queue page's timing.
        let since = match crate::store::open(&self.root.dir).and_then(|c| crate::store::spool_since(&c)) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("mf queue: reading spool timing: {e:#}");
                Default::default()
            }
        };
        let typical = match crate::store::open(&self.root.dir).and_then(|c| crate::store::run_time_typical(&c)) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("mf queue: reading run timing: {e:#}");
                Default::default()
            }
        };
        let typical_of = |name: &str, kind: i64| typical.get(&(name.to_string(), kind)).copied();
        let places = crate::merge_queue::places(self);
        let drops = crate::merge_queue::drops(self);
        for name in repos {
            let repo = self.repo(&name)?;
            let base = self.repo_base(&name, &repo)?;
            let main = base.main.clone();
            let conf = base.conf.clone();
            // The queue page's batch view (mf-jvr): its candidates' notes read once for all of
            // them, not one git process per queued branch.
            let repo_places: Vec<(String, String, usize, crate::merge_queue::Entry)> = places.iter().filter(|(r, ..)| r == &name).cloned().collect();
            let cand_shas: Vec<String> = repo_places.iter().filter(|(_, _, _, e)| e.state == "rebased").filter_map(|(_, _, _, e)| e.sha.clone()).collect();
            let cand_ci: std::collections::HashMap<String, CiNote> = match cand_shas.is_empty() {
                true => Default::default(),
                false => git::notes_for(&repo, CI_NOTES, &cand_shas)?
                    .into_iter()
                    .filter_map(|(s, n)| match serde_json::from_str::<CiNote>(&n) {
                        Ok(note) if note.sha == s => Some((s, note)),
                        Ok(_) => None,
                        Err(e) => {
                            eprintln!("mf queue: {name}: unreadable CI note for {s}: {e}");
                            None
                        }
                    })
                    .collect(),
            };
            let stats = crate::merge_queue::queue_stats(self, &name);
            let mut batch = crate::merge_queue::batch_block(&name, &repo_places, &cand_ci, stats.n);
            // An owner's pause of the queue (mf-zy1d), said on each queued branch's row.
            let paused = crate::merge_queue::pause::paused(&self.root, &name).map(|p| p.said());
            // With reviewers, a green branch waits for an approve on its head (mf-5k5): being
            // green and clean no longer means ready to merge, as the reviewer is the gate.
            let needs_review = !conf.reviewers.is_empty();
            let mut all_branches: Vec<(String, String)> = base.branches.clone();
            if let Some(issue) = issue_filter {
                all_branches.retain(|(full, _)| {
                    let id = issue_of(full);
                    id.as_deref() == Some(issue) || id.as_deref().and_then(epic_of).as_deref() == Some(issue)
                });
            }
            let all_reviews = base.all_reviews.as_ref();
            let requests = &base.requests;
            let requested_refs = &base.requested_refs;
            // A --when-green request whose head moved (or whose branch is gone) lapses, and one
            // whose head's CI has already concluded is applied, before this answer reads the
            // requests (mf-6ub). Against every branch's head, not only the ones an issue filter
            // kept: a branch outside the filter isn't gone (mf-vknc).
            let heads: std::collections::HashMap<String, String> = base.branches.iter().cloned().collect();
            if let Err(e) = crate::merge_queue::sweep_when_green(self, &name, &heads, false) {
                eprintln!("mf queue: {name}: a --when-green request: {e:#}");
            }
            if let Err(e) = crate::merge_queue::sweep_merge_ready(self, &name, &repo, main.as_deref(), &conf, &base.branches, &base.ci_notes, &base.review_notes) {
                eprintln!("mf queue: {name}: an approved green branch: {e:#}");
            }
            // `mf queue` without --all shows the merge queue plus the asker's own branches, and
            // works out a branch's merge state only for those (mf-cv9). The whole board is only
            // built for an explicit --all caller (actor is None).
            let owned: Option<std::collections::HashSet<String>> = actor.map(|actor| {
                let owners = match crate::store::open(&self.root.dir).and_then(|c| crate::store::branch_owners(&c, &name)) {
                    Ok(owners) => owners,
                    Err(e) => {
                        eprintln!("mf queue: {name}: reading branch owners: {e:#}");
                        Default::default()
                    }
                };
                all_branches.iter().filter(|(full, _)| owners.get(full).is_some_and(|a| a == actor)).map(|(full, _)| full.clone()).collect()
            });
            let entry_refs: std::collections::HashSet<&str> = repo_places.iter().map(|(_, full, ..)| full.as_str()).collect();
            let branches: Vec<(String, String)> = match &owned {
                // Without migrated reviews there is no open-request list to consult: keep the
                // whole board rather than risk hiding a reviewer's work (old unmigrated repo).
                Some(mine) => all_branches.into_iter().filter(|(full, _)| mine.contains(full) || entry_refs.contains(full.as_str()) || requested_refs.contains(full) || all_reviews.is_none()).collect(),
                None => all_branches,
            };
            let when_green: std::collections::HashMap<String, crate::merge_queue::WhenGreen> = match crate::merge_queue::when_green_requests(self) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("mf queue: {name}: reading when-green requests: {e:#}; showing none");
                    Vec::new()
                }
            }
            .into_iter()
            .filter(|w| w.repo == name)
            .map(|w| (w.git_ref.clone(), w))
            .collect();
            let check_shas: Vec<String> = branches.iter().filter(|(full, _)| owned.as_ref().is_none_or(|mine| mine.contains(full))).map(|(_, s)| s.clone()).collect();
            // Only the branches this caller may see in full need their merge state worked out.
            if !known_only
                && let Some(m) = &main
            {
                fill_against(&repo, m, &check_shas, fill_threads);
            }
            let ci_notes = &base.ci_notes;
            let threads_open = &base.threads_open;
            let review_notes = &base.review_notes;
            let newest = &base.newest;
            let stacked = &base.stacked;
            // Why each branch and the queue aren't moving (mf-pg06.8).
            let gather = crate::waiting::gather::Repo::read(self, &name, since.clone(), spooled.clone());
            crate::merge_queue::attach_usual(&mut batch, gather.usual());
            crate::merge_queue::attach_held_since(self, &name, &mut batch);
            let queue_held = gather.held();
            let top = gather.top(main.as_deref());
            for (full, sha) in branches.clone() {
                let check = owned.as_ref().is_none_or(|mine| mine.contains(&full));
                let mut pending = false;
                let known = if check {
                    match &main {
                        // Every change already on main (a rebased copy landed).
                        Some(m) => {
                            let a = if known_only { against_known(&repo, m, &sha) } else { Some(against(&repo, m, &sha)?) };
                            match a {
                                Some(a) if a.all_in => continue,
                                Some(a) => Some(a),
                                None => {
                                    pending = true;
                                    None
                                }
                            }
                        }
                        None => None,
                    }
                } else {
                    None
                };
                let ci: Option<CiNote> = ci_notes.get(&sha).cloned();
                let reviews: Vec<Review> = review_notes.get(&sha).cloned().unwrap_or_default();
                let verdict = owner_verdict(&reviews, &sha);
                let requested = reviews.iter().any(|r| r.verdict == "request" && r.sha == sha);
                // What the gate would say, from what's known (mf-ys9.4). A merge-queue entry owned
                // by someone else is here for its place only; no merge check is computed for it.
                let reasons = if !check {
                    vec![]
                } else {
                    match &known {
                        Some(a) => {
                            let mut r = vec![];
                            match &ci {
                                Some(n) if n.status == "pass" && n.sha == sha => {}
                                Some(n) => r.push(format!("CI is {} (run {})", n.status, n.run)),
                                // Spooled, its run not numbered yet (mf-4xpc): queued, not missing.
                                None if spooled.contains(&(name.clone(), sha.clone())) => r.push("CI is queued, not started yet".to_string()),
                                None => r.push("no CI result for this commit yet".to_string()),
                            }
                            // A branch behind main with nothing conflicting is the queue's: it rebases
                            // it on the server (mf-a2w). Only a real conflict is the agent's to fix.
                            if a.merge["conflicts"].as_array().is_some_and(|c| !c.is_empty()) {
                                r.push("not a fast-forward: rebase onto main".to_string());
                            }
                            r
                        }
                        None if pending => vec!["working out where it stands against main".to_string()],
                        None => gate_reasons(&repo, &sha, ci.as_ref(), main.as_deref())?,
                    }
                };
                let ci_status = ci.as_ref().filter(|n| n.sha == sha).map(|n| n.status.clone());
                // A green branch whose merge changes human-only paths waits for a passkey
                // (mf-wbi.4): show that as its reason when it is otherwise ready to merge.
                // A protected change mf can't ask a passkey for holds the branch: say why, rather than
                // only in mf's log (mf-o17n review).
                let mut held = None;
                let human_only = if check && reasons.is_empty() && (approved(&reviews, &sha) || !needs_review) {
                    match crate::policy::human_only_changes(&repo, main.as_deref(), &sha) {
                        Ok(h) => h,
                        Err(Error::Refused(v)) => {
                            held = Some(v["error"].as_str().unwrap_or("merge refused").to_string());
                            vec![]
                        }
                        Err(_) => vec![],
                    }
                } else {
                    vec![]
                };
                // A branch in the merge queue is nobody's work (mf-a2w), and one with an unanswered
                // request waits on its reviewer, whatever its CI: both come before the CI arms.
                let entry = places.iter().find(|(r, f, ..)| r == &name && f == &full).map(|(_, _, n, e)| (n, e));
                let (waiting_on, why) = if let Some((n, _)) = entry {
                    ("queue", format!("in the merge queue, place {n}"))
                } else if let Some(w) = when_green.get(&full).filter(|w| w.sha == sha) {
                    ("ci", format!("queues when green (asked by {} at {})", w.by, w.at))
                } else if let Some(req) = requests.get(full.as_str()) {
                    ("review", format!("review requested {}", req.at))
                } else {
                    let (w, said) = match ci_status.as_deref() {
                        _ if spooled.contains(&(name.clone(), sha.clone())) && !matches!(ci_status.as_deref(), Some("queued") | Some("running")) => ("ci", "CI queued"),
                        // Never built: a branch that came in by import, or a push before CI saw it.
                        None => ("run", "no CI yet: mf ci run starts it"),
                        Some("queued") | Some("running") => ("ci", "CI has not finished"),
                        Some("fail") | Some("error") => ("agent", "fix CI"),
                        // Reviews hold nothing (mf-8n4), but a request for changes is still news.
                        _ if verdict.as_deref() == Some("changes") => ("agent", if needs_review { "changes requested" } else { "address requested changes" }),
                        _ if pending => ("pending", "working out where it stands against main"),
                        _ if reasons.is_empty() && needs_review && !approved(&reviews, &sha) => ("review", "green, needs review"),
                        _ if reasons.is_empty() && !human_only.is_empty() && !self.passkey_signed(&name, &repo, &full, &sha) => ("merge", "needs a passkey"),
                        _ if held.is_some() => ("agent", held.as_deref().unwrap_or_default()),
                        _ if reasons.is_empty() => ("merge", "green: ready to merge"),
                        _ => ("agent", "rebase onto main"),
                    };
                    (w, said.to_string())
                };
                let issue = issue_of(&full);
                // Where the repo's .mf/config.toml says its issues live, when it names a template (mf-gs3).
                let issue_url = issue.as_deref().and_then(|i| conf.issue_link(i));
                // A branch no one has run CI on (an import's, say) can be one of many: skip the merge check.
                let merge = if !check {
                    json!({})
                } else {
                    match (&known, waiting_on) {
                        (_, "run") => json!({}),
                        (None, _) if pending => json!({}),
                        (Some(a), _) => a.merge.clone(),
                        (None, _) => merge_json(&repo, main.as_deref(), &sha),
                    }
                };
                // How many commits it has that main lacks: a stacked branch's ancestors have fewer (mf-grr.3).
                let ahead = known.as_ref().and_then(|a| a.ahead);
                // What the reviewer picks this up from (mf-nqs): the unanswered request's note and
                // whether the branch moved since it; the last verdict, this branch's or the
                // predecessor's a request named, and what the author added since it with merges of
                // main apart; and the open branch this one is stacked on.
                let req = requests.get(full.as_str());
                // A draft head is work in progress (mf-wbi.3): not offered for review until an
                // undraft or a review request on it ends it. A new head starts undrafted.
                let draft = reviews.iter().rev().find(|r| matches!(r.verdict.as_str(), "draft" | "undraft" | "request")).is_some_and(|r| r.verdict == "draft");
                // Wait for a reviewer: an unanswered request (whatever its CI), or a green head
                // with no verdict yet. Merged branches never reach here (they are not unmerged
                // refs), and a draft is left out.
                let green_no_verdict = ci_status.as_deref() == Some("pass") && verdict.is_none();
                let needs_review = !draft && entry.is_none() && (req.is_some() || green_no_verdict);
                let review_since = req.map(|r| r.at.clone()).or_else(|| ci.as_ref().filter(|n| n.sha == sha && n.status == "pass").map(|n| n.started.clone()));
                let last = newest.get(full.as_str()).and_then(|d| d.verdicts.iter().rev().find(|r| is_owner_verdict(r))).or_else(|| {
                    let pred = newest.get(full.as_str())?.verdicts.iter().rev().find(|r| r.verdict == "request")?.replaces.as_deref()?;
                    newest.get(pred)?.verdicts.iter().rev().find(|r| is_owner_verdict(r))
                });
                let since_reviewed = if check {
                    match last {
                        Some(v) => git::since_split(&repo, main.as_deref(), &v.sha, &sha)?,
                        None => None,
                    }
                } else {
                    None
                };
                let stacked_on = stacked.get(&full).map(|r| r.trim_start_matches("refs/heads/").to_string());
                let queued = entry.map(|(n, e)| json!({ "place": n, "state": e.state, "why": e.why, "paused": paused, "added": e.added }));
                // A queue entry being tested waits on its candidate's run (the branch on main, with
                // the `on: merge_queue` jobs), not the branch's own, which has long passed: show that
                // run (Alex, 2026-12-06: finished-looking rows sat in the queue for minutes).
                let cand = entry.and_then(|(_, e)| e.sha.clone().filter(|_| e.state == "rebased"));
                let (run_sha, run_note, run_status, kind) = match &cand {
                    Some(c) => {
                        let n = cand_ci.get(c).cloned();
                        let mut st = n.as_ref().map(|n| n.status.clone());
                        if spooled.contains(&(name.clone(), c.clone())) && !matches!(st.as_deref(), Some("queued") | Some("running")) {
                            st = Some("queued".into());
                        }
                        (c.clone(), n, st, crate::store::RUN_QUEUE)
                    }
                    None => (sha.clone(), ci.clone().filter(|n| n.sha == sha), ci_status.clone(), if full == MAIN { crate::store::RUN_MAIN } else { crate::store::RUN_BRANCH }),
                };
                let running = run_note.as_ref().filter(|n| n.status == "running");
                let dropped = drops.iter().find(|d| d.repo == name && d.git_ref == full && d.head == sha && queued.is_none());
                // When a person or agent last touched the branch (mf-28z3), never mf's own acts.
                let last_touched = gather.last_touched(&full, &sha, entry.is_some(), run_note.as_ref()).and_then(|t| {
                    chrono::DateTime::from_timestamp(t, 0).map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
                });
                let mut row = json!({
                    "repo": name,
                    "ref": full,
                    "merge_queue": queued,
                    "last_touched": last_touched,
                    "candidate": cand,
                    "ci_started": running.map(|n| n.started.clone()),
                    // When its first box started running (after waiting for room), while it runs.
                    "ci_running_since": running.and_then(|n| crate::ci::running_since(&name, n.run)),
                    "queued_at": since.get(&(name.clone(), run_sha.clone())),
                    // How long its kind of run usually waits, and then runs: apart, never as one total.
                    "ci_typical_wait_s": typical_of(&name, kind).map(|t| t.0),
                    "ci_typical_run_s": typical_of(&name, kind).map(|t| t.1),
                    // How long this run waited and ran, once it has a verdict: from its job boxes.
                    "ci_waited_s": run_note.as_ref().and_then(|n| n.waited_s),
                    "ci_ran_s": run_note.as_ref().and_then(|n| n.ran_s),
                    "ci_duration_s": run_note.as_ref().and_then(|n| n.duration_s),
                    "warning_count": run_note.as_ref().map(|n| n.warning_count()).unwrap_or(0),
                    // Why the queue dropped it, while it's where it was then (mf-ab8).
                    "dropped": dropped.map(|d| d.why.clone()),
                    "dropped_candidate": dropped.and_then(|d| d.candidate.clone()),
                    "ahead": ahead,
                    "epic": issue.as_deref().and_then(epic_of),
                    "merge": merge["merge"],
                    "behind": merge["behind"],
                    "conflicts": merge["conflicts"],
                    "issue": issue,
                    "issue_url": issue_url,
                    "sha": sha,
                    // The open branch whose head this one holds, for a stack's review order (mf-nqs).
                    "stacked_on": stacked_on,
                    "ci": run_status,
                    "verdict": verdict,
                    "requested": requested,
                    "draft": draft,
                    "needs_review": needs_review,
                    "review_since": review_since,
                    // A --when-green request still waiting on this head (mf-6ub).
                    "when_green": when_green.get(&full).filter(|w| w.sha == sha).map(|w| json!({ "by": w.by, "sha": w.sha, "asked": w.at })),
                    // When the branch's unanswered request was made, for the reviewer's order (mf-a2w).
                    "requested_at": req.map(|r| r.at.clone()),
                    // Its note (the submission summary), and whether the branch moved since (mf-nqs).
                    "note": req.and_then(|r| r.note.clone()),
                    "pushed_since_request": req.map(|r| r.sha != sha),
                    // The last verdict on the branch, or on the predecessor a request named, and
                    // what it has since: the author's own commits, and merges of main (mf-nqs).
                    "last_verdict": last.map(|v| json!({ "sha": v.sha, "kind": v.verdict, "at": v.at })),
                    "since": since_reviewed.map(|(commits, merges)| json!({ "commits": commits, "merges": merges })),
                    // Review threads still to act on (open or addressed), from the review's own count.
                    "threads_open": threads_open.get(&full).copied().unwrap_or(0),
                    "human_only": human_only,
                    "waiting_on": waiting_on,
                    "why": why,
                });
                let waits = gather.row(&row, run_note.as_ref(), &batch, &queue_held);
                row["waits"] = json!(waits);
                row["queue_waits"] = json!(top);
                // The repo's batch sizing in force (mf-olrp): n per batch, pass rate p, its
                // weighted seen/bad history, and the settings read from main.
                if let Some(o) = row.as_object_mut() {
                    o.insert("n".into(), json!(stats.n));
                    o.insert("p".into(), json!(stats.p));
                    o.insert("seen".into(), json!(stats.seen));
                    o.insert("bad".into(), json!(stats.bad));
                    o.insert("merge_queue_settings".into(), json!(stats.settings));
                }
                // Only a queued branch carries the block: the page draws its repo's queue from it.
                if entry.is_some() {
                    row["batch"] = batch.clone();
                }
                items.push(row);
            }
        }
        Ok(json!(items))
    }

    /// The (repo, sha) of every CI job waiting in the spool, which has no CI
    /// note until the worker reaches it.
    /// A commit's CI note as people (and `mf ci wait`) should read it: while a run of it waits
    /// in the spool for a free worker, it is `queued`, not the verdict of the run before it.
    fn ci_seen(&self, repo_name: &str, note: Option<CiNote>, sha: &str, spooled: &std::collections::HashSet<(String, String)>) -> Option<CiNote> {
        let mut n = note?;
        let in_progress = n.sha == sha && (n.status == "queued" || n.status == "running");
        let key = (repo_name.to_string(), sha.to_string());
        // Taken from the spool but not started yet: its run hasn't written its note. A flight that
        // is this note's own run is only clearing up after it (mf-gc2: a fast-forwarded main is
        // the branch run's sha, so this read must not say queued after that run said pass).
        let taken = || crate::ci_drain::in_flight_waits_if(repo_name, sha, n.run, |j| crate::ci::would_run(self, j));
        if !in_progress && (spooled.contains(&key) || taken()) {
            n.summary = Some(format!("waiting for a free CI worker (run {} before it: {})", n.run, n.status));
            n.status = "queued".into();
            // Its jobs that didn't pass run again; those that passed are kept.
            for j in n.jobs.iter_mut().filter(|j| j.status != "pass") {
                j.summary = Some(format!("runs again (was {}{})", j.status, j.summary.as_deref().map(|x| format!(": {x}")).unwrap_or_default()));
                j.status = "queued".into();
                // Its run before's timing isn't this run's: it has not started yet.
                j.duration_s = None;
                j.waited_s = None;
                j.ran_s = None;
                j.box_started = None;
                // Nor whether it was on GitHub (mf-91te).
                j.github = None;
                // Nor where and how it ran (mf-ern9).
                j.node = None;
                j.warm = None;
                j.compile_s = None;
                j.test_s = None;
            }
            n.sha = sha.to_string();
            n.duration_s = None;
            n.waited_s = None;
            n.ran_s = None;
        }
        Some(n)
    }

    fn spooled(&self) -> Result<std::collections::HashSet<(String, String)>> {
        let c = crate::store::open(&self.root.dir)?;
        // A job that will run nothing (a passed commit spooled again after a merge) isn't waiting.
        Ok(crate::store::spool_waiting(&c)?.into_iter().filter(|j| crate::ci::would_run(self, j)).map(|j| (j.repo, j.sha)).collect())
    }

    /// Every branch's head and its CI (mf-ys9.4): main first, then those running or queued, then
    /// the latest started. A head waiting for its first run (no note yet, but spooled or just
    /// taken) is queued, not blank: Alex couldn't see a branch waiting for a free CI slot.
    pub fn ci_branches(&self, repo_name: &str) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let spooled = self.spooled()?;
        let taken = crate::ci_drain::drain(None).1;
        let branches = git::branches(&repo)?;
        let shas: Vec<String> = branches.iter().map(|(_, s)| s.clone()).collect();
        let notes = git::notes_for(&repo, CI_NOTES, &shas)?;
        let mut rows: Vec<(String, String, Option<CiNote>, bool)> = branches
            .into_iter()
            .map(|(r, sha)| {
                let note = notes.get(&sha).and_then(|n| match serde_json::from_str::<CiNote>(n) {
                    Ok(note) => Some(note),
                    Err(e) => {
                        eprintln!("mf branches: {repo_name}: unreadable CI note for {sha}: {e}");
                        None
                    }
                });
                let ci = self.ci_seen(repo_name, note, &sha, &spooled);
                let key = (repo_name.to_string(), sha.clone());
                let waiting_first = ci.is_none() && (spooled.contains(&key) || taken.contains(&key));
                (r, sha, ci, waiting_first)
            })
            .collect();
        let main = format!("refs/heads/{MAIN}");
        let live = |ci: &Option<CiNote>, first: bool| first || ci.as_ref().is_some_and(|n| n.status == "queued" || n.status == "running");
        rows.sort_by(|a, b| {
            (b.0 == main)
                .cmp(&(a.0 == main))
                .then_with(|| live(&b.2, b.3).cmp(&live(&a.2, a.3)))
                .then_with(|| b.2.as_ref().map(|n| n.started.as_str()).cmp(&a.2.as_ref().map(|n| n.started.as_str())))
        });
        Ok(json!(
            rows.into_iter()
                .map(|(r, sha, ci, first)| json!({
                    "source": "mf",
                    "ref": r,
                    "sha": sha,
                    "status": if first { Some("queued".to_string()) } else { ci.as_ref().map(|n| n.status.clone()) },
                    "warning_count": ci.as_ref().map(|n| n.warning_count()).unwrap_or(0),
                    "summary": if first { Some("waiting for a free CI worker".to_string()) } else { ci.as_ref().and_then(|n| n.summary.clone()) },
                    "run": ci.as_ref().map(|n| n.run),
                    "started": ci.as_ref().map(|n| n.started.clone()),
                    "duration_s": ci.as_ref().and_then(|n| n.duration_s),
                    "waited_s": ci.as_ref().and_then(|n| n.waited_s),
                    "ran_s": ci.as_ref().and_then(|n| n.ran_s),
                }))
                .collect::<Vec<_>>()
        ))
    }

    /// Run CI on a branch's head: a branch that never had CI (one that came in
    /// by import), or a head whose run failed for a reason outside the commit.
    /// Jobs that passed before are kept, as on any run. An agent may start it
    /// only on the branches it may push, `agent/*`.
    pub fn ci_run(&self, p: &Principal, repo_name: &str, branch: &str, first: bool) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let (full, sha) = self.head(&repo, branch)?;
        let _g = self.write.lock().unwrap();
        let mut run = None;
        let busy = match self.ci_note(&repo, &sha)? {
            Some(n) if n.sha == sha && (n.status == "queued" || n.status == "running") => {
                run = Some(n.run);
                true
            }
            _ => self.spooled()?.contains(&(repo_name.to_string(), sha.clone())),
        };
        if !busy {
            // A person asking for main's run may build again what was deleted (mf-hvgm).
            if full == MAIN {
                let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
                crate::store::deleted_forget(&c, repo_name, &sha).map_err(Error::Internal)?;
            }
            let job = crate::hooks::Job { repo: repo_name.into(), git_ref: full.clone(), sha: sha.clone(), pushed_by: p.actor(), on_behalf_of: p.on_behalf_of(), scheduled: vec![], candidate: None };
            crate::hooks::spool_job(&self.root.dir, &job)?;
        }
        // To the front of the spool (mf-62g), if it waits there; a run already going stays as is.
        let mut moved = false;
        if first {
            let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
            moved = crate::store::spool_first(&c, repo_name, &sha, chrono::Utc::now().timestamp_micros()).map_err(Error::Internal)? > 0;
            if moved {
                self.audit(&repo, p, "ci_first", json!({ "ref": full, "sha": sha }));
            }
        }
        // A run that has started and waits for boxes (mf-9fz6) isn't in the spool: its waiting jobs
        // move to the front of the box line instead, behind main's jobs.
        let mut jobs: Vec<String> = vec![];
        if first
            && !moved
            && let Some(run) = run
        {
            jobs = crate::ci_line::move_first(repo_name, run);
            if !jobs.is_empty() {
                moved = true;
                self.audit(&repo, p, "ci_first", json!({ "ref": full, "sha": sha, "run": run, "jobs": jobs }));
            }
        }
        Ok(json!({ "ref": full, "sha": sha, "queued": !busy, "already": busy, "first": moved, "moved_jobs": jobs }))
    }

    /// Tag a commit on main (owner). The tag is annotated, its tagger
    /// microforge and its message naming who asked; it never moves and is
    /// never deleted. A protected tag is made by this or by a push.
    pub fn tag_create(&self, p: &Principal, repo_name: &str, name: &str, rev: Option<&str>, message: Option<&str>) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let protected = crate::policy::tag_protected(&repo, name);
        if protected && !p.is_person_owner() {
            return Err(Error::Forbidden(format!("only an owner's own token may create the protected tag {name}")));
        }
        let (sha, chosen) = match rev {
            Some(rev) => (self.rev(&repo, rev)?.ok_or_else(|| Error::NotFound(format!("no commit {rev} (unknown or ambiguous)")))?, None),
            None if protected => self.newest_releasable(repo_name, name)?,
            None => (git::resolve(&repo, MAIN)?.ok_or_else(|| Error::NotFound("no main to tag".into()))?, Some("main's head".into())),
        };
        // A protected tag (mf-wgx.13) releases the commit's signed build; any other is plain.
        let released = if protected {
            let plan = self.tag_plan(repo_name, name, &sha)?;
            self.tag_release(repo_name, name, &plan)?
        } else {
            self.tag_plan_plain(repo_name, name, &sha)?;
            vec![]
        };
        let _g = self.write.lock().unwrap();
        let full = git::tag_ref(name).map_err(|e| Error::BadRequest(e.to_string()))?;
        if let Some(at) = git::resolve(&repo, &full)? {
            return Err(Error::Refused(json!({ "error": format!("tag {name} exists, on {}: tags never move", &at[..12]), "sha": at })));
        }
        let subject = message.map(str::trim).filter(|m| !m.is_empty()).unwrap_or(name);
        let who = match p.on_behalf_of() {
            Some(u) => format!("{} for {u}", p.actor()),
            None => p.user.clone(),
        };
        let body = format!("{subject}\n\nTagged by {who} through microforge.\n");
        git::tag_create(&repo, name, &sha, &body)?;
        let audit = self.audit(&repo, p, "tag", json!({ "tag": name, "sha": sha, "message": subject, "released": released }));
        Ok(json!({ "tag": name, "sha": sha, "by": p.user, "message": subject, "released": released, "chosen": chosen, "audit": audit }))
    }

    /// The commit `mf tag create <name>` tags when given none (Alex, 2026-12-03): the newest on
    /// main whose every signed build is published, so its whole run passed (mf-3mx); main itself
    /// when main's workflows sign nothing. Says which and why.
    fn newest_releasable(&self, repo_name: &str, name: &str) -> Result<(String, Option<String>)> {
        const LOOK: usize = 200;
        let repo = self.repo(repo_name)?;
        let main = git::resolve(&repo, MAIN)?.ok_or_else(|| Error::NotFound("no main to tag".into()))?;
        let signed = self.signed_on_main(&repo)?;
        if signed.is_empty() {
            return Ok((main, Some("main's head".into())));
        }
        let names: Vec<&str> = signed.iter().map(|p| p.package.as_str()).collect();
        for (i, sha) in git::rev_list(&repo, &main, None, LOOK)?.into_iter().enumerate() {
            // Signed, and (for a tag naming a version) that version's build (mf-wgx.13, Wicket).
            let built = signed.iter().all(|p| {
                self.releasable(repo_name, p, &sha).is_ok_and(|v| crate::policy::tag_version(name).is_none_or(|x| v.files.iter().filter(|f| f.name.ends_with(".sig")).all(|f| crate::policy::file_is_version(&f.name, x))))
            });
            if built {
                let why = match i {
                    0 => format!("main's head, its {} signed", names.join(", ")),
                    n => format!("the newest commit on main with a signed {}: main's head is {n} commit(s) on, its run not passed yet", names.join(", ")),
                };
                return Ok((sha, Some(why)));
            }
        }
        let which = crate::policy::tag_version(name).map(|x| format!(" of version {x}")).unwrap_or_default();
        Err(Error::Refused(json!({ "error": format!("none of main's last {LOOK} commits has a signed {} build{which} yet: tag once a run on main that builds it passes", names.join(", ")) })))
    }

    /// What tagging `sha` as `name` takes (mf-wgx.13), checked, before anything is made: the tag
    /// is new (tags never move), the commit is on main, and each signed build main's workflows
    /// publish has a version for it, whose release under `name` doesn't exist yet. `mf tag
    /// create` and a pushed tag (the update hook) check the same.
    pub fn tag_plan(&self, repo_name: &str, name: &str, sha: &str) -> Result<TagPlan> {
        let repo = self.repo(repo_name)?;
        let full = git::tag_ref(name).map_err(|e| Error::BadRequest(e.to_string()))?;
        let on_main = match git::resolve(&repo, MAIN)? {
            Some(m) => git::is_ancestor(&repo, sha, &m)?,
            None => false,
        };
        if !on_main {
            return Err(Error::Refused(json!({ "error": format!("{} is not on main: tags name commits on main", &sha[..12.min(sha.len())]), "sha": sha })));
        }
        if let Some(at) = git::resolve(&repo, &full)? {
            return Err(Error::Refused(json!({ "error": format!("tag {name} exists, on {}: tags never move", &at[..12]), "sha": at })));
        }
        // A release: each signed build main's workflows publish, for this commit, is copied
        // unchanged to its release package under the tag's name. Its .sig files stay valid: they
        // sign each file's name and sha256, and the run that built it. A signed build exists only
        // if its whole run passed (mf-3mx), so only a green commit can be tagged.
        let mut releases = vec![];
        for publish in self.signed_on_main(&repo)? {
            let built = publish.version_for(sha);
            let v = self.releasable(repo_name, &publish, sha).map_err(|why| Error::Refused(json!({ "error": why, "sha": sha })))?;
            // A tag naming a version releases only that version's build (mf-wgx.13, Wicket): tagging
            // v0.0.2 before the version bump would release a 0.0.1 binary as v0.0.2, for good.
            let off = crate::policy::tag_version(name).and_then(|x| v.files.iter().find(|f| f.name.ends_with(".sig") && !crate::policy::file_is_version(&f.name, x)).map(|f| (x, f)));
            if let Some((x, f)) = off {
                return Err(Error::Refused(json!({
                    "error": format!("{}'s signed {} build isn't version {x} ({}): bump the version, then tag the commit that builds it", &sha[..12.min(sha.len())], publish.package, f.name.trim_end_matches(".sig")),
                    "sha": sha,
                })));
            }
            let release = crate::ci_publish::release_package(&publish.package);
            if self.package_version(repo_name, &release, name).is_ok() {
                return Err(Error::Refused(json!({ "error": format!("{release} {name} exists already: releases never change"), "sha": sha })));
            }
            releases.push(TagRelease { package: publish.package.clone(), built, release, version: v });
        }
        Ok(TagPlan { releases })
    }

    /// An unprotected tag through `mf tag create`: on main, and new.
    fn tag_plan_plain(&self, repo_name: &str, name: &str, sha: &str) -> Result<()> {
        let repo = self.repo(repo_name)?;
        let full = git::tag_ref(name).map_err(|e| Error::BadRequest(e.to_string()))?;
        let on_main = match git::resolve(&repo, MAIN)? {
            Some(m) => git::is_ancestor(&repo, sha, &m)?,
            None => false,
        };
        if !on_main {
            return Err(Error::Refused(json!({ "error": format!("{} is not on main: tags name commits on main", &sha[..12.min(sha.len())]), "sha": sha })));
        }
        if let Some(at) = git::resolve(&repo, &full)? {
            return Err(Error::Refused(json!({ "error": format!("tag {name} exists, on {}", &at[..12]), "sha": at })));
        }
        Ok(())
    }

    /// The publish blocks a tag releases; refused where main's workflows can't be read.
    fn signed_on_main(&self, repo: &Path) -> Result<Vec<crate::workflow::Publish>> {
        crate::ci_publish::signed_publishes(repo).map_err(|e| Error::Refused(json!({ "error": format!("mf can't tell which builds main's workflows sign, so tags nothing: {e:#}") })))
    }

    /// The signed build of `sha` that a tag may release: whole, made by CI, and of this commit;
    /// else why not. The one check of every way a tag releases.
    fn releasable(&self, repo_name: &str, publish: &crate::workflow::Publish, sha: &str) -> std::result::Result<crate::packages::VersionInfo, String> {
        let short = |s: &str| s[..12.min(s.len())].to_string();
        let (package, built) = (&publish.package, publish.version_for(sha));
        let no_build = || format!("{} has no signed {package} build: tag a commit whose run passed (its build is signed and published only then)", short(sha));
        let v = match self.package_version(repo_name, package, &built) {
            Ok(v) if !v.unfinished && v.files.iter().any(|f| f.name.ends_with(".sig")) => v,
            Ok(_) => return Err(no_build()),
            Err(Error::NotFound(_)) => return Err(no_build()),
            Err(e) => return Err(format!("{package} {built} can't be read: {e}")),
        };
        if v.created_by != crate::ci::CI_PUBLISHER {
            return Err(format!("{package} {built} was uploaded by {}, not built by CI: it is not released", v.created_by));
        }
        if let Some(of) = v.commit.as_deref().filter(|c| *c != sha) {
            return Err(format!("{package} {built} is the build of commit {}, not of {}: a tag releases only its own commit's build", short(of), short(sha)));
        }
        Ok(v)
    }

    /// Whether a release holds tag `name` (mf-wgx.13): a release package has a version of CI's so
    /// named, whatever main's workflows say now. Such a tag is locked, as GitHub's immutable
    /// releases lock theirs: never moved or deleted, its name never reused. Locked too where the
    /// packages can't be read.
    pub fn tag_locked(&self, repo_name: &str, name: &str) -> bool {
        self.released_as(repo_name, name).unwrap_or_else(|e| {
            eprintln!("mf: {repo_name}: reading whether a release holds tag {name}: {e:?}");
            true
        })
    }

    fn released_as(&self, repo_name: &str, name: &str) -> Result<bool> {
        self.repo(repo_name)?;
        // No version has such a name.
        if !valid_name(name) {
            return Ok(false);
        }
        for package in self.packages.packages(repo_name)?.iter().filter(|p| p.ends_with("-release")) {
            if self.packages.version(repo_name, package, name)?.is_some_and(|v| v.created_by == crate::ci::CI_PUBLISHER) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Copies a planned tag's builds to their release packages (as CI, who alone makes their
    /// versions), each file checked unchanged by its sha256.
    pub fn tag_release(&self, repo_name: &str, name: &str, plan: &TagPlan) -> Result<Vec<Value>> {
        let ci = Principal { user: crate::ci::CI_PUBLISHER.into(), role: crate::config::Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        let mut released = vec![];
        for r in &plan.releases {
            for f in &r.version.files {
                let (mut body, _) = self.package_file(repo_name, &r.package, &r.built, &f.name)?;
                let info = self.package_upload(&ci, repo_name, &r.release, name, &f.name, &mut *body)?;
                if info.sha256 != f.sha256 {
                    return Err(Error::Internal(anyhow::anyhow!("releasing {name}: {} changed on the way ({} != {})", f.name, info.sha256, f.sha256)));
                }
            }
            released.push(json!({ "package": r.release, "version": name, "from": { "package": r.package, "version": r.built }, "files": r.version.files.iter().map(|f| f.name.clone()).collect::<Vec<_>>() }));
        }
        Ok(released)
    }

    /// A tag that came in by push (mf-wgx.13), after the update hook checked its plan: its builds
    /// released, and the tag and release audited as `mf tag create` audits them.
    pub fn tag_pushed(&self, p: &Principal, repo_name: &str, name: &str, sha: &str) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        // The tag exists now (git made it), so plan without that check: the rest holds as checked.
        let mut releases = vec![];
        for publish in self.signed_on_main(&repo)? {
            let built = publish.version_for(sha);
            let v = self.releasable(repo_name, &publish, sha).map_err(|why| Error::Refused(json!({ "error": why, "sha": sha })))?;
            let release = crate::ci_publish::release_package(&publish.package);
            releases.push(TagRelease { package: publish.package.clone(), built, release, version: v });
        }
        let released = self.tag_release(repo_name, name, &TagPlan { releases })?;
        let audit = self.audit(&repo, p, "tag", json!({ "tag": name, "sha": sha, "pushed": true, "released": released }));
        Ok(json!({ "tag": name, "sha": sha, "by": p.user, "released": released, "audit": audit }))
    }

    /// The repo's tags, in version order.
    pub fn tag_list(&self, repo_name: &str) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let tags = git::tags(&repo)?;
        Ok(json!(tags.into_iter().map(|(tag, sha, message)| json!({ "tag": tag, "sha": sha, "message": message })).collect::<Vec<_>>()))
    }

    /// Append one review event to the commit's note and its branch's review ref, audit it, and
    /// mark the queue's copy stale. The caller holds `write`.
    fn write_review_event(&self, p: &Principal, repo: &Path, repo_name: &str, full: &str, sha: &str, review: &Review) -> Result<()> {
        git::note_update(repo, REVIEW_NOTES, sha, |cur| {
            let mut all: Vec<Review> = match cur.as_deref() {
                None => vec![],
                Some(c) => match serde_json::from_str(c) {
                    Ok(v) => v,
                    Err(e) => {
                        eprintln!("mf: {repo_name}: unreadable review note for {sha}: {e}");
                        vec![]
                    }
                },
            };
            all.push(review.clone());
            Some(serde_json::to_string(&all).unwrap())
        })?;
        if let Err(e) = crate::review::record(repo, full, review) {
            eprintln!("mf: {repo_name}: recording the review on {full}'s review ref: {e:#}");
        }
        self.audit(repo, p, "review", json!({ "ref": full, "sha": sha, "verdict": review.verdict }));
        self.record_review_caller(p, repo_name, full, &review.verdict);
        mark_queue_dirty(&self.root.dir, repo_name);
        Ok(())
    }

    /// The verified wicket caller of the request that made a review event (mf-dlf.7), kept for who
    /// to tell: a request's caller is the branch's requester; the first verdict's is its reviewer,
    /// (when the poster is one of the repo's reviewers) and stays, so later requests also go to that session. None when the request carried no good
    /// `Wicket-Caller`: nothing is recorded and today's rules apply.
    fn record_review_caller(&self, p: &Principal, repo_name: &str, full: &str, verdict: &str) {
        let Some(c) = crate::caller::current() else { return };
        let (role, keep) = match verdict {
            "request" => ("requester", false),
            // Only one of the repo's configured reviewers is a reviewer: any other token's verdict
            // is no review, and mustn't capture the role.
            "approve" | "changes" if self.repo(repo_name).is_ok_and(|r| crate::repoconf::RepoConfig::load_or_default(&r).reviewers.iter().any(|a| *a == p.actor())) => ("reviewer", true),
            _ => return,
        };
        if let Err(e) = crate::store::open(&self.root.dir).and_then(|db| crate::store::set_branch_caller(&db, repo_name, full, role, &c.principal, c.session.as_deref(), keep)) {
            eprintln!("mf: recording {full}'s {role} {}: {e:#}", c.principal);
        }
    }

    /// Mark the branch's head as a draft (work in progress) so a green head doesn't ask the
    /// repo's reviewers by itself (mf-wbi.3); `draft = false` clears it. Pushing a new head
    /// starts undrafted; `mf review request` ends a draft on the same head.
    pub fn review_draft(&self, p: &Principal, repo_name: &str, branch: &str, draft: bool) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let (full, sha) = self.head(&repo, branch)?;
        self.finish_archive_cleanup(repo_name, &full)?;
        let _g = self.write.lock().unwrap();
        let want = if draft { "draft" } else { "undraft" };
        let reviews = self.reviews(&repo, &sha)?;
        let already = reviews.iter().rev().find(|r| r.sha == sha).is_some_and(|r| r.verdict == want);
        if already {
            return Ok(json!({ "repo": repo_name, "ref": full, "sha": sha, "draft": draft, "already": true }));
        }
        let review = Review {
            verdict: want.into(),
            actor: p.actor(),
            role: p.role,
            on_behalf_of: p.on_behalf_of(),
            sha: sha.clone(),
            at: now(),
            comments: None,
            replaces: None,
            carried_from: None,
        };
        self.write_review_event(p, &repo, repo_name, &full, &sha, &review)?;
        Ok(json!({ "repo": repo_name, "ref": full, "sha": sha, "draft": draft, "already": false, "review": review }))
    }

    /// A branch head whose CI passed and that has no verdict is reviewable by itself (mf-wbi.3):
    /// in a repo with reviewers, record it as requested once per head, with the head commit's
    /// message as the notes, and tell the reviewers. A draft, an existing request or an owner's
    /// verdict means it already has one; a head that has moved is left alone.
    pub fn auto_request_review(&self, repo_name: &str, full_ref: &str, sha: &str) -> Result<bool> {
        let repo = self.repo(repo_name)?;
        let conf = crate::repoconf::RepoConfig::load_or_default(&repo);
        if conf.reviewers.is_empty() {
            return Ok(false);
        }
        if git::resolve(&repo, full_ref)? != Some(sha.to_string()) {
            return Ok(false);
        }
        if let Err(e) = self.finish_archive_cleanup(repo_name, full_ref) {
            eprintln!("mf: {repo_name}: auto review of {full_ref}: {e:?}");
            return Ok(false);
        }
        let _g = self.write.lock().unwrap();
        if git::resolve(&repo, full_ref)? != Some(sha.to_string()) {
            return Ok(false);
        }
        let reviews = self.reviews(&repo, sha)?;
        let on_head: Vec<&Review> = reviews.iter().filter(|r| r.sha == sha).collect();
        let drafting = on_head.iter().rev().find(|r| matches!(r.verdict.as_str(), "draft" | "undraft")).is_some_and(|r| r.verdict == "draft");
        if drafting || on_head.iter().any(|r| r.verdict == "request" || is_owner_verdict(r)) {
            return Ok(false);
        }
        let at = now();
        let message = git::commit_message(&repo, sha)?;
        let review = Review {
            verdict: "request".into(),
            actor: "microforge".into(),
            role: Role::Agent,
            on_behalf_of: None,
            sha: sha.to_string(),
            at: at.clone(),
            comments: (!message.trim().is_empty()).then_some(message),
            replaces: None,
            carried_from: None,
        };
        let mf = Principal { user: "mf".into(), role: Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        self.write_review_event(&mf, &repo, repo_name, full_ref, sha, &review)?;
        let issue = issue_of(full_ref);
        let branch = full_ref.trim_start_matches("refs/heads/");
        crate::wake::review_requested(&self.root, repo_name, full_ref, sha, Some("pass"), &at);
        crate::notify::send(&self.root, crate::notify::Event {
            kind: "review_requested",
            repo: repo_name,
            git_ref: full_ref,
            issue: issue.as_deref(),
            message: format!(
                "Review requested: {repo_name}/{branch}{}\nmf -R {repo_name} review show {branch}",
                issue.as_ref().map(|i| format!(" ({i})")).unwrap_or_default()
            ),
        });
        Ok(true)
    }

    /// Say the branch head is ready for review, with the author's note if given (what was tested,
    /// what not, the evidence it fails without the fix) and the branch this one replaces
    /// (`--replaces`), whose last reviewed commit the reviewer diffs from (mf-nqs).
    pub fn request_review(&self, p: &Principal, repo_name: &str, branch: &str, note: Option<String>, replaces: Option<String>) -> Result<Value> {
        self.request_review_with_options(p, repo_name, branch, note, replaces, false)
    }

    pub(crate) fn request_review_with_options(&self, p: &Principal, repo_name: &str, branch: &str, note: Option<String>, replaces: Option<String>, own_reviewer: bool) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let (full, sha) = self.head(&repo, branch)?;
        let note = note.filter(|n| !n.trim().is_empty());
        // Stored as a full ref, as a review names its branch, so the queue finds its review.
        let replaces = match replaces {
            Some(r) => {
                let full_ref = git::branch_ref(&r).map_err(|e| Error::BadRequest(e.to_string()))?;
                if full_ref == full {
                    return Err(Error::BadRequest("a request can't replace its own branch".into()));
                }
                Some(full_ref)
            }
            None => None,
        };
        self.finish_archive_cleanup(repo_name, &full)?;
        let _g = self.write.lock().unwrap();
        if git::resolve(&repo, &full)? != Some(sha.clone()) {
            return Err(Error::BadRequest("branch moved while requesting review; try again".into()));
        }
        if own_reviewer {
            crate::auto_review::use_own_reviewer(&self.root.dir, repo_name, &full, &sha)?;
        }
        // Whatever the head's CI (mf-a2w): the reviewer decides whether it is worth a look, and
        // the request stands for the branch until a verdict answers it.
        let ci = self.ci_note(&repo, &sha)?;
        let reviews = self.reviews(&repo, &sha)?;
        // Already requested only if no verdict came in since the last request:
        // asking again after "changes" on the same commit is a new request.
        // A green head may already have an ordinary request from mf. If automatic reviewers
        // are configured, preserve the developer's explicit request as its own event so the
        // scheduler can distinguish it from that CI-generated request, in either order.
        let explicit = own_reviewer || crate::repoconf::RepoConfig::load_or_default(&repo).auto_reviewer_count.unwrap_or(0) > 0;
        let already = reviews.iter().rev().find(|r| r.sha == sha)
            .is_some_and(|r| r.verdict == "request" && (!explicit || r.actor != "microforge"));
        if already {
            // On a head already requested, -m only adds the notes: no second request or notice.
            if (note.is_some() || replaces.is_some())
                && let Some(mut req) = reviews.iter().rev().find(|r| r.sha == sha && r.verdict == "request").cloned()
            {
                let mut changed = false;
                if let Some(n) = note
                    && req.comments.as_deref() != Some(n.as_str())
                {
                    req.comments = Some(n);
                    changed = true;
                }
                if replaces.is_some() && req.replaces != replaces {
                    req.replaces = replaces;
                    changed = true;
                }
                if changed {
                    self.write_review_event(p, &repo, repo_name, &full, &sha, &req)?;
                }
            }
            return Ok(json!({ "repo": repo_name, "ref": full, "sha": sha, "requested": true, "already": true }));
        }
        let req = Review {
            verdict: "request".into(),
            actor: p.actor(),
            role: p.role,
            on_behalf_of: p.on_behalf_of(),
            sha: sha.clone(),
            at: now(),
            comments: note,
            replaces,
            carried_from: None,
        };
        self.write_review_event(p, &repo, repo_name, &full, &sha, &req)?;
        let issue = issue_of(&full);
        let branch = full.trim_start_matches("refs/heads/");
        // The repo's reviewers (`.mf/config.toml`), who pick their work from mf (mf-a2w).
        crate::wake::review_requested(&self.root, repo_name, &full, &sha, ci.as_ref().map(|n| n.status.as_str()), &req.at);
        crate::notify::send(&self.root, crate::notify::Event {
            kind: "review_requested",
            repo: repo_name,
            git_ref: &full,
            issue: issue.as_deref(),
            message: format!(
                "Review requested: {repo_name}/{branch}{} by {}\nmf -R {repo_name} review show {branch}",
                issue.as_ref().map(|i| format!(" ({i})")).unwrap_or_default(),
                p.user
            ),
        });
        Ok(json!({ "repo": repo_name, "ref": full, "sha": sha, "requested": true, "already": false }))
    }

    /// A run's artifacts (mf-pvx.5): the files its jobs left in `$MF_OUT/artifacts/`. With a
    /// path, that file (its job's, or the one job's that has it); without, every one, by job.
    pub fn run_artifact(&self, repo_name: &str, run: u64, job: Option<&str>, path: Option<&str>) -> Result<ArtifactAnswer> {
        self.repo(repo_name)?;
        let logs = self.root.logs_dir().join(repo_name);
        if let Some(j) = job
            && !j.chars().all(|c| c.is_ascii_alphanumeric() || "-_/".contains(c))
        {
            return Err(Error::BadRequest("invalid job name".into()));
        }
        if let Some(p) = path
            && (p.is_empty() || p.starts_with('/') || p.split('/').any(|s| s.is_empty() || s == "." || s == ".."))
        {
            return Err(Error::BadRequest(format!("{p:?}: a path inside the job's artifacts/")));
        }
        // Each job of the run that kept artifacts: (job, its artifacts directory).
        let prefix = format!("{run}-");
        let mut jobs: Vec<(String, PathBuf)> = log_dir_entries(&logs, "artifacts")
            .into_iter()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_string();
                let j = name.strip_prefix(&prefix)?.strip_suffix(".out")?.replacen('.', "/", 1);
                let d = e.path().join("artifacts");
                d.is_dir().then_some((j, d))
            })
            .collect();
        jobs.retain(|(j, _)| job.is_none_or(|want| want == j));
        jobs.sort();
        match path {
            None => {
                let mut all = vec![];
                for (j, d) in &jobs {
                    let mut stack = vec![PathBuf::new()];
                    while let Some(rel) = stack.pop() {
                        for e in std::fs::read_dir(d.join(&rel)).into_iter().flatten().flatten() {
                            let r = rel.join(e.file_name());
                            let m = std::fs::symlink_metadata(e.path())?;
                            if m.is_dir() {
                                stack.push(r);
                            } else if m.is_file() {
                                all.push(json!({ "job": j, "path": r.to_string_lossy(), "size": m.len() }));
                            }
                        }
                    }
                }
                all.sort_by(|a, b| (a["job"].as_str(), a["path"].as_str()).cmp(&(b["job"].as_str(), b["path"].as_str())));
                Ok(ArtifactAnswer::List(Value::Array(all)))
            }
            Some(p) => {
                let hits: Vec<(String, PathBuf)> = jobs.iter().map(|(j, d)| (j.clone(), d.join(p))).filter(|(_, f)| std::fs::symlink_metadata(f).is_ok_and(|m| m.is_file())).collect();
                match hits.as_slice() {
                    [] => Err(Error::NotFound(format!("run {run} has no artifact {p}{}", job.map(|j| format!(" from {j}")).unwrap_or_default()))),
                    [(_, f)] => Ok(ArtifactAnswer::File(f.clone(), std::fs::metadata(f)?.len())),
                    many => Err(Error::BadRequest(format!("{p} is in more than one job's artifacts ({}): say which with --job", many.iter().map(|(j, _)| j.as_str()).collect::<Vec<_>>().join(", ")))),
                }
            }
        }
    }

    /// The repo's quarantined and flaky tests, with since-when (mf-wqy.1, mf-wqy.2).
    pub fn tests(&self, repo_name: &str) -> Result<Value> {
        self.repo(repo_name)?;
        let c = crate::store::open(&self.root.dir)?;
        let quarantined = crate::store::quarantine_list(&c, repo_name)?;
        let flaky = crate::store::flaky_tests_list(&c, repo_name)?;
        Ok(json!({ "repo": repo_name, "quarantined": quarantined, "flaky": flaky }))
    }

    /// Mark a test quarantined (owner, mf-wqy.2): it warns instead of failing main and batches
    /// until it passes on main again or the owner lifts it.
    #[allow(clippy::too_many_arguments)]
    pub fn quarantine_test(&self, p: &Principal, repo_name: &str, classname: Option<&str>, test: &str, file: Option<&str>, line: Option<u64>, reason: Option<&str>) -> Result<Value> {
        self.repo(repo_name)?;
        if p.read_only || p.role != Role::Owner {
            return Err(Error::Forbidden("only an owner's token may quarantine a test".into()));
        }
        let test = test.trim();
        if test.is_empty() {
            return Err(Error::BadRequest("test: required".into()));
        }
        let c = crate::store::open(&self.root.dir)?;
        let reason = reason.filter(|r| !r.trim().is_empty());
        let (q, new) = crate::store::quarantine_add(
            &c,
            repo_name,
            classname,
            test,
            file,
            line,
            "owner",
            reason,
            Some(&p.actor()),
            None,
            None,
            chrono::Utc::now().timestamp(),
        )?;
        if new {
            crate::issues::owner_quarantined(&self.root, repo_name, classname, test, reason);
        }
        Ok(json!({ "repo": repo_name, "quarantined": q, "new": new }))
    }

    /// Lift a test's quarantine (owner, mf-wqy.2).
    pub fn unquarantine_test(&self, p: &Principal, repo_name: &str, classname: Option<&str>, test: &str) -> Result<Value> {
        self.repo(repo_name)?;
        if p.read_only || p.role != Role::Owner {
            return Err(Error::Forbidden("only an owner's token may lift a test's quarantine".into()));
        }
        let c = crate::store::open(&self.root.dir)?;
        let removed = crate::store::quarantine_remove(&c, repo_name, classname, test)?;
        Ok(json!({ "repo": repo_name, "classname": classname, "test": test, "removed": removed }))
    }

    /// A branch's (or commit's) CI annotations, by job (mf-pvx.2). Untrusted text from jobs.
    pub fn ci_annotations(&self, repo_name: &str, rev: &str) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let sha = match self.head(&repo, rev) {
            Ok((_, sha)) => sha,
            Err(_) => self.rev(&repo, rev)?.ok_or_else(|| Error::NotFound(format!("no branch or commit {rev}")))?,
        };
        let note = git::note_show(&repo, crate::ci::ANNOTATION_NOTES, &sha)?;
        let all: Value = match note {
            None => json!({}),
            Some(n) => match serde_json::from_str(&n) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("mf annotations: {repo_name} at {sha}: unreadable note: {e}");
                    json!({})
                }
            },
        };
        Ok(json!({ "sha": sha, "jobs": all }))
    }

    /// A run's job summaries (`$MF_OUT/summary.md`, mf-pvx.3): one job's, or each job's under a
    /// header. Markdown, from the job: untrusted text.
    pub fn run_summary(&self, repo_name: &str, run: u64, job: Option<&str>) -> Result<String> {
        self.repo(repo_name)?;
        let dir = self.root.logs_dir().join(repo_name);
        if let Some(j) = job {
            if !j.chars().all(|c| c.is_ascii_alphanumeric() || "-_/".contains(c)) {
                return Err(Error::BadRequest("invalid job name".into()));
            }
            let p = crate::ci::out_dir(&crate::ci::log_file(&dir, run, Some(j))).join("summary.md");
            return std::fs::read_to_string(p).map_err(|_| Error::NotFound(format!("job {j} of run {run} left no summary")));
        }
        let prefix = format!("{run}-");
        let mut parts: Vec<(String, PathBuf)> = log_dir_entries(&dir, "summaries")
            .into_iter()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_string();
                let job = name.strip_prefix(&prefix)?.strip_suffix(".out")?.replacen('.', "/", 1);
                let p = e.path().join("summary.md");
                p.is_file().then_some((job, p))
            })
            .collect();
        parts.sort();
        if parts.is_empty() {
            return Err(Error::NotFound(format!("no job of run {run} left a summary")));
        }
        let mut out = String::new();
        for (job, path) in parts {
            out.push_str(&format!("===== {job}\n"));
            out.push_str(&std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?);
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
        Ok(out)
    }

    /// A run's log: one job's (`job` = `<workflow>/<job>`), or every log the
    /// run wrote, each under a header. Streamed file by file (mf-ni4), so a request never holds a
    /// whole log in memory.
    pub fn run_log_stream(&self, repo_name: &str, run: u64, job: Option<&str>) -> Result<(LogStream, u64)> {
        self.repo(repo_name)?;
        let dir = self.root.logs_dir().join(repo_name);
        if let Some(j) = job {
            if !j.chars().all(|c| c.is_ascii_alphanumeric() || "-_/".contains(c)) {
                return Err(Error::BadRequest("invalid job name".into()));
            }
            let p = crate::ci::log_file(&dir, run, Some(j));
            let (s, len) = LogStream::new(&self.root.dir, vec![(Vec::new(), p)], false)
                .map_err(|_| Error::NotFound(format!("no log for job {j} of run {run}")))?;
            return Ok((s, len));
        }
        let prefix = format!("{run}-");
        let mut parts: Vec<(String, PathBuf)> = log_dir_entries(&dir, "logs")
            .into_iter()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_string();
                let job = name.strip_prefix(&prefix)?.strip_suffix(".log")?.replacen('.', "/", 1);
                Some((job, e.path()))
            })
            .collect();
        parts.sort();
        let had_jobs = !parts.is_empty();
        let mut chunks = vec![(Vec::new(), crate::ci::log_file(&dir, run, None))];
        chunks.extend(parts.into_iter().map(|(job, path)| (format!("===== {job}\n").into_bytes(), path)));
        let (s, len) = LogStream::new(&self.root.dir, chunks, true)?;
        if len == 0 && !had_jobs {
            return Err(Error::NotFound(format!("no log for run {run}")));
        }
        Ok((s, len))
    }
}

/// A run's log files read in order from disk as the HTTP response is written: headers and files
/// one after another, each file bounded by its own length when opened (mf-ni4). A file that
/// grows (a live log) is cut at its opened size; one that shrinks says so and is padded to it,
/// so the stream always writes exactly the Content-Length it returned.
pub struct LogStream {
    chunks: Vec<LogChunk>,
    at: usize,
    head_at: usize,
    left: u64,
}

struct FileChunk {
    f: std::fs::File,
    left: u64,
    /// Where it is, how far read, and its job's MF_MARK to hide (mf-h97j review).
    path: PathBuf,
    pos: u64,
    mark: Option<String>,
}

enum LogChunk {
    Header(Vec<u8>),
    File(FileChunk),
    Fill { note: Vec<u8>, at: usize, left: u64 },
}

impl LogStream {
    fn new(root: &Path, parts: Vec<(Vec<u8>, PathBuf)>, ignore_errors: bool) -> std::io::Result<(Self, u64)> {
        let mut chunks = Vec::new();
        let mut len = 0u64;
        for (head, path) in parts {
            let f = match std::fs::File::open(&path) {
                Ok(f) => f,
                Err(_) if ignore_errors => continue,
                Err(e) => return Err(e),
            };
            let size = f.metadata().map(|m| m.len()).unwrap_or(0);
            if !head.is_empty() {
                len += head.len() as u64;
                chunks.push(LogChunk::Header(head));
            }
            len += size;
            let mark = crate::marks::mark_of(root, &path);
            chunks.push(LogChunk::File(FileChunk { f, left: size, path, pos: 0, mark }));
        }
        Ok((LogStream { chunks, at: 0, head_at: 0, left: len }, len))
    }
}

impl std::io::Read for LogStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() || self.left == 0 {
            return Ok(0);
        }
        loop {
            let Some(chunk) = self.chunks.get_mut(self.at) else { return Ok(0) };
            match chunk {
                LogChunk::Header(bytes) => {
                    if self.head_at < bytes.len() {
                        let n = buf.len().min(bytes.len() - self.head_at).min(self.left as usize);
                        if n == 0 {
                            return Ok(0);
                        }
                        buf[..n].copy_from_slice(&bytes[self.head_at..self.head_at + n]);
                        self.head_at += n;
                        self.left -= n as u64;
                        return Ok(n);
                    }
                }
                LogChunk::File(file) => {
                    if file.left > 0 {
                        let want = buf.len().min(self.left as usize).min(file.left as usize);
                        if want == 0 {
                            return Ok(0);
                        }
                        let n = std::io::Read::read(&mut file.f, &mut buf[..want])?;
                        if n > 0 {
                            if let Some(m) = &file.mark {
                                crate::marks::redact(&file.path, file.pos, &mut buf[..n], m);
                            }
                            file.pos += n as u64;
                            file.left -= n as u64;
                            self.left -= n as u64;
                            return Ok(n);
                        }
                        // The file shrank (or was replaced) after its size was taken: say so
                        // inside the bytes already promised, then pad the rest of its budget.
                        let missing = file.left;
                        let note = format!(
                            "[mf: log file is {missing} bytes shorter than when the stream opened (shrank while streaming)]\n"
                        )
                        .into_bytes();
                        *chunk = LogChunk::Fill { note, at: 0, left: missing };
                        continue;
                    }
                }
                LogChunk::Fill { note, at, left } => {
                    if *left > 0 {
                        let want = buf.len().min(self.left as usize).min(*left as usize);
                        if want == 0 {
                            return Ok(0);
                        }
                        if *at < note.len() {
                            let n = want.min(note.len() - *at);
                            buf[..n].copy_from_slice(&note[*at..*at + n]);
                            *at += n;
                            *left -= n as u64;
                            self.left -= n as u64;
                            return Ok(n);
                        }
                        buf[..want].fill(b'\n');
                        *left -= want as u64;
                        self.left -= want as u64;
                        return Ok(want);
                    }
                }
            }
            self.at += 1;
            self.head_at = 0;
        }
    }
}

/// Threads as JSON, each anchored one with `now`: where its lines are at `head`, or that it's
/// outdated (mf-t50.4).
fn with_now(repo: &std::path::Path, head: &str, threads: Vec<crate::review::Thread>) -> Result<Vec<Value>> {
    threads
        .into_iter()
        .map(|t| {
            let now = match &t.anchor {
                Some(a) => Some(crate::review::follow(repo, a, head)?),
                None => None,
            };
            let mut v = serde_json::to_value(&t).map_err(|e| Error::Internal(e.into()))?;
            if let Some(n) = now {
                v["now"] = serde_json::to_value(n).map_err(|e| Error::Internal(e.into()))?;
            }
            Ok(v)
        })
        .collect()
}

fn is_owner_verdict(r: &Review) -> bool {
    // Any token's verdict is a verdict: roles are labels only (mf-8n4).
    matches!(r.verdict.as_str(), "approve" | "changes")
}

/// Each owner's latest verdict on `sha`, oldest reviewer first.
/// Agents' entries and review requests never count.
fn owner_verdicts<'a>(reviews: &'a [Review], sha: &str) -> Vec<&'a Review> {
    let mut latest: Vec<&Review> = vec![];
    for r in reviews.iter().filter(|r| is_owner_verdict(r) && r.sha == sha) {
        latest.retain(|x| x.actor != r.actor);
        latest.push(r);
    }
    latest
}

/// The latest owner verdict on `sha`, if any.
fn owner_verdict(reviews: &[Review], sha: &str) -> Option<String> {
    owner_verdicts(reviews, sha).last().map(|r| r.verdict.clone())
}

/// A human approval: some owner's latest verdict is approve, and no owner's
/// latest verdict asks for changes.
fn approved(reviews: &[Review], sha: &str) -> bool {
    crate::base::approved(reviews, sha)
}

/// Why main may not move to `sha`. Empty means it may.
fn gate_reasons(
    repo: &std::path::Path,
    sha: &str,
    ci: Option<&CiNote>,
    main: Option<&str>,
) -> Result<Vec<String>> {
    let mut reasons = vec![];
    match ci {
        None => reasons.push("no CI result for this commit yet".to_string()),
        Some(n) if n.status == "pass" && n.sha == sha => {}
        Some(n) => reasons.push(format!("CI is {} (run {})", n.status, n.run)),
    }
    // Reviews are notes for whoever reads them: they don't hold main (mf-8n4).
    if let Some(m) = main {
        if m == sha {
            reasons.push("main is already at this commit".to_string());
        } else if !git::is_ancestor(repo, m, sha)? {
            reasons.push("not a fast-forward: rebase onto main".to_string());
        }
    }
    Ok(reasons)
}

/// The transports `mf repo import` may fetch over: https, plus what mf.toml's
/// `[import] transports` lists (of http, git, ssh, file).
fn import_transports(root: &crate::config::Root) -> anyhow::Result<Vec<String>> {
    let mut out = vec!["https".to_string()];
    if let Some(v) = crate::config::serve::optional_section(&root.config, "import")? {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Import {
            transports: Vec<String>,
        }
        let i: Import = v.try_into().map_err(|e| anyhow::anyhow!("{}: [import]: {e}", root.config.display()))?;
        for t in i.transports {
            if !["https", "http", "git", "ssh", "file"].contains(&t.as_str()) {
                anyhow::bail!("{}: [import] transports: {t:?} isn't one of https, http, git, ssh, file", root.config.display());
            }
            if !out.contains(&t) {
                out.push(t);
            }
        }
    }
    Ok(out)
}

/// Migrates every repo's review notes, under the write lock (so no verdict lands between reading
/// the notes and creating the refs). Logged; a repo that fails is tried again on the next start.
pub fn migrate_all(forge: &Forge) {
    let _g = forge.write.lock().unwrap();
    for name in forge.live_repos().unwrap_or_default() {
        let Ok(repo) = forge.repo(&name) else { continue };
        match crate::review::migrate(&repo) {
            Ok(0) => {}
            Ok(n) => {
                eprintln!("mf: {name}: review notes copied into {n} review ref(s) under {}", crate::review::REVIEWS);
                // The queue's copy reads the refs now: rebuild it (mf-g5o).
                mark_queue_dirty(&forge.root.dir, &name);
            }
            Err(e) => eprintln!("mf: {name}: copying review notes into review refs: {e:#}"),
        }
    }
}

impl Forge {
    /// The package store owns every file and version record under packages/ (mf-chb.6).
    fn check_package(&self, repo: &str, package: Option<&str>, version: Option<&str>) -> Result<()> {
        self.repo(repo)?;
        if let Some(package) = package {
            check("package", package)?;
        }
        if let Some(version) = version {
            check("version", version)?;
        }
        Ok(())
    }

    /// The repo's packages: how many versions each has, its newest, and how many are pinned
    /// (mf-2wg's package page).
    pub fn package_list(&self, repo: &str) -> Result<serde_json::Value> {
        self.check_package(repo, None, None)?;
        let pins = self.package_pins(repo).unwrap_or_default();
        let mut out = vec![];
        for name in self.packages.packages(repo)? {
            if !valid_name(&name) {
                continue;
            }
            let versions = self.listed_versions(repo, &name)?;
            let pinned = pins.iter().filter(|p| p.package == name).count();
            out.push(serde_json::json!({
                "package": name,
                "versions": versions.len(),
                "newest": versions.first().map(|v| v.version.clone()),
                "newest_created": versions.first().map(|v| v.created.clone()),
                "pinned": pinned,
            }));
        }
        out.sort_by(|a, b| a["package"].as_str().cmp(&b["package"].as_str()));
        Ok(serde_json::Value::Array(out))
    }

    /// Retention expires a version: `remove_version`, and a record that answers a later fetch with 410
    /// naming the package's newest version (mf-3em2).
    pub(crate) fn expire_version(&self, repo: &str, package: &str, version: &str) -> Result<VersionInfo> {
        let newest = self.package_versions(repo, package)?.into_iter().find(|v| v.version != version).map(|v| v.version);
        self.package_version(repo, package, version)?;
        // Recorded first (mf-hvgm): a version gone with no record looks lost, and CI builds it
        // again. A record beside a version the removal left is read by nobody.
        let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
        crate::store::expired_add(&c, repo, package, version, now_secs(), newest.as_deref()).map_err(Error::Internal)?;
        self.remove_version(repo, package, version)
    }

    /// A package's versions, newest first. One CI hasn't finished publishing isn't among them.
    pub fn package_versions(&self, repo: &str, package: &str) -> Result<Vec<VersionInfo>> {
        self.check_package(repo, Some(package), None)?;
        self.listed_versions(repo, package)
    }

    /// The finished versions, newest first. Read under the packages lock: `finish_publish` gives
    /// several fresh ids, and a reader between its saves would take an older one for the newest.
    fn listed_versions(&self, repo: &str, package: &str) -> Result<Vec<VersionInfo>> {
        let _lock = self.packages.lock_repo(repo)?;
        let mut out = self.packages.versions(repo, package)?;
        out.retain(|v| !v.unfinished);
        out.sort_by_key(|a| std::cmp::Reverse(a.id));
        Ok(out)
    }

    pub fn package_version(&self, repo: &str, package: &str, version: &str) -> Result<VersionInfo> {
        self.check_package(repo, Some(package), Some(version))?;
        self.packages.version(repo, package, version)?.ok_or_else(|| Error::NotFound(format!("no version {version} of package {package}")))
    }

    /// A version as the packages page reads it (mf-2wg): its own record, whether it is pinned,
    /// and whether it carries a signature. Old CI versions get their commit from a 40-hex version.
    pub fn package_version_view(&self, repo: &str, package: &str, version: &str) -> Result<serde_json::Value> {
        let v = self.package_version(repo, package, version)?;
        self.version_view(repo, v)
    }

    /// A package's versions, newest first, each as the page reads it (mf-2wg).
    pub fn package_versions_view(&self, repo: &str, package: &str) -> Result<serde_json::Value> {
        let versions = self.package_versions(repo, package)?;
        versions.into_iter().map(|v| self.version_view(repo, v)).collect::<Result<Vec<_>>>().map(serde_json::Value::Array)
    }

    fn version_view(&self, repo: &str, v: VersionInfo) -> Result<serde_json::Value> {
        let pinned = self.pin_of(repo, &v.package, &v.version)?.is_some();
        let signed = v.files.iter().any(|f| f.name.ends_with(".sig"));
        let commit = v.commit.clone().or_else(|| {
            (v.version.len() == 40 && v.version.bytes().all(|b| b.is_ascii_hexdigit())).then(|| v.version.clone())
        });
        let mut j = serde_json::to_value(&v).map_err(|e| Error::Internal(e.into()))?;
        j["pinned"] = serde_json::json!(pinned);
        j["signed"] = serde_json::json!(signed);
        j["commit"] = serde_json::json!(commit);
        Ok(j)
    }

    /// A file to download: its reader and size.
    pub fn package_file(&self, repo: &str, package: &str, version: &str, file: &str) -> Result<(Box<dyn Read + Send>, u64)> {
        check("file", file)?;
        let v = match self.package_version(repo, package, version) {
            Err(Error::NotFound(m)) => return Err(self.expired_or(repo, package, version, m)),
            r => r?,
        };
        // Half there: `mf update` would install a build whose signature isn't up yet as unsigned.
        if v.unfinished {
            return Err(Error::Refused(json!({ "error": format!("{package} {version} isn't finished yet: CI is still publishing it, or its publish failed") })));
        }
        // A fetch keeps the version from retention for its window (mf-3em2).
        if let Ok(c) = crate::store::open(&self.root.dir) {
            let _ = crate::store::fetched_mark(&c, repo, package, version, now_secs());
        }
        let f = v.files.iter().find(|f| f.name == file).ok_or_else(|| Error::NotFound(format!("{package} {version} has no file {file}")))?;
        Ok((self.packages.open_file(repo, package, version, file)?, f.size))
    }

    /// A missing version's error: 410 naming what replaced it if retention expired it, else the 404 `m`.
    fn expired_or(&self, repo: &str, package: &str, version: &str, m: String) -> Error {
        let Ok(c) = crate::store::open(&self.root.dir) else { return Error::NotFound(m) };
        match crate::store::expired_get(&c, repo, package, version) {
            Ok(Some((_, by))) => {
                let said = match &by {
                    Some(n) => format!("{package} {version} expired (retention); it was replaced by {n}"),
                    None => format!("{package} {version} expired (retention)"),
                };
                Error::Gone(serde_json::json!({ "error": said, "expired": true, "package": package, "version": version, "replaced_by": by }))
            }
            _ => Error::NotFound(m),
        }
    }

    /// Store an uploaded file. The body goes to a temporary file first, so the
    /// forge's lock is held only to check and move into place, not while it arrives.
    pub fn package_upload(&self, p: &Principal, repo: &str, package: &str, version: &str, file: &str, body: &mut dyn Read) -> Result<FileInfo> {
        self.package_upload_meta(p, repo, package, version, file, body, None, None, None)
    }

    /// An upload that records the CI run and commit that published it (mf-2wg), for the packages
    /// page's "by which run and commit". A token's upload names neither.
    #[allow(clippy::too_many_arguments)]
    pub fn package_upload_meta(&self, p: &Principal, repo: &str, package: &str, version: &str, file: &str, body: &mut dyn Read, run: Option<u64>, commit: Option<&str>, job: Option<&str>) -> Result<FileInfo> {
        check("file", file)?;
        if file == "version.json" {
            return Err(Error::BadRequest("version.json is microforge's own".into()));
        }
        self.repo_to_write(repo)?;
        self.check_package(repo, Some(package), Some(version))?;
        let mut tmp = self.packages.stage(repo)?;
        let mut hash = Sha256::new();
        let mut size = 0u64;
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = body.read(&mut buf)?;
            if n == 0 {
                break;
            }
            size += n as u64;
            if size > MAX_FILE {
                return Err(Error::BadRequest(format!("{file} is larger than {MAX_FILE} bytes")));
            }
            hash.update(&buf[..n]);
            tmp.write_all(&buf[..n])?;
        }
        tmp.as_file().sync_all()?;
        let info = FileInfo { name: file.into(), size, sha256: hex::encode(hash.finalize()) };

        let _g = self.write.lock().unwrap();
        let _lock = self.packages.lock_repo(repo)?;
        let info = self.record_upload(p, repo, package, version, file, info, tmp.path(), run, commit, job)?;
        let details = serde_json::json!({ "package": package, "version": version, "file": file, "size": info.size, "sha256": info.sha256 });
        self.audit(&self.repo(repo)?, p, "package_upload", details);
        Ok(info)
    }

    /// Whether only CI creates `package`'s versions; an error where that can't be told.
    fn is_ci_package(&self, repo_name: &str, package: &str) -> Result<bool> {
        use crate::ci_publish::Unknown;
        const CANT: &str = "mf can't tell which packages CI publishes";
        match crate::ci_publish::ci_packages(&self.repo(repo_name)?) {
            Ok(all) => Ok(all.iter().any(|c| c == package)),
            Err(Unknown::Broken { file, why }) => Err(Error::Refused(serde_json::json!({ "error": format!("{CANT}: {file} on main doesn't read, repair it ({why:#})") }))),
            Err(Unknown::Failed(e)) => {
                eprintln!("mf: {repo_name}: reading main's workflows: {e:#}");
                Err(Error::Unavailable(format!("{CANT} just now: try again")))
            }
        }
    }

    /// Add an uploaded file to its version's version.json, the file put in place: called with
    /// the packages' lock held.
    #[allow(clippy::too_many_arguments)]
    fn record_upload(&self, p: &Principal, repo: &str, package: &str, version: &str, file: &str, info: FileInfo, staged: &std::path::Path, run: Option<u64>, commit: Option<&str>, job: Option<&str>) -> Result<FileInfo> {
        let mut v = match self.packages.version(repo, package, version)? {
            // A version is its creator's (mf-gah.2): no one else adds a file to it, a signed build included.
            Some(v) if v.created_by != p.actor() => {
                return Err(Error::Refused(serde_json::json!({
                    "error": format!("{package} {version} was made by {}: only it adds files to it", v.created_by)
                })));
            }
            // And a job's: another job of the run would sign or finish what it half-made.
            Some(v) if v.job.as_deref().is_some_and(|j| job != Some(j)) => {
                return Err(Error::Refused(serde_json::json!({
                    "error": format!("{package} {version} was begun by job {}: only it adds files to it", v.job.as_deref().unwrap_or_default())
                })));
            }
            Some(v) => v,
            // A package main's workflows publish is CI's: a token can't create a version in it, so
            // none can take a version (a commit id) before CI's run publishes it.
            // So is a release package (mf-wgx.13): only a tag makes its versions, from a signed build.
            // CI's own publish doesn't depend on reading main's workflows as they now are.
            None if p.user != crate::ci::CI_PUBLISHER && self.is_ci_package(repo, package)? => {
                return Err(Error::Refused(serde_json::json!({
                    "error": format!("{package} is published by CI from main's workflows: only CI creates its versions")
                })));
            }
            None => VersionInfo {
                package: package.into(),
                version: version.into(),
                id: self.next_package_id()?,
                created: now(),
                created_by: p.actor(),
                on_behalf_of: p.on_behalf_of(),
                run,
                commit: commit.map(str::to_string),
                job: job.map(str::to_string),
                files: vec![],
                // Only CI's publish of a run gives one: it says when it is whole (`finish_publish`).
                unfinished: p.user == CI_PUBLISHER && run.is_some(),
            },
        };
        if v.files.iter().any(|f| f.name == file) {
            return Err(Error::Refused(serde_json::json!({
                "error": format!("{package} {version} already has {file}: files never change (delete the version to publish it again)")
            })));
        }
        self.packages.put_file(repo, package, version, file, staged)?;
        v.files.push(info.clone());
        self.packages.save_version(repo, package, version, &v)?;
        Ok(info)
    }

    /// CI's publish of a version is whole (mf-6k3t): lists show it from now. A publish that was
    /// tried again can finish after a newer main commit's, so ids, by which the newest is chosen
    /// (by older clients too), are put back in the commits' order: versions of newer commits that
    /// came first all get fresh ones, saved from the newest commit down, so that wherever this
    /// stops the newest listed is still the newest commit's. The version turns whole last, so a
    /// failed try is done again.
    fn finish_publish(&self, repo: &str, package: &str, version: &str) -> Result<()> {
        let path = self.repo(repo)?;
        let _g = self.write.lock().unwrap();
        let _lock = self.packages.lock_repo(repo)?;
        let mut v = self.packages.version(repo, package, version)?.ok_or_else(|| Error::NotFound(format!("no version {version} of package {package}")))?;
        let mut others = self.packages.versions(repo, package)?;
        others.retain(|o| !o.unfinished && o.version != v.version);
        if let Some(commit) = v.commit.clone() {
            // A failure here must fail the publish too. A commit the repo no longer has (an upload
            // may name any) is nobody's ancestor.
            for o in others.iter().filter(|o| o.id > v.id) {
                if let Some(c) = o.commit.as_ref().filter(|c| **c != commit)
                    && git::resolve(&path, c)?.is_some()
                    && git::is_ancestor(&path, c, &commit)?
                {
                    v.id = self.next_package_id()?;
                    break;
                }
            }
            // How far behind main's head each newer commit is: 0 is the head. A failure here must
            // fail the publish, or an older build stays newest. git from 2.4x on rejects a count
            // that no int holds.
            let newer = if others.is_empty() { vec![] } else { git::rev_list(&path, MAIN, Some(&commit), i32::MAX as usize)? };
            let behind: std::collections::HashMap<&str, usize> = newer.iter().enumerate().map(|(i, c)| (c.as_str(), i)).collect();
            let mut above: Vec<(usize, VersionInfo)> = others.into_iter().filter_map(|o| Some((*behind.get(o.commit.as_deref()?)?, o))).collect();
            if above.iter().any(|(_, o)| o.id < v.id) {
                // Oldest commit first. All the ids before the first save.
                above.sort_by_key(|(i, o)| (std::cmp::Reverse(*i), o.id));
                for (_, o) in &mut above {
                    o.id = self.next_package_id()?;
                }
                for (_, o) in above.iter().rev() {
                    self.packages.save_version(repo, package, &o.version, o)?;
                }
            }
        }
        v.unfinished = false;
        self.packages.save_version(repo, package, version, &v)
    }

    /// Delete a whole version (an upload cut short, a wrong build). A pinned one stays until
    /// it's unpinned.
    pub fn package_delete(&self, p: &Principal, repo: &str, package: &str, version: &str) -> Result<serde_json::Value> {
        self.repo_to_write(repo)?;
        self.check_package(repo, Some(package), Some(version))?;
        if let Some(pin) = self.pin_of(repo, package, version)? {
            return Err(Error::Refused(serde_json::json!({
                "error": format!("{package} {version} is pinned (by {}, {}): unpin it first (mf package unpin)", pin.by, pin.at),
            })));
        }
        // Recorded first: a server stopped between the two must not take it for one that was
        // lost, and build it again (mf-hvgm).
        let was = self.package_version(repo, package, version)?;
        let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
        crate::store::deleted_add(&c, repo, package, version, was.commit.as_deref().unwrap_or(version)).map_err(Error::Internal)?;
        let v = self.remove_version(repo, package, version)?;
        self.audit(&self.repo(repo)?, p, "package_delete", serde_json::json!({ "package": package, "version": version, "files": files_json(&v) }));
        Ok(serde_json::json!({ "deleted": v }))
    }

    /// Remove a version's files and record, under the packages lock, and list its files for the
    /// next backup to remove from the store.
    pub(crate) fn remove_version(&self, repo: &str, package: &str, version: &str) -> Result<VersionInfo> {
        self.check_package(repo, Some(package), Some(version))?;
        let _g = self.write.lock().unwrap();
        let _lock = self.packages.lock_repo(repo)?;
        let v = self.packages.version(repo, package, version)?.ok_or_else(|| Error::NotFound(format!("no version {version} of package {package}")))?;
        let mut rels: Vec<String> = v.files.iter().map(|f| format!("{repo}/{package}/{version}/{}", f.name)).collect();
        rels.push(format!("{repo}/{package}/{version}/version.json"));
        let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
        crate::store::gone_add(&c, &rels).map_err(Error::Internal)?;
        self.packages.remove_version(repo, package, version)?;
        Ok(v)
    }

    /// When a version was last fetched (unix seconds), if ever.
    pub fn package_fetched_at(&self, repo: &str, package: &str, version: &str) -> Result<Option<i64>> {
        let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
        crate::store::fetched_at(&c, repo, package, version).map_err(Error::Internal)
    }

    pub fn pin_of(&self, repo: &str, package: &str, version: &str) -> Result<Option<crate::store::Pin>> {
        let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
        let pins = crate::store::pins(&c, repo).map_err(Error::Internal)?;
        Ok(pins.into_iter().find(|p| p.package == package && p.version == version))
    }

    /// Keep a version from retention, e.g. the build an installation runs (mf-gah.7).
    pub fn package_pin(&self, p: &Principal, repo: &str, package: &str, version: &str) -> Result<serde_json::Value> {
        self.repo_to_write(repo)?;
        self.package_version(repo, package, version)?;
        let pin = crate::store::Pin { repo: repo.into(), package: package.into(), version: version.into(), by: p.actor(), at: now() };
        let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
        crate::store::pin(&c, &pin).map_err(Error::Internal)?;
        self.audit(&self.repo(repo)?, p, "package_pin", serde_json::json!({ "package": package, "version": version }));
        Ok(serde_json::json!(pin))
    }

    pub fn package_unpin(&self, p: &Principal, repo: &str, package: &str, version: &str) -> Result<serde_json::Value> {
        self.repo_to_write(repo)?;
        self.check_package(repo, Some(package), Some(version))?;
        let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
        if !crate::store::unpin(&c, repo, package, version).map_err(Error::Internal)? {
            return Err(Error::NotFound(format!("{package} {version} isn't pinned")));
        }
        self.audit(&self.repo(repo)?, p, "package_unpin", serde_json::json!({ "package": package, "version": version }));
        Ok(serde_json::json!({ "unpinned": { "package": package, "version": version } }))
    }

    pub fn package_pins(&self, repo: &str) -> Result<Vec<crate::store::Pin>> {
        self.repo(repo)?;
        let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
        crate::store::pins(&c, repo).map_err(Error::Internal)
    }

    /// The next package id, from mf.db's counter (mf-chb.1): never handed out twice.
    fn next_package_id(&self) -> Result<u64> {
        let c = crate::store::open(&self.root.dir).map_err(Error::Internal)?;
        crate::store::next_package_id(&c, &self.root.dir).map_err(Error::Internal)
    }
}

#[cfg(test)]
pub(crate) fn tests_now_secs() -> i64 {
    now_secs()
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// The in-process forge implementation of [`Worker`] (mf-chb.4).
#[derive(Clone, Copy)]
pub struct InProcess<'a> {
    forge: &'a Forge,
}

impl<'a> InProcess<'a> {
    pub fn new(forge: &'a Forge) -> Self {
        Self { forge }
    }
}

impl Worker for InProcess<'_> {
    fn claim_job(&self, worker: &str, upto: i64) -> anyhow::Result<Option<(i64, Job)>> {
        let c = crate::store::open(&self.forge.root.dir)?;
        crate::store::spool_claim(&c, worker, upto)
    }

    fn finish_claim(&self, id: i64) -> anyhow::Result<()> {
        finish_claim(self.forge, id)
    }

    fn append_log(&self, log: &Path, bytes: &[u8]) -> anyhow::Result<()> {
        append_log(log, bytes)
    }

    fn post_result(&self, repo: &str, note: &CiNote) -> anyhow::Result<()> {
        let path = self.forge.repo(repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        self.forge.write_ci_note(&path, note).map_err(|e| anyhow::anyhow!("{e:?}"))
    }

    fn publish_files(&self, req: &PublishRequest<'_>) -> anyhow::Result<()> {
        publish_files(self, req)
    }
}

/// Drop a finished claim's spool row.
pub fn finish_claim(forge: &Forge, id: i64) -> anyhow::Result<()> {
    let c = crate::store::open(&forge.root.dir)?;
    crate::store::spool_done(&c, id)?;
    Ok(())
}

/// Reassign a recovered run's spool claim to this worker (mf-chb.3).
pub fn reassign_claim(forge: &Forge, repo: &str, sha: &str, worker: &str) -> anyhow::Result<Option<i64>> {
    let c = crate::store::open(&forge.root.dir)?;
    crate::store::spool_reassign(&c, repo, sha, worker)
}

/// Drop the claims of workers that are no longer alive (mf-chb.3).
pub fn drop_claims_but(forge: &Forge, alive: &[String]) -> anyhow::Result<usize> {
    let c = crate::store::open(&forge.root.dir)?;
    crate::store::spool_drop_claims_but(&c, alive)
}

/// Queue a run a restart cut off again (mf-8o9.3.3): in the spool row a gone worker had claimed
/// (its place, as `how` says: mf-w82b), or a new row when the spool holds none for it.
pub fn requeue(forge: &Forge, job: &Job, alive: &[String], how: crate::store::Requeue) -> anyhow::Result<()> {
    let c = crate::store::open(&forge.root.dir)?;
    if !crate::store::spool_requeue(&c, job, alive, how)? {
        crate::hooks::spool_job(&forge.root.dir, job)?;
    }
    Ok(())
}

/// Queue a CI run (a rescheduled or interrupted run): the forge side writes the spool.
pub fn enqueue(forge: &Forge, job: &Job) -> anyhow::Result<()> {
    crate::hooks::spool_job(&forge.root.dir, job)
}

/// The waits between tries of a publish that failed for what may pass (mf-6k3t): a locked
/// database, a full disk. About a minute in all.
#[cfg(not(test))]
const PUBLISH_WAITS: [Duration; 4] = [Duration::from_secs(1), Duration::from_secs(4), Duration::from_secs(15), Duration::from_secs(40)];
#[cfg(test)]
const PUBLISH_WAITS: [Duration; 4] = [Duration::from_millis(10); 4];

/// Half an hour of later tries in all: meanwhile nobody is told, and the deploy waits.
fn later_waits() -> Vec<Duration> {
    match cfg!(test) {
        true => vec![Duration::from_millis(10); 2],
        false => [1, 2, 4, 8, 15].map(|m| Duration::from_secs(m * 60)).to_vec(),
    }
}

/// Why a try at publishing failed: `Passing` is tried again; `Overtaken` leaves it to the server
/// that took the root.
pub(crate) enum PublishFail {
    Passing(anyhow::Error),
    Lasting(anyhow::Error),
    Overtaken,
}

impl From<anyhow::Error> for PublishFail {
    fn from(e: anyhow::Error) -> Self {
        PublishFail::Passing(e)
    }
}

impl From<std::io::Error> for PublishFail {
    fn from(e: std::io::Error) -> Self {
        PublishFail::Passing(e.into())
    }
}

/// Anything but a refusal or a bad request may pass.
fn publish_fail(what: &str, e: Error) -> PublishFail {
    let lasting = matches!(e, Error::Refused(_) | Error::BadRequest(_));
    let e = anyhow::anyhow!("publish: {what}: {e:?}");
    if lasting { PublishFail::Lasting(e) } else { PublishFail::Passing(e) }
}

/// A fault in what is published or how the server is set up (no file matches, a bad or missing
/// key) lasts: only a read that failed some other way may pass.
fn by_itself(e: anyhow::Error) -> PublishFail {
    use std::io::ErrorKind::{InvalidData, NotFound, PermissionDenied};
    let passing = e.chain().any(|c| c.downcast_ref::<std::io::Error>().is_some_and(|io| !matches!(io.kind(), NotFound | PermissionDenied | InvalidData)));
    if passing { PublishFail::Passing(e) } else { PublishFail::Lasting(e) }
}

/// Publish a passed job's files on main as a package version (mf-22u), signing the files `sign`
/// names with [release]'s key, signatures last. A try that fails for what may pass is made again,
/// going on from what it put up (mf-6k3t). Called by the forge side of [`Worker`].
fn publish_files(worker: &InProcess<'_>, req: &PublishRequest<'_>) -> anyhow::Result<()> {
    publish_tries(worker, req).map_err(|f| match f {
        PublishFail::Passing(e) | PublishFail::Lasting(e) => e,
        PublishFail::Overtaken => anyhow::anyhow!("publish: another mf serve has taken over"),
    })
}

/// [`publish_files`], saying whether what it failed for may pass.
pub(crate) fn publish_tries(worker: &InProcess<'_>, req: &PublishRequest<'_>) -> std::result::Result<(), PublishFail> {
    let mut waits = PUBLISH_WAITS.iter();
    loop {
        match publish_once(worker, req) {
            Ok(()) => return Ok(()),
            Err(PublishFail::Passing(e)) => {
                let Some(wait) = waits.next() else { return Err(PublishFail::Passing(e)) };
                let _ = worker.append_log(req.log_path, format!("microforge: {e:#}; trying again in {} s\n", wait.as_secs()).as_bytes());
                std::thread::sleep(*wait);
            }
            Err(f) => return Err(f),
        }
    }
}

fn publish_once(worker: &InProcess<'_>, req: &PublishRequest<'_>) -> std::result::Result<(), PublishFail> {
    let forge = worker.forge;
    let p = req.publish;
    let say = |s: String| {
        let _ = worker.append_log(req.log_path, format!("microforge: {s}\n").as_bytes());
    };
    let files = publish_matches(req.dir, &p.files).map_err(by_itself)?;
    let signing: Vec<&(String, PathBuf)> = files.iter().filter(|(r, _)| p.sign.iter().any(|s| crate::workflow::path_match(s, r))).collect();
    let key = if signing.is_empty() {
        None
    } else {
        match crate::release::ReleaseConfig::load(&forge.root).map_err(by_itself)? {
            // No signing set up on this server yet: publish nothing, rather than a version with
            // files and no .sig (which installers take for an upload cut short), and pass.
            None => {
                say(format!("publish: {} would be signed, but this server has no [release] (its key) yet: published nothing", p.package));
                return Ok(());
            }
            // Set up but its key unreadable: a real fault, so the job errors.
            Some(rc) => Some((crate::release::load_key(&rc.key_file).map_err(by_itself)?, rc.environment)),
        }
    };
    let version = p.version_for(req.sha);
    // The version this job of this run began, if it did (one of an mf before it kept the job).
    let ours_begun = |v: &VersionInfo| v.run == Some(req.run) && v.commit.as_deref() == Some(req.sha) && v.created_by == CI_PUBLISHER && v.job.as_deref().is_none_or(|j| j == req.job_id);
    // What an earlier try of this job put up, if anything.
    let had = match forge.package_version(req.repo, &p.package, &version) {
        Err(Error::NotFound(_)) => vec![],
        Err(e) => return Err(publish_fail(&format!("reading {} {version}", p.package), e)),
        Ok(v) if v.unfinished && ours_begun(&v) => v.files,
        // Put up whole, and the server stopped before it let the held files go: nothing to do.
        Ok(v) if !v.unfinished && ours_begun(&v) && whole(&v.files, &files, key.is_some().then_some(&signing))? => return Ok(()),
        // An earlier run of this job published it (a scheduled run on an unmoved main): left as it
        // is. By names only, as a second build need not give the same bytes.
        Ok(v) if published_by_another_run(&v, req, &files, &signing) => {
            say(format!("{} {version} was published by run {} already; left as it is", p.package, v.run.unwrap_or_default()));
            return Ok(());
        }
        Ok(v) if v.created_by != CI_PUBLISHER => {
            return Err(PublishFail::Lasting(anyhow::anyhow!("publish: {} {version} exists already, uploaded by {}, not by CI: not replaced (delete it to publish CI's)", p.package, v.created_by)));
        }
        Ok(v) => {
            let half = if v.unfinished { ", half-made by an earlier run" } else { "" };
            return Err(PublishFail::Lasting(anyhow::anyhow!("publish: {} {version} exists already{half} (versions never change: delete it to publish again)", p.package)));
        }
    };
    let ci = Principal { user: CI_PUBLISHER.into(), role: crate::config::Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
    let ours = || match crate::serve_lock::overtaken(&forge.root.dir) {
        true => Err(PublishFail::Overtaken),
        false => Ok(()),
    };
    let up = |name: &str, body: &mut dyn Read| {
        ours()?;
        forge.package_upload_meta(&ci, req.repo, &p.package, &version, name, body, Some(req.run), Some(req.sha), Some(req.job_id)).map_err(|e| publish_fail(name, e))
    };
    let mut sums = vec![];
    for (rel, path) in &files {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let sha = match had.iter().find(|f| f.name == name) {
            Some(f) => {
                let mut hash = Sha256::new();
                std::io::copy(&mut std::fs::File::open(path)?, &mut hash)?;
                if hex::encode(hash.finalize()) != f.sha256 {
                    return Err(PublishFail::Lasting(anyhow::anyhow!("publish: {} {version}, half-made, has another {name} (versions never change: delete it to publish again)", p.package)));
                }
                f.sha256.clone()
            }
            None => {
                let info = up(name, &mut std::fs::File::open(path)?)?;
                say(format!("published {} {version}: {name} ({} bytes, sha256 {})", p.package, info.size, info.sha256));
                info.sha256
            }
        };
        sums.push((rel.clone(), name.to_string(), sha));
    }
    if let Some((key, environment)) = key {
        let stem = req.job_id.split('/').next().unwrap_or("");
        let workflow = [".yml", ".yaml"]
            .iter()
            .map(|ext| format!("{}/{stem}{ext}", crate::workflow::DIR))
            .find(|f| crate::git::read_blob(req.repo_path, &format!("{}:{f}", req.sha)).ok().flatten().is_some())
            .unwrap_or_else(|| format!("{}/{stem}.yml", crate::workflow::DIR));
        let prov = crate::release::Provenance { repo: req.repo, commit: req.sha, git_ref: req.git_ref, workflow: &workflow, run_id: req.run, run_attempt: req.attempt, environment: &environment };
        let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        for (rel, name, sha) in &sums {
            if !signing.iter().any(|(r, _)| r == rel) || had.iter().any(|f| f.name == format!("{name}.sig")) {
                continue;
            }
            let sig = crate::release::sign(&key, name, sha, &prov, at);
            up(&format!("{name}.sig"), &mut sig.as_bytes())?;
            say(format!("signed {name}: {name}.sig (key {})", crate::release::public(&key).1));
        }
    }
    ours()?;
    forge.finish_publish(req.repo, &p.package, &version).map_err(|e| publish_fail(&format!("finishing {} {version}", p.package), e))
}

/// Whether another run of this job (or one before the record named it) put up a whole version
/// with every file this publish names, and the signature of each it signs.
fn published_by_another_run(v: &VersionInfo, req: &PublishRequest<'_>, files: &[(String, PathBuf)], signing: &[&(String, PathBuf)]) -> bool {
    let has = |name: &str| v.files.iter().any(|f| f.name == name);
    !v.unfinished
        && v.created_by == CI_PUBLISHER
        && v.commit.as_deref() == Some(req.sha)
        && v.run.is_some_and(|r| r != req.run)
        && v.job.as_deref().is_none_or(|j| j == req.job_id)
        && files.iter().all(|(rel, _)| {
            let name = rel.rsplit('/').next().unwrap_or(rel);
            has(name) && (!signing.iter().any(|(r, _)| r == rel) || has(&format!("{name}.sig")))
        })
}

/// Whether a version has every one of `files`, byte for byte, and the signatures of `signing`.
fn whole(had: &[FileInfo], files: &[(String, PathBuf)], signing: Option<&Vec<&(String, PathBuf)>>) -> anyhow::Result<bool> {
    for (rel, path) in files {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let mut hash = Sha256::new();
        std::io::copy(&mut std::fs::File::open(path)?, &mut hash)?;
        let sum = hex::encode(hash.finalize());
        let signed = signing.is_none_or(|s| !s.iter().any(|(r, _)| r == rel) || had.iter().any(|f| f.name == format!("{name}.sig")));
        if !signed || !had.iter().any(|f| f.name == name && f.sha256 == sum) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests;

/// The repo a merge ask names (`merge <ref> at <sha> into main of <repo>, ...`); None for any other ask.
pub(crate) fn merge_ask_repo(action: &str) -> Option<&str> {
    let rest = action.strip_prefix("merge ")?;
    let (_, rest) = rest.split_once(" at ")?;
    let (_, rest) = rest.split_once(" into main of ")?;
    Some(rest.split(',').next().unwrap_or(""))
}

#[cfg(test)]
mod merge_ask_repo_tests {
    use super::merge_ask_repo;

    #[test]
    fn a_merge_ask_names_its_repo_and_no_other_ask_does() {
        assert_eq!(merge_ask_repo("merge refs/heads/agent/mf-1-x at abc123 into main of secret, with 2 approvals"), Some("secret"));
        assert_eq!(merge_ask_repo("merge refs/heads/x at abc into main of r"), Some("r"));
        assert_eq!(merge_ask_repo("delete the repo r"), None);
        assert_eq!(merge_ask_repo("merge something odd"), None);
    }
}
