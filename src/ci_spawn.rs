//! `sandbox = "spawn"`: CI jobs for an mf that itself runs in a wicket box
//! (mf-7b2.13). mf can't run `wicket run` there, so it starts each job's box
//! through its box's gateway (`spawn`, kind program: wicket's
//! `program.max_children`), in a zone with no reach and no credentials.
//!
//! A spawned child starts with an empty /workspace and none of its parent's
//! volumes, so the job comes to it over a link: mf serves a *job feed* on its
//! own port (`feed_port`, never mf's forge port), and the child's bootstrap
//! links to its parent (`connect`, box "parent"), fetches its payload (checkout,
//! script, prelude) by a per-job secret, runs it, streams its output back as it
//! goes and posts its exit status. mf writes the verdict, as with every other
//! executor. The child's `run_finished` message tells mf when a box ended
//! without posting a status (out of memory, its timeout).
//!
//! What a job can reach: the parent's ports over a link, where the feed serves
//! only the current job's secret, and mf's forge port answers only `/healthz`
//! without a token. It holds no token: nothing it is given carries one.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::fs::File;
use std::io::Write;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// At most [ci] jobs processes at once for the sandboxes where mf starts them itself (`bwrap`,
/// `none`, `wicket run`); a spawn sandbox has no such count: its boxes are bounded by wicket's
/// `max_children` and its nodes' room, in the order of the line (ci_line.rs, mf-8o9.1).
///
/// With no worker pool (mf-8o9.3.4) every run in flight may wait here, so a freed slot goes to the
/// first waiting job in the line's order: main's, then a merge-queue candidate's, then a branch's,
/// each oldest first, and in arrival order among equals.
struct Slots {
    st: Mutex<SlotsState>,
    freed: Condvar,
}

#[derive(Default)]
struct SlotsState {
    free: usize,
    /// The jobs waiting for a slot: (class, commit age, arrival).
    waiting: Vec<(u8, u64, u64)>,
    arrivals: u64,
}

impl Slots {
    fn new(jobs: usize) -> Slots {
        Slots { st: Mutex::new(SlotsState { free: jobs, ..Default::default() }), freed: Condvar::new() }
    }

    /// Waits for a slot, in order (see `Slots`).
    fn take(&self, class: u8, age: u64) -> SlotGuard<'_> {
        let mut st = self.st.lock().unwrap();
        st.arrivals += 1;
        let me = (class, age, st.arrivals);
        st.waiting.push(me);
        while !(st.free > 0 && st.waiting.iter().min() == Some(&me)) {
            st = self.freed.wait(st).unwrap();
        }
        st.waiting.retain(|w| *w != me);
        st.free -= 1;
        // Another slot may be free for the next in order.
        self.freed.notify_all();
        SlotGuard(self)
    }
}

struct SlotGuard<'a>(&'a Slots);

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        // Never a panic in a drop (mf-w82b): during an unwind it would abort the whole server.
        self.0.st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).free += 1;
        self.0.freed.notify_all();
    }
}

static SLOTS: OnceLock<Slots> = OnceLock::new();

pub(crate) fn set_slots(jobs: usize) {
    if SLOTS.set(Slots::new(jobs)).is_err() {
        // best effort because the slots are a process-wide singleton; a later setup keeps the first.
        eprintln!("mf ci: job slots are already set; keeping the existing ones");
    }
}

/// One of the job slots of a local sandbox, or none when no worker made them (tests).
/// In the order of this thread's job's class and age (`set_job_class`, `set_job_age`).
pub(crate) fn take_slot() -> Option<impl Drop> {
    Some(SLOTS.get()?.take(JOB_CLASS.get(), JOB_AGE.get()))
}

/// The most job checkouts (clone and checkout) mf runs at once, across every sandbox and run
/// (mf-my1p). Each reads the repo's whole pack: in a gVisor box that costs about its size in the
/// box's memory while it runs (+557 MiB for one clone of microforge's 385 MB pack, +1156 MiB for
/// three at once), so the 16 a restart let prepare together passed mf's 2 GiB within two minutes of
/// each start (2026-12-20/21: OOM-killed 70 times). A payload pack (tar) streams, +2 MiB even for
/// a 1.3 GB tree, and takes no place.
pub(crate) const CHECKOUTS_MAX: usize = 2;

static CHECKOUTS: OnceLock<Slots> = OnceLock::new();
/// Waits for one of CHECKOUTS_MAX places to check out a job, held until dropped. Given in the
/// line's order (this thread's job's class and age, as `take_slot`), so a branch's jobs never take
/// the places ahead of main's or a merge-queue candidate's.
pub(crate) fn checkout_place() -> impl Drop {
    CHECKOUTS.get_or_init(|| Slots::new(CHECKOUTS_MAX)).take(JOB_CLASS.get(), JOB_AGE.get())
}

/// (tests only) Per repo, the checkouts `execute` has under way now and the most at once, counted
/// by execute itself around its clone, independently of the places (mf-my1p review).
#[cfg(test)]
static CHECKOUTS_SEEN: Mutex<Option<HashMap<std::path::PathBuf, (usize, usize)>>> = Mutex::new(None);

/// (tests) A checkout of `repo` begins (`true`) or ends.
#[cfg(test)]
pub(crate) fn checkout_seen(repo: &std::path::Path, begins: bool) {
    let mut g = CHECKOUTS_SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let e = g.get_or_insert_with(HashMap::new).entry(repo.to_path_buf()).or_default();
    if begins {
        e.0 += 1;
        e.1 = e.1.max(e.0);
    } else {
        e.0 -= 1;
    }
}

/// (tests) The most checkouts of `repo` at once.
#[cfg(test)]
pub(crate) fn checkouts_peak(repo: &std::path::Path) -> usize {
    CHECKOUTS_SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().and_then(|m| m.get(repo)).map_or(0, |e| e.1)
}

pub(crate) use crate::ci_line::CLASS_BRANCH;

thread_local! {
    /// The class of the job this thread runs (mf-126, mf-h19): main's, a merge-queue candidate's,
    /// or a branch's. Its box's place in the line is ordered by it.
    static JOB_CLASS: std::cell::Cell<u8> = const { std::cell::Cell::new(CLASS_BRANCH) };
    /// The spool place of the job's commit: oldest first within a class (mf-8o9.1).
    static JOB_AGE: std::cell::Cell<u64> = const { std::cell::Cell::new(u64::MAX) };
}

/// Gives this thread's job its class: 0 main's, 1 a merge-queue candidate's, else a branch's
/// (mf-126, mf-h19). Set before the job's box asks for room.
pub(crate) fn set_job_class(class: u8) {
    JOB_CLASS.set(class.min(CLASS_BRANCH));
}

/// Gives this thread's job its commit's place in the spool (mf-8o9.1).
pub(crate) fn set_job_age(age: u64) {
    JOB_AGE.set(age);
}

/// The most job threads at once, across every run (mf-8o9.3): a sanity bound far above real load, so
/// a flood of runs can't exhaust the process. A run's jobs past it wait for a thread, and the first
/// time it is hit is logged.
pub(crate) const MAX_JOB_THREADS: usize = 256;
static JOB_THREADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static JOB_THREADS_SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A job thread's place under MAX_JOB_THREADS, given back when dropped.
pub(crate) struct JobThread(&'static std::sync::atomic::AtomicUsize);

impl Drop for JobThread {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// (tests only) The threads `try_spawn` refuses, by what they are for, as the OS refuses a thread
/// at its limit: a test refuses the paths it checks, wherever they run.
#[cfg(test)]
pub(crate) static REFUSE_SPAWN: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

/// (tests only) Refuses `what`'s threads until the guard goes.
#[cfg(test)]
pub(crate) fn refuse_spawn(what: &'static [&'static str]) -> impl Drop {
    struct Allow(&'static [&'static str]);
    impl Drop for Allow {
        fn drop(&mut self) {
            REFUSE_SPAWN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|w| !self.0.contains(w));
        }
    }
    REFUSE_SPAWN.lock().unwrap().extend_from_slice(what);
    Allow(what)
}

/// Starts `f` on a thread of its own, or gives it back when the OS refuses one (mf-w82b): a
/// refused `std::thread::spawn` panics, and in a drop, or a burst of them after a restart that
/// requeued every run, that brought the whole server down. The caller decides what then: run it
/// where it is, try again later, or drop it.
pub(crate) fn try_spawn<F: FnOnce() + Send + 'static>(what: &'static str, f: F) -> Result<(), F> {
    #[cfg(test)]
    if REFUSE_SPAWN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&what) {
        eprintln!("mf ci: no thread for {what}: refused (test)");
        return Err(f);
    }
    let cell = Arc::new(Mutex::new(Some(f)));
    let theirs = Arc::clone(&cell);
    match std::thread::Builder::new().spawn(move || {
        let f = theirs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        if let Some(f) = f {
            f();
        }
    }) {
        Ok(_) => Ok(()),
        Err(e) => {
            eprintln!("mf ci: no thread for {what}: {e}");
            match cell.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
                Some(f) => Err(f),
                None => Ok(()),
            }
        }
    }
}

/// Takes a job thread's place, or None at the bound (said once in the log).
pub(crate) fn job_thread() -> Option<JobThread> {
    job_thread_in(&JOB_THREADS, &JOB_THREADS_SAID, MAX_JOB_THREADS)
}

/// How many job threads there are now.
#[cfg(test)]
pub(crate) fn job_threads_now() -> usize {
    JOB_THREADS.load(std::sync::atomic::Ordering::SeqCst)
}

/// A job thread's place for a job the line granted to prepare: counted, but never refused (the line's
/// window bounds these, and a granted job that found no place would hold its checkout for nothing).
pub(crate) fn job_thread_granted() -> JobThread {
    JOB_THREADS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    JobThread(&JOB_THREADS)
}

pub(crate) fn job_thread_in(count: &'static std::sync::atomic::AtomicUsize, said: &std::sync::atomic::AtomicBool, max: usize) -> Option<JobThread> {
    use std::sync::atomic::Ordering::SeqCst;
    if count.fetch_add(1, SeqCst) >= max {
        count.fetch_sub(1, SeqCst);
        if !said.swap(true, SeqCst) {
            eprintln!("mf ci: {max} job threads are in use: the jobs past them wait for one (a flood of runs; mf-8o9.3's sanity bound)");
        }
        return None;
    }
    Some(JobThread(count))
}

/// When each running job's box started running, after any wait for room (Alex, 2026-12-06: waiting
/// and running shown apart): (repo, run, job, RFC 3339), while the job runs; the queue page reads it.
static BOX_STARTED: Mutex<Vec<(String, u64, String, String)>> = Mutex::new(Vec::new());
thread_local! {
    /// The job this thread runs: (repo, run, job), for `box_started_now`.
    static CURRENT_JOB: std::cell::RefCell<Option<(String, u64, String)>> = const { std::cell::RefCell::new(None) };
}

/// The job this thread runs has its box running now (a spawned box fetched its job, or a local
/// process started). Once per job.
pub fn box_started_now() {
    // The run is told (mf-8o9.2): its note turns the job, and the run, to running.
    let hook = BOX_HOOK.with(|f| f.borrow().clone());
    if let Some(hook) = hook {
        hook();
    }
    CURRENT_JOB.with(|c| {
        if let Some((repo, run, job)) = c.borrow().clone() {
            let mut v = BOX_STARTED.lock().unwrap();
            if !v.iter().any(|(r, n, j, _)| r == &repo && *n == run && j == &job) {
                v.push((repo, run, job, crate::base::now()));
            }
        }
    });
}

thread_local! {
    /// Called when this thread's job's box has started running (mf-8o9.2): the run's handler for it.
    static BOX_HOOK: std::cell::RefCell<Option<BoxHook>> = const { std::cell::RefCell::new(None) };
}

/// What a run does when its job's box starts: its job, and the run with it, turn running.
pub(crate) type BoxHook = Arc<dyn Fn() + Send + Sync>;

/// Gives this thread's job the hook `box_started_now` calls.
pub(crate) fn set_box_hook(hook: Option<BoxHook>) {
    BOX_HOOK.with(|f| *f.borrow_mut() = hook);
}

/// Marks this thread's job as `job` of `repo`'s run `run`, for `box_started_now`.
pub(crate) fn set_current_job(repo: &str, run: u64, job: &str) {
    CURRENT_JOB.with(|c| *c.borrow_mut() = Some((repo.into(), run, job.into())));
}

/// Clears this thread's current job once its boxes have ended.
pub(crate) fn clear_current_job() {
    CURRENT_JOB.with(|c| *c.borrow_mut() = None);
}

/// Records that `job`'s GitHub machine has it, told by a thread that isn't the job's (mf-91te).
pub(crate) fn box_started_for(repo: &str, run: u64, job: &str) {
    let mut v = BOX_STARTED.lock().unwrap();
    if !v.iter().any(|(r, n, j, _)| r == repo && *n == run && j == job) {
        v.push((repo.into(), run, job.into(), crate::base::now()));
    }
}

/// Takes a job's live box start once its outcome is written to the note.
pub(crate) fn take_box_started(repo: &str, run: u64, job: &str) -> Option<String> {
    let mut v = BOX_STARTED.lock().unwrap();
    v.iter().position(|(r, n, j, _)| r == repo && *n == run && j == job).map(|k| v.remove(k).3)
}

/// As `box_started_now` for job `job` of `repo`'s run `run`: tests that have no CI worker.
#[cfg(test)]
pub fn box_started_for_test(repo: &str, run: u64, job: &str) {
    with_current_job(repo, run, job, box_started_now);
}

/// Runs `f` as job `job` of `repo`'s run `run`, so what it records is that job's (a test's
/// stand-in for the worker's own thread setting `CURRENT_JOB` before it executes a job).
#[cfg(test)]
pub fn with_current_job<T>(repo: &str, run: u64, job: &str, f: impl FnOnce() -> T) -> T {
    set_current_job(repo, run, job);
    let out = f();
    clear_current_job();
    out
}

/// Forgets a job's live box start once a test has read it (it lives until the run writes its
/// note; a test's run never does).
#[cfg(test)]
pub fn box_started_forget_for_test(repo: &str, run: u64, job: &str) {
    BOX_STARTED.lock().unwrap().retain(|(r, n, j, _)| r != repo || *n != run || j != job);
}

/// When a running run's first box started running, if one has.
pub fn running_since(repo: &str, run: u64) -> Option<String> {
    BOX_STARTED.lock().unwrap().iter().filter(|(r, n, _, _)| r == repo && *n == run).map(|(_, _, _, at)| at.clone()).min()
}

/// When one job's box started running, while it runs (the queue page's per-job time; the note
/// keeps it once the job has ended).
pub fn job_box_started(repo: &str, run: u64, job: &str) -> Option<String> {
    BOX_STARTED.lock().unwrap().iter().find(|(r, n, j, _)| r == repo && *n == run && j == job).map(|(_, _, _, at)| at.clone())
}

/// The most a job's $MF_OUT may hold (mf-pvx.1): over either cap, none of it is kept.
pub const OUT_MAX_BYTES: u64 = 64 << 20;
pub const OUT_MAX_FILES: usize = 1000;
pub const OUT_MAX_DIRS: usize = 10_000;
/// The most of $MF_OUT's tarball: the files' cap, with room for tar's headers.
pub const OUT_TAR_MAX: u64 = OUT_MAX_BYTES + OUT_MAX_FILES as u64 * 1024 + (1 << 20);
/// The most a box's `result` upload (fetched crates or files to publish) may be.
pub const RESULT_MAX_BYTES: u64 = 4 << 30;

/// This server's name in the spool's claims: one per process.
pub(crate) fn me() -> &'static str {
    static ME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ME.get_or_init(|| format!("{}:{}", std::process::id(), hex::encode(rand::random::<[u8; 6]>())))
}


/// Which of this forge's repos each repo's CI boxes may fetch with git (mf-zpy), and the URLs that
/// name this forge's git, which a box's git sends to the job feed instead.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GitConfig {
    /// `[ci.spawn] git_urls`, e.g. "https://home1.local:20000/git/": each ends in "/git/".
    pub urls: Vec<String>,
    /// `[ci.spawn.git_reads]`: repo -> the repos its CI may fetch (Alex, 2026-12-12: ma installs
    /// pen from mf). A repo not listed fetches none.
    pub reads: std::collections::BTreeMap<String, Vec<String>>,
}

/// What one job's boxes may fetch of this forge's git (mf-zpy): its repos, read-only.
#[derive(Debug, Clone)]
pub struct GitReads {
    pub repos_dir: std::path::PathBuf,
    pub allowed: Vec<String>,
    /// The job's own repo (its bare repo's directory), the promisor remote of its partial checkout
    /// (mf-ggmp): its box fetches the blobs it left out, by id, at `<feed>/origin`. Only the job's
    /// box has one, never its fetch box.
    pub origin: Option<std::path::PathBuf>,
}

impl GitReads {
    /// A job box's reads: `reads` (none, if its repo may fetch no other) and its own repo as the
    /// origin of its partial checkout (mf-ggmp).
    pub fn with_origin(reads: Option<GitReads>, repos_dir: &std::path::Path, repo: &std::path::Path) -> GitReads {
        let reads = reads.unwrap_or(GitReads { repos_dir: repos_dir.to_path_buf(), allowed: vec![], origin: None });
        GitReads { origin: Some(repo.to_path_buf()), ..reads }
    }
}

impl GitConfig {
    /// For a job of `repo`: what it may fetch, or None when nothing.
    pub fn for_repo(&self, repo: &str, repos_dir: &std::path::Path) -> Option<GitReads> {
        let allowed = self.reads.get(repo).filter(|v| !v.is_empty())?;
        Some(GitReads { repos_dir: repos_dir.to_path_buf(), allowed: allowed.clone(), origin: None })
    }

    /// The lines a box's run.sh starts with so its git (npm's and cargo's git dependencies too)
    /// fetches this forge's repos through the job feed: `insteadOf` each of the forge's git URLs,
    /// through GIT_CONFIG_* so no file in the box is written. Empty when the job may fetch none.
    pub fn box_lines(&self, reads: Option<&GitReads>) -> String {
        if reads.is_none() || self.urls.is_empty() {
            return String::new();
        }
        let mut s = String::from("# This forge's git, read-only, through the job feed (mf-zpy).\nn=${GIT_CONFIG_COUNT:-0}\n");
        for u in &self.urls {
            let q = format!("'{}'", u.replace('\'', r"'\''"));
            s.push_str(&format!("export \"GIT_CONFIG_KEY_$n=url.$MF_FEED/git/.insteadOf\" \"GIT_CONFIG_VALUE_$n=\"{q}; n=$((n + 1))\n"));
        }
        s.push_str("export GIT_CONFIG_COUNT=$n\n");
        s
    }
}

/// How mf reaches its gateway and where it serves the job feed.
#[derive(Debug, Clone, PartialEq)]
pub struct SpawnRunner {
    /// The box's gateway (MCP over HTTP).
    pub gateway: String,
    /// The port the job feed listens on, in mf's box.
    pub feed_port: u16,
    /// How long a job's box has, from `spawn`, to fetch its payload. Past it, the
    /// job ends as an error instead of holding its slot until its timeout (mf-o1k).
    pub start_timeout: Duration,
    /// `[ci.spawn.fetch]`: a box before each job of a profile with `fetch = true`, which
    /// downloads the crates the checkout's lockfiles name (mf-wgx.10).
    pub fetch: Option<Fetch>,
    /// `[ci.spawn] git_reads` and `git_urls` (mf-zpy): what each repo's CI boxes may fetch of this
    /// forge's git, read-only, through the job feed.
    pub git: GitConfig,
    /// `[ci.spawn] local_node`: what people call wicket's built-in node "local" (e.g. "home1"),
    /// for the waiting list's words (mf-8h24). None: "local".
    pub local_node: Option<String>,
    /// `[ci.spawn] github_boxes`: the most GitHub boxes at once (mf-200p).
    pub github_boxes: usize,
}

/// A host a fetch box may reach: at every path, or (mf-zumk) only at `paths`.
#[derive(Debug, Clone, PartialEq)]
pub struct Reach {
    pub host: String,
    pub paths: Vec<String>,
}

impl From<&str> for Reach {
    fn from(host: &str) -> Reach {
        Reach { host: host.into(), paths: vec![] }
    }
}

impl std::fmt::Display for Reach {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.host)?;
        if !self.paths.is_empty() {
            write!(f, " ({})", self.paths.join(", "))?;
        }
        Ok(())
    }
}

/// `[ci.spawn.fetch]`. Every field is required.
#[derive(Debug, Clone, PartialEq)]
pub struct Fetch {
    /// The hosts it may reach (GET and HEAD only), e.g. index.crates.io and static.crates.io,
    /// each at every path or only the ones it names.
    pub reach: Vec<Reach>,
    pub memory: String,
    pub cpus: u32,
    pub timeout: Duration,
    /// Where the image keeps a cargo registry to start from (its `cache` and `index`), so only
    /// what it lacks is downloaded. A path the image doesn't have is an empty start.
    pub seed: std::path::PathBuf,
    /// Lockfiles under these path prefixes (relative to the checkout) aren't fetched.
    pub skip: Vec<String>,
}


/// How a job in a child box ended, as mf saw it.
#[derive(Debug, Clone, PartialEq)]
pub enum Ended {
    /// The job posted its exit status.
    Exited(i32),
    /// Its box ended without posting one (out of memory, killed, its timeout):
    /// what wicket said of it.
    Box(String),
    /// Neither came before the deadline.
    TimedOut,
}

/// The child's bootstrap: `bash -c BOOT mf-ci <gateway> <port> <secret> <dir>`.
/// Links to its parent's feed, fetches and unpacks its payload into <dir>,
/// runs `<dir>/run.sh` with its output streamed back, then posts the status.
pub const BOOT: &str = r#"set -u
gw=$1 port=$2 secret=$3 dir=$4
say() { echo "mf-ci: $*" >&2; }
ask='{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"connect","arguments":{"box":"parent","port":'"$port"'}}}'
# The link to mf's job feed: tried a few times, as a node busy starting boxes can be slow to
# answer (mf-lac). 97 means the job never reached mf, which mf reports as such.
addr=
for i in 1 2 3 4 5; do
  out=$(curl -sS --max-time 150 --noproxy '*' -H 'content-type: application/json' \
        -H 'accept: application/json, text/event-stream' --data "$ask" "$gw" 2>&1) || { say "connect (try $i): $out"; sleep 5; continue; }
  addr=$(printf '%s' "$out" | grep -Eo '[A-Za-z0-9.-]+\.wicket\.internal:[0-9]+|127\.0\.0\.1:[0-9]+' | head -1)
  [ -n "$addr" ] && break
  say "connect gave no address (try $i): $out"
  sleep 5
done
[ -n "$addr" ] || exit 97
u=http://$addr/job/$secret
mkdir -p "$dir"
# Unpacked only once a fetch came whole: a payload cut short (mf's tar failing late, mf-fzj1) can
# still be a well-formed archive missing what tar couldn't read. A stream that stalls for two
# minutes is given up and asked again.
got=
for i in $(seq 60); do
  curl -sSf --noproxy '*' --speed-limit 1 --speed-time 120 -o "$dir/.payload.tar" "$u/payload" 2>/dev/null && { got=1; break; }
  sleep 1
done
[ -n "$got" ] && tar -xf "$dir/.payload.tar" -C "$dir" || { say "no payload from $u"; exit 97; }
rm -f "$dir/.payload.tar"
# A link cut under the job is made again: a wicket update re-executes wicket, and the box's link
# to mf doesn't survive it (2026-12-05: every job in flight then ran to its end, then couldn't
# send its log or status). .mf-feed prints the feed's URL from a fresh connect, for what's sent
# after the job (its log, $MF_OUT, what it publishes, its status).
cat > "$dir/.mf-feed" <<FEED
out=\$(curl -sS --max-time \${MF_FEED_TIMEOUT:-60} --noproxy '*' -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' --data '$ask' '$gw' 2>/dev/null) || exit 1
a=\$(printf '%s' "\$out" | grep -Eo '[A-Za-z0-9.-]+\.wicket\.internal:[0-9]+|127\.0\.0\.1:[0-9]+' | head -1)
[ -n "\$a" ] && echo "http://\$a/job/$secret"
FEED
relink() { u=$(bash "$dir/.mf-feed" || echo "$u"); export MF_FEED=$u; }
export MF_BOX=$dir MF_FEED=$u MF_UNITS_SH=$dir/.mf-units.sh
# When the job starts (mf-ca4n): what it wrote or read after this is what its build used.
: > "$dir/.mf-job-start"
# The job, then the box's memory high-water mark (for sizing profiles), both into the log. The
# log is kept in the box too, and streamed to mf best-effort: if the link breaks (a wicket update,
# mf-5nu), the job carries on and the rest of the log goes after it. Whatever the stream's curl did
# (a 404 from a feed that has no slot for the job yet, as in a restart before adoption, mf-p6n), the
# pipe is drained after it: left unread, tee died of SIGPIPE and the job's status read 141.
joblog="$dir/.mf-job.log"
# gVisor exposes no cgroup memory peak, so a sampler keeps the highest MemTotal - MemAvailable
# /proc/meminfo shows (every 2 s) as a fallback.
peakf="$dir/.mf-peak"
echo 0 > "$peakf"
# ...and the sum and count of its samples, for the mean a later run of the job reserves (mf-a0a).
meanf="$dir/.mf-mean"
echo "0 0" > "$meanf"
# Each file is replaced whole (a temp file, then mv), never emptied and rewritten: the sampler is
# killed when the job ends, and a kill between the two left an empty file the report read as no
# sample at all (mf-u1lw). The first sample is at once, not 2 s in, and one more is taken after the
# sampler is stopped, so a job shorter than a loaded node's first sample still has one.
mem_now() {
  awk '/^MemTotal:/ {t=$2} /^MemAvailable:/ {a=$2} END {if (t && a) print int((t - a) / 1024)}' /proc/meminfo 2>/dev/null
}
sample() {
  local m ms mc
  m=$(mem_now)
  [ -n "$m" ] || return 0
  if [ "$m" -gt "$(cat "$peakf" 2>/dev/null || echo 0)" ]; then echo "$m" > "$peakf.t" && mv -f "$peakf.t" "$peakf"; fi
  read -r ms mc < "$meanf" 2>/dev/null || { ms=0 mc=0; }
  echo "$((ms + m)) $((mc + 1))" > "$meanf.t" && mv -f "$meanf.t" "$meanf"
}
( while :; do sample; sleep 2; done ) &
sampler=$!
# mf stops a job whose run is already decided (mf-b5a: a merge queue run stops at its first
# failure). While the job runs the box asks every 10 s; 410 means stop: the job's own process group
# ends (never anything else of the box's), and mf records the job as stopped, not failed. The
# watchdog ends with the job: one left behind once killed every process of a CI box whose port
# another server took (2026-12-13). A link cut under it (mf restarted, wicket updated) is made
# again: on the old one it never heard a restarted mf's 410, and the job ran to its end beside
# its rerun (mf-k6rk, 2026-12-21: run 8021's box after mf's 09:37 restart).
# Bounded, from the last 200: a feed that answers 404 for this box (mf has no record of it: a
# restart queued its run again) for gone_max seconds, or nothing mf-like for lost_max, ends the job
# as a 410 does; a blip shorter than that only links again. ($dir/.mf-watch may set them, and
# watch_every, the seconds between asks: tests, mf-q8p8.)
jobpid="$dir/.mf-job.pid"
gone_max=300 lost_max=1800 watch_every=10
[ -r "$dir/.mf-watch" ] && . "$dir/.mf-watch"
( gone=0 lost=0
  while sleep "$watch_every" && [ -s "$jobpid" ]; do
    a=$(curl -s -o /dev/null -w '%{http_code}' --max-time 5 --noproxy '*' "$u/alive" 2>/dev/null)
    case "$a" in
      200) gone=0 lost=0; continue ;;
      410) why="its run had already failed" ;;
      404) gone=$((gone + watch_every)) lost=$((lost + watch_every)); relink
           [ "$gone" -ge "$gone_max" ] || continue
           why="mf has had no record of it for ${gone}s (a restarted mf queued its run again)" ;;
      *) gone=0 lost=$((lost + watch_every)); relink
         [ "$lost" -ge "$lost_max" ] || continue
         why="no answer from mf for ${lost}s" ;;
    esac
    j=$(cat "$jobpid" 2>/dev/null) && [ -n "$j" ] || exit 0
    say "mf stopped this job: $why"
    kill -TERM -- "-$j" 2>/dev/null; sleep 5; kill -KILL -- "-$j" 2>/dev/null; exit 0
  done ) &
watchdog=$!
# Its warm directories' mount check (mf-bjog), sent to mf before the job starts and before any of
# its log: mf keeps the first report and takes none once log bytes have come, so nothing the job
# prints or sends changes what it records. Into the log as well, first.
w=
if [ -r "$dir/.mf-warm-probe" ]; then
  w=$(bash "$dir/.mf-warm-probe" 2>/dev/null)
  # Before the job, never after: mf takes the report only ahead of any log byte, so the job's own
  # commands can't send one (mf-0on6). A loaded node or feed made three 5 s tries all time out and the
  # job's note lost its warm reading, so it tries over about a minute, with a growing wait.
  for i in 1 2 3 4 5 6 7 8 9 10; do
    curl -sSf --max-time 5 --noproxy '*' -H 'Expect:' --data-binary "$w" "$u/warm" >/dev/null 2>&1 && break
    sleep "$i"
    relink
  done
fi
{
  [ -z "$w" ] || printf '%s\n' "$w"
  setsid bash "$dir/run.sh" &
  echo $! > "$jobpid"
  wait $!
  c=$?
  : > "$jobpid"
  kill "$sampler" "$watchdog" 2>/dev/null
  # The last sample is kept here, never written to the sampler's files: so nothing waits for the
  # sampler to be gone (a wait of up to a second, after the job and before its status, counted in
  # its timeout: mf-8clm), and a dying sampler's late write can't overwrite it. Its files are whole
  # whenever they are read (mf-u1lw), and the report adds this sample to them.
  last=$(mem_now)
  # A warm directory that publishes drops what a later build can't use first (mf-ca4n), into the log.
  [ -r "$dir/.mf-warm-prune" ] && ( . "$dir/.mf-warm-prune" ) 2>&1
  said=
  for f in /sys/fs/cgroup/memory.peak /sys/fs/cgroup/memory/memory.max_usage_in_bytes; do
    if [ -r "$f" ]; then echo "mf-ci: peak memory $(( $(cat "$f") / 1048576 )) MiB ($f)"; said=1; break; fi
  done
  peak=$(cat "$peakf" 2>/dev/null); [ -n "$peak" ] || peak=0
  [ -z "$last" ] || [ "$last" -le "$peak" ] || peak=$last
  [ -n "$said" ] || [ "$peak" = 0 ] || echo "mf-ci: peak memory $peak MiB (sampled from /proc/meminfo every 2 s)"
  read -r ms mc < "$meanf" 2>/dev/null || { ms=0 mc=0; }
  [ -z "$last" ] || { ms=$((ms + last)) mc=$((mc + 1)); }
  # Always, and last: mf reads only the log's last line of this kind, so a job can't set its own.
  if [ "${mc:-0}" -gt 0 ]; then echo "mf-ci: mean memory $((ms / mc)) MiB (over $mc samples)"; else echo "mf-ci: mean memory unknown (no sample)"; fi
  exit "$c"
} 2>&1 | tee "$joblog" | { curl -sSf --noproxy '*' -H 'Expect:' -T - "$u/log" >/dev/null || say "log stream broke; the rest of the log goes after the job"; cat >/dev/null; }
code=${PIPESTATUS[0]}
# What mf hasn't got of the log: tried for a while if the link is down.
for i in $(seq 30); do
  have=$(curl -sSf --noproxy '*' "$u/logsize" 2>/dev/null) || { sleep 2; relink; continue; }
  total=$(wc -c < "$joblog")
  [ "$have" -lt "$total" ] || break
  tail -c +"$((have + 1))" "$joblog" | curl -sSf --noproxy '*' -H 'Expect:' -T - "$u/log" >/dev/null || { sleep 2; relink; }
done
rm -f "$joblog" "$peakf" "$meanf" "$peakf.t" "$meanf.t"
# The job's build output stays on the node's disk with the run's files: ~5 GB
# a Rust job. Drop it, passed or failed, before saying the job ended (the box
# may be stopped then). The checkout stays. A cache directory is one with a
# CACHEDIR.TAG, as cargo's target/ has.
rm -rf "$dir/.cargo" "$dir/.tmp"
find "$dir" -name CACHEDIR.TAG -type f 2>/dev/null | while read -r t; do rm -rf "${t%/*}"; done
# The status, which is the one thing mf can't work out for itself: a few more tries, a second or
# so apart at first, each post bounded by --max-time, because mf stops waiting for a status 5 s
# after the box's end (mf-j9m): a refused post, an answer that never comes or a link cut under it
# (mf-5nu) must not lose it.
for i in $(seq 6); do
  curl -sSf --max-time 5 --noproxy '*' --data "$code" "$u/exit" >/dev/null && break
  sleep "$i"
  relink
done
exit "$code"
"#;

thread_local! {
    // The stop flag of the run this thread's job belongs to (mf-b5a): set once a merge queue run
    // has failed, so its boxes stop and its jobs still waiting for room don't start.
    static RUN_STOP: std::cell::RefCell<Option<Arc<std::sync::atomic::AtomicBool>>> = const { std::cell::RefCell::new(None) };
}

/// What a job its run stopped says (mf-b5a); ci records such a job as stopped, not failed.
pub const STOPPED: &str = "stopped: its merge queue run had already failed";

/// Gives this thread's job its run's stop flag, or none (mf-b5a).
pub fn set_run_stop(stop: Option<Arc<std::sync::atomic::AtomicBool>>) {
    RUN_STOP.with(|s| *s.borrow_mut() = stop);
}

fn run_stop() -> Option<Arc<std::sync::atomic::AtomicBool>> {
    RUN_STOP.with(|s| s.borrow().clone())
}

pub(crate) fn run_stopped() -> bool {
    run_stop().is_some_and(|s| s.load(std::sync::atomic::Ordering::SeqCst))
}

/// One upload destination of a slot (a fetch box's result, or a job's $MF_OUT), with the one
/// upload that may write bytes to it at a time. Each upload has a temporary file of its own; a
/// newer upload replaces an older one (the old temporary's bytes are dropped at once, and the old
/// handler sees it is no longer current before writing anything more). Once an upload is taken,
/// later ones don't change the file and still get an ok.
struct UploadSlot {
    dest: std::path::PathBuf,
    state: Mutex<UploadSlotState>,
}

#[derive(Default)]
struct UploadSlotState {
    next_id: u64,
    active: Option<ActiveUpload>,
    accepted: bool,
    /// Its attempt is over: an upload that starts now is none of the job's (mf-9sp4).
    closed: bool,
}

struct ActiveUpload {
    id: u64,
    part: std::path::PathBuf,
    file: File,
}

fn upload_slot(dest: std::path::PathBuf) -> Arc<UploadSlot> {
    Arc::new(UploadSlot { dest, state: Mutex::new(UploadSlotState { next_id: 0, active: None, accepted: false, closed: false }) })
}

enum UploadError {
    TooBig,
    Replaced,
    Io(std::io::Error),
    Rename(std::io::Error),
}

impl UploadSlot {
    fn part_path(&self, id: u64) -> std::path::PathBuf {
        let name = self.dest.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "upload".into());
        self.dest.with_file_name(format!("{name}.part.{}.{id}", std::process::id()))
    }
}

/// Takes one upload into `target`: at most `cap` bytes are written, to a temporary of this
/// upload's own; a newer upload replaces an older one, whose bytes go at once. On a complete
/// upload the temporary is renamed into place and the slot is accepted: no later upload changes
/// it, and one arriving after a lost answer reads its body out and is answered ok.
fn take_upload(target: &UploadSlot, cap: u64, req: &mut crate::http::Request) -> std::result::Result<(), UploadError> {
    let mut st = target.state.lock().unwrap();
    if st.accepted || st.closed {
        drop(st);
        let _ = std::io::copy(req.as_reader(), &mut std::io::sink());
        return Ok(());
    }
    let id = st.next_id;
    st.next_id += 1;
    let part = target.part_path(id);
    let file = std::fs::OpenOptions::new().write(true).create_new(true).open(&part).map_err(UploadError::Io)?;
    if let Some(old) = st.active.take() {
        let _ = old.file.set_len(0);
        drop(old.file);
        remove_file_best_effort(&old.part);
    }
    st.active = Some(ActiveUpload { id, part: part.clone(), file });
    drop(st);
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = match std::io::Read::read(req.as_reader(), &mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                let mut st = target.state.lock().unwrap();
                if st.active.as_ref().is_some_and(|a| a.id == id) {
                    let a = st.active.take().unwrap();
                    drop(a.file);
                    remove_file_best_effort(&a.part);
                }
                drop(st);
                remove_file_best_effort(&part);
                return Err(UploadError::Io(e));
            }
        };
        let mut st = target.state.lock().unwrap();
        // Its attempt ended before any of it came: none of it is taken.
        if total == 0 && st.closed {
            st.active = None;
            drop(st);
            remove_file_best_effort(&part);
            return Ok(());
        }
        if !st.active.as_ref().is_some_and(|a| a.id == id) {
            drop(st);
            remove_file_best_effort(&part);
            return Err(UploadError::Replaced);
        }
        // Noted before anything can cut it off: a part of an upload is removed, and its attempt
        // is still one mf took bytes of (mf-9sp4). Unnoted, the part stays to say so.
        if total == 0
            && let Err(e) = std::fs::write(target.dest.with_extension("taken"), b"")
        {
            return Err(UploadError::Io(e));
        }
        if total.saturating_add(n as u64) > cap {
            let a = st.active.take().unwrap();
            drop(a.file);
            remove_file_best_effort(&a.part);
            drop(st);
            return Err(UploadError::TooBig);
        }
        if let Some(a) = st.active.as_mut()
            && let Err(e) = a.file.write_all(&buf[..n])
        {
            let a = st.active.take().unwrap();
            drop(a.file);
            remove_file_best_effort(&a.part);
            drop(st);
            remove_file_best_effort(&part);
            return Err(UploadError::Io(e));
        }
        total += n as u64;
    }
    let mut st = target.state.lock().unwrap();
    if !st.active.as_ref().is_some_and(|a| a.id == id) {
        drop(st);
        remove_file_best_effort(&part);
        return Err(UploadError::Replaced);
    }
    let a = st.active.take().unwrap();
    drop(a.file);
    match std::fs::rename(&a.part, &target.dest) {
        Ok(()) => {
            st.accepted = true;
            Ok(())
        }
        Err(e) => {
            remove_file_best_effort(&a.part);
            Err(UploadError::Rename(e))
        }
    }
}

fn upload_response(target: &UploadSlot, cap: u64, req: &mut crate::http::Request, out: bool) -> crate::http::Response {
    match take_upload(target, cap, req) {
        Ok(()) => {
            if out {
                remove_file_best_effort(&target.dest.with_extension("toobig"));
            }
            crate::http::Response::from_string("ok\n")
        }
        Err(UploadError::TooBig) => {
            // For a publish upload too: mf took some of it, so it isn't run again (mf-9sp4).
            if let Err(e) = File::create(target.dest.with_extension("toobig")) {
                eprintln!("mf ci: marking {} too big: {e}", target.dest.display());
            }
            if out {
                crate::http::Response::from_string("too big\n").with_status_code(413)
            } else {
                crate::http::Response::from_string(format!("the upload is larger than the {} mf takes\n", limit_text(cap))).with_status_code(413)
            }
        }
        Err(UploadError::Replaced) => crate::http::Response::from_string("a newer upload replaced this one\n").with_status_code(409),
        Err(UploadError::Io(e)) => crate::http::Response::from_string(format!("{e}\n")).with_status_code(500),
        Err(UploadError::Rename(e)) => crate::http::Response::from_string(format!("{e}\n")).with_status_code(500),
    }
}

/// The current job, as the feed knows it.
struct Slot {
    /// Which spawn of its box the feed answers (mf-hg1.3): a spawn whose answer named no run, and
    /// that wicket then didn't list, is asked again under the next generation, and a late box of an
    /// earlier one is refused everything (its payload first), so one job never runs in two boxes.
    generation: u32,
    /// The secret its current box was given, if not the slot's key (a later generation's): random,
    /// never derived from an earlier one, which a late box of that generation knows.
    current: Option<String>,
    /// The random id in its current box's name (mf-hg1.3): nothing of a secret is in a name, which
    /// wicket's records, logs and consoles show.
    name_id: String,
    /// The job's payload, streamed: a checkout can be large, and mf's box small.
    payload: Arc<Payload>,
    log: Arc<Mutex<File>>,
    /// Its attempt is over: what its box still streams is no part of the job's log (mf-9sp4).
    /// Set and read under the log's lock.
    over: Arc<std::sync::atomic::AtomicBool>,
    exit: Option<i32>,
    /// Whether its box has asked for its payload yet.
    fetched: bool,
    /// Where a box's `result` upload goes (a fetch box's crates), if it may send one.
    result: Option<Arc<UploadSlot>>,
    /// Where a box's `out` upload (its $MF_OUT, mf-pvx.1) goes, if it may send one.
    out: Option<Arc<UploadSlot>>,
    /// Who takes its box's `progress` reports, if it may send them.
    progress: Option<Progress>,
    /// The node its box ran on (mf-30k): spawn's answer, else the box's run_finished; None when
    /// this wicket names neither (an older one).
    node: Option<String>,
    /// How many log bytes the box has sent (`logsize`), so a box whose stream broke sends the rest.
    received: Arc<std::sync::atomic::AtomicU64>,
    /// Its run's stop flag (mf-b5a): set, its box's `alive` is answered 410 and the box stops.
    stop: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// What its box may fetch of this forge's git (mf-zpy).
    git: Option<Arc<GitReads>>,
    /// Its fetches under way (mf-ggmp), the slot's alone: one that outlives the slot finds
    /// it gone and is stopped.
    origin_fetches: Arc<OriginFetches>,
    /// What mf knows of its warm directories (mf-bjog): asked for, kept, and its bootstrap's probe.
    warm: WarmState,
}

/// A job box's warm directories as mf records them (mf-bjog), never as its job's log says: the
/// paths it asked for and those wicket kept (spawn's answer; a refused one is retried without),
/// and the mount check its bootstrap posts once, before the job's own commands start.
#[derive(Debug, Default, Clone)]
pub(crate) struct WarmState {
    asked: Vec<String>,
    kept: Vec<String>,
    report: Option<String>,
    /// The kept directories that publish, as mf asked for them: (path, key). What mf records of a
    /// published base is filed under these, never under what a log says (mf-sa6t).
    publishing: Vec<(String, String)>,
    /// Seconds from spawn to the box's payload fetch, as mf measured them; None for an adopted box.
    start_s: Option<f64>,
}

/// The most of a warm report the feed keeps: a line per directory.
const WARM_REPORT_MAX: u64 = 64 << 10;

impl WarmState {
    /// Each directory asked for, "hit" (a mounted base with files) or "cold" (refused, not mounted,
    /// empty or absent); a kept one the report doesn't name is left out (unknown). Then the job's
    /// reading: "hit" when all known are, "cold" when none is, else "partial"; None when nothing is
    /// known (no warm directory, or no report came).
    #[cfg(test)]
    pub(crate) fn for_test(asked: &[&str], kept: &[&str], report: Option<&str>) -> WarmState {
        WarmState { asked: asked.iter().map(|p| p.to_string()).collect(), kept: kept.iter().map(|p| p.to_string()).collect(), report: report.map(str::to_string), ..Default::default() }
    }

    /// The same, with what a spawn's publishing directories and start time are (tests of mf-sa6t).
    #[cfg(test)]
    pub(crate) fn for_test_start(kept: &[&str], report: Option<&str>, start_s: Option<f64>) -> WarmState {
        WarmState { start_s, ..WarmState::for_test(kept, kept, report) }
    }

    /// The bases the box started with and how long its start took, for a copy-speed sample: the
    /// KiB of every kept directory mf's own report says was mounted, summed (wicket copies each),
    /// and the seconds from spawn to payload fetch. None without both.
    pub(crate) fn start_copy(&self) -> Option<(f64, u64)> {
        let (secs, report) = (self.start_s?, self.report.as_deref()?);
        let kib = self.kept.iter().filter_map(|p| {
            let said = report.lines().find_map(|l| l.strip_prefix(format!("microforge: warm: {p} at job start: ").as_str()))?;
            said.strip_prefix("mounted=yes, ")?.split(", ").nth(1)?.strip_suffix(" KiB")?.parse::<u64>().ok()
        });
        Some((secs, kib.fold(0u64, |a, k| a.saturating_add(k))))
    }

    pub(crate) fn verdict(&self) -> (Option<&'static str>, Vec<(String, &'static str)>) {
        let mut dirs = vec![];
        for path in &self.asked {
            if !self.kept.contains(path) {
                dirs.push((path.clone(), "cold"));
                continue;
            }
            let prefix = format!("microforge: warm: {path} at job start: ");
            let Some(said) = self.report.as_deref().and_then(|r| r.lines().find_map(|l| l.strip_prefix(prefix.as_str()))) else { continue };
            let files = said.split(", ").nth(1).and_then(|n| n.strip_suffix(" file(s)")).and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
            dirs.push((path.clone(), if said.starts_with("mounted=yes") && files > 0 { "hit" } else { "cold" }));
        }
        let hits = dirs.iter().filter(|(_, d)| *d == "hit").count();
        let whole = match (dirs.len(), hits) {
            (0, _) => None,
            (n, h) if h == n => Some("hit"),
            (_, 0) => Some("cold"),
            _ => Some("partial"),
        };
        (whole, dirs)
    }
}

/// A job box's git fetches through the feed under way (mf-ggmp).
#[derive(Debug, Default)]
pub(crate) struct OriginFetches {
    running: std::sync::atomic::AtomicUsize,
}

/// How many fetches one job's box may have at once, its origin's and git_reads' together
/// (mf-ggmp, mf-odon): git's lazy fetch asks for one object batch at a time, so two leave room for a
/// second git process. Another waits (mf-c5x0).
pub(crate) const ORIGIN_FETCHES_MAX: usize = 2;

/// How long one origin fetch may run (mf-ggmp) before its git is killed: each packs what one lazy
/// fetch asks for, seconds at most; a want of the whole repo with no filter isn't one.
const ORIGIN_FETCH_TIME: Duration = Duration::from_secs(300);

/// How long a box's git fetch waits for one of the clone gate's places before a 503 (mf-odon):
/// two holders' ORIGIN_FETCH_TIME, since a job fails if its fetch does.
const FEED_FETCH_WAIT: Duration = Duration::from_secs(2 * 300);

/// What bounds the feed's own git (mf-odon): the gate it shares with mf's git HTTP, and how long
/// a fetch waits there.
#[derive(Clone)]
pub(crate) struct FetchGate {
    gate: Arc<crate::clone_gate::CloneGate>,
    wait: Duration,
}

impl Default for FetchGate {
    fn default() -> FetchGate {
        FetchGate { gate: Arc::new(crate::clone_gate::CloneGate::new()), wait: FEED_FETCH_WAIT }
    }
}

/// mf serve's clone gate, for the process's feed to take when it starts.
static SERVE_GATE: OnceLock<Arc<crate::clone_gate::CloneGate>> = OnceLock::new();

/// Has the process's feed take its places from `gate`, mf's git HTTP's: one bound (mf-odon). Said
/// before anything starts the feed.
pub(crate) fn share_gate(gate: &Arc<crate::clone_gate::CloneGate>) {
    if SERVE_GATE.set(gate.clone()).is_err() {
        eprintln!("mf ci: the job feed's clone gate was set twice; the first stands");
    }
}

/// What one fetch through the feed's git is held to: the shared bound, and its box's slot.
struct FeedFetch {
    gate: FetchGate,
    /// The job slot's, whose going ends the fetch; None for the reviewer's, which has no slot.
    slot: Option<std::sync::Weak<OriginFetches>>,
}

impl FeedFetch {
    fn live(&self) -> bool {
        self.slot.as_ref().is_none_or(|s| s.strong_count() > 0)
    }

    /// Waits until `deadline` for one of its box's own places; None past it, or once the box's
    /// slot is gone.
    fn own_place(&self, deadline: Instant) -> Option<OriginFetch> {
        loop {
            let place = OriginFetch::take(&self.slot.as_ref()?.upgrade()?);
            if place.is_some() || Instant::now() >= deadline {
                return place;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// One fetch's place among its box's own (mf-ggmp): given back when its git ends.
struct OriginFetch {
    slot: std::sync::Weak<OriginFetches>,
}

impl OriginFetch {
    /// A place among the slot's ORIGIN_FETCHES_MAX, or None when they are all taken.
    fn take(f: &Arc<OriginFetches>) -> Option<OriginFetch> {
        use std::sync::atomic::Ordering::SeqCst;
        if f.running.fetch_add(1, SeqCst) >= ORIGIN_FETCHES_MAX {
            f.running.fetch_sub(1, SeqCst);
            return None;
        }
        Some(OriginFetch { slot: Arc::downgrade(f) })
    }

    /// Whether its slot is still in the feed (its job's box hasn't ended).
    #[cfg(test)]
    fn live(&self) -> bool {
        self.slot.strong_count() > 0
    }
}

impl Drop for OriginFetch {
    fn drop(&mut self) {
        if let Some(f) = self.slot.upgrade() {
            f.running.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// What a spawned box is a job of (mf-vgm): the record a restarted mf finds it by. Set by the
/// job's own thread, so a box a test starts by hand records nothing.
#[derive(Debug, Clone)]
pub struct BoxJob {
    pub root: std::path::PathBuf,
    pub repo: String,
    pub git_ref: String,
    pub sha: String,
    pub run: u64,
    pub attempt: Option<u32>,
    pub job: String,
    /// None for the job's first box. A later one is the job's one retry: it says the node whose time
    /// limit the first reached (mf-9sp4), or nothing for any other cause.
    pub retry_of: Option<String>,
}

thread_local! {
    static BOX_JOB: std::cell::RefCell<Option<BoxJob>> = const { std::cell::RefCell::new(None) };
}

/// Takes a box's progress report (mf-91te): Err for one that isn't of its job.
pub(crate) type Progress = Arc<dyn Fn(&[u8]) -> std::result::Result<(), String> + Send + Sync>;

/// The most of one progress report mf reads.
pub(crate) const PROGRESS_MAX: u64 = 64 << 10;

thread_local! {
    static PROGRESS: std::cell::RefCell<Option<Progress>> = const { std::cell::RefCell::new(None) };
}

/// Runs `f` with the boxes it starts allowed to report progress, to `to`: the GitHub box's alone.
pub(crate) fn with_progress<T>(to: Progress, f: impl FnOnce() -> T) -> T {
    // Cleared however `f` ends: a later box on this thread must not report to this job.
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            PROGRESS.with(|p| *p.borrow_mut() = None);
        }
    }
    PROGRESS.with(|p| *p.borrow_mut() = Some(to));
    let _clear = Clear;
    f()
}

/// Runs `f` with a spawned box's record saying whose job it is.
#[allow(clippy::too_many_arguments)]
pub fn with_box_job<T>(root: &Path, repo: &str, git_ref: &str, sha: &str, run: u64, attempt: u32, job: &str, f: impl FnOnce() -> T) -> T {
    BOX_JOB.with(|c| *c.borrow_mut() = Some(BoxJob { root: root.to_path_buf(), repo: repo.into(), git_ref: git_ref.into(), sha: sha.into(), run, attempt: Some(attempt), job: job.into(), retry_of: None }));
    let out = f();
    BOX_JOB.with(|c| *c.borrow_mut() = None);
    out
}

/// A spawned box, as `run_bounded` records it.
#[derive(Clone)]
struct BoxRecord {
    job: BoxJob,
    job_box: bool,
    boxdir: std::path::PathBuf,
    log: std::path::PathBuf,
    timeout: Duration,
    result: Option<std::path::PathBuf>,
    out: Option<std::path::PathBuf>,
    /// Secrets this attempt recorded, so its end forgets every one (mf-hg1.3 review).
    recorded: Arc<Mutex<Vec<String>>>,
}

impl BoxRecord {
    fn mark_recorded(&self, secret: &str) {
        let mut r = self.recorded.lock().unwrap();
        if !r.iter().any(|s| s == secret) {
            r.push(secret.to_string());
        }
    }

    fn row(&self, secret: &str, run_id: &str, name: Option<&str>, started: i64, fetched: bool) -> crate::store::SpawnBox {
        crate::store::SpawnBox {
            secret: secret.into(),
            worker: me().to_string(),
            run_id: run_id.into(),
            name: name.map(str::to_string),
            fetched,
            repo: self.job.repo.clone(),
            git_ref: self.job.git_ref.clone(),
            sha: self.job.sha.clone(),
            run: self.job.run as i64,
            job: self.job.job.clone(),
            log: self.log.display().to_string(),
            timeout_s: self.timeout.as_secs() as i64,
            started,
            dir: self.boxdir.display().to_string(),
            // Where box.tar was: none is written now (mf-fzj1), and an adopting mf streams `dir`. An
            // older mf (a rollback) adopting a box that hasn't fetched finds no file: the box exits
            // 97 (never started, an infrastructure end) and its job runs again.
            tarball: Some(self.boxdir.with_extension("tar").display().to_string()),
            result: self.result.as_ref().map(|p| p.display().to_string()),
            out: self.out.as_ref().map(|p| p.display().to_string()),
            job_box: self.job_box,
            node: None,
            retry_of: self.job.retry_of.clone(),
        }
    }

    /// Records the row at the spawn's answer, before its box is watched (mf-hg1.3 review): even
    /// while wicket named no run (`run_id` is `''`), under the secret the box itself knows, with
    /// whether it had already fetched (checked under the feed's slot lock, which a fetch also holds
    /// while marking the row fetched). So a restart finds it and adopts it by name.
    fn spawned(&self, feed: &Feed, secret: &str, run_id: &str, name: Option<&str>, started: i64) {
        self.mark_recorded(secret);
        let db = Arc::new(BoxDb::new(self.job.root.clone()));
        let _exit = db.exit.lock().unwrap();
        // A box can fetch or post an exit before its spawn answer. Register its store and take
        // that early state in the same slot turn. A later exit waits for this attempt's insert,
        // without holding the slot map locked during SQLite I/O.
        let (fetched_before, node, exit) = {
            let slots = feed.slots.lock().unwrap();
            feed.roots.lock().unwrap().insert(secret.to_string(), db.clone());
            find(&slots, secret).map(|s| (s.fetched, s.node.clone(), s.exit)).unwrap_or_default()
        };
        let Ok(c) = crate::store::open(&self.job.root) else { return };
        let mut b = self.row(secret, run_id, name, started, fetched_before);
        b.node = node;
        if let Err(e) = crate::store::spawn_box_add_with_exit(&c, &b, exit.filter(|_| self.job_box)) {
            eprintln!("mf ci: recording the box of run {} {}: {e:#}", b.run, b.job);
            return;
        }
        // A fetch concurrent with the insert may have missed the row; check once more.
        if !fetched_before {
            let fetched = {
                let slots = feed.slots.lock().unwrap();
                slots.iter().any(|(k, v)| same(v.current.as_deref().unwrap_or(k), secret) && v.fetched)
            };
            if fetched
                && let Err(e) = crate::store::spawn_box_fetched(&c, secret)
            {
                eprintln!("mf ci: marking box {secret} fetched in {}: {e:#}", self.job.root.display());
            }
        }
    }

    /// Records a run learned later (a queued spawn's answer, wicket's children): updates the row
    /// made at spawn, or makes it if an older mf/ test has none (mf-hg1.3 review).
    fn learned(&self, secret: &str, run_id: &str, name: Option<&str>, started: i64, fetched: bool) {
        self.mark_recorded(secret);
        let Ok(c) = crate::store::open(&self.job.root) else { return };
        match crate::store::spawn_box_set_run(&c, secret, run_id) {
            Ok(0) => {
                let b = self.row(secret, run_id, name, started, fetched);
                if let Err(e) = crate::store::spawn_box_add(&c, &b) {
                    eprintln!("mf ci: recording the box of run {} {}: {e:#}", b.run, b.job);
                }
            }
            Ok(_) => {}
            Err(e) => eprintln!("mf ci: recording the run of the box of run {} {}: {e:#}", self.job.run, self.job.job),
        }
    }

    fn ended(&self, secret: &str) {
        if let Ok(c) = crate::store::open(&self.job.root)
            && let Err(e) = crate::store::spawn_box_remove(&c, secret) {
                eprintln!("mf ci: forgetting the box of run {} {}: {e:#}", self.job.run, self.job.job);
            }
    }

    /// Forgets every box record this attempt made, including one learned later by its queued spawn
    /// or by wicket's children (mf-hg1.3 review).
    fn ended_recorded(&self) {
        let secrets: Vec<String> = std::mem::take(&mut *self.recorded.lock().unwrap());
        for secret in secrets {
            self.ended(&secret);
        }
    }
}

/// One current spawn attempt's store and the turn for writing its exit. No other box waits on
/// this turn, and the slot map is not held while it opens or writes the database.
struct BoxDb {
    root: std::path::PathBuf,
    exit: Mutex<()>,
}

impl BoxDb {
    fn new(root: std::path::PathBuf) -> Self {
        Self { root, exit: Mutex::new(()) }
    }
}

type BoxStores = Mutex<HashMap<String, Arc<BoxDb>>>;

/// The job feed: every job running now, by its secret (mf runs several at once).
pub struct Feed {
    pub port: u16,
    slots: Arc<Mutex<HashMap<String, Slot>>>,
    /// A store per recorded box secret, for writing its payload claim and exit to that row.
    roots: Arc<BoxStores>,
    /// Root for the separately authenticated, read-only reviewer feed, when installed.
    reviewer_root: Arc<Mutex<Option<crate::config::Root>>>,
    /// The bound on the git this feed runs (mf-odon).
    gate: Arc<Mutex<FetchGate>>,
    /// Whether wicket lets this box's children connect to the feed's port yet.
    offered: std::sync::atomic::AtomicBool,
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

impl Feed {
    /// Listens on every interface of the box: a link arrives at the box's own
    /// address, not at its loopback.
    pub fn start(port: u16) -> Result<Feed> {
        Self::start_with_caps(port, RESULT_MAX_BYTES, OUT_TAR_MAX)
    }

    /// A feed whose upload caps are small, for tests only: no setting or branch can change them.
    fn start_with_caps(port: u16, result_max: u64, out_max: u64) -> Result<Feed> {
        let slots: Arc<Mutex<HashMap<String, Slot>>> = Arc::new(Mutex::new(HashMap::new()));
        let roots: Arc<BoxStores> = Default::default();
        let reviewer_root = Arc::new(Mutex::new(None));
        let gate: Arc<Mutex<FetchGate>> = Default::default();
        let (s, r, reviewer, g) = (slots.clone(), roots.clone(), reviewer_root.clone(), gate.clone());
        // A job's log can go quiet for a long while (a long build): its stream may stall that
        // long, where mf's own API allows minutes.
        let t = crate::http::Timeouts { header: Duration::from_secs(30), io: Duration::from_secs(3600), max_conns: 256, anon_per_ip: crate::http::ANON_PER_IP };
        let server = crate::http::serve(&format!("0.0.0.0:{port}"), None, t, Arc::new(move |req| serve(&s, &r, &reviewer, &g, result_max, out_max, req))).map_err(|e| anyhow::anyhow!("job feed on port {port}: {e:#}"))?;
        let port = server.addr.port();
        Ok(Feed { port, slots, roots, reviewer_root, gate, offered: std::sync::atomic::AtomicBool::new(false) })
    }

    #[cfg(test)]
    pub(crate) fn test_with_result_cap(port: u16, cap: u64) -> Result<Feed> {
        Self::start_with_caps(port, cap, OUT_TAR_MAX)
    }

    #[cfg(test)]
    pub(crate) fn test_with_caps(port: u16, result_max: u64, out_max: u64) -> Result<Feed> {
        Self::start_with_caps(port, result_max, out_max)
    }

    /// The process's feed, started on first use.
    pub fn shared(port: u16) -> Result<&'static Feed> {
        static FEED: OnceLock<std::result::Result<Feed, String>> = OnceLock::new();
        let f = FEED.get_or_init(|| {
            let feed = Feed::start(port).map_err(|e| format!("{e:#}"))?;
            if let Some(gate) = SERVE_GATE.get() {
                feed.gate.lock().unwrap().gate = gate.clone();
            }
            Ok(feed)
        });
        match f {
            Ok(f) if f.port == port || port == 0 => Ok(f),
            Ok(f) => bail!("the job feed is on port {}, not {port}: restart mf after changing feed_port", f.port),
            Err(e) => bail!("{e}"),
        }
    }

    /// Install the separate reviewer feed; secrets remain in request headers, never in URLs.
    #[allow(dead_code)] // Installed by the reviewer runtime once enabled.
    pub(crate) fn enable_reviewer(&self, root: &crate::config::Root) {
        *self.reviewer_root.lock().unwrap() = Some(root.clone());
    }

    /// Offers the feed's port to this box's children (wicket's `expose` with
    /// `to: "children"`): a child may then connect to that port, and only that
    /// one. Asked once; a refusal fails the job with wicket's answer, and the
    /// next job asks again.
    pub fn offer_to_children(&self, gateway: &str) -> Result<()> {
        use std::sync::atomic::Ordering;
        if self.offered.load(Ordering::SeqCst) {
            return Ok(());
        }
        call(gateway, "expose", json!({ "port": self.port, "to": "children" }), Duration::from_secs(30))
            .context("offering the job feed's port to child boxes (wicket's expose, to: children)")?;
        self.offered.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn exit(&self, secret: &str) -> Option<i32> {
        self.slots.lock().unwrap().get(secret).and_then(|s| s.exit)
    }

    fn fetched(&self, secret: &str) -> bool {
        self.slots.lock().unwrap().get(secret).is_some_and(|s| s.fetched)
    }

    /// Its slot's current box (mf-hg1.3): the secret it is given, and the id in its name. A slot
    /// that is gone gives the key and a fresh id.
    fn current_box(&self, secret: &str) -> (String, String) {
        match self.slots.lock().unwrap().get(secret) {
            Some(s) => (s.current.clone().unwrap_or_else(|| secret.to_string()), s.name_id.clone()),
            None => (secret.to_string(), name_id()),
        }
    }

    /// Moves its slot to the next generation, if its box hasn't fetched its payload (mf-hg1.3): an
    /// earlier spawn's box, should it turn up late, is refused from now on. False if it had
    /// fetched (it runs the job) or the slot is gone.
    fn revoke_unfetched(&self, secret: &str) -> bool {
        match self.slots.lock().unwrap().get_mut(secret) {
            Some(s) if !s.fetched => {
                s.generation += 1;
                s.current = Some(self::secret());
                s.name_id = name_id();
                true
            }
            _ => false,
        }
    }

    /// The node a box's spawn answer named: every spawn of a job's box (a no-room retry included)
    /// starts its record afresh, so the node kept is the one its last box ran on.
    fn set_node(&self, secret: &str, node: Option<String>) {
        if let Some(s) = self.slots.lock().unwrap().get_mut(secret) {
            s.node = node;
        }
    }

    /// Notes the node a box's end named, if spawn's answer hadn't (an older wicket's answer may
    /// name none: mf-30k).
    fn note_node(&self, secret: &str, node: Option<String>) {
        let Some(node) = node else { return };
        if let Some(s) = self.slots.lock().unwrap().get_mut(secret) {
            s.node.get_or_insert(node);
        }
    }

    fn node(&self, secret: &str) -> Option<String> {
        self.slots.lock().unwrap().get(secret).and_then(|s| s.node.clone())
    }

    /// The warm directories a job box's spawn asked for and those wicket kept (mf-bjog). A spawn
    /// that is refused starts no box, so there is nothing to lose when a retry sets them again; but
    /// the box of a spawn that succeeded runs while mf is still reading spawn's answer: on a loaded
    /// node its bootstrap can post its warm report (and fetch its payload, which times its start)
    /// before this is called, and those are kept, not replaced (mf-bqti: the job's warm reading was
    /// lost, "unknown", whenever the answer reached mf after the report).
    fn set_warm(&self, secret: &str, asked: &[Warm], kept: &[Warm]) {
        if let Some(s) = self.slots.lock().unwrap().get_mut(secret) {
            s.warm = WarmState {
                asked: asked.iter().map(|w| w.path.clone()).collect(),
                kept: kept.iter().map(|w| w.path.clone()).collect(),
                report: s.warm.report.take(),
                publishing: kept.iter().filter(|w| w.publish).map(|w| (w.path.clone(), w.key.clone())).collect(),
                start_s: s.warm.start_s,
            };
        }
    }

    /// Notes how long the box's start took (spawn to payload fetch), once.
    fn set_start(&self, secret: &str, secs: f64) {
        if let Some(s) = self.slots.lock().unwrap().get_mut(secret) {
            s.warm.start_s.get_or_insert(secs);
        }
    }

    fn warm(&self, secret: &str) -> WarmState {
        self.slots.lock().unwrap().get(secret).map(|s| s.warm.clone()).unwrap_or_default()
    }

    /// Stops a box a restarted mf cannot adopt (mf-6ti): keeps its secret in the feed with `alive`
    /// answering 410, so the box's watchdog ends its job (mf-b5a). The slot stays until the box
    /// posts its exit or `survive_parent`'s hour passes, so a late poll still hears it.
    pub(crate) fn stop_unadopted(&self, secret: &str, tarball: Option<std::path::PathBuf>, log: &Path, result: Option<std::path::PathBuf>, out: Option<std::path::PathBuf>) {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .or_else(|_| std::fs::OpenOptions::new().write(true).open("/dev/null"))
            .expect("opening the stopped box's log or /dev/null");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let slots = self.slots.clone();
        let key = secret.to_string();
        slots.lock().unwrap().insert(
            key.clone(),
            Slot { generation: 0, current: None, name_id: name_id(),
                payload: Arc::new(Payload::File(tarball.unwrap_or_default())),
                log: Arc::new(Mutex::new(log)),
                over: Default::default(),
                exit: None,
                fetched: false,
                result: result.map(upload_slot),
                out: out.map(upload_slot),
                node: None,
                received: Default::default(),
                stop: Some(stop),
                git: None,
                origin_fetches: Default::default(),
                warm: Default::default(),
                progress: None,
            },
        );
        // A real box has survive_parent's hour. A test's is shorter, but long enough that a loaded
        // machine's recovery still finds the slot answering 410 when the test asks (2 s wasn't:
        // a_resumed_run_starts_its_waiting_job_as_a_new_box_and_stops_an_unadopted_one, CI run 6010).
        let ttl = if cfg!(test) { Duration::from_secs(30) } else { Duration::from_secs(3600) };
        std::thread::spawn(move || {
            let deadline = Instant::now() + ttl;
            loop {
                let keep = {
                    let g = slots.lock().unwrap();
                    match g.get(&key) {
                        None => return,
                        Some(s) => s.exit.is_none() && Instant::now() < deadline,
                    }
                };
                if !keep {
                    slots.lock().unwrap().remove(&key);
                    return;
                }
                std::thread::sleep(Duration::from_millis(if cfg!(test) { 20 } else { 1000 }));
            }
        });
    }

    /// (tests only) A slot with just a result destination, for an upload test.
    #[cfg(test)]
    pub(crate) fn test_add_result_slot(&self, secret: &str, dir: &Path, result: std::path::PathBuf) -> Result<()> {
        let log = Arc::new(Mutex::new(File::create(dir.join(format!("{secret}.log")))?));
        self.slots.lock().unwrap().insert(
            secret.into(),
            Slot { generation: 0, current: None, name_id: name_id(), payload: Arc::new(Payload::File(dir.join("p"))), log, over: Default::default(), exit: None, fetched: false, result: Some(upload_slot(result)), out: None, node: None, received: Default::default(), stop: None, git: None, origin_fetches: Default::default(), warm: Default::default(), progress: None },
        );
        Ok(())
    }

    /// (tests only) Its next log stream is answered 404, as by a feed that has no slot for the job
    /// yet (a restart before adoption, mf-p6n); the rest of what it serves is as before.
    #[cfg(test)]
    pub(crate) fn refuse_next_log_stream(&self) {
        REFUSE_LOG.lock().unwrap().push(Arc::as_ptr(&self.slots) as usize);
    }

    /// A test's stand-in for a restart dropping this process's in-memory feed: its port stays (a
    /// restarted mf listens on the same one), but the slot goes.
    #[cfg(test)]
    pub(crate) fn drop_slot(&self, secret: &str) {
        self.slots.lock().unwrap().remove(secret);
    }
}

/// (tests only) The feeds, by their slots' address, whose next log stream is refused.
#[cfg(test)]
static REFUSE_LOG: Mutex<Vec<usize>> = Mutex::new(Vec::new());

fn find<'a>(slots: &'a HashMap<String, Slot>, secret: &str) -> Option<&'a Slot> {
    // Compared in constant time, each against the one asked for.
    slots.iter().find(|(k, v)| same(v.current.as_deref().unwrap_or(k), secret)).map(|(_, v)| v)
}

/// The key of the slot whose current box is `secret`'s (find's, for a change to the slot).
fn find_key(slots: &HashMap<String, Slot>, secret: &str) -> Option<String> {
    slots.iter().find(|(k, v)| same(v.current.as_deref().unwrap_or(k), secret)).map(|(k, _)| k.clone())
}

/// Sends a feed answer; the box may already have closed its connection.
fn respond_best_effort(req: crate::http::Request, resp: crate::http::Response) {
    // best effort because the box may have closed the connection before reading the answer.
    if let Err(e) = req.respond(resp) {
        eprintln!("mf ci: answering a box's feed request: {e}");
    }
}

/// A byte count in the units a person reads, as the result upload's refusal says it.
fn limit_text(bytes: u64) -> String {
    for (unit, size) in [("GiB", 1u64 << 30), ("MiB", 1 << 20), ("KiB", 1 << 10)] {
        if bytes >= size && bytes.is_multiple_of(size) {
            return format!("{} {unit}", bytes / size);
        }
    }
    format!("{bytes} bytes")
}

/// Removes a scratch or marker file; a leftover one is harmless.
fn remove_file_best_effort(path: &Path) {
    // best effort because a leftover scratch or marker file does not change the result.
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("mf ci: removing {}: {e}", path.display());
    }
}

/// Appends to a box's log; a failed write must not stop the box or its wait.
fn append_log_best_effort(f: &mut File, text: &str) {
    // best effort because a box log write failing must not stop the job or its bookkeeping.
    if let Err(e) = f.write_all(text.as_bytes()) {
        eprintln!("mf ci: writing to a box's log: {e}");
    }
}

/// Appends mf's own `line` to a job's log: a record of its own even if the interrupted box left a
/// partial line.
pub fn append_line(log: &Path, line: &str) {
    use std::io::{Read, Seek, SeekFrom};
    let result = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new().create(true).read(true).append(true).open(log)?;
        if f.metadata()?.len() != 0 {
            f.seek(SeekFrom::End(-1))?;
            let mut last = [0u8; 1];
            f.read_exact(&mut last)?;
            if last[0] != b'\n' { f.write_all(b"\n")?; }
        }
        f.write_all(line.as_bytes())
    })();
    // Best effort: a missing retry notice must not stop the job.
    if let Err(e) = result { eprintln!("mf ci: writing to {}: {e}", log.display()); }
}

/// (tests only) Runs once after a payload request claimed its slot, before it is served: a test
/// holds it to revoke the slot in the gap the claim closes.
#[cfg(test)]
type PayloadClaimedHook = Box<dyn FnOnce() + Send>;
#[cfg(test)]
static PAYLOAD_CLAIMED_HOOK: Mutex<Vec<(usize, PayloadClaimedHook)>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn set_payload_claimed_hook(feed: &Feed, f: PayloadClaimedHook) {
    let id = feed.slots.as_ref() as *const Mutex<HashMap<String, Slot>> as usize;
    let mut hooks = PAYLOAD_CLAIMED_HOOK.lock().unwrap();
    hooks.retain(|(k, _)| *k != id);
    hooks.push((id, f));
}

#[cfg(test)]
fn take_payload_claimed_hook(slots: &Mutex<HashMap<String, Slot>>) -> Option<Box<dyn FnOnce() + Send>> {
    let id = slots as *const Mutex<HashMap<String, Slot>> as usize;
    let mut hooks = PAYLOAD_CLAIMED_HOOK.lock().unwrap();
    let i = hooks.iter().position(|(k, _)| *k == id)?;
    Some(hooks.remove(i).1)
}

/// A reviewer's one repo, authenticated independently from CI and with no secret in its URL.
fn serve_reviewer(root: &Mutex<Option<crate::config::Root>>, gate: FetchGate, repo: &str, rest: &str, query: &str, req: crate::http::Request) {
    let root = root.lock().unwrap().clone();
    let secret = req.header("Authorization").and_then(|h| h.strip_prefix("Bearer "));
    let name = repo.strip_suffix(".git");
    let decision = match (root.as_ref(), secret, name) {
        (Some(root), Some(secret), Some(name)) if root.repo_path(name).is_ok() => {
            crate::auto_review::reviewer_feed_access(root, secret, name)
        }
        _ => Ok(crate::auto_review::FeedAccess::Denied),
    };
    match decision {
        Ok(crate::auto_review::FeedAccess::Ready) => {
            let root = root.unwrap();
            let git = GitReads { repos_dir: root.repos_dir(), allowed: vec![name.unwrap().to_owned()], origin: None };
            serve_git(Some(&git), repo, rest, query, FeedFetch { gate, slot: None }, req);
        }
        Ok(crate::auto_review::FeedAccess::Retry) => respond_best_effort(req, crate::http::Response::from_string("reviewer starting; retry\n").with_status_code(503)),
        Ok(crate::auto_review::FeedAccess::Denied) => respond_best_effort(req, crate::http::Response::from_string("not found\n").with_status_code(404)),
        Err(_) => respond_best_effort(req, crate::http::Response::from_string("reviewer feed unavailable\n").with_status_code(503)),
    }
}

/// Git's fetch of one of this forge's repos for a box (mf-zpy): only the repos its job may read,
/// and only a fetch (`info/refs` for git-upload-pack, and git-upload-pack), through `git
/// http-backend` with receive-pack off. Anything else is refused.
fn serve_git(git: Option<&GitReads>, repo: &str, rest: &str, query: &str, fetch: FeedFetch, req: crate::http::Request) {
    let refuse = |req: crate::http::Request, code: u16, why: &str| {
        respond_best_effort(req, crate::http::Response::from_string(format!("{why}\n")).with_status_code(code));
    };
    let Some(git) = git.filter(|g| !g.allowed.is_empty()) else {
        return refuse(req, 403, "this job may fetch none of this forge's repos ([ci.spawn.git_reads])");
    };
    let Some(name) = repo.strip_suffix(".git") else {
        return refuse(req, 404, "git URLs look like git/<repo>.git");
    };
    if !git.allowed.iter().any(|a| a == name) {
        return refuse(req, 403, &format!("this job may not fetch {name} ([ci.spawn.git_reads])"));
    }
    if !is_fetch(&req, rest, query) {
        return refuse(req, 403, "read-only: git fetch only");
    }
    if !git.repos_dir.join(repo).is_dir() {
        return refuse(req, 404, "no such repo");
    }
    // An archived repository is only its readers' (mf-lmtk), whatever the config lists.
    if let Err(e) = crate::archived_repo::refuse_write_at(&git.repos_dir.join(repo)) {
        eprintln!("mf ci: a job's fetch of {name}: {e:#}");
        return refuse(req, 403, &format!("this job may not fetch {name}"));
    }
    http_backend(&git.repos_dir, repo, rest, query, &[("http.receivepack", "false")], fetch, req);
}

/// Whether a request to git's smart HTTP is a fetch: `info/refs` for git-upload-pack, or git-upload-pack.
fn is_fetch(req: &crate::http::Request, rest: &str, query: &str) -> bool {
    let post = *req.method() == crate::http::Method::Post;
    (!post && rest == "info/refs" && query.split('&').any(|q| q == "service=git-upload-pack")) || (post && rest == "git-upload-pack")
}

/// The job's own repo, the promisor remote of its partial checkout (mf-ggmp): only a fetch, and
/// with no ref advertised (`hideRefs`), so the box asks for objects by id (allowAnySHA1InWant) and
/// gets the blobs its checkout left out, as `git show <old>:<file>` or `git diff main` need them.
/// allowAnySHA1InWant serves any object of the repo by id, including ones no branch reaches (only
/// refs/mf/* or refs/notes/* do, or nothing until a gc): more than the whole clone held. That is
/// no more than mf's own git HTTP gives every reader of the repo: protocol v2's upload-pack (git's
/// default, which http-backend speaks when asked) serves any object by id whatever
/// allow*SHA1InWant says, and a job's code comes from someone who may read the repo. The setting
/// is for a v0 client. It lives as the slot does: a secret no longer in the feed is answered 404,
/// and a fetch still running when its slot goes is killed.
fn serve_origin(git: Option<&GitReads>, fetch: FeedFetch, rest: &str, query: &str, req: crate::http::Request) {
    let refuse = |req: crate::http::Request, code: u16, why: &str| {
        respond_best_effort(req, crate::http::Response::from_string(format!("{why}\n")).with_status_code(code));
    };
    let Some(repo) = git.and_then(|g| g.origin.as_deref()) else {
        return refuse(req, 403, "this box's checkout has no origin to fetch from");
    };
    if !is_fetch(&req, rest, query) {
        return refuse(req, 403, "read-only: git fetch only");
    }
    let (Some(dir), Some(name)) = (repo.parent(), repo.file_name().and_then(|n| n.to_str())) else {
        return refuse(req, 404, "no such repo");
    };
    if !repo.is_dir() {
        return refuse(req, 404, "no such repo");
    }
    let config = [
        ("http.receivepack", "false"),
        ("uploadpack.allowFilter", "true"),
        ("uploadpack.allowAnySHA1InWant", "true"),
        ("uploadpack.hideRefs", "refs"),
        ("uploadpack.hideRefs", "HEAD"),
    ];
    http_backend(dir, name, rest, query, &config, fetch, req);
}

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

/// Kills `child`'s process group (it leads one: process_group(0)) and reaps it.
fn kill_group(child: &mut std::process::Child) {
    // SAFETY: kill(2) with a negative pid signals that process group; no memory is shared.
    if unsafe { kill(-(child.id() as i32), 9) } != 0 {
        eprintln!("mf ci: killing a box's git fetch processes: {}", std::io::Error::last_os_error());
    }
    if let Err(e) = child.wait() {
        eprintln!("mf ci: waiting for a killed git fetch: {e}");
    }
}

/// A fetch from `<dir>/<repo>` through `git http-backend`, with `config` as git's for it and
/// mf's memory settings. A POST (the one that packs) first waits, for a box's fetch, for one
/// of its box's own places, then for one of the clone gate's. Its git is killed past ORIGIN_FETCH_TIME or once its box's slot is gone.
fn http_backend(dir: &std::path::Path, repo: &str, rest: &str, query: &str, config: &[(&str, &str)], fetch: FeedFetch, mut req: crate::http::Request) {
    use std::io::{BufRead, Read as _};
    let refuse = |req: crate::http::Request, code: u16, why: &str| {
        respond_best_effort(req, crate::http::Response::from_string(format!("{why}\n")).with_status_code(code));
    };
    // A fetch's request is its wants and haves: small. Read whole, under a cap.
    const MAX: u64 = 64 << 20;
    let mut body = Vec::new();
    if req.as_reader().take(MAX + 1).read_to_end(&mut body).is_err() || body.len() as u64 > MAX {
        return refuse(req, 400, "the request body was cut off or too large");
    }
    // Waited for with the request read and no lock held, and no longer than the box's slot lasts.
    // The box's own place comes first: a fetch queued behind its box's others holds none of the
    // gate's.
    let turn = if *req.method() == crate::http::Method::Post {
        let deadline = Instant::now() + fetch.gate.wait;
        let own = fetch.own_place(deadline);
        let turn = (fetch.slot.is_none() || own.is_some())
            .then(|| fetch.gate.gate.acquire_while(crate::clone_gate::Side::Feed, deadline.saturating_duration_since(Instant::now()), || fetch.live()))
            .flatten();
        if !fetch.live() {
            return refuse(req, 404, "this job's box has ended");
        }
        let Some(turn) = turn else {
            respond_best_effort(req, crate::http::Response::from_string("mf is busy: too many git fetches at once; try again shortly\n").with_status_code(503).with_header("Retry-After", "5"));
            return;
        };
        Some((turn, own))
    } else {
        None
    };
    let hdr = |n: &str| req.header(n).map(str::to_string);
    let mut cmd = std::process::Command::new("git");
    cmd.arg("http-backend")
        .env_clear()
        .env(
            "PATH",
            match std::env::var("PATH") {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("mf ci: reading PATH for git http-backend: {e}; using an empty PATH");
                    String::new()
                }
            },
        )
        .env("GIT_PROJECT_ROOT", dir)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("PATH_INFO", format!("/{repo}/{rest}"))
        .env("QUERY_STRING", query)
        .env("REQUEST_METHOD", req.method().as_str())
        .env("CONTENT_LENGTH", body.len().to_string())
        .env("GIT_CONFIG_COUNT", (config.len() + crate::server::PACK_SETTINGS.len()).to_string());
    for (i, (k, v)) in config.iter().chain(&crate::server::PACK_SETTINGS).enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), k).env(format!("GIT_CONFIG_VALUE_{i}"), v);
    }
    if let Some(v) = hdr("Content-Type") {
        cmd.env("CONTENT_TYPE", v);
    }
    if let Some(v) = hdr("Content-Encoding") {
        cmd.env("HTTP_CONTENT_ENCODING", v);
    }
    if let Some(v) = hdr("Git-Protocol") {
        cmd.env("GIT_PROTOCOL", v);
    }
    // Only what holds a place is watched: info/refs is a list of refs, and done.
    let watched = turn.is_some();
    if watched {
        // Its own process group: git http-backend starts upload-pack, which starts pack-objects,
        // and killing only the first would leave them packing (mf-ggmp review).
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    }
    let mut child = match cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn() {
        Ok(c) => c,
        Err(e) => return refuse(req, 500, &format!("git http-backend: {e}")),
    };
    let mut stdin = child.stdin.take().unwrap();
    std::thread::spawn(move || {
        if let Err(e) = stdin.write_all(&body) {
            eprintln!("mf ci: writing a git fetch's request body to git http-backend: {e}");
        }
    });
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    // CGI: headers, a blank line, then the body.
    let (mut code, mut headers) = (200u16, vec![]);
    loop {
        let mut line = String::new();
        match out.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                if watched {
                    kill_group(&mut child);
                }
                return refuse(req, 500, &format!("reading git http-backend's headers: {e}"));
            }
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("Status") {
                code = match v.split_whitespace().next().map(str::parse::<u16>) {
                    Some(Ok(c)) => c,
                    Some(Err(e)) => {
                        eprintln!("mf ci: git http-backend gave an unreadable Status line {v:?}: {e}");
                        500
                    }
                    None => 500,
                };
            } else {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
    }
    std::thread::spawn(move || {
        if !watched {
            if let Err(e) = child.wait() {
                eprintln!("mf ci: waiting for git http-backend: {e}");
            }
            return;
        }
        let began = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if began.elapsed() > ORIGIN_FETCH_TIME || !fetch.live() => {
                    let why = if fetch.live() { "ran past its time" } else { "outlived its job's box" };
                    eprintln!("mf ci: a box's git fetch {why}: its git http-backend is killed");
                    kill_group(&mut child);
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(200)),
                Err(e) => {
                    eprintln!("mf ci: waiting for git http-backend: {e}");
                    break;
                }
            }
        }
        drop(turn);
    });
    respond_best_effort(req, crate::http::Response::new(code, headers, Box::new(out), None));
}

fn serve(slots: &Mutex<HashMap<String, Slot>>, roots: &BoxStores, reviewer_root: &Mutex<Option<crate::config::Root>>, gate: &Mutex<FetchGate>, result_max: u64, out_max: u64, mut req: crate::http::Request) {
    let url = req.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let not_found = || crate::http::Response::from_string("not found\n").with_status_code(404);
    // Reviewer credentials are independent of CI slots and never appear in the request path.
    if let ["reviewer", "git", repo, rest @ ..] = parts.as_slice() {
        let gate = gate.lock().unwrap().clone();
        return serve_reviewer(reviewer_root, gate, repo, &rest.join("/"), query, req);
    }
    // This forge's git, read-only (mf-zpy): /job/<secret>/git/<repo>.git/...
    if let ["job", secret, "git", repo, rest @ ..] = parts.as_slice() {
        let found = find(&slots.lock().unwrap(), secret).map(|s| (s.git.clone(), Arc::downgrade(&s.origin_fetches)));
        match found {
            None => {
                respond_best_effort(req, not_found());
            }
            Some((git, slot)) => {
                let fetch = FeedFetch { gate: gate.lock().unwrap().clone(), slot: Some(slot) };
                serve_git(git.as_deref(), repo, &rest.join("/"), query, fetch, req)
            }
        }
        return;
    }
    // The job's own repo, for its partial checkout's missing blobs (mf-ggmp): /job/<secret>/origin/...
    if let ["job", secret, "origin", rest @ ..] = parts.as_slice() {
        // Nothing here holds the slot's OriginFetches: the slot's going is what ends a fetch,
        // waiting or running.
        let found = find(&slots.lock().unwrap(), secret).map(|s| (s.git.clone(), Arc::downgrade(&s.origin_fetches)));
        match found {
            None => respond_best_effort(req, not_found()),
            Some((git, slot)) => {
                let fetch = FeedFetch { gate: gate.lock().unwrap().clone(), slot: Some(slot) };
                serve_origin(git.as_deref(), fetch, &rest.join("/"), query, req)
            }
        }
        return;
    }
    let (secret, what) = match parts.as_slice() {
        ["job", s, w] => (s.to_string(), w.to_string()),
        _ => {
            respond_best_effort(req, not_found());
            return;
        }
    };
    // Looking the secret up and claiming the payload are one step (mf-hg1.3 review): a
    // revocation between them let an old box fetch the job beside the new box. A claim that loses
    // to a revocation finds the secret no longer current and is refused with 404.
    let claimed;
    let mut mark_fetched = None;
    let found = {
        let mut g = slots.lock().unwrap();
        let Some(key) = find_key(&g, &secret) else {
            drop(g);
            respond_best_effort(req, not_found());
            return;
        };
        let s = g.get_mut(&key).unwrap();
        claimed = what == "payload";
        if claimed {
            s.fetched = true;
            // Its row is marked fetched before the payload is answered, with the root noted here
            // and the database write done after the slot lock is let go (mf-hg1.3 review): a
            // spawn adding its row under the lock sees `fetched = true` and writes 1, and a row
            // already there is updated to 1 here. Either way a restart never sees 0 for a box
            // that has the job.
            mark_fetched = roots.lock().unwrap().get(&secret).cloned();
        }
        Some((s.payload.clone(), s.log.clone(), s.result.clone(), s.received.clone(), s.out.clone(), s.stop.clone(), s.over.clone(), s.progress.clone()))
    };
    let Some((payload, log, result, received, out, stop, over, progress)) = found else {
        respond_best_effort(req, not_found());
        return;
    };
    if claimed {
        if let Some(db) = mark_fetched
            && let Ok(c) = crate::store::open(&db.root)
            && let Err(e) = crate::store::spawn_box_fetched(&c, &secret)
        {
            eprintln!("mf ci: marking box {secret} fetched in {}: {e:#}", db.root.display());
        }
        feed_event();
        #[cfg(test)]
        if what == "payload"
            && let Some(f) = take_payload_claimed_hook(slots)
        {
            f();
        }
    }
    // (tests only) A feed that answers a log stream as one with no slot for the job does (mf-p6n).
    #[cfg(test)]
    if what == "log" {
        let mut g = REFUSE_LOG.lock().unwrap();
        if let Some(i) = g.iter().position(|&p| p == slots as *const _ as usize) {
            g.remove(i);
            drop(g);
            respond_best_effort(req, not_found());
            return;
        }
    }
    match what.as_str() {
        "payload" => match payload.open(&log) {
            Ok(r) => respond_best_effort(req, r),
            Err(e) => {
                eprintln!("mf ci: a box's payload: {e:#}");
                append_log_best_effort(&mut log.lock().unwrap(), format!("microforge: sending the job's payload: {e:#}\n").as_str());
                respond_best_effort(req, not_found());
            }
        },
        "log" => {
            let mut buf = [0u8; 16 * 1024];
            let r = req.as_reader();
            loop {
                match std::io::Read::read(r, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut f = log.lock().unwrap();
                        if over.load(std::sync::atomic::Ordering::SeqCst) {
                            break;
                        }
                        if let Err(e) = f.write_all(&buf[..n]) {
                            eprintln!("mf ci: writing a box's log: {e}");
                        }
                        if let Err(e) = f.flush() {
                            eprintln!("mf ci: flushing a box's log: {e}");
                        }
                        received.fetch_add(n as u64, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }
            respond_best_effort(req, crate::http::Response::from_string("ok\n"));
        }
        // How much of its log the box has sent: after a broken stream it sends the rest.
        // Whether its run still wants it (mf-b5a): 410 once a merge queue run has failed.
        "alive" => {
            let stopped = stop.is_some_and(|s| s.load(std::sync::atomic::Ordering::SeqCst));
            respond_best_effort(req, if stopped { crate::http::Response::from_string("its run is decided\n").with_status_code(410) } else { crate::http::Response::from_string("ok\n") });
        }
        "logsize" => {
            respond_best_effort(req, crate::http::Response::from_string(received.load(std::sync::atomic::Ordering::SeqCst).to_string()));
        }
        // A job's $MF_OUT, as a tarball (mf-pvx.1). Past the cap (with room for tar's headers)
        // none of it is kept, and a `.toobig` beside it says so.
        "out" => {
            let Some(dest) = out else {
                respond_best_effort(req, not_found());
                return;
            };
            let resp = upload_response(&dest, out_max, &mut req, true);
            respond_best_effort(req, resp);
        }
        "result" => {
            let Some(dest) = result else {
                respond_best_effort(req, not_found());
                return;
            };
            let resp = upload_response(&dest, result_max, &mut req, false);
            respond_best_effort(req, resp);
        }
        // The GitHub box's facts of its run, as they change (mf-91te).
        "progress" => {
            let Some(to) = progress else {
                respond_best_effort(req, not_found());
                return;
            };
            let mut body = Vec::new();
            let read = std::io::Read::read_to_end(&mut std::io::Read::take(req.as_reader(), PROGRESS_MAX + 1), &mut body);
            let (status, said) = match read {
                Err(_) => (400, "unreadable\n"),
                Ok(_) if body.len() as u64 > PROGRESS_MAX => (413, "too big\n"),
                Ok(_) => {
                    // A body held back past the job's end is dropped: `close_slot` sets `over`
                    // under this lock, so nothing is taken after it.
                    let _log = log.lock().unwrap();
                    if over.load(std::sync::atomic::Ordering::SeqCst) {
                        (404, "over\n")
                    } else if let Err(e) = to(&body) {
                        eprintln!("mf ci: a GitHub box's progress: {e}");
                        (409, "refused\n")
                    } else {
                        (200, "ok\n")
                    }
                }
            };
            respond_best_effort(req, crate::http::Response::from_string(said).with_status_code(status));
        }
        // Its bootstrap's warm probe (mf-bjog), posted before the job's own commands start and
        // before any of its log: only the first is kept, and none once log bytes have come, so
        // nothing the job sends changes it (409 then).
        "warm" => {
            let mut body = String::new();
            if let Err(e) = std::io::Read::read_to_string(&mut std::io::Read::take(req.as_reader(), WARM_REPORT_MAX), &mut body) {
                eprintln!("mf ci: reading a box's warm report: {e}");
            }
            let mut g = slots.lock().unwrap();
            let key = find_key(&g, &secret);
            let taken = match key.and_then(|k| g.get_mut(&k)) {
                Some(s) if s.warm.report.is_none() && s.received.load(std::sync::atomic::Ordering::SeqCst) == 0 => {
                    s.warm.report = Some(body);
                    true
                }
                _ => false,
            };
            drop(g);
            respond_best_effort(req, if taken { crate::http::Response::from_string("ok\n") } else { crate::http::Response::from_string("already reported\n").with_status_code(409) });
        }
        "exit" => {
            let mut body = String::new();
            if let Err(e) = std::io::Read::read_to_string(req.as_reader(), &mut body) {
                eprintln!("mf ci: reading a box's exit report: {e}");
            }
            let code = match body.trim().parse::<i32>() {
                Ok(c) => Some(c),
                Err(e) => {
                    if !body.trim().is_empty() {
                        eprintln!("mf ci: unreadable exit code {:?}: {e}", body.trim());
                    }
                    None
                }
            };
            match keep_feed_exit(slots, roots, &secret, code) {
                Ok(true) => {
                    feed_event();
                    respond_best_effort(req, crate::http::Response::from_string("ok\n"));
                }
                Ok(false) => respond_best_effort(req, not_found()),
                Err(e) => {
                    eprintln!("mf ci: keeping a box's posted exit: {e:#}");
                    respond_best_effort(req, crate::http::Response::from_string("exit not kept\n").with_status_code(503));
                }
            }
        }
        _ => {
            respond_best_effort(req, not_found());
        }
    }
}

/// Accept the first exit from the current slot generation. Store it before waking the watcher
/// or acknowledging the post, except while the spawn answer (and therefore its row) is pending.
fn keep_feed_exit(slots: &Mutex<HashMap<String, Slot>>, roots: &BoxStores, secret: &str, code: Option<i32>) -> Result<bool> {
    let db = {
        let mut g = slots.lock().unwrap();
        let Some(slot) = find_key(&g, secret).and_then(|k| g.get_mut(&k)) else { return Ok(false) };
        if let Some(db) = roots.lock().unwrap().get(secret).cloned() {
            db
        } else {
            // The spawn recorder takes this slot's exit when it inserts the attempt.
            slot.exit = slot.exit.or(code);
            return Ok(true);
        }
    };
    let Some(exit) = code else { return Ok(true) };
    let _exit = db.exit.lock().unwrap();
    let node = {
        let g = slots.lock().unwrap();
        let Some(slot) = find(&g, secret) else { return Ok(false) };
        if slot.exit.is_some() {
            return Ok(true);
        }
        slot.node.clone()
    };
    crate::store::spawn_box_end(&crate::store::open(&db.root)?, secret, exit, node.as_deref(), true, None)?;
    let mut g = slots.lock().unwrap();
    let Some(slot) = find_key(&g, secret).and_then(|k| g.get_mut(&k)) else { return Ok(false) };
    slot.exit = Some(exit);
    Ok(true)
}

/// One tools/call on the gateway: the text of its answer, or an error with it.
/// A spawn that fails says so as a type (mf-pg06.7): its box never started, the infrastructure's.
pub fn call(gateway: &str, tool: &str, args: Value, timeout: Duration) -> Result<String> {
    let never = |e: anyhow::Error| if tool == "spawn" { infra_end(crate::ci_causes::NEVER_STARTED, format!("{e:#}")) } else { e };
    let r = rpc(gateway, tool, "tools/call", json!({ "name": tool, "arguments": args }), timeout).map_err(never)?;
    let said: String = r["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n");
    if r["isError"].as_bool() == Some(true) {
        return Err(never(anyhow::anyhow!("gateway {tool}: {said}")));
    }
    Ok(said)
}

/// The names of the tools the gateway offers this box (tools/list), for saying what it has when
/// it doesn't know one mf calls (mf-eanc).
pub fn tools(gateway: &str, timeout: Duration) -> Result<Vec<String>> {
    let r = rpc(gateway, "tools/list", "tools/list", json!({}), timeout)?;
    Ok(r["tools"].as_array().into_iter().flatten().filter_map(|t| t["name"].as_str().map(str::to_string)).collect())
}

/// Whether a gateway call failed because the gateway has no such tool: not something asking
/// again mends (mf-eanc: wicket answered `unknown tool children` at every restart).
pub fn unknown_tool(e: &anyhow::Error) -> bool {
    format!("{e:#}").to_ascii_lowercase().contains("unknown tool")
}

/// One JSON-RPC request to the gateway: its `result`. `tool` names it in errors.
fn rpc(gateway: &str, tool: &str, method: &str, params: Value, timeout: Duration) -> Result<Value> {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let agent = ureq::AgentBuilder::new().timeout(timeout).try_proxy_from_env(false).build();
    let resp = agent
        .post(gateway)
        .set("content-type", "application/json")
        .set("accept", "application/json, text/event-stream")
        .send_string(&body.to_string());
    let text = match resp {
        Ok(r) => r.into_string()?,
        Err(ureq::Error::Status(code, r)) => {
            let body = r.into_string().unwrap_or_else(|e| format!("(reading the error body: {e})"));
            bail!("gateway {tool}: HTTP {code}: {body}")
        }
        Err(e) => return Err(e).with_context(|| format!("gateway {tool} ({gateway})")),
    };
    // A JSON answer, or a server-sent event stream whose last data line is it.
    let json_text = if text.trim_start().starts_with('{') {
        text.clone()
    } else {
        text.lines().filter_map(|l| l.strip_prefix("data:")).next_back().map(|s| s.trim().to_string()).unwrap_or_default()
    };
    let v: Value = serde_json::from_str(&json_text).with_context(|| format!("gateway {tool}: not JSON: {text}"))?;
    if let Some(e) = v.get("error") {
        bail!("gateway {tool}: {e}");
    }
    Ok(v["result"].clone())
}

/// Children's ends, by every run id their message names, until their job reads them. Bounded
/// (mf-ni4): a run id in a message that no job claims must not keep its message forever, and
/// when full only the oldest unclaimed entry goes, never the live ones.
struct EndedMap {
    entries: HashMap<String, (String, u64)>,
    next: u64,
}
static ENDED: Mutex<Option<EndedMap>> = Mutex::new(None);
const ENDED_MAX: usize = 4096;

fn insert_ended(ended: &mut EndedMap, id: String, m: &str) {
    if ended.entries.len() >= ENDED_MAX
        && !ended.entries.contains_key(&id)
        && let Some(old) = ended.entries.iter().min_by_key(|(_, (_, seq))| *seq).map(|(k, _)| k.clone())
    {
        ended.entries.remove(&old);
    }
    let seq = ended.next;
    ended.next = ended.next.wrapping_add(1);
    ended.entries.insert(id, (m.to_string(), seq));
}

/// The run a wicket `run_finished` names: `from.run` on today's wicket, or the top-level `run`
/// (mf's own via-children entries have it there). Never `body.run`: the sender writes the body.
fn message_run_ids(v: &Value) -> Vec<String> {
    let mut ids = vec![];
    for id in [v.get("from").and_then(|f| f.get("run")), v.get("run")].into_iter().flatten().filter_map(Value::as_str) {
        if id.starts_with("run_") && id.len() > 4 && !ids.iter().any(|x| x == id) {
            ids.push(id.to_string());
        }
    }
    ids
}

/// Wicket's own `run_finished`, and nothing else: a JSON object whose top-level `kind` is
/// exactly `run_finished`. A peer's message says `message`, a report `report`, whatever its body
/// holds. Only this decides that a message is an end (mf-hg1.1 review round 4).
fn run_finished(m: &str) -> Option<Value> {
    let v: Value = serde_json::from_str(m).ok()?;
    (v.get("kind").and_then(Value::as_str) == Some("run_finished")).then_some(v)
}

/// Whether an `await_message` answer is a message at all (not wicket saying there is none): a
/// JSON object with a message id or kind. Used only to log what is not its end.
fn is_message(m: &str) -> bool {
    serde_json::from_str::<Value>(m).ok().is_some_and(|v| v.get("message_id").is_some() || v.get("kind").is_some())
}

pub(crate) fn file_ended(m: &str) {
    let Some(v) = run_finished(m) else {
        // Everything else is logged as not its end, never filed.
        eprintln!("mf ci: a message, not its end (not filed): {}", m.chars().take(300).collect::<String>());
        return;
    };
    let ids = message_run_ids(&v);
    if ids.is_empty() {
        // Reading takes the message away: never drop it silently.
        eprintln!("mf ci: a run_finished message naming no run id was read (not filed)");
        return;
    }
    let mut g = ENDED.lock().unwrap();
    let ended = g.get_or_insert_with(|| EndedMap { entries: HashMap::new(), next: 0 });
    for id in ids {
        // Whole: wicket's run_finished is JSON, and its cause (e.g. "no room on this node") can
        // come after the first few hundred characters. The log trims it.
        insert_ended(ended, id, m);
    }
}

fn ended_message(run: &str) -> Option<String> {
    ENDED.lock().unwrap().as_mut().and_then(|e| e.entries.remove(run)).map(|(m, _)| m)
}

pub(crate) fn take_ended_message(run: &str) -> Option<String> {
    ended_message(run)
}

/// A filed run_finished whose sender name (wicket's `from.agent`, and nowhere else) is `name`: a
/// box whose record was written before its run id was learned.
pub(crate) fn take_ended_named(name: &str) -> Option<(String, String)> {
    let mut g = ENDED.lock().unwrap();
    let e = g.as_mut()?;
    let key = e.entries.iter().find_map(|(run, (m, _))| {
        let v = run_finished(m)?;
        let who = v.get("from")?.get("agent")?.as_str()?;
        (who == name).then(|| run.clone())
    })?;
    e.entries.remove(&key).map(|(m, _)| (key, m))
}

/// Drops a run's filed end message: a box already resumed from wicket's children must not
/// leave its old run_finished to end a later box of the same run.
pub(crate) fn forget_ended(run: &str) {
    ENDED.lock().unwrap().as_mut().map(|e| e.entries.remove(run));
}

/// A spawn's answer for a log line (mf-hg1.3): on one line, at most 400 characters, each of
/// `secrets` replaced.
fn answer_excerpt(said: &str, secrets: &[&str]) -> String {
    let mut s = said.replace(['\n', '\r'], " ");
    for k in secrets.iter().filter(|k| !k.is_empty()) {
        s = s.replace(k, "<secret>");
    }
    let s = s.trim();
    if s.is_empty() {
        return "(empty)".into();
    }
    let cut: String = s.chars().take(400).collect();
    if cut.len() < s.len() { format!("{cut}…") } else { cut }
}

fn first_run_id(s: &str) -> Option<String> {
    let i = s.find("run_")?;
    let id: String = s[i..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
    (id.len() > 4).then_some(id)
}

/// The node a spawn's answer names ("started ... on node n2: run ..."), if this wicket names
/// one: an older one doesn't, and then mf has none to score or avoid (mf-30k). The built-in node
/// is "local".
fn node_of_answer(said: &str) -> Option<String> {
    let i = said.find(" on node ")?;
    let name: String = said[i + " on node ".len()..].chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).collect();
    let name = name.trim_end_matches('.').to_string();
    (!name.is_empty()).then_some(name)
}

/// A field of a child's run_finished, wherever this wicket puts it: in the message's body (as
/// wicket sends it), at the top, or in its sender's record.
fn end_field(v: &Value, k: &str) -> Option<Value> {
    [v.get("body"), Some(v), v.get("from")].into_iter().flatten().find_map(|o| o.get(k).filter(|x| !x.is_null()).cloned())
}

fn end_str(v: &Value, k: &str) -> Option<String> {
    end_field(v, k).map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string())).filter(|s| !s.is_empty())
}

/// The node a child's run_finished names, if this wicket names one (mf-30k).
fn node_of_end(m: &str) -> Option<String> {
    match serde_json::from_str(m) {
        Ok(v) => end_str(&v, "node"),
        Err(e) => {
            // best effort because an older wicket or a plain message may not be JSON.
            eprintln!("mf ci: a box's end message is not JSON: {e}");
            None
        }
    }
}

/// A box's end in a few words for the job log: the status, cause and note wicket gave, rather
/// than the start of its message (whose sender's record fills the first few hundred characters).
fn end_words(why: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(why) else { return why.chars().take(300).collect() };
    let parts: Vec<String> = ["status", "cause", "note", "exit_status"].iter().filter_map(|k| end_str(&v, k).map(|x| format!("{k} {x}"))).collect();
    if parts.is_empty() { why.chars().take(300).collect() } else { parts.join(", ") }
}

/// The name one spawn of a box goes under (mf-hg1.3): `base` (mf-ci-<job>) with `id`, random and
/// its slot's for the spawn's generation, after mf-ci-. Nothing of a secret is in it. The same spawn
/// sent again (wicket's "already started", mf-eyks) and a spawn asked again after no room keep
/// it; one asked again after a lost answer has the next generation's. Hex only, so its first part
/// has no `_`, which mf's sweep of job directories reads as a worker's (ci_workers.rs). At most 32
/// characters, as wicket's names are.
fn spawn_name(base: &str, id: &str) -> String {
    let rest = base.strip_prefix("mf-ci-").unwrap_or(base);
    format!("mf-ci-{id}-{rest}").chars().take(32).collect::<String>().trim_end_matches('-').to_string()
}

/// A box name's random id: 6 hex digits.
fn name_id() -> String {
    use rand::RngCore;
    let mut b = [0u8; 3];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

fn secret() -> String {
    use rand::RngCore;
    let mut b = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

/// Where wicket may place a box (wicket's spawn arguments, mf-30k): `avoid` is soft, so an
/// avoided node is still used when nothing else fits, and `only` is hard, refused when none of
/// its nodes fits.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Nodes<'a> {
    pub avoid: &'a [String],
    /// Soft too: these first, among the nodes allowed (a profile's, mf's own tests on home1).
    pub prefer: &'a [String],
    pub only: &'a [String],
}

/// The child box's spec, as `spawn` takes it.
#[derive(Debug, Clone, Copy)]
pub struct Child<'a> {
    pub name: &'a str,
    pub image: Option<&'a str>,
    pub memory: &'a str,
    pub cpus: u32,
    /// Hosts its zone reaches, GET and HEAD only (a fetch box's); none for a job's box.
    pub reach: &'a [Reach],
    /// Whether this is the job's own box rather than a fetch box before it (mf-og6): only the
    /// job box's fetching its payload starts the job's running time.
    pub job_box: bool,
    /// The nodes it may be placed on, and those to keep it off (mf-30k).
    pub nodes: Nodes<'a>,
    /// What it may fetch of this forge's git through the feed (mf-zpy); None: nothing.
    pub git: Option<&'a GitReads>,
    /// The memory its node reserves for it (mf-a0a): its job's recent mean; `memory` stays its
    /// hard limit. None: it reserves its limit.
    pub memory_reserve: Option<u64>,
    /// The vCPUs its node reserves for it (mf-v3lw): `CpuReserve::for_job`; `cpus` stays its hard
    /// limit. None: none is sent, and wicket reserves the whole limit.
    pub cpus_reserve: Option<f64>,
    /// The directories its node keeps warm for it (mf-9yp, wicket's `zone.warm`); none: it builds cold.
    pub warm: &'a [Warm],
    /// Zone keys beyond its limits, reach and warm directories: only the GitHub box's
    /// (`ci_github::box_zone`, mf-200p), its GitHub reach and the token wicket adds. None for every
    /// job, fetch and canary box: they never reach GitHub, and no token reaches them (a test checks).
    pub zone: Option<&'a Value>,
}

/// One of a job box's warm directories (wicket wk-mb5un): a cache its box may fill and a later box
/// of the same key starts from. `publish`: this run's copy becomes the key's next base when its
/// box ends; set only for main's runs, whose output is trusted.
#[derive(Debug, Clone, PartialEq)]
pub struct Warm {
    pub path: String,
    pub key: String,
    pub publish: bool,
}

/// Where a job box's cargo build directory is mounted.
pub const WARM_TARGET: &str = "/workspace/target";

/// A job box's directory, its bootstrap's `dir` and so its `MF_BOX`.
pub const BOX_DIR: &str = "/workspace";

/// A warm directory's key (mf-9yp): its repo, job, path, image and toolchain, so a kept build is
/// only ever started from by a box that would have built the same thing. Not the lockfile: cargo reuses what
/// a dependency bump leaves unchanged, and a hash here would make every bump a cold build.
///
/// wicket takes a key under the zone's `key_prefix` only when its `/`-separated segments are all
/// non-empty and not `.` or `..`, so the path goes in without its leading slash
/// (`workspace/target`, not `/workspace/target`, which would make an empty segment and get every
/// job box refused at start).
/// The version prefix of every warm key; deploy/wicket/mf.yaml's `warm: key_prefix` must declare it
/// (a test holds them together). Bump it to start every node from an empty base (mf-b5nw).
pub const WARM_KEY_PREFIX: &str = "mf-ci/v2/";

pub fn warm_key(repo: &str, job: &str, path: &str, image: Option<&str>, toolchain: Option<&str>) -> String {
    let path = path.trim_matches('/');
    format!("{WARM_KEY_PREFIX}{repo}/{job}/{path}/{}/{}", image.unwrap_or("default-image"), toolchain.unwrap_or("default-toolchain"))
}

/// The job box's warm directories (mf-9yp): its cargo build directory, published only by a run on
/// main (`git_ref` is exactly `refs/heads/main`) or of a merge queue candidate
/// (`refs/mf/queue/<id>`, see [`queue_candidate`]). A branch and a lookalike (`refs/heads/main2`,
/// `refs/mf/queue/x`) read the base and write nothing. A candidate's run is on its branch's ref:
/// execute passes the candidate ref the queue spooled it with (hooks::Job::candidate), and only
/// while that ref still names the run's commit.
///
/// The candidate publishes because main never runs the jobs it already passed there: main keeps
/// a commit's passed jobs and runs only its own (build, deploy), so a job such as `ci/test` ran
/// only on branches and candidates and its key was never published (mf-9yp: every `ci/test` box
/// mounted an empty base). A candidate is the commit main fast-forwards to, of approved branches,
/// and only mf makes its ref (the update hook refuses pushes under `refs/mf/`); a dropped
/// candidate's build may still become the base, which is as safe for cargo as a failed main run.
///
/// Wicket saves a publishing box's layer when the box ends, whatever its exit status (nodesrv's
/// teardown calls warmdir::box_ended unconditionally), so a main run that fails or is killed
/// mid-build still becomes the next base. That is safe for a cargo target directory: cargo writes a
/// unit's fingerprint only once the unit is built, and rebuilds what lacks a valid one.
#[cfg(test)]
pub fn warm_dirs(repo: &str, job: &str, image: Option<&str>, toolchain: Option<&str>, git_ref: &str) -> Vec<Warm> {
    warm_dirs_at(repo, job, &[WARM_TARGET], image, toolchain, git_ref)
}

/// `warm_dirs` for the directories at `paths` (a job's own `warm:`, mf-9yp.1): each keyed by its
/// path too, and published as [`warm_publishes`] says, whatever the workflow asked.
pub fn warm_dirs_at(repo: &str, job: &str, paths: &[&str], image: Option<&str>, toolchain: Option<&str>, git_ref: &str) -> Vec<Warm> {
    let publish = warm_publishes(git_ref);
    paths.iter().map(|p| Warm { path: (*p).into(), key: warm_key(repo, job, p, image, toolchain), publish }).collect()
}

/// Whether a run on `git_ref` publishes its job boxes' warm directories: mf's policy, the one place
/// it is decided (a workflow names directories, never whether they publish).
pub fn warm_publishes(git_ref: &str) -> bool {
    git_ref == crate::base::MAIN || queue_candidate(git_ref)
}

/// Whether `git_ref` is a merge queue candidate's ref, as the queue names it: `refs/mf/queue/<id>`
/// with a numeric id (merge_queue's `cand_ref`).
pub fn queue_candidate(git_ref: &str) -> bool {
    git_ref.strip_prefix("refs/mf/queue/").is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

/// What a job's log and mf's server log say of a box's warm directories once it has started
/// (mf-9yp.2): which it asked for (path, key, publish or read-only), or that wicket refused them and
/// the box started without (the retry's fallback), and whatever spawn's answer itself says of warm.
/// Whether a base was mounted is the box's own report (`warm_probe`): spawn's answer names none.
pub fn warm_report(asked: &[Warm], kept: &[Warm], said: &str) -> String {
    let list = |w: &[Warm]| {
        w.iter()
            .map(|w| format!("{} (key {}, {})", w.path, w.key, if w.publish { "publishes when the box ends" } else { "read-only: its writes are discarded" }))
            .collect::<Vec<_>>()
            .join("; ")
    };
    let mut s = if asked.is_empty() {
        "microforge: warm: none asked for (this job has no warm directory): this build starts cold".to_string()
    } else if kept.is_empty() {
        format!("microforge: warm: asked for {} but wicket refused it, so the box started without any: this build starts cold", list(asked))
    } else {
        format!("microforge: warm: asked for {}; whether a base was mounted is in the box's first lines below", list(kept))
    };
    // Spawn's own words on warm, if its answer has any: wicket may say more than mf can guess.
    let signal: Vec<&str> = said.lines().filter(|l| l.to_ascii_lowercase().contains("warm")).take(3).collect();
    if !signal.is_empty() {
        let t: String = signal.join(" | ").chars().take(300).collect();
        s.push_str(&format!("\nmicroforge: warm: spawn's answer: {t}"));
    }
    s
}

/// The job box's warm probe (mf-9yp.2), which its bootstrap runs and posts to mf before the job's
/// own commands start (mf-bjog): at job start, whether each warm directory is a mount, and how many
/// files and KiB it holds. An empty or absent one is a cold start. Each line names the directory as
/// it was asked for, which is how mf matches the report to what it asked.
///
/// A path in the job box's own directory (`/workspace/...`, where every warm directory is) is
/// probed as `"$MF_BOX"/...`: the same place in a job box, whose `MF_BOX` is `/workspace`, and the
/// box's own directory wherever else the bootstrap runs, as in mf's tests (mf-ern9), so what a
/// probe reports never depends on the machine it runs on.
pub fn warm_probe(paths: &[&str]) -> String {
    let q = |p: &str| format!("'{}'", p.replace('\'', r"'\''"));
    paths
        .iter()
        .map(|p| {
            let at = match p.strip_prefix(BOX_DIR).and_then(|r| r.strip_prefix('/')) {
                Some(rest) => format!("\"$MF_BOX\"/{}", q(rest)),
                None => q(p),
            };
            format!(
                r#"d={at} p={name}
if [ -d "$d" ]; then
  m=no; grep -qs " $d " /proc/self/mountinfo && m=yes
  echo "microforge: warm: $p at job start: mounted=$m, $(find "$d" -type f 2>/dev/null | wc -l) file(s), $(du -sk "$d" 2>/dev/null | cut -f1) KiB"
else
  echo "microforge: warm: $p at job start: absent"
fi
"#,
                name = q(p)
            )
        })
        .collect()
}

/// The file in a job box's directory that holds its warm probe, for its bootstrap (mf-bjog).
pub const WARM_PROBE_FILE: &str = ".mf-warm-probe";

/// Shell lines for a job box's run.sh when it has warm directories (mf-hkqy): every file of the
/// checkout gets the job's start as its mtime. The checkout is made before the box waits for room,
/// and a warm base published meanwhile has fingerprints newer than its files, so cargo would build
/// nothing and the job would test, lint or sign the warm base's code (run 8112: mf-main 72dc91ad
/// and 2f92478a hold the same binary). Touched, the workspace's own crates are rebuilt from the
/// checkout; what it doesn't hold (registry crates) stays warm. `.git` is left alone.
pub fn warm_fresh_sources() -> &'static str {
    "if [ -d \"$MF_BOX/work\" ]; then\n  find \"$MF_BOX/work\" -path \"$MF_BOX/work/.git\" -prune -o -exec touch -c -h {} + 2>/dev/null\n  echo \"microforge: warm: touched the checkout's files, so a warm base newer than the checkout can't stand in for it (mf-hkqy)\"\nfi\n"
}

/// The `warm` list of a spawn's zone.
fn warm_json(warm: &[Warm]) -> Value {
    warm.iter().map(|w| json!({ "path": w.path, "key": w.key, "publish": w.publish })).collect()
}

/// npm's registry host, whose fetch-box reach also allows the encoded slash in the first path
/// segment: npm names a scoped package `/@scope%2fname` (wicket #664).
const NPM_REGISTRY: &str = "registry.npmjs.org";

/// A fetch box's reach rules: its hosts, GET and HEAD only, at its paths where it names some;
/// npm's registry also asks to decide an encoded slash in the first path segment as a slash.
/// `decode_slash`: false for the one retry after wicket refuses a zone whose parent mf.yaml
/// doesn't allow it (a rollback to an older mf.yaml still fetches crates and unscoped npm
/// packages).
fn reach_json(reach: &[Reach], decode_slash: bool) -> Value {
    reach
        .iter()
        .map(|r| {
            let mut rule = json!({ "host": r.host, "methods": ["GET", "HEAD"] });
            if decode_slash && r.host == NPM_REGISTRY {
                rule["decode_slash"] = json!([1]);
            }
            if !r.paths.is_empty() {
                rule["paths"] = json!(r.paths);
            }
            rule
        })
        .collect()
}

/// wicket's refusal of a fetch box's rule with paths (codeload's, mf-zumk) when the parent mf.yaml
/// doesn't reach that host (an mf.yaml from before it): the rules of `reach` it names. Asking again
/// without them keeps every fetch that needs none of them working.
fn refused_reach(reach: &[Reach], s: &str) -> Vec<String> {
    reach.iter().filter(|r| !r.paths.is_empty() && s.contains(&r.host)).map(|r| r.host.clone()).collect()
}

/// In the job's log when a fetch box was asked for again without a rule wicket refused.
pub(crate) const REACH_REFUSED: &str = "microforge: wicket refused its fetch box's reach to";

/// What `spawn` is asked for a box (factored out so a test reads every kind of box's zone, mf-200p).
pub(crate) fn spawn_args(gateway: &str, feed_port: u16, child: &Child, secret: &str, box_timeout: Duration) -> Value {
    let mut args = json!({
        "name": child.name,
        "kind": "program",
        "command": ["bash", "-c", BOOT, "mf-ci", gateway, feed_port.to_string(), secret, BOX_DIR],
        "zone": { "limits": child_limits(child, box_timeout) },
        // Wherever the scheduler finds room among the nodes the manifest lets mf's children use
        // (mf-7b2.25): without a children placement there, that's mf's own node set, as before.
        "placement": { "any": true },
        // A job box leaves ~5 GB of run files on its node; its log and results are in mf once it
        // ends, so wicket deletes them after an hour, not the installation's default (it filled
        // ovh's disk: Wicket, 2026-12-05). wicket raises it to its floor if that is longer.
        "files_retention": CHILD_FILES_RETENTION,
    });
    // A job's box outlives mf's run when mf restarts (mf-vgm): wicket keeps it, and the next run
    // adopts it, so a deploy doesn't cut a job off. A fetch box has no job to go back to without
    // the thread that started it, so it ends with its parent and the run is queued again.
    if child.job_box {
        args["survive_parent"] = json!({ "grace": "1h" });
    }
    if !child.warm.is_empty() {
        args["zone"]["warm"] = warm_json(child.warm);
    }
    if !child.reach.is_empty() {
        args["zone"]["reach"] = reach_json(child.reach, true);
    }
    if let Some(z) = child.zone.and_then(Value::as_object) {
        for (k, v) in z {
            args["zone"][k] = v.clone();
        }
    }
    if let Some(i) = child.image {
        args["image"] = i.into();
    }
    // Where wicket may place it (mf-30k): the suspect nodes to keep it off, and for a canary the
    // one node it must use.
    if !child.nodes.avoid.is_empty() {
        args["avoid"] = json!(child.nodes.avoid);
    }
    if !child.nodes.prefer.is_empty() {
        args["prefer"] = json!(child.nodes.prefer);
    }
    if !child.nodes.only.is_empty() {
        args["only"] = json!(child.nodes.only);
    }
    args
}

/// The word for a box in its job's log.
fn box_kind(child: &Child) -> &'static str {
    if child.zone.is_some() {
        "GitHub"
    } else if child.job_box {
        "job"
    } else {
        "fetch"
    }
}

/// A child box's limits: its memory and cpus as the hard caps, and what its node reserves for it
/// (mf-a0a): its job's recent mean memory where mf has one, else its limit.
fn child_limits(child: &Child, box_timeout: Duration) -> Value {
    let mut l = json!({ "memory": child.memory, "cpus": child.cpus, "timeout": format!("{}s", box_timeout.as_secs()) });
    if let Some(mb) = child.memory_reserve {
        l["memory_reserve"] = json!(format!("{mb}m"));
    }
    if let Some(c) = child.cpus_reserve {
        l["cpus_reserve"] = json!(c);
    }
    l
}

/// How a box ended, and the node it ran on (spawn's answer, else its run_finished; None with an
/// older wicket that names neither).
#[derive(Debug, Clone)]
pub struct BoxEnd {
    pub ended: Ended,
    /// Its box fetched its payload, as the feed recorded it: the job started (mf-gdya review: an
    /// exit code says nothing of that, a step's own `exit 97` included).
    pub fetched: bool,
    pub node: Option<String>,
    /// Its warm directories as mf recorded them (mf-bjog): `WarmState::verdict`.
    pub warm: (Option<&'static str>, Vec<(String, &'static str)>),
    /// The directories this box published, with the keys mf asked for (mf-sa6t); none for an adopted box.
    pub publishing: Vec<(String, String)>,
    /// The box's start as mf measured it: seconds from spawn to payload fetch, and the KiB of the
    /// bases it started with (`WarmState::start_copy`).
    pub start: Option<(f64, u64)>,
}

/// How long past the job's timeout mf waits for its box to start, fetch and stop.
pub const GRACE: Duration = Duration::from_secs(120);

/// An error that is mf's own setup, before a job's box starts: packing the box's payload, writing
/// its files, taking the fetched archive's copy (mf-cgr). It is mf's, not the job's, so a run is
/// retried once, and a second one is reported as mf's: a CI note's summary starts "mf:", and the
/// job's result says `mf_setup`.
#[derive(Debug)]
struct SetupFailed(String);

impl std::fmt::Display for SetupFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SetupFailed {}

/// `why`, as an error that is mf's own setup failing, not the job's (mf-cgr).
pub fn setup_failed(why: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(SetupFailed(why.into()))
}

/// A job's box that ended for the infrastructure's sake on its retry too (mf-gdya): none of the
/// job's own doing, so the job ends as an error (as a box that never started does), never a
/// failure. Its text names both ends.
///
/// More generally (mf-pg06.7, mf-g2eq), a job's end that is the infrastructure's carries its kind
/// as a type, never as words a reader matches: `infra_kind` reads it.
#[derive(Debug)]
struct InfraEnd {
    kind: &'static str,
    why: String,
    /// The node its last box ran on, when known (mf-gdya): the job's facts keep it.
    node: Option<String>,
}

impl std::fmt::Display for InfraEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

impl std::error::Error for InfraEnd {}

/// `why`, as a job's end that is the infrastructure's, of `kind` (a `crate::ci_causes` kind).
pub fn infra_end(kind: &'static str, why: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(InfraEnd { kind, why: why.into(), node: None })
}

/// The infrastructure kind an error carries (`infra_end`), if it carries one; mf's own setup is
/// `setup`.
pub fn infra_kind(e: &anyhow::Error) -> Option<&'static str> {
    if is_setup_failure(e) {
        return Some(crate::ci_causes::SETUP);
    }
    e.chain().find_map(|c| c.downcast_ref::<InfraEnd>()).map(|i| i.kind)
}

/// The node the last box of a job that ended for the infrastructure's sake twice ran on (mf-gdya):
/// the job's facts keep it, as a box that ended any other way has it kept.
pub fn infra_twice_node(e: &anyhow::Error) -> Option<String> {
    e.chain().find_map(|c| c.downcast_ref::<InfraEnd>()).and_then(|i| i.node.clone())
}

/// `JobResult::infra` (mf-gdya review), from the kind its error carries (`infra_kind`):
/// "not-started" for an end no code of the job's ran before (mf's own setup, a spawn that failed,
/// no room, boxes that never reached the job feed or fetched their payload), "died-twice" for
/// boxes that ended for the infrastructure's sake twice after one had started (the job may have
/// done it), None for any other error: the job's own as far as the merge queue counts.
pub fn job_infra(e: &anyhow::Error) -> Option<&'static str> {
    use crate::ci_causes::{BOX_DIED, NEVER_STARTED, NO_ROOM, SETUP, START_TIMEOUT};
    match infra_kind(e)? {
        BOX_DIED => Some("died-twice"),
        SETUP | NEVER_STARTED | START_TIMEOUT | NO_ROOM => Some("not-started"),
        _ => None,
    }
}

/// The error a job ends with when its retried box ended for the infrastructure's sake as well
/// (mf-gdya): `first` is why the first box's end was the infrastructure's (None: the retry went on
/// mf's own setup), `second` the retried box's.
/// `started`: whether either box had started the job (its payload fetched: `BoxEnd::fetched`).
pub fn infra_twice(first: Option<&str>, second: &str, node: Option<String>, started: bool) -> anyhow::Error {
    let why = match first {
        Some(first) => format!("its box ended for the infrastructure's sake twice: first {first}; then, retried, {second}"),
        None => format!("its box ended for the infrastructure's sake after mf's own setup was retried: {second}"),
    };
    infra_error(why, second, node, started)
}

/// The error of a job whose one retry went on a time limit (mf-9sp4), and whose retry then ended
/// for the infrastructure's sake: `second`.
fn infra_after_limit(second: &str, node: Option<String>, started: bool) -> anyhow::Error {
    infra_error(format!("its box ended for the infrastructure's sake, retried after its time limit: {second}"), second, node, started)
}

fn infra_error(why: String, second: &str, node: Option<String>, started: bool) -> anyhow::Error {
    // Boxes of which one had started the job died (mf-gdya review: the job may have done it);
    // else none started: twice not fetching its payload timed out on start (mf-pg06.7).
    let kind = if started {
        crate::ci_causes::BOX_DIED
    } else if second.contains("never fetched its payload") {
        crate::ci_causes::START_TIMEOUT
    } else {
        crate::ci_causes::NEVER_STARTED
    };
    anyhow::Error::new(InfraEnd { kind, why, node })
}

/// Whether `e` is a job's box ending for the infrastructure's sake on its retry too (mf-gdya).
#[cfg(test)]
pub fn is_infra_twice(e: &anyhow::Error) -> bool {
    !is_setup_failure(e) && matches!(infra_kind(e), Some(crate::ci_causes::BOX_DIED | crate::ci_causes::START_TIMEOUT))
}

/// Whether `e` is mf's own setup failing, not the job's (mf-cgr).
pub fn is_setup_failure(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<SetupFailed>())
}

/// Runs one job in a child box: `boxdir` (its checkout, job.sh and run.sh) is
/// its payload, `log` gets its output. The child's zone has no reach and its
/// timeout is the job's plus time to fetch its payload.
/// `result`: where a `result` upload from the box goes (a fetch box's crates), or None.
/// The log is opened for appending: a caller may have written the job's notices there, and a
/// retry must leave them and the first attempt's output in place.
#[allow(clippy::too_many_arguments)]
pub fn run(r: &SpawnRunner, feed: &Feed, child: &Child, boxdir: &Path, log: &Path, timeout: Duration, result: Option<&Path>, mf_out: Option<&Path>) -> Result<BoxEnd> {
    run_bounded(r, feed, child, boxdir, log, timeout, result, mf_out, ROOM_WAIT_MAX)
}

/// `run`, with how long it may wait for room for its box: a job's own wait is long (ROOM_WAIT_MAX),
/// a canary's is its own, so a node with no room doesn't hold the canaries up for hours.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_bounded(r: &SpawnRunner, feed: &Feed, child: &Child, boxdir: &Path, log: &Path, timeout: Duration, result: Option<&Path>, mf_out: Option<&Path>, room_wait: Duration) -> Result<BoxEnd> {
    // A GitHub box (`zone`) stops with its job's run too: its verdict would go unread.
    let stop = if child.job_box || child.zone.is_some() { run_stop() } else { None };
    let a = begin_attempt(feed, child, boxdir, log, timeout, result, mf_out, BOX_JOB.with(|c| c.borrow().clone()), stop)?;
    let ended = run_child(r, feed, child, &a.secret, &a.log, timeout, room_wait, a.record.as_ref());
    end_attempt(feed, a, ended, false)
}

/// One box's attempt, ready to wait for room: its payload packed, its slot in the feed, and what a
/// restart needs to adopt it.
struct Attempt {
    secret: String,
    log: Arc<Mutex<File>>,
    record: Option<BoxRecord>,
}

/// Packs a box's payload and gives it a slot in the feed. `job`: whose job it is, recorded so a
/// restart adopts its box (mf-vgm: only a box a job's own thread started); `stop`: its run's stop flag.
#[allow(clippy::too_many_arguments)]
fn begin_attempt(feed: &Feed, child: &Child, boxdir: &Path, log: &Path, timeout: Duration, result: Option<&Path>, mf_out: Option<&Path>, job: Option<BoxJob>, stop: Option<Arc<std::sync::atomic::AtomicBool>>) -> Result<Attempt> {
    // Checked here, so a box directory tar can't read is mf's setup failing, before any box; packed
    // only as the box fetches it (mf-fzj1).
    pack(boxdir)?;
    let log_path = log.to_path_buf();
    let f = std::fs::OpenOptions::new().create(true).append(true).open(log).map_err(|e| setup_failed(format!("opening {}: {e}", log.display())))?;
    let log = Arc::new(Mutex::new(f));
    let secret = secret();
    feed.slots.lock().unwrap().insert(secret.clone(), Slot { generation: 0, current: None, name_id: name_id(), payload: Arc::new(Payload::pack(boxdir)), log: log.clone(), over: Default::default(), exit: None, fetched: false, result: result.map(|p| upload_slot(p.to_path_buf())), out: mf_out.map(|p| upload_slot(p.to_path_buf())), node: None, received: Default::default(), git: child.git.map(|g| Arc::new(g.clone())), stop, origin_fetches: Default::default(), warm: Default::default(), progress: PROGRESS.with(|p| p.borrow().clone()) });
    let record = job.map(|job| BoxRecord {
        job,
        job_box: child.job_box,
        boxdir: boxdir.to_path_buf(),
        log: log_path.to_path_buf(),
        timeout,
        result: result.map(|p| p.to_path_buf()),
        out: mf_out.map(|p| p.to_path_buf()),
        recorded: Arc::default(),
    });
    Ok(Attempt { secret, log, record })
}

impl Feed {
    /// Removes a job's box's slot: what its box still streams or starts to upload is dropped.
    fn close_slot(&self, secret: &str) {
        let Some(slot) = self.slots.lock().unwrap().remove(secret) else { return };
        {
            let mut roots = self.roots.lock().unwrap();
            roots.remove(secret);
            if let Some(current) = &slot.current {
                roots.remove(current);
            }
        }
        for u in [slot.result, slot.out].into_iter().flatten() {
            u.state.lock().unwrap().closed = true;
        }
        let _log = slot.log.lock().unwrap();
        slot.over.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The attempt is over: its slot goes, and its end is said with the node it ran on. A parked
/// job's proved exit stays recorded until CI writes its note.
fn end_attempt(feed: &Feed, a: Attempt, ended: Result<Ended>, parked: bool) -> Result<BoxEnd> {
    if let Some(rec) = &a.record {
        let (current, _) = feed.current_box(&a.secret);
        if parked && rec.job_box && matches!(ended, Ok(Ended::Exited(_))) {
            // Other generations are not this exit's attempt.
            let secrets = std::mem::take(&mut *rec.recorded.lock().unwrap());
            for secret in secrets.into_iter().filter(|s| s != &current) {
                rec.ended(&secret);
            }
        } else {
            rec.ended(&a.secret);
            if current != a.secret {
                rec.ended(&current);
            }
            rec.ended_recorded();
        }
    }
    let (node, state, fetched) = (feed.node(&a.secret), feed.warm(&a.secret), feed.fetched(&a.secret));
    let (warm, publishing, start) = (state.verdict(), state.publishing.clone(), state.start_copy());
    feed.close_slot(&a.secret);
    ended.map(|ended| BoxEnd { ended, fetched, node, warm, publishing, start })
}

/// Checks that tar can pack a box directory as its box's payload (the checkout, the job's script
/// and the prelude), without packing it: to /dev/null, which GNU tar reads no file's bytes for.
/// A failure here is mf's own setup, not the job's (mf-cgr: a sibling linking a fetched archive
/// while tar read it made "file changed as we read it" fail every wicket job one night).
fn pack(boxdir: &Path) -> Result<()> {
    // No test can make tar say "file changed as we read it" on purpose; this stands in for it.
    #[cfg(test)]
    if let Some(why) = tests::pack_refused(boxdir) {
        return Err(setup_failed(format!("packing the job: {why}")));
    }
    let out = tar_of(boxdir).arg("-cf").arg("/dev/null").arg(".").output().map_err(|e| setup_failed(format!("packing the job: {e}")))?;
    if !out.status.success() {
        return Err(setup_failed(format!("packing the job: {}", String::from_utf8_lossy(&out.stderr))));
    }
    // To /dev/null GNU tar opens no file, so a file it can't read is found here instead (as on
    // main, where packing read every byte): before any box, mf's setup failing.
    // Never a symlink: tar packs it as a link and reads no target (a dangling one, or one to a
    // file mf can't read, packs as it did on main).
    let unreadable = Command::new("find").args([".", "!", "-type", "l", "!", "-readable", "-print", "-quit"]).current_dir(boxdir).output().map_err(|e| setup_failed(format!("packing the job: {e}")))?;
    let first = String::from_utf8_lossy(&unreadable.stdout).trim().to_string();
    if !unreadable.status.success() || !first.is_empty() {
        let why = if first.is_empty() { String::from_utf8_lossy(&unreadable.stderr).trim().to_string() } else { format!("{first}: can't be read") };
        return Err(setup_failed(format!("packing the job: {why}")));
    }
    Ok(())
}

/// Where a job's box finds a fetch box's archive (its crates), in the box directory. Never read by
/// tar: the payload sends it from its own file (`Payload::Pack`).
pub const FETCHED: &str = ".mf-fetched.tar";

/// tar, in a box directory, leaving out FETCHED.
fn tar_of(boxdir: &Path) -> Command {
    let mut c = Command::new("tar");
    c.arg("-C").arg(boxdir).arg(format!("--exclude=./{FETCHED}"));
    c
}

/// A box's payload, as the feed answers its fetch.
#[derive(Debug)]
pub(crate) enum Payload {
    /// Packed as the box fetches it (mf-fzj1), nothing written to disk: FETCHED from its own file
    /// (a link to the kept fetch, say: read by mf, never by tar, so its inode's change time moving
    /// as other jobs link it can't fail the packing, wk-gaox4), then tar's stream of the rest.
    /// With how many sends of it failed partway, so its log says the first and the box's last.
    Pack(std::path::PathBuf, Arc<std::sync::atomic::AtomicUsize>),
    /// A tarball on disk: one an older mf packed for a box this one adopted, or none.
    File(std::path::PathBuf),
}

impl Payload {
    /// The answer to the box's fetch. A failure partway (tar's) ends the stream short, so the box's
    /// curl fails and asks again.
    fn open(&self, log: &Arc<Mutex<File>>) -> Result<crate::http::Response> {
        match self {
            Payload::File(p) => Ok(crate::http::Response::from_file(File::open(p).with_context(|| format!("opening {}", p.display()))?)),
            Payload::Pack(dir, failed) => Ok(crate::http::Response::new(200, vec![], Box::new(Logged { r: pack_stream(dir)?, log: log.clone(), failed: failed.clone(), said: false }), None)),
        }
    }

    /// The payload of a box directory, packed as its box fetches it.
    pub(crate) fn pack(dir: &Path) -> Payload {
        Payload::Pack(dir.to_path_buf(), Default::default())
    }
}

/// How many times BOOT asks for its payload (its `seq`): the last failed send is its last try.
const PAYLOAD_TRIES: usize = 60;

/// A payload stream whose failure partway is said in the job's log, not only to the box's curl:
/// the first, and the one that was its box's last try (not each of the 60).
struct Logged<R> {
    r: R,
    log: Arc<Mutex<File>>,
    failed: Arc<std::sync::atomic::AtomicUsize>,
    said: bool,
}

impl<R: std::io::Read> std::io::Read for Logged<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let r = self.r.read(buf);
        if let Err(e) = &r
            && !self.said
        {
            self.said = true;
            let n = self.failed.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let then = match n {
                1 => Some("its box asks again".to_string()),
                PAYLOAD_TRIES => Some(format!("the {n}th time, its box's last try: it ends unstarted (97)")),
                _ => None,
            };
            if let Some(then) = then {
                eprintln!("mf ci: a box's payload: {e}");
                append_log_best_effort(&mut self.log.lock().unwrap(), &format!("microforge: sending the job's payload: {e}; {then}\n"));
            }
        }
        r
    }
}

/// The payload of `boxdir` as one tar stream: FETCHED first, if there is one (a ustar entry mf
/// writes, its bytes read from the file), then GNU tar's archive of everything else, whose end
/// ends the whole. Plain `tar -x` reads it as one archive.
pub(crate) fn pack_stream(boxdir: &Path) -> Result<impl std::io::Read + Send + use<>> {
    use std::io::Read;
    let first: Box<dyn Read + Send> = match File::open(boxdir.join(FETCHED)) {
        Ok(f) => {
            let len = f.metadata()?.len();
            let pad = (512 - len % 512) % 512;
            let head = ustar_header(&format!("./{FETCHED}"), len, 0o644, f.metadata()?.modified().ok())?;
            Box::new(std::io::Cursor::new(head).chain(Exact { r: f.take(len), left: len }).chain(std::io::repeat(0).take(pad)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Box::new(std::io::empty()),
        Err(e) => return Err(e).with_context(|| format!("opening {}", boxdir.join(FETCHED).display())),
    };
    #[allow(unused_mut)]
    let mut tar = tar_of(boxdir);
    // (tests only) tar that writes a whole archive, then fails, as one that couldn't read a file does.
    #[cfg(test)]
    if tests::stream_fails_late(boxdir) {
        tar = Command::new("sh");
        tar.arg("-c").arg(format!("tar -C \"$0\" --exclude=./{FETCHED} -cf - .; exit 2")).arg(boxdir);
    } else {
        tar.arg("-cf").arg("-").arg(".");
    }
    #[cfg(not(test))]
    tar.arg("-cf").arg("-").arg(".");
    let mut child = tar.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().context("packing the job")?;
    let out = child.stdout.take().context("tar's output")?;
    // Its warnings are read as they come: a pipe tar filled (hundreds of them) while mf waited on
    // its output would stall both.
    let err = child.stderr.take().context("tar's errors")?;
    let errors = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut std::io::Read::take(err, 1 << 20), &mut s);
        s
    });
    Ok(first.chain(TarOut { child, out, errors: Some(errors), done: false }))
}

/// Exactly `left` bytes, or an error: a file that shrank mid-send must not make a malformed tar.
struct Exact<R> {
    r: R,
    left: u64,
}

impl<R: std::io::Read> std::io::Read for Exact<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.r.read(buf)?;
        if n == 0 && self.left > 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, format!("{FETCHED} ended {} bytes short", self.left)));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// tar's output, then its exit: one that failed is an error, not the end of a good archive.
struct TarOut {
    child: std::process::Child,
    out: std::process::ChildStdout,
    errors: Option<std::thread::JoinHandle<String>>,
    done: bool,
}

impl std::io::Read for TarOut {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        let n = self.out.read(buf)?;
        if n > 0 {
            return Ok(n);
        }
        self.done = true;
        let st = self.child.wait()?;
        let err = self.errors.take().and_then(|h| h.join().ok()).unwrap_or_default();
        if !st.success() {
            let first: String = err.lines().take(5).collect::<Vec<_>>().join("; ");
            return Err(std::io::Error::other(format!("packing the job: tar {st}: {first}")));
        }
        Ok(0)
    }
}

impl Drop for TarOut {
    // A box that stops reading (its curl gave up) leaves no tar behind.
    fn drop(&mut self) {
        if !self.done {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// One regular file's ustar header (POSIX.1-1988): its size in octal, or base-256 past 8 GiB as
/// GNU and libarchive read it.
fn ustar_header(name: &str, size: u64, mode: u32, mtime: Option<std::time::SystemTime>) -> Result<Vec<u8>> {
    let mut h = vec![0u8; 512];
    if name.len() > 100 {
        bail!("{name} is too long for a ustar name");
    }
    h[..name.len()].copy_from_slice(name.as_bytes());
    let octal = |h: &mut [u8], at: usize, width: usize, v: u64| {
        let s = format!("{v:0w$o}", w = width - 1);
        h[at..at + width - 1].copy_from_slice(s.as_bytes());
    };
    octal(&mut h, 100, 8, mode as u64);
    octal(&mut h, 108, 8, 0);
    octal(&mut h, 116, 8, 0);
    if size < 8u64.pow(11) {
        octal(&mut h, 124, 12, size);
    } else {
        h[124] = 0x80;
        h[128..136].copy_from_slice(&size.to_be_bytes());
    }
    let t = mtime.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    octal(&mut h, 136, 12, t);
    h[156] = b'0';
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[148..156].copy_from_slice(b"        ");
    let sum: u64 = h.iter().map(|&b| b as u64).sum();
    let s = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(s.as_bytes());
    Ok(h)
}

/// Nodes to avoid are placement advice: if the database can't be read, log it and start with
/// none rather than fail a job's box start (mf-b38.3 review).
fn avoid_or_empty(root: &Path, except: Option<&str>) -> Vec<String> {
    match crate::ci_nodes::avoid(root, except) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("mf ci: reading nodes to avoid: {e:#}; starting with none");
            Vec::new()
        }
    }
}

/// Runs a box, and a box that ends for an infrastructure reason (not the job's own) once more,
/// with the node it failed on avoided (mf-30k). `infra` says why an end is the infrastructure's
/// (None: the job's own). Both ends are counted against the node they ran on, and the job's log
/// says "retried on <node>: <why>", or "retried: <why>" when its wicket names no node. A second
/// infrastructure end is an error naming both ends (`infra_twice`, mf-gdya), never the job's
/// failure. mf's own setup failing before the box starts gets the same one retry, saying
/// "retried: mf's own setup failed: <why>" (mf-cgr).
#[allow(clippy::too_many_arguments)]
pub fn run_retrying<F>(r: &SpawnRunner, feed: &Feed, child: &Child, boxdir: &Path, log: &Path, timeout: Duration, result: Option<&Path>, mf_out: Option<&Path>, root: &Path, infra: F) -> Result<BoxEnd>
where
    F: Fn(&Ended, &str) -> Option<String>,
{
    let mut avoid = avoid_or_empty(root, None);
    for n in child.nodes.avoid {
        if !avoid.contains(n) {
            avoid.push(n.clone());
        }
    }
    let asked = Nodes { avoid: &avoid, prefer: child.nodes.prefer, only: child.nodes.only };
    let from = log_len(log);
    // mf's own setup failing (packing the payload, say) never started the box, so it isn't the
    // job's: it gets the one retry an infrastructure end gets, and says so in the log (mf-cgr).
    let mut retried_setup = false;
    let first = loop {
        match run(r, feed, &Child { nodes: asked, ..*child }, boxdir, log, timeout, result, mf_out) {
            Ok(end) => break end,
            Err(e) if is_setup_failure(&e) && !retried_setup => {
                retried_setup = true;
                let line = format!("microforge: retried: mf's own setup failed: {e:#}\n");
                append_line(log, &line);
            }
            Err(e) => return Err(e),
        }
    };
    let Some(why) = infra(&first.ended, &log_since(log, from)) else { return Ok(first) };
    let node = first.node.clone();
    record_failure(root, node.as_deref(), &why);
    // Its one retry went on mf's setup: this box's infrastructure end is the job's error, as a
    // second infrastructure end is (mf-gdya).
    if retried_setup {
        return Err(infra_twice(None, &why, first.node.clone(), first.fetched));
    }
    let line = match &node {
        Some(n) => format!("microforge: retried on {n}: {why}\n"),
        None => format!("microforge: retried: {why}\n"),
    };
    append_line(log, &line);
    // The failed node too, and any node that became suspect since the first spawn.
    if let Some(n) = &node
        && !avoid.contains(n) {
            avoid.push(n.clone());
        }
    for n in avoid_or_empty(root, None) {
        if !avoid.contains(&n) {
            avoid.push(n);
        }
    }
    // What the failed box sent is not the retried box's: an out or publish tar from the box that
    // ended, or its "too big" mark, would otherwise be read as the box that ran now.
    for p in [result, mf_out].into_iter().flatten() {
        remove_file_best_effort(p);
        remove_file_best_effort(&p.with_extension("toobig"));
        remove_file_best_effort(&p.with_extension("taken"));
    }
    let asked = Nodes { avoid: &avoid, prefer: child.nodes.prefer, only: child.nodes.only };
    new_attempt(log);
    let from = log_len(log);
    let second = run(r, feed, &Child { nodes: asked, ..*child }, boxdir, log, timeout, result, mf_out)?;
    if let Some(again) = infra(&second.ended, &log_since(log, from)) {
        record_failure(root, second.node.as_deref(), &again);
        return Err(infra_twice(Some(&why), &again, second.node.clone(), first.fetched || second.fetched));
    }
    Ok(second)
}

fn log_len(log: &Path) -> u64 {
    match std::fs::metadata(log) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => {
            eprintln!("mf ci: reading log size {}: {e}", log.display());
            0
        }
    }
}

/// What one attempt wrote to the job's log: the log is shared with the job's notices and an
/// earlier attempt, whose network errors are not this box's.
fn log_since(log: &Path, from: u64) -> String {
    use std::io::{Read, Seek};
    const READ_MAX: u64 = 4 << 20;
    let mut s = Vec::new();
    match std::fs::File::open(log) {
        Ok(mut f) => {
            let end = f.metadata().map(|m| m.len()).unwrap_or(from);
            let start = from.max(end.saturating_sub(READ_MAX));
            if let Err(e) = f.seek(std::io::SeekFrom::Start(start)).and_then(|_| f.take(READ_MAX).read_to_end(&mut s)) {
                eprintln!("mf ci: reading log since byte {start} from {}: {e}", log.display());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => eprintln!("mf ci: opening log {}: {e}", log.display()),
    }
    String::from_utf8_lossy(&s).into_owned()
}

/// Counts an infrastructure failure against the node, when wicket named one; a node mf can't
/// write down (an older wicket, or a database error) just isn't scored.
fn record_failure(root: &Path, node: Option<&str>, why: &str) {
    let Some(node) = node else { return };
    if let Err(e) = crate::ci_nodes::record_failure(root, node, chrono::Utc::now().timestamp()) {
        eprintln!("mf ci: counting a box failure against {node} ({why}): {e:#}");
    }
}

/// Whether a job's box ended because it reached its time limit (mf-9sp4): wicket's "timeout", or
/// mf's own deadline for it. A busy node can do that to a job that passes elsewhere, so it runs
/// once more. A box that never fetched its payload is the infrastructure's (`job_infrastructure`).
pub fn reached_time_limit(e: &Ended) -> bool {
    match e {
        Ended::TimedOut => true,
        Ended::Box(why) => !ended_unfetched(why) && serde_json::from_str::<Value>(why).is_ok_and(|v| end_str(&v, "status").is_some_and(|s| s.eq_ignore_ascii_case("timeout"))),
        Ended::Exited(_) => false,
    }
}

/// Whether mf took any of the publish upload that goes to `dest`: all of it, a part, or one too
/// large. Such an attempt isn't run again (mf-9sp4). When that can't be read, it counts as taken.
pub fn upload_taken(dest: &Path) -> bool {
    if dest.exists() || dest.with_extension("toobig").exists() || dest.with_extension("taken").exists() {
        return true;
    }
    let (Some(dir), Some(name)) = (dest.parent(), dest.file_name()) else { return true };
    let part = format!("{}.part.", name.to_string_lossy());
    let found = std::fs::read_dir(dir).and_then(|entries| {
        for entry in entries {
            if entry?.file_name().to_string_lossy().starts_with(&part) {
                return Ok(true);
            }
        }
        Ok(false)
    });
    match found {
        Ok(found) => found,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            eprintln!("mf ci: looking for an upload in {}: {e}", dir.display());
            true
        }
    }
}

/// A job's one retry, run after its adopted box's end: the node that box ran on, and why its end
/// was the infrastructure's (None: it reached its time limit).
#[derive(Debug, Clone)]
pub struct LimitRetry {
    pub node: Option<String>,
    pub infra: Option<String>,
}

/// The error of a job whose adopted box ended for the infrastructure's sake with its one retry
/// already spent (mf-ykh7): never the job's failure.
pub fn infra_after_retry(why: &str, node: Option<String>) -> anyhow::Error {
    infra_error(format!("its box ended for the infrastructure's sake, after its one retry: {why}"), why, node, true)
}

/// An adopted box that mf saw end with no exit posted (mf-ykh7): the post was lost with the old
/// server. wicket's run_finished gives the verdict when it states the job's own exit and the box's
/// files are all here; otherwise, unless wicket says the job ended it itself, the end is the
/// infrastructure's. Returns why, so the job runs again.
pub(crate) fn adopted_verdict(root: &Path, log: &Path, b: &crate::store::SpawnBox, end: &mut BoxEnd) -> Option<String> {
    let infra = job_infrastructure(&end.ended)?;
    let Ended::Box(why) = &end.ended else { return None };
    match message_verdict(why) {
        Some(exit) if crate::ci_workers::deliverables_kept(b) => {
            append_line(log, &format!("microforge: its box's exit never reached mf: exit {exit}, from wicket's run_finished message\n"));
            end.ended = Ended::Exited(exit);
            None
        }
        Some(exit) => Some(format!("wicket says its box exited {exit}, but its files never all reached mf")),
        None => {
            record_failure(root, end.node.as_deref(), &infra);
            Some(infra)
        }
    }
}

pub const NOT_RETRIED_TAKEN: &str = "microforge: not retried: mf had taken some of this attempt's files to publish\n";

/// The job's log line for a retry after a time limit, in the words of an infrastructure end's.
pub fn limit_retry_line(node: Option<&str>, timeout: Duration) -> String {
    let on = node.map(|n| format!(" on {n}")).unwrap_or_default();
    format!("microforge: retried{on}: its box reached its {}s time limit\n", timeout.as_secs())
}

/// The retry after a time limit on `first` is over. Its log says where it ran (`avoid` is only a
/// preference), and if it passed on another node, the first is counted as having failed a box.
pub fn limit_retry_ran(root: &Path, log: &Path, first: Option<&str>, end: &BoxEnd) {
    let Some(ran) = end.node.as_deref() else { return };
    if first == Some(ran) {
        append_line(log, &format!("microforge: the retry ran on {ran}, the node that reached the time limit\n"));
        return;
    }
    append_line(log, &format!("microforge: the retry ran on {ran}\n"));
    if end.ended == Ended::Exited(0) {
        record_failure(root, first, "its box reached its time limit, and the job passed elsewhere");
    }
}

/// A job's log keeps every attempt's lines, and only the latest one's steps, marks and reports are
/// the job's (mf-9sp4). Where that one starts is noted in a file beside the log, not in a line of
/// it, which a job's output could forge. Said before the retried box starts.
pub fn new_attempt(log: &Path) {
    let from = log_len(log);
    if let Err(e) = std::fs::write(log.with_extension("attempt"), from.to_string()) {
        eprintln!("mf ci: noting where the retry starts in {}: {e}", log.display());
    }
    crate::marks::restart(log, from);
}

/// The byte of a job's log its latest attempt starts at: 0 for one that wasn't run again.
pub fn attempt_start(log: &Path) -> u64 {
    std::fs::read_to_string(log.with_extension("attempt")).ok().and_then(|s| s.parse().ok()).unwrap_or(0)
}

/// Why a job box's end is the infrastructure's failure, not the job's own; None when the job
/// failed as itself (a real exit code, or its own timeout).
pub fn job_infrastructure(e: &Ended) -> Option<String> {
    match e {
        // An exit code is the status the job posted (feed.exit): its own, a step's `exit 97`
        // included (mf-gdya review). mf's bootstrap's 97 posts nothing: it ends as a box end.
        Ended::Box(why) if why.contains("never fetched its payload") && !why.trim_start().starts_with('{') => Some("its box never fetched its payload".into()),
        // wicket ended it before it fetched its payload (mf-pxkb: its start limit, a refusal at
        // start): none of the job ran, whatever wicket's status says.
        Ended::Box(why) if ended_unfetched(why) => Some(format!("its box ended in wicket before it fetched its payload: {}", end_words(why))),
        Ended::Box(why) if jobs_own_end(why) => None,
        Ended::Box(why) => Some(format!("its box ended without a status: {}", end_words(why))),
        _ => None,
    }
}

/// Whether wicket's word on a box's end (its run_finished) says the job ended it: its own
/// memory (an OOM kill) or its own time (wicket's "timeout" status). Running it elsewhere would
/// end the same way for its memory; its time may not on a less busy node, which `reached_time_limit`
/// sees to (mf-9sp4).
fn jobs_own_end(why: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(why) else { return false };
    let field = |k: &str| end_str(&v, k).unwrap_or_default().to_ascii_lowercase();
    let cause = field("cause");
    let oom = end_field(&v, "oom_killed").and_then(|x| x.as_bool()) == Some(true) || cause.contains("oom") || cause.contains("out of memory") || cause.contains("memory limit");
    // A box killed for memory while under its own limit was killed for its node's sake (mf-a0a: a
    // box reserving less than its limit is the node's OOM killer's first): the infrastructure's,
    // so it runs again elsewhere. Only one at its limit ran out of its own memory.
    field("status") == "timeout" || (oom && !under_its_limit(&cause))
}

/// Whether an out-of-memory cause says the box was below its own limit. wicket's own words
/// (wicket-home/src/exitcause.rs `describe`, deployed fad557d): `killed: out of memory (limit 5 GiB,
/// peak 1.2 GiB): its node ran out of memory, not the box ...` when the peak is well under the
/// limit; else `killed: out of memory (limit 3 GiB, peak 3 GiB)`. The phrase decides; a peak under
/// 90% of the limit does too, should the phrase change.
fn under_its_limit(cause: &str) -> bool {
    if cause.contains("its node ran out of memory") {
        return true;
    }
    let size = |key: &str| -> Option<f64> {
        let rest = &cause[cause.find(key)? + key.len()..];
        let mut it = rest.trim_start().split([',', ')']).next()?.split_whitespace();
        let n: f64 = match it.next()?.parse() {
            Ok(n) => n,
            Err(_) => return None,
        };
        let unit = it.next().unwrap_or("b").to_ascii_lowercase();
        Some(n * match unit.trim_end_matches('b').trim_end_matches('i') { "k" => 1024.0, "m" => 1048576.0, "g" => 1073741824.0, _ => 1.0 })
    };
    matches!((size("limit"), size("peak")), (Some(l), Some(p)) if l > 0.0 && p < 0.9 * l)
}

/// Why a fetch box's end is the infrastructure's failure; None when it failed as itself (a
/// lockfile cargo won't accept, say). `sent`: whether the box sent its crates back (its result).
pub fn fetch_infrastructure(e: &Ended, log: &str, sent: bool) -> Option<String> {
    match e {
        Ended::Exited(97) => Some("its fetch box couldn't reach mf's job feed or fetch its job (exit 97)".into()),
        Ended::Box(why) if jobs_own_end(why) => None,
        Ended::Box(why) => Some(format!("its fetch box ended without a status: {}", end_words(why))),
        Ended::Exited(0) if !sent => Some("its fetch box sent no output".into()),
        Ended::Exited(c) if *c != 0 && network_error(log) => Some(format!("its fetch box failed on network errors (exit {c})")),
        _ => None,
    }
}

/// Whether a fetch box's output reads as network trouble rather than the checkout's own: the
/// phrases cargo and npm use when a download, the index, the proxy or the DNS fails (mf-30k).
pub fn network_error(log: &str) -> bool {
    let w = log.to_ascii_lowercase();
    [
        "spurious network error",
        "failed to download",
        "network failure",
        "error sending request",
        "could not resolve host",
        "name resolution",
        "connection refused",
        "connection reset",
        "connection timed out",
        "network is unreachable",
        "failed to get successful http response",
        "tls handshake",
        "etimedout",
        "econnreset",
        "enotfound",
        "eai_again",
    ]
    .iter()
    .any(|m| w.contains(m))
}

/// A canary on `node` (mf-30k): a minimal box in the CI image running `true`, placed with
/// `only: [node]`. True when it passed on that node, and its score is cleared; a wicket that
/// names another node in its answer (one older than `only`) hasn't tested the node, so it isn't
/// a pass. The other suspect nodes are avoided, as every spawn avoids them.
pub fn canary(r: &SpawnRunner, feed: &Feed, node: &str, image: Option<&str>, memory: &str, cpus: u32, root: &Path) -> Result<bool> {
    std::fs::create_dir_all(root)?;
    let dir = tempfile::Builder::new().prefix("mf-canary-").tempdir_in(root)?;
    std::fs::write(dir.path().join("run.sh"), "# A canary box (mf-30k): it proves the node runs a job.\ntrue\n")?;
    let only = [node.to_string()];
    let avoid = avoid_or_empty(root, Some(node));
    let child = Child { name: "mf-ci-canary", image, memory, cpus, reach: &[], job_box: true, nodes: Nodes { avoid: &avoid, prefer: &[], only: &only }, git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
    let end = run_bounded(r, feed, &child, dir.path(), &dir.path().join("log"), CANARY_TIMEOUT, None, None, CANARY_ROOM_WAIT)?;
    let pass = end.ended == Ended::Exited(0) && end.node.as_deref() == Some(node);
    if pass {
        crate::ci_nodes::clear(root, node)?;
    }
    Ok(pass)
}

/// How long a canary box has, including a wait for room on the node: it only runs `true`, and a
/// node that can't start it is unhealthy. Short, so a node without room doesn't hold the canaries.
pub const CANARY_TIMEOUT: Duration = if cfg!(test) { Duration::from_secs(20) } else { Duration::from_secs(60) };

/// How long a canary may wait for room on its node: a node with none is not tried for long, so the
/// next suspect still gets its turn. Its own bound, since a job's room wait is most of a day.
const CANARY_ROOM_WAIT: Duration = if cfg!(test) { Duration::from_secs(2) } else { CANARY_TIMEOUT };

/// What one try at a job's box came to.
enum Try {
    Ended(Ended),
    /// Its node had no room for the box (wicket's "no room on this node"): worth trying again.
    NoRoom(String),
    /// Its box neither fetched nor ended within the wait cap, and is to be stopped (mf-kqun): its
    /// run id (if known) and what to say. Back in line, but only the first time.
    Capped(Option<String>, String),
    /// Its spawn's answer named no run (or its run was listed), its no-run deadline passed without
    /// a fetch, and wicket's children listed no box of its name or the box never fetched
    /// (mf-hg1.3): its slot has moved to the next generation, so a late box of it is refused; a
    /// known old run is stopped, and the job asks again, at most LOST_ASKS_MAX times.
    Lost(Option<String>, String),
}

/// While a job waits for room, its reason is said again this often even though the refusal hasn't
/// changed (mf-7n5: a 2 h wait otherwise read as one line and no news).
const NO_ROOM_DETAIL_EVERY: Duration = if cfg!(test) { Duration::from_secs(10) } else { Duration::from_secs(600) };

/// wicket's subset rule: a child's memory_reserve may not be less than its parent zone's
/// (mf-a0a: a wrong or rolled-back zone reserve refused every job box before it started).
fn memory_reserve_refused(s: &str) -> bool {
    s.contains("memory_reserve") && s.contains("less than this zone's")
}

/// The same rule for cpus_reserve (mf-v3lw): a reserve below the zone's floor is refused.
fn cpus_reserve_refused(s: &str) -> bool {
    s.contains("cpus_reserve") && s.contains("less than this zone's")
}

/// wicket's refusal of a warm directory its zone doesn't take: one its parent doesn't declare, a key
/// outside the declared prefix, or a zone protocol its nodes don't speak yet (mf-9yp: a key with an
/// empty segment, and a zone declaration ahead of the nodes, each stopped every job box at start).
fn warm_refused(s: &str) -> bool {
    s.contains("warm directory")
}

/// wicket's refusal of a fetch box's reach with `decode_slash` when the parent mf.yaml doesn't
/// allow it (a rollback to an older mf.yaml): "reach rule N: decode_slash segment 1 for <host>:
/// this zone doesn't decide an encoded slash there". Asking again once without it keeps crates and
/// unscoped npm packages fetching. Only a refusal naming decode_slash counts.
fn decode_slash_refused(s: &str) -> bool {
    s.contains("decode_slash")
}

/// Whether a box was refused for something that frees up: room on its node, one of this box's
/// child slots (`max_children`; a child that ends gives its slot back), or its image reaching
/// its node.
/// Whether a spawn's answer is wicket queueing it while its control host is away ("queued: spawn
/// needs approval, and wicket's control host is unreachable from your node. It is made as q-...").
fn queued(said: &str) -> bool {
    said.trim_start().starts_with("queued:") && first_run_id(said).is_none()
}

pub(crate) fn no_room(s: &str) -> bool {
    // wicket's own flag on a box it refused for room (run_finished and children carry it): when
    // it is there, it decides. Only a spawn's error text (no field of its own) and an answer
    // without the flag fall to the phrases below (mf-fw1r).
    if refused_for_room_field(s) == Some(true) {
        return true;
    }
    no_room_phrase(s)
}

/// wicket's `refused_for_room` as a JSON field, wherever a JSON object in `s` has it (a
/// `run_finished` body, or one nested in a child's record): Some(flag) of the first one found,
/// None when `s` carries none. wicket sets it true only for a box its node refused for room
/// (docs/reference/mcp-tools.md, `await_message`); its other refusals (the ledger, the control
/// host, a spawn's placement) are text only, so those are read by their phrases.
fn refused_for_room_field(s: &str) -> Option<bool> {
    fn find(v: &serde_json::Value) -> Option<bool> {
        match v {
            serde_json::Value::Object(m) => m.get("refused_for_room").and_then(|f| f.as_bool()).or_else(|| m.values().find_map(find)),
            serde_json::Value::Array(a) => a.iter().find_map(find),
            _ => None,
        }
    }
    if !s.contains("refused_for_room") {
        return None;
    }
    s.match_indices('{').find_map(|(i, _)| serde_json::Deserializer::from_str(&s[i..]).into_iter::<serde_json::Value>().next().and_then(|r| r.ok()).as_ref().and_then(find))
}

/// The phrases of wicket's refusals that free up (the fallback when no field says so).
fn no_room_phrase(s: &str) -> bool {
    s.contains("no room on this node") || s.contains("no room for the box") || (s.contains("may start at most") && s.contains("boxes"))
        // Its image didn't reach the node it was placed on (mf-7b2.25: wicket's delivery to ovh
        // was cut off): asking again may place it elsewhere, or find the image there by then.
        || (s.contains("didn't start") && s.contains("getting image"))
        // The scheduler's own refusal for a box placed with {"any": true}: no node of the tenant
        // has room (or the label) for it now.
        || s.contains("no node of this tenant may take this box now")
        // wicket's ledger was held by another of its processes and the spawn gave up waiting for
        // its lock: wicket says to try again (2026-12-13: run 4047 errored after waiting 1h45m).
        || (s.contains("the ledger is busy") && s.contains("try again"))
        // wicket's control host was briefly out of reach, and wicket says to retry in a minute
        // (2026-12-13: pen's run 4384 errored before its box started).
        || (s.contains("the control host is unreachable") && s.contains("Retry"))
        // The room is held for wakes that asked for it first, and wicket says to ask again once
        // they have started (2026-12-16: run 4650 errored before its box started).
        || (s.contains("the room that would take this box is held for") && s.contains("waiting wake") && s.contains("ask again once they have started"))
}

/// Which kind of refusal `s` is (mf-8o9.1): mf's own cap on boxes, something wicket says to ask
/// again about, or no room for this box.
fn refusal_kind(s: &str) -> crate::ci_line::Refusal {
    use crate::ci_line::Refusal;
    if s.contains("may start at most") && s.contains("boxes") {
        Refusal::Cap
    } else if (s.contains("the ledger is busy") && s.contains("try again"))
        || (s.contains("the control host is unreachable") && s.contains("Retry"))
        || (s.contains("the room that would take this box is held for") && s.contains("waiting wake") && s.contains("ask again once they have started"))
        || s.contains("CI is draining")
    {
        Refusal::Transient
    } else {
        Refusal::NoRoom
    }
}

/// A job's place among those allowed to prepare their box (mf-8o9.3): until it is among the line's
/// first PREPARE_AHEAD it makes no checkout and packs no payload, so a flood of waiting runs doesn't
/// fill the disk. Released when its job box starts, or when it is dropped.
pub(crate) struct PrepareTicket {
    line: Arc<crate::ci_line::Line>,
    id: u64,
}

impl Drop for PrepareTicket {
    fn drop(&mut self) {
        self.line.release_ticket(self.id);
    }
}

thread_local! {
    /// The ticket of the job this thread runs, until its job box starts.
    static TICKET: std::cell::RefCell<Option<PrepareTicket>> = const { std::cell::RefCell::new(None) };
}

/// This thread's job asks to prepare its box on `gateway`'s line, and waits until it may: true, or
/// false when `stopped` says its run was stopped meanwhile. The ticket is its own until its job box
/// starts (`Seat::started`) or `release_prepare` is called.
pub(crate) fn wait_to_prepare(gateway: &str, stopped: &dyn Fn() -> bool) -> bool {
    let line = crate::ci_line::line_for(gateway);
    let id = line.take_ticket(JOB_CLASS.get(), JOB_AGE.get(), CURRENT_JOB.with(|c| c.borrow().clone()));
    TICKET.with(|t| *t.borrow_mut() = Some(PrepareTicket { line: line.clone(), id }));
    loop {
        if stopped() {
            release_prepare();
            return false;
        }
        if line.wait_prepare(id, Duration::from_millis(if cfg!(test) { 50 } else { 500 })) {
            return true;
        }
    }
}

/// A job asks to prepare its box on `gateway`'s line without a thread to wait for it (mf-8o9.3.2):
/// `grant` runs when its place comes (see `Line::take_ticket_cb`). The ticket is the job's place:
/// dropping it gives it back, and `keep_prepare_ticket` hands it to the job's thread once granted.
pub(crate) fn ask_to_prepare(gateway: &str, class: u8, age: u64, label: (String, u64, String), grant: Box<dyn FnOnce() + Send>) -> PrepareTicket {
    let line = crate::ci_line::line_for(gateway);
    let id = line.take_ticket_cb(class.min(CLASS_BRANCH), age, Some(label), grant);
    PrepareTicket { line, id }
}

/// This thread's job holds `ticket` (granted to it by callback), until its job box starts or
/// `release_prepare` is called.
pub(crate) fn keep_prepare_ticket(ticket: PrepareTicket) {
    TICKET.with(|t| *t.borrow_mut() = Some(ticket));
}

/// Gives this thread's place among those preparing back (idempotent).
pub(crate) fn release_prepare() {
    TICKET.with(|t| *t.borrow_mut() = None);
}

/// A job's seat in the line for its box (mf-8o9.1): it joins when it first asks, waits for its turn,
/// and leaves with its box (or when it gives up). Dropping it frees the room it may have held in
/// the walk, and tells the offering loop a box ended.
struct Seat {
    line: Arc<crate::ci_line::Line>,
    class: u8,
    age: u64,
    size: String,
    since: Instant,
    /// A job's own box (not its fetch box): its start gives the thread's prepare ticket back.
    job_box: bool,
    /// The job it is the box of: (repo, run, job).
    label: Option<(String, u64, String)>,
    id: Option<u64>,
    /// Its turn has come and it hasn't answered yet.
    turn_open: bool,
    /// What its node reserves for its box, as the queue shows it (mf-xpgf).
    reserve: Value,
    /// How many of its boxes neither fetched nor ended within the wait cap (mf-kqun).
    cap_hits: u32,
    /// How many of its spawns were lost: no run named, no box listed (mf-hg1.3).
    lost_asks: u32,
}

impl Seat {
    /// Whether a drain holds this seat's box back (mf-ivaz): only one of a run it neither lets
    /// through nor found going; a seat with no run label is held while it drains.
    fn drain_holds(&self) -> bool {
        crate::ci_drain::draining() && self.label.as_ref().is_none_or(|(repo, run, _)| crate::ci_drain::holds_run(repo, *run))
    }

    fn new(gateway: &str, child: &Child) -> Seat {
        Seat { line: crate::ci_line::line_for(gateway), class: JOB_CLASS.get(), age: JOB_AGE.get(), size: format!("{}/{}", child.memory, child.cpus), since: Instant::now(), job_box: child.job_box, label: CURRENT_JOB.with(|c| c.borrow().clone()), id: None, turn_open: false, reserve: reservation(child), cap_hits: 0, lost_asks: 0 }
    }

    /// Joins the line, if it isn't on it: its place's id.
    fn join(&mut self) -> u64 {
        let fresh = self.id.is_none();
        let id = *self.id.get_or_insert_with(|| self.line.join(self.class, self.age, self.size.clone(), self.since, None, self.label.clone()));
        if fresh {
            self.line.set_reserve(id, self.reserve.clone());
        }
        id
    }

    /// Joins the line, if it isn't on it, as a job wicket just refused room for `why` (mf-bbfh):
    /// waking nobody, so it isn't asked again at once.
    fn join_refused(&mut self, why: &str) -> u64 {
        let fresh = self.id.is_none();
        let id = *self.id.get_or_insert_with(|| self.line.join_refused(self.class, self.age, self.size.clone(), self.since, self.label.clone(), why));
        if fresh {
            self.line.set_reserve(id, self.reserve.clone());
        }
        id
    }

    /// Waits up to `poll` for its turn, joining the line first if it isn't on it.
    fn wait_turn(&mut self, poll: Duration) -> bool {
        let id = self.join();
        let mine = self.line.wait_turn(id, poll);
        self.turn_open |= mine;
        mine
    }

    /// Its box started: it leaves the line, and the loop goes on to the next job.
    fn started(&mut self) {
        if let (true, Some(id)) = (self.turn_open, self.id.take()) {
            self.line.answer(id, crate::ci_line::Answer::Started);
        }
        self.turn_open = false;
        if self.job_box {
            release_prepare();
        }
    }

    /// Wicket refused its box: it keeps its place.
    /// Its box's reservation is now `child`'s (a refused reserve was dropped): the queue says so.
    fn reserved(&mut self, child: &Child) {
        self.reserve = reservation(child);
        if let Some(id) = self.id {
            self.line.set_reserve(id, self.reserve.clone());
        }
    }

    fn refused(&mut self, why: &str) {
        if let (true, Some(id)) = (self.turn_open, self.id) {
            self.line.answer(id, crate::ci_line::Answer::Refused(refusal_kind(why), why.to_string()));
        }
        self.turn_open = false;
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            if self.turn_open {
                self.line.answer(id, crate::ci_line::Answer::Left);
            }
            self.line.leave(id);
        }
        self.line.kick();
    }
}

/// How often a job in line checks its run wasn't stopped and its wait hasn't run out.
const ROOM_TURN_POLL: Duration = if cfg!(test) { Duration::from_millis(50) } else { Duration::from_secs(1) };

/// (tests only) How long the jobs asking this gateway for boxes may wait, where a test needs longer
/// than the short wait the tests otherwise have, whatever the load of the machine.
#[cfg(test)]
static TEST_ROOM_WAIT: Mutex<Vec<(String, Duration)>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn set_test_room_wait(gateway: &str, wait: Duration) {
    let mut g = TEST_ROOM_WAIT.lock().unwrap();
    g.retain(|(k, _)| k != gateway);
    g.push((gateway.to_string(), wait));
}

/// (tests only) The grace past a job's timeout for the boxes of a gateway, where a test drives a
/// box's deadline (mf-8o9.3.5) and can't wait GRACE for it.
#[cfg(test)]
static TEST_GRACE: Mutex<Vec<(String, Duration)>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn set_test_grace(gateway: &str, grace: Duration) {
    let mut g = TEST_GRACE.lock().unwrap();
    g.retain(|(k, _)| k != gateway);
    g.push((gateway.to_string(), grace));
}

/// How long after its spawn a box that hasn't fetched its payload is first looked up in wicket's
/// state of this box's runs, and how often again (mf-pxkb, Oval 23 Dec: wicket ended boxes within
/// 2 to 3 minutes, at its own 120 s start limit or refused for CPU at start, and mf, never hearing
/// a run_finished, waited up to 1800 s). 60 s, not wicket's 120 s start limit (mf-hg1.2): wicket
/// lost 124 end notices in a day (wk-pbo1d), many of boxes refused for room a second after their
/// spawn, which then held their job's place for minutes. One `children` call a tick asks for every
/// due box of the gateway at once.
#[cfg_attr(test, allow(dead_code))]
const PROBE_AFTER: Duration = Duration::from_secs(60);
#[cfg_attr(test, allow(dead_code))]
const PROBE_EVERY: Duration = Duration::from_secs(60);

/// (tests only) A gateway's probe times, where a test drives it: unset, the tests' gateways (most
/// of which know no `children`) are never asked.
#[cfg(test)]
static TEST_PROBE: Mutex<Vec<(String, Duration, Duration)>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn set_test_probe(gateway: &str, after: Duration, every: Duration) {
    let mut g = TEST_PROBE.lock().unwrap();
    g.retain(|(k, _, _)| k != gateway);
    g.push((gateway.to_string(), after, every));
}

/// (tests only) How long a gateway's `children` call may take before it counts as unanswered.
#[cfg(test)]
static TEST_CHILDREN_TIMEOUT: Mutex<Vec<(String, Duration)>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn set_test_children_timeout(gateway: &str, timeout: Duration) {
    let mut g = TEST_CHILDREN_TIMEOUT.lock().unwrap();
    g.retain(|(k, _)| k != gateway);
    g.push((gateway.to_string(), timeout));
}

/// How long mf waits for wicket's `children` answer: a late or failed answer proves nothing.
fn children_call_timeout(gateway: &str) -> Duration {
    #[cfg(test)]
    if let Some((_, t)) = TEST_CHILDREN_TIMEOUT.lock().unwrap().iter().find(|(k, _)| k == gateway) {
        return *t;
    }
    let _ = gateway;
    Duration::from_secs(30)
}

/// When (after its spawn) and how often a box of `gateway` that hasn't fetched its payload is
/// looked up in wicket's state; None: never (tests that didn't ask for it).
fn probe_times(gateway: &str) -> Option<(Duration, Duration)> {
    #[cfg(test)]
    return TEST_PROBE.lock().unwrap().iter().find(|(k, _, _)| k == gateway).map(|(_, a, e)| (*a, *e));
    #[cfg(not(test))]
    {
        let _ = gateway;
        Some((PROBE_AFTER, PROBE_EVERY))
    }
}

/// How long past its timeout a box of `gateway` has: GRACE, or a test's own.
fn grace(gateway: &str) -> Duration {
    #[cfg(test)]
    if let Some((_, g)) = TEST_GRACE.lock().unwrap().iter().find(|(k, _)| k == gateway) {
        return *g;
    }
    #[cfg(not(test))]
    let _ = gateway;
    GRACE
}

#[cfg(test)]
fn test_room_wait(gateway: &str, default: Duration) -> Duration {
    TEST_ROOM_WAIT.lock().unwrap().iter().find(|(g, _)| g == gateway).map_or(default, |(_, w)| *w)
}

/// How long mf waits for wicket's answer to a spawn: past it, the spawn is a box that never
/// started (mf-gdya, Oval: runs 9329 and 9333 timed out reading it). Shorter in tests.
const SPAWN_CALL_TIMEOUT: Duration = if cfg!(test) { Duration::from_secs(15) } else { Duration::from_secs(60) };

/// How long a job may wait for room for its box (mf-1t0): past it, the job ends as not run (an
/// error, rerun with `mf ci run`), never as a test failure. Long, so in practice it waits.
pub const ROOM_WAIT_MAX: Duration = if cfg!(test) { Duration::from_secs(10) } else { Duration::from_secs(12 * 3600) };

#[allow(clippy::too_many_arguments)]
fn run_child(r: &SpawnRunner, feed: &Feed, child: &Child, secret: &str, log: &Arc<Mutex<File>>, timeout: Duration, room_wait: Duration, record: Option<&BoxRecord>) -> Result<Ended> {
    let since = Instant::now();
    // A spawn refused for its memory_reserve clears it here, so the retry and any later room
    // retry carry none, and the refusal is logged once (mf-a0a).
    let mut child = *child;
    let kind = box_kind(&child);
    // The job log says when it began waiting for room, so a long wait reads as one (mf-og6).
    {
        let mut f = log.lock().unwrap();
        append_log_best_effort(&mut f, &format!("microforge: {kind} box waiting for room since {}\n", crate::base::now()));
    }
    let mut seat = Seat::new(&r.gateway, &child);
    // The last refusal said, and when: say it again only when it changes or ten minutes pass.
    let mut no_room_said: Option<(String, Instant)> = None;
    loop {
        // Its run already failed (a merge queue run, mf-b5a): it doesn't ask for a box at all. A
        // fetch box is never stopped with its run: other runs' jobs share it (mf-3i7), and would end
        // with the stopped run's end. Its job stops when the fetch is done and asks for its own box.
        if let Some(over) = wait_over(&r.gateway, child.job_box && run_stopped(), since, room_wait) {
            return Err(over);
        }
        // Wait for its turn in the line: the offering loop asks each job in order, from main's down.
        if !seat.wait_turn(ROOM_TURN_POLL) {
            continue;
        }
        match take_turn(r, feed, &mut child, secret, log, timeout, &mut seat, record, since, room_wait, &mut no_room_said)? {
            Some(e) => return Ok(e),
            None => continue,
        }
    }
}

/// Whether a job waiting for room no longer waits: its run was stopped (`stopped`), or its wait for
/// room (`room_wait` since `since`) has run out. The error it ends with.
fn wait_over(gateway: &str, stopped: bool, since: Instant, room_wait: Duration) -> Option<anyhow::Error> {
    if stopped {
        return Some(anyhow::anyhow!("{STOPPED}"));
    }
    #[cfg(test)]
    let room_wait = test_room_wait(gateway, room_wait);
    #[cfg(not(test))]
    let _ = gateway;
    (since.elapsed() >= room_wait).then(|| not_run(since, "it waited in line for its turn"))
}

/// A job that waited `since` for room and got none: an error saying so (an error, rerun with `mf ci
/// run`, never a test failure: mf-1t0).
fn not_run(since: Instant, why: &str) -> anyhow::Error {
    infra_end(crate::ci_causes::NO_ROOM, format!("not run: no node had room for its box in {} min ({why}); mf ci run asks again", since.elapsed().as_secs() / 60))
}

/// Stops a known run whose box never fetched in time, on a short thread: the decision and the next
/// ask must not wait for wicket's stop call (review round 2 finding 2).
fn stop_lost_run(gateway: &str, run: Option<String>, log: &Arc<Mutex<File>>) {
    let Some(run) = run else { return };
    let (gw, log) = (gateway.to_string(), Arc::clone(log));
    let _ = std::thread::Builder::new().name("stopping a lost box's run".into()).spawn(move || {
        let said = call(&gw, "stop_child", json!({ "child": run, "grace_seconds": 5 }), Duration::from_secs(30));
        let mut f = log.lock().unwrap();
        match said {
            Ok(_) => append_log_best_effort(&mut f, &format!("microforge: stopped its box {run}: it was listed, but did not fetch its payload by the no-run deadline\n")),
            Err(e) => append_log_best_effort(&mut f, &format!("microforge: stopping its box {run}, which did not fetch its payload by the no-run deadline, failed ({e:#}); it may still hold room\n")),
        }
    });
}

/// The job's turn has come (its seat's turn is open): it asks wicket for its box. Some(end): the box
/// ran and ended; None: no room, so it keeps its place and waits for its next turn; an error ends it.
/// This thread waits for the box's end (a fetch box's, a canary's); a parked job box's is the
/// ticker's (`Waiting::on_turn`, mf-8o9.3.5).
#[allow(clippy::too_many_arguments)]
fn take_turn(r: &SpawnRunner, feed: &Feed, child: &mut Child, secret: &str, log: &Arc<Mutex<File>>, timeout: Duration, seat: &mut Seat, record: Option<&BoxRecord>, since: Instant, room_wait: Duration, no_room_said: &mut Option<(String, Instant)>) -> Result<Option<Ended>> {
    // A drain (mf-8o9.4) takes no new box: if our turn was already handed out as the drain
    // turned on, give it back without asking wicket; the line offers it once the drain is off.
    // Not for a run the drain lets through or one going as it came on (mf-ivaz).
    if seat.drain_holds() {
        seat.refused(DRAINING);
        return Ok(None);
    }
    let asked = ask_for_box(r, feed, child, secret, log, timeout, seat, record, since);
    seat.reserved(child);
    if let Err(e) = &asked {
        record_spawn_attempt(record, "not-started", &format!("{e:#}"));
    }
    if let Ok(Asked::NoRoom(why)) = &asked {
        record_spawn_attempt(record, "no-room", why);
    }
    let t = match asked? {
        Asked::Running(mut w) => {
            let t = watch_here(r, feed, &mut w);
            record_attempt(record, &w, &t, feed.node(secret));
            t
        }
        Asked::NoRoom(why) => Try::NoRoom(why),
    };
    match t {
        Try::Ended(e) => Ok(Some(e)),
        Try::Capped(run, why) => match cap_hit(&r.gateway, seat, log, run.as_deref(), &why, r.start_timeout * START_WAIT_FACTOR) {
            Ok(()) => {
                no_room_yet(&r.gateway, seat, log, since, room_wait, no_room_said, &why)?;
                Ok(None)
            }
            Err(end) => Ok(Some(Ended::Box(end))),
        },
        Try::NoRoom(why) => {
            no_room_yet(&r.gateway, seat, log, since, room_wait, no_room_said, &why)?;
            Ok(None)
        }
        Try::Lost(run, why) => {
            stop_lost_run(&r.gateway, run, log);
            if !lost_again(seat, log, &why) {
                no_room_yet(&r.gateway, seat, log, since, room_wait, no_room_said, &why)?;
            }
            Ok(None)
        }
    }
}

/// How many lost spawns (mf-hg1.3) one job's box asks again for at once: a lookup that missed a
/// box during a control host switch costs a second box's room, never two runs of the job (the
/// feed answers only the newest spawn's secret). Past it, a lost spawn counts as a refusal for
/// room: the job waits for its next turn in line, as long as its wait for room lasts, so a wicket
/// that keeps losing answers is neither asked in a loop nor fails the job at once.
const LOST_ASKS_MAX: u32 = 3;

/// A spawn of the job's box was lost (`why`): its log says so and why, every time. True: ask
/// again at once; false (past LOST_ASKS_MAX): wait in line as for room.
fn lost_again(seat: &mut Seat, log: &Mutex<File>, why: &str) -> bool {
    seat.lost_asks += 1;
    let mut f = log.lock().unwrap();
    if seat.lost_asks > LOST_ASKS_MAX {
        append_log_best_effort(&mut f, &format!("microforge: {why}; that is {} lost spawns of this job's box: it waits for its next turn in line, as for room, under a new name (mf-hg1.3)\n", seat.lost_asks));
        return false;
    }
    append_log_best_effort(&mut f, &format!("microforge: {why}; asking for its box again (lost spawn {} of {LOST_ASKS_MAX} asked again at once) under a new name and secret: should the first turn up late, the job feed refuses it the job, and it ends by itself (mf-hg1.3)\n", seat.lost_asks));
    true
}

/// MiB as people say them: 4608 is "4.5g", 512 is "512m".
fn mb_words(mb: u64) -> String {
    if mb < 1024 {
        return format!("{mb}m");
    }
    let g = format!("{:.1}", mb as f64 / 1024.0);
    format!("{}g", g.strip_suffix(".0").unwrap_or(&g))
}

/// What its node reserves for a box beside its limits (mf-xpgf), for the queue: `memory_mb` and
/// `cpus` are null where it reserves the limit (wicket's default), and `text` says it.
fn reservation(child: &Child) -> Value {
    let text = match (child.memory_reserve, child.cpus_reserve) {
        (None, None) => "reserves its limit".to_string(),
        (m, c) => format!("reserves {}/{}", m.map_or_else(|| child.memory.to_string(), mb_words), c.map_or_else(|| child.cpus.to_string(), |c| c.to_string())),
    };
    json!({ "memory_mb": child.memory_reserve, "cpus": child.cpus_reserve, "text": text })
}

/// How many boxes of one job may hit the wait cap before the job fails (mf-kqun).
const CAP_HITS_MAX: u32 = 2;

/// A box hit the wait cap (mf-kqun): stop it, so no orphan holds room, and count it. Err(why) once
/// it is the job's second: the job's end, not another turn in the line.
fn cap_hit(gateway: &str, seat: &mut Seat, log: &Mutex<File>, run: Option<&str>, why: &str, waited: Duration) -> Result<(), String> {
    seat.cap_hits += 1;
    if let Some(run) = run {
        let said = call(gateway, "stop_child", json!({ "child": run, "grace_seconds": 5 }), Duration::from_secs(30));
        let mut f = log.lock().unwrap();
        match said {
            Ok(_) => append_log_best_effort(&mut f, &format!("microforge: stopped its box {run}: it neither fetched its payload nor ended in {}s\n", waited.as_secs())),
            Err(e) => append_log_best_effort(&mut f, &format!("microforge: stopping its box {run} failed ({e:#}); it may still hold room\n")),
        }
    }
    if seat.cap_hits >= CAP_HITS_MAX {
        return Err(format!("its box never fetched its payload (waited {} min twice with no word from wicket)", (waited.as_secs() / 60).max(1)));
    }
    let _ = why;
    Ok(())
}

/// What a turn given back for a drain says (mf-8o9.4).
const DRAINING: &str = "CI is draining: no new runs start";

/// Wicket had no room for a job's box (`why`): it keeps its place in the line, and its log says so
/// once for the phase; an error once its wait for room (`room_wait` since `since`) is over.
fn no_room_yet(gateway: &str, seat: &mut Seat, log: &Mutex<File>, since: Instant, room_wait: Duration, no_room_said: &mut Option<(String, Instant)>, why: &str) -> Result<()> {
    // It keeps its place in the line (its refusal is the loop's to read).
    seat.refused(why);
    #[cfg(test)]
    let room_wait = test_room_wait(gateway, room_wait);
    #[cfg(not(test))]
    let _ = gateway;
    // A box's end message says its reason after the sender's record, and its message id and run
    // make each end's first characters differ: its status and cause are the reason (mf-bbfh).
    let detail = end_words(why);
    if since.elapsed() + crate::ci_line::OFFER_EVERY >= room_wait {
        return Err(not_run(since, &detail));
    }
    // One line for the phase, not one per attempt (mf-7n5), but with the reason
    // visible: the refusal's own text, again when it changes or every ten minutes.
    let say = no_room_said.as_ref().is_none_or(|(last, at)| last != &detail || at.elapsed() >= NO_ROOM_DETAIL_EVERY);
    if say {
        let mut f = log.lock().unwrap();
        append_log_best_effort(&mut f, &format!("microforge: no room on the node for the job's box yet; it keeps its place in line and is offered room whenever a box ends, and every {}s; its timeout starts with its box ({detail})\n", crate::ci_line::OFFER_EVERY.as_secs()));
        *no_room_said = Some((detail, Instant::now()));
    }
    Ok(())
}

/// A job box's spec, owned: for a box whose wait outlives the thread that asked for it (mf-8o9.3.2).
#[derive(Debug, Clone)]
struct ChildSpec {
    name: String,
    image: Option<String>,
    memory: String,
    cpus: u32,
    job_box: bool,
    avoid: Vec<String>,
    prefer: Vec<String>,
    only: Vec<String>,
    git: Option<GitReads>,
    memory_reserve: Option<u64>,
    cpus_reserve: Option<f64>,
    warm: Vec<Warm>,
}

impl ChildSpec {
    fn of(c: &Child) -> ChildSpec {
        ChildSpec {
            name: c.name.into(),
            image: c.image.map(Into::into),
            memory: c.memory.into(),
            cpus: c.cpus,
            job_box: c.job_box,
            avoid: c.nodes.avoid.to_vec(),
            prefer: c.nodes.prefer.to_vec(),
            only: c.nodes.only.to_vec(),
            git: c.git.cloned(),
            memory_reserve: c.memory_reserve,
            cpus_reserve: c.cpus_reserve,
            warm: c.warm.to_vec(),
        }
    }

    fn child(&self) -> Child<'_> {
        Child {
            name: &self.name,
            image: self.image.as_deref(),
            memory: &self.memory,
            cpus: self.cpus,
            reach: &[],
            job_box: self.job_box,
            nodes: Nodes { avoid: &self.avoid, prefer: &self.prefer, only: &self.only },
            git: self.git.as_ref(),
            memory_reserve: self.memory_reserve,
            cpus_reserve: self.cpus_reserve,
            warm: &self.warm,
            zone: None,
        }
    }
}

/// A job thread's own state (its class and age, its job, its run's hooks, its prepare ticket),
/// carried to each thread that takes the job's box up while it has no thread (mf-8o9.3.2).
struct JobLocals {
    class: u8,
    age: u64,
    job: Option<(String, u64, String)>,
    hook: Option<BoxHook>,
    stop: Option<Arc<std::sync::atomic::AtomicBool>>,
    box_job: Option<BoxJob>,
    ticket: Option<PrepareTicket>,
}

impl JobLocals {
    /// This thread's, its prepare ticket taken from it.
    fn take() -> JobLocals {
        JobLocals {
            class: JOB_CLASS.get(),
            age: JOB_AGE.get(),
            job: CURRENT_JOB.with(|c| c.borrow().clone()),
            hook: BOX_HOOK.with(|f| f.borrow().clone()),
            stop: run_stop(),
            box_job: BOX_JOB.with(|c| c.borrow().clone()),
            ticket: TICKET.with(|t| t.borrow_mut().take()),
        }
    }

    /// Makes them this thread's, until `leave`.
    fn enter(&mut self) {
        JOB_CLASS.set(self.class);
        JOB_AGE.set(self.age);
        CURRENT_JOB.with(|c| *c.borrow_mut() = self.job.clone());
        BOX_HOOK.with(|f| *f.borrow_mut() = self.hook.clone());
        RUN_STOP.with(|s| *s.borrow_mut() = self.stop.clone());
        BOX_JOB.with(|c| *c.borrow_mut() = self.box_job.clone());
        TICKET.with(|t| *t.borrow_mut() = self.ticket.take());
    }

    /// Takes them back from this thread (its ticket is gone once its job box started).
    fn leave(&mut self) {
        self.ticket = TICKET.with(|t| t.borrow_mut().take());
        CURRENT_JOB.with(|c| *c.borrow_mut() = None);
        BOX_HOOK.with(|f| *f.borrow_mut() = None);
        RUN_STOP.with(|s| *s.borrow_mut() = None);
        BOX_JOB.with(|c| *c.borrow_mut() = None);
    }

    fn stopped(&self) -> bool {
        self.stop.as_ref().is_some_and(|s| s.load(std::sync::atomic::Ordering::SeqCst))
    }
}

/// What a job whose box waits with no thread does with the box's end: run on whichever thread ends
/// it (the job's box ran, or its wait was over), with that thread's place under MAX_JOB_THREADS when
/// it has one, for the job to give back before its run's bookkeeping (mf-8o9.3.5).
pub(crate) type BoxDone = Box<dyn FnOnce(Result<BoxEnd>, Option<JobThread>) + Send>;

/// A job's own box, run as `run_retrying` runs it (one more box on another node after an
/// infrastructure end, one more try of mf's own setup), but with no thread waiting for its turn in
/// the line (mf-8o9.3.2) or for its end (mf-8o9.3.5): this thread packs its payload and parks it;
/// the line's turn starts a thread that asks wicket for its box and hands it to its gateway's
/// ticker; a stopped run or a wait for room run out ends it at the line's next walk. `done` gets
/// its end. The job's own thread-locals (its class, job, run, hooks and prepare ticket) go with it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_parked(r: &SpawnRunner, feed: &'static Feed, child: &Child, boxdir: &Path, log: &Path, timeout: Duration, result: Option<&Path>, mf_out: Option<&Path>, root: &Path, retry: Option<&LimitRetry>, done: BoxDone) {
    let mut spec = ChildSpec::of(child);
    for n in retry.and_then(|r| r.node.clone()).into_iter().chain(avoid_or_empty(root, None)) {
        if !spec.avoid.contains(&n) {
            spec.avoid.push(n);
        }
    }
    let p = Parked {
        r: r.clone(),
        feed,
        spec,
        boxdir: boxdir.to_path_buf(),
        log_path: log.to_path_buf(),
        timeout,
        result: result.map(Path::to_path_buf),
        mf_out: mf_out.map(Path::to_path_buf),
        root: root.to_path_buf(),
        room_wait: ROOM_WAIT_MAX,
        locals: JobLocals::take(),
        retried_setup: false,
        spent: retry.map(|r| match &r.infra {
            Some(why) => Spent::Infra(why.clone()),
            None => Spent::Limit(r.node.clone()),
        }),
        first_started: false,
        done: Some(done),
    };
    p.start(None);
}

/// Why a job's one retry was spent on the box that runs now.
enum Spent {
    /// The first box ended for the infrastructure's sake (mf-30k): why.
    Infra(String),
    /// The first box reached its time limit (mf-9sp4): on which node, if wicket named one.
    Limit(Option<String>),
}

/// A parked job box, across its attempts.
struct Parked {
    r: SpawnRunner,
    feed: &'static Feed,
    spec: ChildSpec,
    boxdir: std::path::PathBuf,
    log_path: std::path::PathBuf,
    timeout: Duration,
    result: Option<std::path::PathBuf>,
    mf_out: Option<std::path::PathBuf>,
    root: std::path::PathBuf,
    room_wait: Duration,
    locals: JobLocals,
    /// mf's own setup failed once and was tried again (mf-cgr): the one retry is spent.
    retried_setup: bool,
    /// This is the box run again, the job's one retry: why.
    spent: Option<Spent>,
    /// Whether the first box had started the job before it ended (mf-gdya review: `BoxEnd::fetched`).
    first_started: bool,
    done: Option<BoxDone>,
}

impl Parked {
    /// Begins an attempt (its payload, its slot) and parks it in the line, or ends the job. `slot`:
    /// this thread's place under MAX_JOB_THREADS, if it has one, for `end`.
    fn start(mut self, slot: Option<JobThread>) {
        self.locals.enter();
        let begun = loop {
            let child = self.spec.child();
            let stop = self.locals.stop.clone();
            // Recorded with its box: a restarted mf gives a job that had its retry no other.
            if let Some(job) = self.locals.box_job.as_mut() {
                job.retry_of = match &self.spent {
                    Some(Spent::Limit(node)) => Some(node.clone().unwrap_or_default()),
                    Some(Spent::Infra(_)) => Some(String::new()),
                    None => self.retried_setup.then(String::new),
                };
            }
            match begin_attempt(self.feed, &child, &self.boxdir, &self.log_path, self.timeout, self.result.as_deref(), self.mf_out.as_deref(), self.locals.box_job.clone(), stop) {
                Ok(a) => break Ok(a),
                // mf's own setup failing (packing the payload, say) never started the box, so it isn't
                // the job's: it gets the one retry an infrastructure end gets (mf-cgr).
                Err(e) if is_setup_failure(&e) && !self.retried_setup && self.spent.is_none() => {
                    self.retried_setup = true;
                    let line = format!("microforge: retried: mf's own setup failed: {e:#}\n");
                    append_line(&self.log_path, &line);
                }
                Err(e) => break Err(e),
            }
        };
        let att = match begun {
            Ok(a) => a,
            Err(e) => {
                self.locals.leave();
                self.end(Err(e), slot);
                return;
            }
        };
        {
            let mut f = att.log.lock().unwrap();
            append_log_best_effort(&mut f, &format!("microforge: job box waiting for room since {}\n", crate::base::now()));
        }
        let seat = Seat::new(&self.r.gateway, &self.spec.child());
        self.locals.leave();
        Waiting { p: self, att, seat, since: Instant::now(), no_room_said: None }.park();
    }

    /// The attempt is over: the job ends with it, or runs once more on another node: one retry in
    /// all, for an infrastructure end (mf-30k) or a time limit reached (mf-9sp4).
    fn finish(mut self, att: Attempt, ended: Result<Ended>, slot: Option<JobThread>) {
        let end = match end_attempt(self.feed, att, ended, true) {
            Ok(end) => end,
            Err(e) => return self.end(Err(e), slot),
        };
        if let Some(Spent::Limit(first)) = &self.spent {
            limit_retry_ran(&self.root, &self.log_path, first.as_deref(), &end);
        }
        if let Some(why) = job_infrastructure(&end.ended) {
            record_failure(&self.root, end.node.as_deref(), &why);
            // An infrastructure end after the retry is spent ends the job as an error naming both
            // ends (mf-gdya): never the job's failure.
            if self.spent.is_some() || self.retried_setup {
                let started = self.first_started || end.fetched;
                let node = end.node.clone();
                let e = match &self.spent {
                    Some(Spent::Infra(first)) => infra_twice(Some(first), &why, node, started),
                    Some(Spent::Limit(_)) => infra_after_limit(&why, node, started),
                    None => infra_twice(None, &why, node, started),
                };
                return self.end(Err(e), slot);
            }
            let line = match &end.node {
                Some(n) => format!("microforge: retried on {n}: {why}\n"),
                None => format!("microforge: retried: {why}\n"),
            };
            self.spent = Some(Spent::Infra(why));
            return self.again(end, &line, slot);
        }
        if self.spent.is_some() || self.retried_setup || !reached_time_limit(&end.ended) || self.locals.stopped() {
            return self.end(Ok(end), slot);
        }
        if self.result.as_deref().is_some_and(upload_taken) {
            append_line(&self.log_path, NOT_RETRIED_TAKEN);
            return self.end(Ok(end), slot);
        }
        let line = limit_retry_line(end.node.as_deref(), self.timeout);
        self.spent = Some(Spent::Limit(end.node.clone()));
        self.again(end, &line, slot);
    }

    /// Starts the job's one retry after `end`, saying `line` in its log.
    fn again(mut self, end: BoxEnd, line: &str, slot: Option<JobThread>) {
        append_line(&self.log_path, line);
        new_attempt(&self.log_path);
        // The failed node too, and any node that became suspect since the first spawn.
        for n in end.node.into_iter().chain(avoid_or_empty(&self.root, None)) {
            if !self.spec.avoid.contains(&n) {
                self.spec.avoid.push(n);
            }
        }
        // What the failed box sent is not the retried box's.
        for p in [self.result.as_deref(), self.mf_out.as_deref()].into_iter().flatten() {
            remove_file_best_effort(p);
            remove_file_best_effort(&p.with_extension("toobig"));
            remove_file_best_effort(&p.with_extension("taken"));
        }
        self.first_started = end.fetched;
        self.start(slot);
    }

    fn end(mut self, end: Result<BoxEnd>, slot: Option<JobThread>) {
        if let Some(done) = self.done.take() {
            done(end, slot);
        }
    }
}

impl Drop for Parked {
    fn drop(&mut self) {
        // Never dropped unended in practice; if it were (a panic), its job still ends, on a thread of
        // its own since this may be under a lock of the line.
        if let Some(done) = self.done.take() {
            // Not run here without a thread: this may be under a lock of the line that `done`
            // takes. The job is then left unended, which the log says (mf-w82b).
            if try_spawn("a dropped job box's end", move || done(Err(anyhow::anyhow!("mf: its job box's wait for room was dropped")), Some(job_thread_granted()))).is_err() {
                eprintln!("mf ci: a dropped job box's end has no thread: its job is left unended");
            }
        }
    }
}

/// A parked job box waiting for its turn in the line, with no thread.
struct Waiting {
    p: Parked,
    att: Attempt,
    seat: Seat,
    since: Instant,
    no_room_said: Option<(String, Instant)>,
}

impl Waiting {
    /// Waits for its turn in the line, joining it again if its seat left it (a box that ended for
    /// want of room before it fetched its payload).
    fn park(mut self) {
        let id = self.seat.join();
        let line = Arc::clone(&self.seat.line);
        line.park(id, Box::new(self));
    }

    /// Waits for its next turn after wicket had no room for its box (`why`), at spawn or by ending
    /// it before it ran: as `park`, but its own refusal doesn't wake the line (mf-bbfh).
    fn park_refused(mut self, why: &str) {
        let id = self.seat.join_refused(why);
        let line = Arc::clone(&self.seat.line);
        line.park_refused(id, Box::new(self));
    }

    /// Its turn: it asks wicket for its box, and hands the box to its gateway's ticker, parks again
    /// (no room) or ends. `slot`: this thread's place, given up once the box runs.
    fn on_turn(mut self, slot: JobThread) {
        if self.p.locals.stopped() {
            return self.over(anyhow::anyhow!("{STOPPED}"), Some(slot));
        }
        self.seat.turn_open = true;
        // A drain (mf-8o9.4) takes no new box: the turn goes back, and the line offers it again
        // once the drain is off.
        if self.seat.drain_holds() {
            self.seat.refused(DRAINING);
            return self.park();
        }
        self.p.locals.enter();
        let mut child = self.p.spec.child();
        let asked = ask_for_box(&self.p.r, self.p.feed, &mut child, &self.att.secret, &self.att.log, self.p.timeout, &mut self.seat, self.att.record.as_ref(), self.since);
        self.seat.reserved(&child);
        // A refused memory reserve or warm directory stays dropped for its next turns (mf-a0a, mf-9yp).
        let (reserve, cpus, cold) = (child.memory_reserve, child.cpus_reserve, child.warm.is_empty());
        self.p.spec.memory_reserve = reserve;
        self.p.spec.cpus_reserve = cpus;
        if cold {
            self.p.spec.warm.clear();
        }
        self.p.locals.leave();
        match asked {
            // Its box runs with no thread of its own: the ticker watches it (mf-8o9.3.5).
            Ok(Asked::Running(watch)) => {
                drop(slot);
                ticker_for(&self.p.r.gateway).watch(Box::new(Running { waiting: self, watch }));
            }
            Ok(Asked::NoRoom(why)) => {
                record_spawn_attempt(self.att.record.as_ref(), "no-room", &why);
                self.no_room(&why, Some(slot))
            }
            Err(e) => {
                record_spawn_attempt(self.att.record.as_ref(), "not-started", &format!("{e:#}"));
                self.over(e, Some(slot))
            }
        }
    }

    /// Wicket had no room for its box: it waits for its next turn, or ends once its wait is over.
    fn no_room(mut self, why: &str, slot: Option<JobThread>) {
        match no_room_yet(&self.p.r.gateway, &mut self.seat, &self.att.log, self.since, self.p.room_wait, &mut self.no_room_said, why) {
            Ok(()) => {
                drop(slot);
                self.park_refused(why);
            }
            Err(e) => self.over(e, slot),
        }
    }

    /// Its box is over (`step` said what it came to): the job ends with it, or it waits for room
    /// again when the box ended for want of room before it fetched its payload.
    fn box_over(mut self, t: Try, slot: JobThread) {
        match t {
            Try::Ended(e) => {
                let Waiting { p, att, seat, .. } = self;
                drop(seat);
                p.finish(att, Ok(e), Some(slot));
            }
            Try::Capped(run, why) => {
                let p = &self.p;
                match cap_hit(&p.r.gateway, &mut self.seat, &self.att.log, run.as_deref(), &why, p.r.start_timeout * START_WAIT_FACTOR) {
                    Ok(()) => self.no_room(&why, Some(slot)),
                    Err(end) => {
                        let Waiting { p, att, seat, .. } = self;
                        drop(seat);
                        p.finish(att, Ok(Ended::Box(end)), Some(slot));
                    }
                }
            }
            Try::Lost(run, why) => {
                stop_lost_run(&self.p.r.gateway, run, &self.att.log);
                if lost_again(&mut self.seat, &self.att.log, &why) {
                    drop(slot);
                    self.park();
                } else {
                    self.no_room(&why, Some(slot));
                }
            }
            Try::NoRoom(why) => {
                // The node ended it for want of room though wicket's scheduler placed it there
                // (mf-bbfh: its reservations were full): its next boxes avoid that node where
                // another has room. Soft: it is still used when nothing else fits.
                if let Some(n) = node_of_end(&why)
                    && !self.p.spec.avoid.contains(&n)
                {
                    self.p.spec.avoid.push(n);
                }
                self.no_room(&why, Some(slot))
            }
        }
    }

    /// Its wait is over with `why`: it leaves the line and the job ends.
    fn over(self, why: anyhow::Error, slot: Option<JobThread>) {
        let Waiting { p, att, seat, .. } = self;
        drop(seat);
        p.finish(att, Err(why), slot);
    }
}

impl crate::ci_line::Waiter for Waiting {
    fn turn(self: Box<Self>) {
        // The line calls it holding none of its locks: without a thread, the turn is taken here.
        if let Err(f) = try_spawn("a job box's turn", move || self.on_turn(job_thread_granted())) {
            f();
        }
    }

    fn expired(&self) -> bool {
        self.p.locals.stopped() || wait_over(&self.p.r.gateway, false, self.since, self.p.room_wait).is_some()
    }

    fn give_up(self: Box<Self>) {
        // As `turn`: called holding none of the line's locks, so it may end here.
        let end = move || {
            let slot = job_thread_granted();
            let why = wait_over(&self.p.r.gateway, self.p.locals.stopped(), self.since, self.p.room_wait).unwrap_or_else(|| anyhow::anyhow!("mf: its job box left the line"));
            self.over(why, Some(slot));
        };
        if let Err(f) = try_spawn("a job box giving up its wait", end) {
            f();
        }
    }
}

/// A box its gateway's ticker watches with no thread of its own: a job box this process started
/// (mf-8o9.3.5) or one a restart adopted (mf-8o9.3.3).
trait Watched: Send {
    fn watch(&self) -> &Watch;
    fn watch_mut(&mut self) -> &mut Watch;
    /// One look at it (`step`): what it came to, once it is over.
    fn step(&mut self, now: Instant) -> Option<Try>;
    /// It is over: on a short thread of its own, with that thread's place under MAX_JOB_THREADS.
    fn over(self: Box<Self>, t: Try, slot: JobThread);
}

/// A job box wicket started, watched by its gateway's ticker with no thread of its own (mf-8o9.3.5).
struct Running {
    waiting: Waiting,
    watch: Watch,
}

impl Watched for Running {
    fn watch(&self) -> &Watch {
        &self.watch
    }

    fn watch_mut(&mut self) -> &mut Watch {
        &mut self.watch
    }

    fn step(&mut self, now: Instant) -> Option<Try> {
        let Running { waiting, watch } = self;
        let locals = &mut waiting.p.locals;
        step(watch, waiting.p.feed, now, &mut || {
            // The run's hook, with the job's thread-locals, as the job's own thread would call it.
            locals.enter();
            box_started_now();
            locals.leave();
        })
    }

    fn over(self: Box<Self>, t: Try, slot: JobThread) {
        record_attempt(self.waiting.att.record.as_ref(), &self.watch, &t, self.waiting.p.feed.node(&self.watch.secret));
        self.waiting.box_over(t, slot);
    }
}

/// A job box a restarted mf adopted (mf-vgm), watched by its gateway's ticker like one it started
/// (mf-8o9.3.3): no thread waits for it. Its run already knows it started.
struct Adopted {
    feed: &'static Feed,
    b: crate::store::SpawnBox,
    watch: Watch,
    done: Option<BoxDone>,
}

impl Watched for Adopted {
    fn watch(&self) -> &Watch {
        &self.watch
    }

    fn watch_mut(&mut self) -> &mut Watch {
        &mut self.watch
    }

    fn step(&mut self, now: Instant) -> Option<Try> {
        step(&mut self.watch, self.feed, now, &mut || {})
    }

    fn over(mut self: Box<Self>, t: Try, slot: JobThread) {
        // An adopted box had fetched its payload, so no end of it is for want of room.
        let ended = match t {
            Try::Ended(e) => e,
            Try::NoRoom(why) | Try::Capped(_, why) | Try::Lost(_, why) => Ended::Box(why),
        };
        let end = forget_adopted(self.feed, &self.b, Ok(ended));
        if let Some(done) = self.done.take() {
            done(end, Some(slot));
        }
    }
}

impl Drop for Adopted {
    fn drop(&mut self) {
        // Never dropped unended in practice; if it were (a panic in the ticker), its job still ends.
        if let Some(done) = self.done.take() {
            // As Parked's: never run here, where a lock it takes may be held (mf-w82b).
            if try_spawn("a dropped adopted box's end", move || done(Err(anyhow::anyhow!("mf: the wait for its adopted box was dropped")), Some(job_thread_granted()))).is_err() {
                eprintln!("mf ci: a dropped adopted box's end has no thread: its job is left unended");
            }
        }
    }
}

/// How often the ticker looks at its boxes when nothing has happened: for their deadlines, their
/// start timeouts and the status a box may post after its end is known.
const TICK: Duration = if cfg!(test) { Duration::from_millis(50) } else { Duration::from_millis(500) };

/// The most a ticker's reader waits after the gateway failed to answer, doubling from 2 s.
const READ_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Every running job box of one gateway, and the two threads that watch them all (mf-8o9.3.5): one
/// steps each box when the feed hears from one (a payload fetched, a status posted), when wicket
/// says a box ended, and every TICK; the other alone reads wicket's messages, filing each box's
/// end. Each ends when it has nothing to watch. A box that is over goes to a short thread of its
/// own, which reads its results and ends its job.
struct Ticker {
    gateway: String,
    /// Serializes await and dispatch; a restart drain has priority over the next ordinary read.
    reader: ReaderGate,
    /// An optional second consumer; messages are offered whole, without trusting their contents.
    sink: Mutex<Option<MessageSink>>,
    /// Optional durable boundary; accessed only while holding the shared reader turn.
    durable: Mutex<DurableReader>,
    st: Mutex<Ticking>,
    cv: Condvar,
}

#[derive(Default)]
struct ReaderGate {
    state: Mutex<ReaderState>,
    changed: Condvar,
}

#[derive(Default)]
struct ReaderState {
    busy: bool,
    waiting: usize,
    drains_waiting: usize,
}

impl ReaderState {
    fn allows(&self, drain: bool) -> bool {
        !self.busy && (drain || self.drains_waiting == 0)
    }
}

struct ReaderPermit<'a>(&'a ReaderGate);

impl Drop for ReaderPermit<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.busy = false;
        self.0.changed.notify_all();
    }
}

impl ReaderGate {
    /// Wait for a turn, at most `budget`; a pending restart drain goes before an ordinary reader.
    fn enter(&self, budget: Option<Duration>, drain: bool) -> Option<ReaderPermit<'_>> {
        let start = Instant::now();
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.waiting += 1;
        if drain { state.drains_waiting += 1; }
        self.changed.notify_all();
        while !state.allows(drain) {
            if let Some(budget) = budget {
                let left = budget.saturating_sub(start.elapsed());
                if left.is_zero() {
                    state.waiting -= 1;
                    if drain { state.drains_waiting -= 1; self.changed.notify_all(); }
                    return None;
                }
                state = self.changed.wait_timeout(state, left).unwrap_or_else(std::sync::PoisonError::into_inner).0;
            } else {
                state = self.changed.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
        state.waiting -= 1;
        if budget.is_some_and(|b| start.elapsed() >= b) {
            if drain { state.drains_waiting -= 1; self.changed.notify_all(); }
            return None;
        }
        if drain { state.drains_waiting -= 1; }
        state.busy = true;
        Some(ReaderPermit(self))
    }
}

#[derive(Default)]
struct Ticking {
    boxes: Vec<Box<dyn Watched>>,
    /// The ticking thread has the boxes out to step them.
    stepping: bool,
    /// Whether the ticking thread runs.
    ticking: bool,
    /// Whether the reading thread runs.
    reading: bool,
    /// Whether the optional automatic-review pump is running for this gateway.
    pumping: bool,
    /// Bumped by each feed event and each end read, so the ticking thread looks again at once.
    events: u64,
    /// The reader's gateway failures in a row.
    failures: u32,
    /// When each unfetched box's run was last looked up in wicket's state (mf-pxkb).
    probed: HashMap<String, Instant>,
    /// The state lookups in a row wicket didn't answer.
    probe_failures: u32,
    /// A children lookup the ticker started is running (mf-hg1.3 review: never the reader's).
    probe_in_flight: bool,
    /// Known runs whose no-run deadline is waiting for this probe's answer (mf-hg1.2).
    deadline_probe_runs: HashSet<String>,
    /// Queued spawns whose await_grant is running on a short thread of its own.
    queued_asking: HashSet<String>,
    /// Answers that arrived while the ticker had the boxes out to step them (mf-hg1.3 review
    /// round 2): applied once the boxes are back, never dropped.
    pending_queued: Vec<(String, Result<String>)>,
    pending_probe: Option<Result<(usize, HashMap<String, NamedBox>)>>,
}

pub(crate) type MessageSink = Arc<dyn Fn(&str) + Send + Sync>;
/// This synchronous sink must persist and return only sanitized content; details never escape.
#[allow(dead_code)] // The automatic reviewer is not yet enabled.
pub(crate) type DurableSink = Arc<dyn Fn(&str) -> std::result::Result<String, ()> + Send + Sync>;

#[derive(Default)]
struct DurableReader {
    started: bool,
    sink: Option<DurableSink>,
    pending: crate::auto_review::pending::Pending,
}

static TICKERS: Mutex<Vec<Arc<Ticker>>> = Mutex::new(Vec::new());

/// Install the gateway's other consumer before it can start children. All readers, including the
/// restart drain, dispatch to the same consumer under the reader lock. A second installation is
/// refused: replacing one while messages arrive would silently send them to the wrong consumer.
#[allow(dead_code)] // The next part of mf-8v23 installs the consumer.
pub(crate) fn install_gateway_sink(gateway: &str, sink: MessageSink) -> Result<()> {
    let ticker = ticker_for(gateway);
    let mut slot = ticker.sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot.is_some() { bail!("gateway already has a message consumer"); }
    *slot = Some(sink);
    Ok(())
}

/// Install only before the first read, including restart drain. The feature remains disabled until
/// the sink, error paths, hook ownership and crash reconciliation are all wired and reviewed.
#[allow(dead_code)]
pub(crate) fn install_durable_gateway_sink(gateway: &str, sink: DurableSink) -> Result<()> {
    let ticker = ticker_for(gateway);
    let _turn = ticker.reader.enter(None, false).expect("unbounded reader turn");
    let mut state = ticker.durable.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.started || state.sink.is_some() { bail!("gateway durable consumer must be installed before reads"); }
    state.sink = Some(sink);
    Ok(())
}

/// The server owns both consumer slots. Drop after the independent reader has stopped.
pub(crate) struct GatewayConsumer(Arc<Ticker>);

impl Drop for GatewayConsumer {
    fn drop(&mut self) {
        let _turn = self.0.reader.enter(None, false).expect("unbounded reader turn");
        let mut state = self.0.durable.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.sink = None;
        state.pending = Default::default();
        *self.0.sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

pub(crate) fn gateway_consumer(gateway: &str, durable: DurableSink, messages: MessageSink) -> Result<GatewayConsumer> {
    let ticker = ticker_for(gateway);
    {
        let _turn = ticker.reader.enter(None, false).expect("unbounded reader turn");
        let mut state = ticker.durable.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut slot = ticker.sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.started || state.sink.is_some() || slot.is_some() { bail!("gateway consumer must be installed before reads"); }
        state.sink = Some(durable);
        *slot = Some(messages);
    }
    Ok(GatewayConsumer(ticker))
}

/// Retry a blocked durable consumer before dequeuing another. The reader permit is held by the caller.
fn next_gateway_answer(reader: &Ticker, read: impl FnOnce() -> Result<String>) -> Result<String> {
    use crate::auto_review::pending::Delivery;
    let mut state = reader.durable.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    state.started = true;
    let Some(sink) = state.sink.clone() else { return read() };
    match state.pending.deliver(|raw| sink(raw)) {
        Delivery::Saved(safe) => return Ok(safe),
        Delivery::Blocked => bail!("gateway message persistence failed"),
        Delivery::Empty => {}
    }
    // RPC error text can itself carry secrets. Until every RPC is sanitized, fail generically.
    let raw = read().map_err(|_| anyhow::anyhow!("gateway read failed"))?;
    // Only these exact protocol literals are safe to skip. A prefix or arbitrary suffix can be
    // an untrusted gateway answer and must pass through persistence and redaction first.
    if matches!(raw.trim(), "no message" | "no message after 1s" | "no message after 2s" | "no message after 1 second" | "no message after 2 seconds") {
        return Ok(raw);
    }
    if !state.pending.put(&raw) { bail!("gateway message persistence failed"); }
    match state.pending.deliver(|raw| sink(raw)) {
        Delivery::Saved(safe) => Ok(safe),
        Delivery::Blocked | Delivery::Empty => bail!("gateway message persistence failed"),
    }
}

/// An optional independent reader for reviewer reports when no CI box needs the ticker. The
/// owner must retain it for the server lifetime and drop it during orderly shutdown.
#[allow(dead_code)] // The automatic reviewer runtime is not enabled yet.
pub(crate) struct GatewayPump {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for GatewayPump {
    fn drop(&mut self) {
        let (lock, changed) = &*self.stop;
        *lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        changed.notify_all();
        if let Some(thread) = self.thread.take() && thread.join().is_err() {
            eprintln!("mf reviewer: gateway reader stopped unexpectedly (details withheld)");
        }
    }
}

/// The sink must already be installed, so no pump can read before its durable boundary exists.
#[allow(dead_code)]
pub(crate) fn start_gateway_pump(gateway: &str) -> Result<GatewayPump> {
    let ticker = ticker_for(gateway);
    if ticker.durable.lock().unwrap_or_else(std::sync::PoisonError::into_inner).sink.is_none() {
        bail!("gateway durable consumer is not installed");
    }
    {
        let mut st = ticker.st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.pumping { bail!("gateway reviewer pump is already running"); }
        st.pumping = true;
    }
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let thread_stop = stop.clone();
    let reader = ticker.clone();
    let thread = std::thread::Builder::new().name("reviewer gateway reader".into()).spawn(move || {
        struct Reset(Arc<Ticker>);
        impl Drop for Reset {
            fn drop(&mut self) {
                self.0.st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).pumping = false;
            }
        }
        let _reset = Reset(reader.clone());
        let (lock, changed) = &*thread_stop;
        let mut failures = 0u32;
        loop {
            if *lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner) { break; }
            // Bound waiting for the reader turn and the gateway call; a blocked sink can outlast both.
            let delay = match read_ends(&reader.gateway, "reviewers", Some(Duration::from_secs(3))) {
                Ok(outcome) => { failures = 0; reader.read_outcome(outcome); Duration::from_millis(50) },
                Err(_) => {
                    failures = failures.saturating_add(1);
                    if failures == 1 || failures.is_multiple_of(30) {
                        eprintln!("mf reviewer: gateway read or durable persistence failed; retrying");
                    }
                    Duration::from_secs(1u64 << failures.min(5)).min(READ_BACKOFF_MAX)
                }
            };
            let stopped = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if *stopped { break; }
            drop(changed.wait_timeout_while(stopped, delay, |stopped| !*stopped)
                .unwrap_or_else(std::sync::PoisonError::into_inner));
        }
    });
    match thread {
        Ok(thread) => Ok(GatewayPump { stop, thread: Some(thread) }),
        Err(e) => {
            ticker.st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).pumping = false;
            Err(e.into())
        }
    }
}

fn deliver_gateway_message(gateway: &str, waiting_for: &str, message: &str) {
    let ticker = ticker_for(gateway);
    let sink = ticker.sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    if let Some(sink) = sink {
        sink(message);
    } else if run_finished(message).is_none() {
        eprintln!("mf ci: a message while waiting for {waiting_for}, not its end: {}", message.chars().take(300).collect::<String>());
    }
}

/// Starts any ticker whose thread the OS refused while it has boxes (mf-w82b): the dispatcher
/// calls it on each pass, since a box whose last event came meanwhile brings no other.
pub(crate) fn kick_tickers() {
    let tickers: Vec<Arc<Ticker>> = TICKERS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    for t in tickers {
        let mut st = t.st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        t.start_threads(&mut st);
    }
}

/// `gateway`'s ticker, made on first use.
fn ticker_for(gateway: &str) -> Arc<Ticker> {
    let mut g = TICKERS.lock().unwrap();
    if let Some(t) = g.iter().find(|t| t.gateway == gateway) {
        return Arc::clone(t);
    }
    let t = Arc::new(Ticker { gateway: gateway.to_string(), reader: ReaderGate::default(), sink: Mutex::new(None), durable: Mutex::new(DurableReader::default()), st: Mutex::new(Ticking::default()), cv: Condvar::new() });
    g.push(Arc::clone(&t));
    t
}

/// A box fetched its payload or posted its status: every ticker looks again now.
fn feed_event() {
    let tickers: Vec<Arc<Ticker>> = TICKERS.lock().unwrap().clone();
    for t in tickers {
        t.kick();
    }
}

impl Ticker {
    fn kick(&self) {
        let mut st = self.st.lock().unwrap();
        st.events = st.events.wrapping_add(1);
        self.cv.notify_all();
    }

    /// Watches a box wicket has started, until it is over.
    fn watch(self: &Arc<Self>, b: Box<dyn Watched>) {
        let mut st = self.st.lock().unwrap();
        st.boxes.push(b);
        st.events = st.events.wrapping_add(1);
        self.start_threads(&mut st);
        self.cv.notify_all();
    }

    /// Starts the ticking thread while it has boxes, and the reading thread while a box's end is
    /// still to be read.
    fn start_threads(self: &Arc<Self>, st: &mut Ticking) {
        if !st.ticking && !st.boxes.is_empty() {
            let t = Arc::clone(self);
            // Without a thread, the next box watched or event tries again (mf-w82b).
            st.ticking = try_spawn("a ticker", move || t.tick()).is_ok();
        }
        if !st.reading && st.boxes.iter().any(|b| b.watch().awaits_end()) {
            let t = Arc::clone(self);
            st.reading = try_spawn("a ticker's reader", move || t.read()).is_ok();
        }
    }

    /// How many boxes it watches now (tests).
    #[cfg(test)]
    fn watching(&self) -> usize {
        self.st.lock().unwrap().boxes.len()
    }
}

/// How many boxes `gateway`'s ticker watches now (tests).
#[cfg(test)]
pub(crate) fn watched_now(gateway: &str) -> usize {
    ticker_for(gateway).watching()
}

/// Applies a queued spawn's answer to its watch under the ticker's lock (mf-hg1.3 review round
/// 2): returns whether the ticker should look again.
fn apply_queued(st: &mut Ticking, q: &str, said: Result<String>, done: Instant) -> bool {
    let mut changed = false;
    let mut late = false;
    if let Some(w) = st.boxes.iter_mut().map(|b| b.watch_mut()).find(|w| w.queued.as_deref() == Some(q)) {
        if queued_waiting(w) && w.no_run_by.is_none_or(|d| done < d) {
            follow_queued(w, said, done);
            changed = w.queued.is_none() || w.run.is_some() || w.refused.is_some() || w.lost.is_some();
        } else {
            late = queued_waiting(w);
        }
    }
    changed || late
}

/// Applies a children lookup's answer under the ticker's lock, including its failed answer
/// (mf-hg1.3 review round 2): returns whether the ticker should look again.
fn apply_probe(st: &mut Ticking, res: Result<(usize, HashMap<String, NamedBox>)>, done: Instant) -> bool {
    st.probe_in_flight = false;
    let mut changed = false;
    match res {
        Ok((n, named)) => {
            st.probe_failures = 0;
            let found = apply_named(st.boxes.iter_mut().map(|b| b.watch_mut()), &named, done);
            if n > 0 || found > 0 {
                changed = true;
            }
        }
        Err(e) => {
            st.probe_failures = st.probe_failures.saturating_add(1);
            let n = st.probe_failures;
            if n == 1 || n.is_multiple_of(30) {
                eprintln!("mf ci: asking the gateway for the state of job boxes that haven't fetched their payload (failure {n} in a row; each still ends by its message, status or start wait, and a box whose spawn named no run isn't asked for again before its deadline): {e:#}");
            }
        }
    }
    let deadline_runs = std::mem::take(&mut st.deadline_probe_runs);
    if !deadline_runs.is_empty() {
        for b in st.boxes.iter_mut() {
            let w = b.watch_mut();
            if w.deadline_probe == Some(false)
                && w.run.as_deref().is_some_and(|r| deadline_runs.contains(r))
            {
                w.deadline_probe = Some(true);
                changed = true;
            }
        }
    }
    if st.boxes.iter().any(|b| {
        let w = b.watch();
        no_run_waiting(w) && done >= w.no_run_by.unwrap()
    }) {
        changed = true;
    }
    changed
}

impl Ticker {

    fn tick(self: Arc<Self>) {
        /// A panic here drops the boxes it had out (each one's job then ends as an error) and must
        /// not leave the ticker thinking it still ticks: the next box watched starts a new thread.
        struct Unwind<'a>(&'a Ticker);
        impl Drop for Unwind<'_> {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    let mut st = self.0.st.lock().unwrap_or_else(|e| e.into_inner());
                    st.ticking = false;
                    st.stepping = false;
                    st.probe_in_flight = false;
                    st.deadline_probe_runs.clear();
                    st.pending_queued.clear();
                    st.pending_probe = None;
                }
            }
        }
        let _unwind = Unwind(&self);
        loop {
            let (boxes, seen) = {
                let mut st = self.st.lock().unwrap();
                if st.boxes.is_empty() {
                    st.ticking = false;
                    return;
                }
                st.stepping = true;
                (std::mem::take(&mut st.boxes), st.events)
            };
            let now = Instant::now();
            let (mut keep, mut over) = (Vec::with_capacity(boxes.len()), vec![]);
            for mut b in boxes {
                match b.step(now) {
                    Some(t) => over.push((b, t)),
                    None => keep.push(b),
                }
            }
            {
                let mut st = self.st.lock().unwrap();
                st.boxes.append(&mut keep);
                let mut changed = false;
                let queued = std::mem::take(&mut st.pending_queued);
                let probe = st.pending_probe.take();
                st.stepping = false;
                for (q, said) in queued {
                    changed |= apply_queued(&mut st, &q, said, Instant::now());
                }
                if let Some(res) = probe {
                    changed |= apply_probe(&mut st, res, Instant::now());
                }
                if changed {
                    st.events = st.events.wrapping_add(1);
                }
                self.start_threads(&mut st);
            }
            // Reading its results and ending its job is work: a short thread of its own, never the
            // ticker's.
            for (b, t) in over {
                // Without a thread, the ticker ends it itself (it holds no lock here).
                if let Err(f) = try_spawn("an ended job box", move || b.over(t, job_thread_granted())) {
                    f();
                }
            }
            // A box whose deadline just passed needs a state probe before it can decide; start it
            // here too, since the reader may be waiting on a message (mf-hg1.2).
            self.probe_unfetched();
            let st = self.st.lock().unwrap();
            if st.events == seen && !st.boxes.is_empty() {
                drop(self.cv.wait_timeout(st, TICK).unwrap());
            }
        }
    }

    /// Follows a queued spawn whose await_grant finished on its own thread, and applies it to its
    /// watch under the lock (mf-hg1.3 review: never on the end-reading thread).
    fn queued_done(self: Arc<Self>, q: String, said: Result<String>) {
        let done = Instant::now();
        let mut st = self.st.lock().unwrap();
        st.queued_asking.remove(&q);
        if st.stepping {
            st.pending_queued.push((q, said));
            return;
        }
        if apply_queued(&mut st, &q, said, done) {
            st.events = st.events.wrapping_add(1);
            self.cv.notify_all();
        }
    }

    /// Applies a children lookup that finished on its own thread (mf-hg1.3 review).
    fn probe_done(self: Arc<Self>, res: Result<(usize, HashMap<String, NamedBox>)>) {
        let done = Instant::now();
        let mut st = self.st.lock().unwrap();
        if st.stepping {
            st.pending_probe = Some(res);
            return;
        }
        if apply_probe(&mut st, res, done) {
            st.events = st.events.wrapping_add(1);
            self.cv.notify_all();
        }
    }

    /// Looks up in wicket's state the runs of this gateway's boxes that haven't fetched their
    /// payload a while after their spawn (mf-pxkb), each once a PROBE_EVERY: one it says ended is
    /// filed as its run_finished, and its box ends at its next step. Before its no-run deadline, a
    /// box whose spawn named no run is looked up by its name, and a queued spawn followed by its
    /// request id (mf-hg1.3). Every call runs on a short thread of its own, with at most the time
    /// left before the box's deadline: the end-reading thread never waits for one (mf-hg1.3 review).
    fn probe_unfetched(self: &Arc<Self>) {
        let Some((after, every)) = probe_times(&self.gateway) else { return };
        let (limit, ask_every) = no_run_times(&self.gateway).unwrap_or((after, every));
        let _ = limit;
        let now = Instant::now();
        let (waiting, unnamed, queued_candidates) = {
            let st = self.st.lock().unwrap();
            let watches: Vec<&Watch> = st.boxes.iter().map(|b| b.watch()).collect();
            let waiting: Vec<String> = if st.probe_in_flight {
                vec![]
            } else {
                watches
                    .iter()
                    .filter(|w| probe_due(w, now, after) || w.deadline_probe == Some(false))
                    .filter_map(|w| w.run.clone())
                    .collect()
            };
            let unnamed: Vec<(String, Duration)> = if st.probe_in_flight {
                vec![]
            } else {
                watches
                    .iter()
                    .filter(|w| identity_unknown(w) && w.name.is_some())
                    .filter_map(|w| {
                        let rem = match w.no_run_by {
                            Some(d) if now < d => d.saturating_duration_since(now),
                            Some(_) => return None,
                            None => children_call_timeout(&self.gateway),
                        };
                        Some((w.name.clone()?, rem))
                    })
                    .collect()
            };
            let queued: Vec<(String, Duration)> = watches
                .iter()
                .filter(|w| queued_waiting(w))
                .filter_map(|w| {
                    let q = w.queued.clone()?;
                    let rem = match w.no_run_by {
                        Some(d) if now < d => d.saturating_duration_since(now),
                        Some(_) => return None,
                        None => Duration::from_secs(QUEUED_ASK_WAIT_S + 1),
                    };
                    (!st.queued_asking.contains(&q)).then_some((q, rem))
                })
                .collect();
            (waiting, unnamed, queued)
        };
        let mut due_queued: Vec<(String, Duration)> = Vec::new();
        let mut probe_launch = None;
        {
            let mut st = self.st.lock().unwrap();
            let current: HashSet<String> = st
                .boxes
                .iter()
                .flat_map(|b| {
                    let w = b.watch();
                    [w.run.clone(), w.queued.clone(), w.name.clone()]
                })
                .flatten()
                .collect();
            st.probed.retain(|k, _| current.contains(k));
            if !st.probe_in_flight {
                let deadline_runs: HashSet<String> = st
                    .boxes
                    .iter()
                    .filter_map(|b| {
                        let w = b.watch();
                        (w.deadline_probe == Some(false)).then_some(w.run.clone()).flatten()
                    })
                    .collect();
                let due: Vec<String> = waiting
                    .into_iter()
                    .filter(|r| {
                        deadline_runs.contains(r)
                            || st.probed.get(r).is_none_or(|t| now.saturating_duration_since(*t) >= every)
                    })
                    .collect();
                let names_due: Vec<(String, Duration)> = unnamed
                    .into_iter()
                    .filter(|(n, rem)| *rem > Duration::from_millis(10) && st.probed.get(n).is_none_or(|t| now.saturating_duration_since(*t) >= ask_every))
                    .collect();
                if !due.is_empty() || !names_due.is_empty() {
                    let mut timeout = children_call_timeout(&self.gateway);
                    for (_, rem) in &names_due {
                        timeout = timeout.min(*rem);
                    }
                    timeout = timeout.saturating_sub(Duration::from_millis(5)).max(Duration::from_millis(1));
                    let names: Vec<String> = names_due.iter().map(|(n, _)| n.clone()).collect();
                    for r in &due {
                        st.probed.insert(r.clone(), now);
                        if deadline_runs.contains(r) {
                            st.deadline_probe_runs.insert(r.clone());
                        }
                    }
                    for n in &names_due {
                        st.probed.insert(n.0.clone(), now);
                    }
                    st.probe_in_flight = true;
                    probe_launch = Some((due, names, timeout));
                }
            }
            for (q, rem) in queued_candidates {
                if st.queued_asking.contains(&q)
                    || rem <= Duration::from_millis(10)
                    || st.probed.get(&q).is_some_and(|t| now.saturating_duration_since(*t) < ask_every)
                {
                    continue;
                }
                st.probed.insert(q.clone(), now);
                st.queued_asking.insert(q.clone());
                due_queued.push((q, rem));
            }
        }
        // Each queued spawn's answer, asked with no lock held and all at once, on its own thread.
        for (q, rem) in due_queued {
            let ticker = Arc::clone(self);
            let gw = self.gateway.clone();
            let q_answer = q.clone();
            let q_clean = q.clone();
            if std::thread::Builder::new()
                .name("a queued spawn's follow".into())
                .spawn(move || {
                    let said = ask_queued(&gw, &q_answer, rem);
                    ticker.queued_done(q, said);
                })
                .is_err()
            {
                let mut st = self.st.lock().unwrap();
                st.queued_asking.remove(&q_clean);
                st.probed.remove(&q_clean);
                st.events = st.events.wrapping_add(1);
                self.cv.notify_all();
            }
        }
        if let Some((runs, names, timeout)) = probe_launch {
            let ticker = Arc::clone(self);
            let gw = self.gateway.clone();
            let keys: Vec<String> = runs.iter().chain(names.iter()).cloned().collect();
            if std::thread::Builder::new()
                .name("a probe of job boxes".into())
                .spawn(move || {
                    let res = probe_state(&gw, &runs, &names, timeout);
                    ticker.probe_done(res);
                })
                .is_err()
            {
                let mut st = self.st.lock().unwrap();
                st.probe_in_flight = false;
                st.deadline_probe_runs.clear();
                for k in keys {
                    st.probed.remove(&k);
                }
                st.events = st.events.wrapping_add(1);
                self.cv.notify_all();
            }
        }
    }

    /// Reads wicket's messages while a box's end is still to be read: the only thread of this
    /// gateway's running job boxes that does. A gateway that doesn't answer is asked again after a
    /// backoff, said in the log the first time and every 30th; meanwhile each box still ends by
    /// its status, its deadline or its start timeout.
    fn read(self: Arc<Self>) {
        struct Unwind<'a>(&'a Ticker);
        impl Drop for Unwind<'_> {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    let mut st = self.0.st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    st.reading = false;
                    self.0.cv.notify_all();
                }
            }
        }
        let _unwind = Unwind(&self);
        loop {
            {
                let mut st = self.st.lock().unwrap();
                if !st.stepping && !st.boxes.iter().any(|b| b.watch().awaits_end()) {
                    st.reading = false;
                    return;
                }
            }
            self.probe_unfetched();
            match read_ends(&self.gateway, "its running job boxes", None) {
                Ok(outcome) => self.read_outcome(outcome),
                Err(e) => {
                    let n = {
                        let mut st = self.st.lock().unwrap();
                        st.failures = st.failures.saturating_add(1);
                        st.failures
                    };
                    if n == 1 || n.is_multiple_of(30) {
                        eprintln!("mf ci: reading the running job boxes' ends from the gateway (failure {n} in a row; each box still ends by its status, deadline or start timeout): {e:#}");
                    }
                    std::thread::sleep(Duration::from_secs(1u64 << n.min(5)).min(READ_BACKOFF_MAX));
                }
            }
        }
    }

    /// A spent budget is neither a gateway answer nor an event, and does not reset backoff.
    fn read_outcome(&self, outcome: ReadOutcome) {
        if outcome == ReadOutcome::NotRead { return; }
        let mut st = self.st.lock().unwrap();
        if st.failures > 0 {
            eprintln!("mf ci: the gateway answers again after {} failures to read the running job boxes' ends", st.failures);
            st.failures = 0;
        }
        st.events = st.events.wrapping_add(1);
        self.cv.notify_all();
    }
}

/// How long wicket keeps a CI child's run files once it ends.
const CHILD_FILES_RETENTION: &str = "1h";

/// What asking wicket for a box came to.
// One per spawn, moved once into the ticker: its size is no matter (mf-hg1.3 made Watch larger).
#[allow(clippy::large_enum_variant)]
enum Asked {
    /// It started: what to watch for its end.
    Running(Watch),
    /// Its node had no room for the box (wicket's "no room on this node"): worth trying again.
    NoRoom(String),
}

/// A started box mf waits on, with no thread of its own (mf-8o9.3.5): `step` reads what has
/// happened to it, on whichever thread looks (the ticker's, or the thread that asked for a fetch
/// box or a canary).
struct Watch {
    secret: String,
    /// The secret its box knows (the slot's current secret): its record in the store is under
    /// this, whatever its slot key, so a restart finds the run learned later (mf-hg1.3 review).
    box_secret: String,
    /// The job this box is a child of, if any: its record is kept as its run is learned.
    record: Option<BoxRecord>,
    /// Its wicket run, if spawn's answer named one, or wicket's children named it since (by its
    /// `name`, mf-hg1.3): its run_finished is filed under it.
    run: Option<String>,
    /// The name it was spawned under (None for a box a restart adopted, which has its run).
    name: Option<String>,
    /// wicket's children answered without a box of its name (mf-hg1.3), saying this: a spawn whose
    /// answer was lost and that never started. Its step asks for it again unless it has fetched.
    lost: Option<String>,
    /// The request (q-…) wicket's node made of its spawn while the control host was away
    /// (mf-hg1.3): wicket makes the call itself once it is back, and its answer is await_grant's.
    /// Followed, not asked again, while it is: asking again would start a second box.
    queued: Option<String>,
    /// When this attempt decides, after a spawn answer naming no run (mf-hg1.3 review): its own
    /// deadline, at most NO_RUN_LIMIT from the spawn. Before it, its name is looked up and a queued
    /// spawn is followed; at it, a box that hasn't fetched is asked for again under a new secret.
    no_run_by: Option<Instant>,
    /// mf-hg1.2: for a box whose run is known at its no-run deadline, whether wicket's state has
    /// been asked for that run at the deadline (None: not due; Some(false): due to ask; Some(true):
    /// asked), so a refusal for room is not mistaken for a lost spawn and asked for again.
    deadline_probe: Option<bool>,
    /// What wicket's children last said about its name before the deadline: a miss or why the
    /// answer couldn't be read, for the lost reason at the deadline.
    name_said: Option<String>,
    /// The answer of a queued spawn that wicket made and refused for room: the job's place in line.
    refused: Option<String>,
    /// The job (repo, run, job) whose run's summary says its spawn's answer named no run, till
    /// this watch learns more or ends (mf-hg1.3).
    pending: Option<(String, u64, String)>,
    log: Arc<Mutex<File>>,
    job_box: bool,
    /// Past this its job has timed out: its timeout and GRACE (`limit`) from its box's start, the
    /// moment it fetched its payload (mf-9ghe: counted from the spawn, a box wicket held for room
    /// spent the job's 1200 s waiting, and the run ended "timed out" with no step run). Before that
    /// it isn't looked at: the start wait has its own bound (START_WAIT_FACTOR).
    deadline: Instant,
    limit: Duration,
    /// Past this, a box that hasn't fetched its payload never will (`start_timeout`).
    start_by: Instant,
    start_timeout: Duration,
    /// Whether the job log has said that the start timeout passed with wicket silent (mf-kqun).
    start_said: bool,
    /// When its run_finished was read, and what it said: its status may still be on its way.
    ended_at: Option<(Instant, String)>,
    /// Its box has fetched its payload: it runs.
    started: bool,
    /// When spawn answered (None for a box a restart adopted): the box start's length is measured
    /// from it (mf-sa6t).
    spawned: Option<Instant>,
    /// The unix second spawn answered (the adopted box's recorded start): the row's `started`.
    spawned_unix: i64,
}

/// How many start timeouts a box that hasn't fetched its payload, and that wicket hasn't ended, is
/// waited for before the job goes back in line (mf-kqun): 30 min at a 300 s start timeout.
const START_WAIT_FACTOR: u32 = 6;

/// How long after a box's end is known mf waits for the status it may still be posting.
const STATUS_AFTER_END: Duration = Duration::from_secs(5);

impl Drop for Watch {
    fn drop(&mut self) {
        self.unpend();
    }
}

impl Watch {
    /// Its run's summary no longer says its spawn is pending without a run (mf-hg1.3).
    fn unpend(&mut self) {
        if let Some((repo, run, job)) = self.pending.take() {
            crate::ci_line::set_pending(&repo, run, &job, None);
        }
    }

    fn kind(&self) -> &'static str {
        if self.job_box { "job" } else { "fetch" }
    }

    /// Whether its end is still to be read from wicket's messages (await_message).
    fn awaits_end(&self) -> bool {
        self.ended_at.is_none()
    }

    /// Its run's id was learned (from a queued spawn's answer or wicket's children): record it
    /// under the secret its box knows before watching it, so a restart between this and the
    /// box's end adopts the box instead of starting another (mf-hg1.3 review).
    fn learned_run(&mut self, run: String) {
        if let Some(rec) = &self.record {
            rec.learned(&self.box_secret, &run, self.name.as_deref(), self.spawned_unix, self.started);
            #[cfg(test)]
            if tests::crash_after_spawn(&rec.job.sha) {
                panic!("test: the server stops after its box's run is learned");
            }
        }
        self.run = Some(run);
        self.queued = None;
        // Until the box fetches its payload the no-run deadline stays (mf-hg1.3 review 2): learning
        // its run early must not let an unfetched box wait for the start cap.
        if self.started {
            self.no_run_by = None;
            self.name_said = None;
        }
    }
}

/// One look at a started box at `now`: Some(what it came to) once it is over, None while it runs.
/// `on_started` runs once, when a job box is first seen to have fetched its payload. It reads the
/// feed and the box ends filed from wicket's messages; it never waits.
fn forget_step_row(w: &Watch) {
    if let Some(rec) = &w.record {
        rec.ended(&w.box_secret);
    }
}

fn keep_watched_end(w: &Watch, feed: &Feed, exit: i32) -> bool {
    let Some(rec) = w.record.as_ref().filter(|r| r.job_box && feed.fetched(&w.secret)) else { return false };
    let node = feed.node(&w.secret);
    let b = rec.row(&w.box_secret, w.run.as_deref().unwrap_or_default(), w.name.as_deref(), w.spawned_unix, true);
    if !crate::ci_workers::deliverables_kept(&b) {
        return false;
    }
    if let Err(e) = crate::store::open(&rec.job.root).and_then(|c| crate::store::spawn_box_end(&c, &b.secret, exit, node.as_deref(), false, None)) {
        eprintln!("mf ci: keeping the exit of run {} {}: {e:#}", rec.job.run, rec.job.job);
    }
    true
}

fn step(w: &mut Watch, feed: &Feed, now: Instant, on_started: &mut dyn FnMut()) -> Option<Try> {
    let fetched = feed.fetched(&w.secret);
    // Its box has its job: it runs from here (waiting for room ends), as the queue page shows.
    // A fetch box's fetch is still waiting for the job, not the job running (mf-og6).
    if fetched && !w.started {
        w.started = true;
        w.deadline = now + w.limit;
        // Its payload is fetched, so an unfetched box's no-run deadline and start cap no longer
        // apply (mf-hg1.3 review 2). A queued answer with no run yet is still followed, and its
        // name still looked up, until its run is learned (review round 2 finding 1).
        w.no_run_by = None;
        w.deadline_probe = None;
        w.name_said = None;
        if let Some(rec) = w.record.as_ref().filter(|_| w.job_box) {
            let ends_at = chrono::Utc::now().timestamp() + rec.timeout.as_secs() as i64;
            crate::waiting::job_box(&rec.job.repo, rec.job.run, &rec.job.job, feed.node(&w.secret), ends_at);
        }
        if w.run.is_some() {
            w.queued = None;
        }
        {
            let mut f = w.log.lock().unwrap();
            append_log_best_effort(&mut f, &format!("microforge: {} box fetched its payload at {}: it runs from here\n", w.kind(), crate::base::now()));
        }
        if w.job_box {
            // wicket copies a warm base into the box before it starts: this is that copy's time
            // (and the box's boot), from which mf estimates what a base costs (ci_prune, mf-sa6t).
            if let Some(t) = w.spawned {
                let secs = now.saturating_duration_since(t).as_secs_f64();
                feed.set_start(&w.secret, secs);
                let mut f = w.log.lock().unwrap();
                append_log_best_effort(&mut f, &format!("microforge: warm: box start took {secs:.1}s from spawn to payload fetch\n"));
            }
            on_started();
        }
    }
    if let Some(c) = feed.exit(&w.secret) {
        #[cfg(test)]
        if let Some(rec) = &w.record
            && tests::crash_after_exit(&rec.job.sha)
        {
            panic!("test: the server stops after its box posted its exit");
        }
        return Some(Try::Ended(Ended::Exited(c)));
    }
    // Don't take wicket's fallback (or retry) while the feed is committing an exit for this
    // attempt. Another box's SQLite write must not hold up this watch.
    let db = feed.roots.lock().unwrap().get(&w.box_secret).cloned();
    if db.is_some_and(|db| matches!(db.exit.try_lock(), Err(std::sync::TryLockError::WouldBlock))) {
        return None;
    }
    if fetched || w.run.is_some() {
        w.unpend();
    }
    // A queued spawn that wicket made once its control host was back, and refused for room
    // (mf-hg1.3): no box was started, and the job takes its place in line again.
    if let Some(why) = w.refused.take()
        && !fetched
    {
        forget_step_row(w);
        return Some(Try::NoRoom(why));
    }
    // Only this box's own end: whichever thread reads a message files a run_finished under the runs
    // it names, and each box looks for its own. A box whose run id was never learned finds its end
    // by the sender name wicket gives (from.agent), so an end filed while its run is unknown is
    // not lost. Read before the deadline below so a refusal for room filed by the deadline's
    // state probe keeps its place (mf-hg1.2).
    if w.ended_at.is_none() {
        let found = match w.run.clone() {
            Some(run) => ended_message(&run).map(|m| (None, m)),
            None => w.name.as_deref().and_then(take_ended_named).map(|(run, m)| (Some(run), m)),
        };
        if let Some((run, m)) = found {
            if let Some(run) = run {
                w.learned_run(run);
            }
            feed.note_node(&w.secret, node_of_end(&m));
            if let Some(exit) = message_verdict(&m) {
                keep_watched_end(w, feed, exit);
            }
            w.ended_at = Some((now, m));
        }
    }
    // Its spawn's answer named no run, and its own deadline passed (mf-hg1.3 review): decide now.
    // A box that fetched in the meantime runs the job (above); one that hasn't is asked for again,
    // and its old secret is revoked just below so it can never fetch it after that. This holds even
    // if wicket's children already listed its run (review round 2 finding 2). For a known run whose
    // deadline and state probe fall due together, wait for that probe's answer first (mf-hg1.2): a
    // refusal for room found there is the job's place in line, not a lost spawn.
    if w.lost.is_none()
        && no_run_waiting(w)
        && now >= w.no_run_by.unwrap()
    {
        let waiting_for_probe = w.run.is_some() && w.deadline_probe != Some(true);
        if waiting_for_probe && w.deadline_probe.is_none() {
            w.deadline_probe = Some(false);
        }
        if !waiting_for_probe || now.saturating_duration_since(w.no_run_by.unwrap()) > DEADLINE_PROBE_GRACE {
            expire_no_run(w, now);
        }
    }
    // wicket listed no box of its name, or its deadline passed (mf-hg1.3): ask again, unless it
    // fetched in the meantime (then it runs the job, and the lookup was early). A late box of it
    // is refused from here on.
    if let Some(why) = w.lost.take()
        && !fetched
        && feed.revoke_unfetched(&w.secret)
    {
        forget_step_row(w);
        return Some(Try::Lost(w.run.clone(), why));
    }
    if let Some((at, why)) = &w.ended_at {
        if !fetched && no_room(why) {
            forget_step_row(w);
            return Some(Try::NoRoom(why.clone()));
        }
        // Its status may still be on its way after the box's end is known.
        if now.saturating_duration_since(*at) > STATUS_AFTER_END {
            // After the feed's last chance to report, use wicket's matched end if it proved
            // the job's own exit and all its uploads are here.
            if let Some(exit) = message_verdict(why)
                && keep_watched_end(w, feed, exit)
            {
                let mut log = w.log.lock().unwrap();
                append_log_best_effort(&mut log, &format!("microforge: its box's exit never reached mf: exit {exit}, from wicket's run_finished message\n"));
                return Some(Try::Ended(Ended::Exited(exit)));
            }
            // Ended before it had its job (mf-pxkb): none of the job ran.
            forget_step_row(w);
            return Some(Try::Ended(Ended::Box(if fetched { why.clone() } else { unfetched_end(why) })));
        }
    }
    if w.started && now >= w.deadline {
        forget_step_row(w);
        return Some(Try::Ended(Ended::TimedOut));
    }
    if w.ended_at.is_none() && !fetched && now >= w.start_by {
        // wicket can hold a box for room for ten minutes and more before it refuses it, and shows
        // it as running meanwhile: no start signal says it began (mf-kqun, run 8700s: a box held
        // 11:55 to 12:05 was ended here at 300 s as "never fetched" and its branch dropped). So the
        // box's end (a refusal for room, or any other end) decides while it waits; mf only gives
        // up waiting at START_WAIT_FACTOR start timeouts, and then puts the job back in line.
        let cap = w.start_timeout * START_WAIT_FACTOR;
        if !w.start_said {
            w.start_said = true;
            let mut f = w.log.lock().unwrap();
            append_log_best_effort(&mut f, &format!("microforge: its {} box ({}) hasn't fetched its payload in {}s and wicket hasn't said it ended: it may be held for room. Waiting for wicket's word, up to {}s in all (mf-kqun)\n", w.kind(), w.run.as_deref().unwrap_or("no run id"), w.start_timeout.as_secs(), cap.as_secs()));
        }
        // Its slot moves on first (mf-hg1.3), so the box this gives up on can't fetch the job once
        // it is asked again; one that fetched in the gap runs it.
        if now >= w.start_by + cap.saturating_sub(w.start_timeout) && feed.revoke_unfetched(&w.secret) {
            forget_step_row(w);
            return Some(Try::Capped(
                w.run.clone(),
                format!(
                    "no room on this node, as far as mf can tell: its box ({}) never fetched its payload within {}s of its spawn and wicket never said it ended: it didn't start, or can't reach the job feed",
                    w.run.as_deref().unwrap_or("no run id"),
                    cap.as_secs()
                ),
            ));
        }
    }
    None
}
/// Reads wicket's next message for this box's children for up to two seconds, filing a
/// run_finished under the runs it names. With `budget`, no call outlasts it (a box's no-run
/// deadline, mf-hg1.3 review). Err: the gateway didn't answer.
#[derive(Debug, PartialEq, Eq)]
enum ReadOutcome { Read, NotRead }

fn read_ends(gateway: &str, waiting_for: &str, budget: Option<Duration>) -> Result<ReadOutcome> {
    read_gateway_message(gateway, waiting_for, budget, |m| deliver_gateway_message(gateway, waiting_for, m))
}

/// Read and dispatch under the same per-gateway turn, so consumers cannot overtake each other.
fn read_gateway_message(gateway: &str, waiting_for: &str, budget: Option<Duration>, other: impl FnOnce(&str)) -> Result<ReadOutcome> {
    let start = Instant::now();
    let reader = ticker_for(gateway);
    // The no-run budget includes time waiting for another reader, not just the gateway call.
    // Without one, look at the box again at least every two seconds while another reader holds
    // the turn; this is not a gateway failure or a newly read event.
    let turn_budget = Some(budget.map_or(Duration::from_secs(2), |b| b.min(Duration::from_secs(2))));
    let Some(_guard) = reader.reader.enter(turn_budget, false) else { return Ok(ReadOutcome::NotRead) };
    let remaining = budget.map(|b| b.saturating_sub(start.elapsed()));
    let (wait_s, timeout) = match remaining {
        Some(b) if b <= Duration::from_millis(1) => return Ok(ReadOutcome::NotRead),
        Some(b) => (b.as_secs().clamp(1, 2), b.min(Duration::from_secs(15))),
        None => (2, Duration::from_secs(15)),
    };
    let m = next_gateway_answer(&reader, || call(gateway, "await_message", json!({ "timeout_seconds": wait_s }), timeout))?;
    dispatch_wait_answer(&m, waiting_for, other);
    Ok(ReadOutcome::Read)
}

/// Dispatch one answer before reading another. Every message is passed whole to the other
/// consumer too: an agent's run_finished is not necessarily a CI box's. The callback is not a
/// verdict or a claim about sender identity.
fn dispatch_wait_answer(m: &str, waiting_for: &str, other: impl FnOnce(&str)) -> bool {
    if let Some(end) = run_finished(m) {
        // CI's boxes are programs. Keep verified agent ends out of the bounded CI cache,
        // but retain support for older end envelopes without a sender kind.
        if end["from"]["kind"] != "agent" || end["from"]["verified_by"] != "wicket" {
            file_ended(m);
        }
        other(m);
        true
    } else if is_message(m) {
        other(m);
        true
    } else {
        if let Some(odd) = odd_wait_answer(m) {
            log_odd_wait_answer(waiting_for, &odd);
        }
        false
    }
}

/// `await_message`'s ordinary empty answer (wicket's `no message after ...`, and the tests' `no
/// message`): silent. Anything else that is neither that nor a message is logged once, cut to
/// 300 characters, so it is not dropped silently (mf-hg1.1 review round 5 C).
fn no_message_answer(m: &str) -> bool {
    let t = m.trim();
    t == "no message" || t.starts_with("no message after")
}

fn odd_wait_answer(m: &str) -> Option<String> {
    if no_message_answer(m) || is_message(m) {
        return None;
    }
    let one = m.replace(['\n', '\r'], " ");
    let cut: String = one.chars().take(300).collect();
    Some(if cut.is_empty() { "(empty)".into() } else { cut })
}

/// Says once per waiting box/answer, not on every read poll, that `await_message` gave neither a
/// message nor its ordinary empty answer.
fn log_odd_wait_answer(waiting_for: &str, odd: &str) {
    static SAID: Mutex<Option<std::collections::HashSet<String>>> = Mutex::new(None);
    let key = format!("{waiting_for}\0{odd}");
    let mut g = SAID.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let set = g.get_or_insert_with(std::collections::HashSet::new);
    if set.len() < 64 && set.insert(key) {
        eprintln!("mf ci: await_message while waiting for {waiting_for} gave neither a message nor no message: {odd}");
    }
}

/// How long a restart reads waiting run_finished messages before adopting boxes (all of it, and a
/// cap on how many messages read; each await is short).
const START_END_BOUND: Duration = if cfg!(test) { Duration::from_secs(3) } else { Duration::from_secs(20) };
const START_END_MAX: usize = 64;

/// Reads the run_finished messages wicket holds, until it says there is none, filing each as
/// `read_ends` does so a box that ended before the restart can be judged from its message. Any
/// error or the bound leaves what is known; the caller goes on.
pub(crate) fn drain_ended_messages(gateway: &str, waiting_for: &str) -> usize {
    let start = Instant::now();
    let mut read = 0;
    let mut timed_out = false;
    let mut failed = None;
    let reader = ticker_for(gateway);
    // Once a drain is waiting, later ordinary reads yield; the in-flight await still dispatches
    // first. Its wait counts against the same restart bound as the drain itself.
    let Some(_guard) = reader.reader.enter(Some(START_END_BOUND), true) else {
        eprintln!("mf ci: stopped reading waiting messages for {waiting_for}: the {:?} limit was used up waiting for the shared reader; going on with what is known", START_END_BOUND);
        return 0;
    };
    while read < START_END_MAX {
        let left = START_END_BOUND.saturating_sub(start.elapsed());
        if left <= Duration::from_millis(1) {
            timed_out = true;
            break;
        }
        let timeout = left.min(Duration::from_secs(5));
        let m = match next_gateway_answer(&reader, || call(gateway, "await_message", json!({ "timeout_seconds": 1 }), timeout)) {
            Ok(m) => m,
            Err(e) => {
                if start.elapsed() >= START_END_BOUND.saturating_sub(Duration::from_millis(1)) {
                    timed_out = true;
                } else {
                    failed = Some(format!("{e:#}"));
                }
                break;
            }
        };
        if dispatch_wait_answer(&m, waiting_for, |m| deliver_gateway_message(gateway, waiting_for, m)) {
            read += 1;
        } else {
            break;
        }
    }
    if read >= START_END_MAX {
        eprintln!("mf ci: stopped reading waiting messages for {waiting_for}: the {START_END_MAX}-message limit was used up; going on with what is known");
    } else if timed_out {
        eprintln!("mf ci: stopped reading waiting messages for {waiting_for}: the {:?} limit was used up; going on with what is known", START_END_BOUND);
    } else if let Some(e) = failed {
        eprintln!("mf ci: reading waiting messages for {waiting_for} (going on with what is known): {e}");
    }
    read
}

/// Whether a box is due to be looked up in wicket's state (mf-pxkb): its end not read, its payload
/// not fetched, a run id known, and `after` past its spawn.
fn probe_due(w: &Watch, now: Instant, after: Duration) -> bool {
    let spawned = w.start_by.checked_sub(w.start_timeout).unwrap_or(w.start_by);
    w.awaits_end() && !w.started && w.run.is_some() && now.saturating_duration_since(spawned) >= after
}

/// How long a box whose spawn's answer named no run is waited for (mf-hg1.3), and how often a
/// queued one's request is asked about meanwhile: past the limit, one lookup by its name in wicket's
/// children decides (its run, or ask again), so no such box waits for the 1800 s start cap.
fn no_run_times(gateway: &str) -> Option<(Duration, Duration)> {
    #[cfg(test)]
    return probe_times(gateway);
    #[cfg(not(test))]
    {
        let _ = gateway;
        Some((NO_RUN_LIMIT, QUEUED_ASK_EVERY))
    }
}

/// A wicket deploy should cost a job a minute at most (mf-hg1.3).
#[cfg_attr(test, allow(dead_code))]
const NO_RUN_LIMIT: Duration = Duration::from_secs(60);
/// How long past its no-run deadline a known run waits for its state probe's answer before the
/// deadline decides anyway (mf-hg1.2 review round 5): three times the longest honest probe wait
/// (its own 30 s call), so a loaded machine or a slow gateway still lets the refusal-for-room
/// answer win while a probing thread that panicked cannot hold the job to the 1800 s start wait.
const DEADLINE_PROBE_GRACE: Duration = Duration::from_secs(90);
/// Each ask waits up to QUEUED_ASK_WAIT_S itself: a queued spawn's answer is known within seconds.
#[cfg_attr(test, allow(dead_code))]
const QUEUED_ASK_EVERY: Duration = Duration::from_secs(5);

/// Whether a box whose spawn's answer named no run (or whose run was listed early) is still
/// waiting for its no-run deadline: it hasn't fetched its payload, no end or verdict, and its
/// deadline still stands (mf-hg1.3 review round 2: learning the run cancels nothing until fetch).
fn no_run_waiting(w: &Watch) -> bool {
    w.no_run_by.is_some() && !w.started && w.awaits_end() && w.refused.is_none() && w.lost.is_none()
}

/// Whether a box's run is still unknown: its identity is looked up by name, or its queued spawn
/// followed, until its run is recorded, even after it fetched its payload (review round 2
/// finding 1).
fn identity_unknown(w: &Watch) -> bool {
    w.run.is_none() && w.awaits_end() && w.refused.is_none() && w.lost.is_none()
}

/// Whether a queued spawn is still to be followed: until its run is learned or its deadline, even
/// after the box fetched (review round 2 finding 1).
fn queued_waiting(w: &Watch) -> bool {
    w.queued.is_some() && identity_unknown(w)
}

/// Its spawn's answer named no run and its deadline passed without a fetch (mf-hg1.3 review):
/// mark it lost with what was last learned about it, so its step revokes its secret and asks
/// again. Whatever wicket answered by then, one decision is made at the deadline.
fn expire_no_run(w: &mut Watch, now: Instant) {
    let spawned = w.start_by.checked_sub(w.start_timeout).unwrap_or(w.start_by);
    let secs = now.saturating_duration_since(spawned).as_secs();
    let q = w.queued.take();
    let miss = w.name_said.take();
    let why = if let Some(run) = w.run.as_deref() {
        format!("its box was listed as {run} by wicket's children, but it hasn't fetched its payload in {secs}s")
    } else {
        match (q, miss) {
            (Some(q), Some(m)) => format!("its spawn's answer named no run (queued as {q}, and not answered by then); wicket's children, asked {secs}s after it, {m}"),
            (Some(q), None) => format!("its spawn's answer named no run (queued as {q}, and not answered by then), and nothing settled it in {secs}s"),
            (None, Some(m)) => format!("its spawn's answer named no run, and wicket's children, asked {secs}s after it, {m}"),
            (None, None) => format!("its spawn's answer named no run, and nothing settled it in {secs}s"),
        }
    };
    w.lost = Some(why);
    w.no_run_by = None;
}

/// What wicket's children said about one name (mf-hg1.3 review).
#[derive(Debug, Clone, PartialEq)]
enum NamedBox {
    /// It lists a box of that name: its run, and its end message if it already ended.
    Listed { run: String, ended: Option<String> },
    /// A whole answer listed no box of that name.
    Absent,
    /// The answer couldn't be read as a whole list, so it proves nothing about the name.
    Unreadable(String),
}

/// What a lookup by name found (`named`, from probe_state) for the boxes it was about: a box
/// wicket lists takes its run (and its end, if already ended); a whole answer without it records
/// the miss for the deadline; an answer that couldn't be read is recorded as such and proves
/// nothing before the deadline. How many watches changed (adopted or ended).
fn apply_named<'a>(watches: impl Iterator<Item = &'a mut Watch>, named: &HashMap<String, NamedBox>, now: Instant) -> usize {
    let mut n = 0;
    for w in watches {
        if w.run.is_some() {
            continue;
        }
        let Some(name) = w.name.clone() else { continue };
        let Some(found) = named.get(&name) else { continue };
        // A late answer doesn't decide a box past its deadline: its step asks again.
        if no_run_waiting(w) && now >= w.no_run_by.unwrap() {
            continue;
        }
        let spawned = w.start_by.checked_sub(w.start_timeout).unwrap_or(w.start_by);
        let secs = now.saturating_duration_since(spawned).as_secs();
        match found {
            NamedBox::Listed { run, ended } => {
                let mut f = w.log.lock().unwrap();
                append_log_best_effort(&mut f, &format!("microforge: its {} box's spawn answer named no run; wicket's children list {name} as {run} ({secs}s after the spawn): watching that run (mf-hg1.3)\n", if w.job_box { "job" } else { "fetch" }));
                drop(f);
                w.learned_run(run.clone());
                if let Some(m) = ended
                    && !ended_filed(run)
                {
                    file_ended(m);
                }
                n += 1;
            }
            NamedBox::Absent => {
                w.name_said = Some(format!("list no box {name}"));
            }
            NamedBox::Unreadable(why) => {
                w.name_said = Some(format!("couldn't be read: {why}"));
            }
        }
    }
    n
}

/// The request id in an answer of wicket's node that queued a call while its control host was
/// away (mf-hg1.3): "queued: spawn needs approval, and wicket's control host is unreachable from
/// your node. It is made as q-… when the control host is back; call await_grant with request_id
/// q-… to follow it." (wicket-node's queue_call, read at c2e529c).
fn queued_request(said: &str) -> Option<String> {
    if !said.trim_start().starts_with("queued") && !said.contains("await_grant") {
        return None;
    }
    let mut rest = said;
    while let Some(i) = rest.find("q-") {
        let before = rest[..i].chars().last();
        let id: String = rest[i..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
        if before.is_none_or(|c| !c.is_ascii_alphanumeric()) && id.len() > 2 {
            return Some(id);
        }
        rest = &rest[i + 2..];
    }
    None
}

/// How long one await_grant waits for a queued spawn's answer: short, as each is asked from the
/// ticker, which watches every box.
const QUEUED_ASK_WAIT_S: u64 = if cfg!(test) { 1 } else { 5 };

/// What became of a queued spawn, from await_grant's answer `said` (mf-hg1.3).
#[derive(Debug, PartialEq)]
enum Queued {
    /// wicket made it and started the box: its run.
    Started(String),
    /// wicket made it and had no room: the refusal, for the job's place in line.
    NoRoom(String),
    /// Not answered yet.
    Pending,
    /// wicket made it, or gave it up, and no box came of it: why.
    Gone(String),
    /// Decided, with no run named: what wicket's children list under its name settles it.
    Unknown,
}

/// wicket-node's await_grant answers about a queued spawn (nodegw.rs at f7bb46f4): "<q> was made
/// when the control host came back: <the spawn's own answer>", with that answer's isError (a
/// refusal for room is an error); "pending: <q> is queued on your node, ..." while it waits; and
/// "no request <q> for this run" (an error) for one it doesn't know, which the lookup by name
/// settles. `is_error`: wicket's isError.
fn queued_said(said: &str, is_error: bool) -> Queued {
    const MADE: &str = "when the control host came back: ";
    if let Some(i) = said.find(MADE) {
        let answer = said[i + MADE.len()..].trim();
        return match (is_error, first_run_id(answer)) {
            (false, Some(run)) => Queued::Started(run),
            (false, None) => Queued::Unknown,
            (true, _) if no_room(answer) => Queued::NoRoom(answer.to_string()),
            (true, _) => Queued::Gone(answer.chars().take(400).collect()),
        };
    }
    if said.trim_start().starts_with("pending") {
        return Queued::Pending;
    }
    Queued::Unknown
}

/// Asks wicket what came of a queued spawn `q`, and applies it to its watch `w` (mf-hg1.3): a run
/// to watch, a refusal for room, lost (asked again), or still waiting, till the no-run limit's
/// lookup by name decides. Err from wicket proves nothing.
fn follow_queued(w: &mut Watch, said: Result<String>, now: Instant) {
    let Some(q) = w.queued.clone() else { return };
    if !queued_waiting(w) || w.no_run_by.is_some_and(|d| now >= d) {
        return;
    }
    let spawned = w.start_by.checked_sub(w.start_timeout).unwrap_or(w.start_by);
    let secs = now.saturating_duration_since(spawned).as_secs();
    // An answer with isError comes as an Err of call()'s, "gateway await_grant: <its text>"; any
    // other Err (wicket not reached) says nothing.
    let what = match &said {
        Ok(s) => queued_said(s, false),
        Err(e) => match format!("{e:#}").split_once("gateway await_grant: ") {
            Some((_, text)) => queued_said(text, true),
            None => Queued::Pending,
        },
    };
    let say = |line: String| {
        let mut f = w.log.lock().unwrap();
        append_log_best_effort(&mut f, &format!("microforge: {line}\n"));
    };
    match what {
        Queued::Started(run) => {
            say(format!("wicket made its queued spawn {q} once its control host was back: {run} ({secs}s after the spawn), watched from here"));
            w.learned_run(run);
        }
        Queued::NoRoom(why) => {
            say(format!("wicket made its queued spawn {q} once its control host was back and had no room ({secs}s after the spawn): it takes its place in line again"));
            w.refused = Some(why);
            w.queued = None;
            w.no_run_by = None;
        }
        Queued::Gone(why) => {
            w.lost = Some(format!("wicket's queued spawn {q} came to no box ({secs}s after the spawn): {why}"));
            w.queued = None;
            w.no_run_by = None;
        }
        Queued::Unknown => {
            say(format!("wicket's answer about its queued spawn {q} names no run: its box is looked for by name"));
            w.queued = None;
        }
        Queued::Pending => {}
    }
}

/// Asks wicket's await_grant about queued spawn `q`, within `budget` (its box's no-run deadline;
/// mf-hg1.3 review): no call outlasts the time left.
fn ask_queued(gateway: &str, q: &str, budget: Duration) -> Result<String> {
    if budget <= Duration::from_millis(1) {
        return Err(anyhow::anyhow!("gateway await_grant: no time left before the box's deadline"));
    }
    let left = budget.saturating_sub(Duration::from_millis(5)).max(Duration::from_millis(1));
    let wait_s = left.as_secs().clamp(1, QUEUED_ASK_WAIT_S);
    call(gateway, "await_grant", json!({ "request_id": q, "timeout_seconds": wait_s }), left)
}

/// Records a job box's start attempt (mf-pxkb, for mf-pg06.17): what `t` came to, how mf learned
/// it, whether the box had fetched its payload, and wicket's status and cause. A record that can't
/// be kept is logged; the job goes on.
fn record_attempt(record: Option<&BoxRecord>, w: &Watch, t: &Try, node: Option<String>) {
    let Some(rec) = record.filter(|r| r.job_box) else { return };
    let said = w.ended_at.as_ref().map(|(_, m)| m.as_str());
    let field = |k: &str| said.and_then(|m| serde_json::from_str::<Value>(m).ok()).and_then(|v| end_str(&v, k));
    let from_wicket = || match said {
        Some(m) if m.contains("\"via\":\"children\"") => "state",
        Some(_) => "message",
        None => "spawn",
    };
    let (came_to, learned) = match t {
        Try::Ended(Ended::Exited(_)) => ("ended", "status"),
        Try::Ended(Ended::TimedOut) => ("ended", "deadline"),
        Try::Ended(_) => ("ended", from_wicket()),
        Try::NoRoom(_) => ("no-room", from_wicket()),
        Try::Capped(..) => ("capped", "wait"),
        Try::Lost(..) => ("lost", "state"),
    };
    let a = crate::store::StartAttempt {
        repo: rec.job.repo.clone(),
        run: rec.job.run as i64,
        job: rec.job.job.clone(),
        attempt: rec.job.attempt.map(|a| a as i64),
        seq: 0,
        box_run: w.run.clone(),
        node: node.or_else(|| field("node")),
        at: chrono::Utc::now().timestamp(),
        fetched: w.started,
        came_to: came_to.into(),
        learned: learned.into(),
        status: field("status"),
        cause: field("cause"),
        fields: said.map(attempt_fields),
    };
    keep_attempt(rec, &a);
}

/// What of a box's end message (or its state record) an attempt keeps as wicket's fields
/// (mf-pg06.17), with `room`: what a refusal for room lacked.
fn attempt_fields(said: &str) -> String {
    let mut out = serde_json::Map::new();
    match serde_json::from_str::<Value>(said) {
        Ok(v) => {
            for k in ["status", "cause", "note", "exit_status", "node", "refused_for_room", "state", "via", "mf_unfetched"] {
                if let Some(x) = end_field(&v, k) {
                    out.insert(k.into(), x);
                }
            }
            if let Some(room) = end_str(&v, "cause").as_deref().and_then(crate::ci_line::words::room_detail) {
                out.insert("room".into(), room);
            }
        }
        Err(_) => {
            out.insert("said".into(), json!(said.chars().take(2000).collect::<String>()));
            if let Some(room) = crate::ci_line::words::room_detail(said) {
                out.insert("room".into(), room);
            }
        }
    }
    Value::Object(out).to_string()
}

/// Records a start attempt that ended at its spawn (mf-pg06.17): wicket refused it for room
/// (`no-room`: the job keeps its place in line) or its spawn failed (`not-started`: a refusal, a
/// timeout reading wicket's answer). wicket's words are its cause.
fn record_spawn_attempt(record: Option<&BoxRecord>, came_to: &str, why: &str) {
    let Some(rec) = record.filter(|r| r.job_box) else { return };
    let a = crate::store::StartAttempt {
        repo: rec.job.repo.clone(),
        run: rec.job.run as i64,
        job: rec.job.job.clone(),
        attempt: rec.job.attempt.map(|a| a as i64),
        seq: 0,
        box_run: None,
        node: None,
        at: chrono::Utc::now().timestamp(),
        fetched: false,
        came_to: came_to.into(),
        learned: "spawn".into(),
        status: None,
        cause: Some(why.chars().take(2000).collect()),
        fields: Some(attempt_fields(why)),
    };
    keep_attempt(rec, &a);
}

/// Writes an attempt to mf.db; one that can't be kept is logged, and the job goes on.
fn keep_attempt(rec: &BoxRecord, a: &crate::store::StartAttempt) {
    match crate::store::open(&rec.job.root) {
        Ok(c) => {
            if let Err(e) = crate::store::start_attempt_add(&c, a) {
                eprintln!("mf ci: recording a start of run {} {}'s box: {e:#}", a.run, a.job);
            }
        }
        Err(e) => eprintln!("mf ci: recording a start of run {} {}'s box: {e:#}", a.run, a.job),
    }
}

/// Waits on this thread for a started box to be over (a fetch box's, a canary's). Its no-run
/// deadline bounds every call it makes (mf-hg1.3 review): lookups, queued follows and reading ends.
fn watch_here(r: &SpawnRunner, feed: &Feed, w: &mut Watch) -> Try {
    let probe = probe_times(&r.gateway);
    let mut probed: Option<Instant> = None;
    let mut queued_asked: Option<Instant> = None;
    let job_box = w.job_box;
    let mut on_started = || {
        if job_box {
            box_started_now();
        }
    };
    loop {
        if let Some(t) = step(w, feed, Instant::now(), &mut on_started) {
            return t;
        }
        let now = Instant::now();
        let no_run = no_run_times(&r.gateway);
        let (_, ask_every) = no_run.unwrap_or((NO_RUN_LIMIT, QUEUED_ASK_EVERY));
        // A queued spawn is followed by its request id until its run is learned, even after the
        // box fetched (finding 1), with what time is left before the deadline if one still stands.
        if queued_waiting(w)
            && let Some(q) = w.queued.clone()
            && queued_asked.is_none_or(|t| now.saturating_duration_since(t) >= ask_every)
        {
            queued_asked = Some(now);
            let deadline = w.no_run_by;
            let left = deadline.map_or(Duration::from_secs(QUEUED_ASK_WAIT_S + 1), |d| d.saturating_duration_since(now));
            if left > Duration::from_millis(10) {
                let said = ask_queued(&r.gateway, &q, left);
                let done = Instant::now();
                if deadline.is_none_or(|d| done < d) {
                    follow_queued(w, said, done);
                }
            }
        }
        let now = Instant::now();
        // Its run's state, when it hasn't fetched its payload a while after its spawn (mf-pxkb),
        // or its name, before its no-run deadline (mf-hg1.3 review), in one children call.
        let deadline_probe = w.deadline_probe == Some(false);
        let run_due = probe.is_some_and(|(after, every)| {
            (deadline_probe || probe_due(w, now, after))
                && (deadline_probe || probed.is_none_or(|t| now.saturating_duration_since(t) >= every))
        });
        let name_due = identity_unknown(w)
            && w.name.is_some()
            && w.no_run_by.is_none_or(|d| now < d)
            && probed.is_none_or(|t| now.saturating_duration_since(t) >= ask_every);
        if run_due || name_due {
            let left = if name_due { w.no_run_by.map_or(children_call_timeout(&r.gateway), |d| d.saturating_duration_since(now)) } else { children_call_timeout(&r.gateway) };
            if left > Duration::from_millis(10) {
                probed = Some(now);
                let runs: Vec<String> = if run_due { w.run.clone().into_iter().collect() } else { vec![] };
                let names: Vec<String> = if name_due { w.name.clone().into_iter().collect() } else { vec![] };
                let timeout = children_call_timeout(&r.gateway).min(left).saturating_sub(Duration::from_millis(5)).max(Duration::from_millis(1));
                match probe_state(&r.gateway, &runs, &names, timeout) {
                    Ok((_, named)) => {
                        apply_named(std::iter::once(&mut *w), &named, Instant::now());
                    }
                    Err(e) => eprintln!("mf ci: asking the gateway for the state of box {} (it still ends by its message, status or start wait): {e:#}", w.run.as_deref().or(w.name.as_deref()).unwrap_or_default()),
                }
                if w.deadline_probe == Some(false) {
                    w.deadline_probe = Some(true);
                }
            }
        }
        if w.awaits_end() {
            let budget = no_run_waiting(w).then(|| w.no_run_by.unwrap().saturating_duration_since(Instant::now()));
            if budget.is_some_and(|b| b <= Duration::from_millis(1)) {
                continue;
            }
            if read_ends(&r.gateway, w.run.as_deref().unwrap_or("its box"), budget).is_err() {
                // Never past its deadline: its next step decides it.
                let pause = match no_run_waiting(w) {
                    true => Duration::from_secs(2).min(w.no_run_by.unwrap().saturating_duration_since(Instant::now())),
                    false => Duration::from_secs(2),
                };
                if !pause.is_zero() {
                    std::thread::sleep(pause);
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// Asks wicket for a job's box. `seat`: the job's place in the line, given up as soon as wicket
/// starts its box: the room is its then, and the next job in line is offered the next (held to the
/// job's end, it let one job of a size run at a time, 2026-12-05). Its time starts with its box
/// (mf-1t0): waiting for room took none of it.
#[allow(clippy::too_many_arguments)]
fn ask_for_box(r: &SpawnRunner, feed: &Feed, child: &mut Child, secret: &str, log: &Arc<Mutex<File>>, timeout: Duration, seat: &mut Seat, record: Option<&BoxRecord>, room_since: Instant) -> Result<Asked> {
    // Waits of an hour and more for wicket's test boxes used to end those jobs as failures, no test
    // run. The deadline is set again when the box fetches its payload (mf-9ghe).
    let limit = timeout + grace(&r.gateway);
    let deadline = Instant::now() + limit;
    let kind = box_kind(child);
    let box_timeout = timeout + Duration::from_secs(60);
    // This spawn's own name and secret (mf-hg1.3): a spawn whose answer names no run is looked up
    // in wicket's children by its name, and one asked again after it gets the next generation's.
    // A GitHub box (mf-200p) keeps its own name: its queued answer is mf-200p's (its job runs here),
    // and it is never looked up by name.
    let (box_secret, id) = feed.current_box(secret);
    let name = if child.zone.is_some() { child.name.to_string() } else { spawn_name(child.name, &id) };
    let mut args = spawn_args(&r.gateway, feed.port, child, &box_secret, box_timeout);
    args["name"] = json!(name);
    let asked: Vec<Warm> = child.warm.to_vec();
    let mut reach = child.reach.to_vec();
    let mut decode_slash = reach.iter().any(|r| r.host == NPM_REGISTRY);
    let said = loop {
        match call(&r.gateway, "spawn", args.clone(), SPAWN_CALL_TIMEOUT) {
            // wicket's control host is away and the spawn is queued (q-...), with no run id: a
            // GitHub box (mf-200p) isn't waited for, as it may come at any time or never; its job
            // runs here at once, and GitHub stays on. If the box comes later it finds no payload:
            // its slot goes with this attempt.
            Ok(s) if child.zone.is_some() && queued(&s) => bail!("gateway spawn queued, not started (no run id): {}", s.chars().take(300).collect::<String>()),
            Ok(s) => break s,
            // A wrong or rolled-back zone reserve must never fail CI (mf-a0a): say so once in the
            // job log, and ask again with no memory_reserve. A second refusal is reported as any.
            Err(e) if (child.job_box || child.zone.is_some()) && child.memory_reserve.is_some() && memory_reserve_refused(&format!("{e:#}")) => {
                let detail: String = format!("{e:#}").replace('\n', " ").chars().take(300).collect();
                let mut f = log.lock().unwrap();
                append_log_best_effort(&mut f, &format!("microforge: wicket refused its job box's memory_reserve ({detail}); asking again once without a reserve\n"));
                child.memory_reserve = None;
                args["zone"]["limits"] = child_limits(child, box_timeout);
            }
            // Likewise a refused cpus_reserve (mf-v3lw): it falls back to none, so wicket reserves the whole limit.
            Err(e) if (child.job_box || child.zone.is_some()) && child.cpus_reserve.is_some() && cpus_reserve_refused(&format!("{e:#}")) => {
                let detail: String = format!("{e:#}").replace('\n', " ").chars().take(300).collect();
                let mut f = log.lock().unwrap();
                append_log_best_effort(&mut f, &format!("microforge: wicket refused its job box's cpus_reserve ({detail}); asking again once without a reserve\n"));
                child.cpus_reserve = None;
                args["zone"]["limits"] = child_limits(child, box_timeout);
            }
            // A cache is an optimisation, and a refused one must never fail CI (mf-9yp): say so once
            // in the job log, and ask again with no warm directories. A second refusal is reported as any.
            Err(e) if child.job_box && !child.warm.is_empty() && warm_refused(&format!("{e:#}")) => {
                let detail: String = format!("{e:#}").replace('\n', " ").chars().take(300).collect();
                let mut f = log.lock().unwrap();
                append_log_best_effort(&mut f, &format!("microforge: wicket refused its job box's warm directory ({detail}); asking again once without one: this build starts cold\n"));
                child.warm = &[];
                if let Some(z) = args["zone"].as_object_mut() {
                    z.remove("warm");
                }
            }
            // A fetch box reaching npm's registry with decode_slash needs mf.yaml's own rule to
            // allow it (wicket's subset rule). An older mf.yaml without it (a rollback) refuses
            // the child's zone: ask again once without it, saying so in the job log.
            Err(e) if decode_slash && decode_slash_refused(&format!("{e:#}")) => {
                let detail: String = format!("{e:#}").replace('\n', " ").chars().take(300).collect();
                let mut f = log.lock().unwrap();
                append_log_best_effort(&mut f, &format!("microforge: wicket refused its fetch box's decode_slash reach ({detail}); asking again once without it: scoped npm packages may fail\n"));
                args["zone"]["reach"] = reach_json(&reach, false);
                decode_slash = false;
            }
            Err(e) if !child.job_box && child.zone.is_none() && !refused_reach(&reach, &format!("{e:#}")).is_empty() => {
                let detail: String = format!("{e:#}").replace('\n', " ").chars().take(300).collect();
                let hosts = refused_reach(&reach, &format!("{e:#}"));
                let mut f = log.lock().unwrap();
                append_log_best_effort(&mut f, &format!("{REACH_REFUSED} {} ({detail}); asking again without it: a git dependency's archive can't be fetched until mf's zone (mf.yaml) allows it\n", hosts.join(", ")));
                reach.retain(|r| !hosts.contains(&r.host));
                args["zone"]["reach"] = reach_json(&reach, decode_slash);
            }
            // A GitHub box no node will ever take (each refuses it for its CA, say: mf-200p) is not
            // waited for: its job runs here, and GitHub goes off (ci_github::send).
            Err(e) if child.zone.is_some() && crate::ci_line::words::lasting_everywhere(&format!("{e:#}")) => return Err(e),
            Err(e) if no_room(&format!("{e:#}")) => return Ok(Asked::NoRoom(format!("{e:#}"))),
            // Its box never started: none of the job ran (mf-gdya review).
            Err(e) if infra_kind(&e).is_some() => return Err(e).context("starting the job's box"),
            Err(e) => return Err(infra_end(crate::ci_causes::NEVER_STARTED, format!("starting the job's box: {e:#}"))),
        }
    };
    seat.started();
    let spawned_at = Instant::now();
    let spawned_unix = chrono::Utc::now().timestamp();
    let run = first_run_id(&said);
    // The node it ran on: spawn's answer names it, or its run_finished does later (mf-30k).
    feed.set_node(secret, node_of_answer(&said));
    if let Some(rec) = record {
        // Under the secret its box uses, with '' while no run is known: a restart adopting it
        // makes its slot under that, or finds it by name (mf-hg1.3 review round 2).
        rec.spawned(feed, &box_secret, run.as_deref().unwrap_or(""), Some(&name), spawned_unix);
        #[cfg(test)]
        if run.is_some() && tests::crash_after_spawn(&rec.job.sha) {
            panic!("test: the server stops after its box's spawn");
        }
    }
    if child.job_box {
        feed.set_warm(secret, &asked, child.warm);
        let line = warm_report(&asked, child.warm, &said);
        eprintln!("mf ci: job box {name}: {}", line.replace('\n', " | "));
        let mut f = log.lock().unwrap();
        append_log_best_effort(&mut f, &format!("{line}\n"));
    }
    {
        let mut f = log.lock().unwrap();
        let on = feed.node(secret).map(|n| format!(" on node {n}")).unwrap_or_default();
        append_log_best_effort(&mut f, &format!("microforge: got room for its {kind} box at {} after waiting {}s: {kind} box {}{on}\n", crate::base::now(), room_since.elapsed().as_secs(), run.as_deref().unwrap_or("(no run id in the answer)")));
        // What wicket said, when it named no run (mf-hg1.3: seven spawns in one second of a
        // wicket deploy were answered so, and nothing kept the answer). Its secrets left out.
        if run.is_none() {
            append_log_best_effort(&mut f, &format!("microforge: wicket's answer to the spawn of {name}, which names no run: {}\n", answer_excerpt(&said, &[secret, &box_secret])));
        }
    }
    // An answer naming no run (mf-hg1.3): a spawn wicket's node queued while its control host was
    // away is followed by its request id; any other is looked up by name in wicket's children.
    let queued = run.is_none().then(|| queued_request(&said)).flatten();
    let pending = run.is_none().then(|| seat.label.clone()).flatten();
    if let Some((repo, n, job)) = &pending {
        let said = match &queued {
            Some(q) => format!("wicket queued its box's spawn while its control host was away ({q}); mf follows it"),
            None => format!("wicket answered its box's spawn without a run; mf looks for {name} among wicket's boxes"),
        };
        crate::ci_line::set_pending(repo, *n, job, Some(&said));
    }
    if run.is_none() {
        let how = match &queued {
            Some(q) => format!("queued as {q} by wicket's node"),
            None => "no run in the answer".to_string(),
        };
        record_spawn_attempt(record, "no-run", &format!("{how}: {}", answer_excerpt(&said, &[secret, &box_secret])));
    }
    let deadline_no_run = run.is_none().then(|| Instant::now() + no_run_times(&r.gateway).map_or(NO_RUN_LIMIT, |(limit, _)| limit));
    Ok(Asked::Running(Watch {
        secret: secret.to_string(),
        box_secret: box_secret.clone(),
        record: record.cloned(),
        name: child.zone.is_none().then_some(name),
        lost: None,
        queued,
        refused: None,
        no_run_by: deadline_no_run,
        deadline_probe: None,
        name_said: None,
        pending,
        run,
        log: Arc::clone(log),
        job_box: child.job_box,
        deadline,
        limit,
        start_by: Instant::now() + r.start_timeout,
        start_timeout: r.start_timeout,
        start_said: false,
        ended_at: None,
        started: false,
        spawned: Some(spawned_at),
        spawned_unix,
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndSource {
    Children,
    Message,
    Kept,
}

#[derive(Debug, Clone)]
pub(crate) struct ChildEnd {
    pub exit: i32,
    pub node: Option<String>,
    pub source: EndSource,
}

/// Wicket's `children` answer as a restart uses it (mf-hg1.3 review round 2): running by run id,
/// run by name for records that name both, and whether every record was mappable (only then does
/// a missing name prove absence).
#[derive(Debug, Default, Clone)]
pub(crate) struct ChildrenAnswer {
    pub running: HashMap<String, bool>,
    pub named: HashMap<String, String>,
    pub complete: bool,
    pub ended: HashMap<String, ChildEnd>,
}

/// A job exit code mf can use as a verdict: never 96 or 97 (mf's own upload/bootstrap exits),
/// nor 137/143 (the box killed or stopped by wicket: a lost mf, not the job's own failure).
fn job_exit_code(code: i64) -> Option<i32> {
    i32::try_from(code).ok().filter(|c| !matches!(c, 96 | 97 | 137 | 143))
}

/// The exact status wicket writes for a job that exited on its own: `succeeded`, or
/// `failed (exit status: N)` with nothing after N. Every other state (killed, out of memory,
/// timeout, stopped, a bootstrap/upload code) proves no verdict. The cause must be absent or null.
fn exit_status_verdict(status: &str) -> Option<i32> {
    if status == "succeeded" {
        return Some(0);
    }
    let n = status.strip_prefix("failed (exit status: ")?.strip_suffix(')')?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let code: i32 = n.parse().ok()?;
    (code > 0).then_some(code).and_then(|c| job_exit_code(c as i64))
}

/// A child's own exit as wicket's record gives it, when the record proves the job itself exited
/// normally. Wicket puts `state` and `exit` (a JSON string with the same status and a cause) on
/// the record; an exit object or flat `exit_status` it never gave isn't read. None when the
/// record says anything else (a refusal for room, killed/out of memory/stopped/timed out, a
/// bootstrap/upload code, or a status that doesn't say a job exit).
fn child_exit(c: &Value) -> Option<i32> {
    if c.get("cause").is_some_and(|x| !x.is_null()) {
        return None;
    }
    let status = c.get("state").and_then(Value::as_str).filter(|s| *s != "ended")?;
    if let Some(exit) = c.get("exit").filter(|x| !x.is_null()) {
        // An exit object was never wicket's form; reject it rather than read a legacy shape.
        let s = exit.as_str()?;
        if let Ok(parsed) = serde_json::from_str::<Value>(s)
            && let Some(o) = parsed.as_object()
        {
            if o.get("cause").is_some_and(|x| !x.is_null()) {
                return None;
            }
            if let Some(st) = o.get("status").and_then(Value::as_str)
                && st != status
            {
                return None;
            }
        }
    }
    exit_status_verdict(status)
}

/// A held `run_finished` message's job exit, through the same strict status rule as a children
/// record: only wicket's `run_finished`, and only body.status and body.cause count, never
/// output_tail, top-level/from fields or the sender's words.
pub(crate) fn message_verdict(m: &str) -> Option<i32> {
    let v = run_finished(m)?;
    let body = v.get("body")?;
    let status = body.get("status")?.as_str()?;
    let mut rec = json!({ "state": status });
    if let Some(c) = body.get("cause").filter(|x| !x.is_null()) {
        rec["cause"] = c.clone();
    }
    child_exit(&rec)
}

pub(crate) fn message_node(m: &str) -> Option<String> {
    node_of_end(m)
}

/// Asks wicket for its children, keeping names and whether the list was complete.
pub(crate) fn children_state(r: &SpawnRunner) -> Result<ChildrenAnswer> {
    let said = call(&r.gateway, "children", json!({}), children_call_timeout(&r.gateway))?;
    let running = parse_children(&said);
    let (named, complete) = match children_by_name(&said) {
        Some(ch) => (ch.records.into_iter().map(|(name, run, _)| (name, run)).collect(), ch.complete),
        None => (HashMap::new(), false),
    };
    let ended = ended_exits(&said);
    Ok(ChildrenAnswer { running, named, complete, ended })
}

/// The children that ended with a readable job exit, by run id; only a wholly readable list
/// proves one (an unreadable or partial answer leaves what it says unknown).
fn ended_exits(said: &str) -> HashMap<String, ChildEnd> {
    let mut out = HashMap::new();
    let Ok(v) = serde_json::from_str::<Value>(said.trim()) else { return out };
    let Some(list) = v.as_array().cloned().or_else(|| v.get("children").and_then(Value::as_array).cloned()) else { return out };
    for c in list {
        let Some(id) = ["run", "id", "run_id"].iter().find_map(|k| c.get(*k).and_then(Value::as_str)).filter(|s| !s.is_empty()) else { continue };
        if ended_message_of_child(&c, id).is_none() {
            continue;
        }
        if let Some(exit) = child_exit(&c) {
            let node = c.get("node").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
            out.insert(id.to_string(), ChildEnd { exit, node, source: EndSource::Children });
        }
    }
    out
}


/// A `children` record's run_finished message, when it says its run ended (mf-pxkb). Only a
/// record that says it ended counts: one wicket holds for room can show "starting" or "waiting"
/// for ten minutes and more (mf-kqun).
fn ended_message_of_child(c: &Value, id: &str) -> Option<String> {
    let state = c.get("state").or_else(|| c.get("status")).and_then(Value::as_str).unwrap_or_default().to_ascii_lowercase();
    let named = ["ended_at", "ended_ms", "exit_status"].iter().any(|k| c.get(*k).is_some_and(|x| !x.is_null()));
    if !(named || matches!(state.as_str(), "ended" | "exited" | "failed" | "finished" | "stopped" | "refused" | "done" | "error")) {
        return None;
    }
    let mut m = json!({ "kind": "run_finished", "run": id, "via": "children" });
    for k in ["status", "state", "cause", "note", "exit_status", "node", "refused_for_room"] {
        if let Some(x) = c.get(k).filter(|x| !x.is_null()) {
            m[k] = x.clone();
        }
    }
    if m.get("status").is_none() {
        m["status"] = json!(state);
    }
    Some(m.to_string())
}

/// The runs wicket's `children` answer says have ended (mf-pxkb), each with a run_finished made of
/// its record (status, cause, note, exit_status, node; `via: children`), so that its end is read as
/// a message's is. Only a record that says it ended counts; a run it doesn't name is unknown.
fn ended_children(said: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    let Ok(v) = serde_json::from_str::<Value>(said.trim()) else {
        for line in said.lines() {
            if let Some(i) = line.find("run_") {
                let id: String = line[i..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
                if id.len() > 4 && line[i + id.len()..].to_ascii_lowercase().contains("ended") {
                    let m = json!({ "kind": "run_finished", "run": id, "status": "ended", "via": "children" });
                    out.push((id, m.to_string()));
                }
            }
        }
        return out;
    };
    let list = v.as_array().cloned().or_else(|| v.get("children").and_then(Value::as_array).cloned()).unwrap_or_default();
    for c in list {
        let Some(id) = ["run", "id", "run_id"].iter().find_map(|k| c.get(*k).and_then(Value::as_str)).filter(|s| !s.is_empty()) else { continue };
        if let Some(m) = ended_message_of_child(&c, id) {
            out.push((id.to_string(), m));
        }
    }
    out
}

/// One `children` call for a gateway's boxes (mf-pxkb, mf-hg1.3): files the end of each of `runs`
/// it says ended, as its run_finished would be (how many: a box that ended before fetching its
/// payload is then known in a minute, not when mf's own start wait runs out), and looks up each of
/// `names`, spawns whose answer named no run: its run if listed (with its end if ended), or a miss
/// only if the answer is a whole list; an answer it can't read proves nothing. `timeout`: no call
/// outlasts a box's no-run deadline (mf-hg1.3 review). Err: wicket didn't answer, which also
/// proves nothing either way.
fn probe_state(gateway: &str, runs: &[String], names: &[String], timeout: Duration) -> Result<(usize, HashMap<String, NamedBox>)> {
    let said = call(gateway, "children", json!({}), timeout)?;
    let mut n = 0;
    for (id, m) in ended_children(&said) {
        if runs.contains(&id) && !ended_filed(&id) {
            file_ended(&m);
            n += 1;
        }
    }
    let named = match children_by_name(&said) {
        Some(ch) => names
            .iter()
            .map(|name| {
                let found = match ch.records.iter().find(|(n, _, _)| n == name) {
                    Some((_, run, ended)) => NamedBox::Listed { run: run.clone(), ended: ended.clone() },
                    None if ch.complete => NamedBox::Absent,
                    None => NamedBox::Unreadable("the answer has a record without a name or run".into()),
                };
                (name.clone(), found)
            })
            .collect(),
        None => names.iter().map(|name| (name.clone(), NamedBox::Unreadable("the answer wasn't a list of boxes it could read".into()))).collect(),
    };
    Ok((n, named))
}

struct ChildrenByName {
    records: Vec<(String, String, Option<String>)>,
    /// Whether every record could be mapped to its box and run: only then is a missing name absent.
    complete: bool,
}

/// wicket's children by name (mf-hg1.3): (name, run, end message if ended) for records it can map.
/// A whole list still maps the records it can, and says whether it was complete; an older wicket's
/// lines or any other answer is None. (mf-hg1.3 review: a partial answer must not look like absence,
/// and one it can read shouldn't be discarded whole.)
fn children_by_name(said: &str) -> Option<ChildrenByName> {
    let v = serde_json::from_str::<Value>(said.trim()).ok()?;
    let list = v.as_array().cloned().or_else(|| v.get("children").and_then(Value::as_array).cloned())?;
    let mut records = vec![];
    let mut complete = true;
    for c in list {
        let name = c.get("name").and_then(Value::as_str);
        let run = ["run", "id", "run_id"].iter().find_map(|k| c.get(*k).and_then(Value::as_str)).filter(|s| !s.is_empty());
        match (name, run) {
            (Some(name), Some(run)) => records.push((name.to_string(), run.to_string(), ended_message_of_child(&c, run))),
            _ => complete = false,
        }
    }
    Some(ChildrenByName { records, complete })
}

/// Whether a run's end is filed and not yet read by its box.
fn ended_filed(run: &str) -> bool {
    ENDED.lock().unwrap().as_ref().is_some_and(|e| e.entries.contains_key(run))
}

/// A box's end that came before it fetched its payload (mf-pxkb): none of the job ran, so it is
/// marked so (`mf_unfetched` on wicket's JSON, else said in words) for `job_infrastructure` to
/// read; whether a job started is the feed's record of its fetch (`BoxEnd::fetched`).
fn unfetched_end(why: &str) -> String {
    match serde_json::from_str::<Value>(why) {
        Ok(Value::Object(mut o)) => {
            o.insert("mf_unfetched".into(), json!(true));
            Value::Object(o).to_string()
        }
        _ => format!("{why} (its box never fetched its payload)"),
    }
}

/// Whether a box's end says it came before the box fetched its payload (`unfetched_end`, or mf's
/// own words for a box that never did).
fn ended_unfetched(why: &str) -> bool {
    why.contains("never fetched its payload") || serde_json::from_str::<Value>(why).is_ok_and(|v| v.get("mf_unfetched").and_then(Value::as_bool) == Some(true))
}

fn parse_children(said: &str) -> HashMap<String, bool> {
    let mut out = HashMap::new();
    let Ok(v) = serde_json::from_str::<Value>(said.trim()) else {
        // An older wicket (or a person's summary) in lines: "run_...: running", "run_...: ended".
        for line in said.lines() {
            if let Some(i) = line.find("run_") {
                let id: String = line[i..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
                if id.len() > 4 {
                    let rest = line[i + id.len()..].to_ascii_lowercase();
                    out.insert(id, rest.contains("running") && !rest.contains("ended"));
                }
            }
        }
        return out;
    };
    let list = v.as_array().cloned().or_else(|| v.get("children").and_then(Value::as_array).cloned()).unwrap_or_default();
    for c in list {
        let Some(id) = ["run", "id", "run_id"].iter().find_map(|k| c.get(*k).and_then(Value::as_str)).filter(|s| !s.is_empty()) else { continue };
        let state = c.get("state").or_else(|| c.get("status"));
        let running = match state {
            Some(Value::String(s)) => s.eq_ignore_ascii_case("running") || s.eq_ignore_ascii_case("working"),
            Some(Value::Object(o)) => o.get("running").and_then(Value::as_bool).unwrap_or(false),
            _ => false,
        };
        // A record that names its end has ended, whatever its state says (a box can be "running"
        // for a moment after its run ended).
        let ended = ["ended_at", "ended_ms", "exit_status"].iter().any(|k| c.get(*k).is_some_and(|x| !x.is_null()));
        out.insert(id.to_string(), running && !ended);
    }
    out
}

/// Adopts a box a restarted mf found still running (mf-vgm): re-creates its slot in the feed with
/// the secret it already knows, and hands the box to its gateway's ticker, which watches it as it
/// watches a box this process started (mf-8o9.3.3): no thread waits for it. `done` gets its end
/// once its feed slot is closed. `stop`: its run's stop flag, as a box this process started has
/// (mf-mwwx): set, the box's `alive` is answered 410 and it stops, so cancelling its run stops it.
pub(crate) fn adopt_parked(r: &SpawnRunner, feed: &'static Feed, b: &crate::store::SpawnBox, root: &Path, attempt: Option<u32>, stop: Option<Arc<std::sync::atomic::AtomicBool>>, done: BoxDone) {
    let log = match adopt_slot(feed, b, root, stop) {
        Ok(log) => log,
        Err(e) => return done(forget_adopted(feed, b, Err(e)), None),
    };
    let timeout = Duration::from_secs(b.timeout_s.max(0) as u64);
    let limit = timeout + grace(&r.gateway);
    let deadline = adopted_deadline(b.started, limit, chrono::Utc::now().timestamp(), Instant::now());
    let record = BoxRecord {
        job: BoxJob { root: root.to_path_buf(), repo: b.repo.clone(), git_ref: b.git_ref.clone(), sha: b.sha.clone(), run: b.run.max(0) as u64, attempt, job: b.job.clone(), retry_of: b.retry_of.clone() },
        job_box: b.job_box,
        boxdir: std::path::PathBuf::from(&b.dir),
        log: std::path::PathBuf::from(&b.log),
        timeout,
        result: b.result.as_ref().map(std::path::PathBuf::from),
        out: b.out.as_ref().map(std::path::PathBuf::from),
        recorded: Arc::new(Mutex::new(vec![b.secret.clone()])),
    };
    let watch = Watch {
        secret: b.secret.clone(),
        box_secret: b.secret.clone(),
        record: Some(record),
        name: b.name.clone(),
        lost: None,
        queued: None,
        refused: None,
        no_run_by: None,
        deadline_probe: None,
        name_said: None,
        pending: None,
        run: (!b.run_id.is_empty()).then(|| b.run_id.clone()),
        log,
        job_box: true,
        deadline,
        limit,
        // It fetched its payload under the old server: no start timeout is left to it.
        start_by: deadline,
        start_timeout: r.start_timeout,
        start_said: false,
        ended_at: None,
        started: b.fetched,
        spawned: None,
        spawned_unix: b.started,
    };
    // One found already running: its time counts from its recorded start (mf-wi4z).
    if b.job_box && b.fetched && b.started > 0 {
        crate::waiting::job_box(&b.repo, b.run.max(0) as u64, &b.job, feed.node(&b.secret), b.started + b.timeout_s.max(0));
    }
    ticker_for(&r.gateway).watch(Box::new(Adopted { feed, b: b.clone(), watch, done: Some(done) }));
}

/// When an adopted box's time is up (mf-0uzg): `limit` (its timeout and grace) from its recorded
/// start, as if no restart had happened, so a box that hangs across restarts isn't given its whole
/// timeout again by each one. With no start recorded (0), or one in the future (a clock moved
/// back), its time counts from now, as before.
fn adopted_deadline(started: i64, limit: Duration, now_unix: i64, now: Instant) -> Instant {
    let ran = if started > 0 { Duration::from_secs(now_unix.saturating_sub(started).max(0) as u64) } else { Duration::ZERO };
    now + limit.saturating_sub(ran)
}

/// An adopted box's slot in the feed, with the secret it knows, and its log said so.
fn adopt_slot(feed: &Feed, b: &crate::store::SpawnBox, root: &Path, stop: Option<Arc<std::sync::atomic::AtomicBool>>) -> Result<Arc<Mutex<File>>> {
    let log_path = std::path::PathBuf::from(&b.log);
    let f = std::fs::OpenOptions::new().create(true).append(true).open(&log_path).map_err(|e| anyhow::anyhow!("opening {}: {e}", log_path.display()))?;
    let log = Arc::new(Mutex::new(f));
    // One an older mf packed, else the box directory, streamed (mf-fzj1).
    let payload = match b.tarball.clone().map(std::path::PathBuf::from) {
        Some(t) if t.is_file() => Payload::File(t),
        _ => Payload::pack(Path::new(&b.dir)),
    };
    let origin = if b.job_box { crate::config::Root::new(root).repo_path(&b.repo).ok() } else { None };
    // Its log may have been partly streamed before the restart: it is asked what mf has, and
    // starts from zero here so a broken stream sends the whole job log again rather than losing
    // its tail. A little duplication is better than a log with a hole in it.
    feed.roots.lock().unwrap().insert(b.secret.clone(), Arc::new(BoxDb::new(root.to_path_buf())));
    feed.slots.lock().unwrap().insert(b.secret.clone(), Slot { generation: 0, current: None, name_id: name_id(),
        payload: Arc::new(payload),
        log: Arc::clone(&log),
        over: Default::default(),
        exit: None,
        fetched: b.fetched,
        result: b.result.clone().map(|p| upload_slot(std::path::PathBuf::from(p))),
        out: b.out.clone().map(|p| upload_slot(std::path::PathBuf::from(p))),
        // A restart doesn't yet take an adopted GitHub box's reports (mf-64mb).
        progress: None,
        node: b.node.clone(),
        received: Default::default(),
        // Its run's stop flag (mf-mwwx): without it a cancelled run's adopted box ran on.
        stop,
        // An adopted box's git reads (mf-zpy) aren't recorded: a job past its install rarely
        // fetches again, and if it does it is refused, not given more. A job's box keeps its own
        // repo as its checkout's origin (mf-ggmp), as it had before the restart.
        git: origin.map(|o| Arc::new(GitReads { repos_dir: Default::default(), allowed: vec![], origin: Some(o) })),
        origin_fetches: Default::default(),
        // What it asked for wasn't recorded before the restart: its warm reading is unknown.
        warm: Default::default(),
    });
    {
        let mut f = log.lock().unwrap();
        let id = if b.run_id.is_empty() { b.name.as_deref().unwrap_or("(run unknown)") } else { b.run_id.as_str() };
        append_log_best_effort(&mut f, &format!("microforge: adopted its job's box {id} after a restart at {}: it is still running\n", crate::base::now()));
    }
    Ok(log)
}

/// An adopted box is over: its slot goes and its end is said with the node it ran on. CI forgets
/// its record when the verdict is kept or the job is retried.
fn forget_adopted(feed: &Feed, b: &crate::store::SpawnBox, ended: Result<Ended>) -> Result<BoxEnd> {
    let (node, state) = (feed.node(&b.secret), feed.warm(&b.secret));
    let (warm, publishing, start) = (state.verdict(), state.publishing.clone(), state.start_copy());
    feed.close_slot(&b.secret);
    // It fetched its payload under the old server.
    ended.map(|ended| BoxEnd { ended, fetched: true, node, warm, publishing, start })
}

/// The test boxes' stand-in gateway, for the tests of what runs a box (ci.rs, mf-30k).
#[cfg(test)]
pub(crate) use tests::{AwaitReply, BoxPlan, box_gateway, capacity_gateway, crash_next_exit, crash_next_spawn, fail_packing, passing_gateway, restart_gateway, restart_gateway_ending, restart_gateway_message_only, restart_gateway_message_problem, real_end_message, RestartEnd, SpawnGate};

#[cfg(test)]
mod tests;
#[cfg(test)]
mod lost_tests;
