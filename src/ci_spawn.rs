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
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// At most this many CI jobs at once, across every run: [ci] jobs, as
/// it was when the server started. Jobs waiting for a permit are served in order, not as the
/// condvar happens to wake them (mf-h19): main's first, then a merge queue candidate's, then a
/// branch's, each class oldest first, so a freed slot never goes to a branch job while a main or
/// queue job waits, except that a branch job waiting longer than [`BRANCH_AGE`] counts as a queue
/// job's (with its own ticket), so a busy queue can't hold branch jobs back without bound.
struct Permits {
    state: Mutex<PermitState>,
    freed: Condvar,
}

struct PermitState {
    free: usize,
    /// Who waits: (class, ticket, since).
    waiting: Vec<(u8, u64, Instant)>,
    next_ticket: u64,
}

/// How long a branch job waits for a slot before it ranks with the merge queue's (mf-h19).
const BRANCH_AGE: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(600) };
const BRANCH_AGE_POLL: Duration = if cfg!(test) { Duration::from_millis(50) } else { Duration::from_secs(5) };

impl Permits {
    fn new(jobs: usize) -> Permits {
        Permits { state: Mutex::new(PermitState { free: jobs, waiting: vec![], next_ticket: 0 }), freed: Condvar::new() }
    }

    /// Waits for the first place in the order and a free permit, then takes it.
    fn acquire(&self) {
        let mut st = self.state.lock().unwrap();
        let ticket = st.next_ticket;
        st.next_ticket += 1;
        st.waiting.push((job_class(), ticket, Instant::now()));
        // A branch job past BRANCH_AGE ranks as a queue job's: checked again every poll, as no
        // release need come to wake it.
        let first = |st: &PermitState| st.waiting.iter().map(|(c, t, since)| (if *c > 1 && since.elapsed() >= BRANCH_AGE { 1 } else { *c }, *t)).min().map(|(_, t)| t);
        while st.free == 0 || first(&st) != Some(ticket) {
            st = self.freed.wait_timeout(st, BRANCH_AGE_POLL).unwrap().0;
        }
        st.waiting.retain(|(_, t, _)| *t != ticket);
        st.free -= 1;
        HOLDS_PERMIT.set(true);
        // The next in order may be able to go too.
        self.freed.notify_all();
    }

    fn release(&self) {
        self.state.lock().unwrap().free += 1;
        self.freed.notify_all();
    }

    fn take(&self) -> PermitGuard<'_> {
        self.acquire();
        PermitGuard(self)
    }
}

struct PermitGuard<'a>(&'a Permits);

impl Drop for PermitGuard<'_> {
    fn drop(&mut self) {
        HOLDS_PERMIT.set(false);
        self.0.release();
    }
}

/// A branch job's class: after main's (0) and a merge queue candidate's (1).
pub(crate) const CLASS_BRANCH: u8 = 2;

thread_local! {
    /// The class of the job this thread runs (mf-126, mf-h19): main's, a merge-queue candidate's,
    /// or a branch's. Its permit and its boxes' room are served in this order.
    static JOB_CLASS: std::cell::Cell<u8> = const { std::cell::Cell::new(CLASS_BRANCH) };
}

fn job_class() -> u8 {
    JOB_CLASS.get()
}

/// Whether the job this thread runs is main's or a merge-queue candidate's (mf-126).
pub(crate) fn job_priority() -> bool {
    JOB_CLASS.get() < CLASS_BRANCH
}

/// Gives this thread's job its class: 0 main's, 1 a merge-queue candidate's, else a branch's
/// (mf-126, mf-h19). Set before the job takes its permit.
pub(crate) fn set_job_class(class: u8) {
    JOB_CLASS.set(class.min(CLASS_BRANCH));
}

/// The same, as a flag: main's or a merge-queue candidate's, or not (mf-126).
#[cfg(test)]
pub(crate) fn set_job_priority(on: bool) {
    set_job_class(if on { 1 } else { CLASS_BRANCH });
}

thread_local! {
    /// Whether this thread (a job's) holds one of the job permits.
    static HOLDS_PERMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` without this thread's job permit, if it holds one, and takes a permit back after
/// (mf-d9x): for a job that waits on something only another job can finish. A job that held its
/// permit while waiting could leave every permit held by waiters, and the jobs they wait for could
/// never take one back: CI stopped for hours twice on 2026-12-11, jobs waiting on a shared fetch
/// box (mf-3i7) holding all 8 while the fetch box and the head of the room queue waited for one.
pub(crate) fn without_permit<T>(f: impl FnOnce() -> T) -> T {
    if !HOLDS_PERMIT.get() {
        return f();
    }
    without_permit_in(permits(), f)
}

fn without_permit_in<T>(p: &'static Permits, f: impl FnOnce() -> T) -> T {
    if !HOLDS_PERMIT.get() {
        return f();
    }
    /// Takes the permit back however `f` ends, so the job's own guard gives back exactly one.
    struct Retake(&'static Permits);
    impl Drop for Retake {
        fn drop(&mut self) {
            self.0.acquire();
        }
    }
    p.release();
    HOLDS_PERMIT.set(false);
    let _retake = Retake(p);
    f()
}

/// Waits `d` for room for a job's box (mf-c4s) without holding a job permit meanwhile: another job
/// can run in its slot, and this one takes a permit back before it asks again. All 8 permits
/// held by jobs waiting for room for wicket's big test boxes once kept every small job out.
pub fn wait_for_room(d: Duration) {
    without_permit(|| std::thread::sleep(d));
}

static PERMITS: OnceLock<Permits> = OnceLock::new();

fn permits() -> &'static Permits {
    PERMITS.get().expect("spawn_worker sets the job permits before any job runs")
}

pub(crate) fn set_permits(jobs: usize) {
    let _ = PERMITS.set(Permits::new(jobs));
}

pub(crate) fn take_permit() -> impl Drop {
    permits().take()
}

/// One of the job permits, from a pool of one when no worker made the pool (mf-26g's tests).
#[cfg(test)]
pub(crate) fn test_permit() -> impl Drop {
    PERMITS.get_or_init(|| Permits::new(1)).take()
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
    CURRENT_JOB.with(|c| {
        if let Some((repo, run, job)) = c.borrow().clone() {
            let mut v = BOX_STARTED.lock().unwrap();
            if !v.iter().any(|(r, n, j, _)| r == &repo && *n == run && j == &job) {
                v.push((repo, run, job, crate::base::now()));
            }
        }
    });
}

/// Marks this thread's job as `job` of `repo`'s run `run`, for `box_started_now`.
pub(crate) fn set_current_job(repo: &str, run: u64, job: &str) {
    CURRENT_JOB.with(|c| *c.borrow_mut() = Some((repo.into(), run, job.into())));
}

/// Clears this thread's current job once its boxes have ended.
pub(crate) fn clear_current_job() {
    CURRENT_JOB.with(|c| *c.borrow_mut() = None);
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
}

impl GitConfig {
    /// For a job of `repo`: what it may fetch, or None when nothing.
    pub fn for_repo(&self, repo: &str, repos_dir: &std::path::Path) -> Option<GitReads> {
        let allowed = self.reads.get(repo).filter(|v| !v.is_empty())?;
        Some(GitReads { repos_dir: repos_dir.to_path_buf(), allowed: allowed.clone() })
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
}

/// `[ci.spawn.fetch]`. Every field is required.
#[derive(Debug, Clone, PartialEq)]
pub struct Fetch {
    /// The hosts it may reach (GET and HEAD only), e.g. index.crates.io and static.crates.io.
    pub reach: Vec<String>,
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
#[derive(Debug, PartialEq)]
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
for i in $(seq 60); do
  curl -sSf --noproxy '*' -o "$dir/.payload.tar" "$u/payload" 2>/dev/null && break
  sleep 1
done
tar -xf "$dir/.payload.tar" -C "$dir" || { say "no payload from $u"; exit 97; }
rm -f "$dir/.payload.tar"
# A link cut under the job is made again: a wicket update re-executes wicket, and the box's link
# to mf doesn't survive it (2026-12-05: every job in flight then ran to its end, then couldn't
# send its log or status). .mf-feed prints the feed's URL from a fresh connect, for what's sent
# after the job (its log, $MF_OUT, what it publishes, its status).
cat > "$dir/.mf-feed" <<FEED
out=\$(curl -sS --max-time 60 --noproxy '*' -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' --data '$ask' '$gw' 2>/dev/null) || exit 1
a=\$(printf '%s' "\$out" | grep -Eo '[A-Za-z0-9.-]+\.wicket\.internal:[0-9]+|127\.0\.0\.1:[0-9]+' | head -1)
[ -n "\$a" ] && echo "http://\$a/job/$secret"
FEED
relink() { u=$(bash "$dir/.mf-feed" || echo "$u"); export MF_FEED=$u; }
export MF_BOX=$dir MF_FEED=$u
# The job, then the box's memory high-water mark (for sizing profiles), both into the log. The
# log is kept in the box too, and streamed to mf best-effort: if the link breaks (a wicket update,
# mf-5nu), the job carries on and the rest of the log goes after it.
joblog="$dir/.mf-job.log"
# gVisor exposes no cgroup memory peak, so a sampler keeps the highest MemTotal - MemAvailable
# /proc/meminfo shows (every 2 s) as a fallback.
peakf="$dir/.mf-peak"
echo 0 > "$peakf"
# ...and the sum and count of its samples, for the mean a later run of the job reserves (mf-a0a).
meanf="$dir/.mf-mean"
echo "0 0" > "$meanf"
( while sleep 2; do
    m=$(awk '/^MemTotal:/ {t=$2} /^MemAvailable:/ {a=$2} END {if (t && a) print int((t - a) / 1024)}' /proc/meminfo 2>/dev/null)
    [ -n "$m" ] && [ "$m" -gt "$(cat "$peakf")" ] && echo "$m" > "$peakf"
    [ -n "$m" ] && read -r ms mc < "$meanf" && echo "$((ms + m)) $((mc + 1))" > "$meanf"
  done ) &
sampler=$!
# mf stops a job whose run is already decided (mf-b5a: a merge queue run stops at its first
# failure). While the job runs the box asks every 10 s; 410 means stop: the job's own process group
# ends (never anything else of the box's), and mf records the job as stopped, not failed. The
# watchdog ends with the job: one left behind once killed every process of a CI box whose port
# another server took (2026-12-13).
jobpid="$dir/.mf-job.pid"
( while sleep 10 && [ -s "$jobpid" ]; do
    [ "$(curl -s -o /dev/null -w '%{http_code}' --max-time 5 --noproxy '*' "$u/alive" 2>/dev/null)" = 410 ] || continue
    j=$(cat "$jobpid" 2>/dev/null) && [ -n "$j" ] || exit 0
    say "mf stopped this job: its run had already failed"
    kill -TERM -- "-$j" 2>/dev/null; sleep 5; kill -KILL -- "-$j" 2>/dev/null; exit 0
  done ) &
watchdog=$!
{
  setsid bash "$dir/run.sh" &
  echo $! > "$jobpid"
  wait $!
  c=$?
  : > "$jobpid"
  kill "$sampler" "$watchdog" 2>/dev/null
  said=
  for f in /sys/fs/cgroup/memory.peak /sys/fs/cgroup/memory/memory.max_usage_in_bytes; do
    if [ -r "$f" ]; then echo "mf-ci: peak memory $(( $(cat "$f") / 1048576 )) MiB ($f)"; said=1; break; fi
  done
  [ -n "$said" ] || [ "$(cat "$peakf")" = 0 ] || echo "mf-ci: peak memory $(cat "$peakf") MiB (sampled from /proc/meminfo every 2 s)"
  # Always, and last: mf reads only the log's last line of this kind, so a job can't set its own.
  if read -r ms mc < "$meanf" 2>/dev/null && [ "${mc:-0}" -gt 0 ]; then echo "mf-ci: mean memory $((ms / mc)) MiB (over $mc samples)"; else echo "mf-ci: mean memory unknown (no sample)"; fi
  exit "$c"
} 2>&1 | tee "$joblog" | { curl -sS --noproxy '*' -H 'Expect:' -T - "$u/log" >/dev/null || { say "log stream broke; the rest of the log goes after the job"; cat >/dev/null; }; }
code=${PIPESTATUS[0]}
# What mf hasn't got of the log: tried for a while if the link is down.
for i in $(seq 30); do
  have=$(curl -sSf --noproxy '*' "$u/logsize" 2>/dev/null) || { sleep 2; relink; continue; }
  total=$(wc -c < "$joblog")
  [ "$have" -lt "$total" ] || break
  tail -c +"$((have + 1))" "$joblog" | curl -sSf --noproxy '*' -H 'Expect:' -T - "$u/log" >/dev/null || { sleep 2; relink; }
done
rm -f "$joblog" "$peakf" "$meanf"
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

/// The current job, as the feed knows it.
struct Slot {
    /// The job's tarball, streamed from disk: a checkout can be large, and mf's box small.
    payload: Arc<std::path::PathBuf>,
    log: Arc<Mutex<File>>,
    exit: Option<i32>,
    /// Whether its box has asked for its payload yet.
    fetched: bool,
    /// Where a box's `result` upload goes (a fetch box's crates), if it may send one.
    result: Option<Arc<std::path::PathBuf>>,
    /// Where a box's `out` upload (its $MF_OUT, mf-pvx.1) goes, if it may send one.
    out: Option<Arc<std::path::PathBuf>>,
    /// The node its box ran on (mf-30k): spawn's answer, else the box's run_finished; None when
    /// this wicket names neither (an older one).
    node: Option<String>,
    /// How many log bytes the box has sent (`logsize`), so a box whose stream broke sends the rest.
    received: Arc<std::sync::atomic::AtomicU64>,
    /// Its run's stop flag (mf-b5a): set, its box's `alive` is answered 410 and the box stops.
    stop: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// What its box may fetch of this forge's git (mf-zpy).
    git: Option<Arc<GitReads>>,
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
    pub job: String,
}

thread_local! {
    static BOX_JOB: std::cell::RefCell<Option<BoxJob>> = const { std::cell::RefCell::new(None) };
}

/// Runs `f` with a spawned box's record saying whose job it is.
pub fn with_box_job<T>(root: &Path, repo: &str, git_ref: &str, sha: &str, run: u64, job: &str, f: impl FnOnce() -> T) -> T {
    BOX_JOB.with(|c| *c.borrow_mut() = Some(BoxJob { root: root.to_path_buf(), repo: repo.into(), git_ref: git_ref.into(), sha: sha.into(), run, job: job.into() }));
    let out = f();
    BOX_JOB.with(|c| *c.borrow_mut() = None);
    out
}

/// A spawned box, as `run_bounded` records it.
struct BoxRecord {
    job: BoxJob,
    job_box: bool,
    boxdir: std::path::PathBuf,
    log: std::path::PathBuf,
    timeout: Duration,
    result: Option<std::path::PathBuf>,
    out: Option<std::path::PathBuf>,
}

impl BoxRecord {
    fn spawned(&self, secret: &str, run_id: &str) {
        let Ok(c) = crate::store::open(&self.job.root) else { return };
        let b = crate::store::SpawnBox {
            secret: secret.into(),
            worker: me().to_string(),
            run_id: run_id.into(),
            repo: self.job.repo.clone(),
            git_ref: self.job.git_ref.clone(),
            sha: self.job.sha.clone(),
            run: self.job.run as i64,
            job: self.job.job.clone(),
            log: self.log.display().to_string(),
            timeout_s: self.timeout.as_secs() as i64,
            started: chrono::Utc::now().timestamp(),
            dir: self.boxdir.display().to_string(),
            tarball: Some(self.boxdir.with_extension("tar").display().to_string()),
            result: self.result.as_ref().map(|p| p.display().to_string()),
            out: self.out.as_ref().map(|p| p.display().to_string()),
            job_box: self.job_box,
        };
        if let Err(e) = crate::store::spawn_box_add(&c, &b) {
            eprintln!("mf ci: recording the box of run {} {}: {e:#}", b.run, b.job);
        }
    }

    fn ended(&self, secret: &str) {
        if let Ok(c) = crate::store::open(&self.job.root)
            && let Err(e) = crate::store::spawn_box_remove(&c, secret) {
                eprintln!("mf ci: forgetting the box of run {} {}: {e:#}", self.job.run, self.job.job);
            }
    }
}

/// The job feed: every job running now, by its secret (mf runs several at once).
pub struct Feed {
    pub port: u16,
    slots: Arc<Mutex<HashMap<String, Slot>>>,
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
        let slots: Arc<Mutex<HashMap<String, Slot>>> = Arc::new(Mutex::new(HashMap::new()));
        let s = slots.clone();
        // A job's log can go quiet for a long while (a long build): its stream may stall that
        // long, where mf's own API allows minutes.
        let t = crate::http::Timeouts { header: Duration::from_secs(30), io: Duration::from_secs(3600), max_conns: 256 };
        let server = crate::http::serve(&format!("0.0.0.0:{port}"), None, t, Arc::new(move |req| serve(&s, req))).map_err(|e| anyhow::anyhow!("job feed on port {port}: {e:#}"))?;
        let port = server.addr.port();
        Ok(Feed { port, slots, offered: std::sync::atomic::AtomicBool::new(false) })
    }

    /// The process's feed, started on first use.
    pub fn shared(port: u16) -> Result<&'static Feed> {
        static FEED: OnceLock<std::result::Result<Feed, String>> = OnceLock::new();
        let f = FEED.get_or_init(|| Feed::start(port).map_err(|e| format!("{e:#}")));
        match f {
            Ok(f) if f.port == port || port == 0 => Ok(f),
            Ok(f) => bail!("the job feed is on port {}, not {port}: restart mf after changing feed_port", f.port),
            Err(e) => bail!("{e}"),
        }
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
            Slot {
                payload: Arc::new(tarball.unwrap_or_default()),
                log: Arc::new(Mutex::new(log)),
                exit: None,
                fetched: false,
                result: result.map(Arc::new),
                out: out.map(Arc::new),
                node: None,
                received: Default::default(),
                stop: Some(stop),
                git: None,
            },
        );
        // Only a test outlives the slot in seconds; a real box has survive_parent's hour.
        let ttl = if cfg!(test) { Duration::from_secs(2) } else { Duration::from_secs(3600) };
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

    /// A test's stand-in for a restart dropping this process's in-memory feed: its port stays (a
    /// restarted mf listens on the same one), but the slot goes.
    #[cfg(test)]
    pub(crate) fn drop_slot(&self, secret: &str) {
        self.slots.lock().unwrap().remove(secret);
    }
}

fn find<'a>(slots: &'a HashMap<String, Slot>, secret: &str) -> Option<&'a Slot> {
    // Compared in constant time, each against the one asked for.
    slots.iter().find(|(k, _)| same(k, secret)).map(|(_, v)| v)
}

/// Notes that a job's box has asked for its payload.
fn mark_fetched(slots: &Mutex<HashMap<String, Slot>>, secret: &str) {
    let mut g = slots.lock().unwrap();
    let key = g.keys().find(|k| same(k, secret)).cloned();
    if let Some(s) = key.and_then(|k| g.get_mut(&k)) {
        s.fetched = true;
    }
}

/// Git's fetch of one of this forge's repos for a box (mf-zpy): only the repos its job may read,
/// and only a fetch (`info/refs` for git-upload-pack, and git-upload-pack), through `git
/// http-backend` with receive-pack off. Anything else is refused.
fn serve_git(git: Option<&GitReads>, repo: &str, rest: &str, query: &str, mut req: crate::http::Request) {
    use std::io::{BufRead, Read as _};
    let refuse = |req: crate::http::Request, code: u16, why: &str| {
        let _ = req.respond(crate::http::Response::from_string(format!("{why}\n")).with_status_code(code));
    };
    let Some(git) = git else {
        return refuse(req, 403, "this job may fetch none of this forge's repos ([ci.spawn.git_reads])");
    };
    let Some(name) = repo.strip_suffix(".git") else {
        return refuse(req, 404, "git URLs look like git/<repo>.git");
    };
    if !git.allowed.iter().any(|a| a == name) {
        return refuse(req, 403, &format!("this job may not fetch {name} ([ci.spawn.git_reads])"));
    }
    let post = *req.method() == crate::http::Method::Post;
    let fetch = (!post && rest == "info/refs" && query.split('&').any(|q| q == "service=git-upload-pack")) || (post && rest == "git-upload-pack");
    if !fetch {
        return refuse(req, 403, "read-only: git fetch only");
    }
    if !git.repos_dir.join(repo).is_dir() {
        return refuse(req, 404, "no such repo");
    }
    // A fetch's request is its wants and haves: small. Read whole, under a cap.
    const MAX: u64 = 64 << 20;
    let mut body = Vec::new();
    if req.as_reader().take(MAX + 1).read_to_end(&mut body).is_err() || body.len() as u64 > MAX {
        return refuse(req, 400, "the request body was cut off or too large");
    }
    let hdr = |n: &str| req.header(n).map(str::to_string);
    let mut cmd = std::process::Command::new("git");
    cmd.arg("http-backend")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GIT_PROJECT_ROOT", &git.repos_dir)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("PATH_INFO", format!("/{repo}/{rest}"))
        .env("QUERY_STRING", query)
        .env("REQUEST_METHOD", req.method().as_str())
        .env("CONTENT_LENGTH", body.len().to_string())
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "http.receivepack")
        .env("GIT_CONFIG_VALUE_0", "false");
    if let Some(v) = hdr("Content-Type") {
        cmd.env("CONTENT_TYPE", v);
    }
    if let Some(v) = hdr("Content-Encoding") {
        cmd.env("HTTP_CONTENT_ENCODING", v);
    }
    if let Some(v) = hdr("Git-Protocol") {
        cmd.env("GIT_PROTOCOL", v);
    }
    let mut child = match cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn() {
        Ok(c) => c,
        Err(e) => return refuse(req, 500, &format!("git http-backend: {e}")),
    };
    let mut stdin = child.stdin.take().unwrap();
    std::thread::spawn(move || {
        let _ = stdin.write_all(&body);
    });
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    // CGI: headers, a blank line, then the body.
    let (mut code, mut headers) = (200u16, vec![]);
    loop {
        let mut line = String::new();
        if out.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("Status") {
                code = v.split_whitespace().next().and_then(|c| c.parse().ok()).unwrap_or(500);
            } else {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
    }
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    let _ = req.respond(crate::http::Response::new(code, headers, Box::new(out), None));
}

fn serve(slots: &Mutex<HashMap<String, Slot>>, mut req: crate::http::Request) {
    let url = req.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let not_found = || crate::http::Response::from_string("not found\n").with_status_code(404);
    // This forge's git, read-only (mf-zpy): /job/<secret>/git/<repo>.git/...
    if let ["job", secret, "git", repo, rest @ ..] = parts.as_slice() {
        let git = find(&slots.lock().unwrap(), secret).map(|s| s.git.clone());
        match git {
            None => {
                let _ = req.respond(not_found());
            }
            Some(git) => serve_git(git.as_deref(), repo, &rest.join("/"), query, req),
        }
        return;
    }
    let (secret, what) = match parts.as_slice() {
        ["job", s, w] => (s.to_string(), w.to_string()),
        _ => {
            let _ = req.respond(not_found());
            return;
        }
    };
    let found = {
        let g = slots.lock().unwrap();
        find(&g, &secret).map(|s| (s.payload.clone(), s.log.clone(), s.result.clone(), s.received.clone(), s.out.clone(), s.stop.clone()))
    };
    let Some((payload, log, result, received, out, stop)) = found else {
        let _ = req.respond(not_found());
        return;
    };
    if what == "payload" {
        mark_fetched(slots, &secret);
    }
    match what.as_str() {
        "payload" => match File::open(payload.as_path()) {
            Ok(f) => {
                let _ = req.respond(crate::http::Response::from_file(f));
            }
            Err(_) => {
                let _ = req.respond(not_found());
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
                        let _ = f.write_all(&buf[..n]);
                        let _ = f.flush();
                        received.fetch_add(n as u64, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }
            let _ = req.respond(crate::http::Response::from_string("ok\n"));
        }
        // How much of its log the box has sent: after a broken stream it sends the rest.
        // Whether its run still wants it (mf-b5a): 410 once a merge queue run has failed.
        "alive" => {
            let stopped = stop.is_some_and(|s| s.load(std::sync::atomic::Ordering::SeqCst));
            let _ = req.respond(if stopped { crate::http::Response::from_string("its run is decided\n").with_status_code(410) } else { crate::http::Response::from_string("ok\n") });
        }
        "logsize" => {
            let _ = req.respond(crate::http::Response::from_string(received.load(std::sync::atomic::Ordering::SeqCst).to_string()));
        }
        // A job's $MF_OUT, as a tarball (mf-pvx.1). Past the cap (with room for tar's headers)
        // none of it is kept, and a `.toobig` beside it says so.
        "out" => {
            let Some(dest) = out else {
                let _ = req.respond(not_found());
                return;
            };
            let cap = OUT_MAX_BYTES + OUT_MAX_FILES as u64 * 1024 + (1 << 20);
            let part = dest.with_extension("part");
            let ok = File::create(&part).and_then(|mut f| std::io::copy(&mut std::io::Read::take(req.as_reader(), cap + 1), &mut f));
            let resp = match ok {
                Ok(n) if n > cap => {
                    let _ = std::fs::remove_file(&part);
                    let _ = File::create(dest.with_extension("toobig"));
                    crate::http::Response::from_string("too big\n").with_status_code(413)
                }
                Ok(_) => match std::fs::rename(&part, dest.as_path()) {
                    Ok(()) => crate::http::Response::from_string("ok\n"),
                    Err(e) => crate::http::Response::from_string(format!("{e}\n")).with_status_code(500),
                },
                Err(e) => crate::http::Response::from_string(format!("{e}\n")).with_status_code(500),
            };
            let _ = req.respond(resp);
        }
        "result" => {
            let Some(dest) = result else {
                let _ = req.respond(not_found());
                return;
            };
            let part = dest.with_extension("part");
            let ok = File::create(&part).and_then(|mut f| std::io::copy(req.as_reader(), &mut f)).and_then(|_| std::fs::rename(&part, dest.as_path()));
            let _ = req.respond(match ok {
                Ok(()) => crate::http::Response::from_string("ok\n"),
                Err(e) => crate::http::Response::from_string(format!("{e}\n")).with_status_code(500),
            });
        }
        "exit" => {
            let mut body = String::new();
            let _ = std::io::Read::read_to_string(req.as_reader(), &mut body);
            let code = body.trim().parse::<i32>().ok();
            let mut g = slots.lock().unwrap();
            let key = g.keys().find(|k| same(k, &secret)).cloned();
            if let Some(s) = key.and_then(|k| g.get_mut(&k)) {
                s.exit = s.exit.or(code);
            }
            let _ = req.respond(crate::http::Response::from_string("ok\n"));
        }
        _ => {
            let _ = req.respond(not_found());
        }
    }
}

/// One tools/call on the gateway: the text of its answer, or an error with it.
pub fn call(gateway: &str, tool: &str, args: Value, timeout: Duration) -> Result<String> {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": tool, "arguments": args } });
    let agent = ureq::AgentBuilder::new().timeout(timeout).try_proxy_from_env(false).build();
    let resp = agent
        .post(gateway)
        .set("content-type", "application/json")
        .set("accept", "application/json, text/event-stream")
        .send_string(&body.to_string());
    let text = match resp {
        Ok(r) => r.into_string()?,
        Err(ureq::Error::Status(code, r)) => bail!("gateway {tool}: HTTP {code}: {}", r.into_string().unwrap_or_default()),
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
    let r = &v["result"];
    let said: String = r["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n");
    if r["isError"].as_bool() == Some(true) {
        bail!("gateway {tool}: {said}");
    }
    Ok(said)
}

/// Children's ends, by every run id their message names, until their job reads them.
static ENDED: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

fn run_ids(s: &str) -> Vec<String> {
    let mut out = vec![];
    let mut rest = s;
    while let Some(i) = rest.find("run_") {
        let id: String = rest[i..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        rest = &rest[i + id.len().max(4)..];
        if id.len() > 4 {
            out.push(id);
        }
    }
    out
}

fn file_ended(m: &str) {
    let mut g = ENDED.lock().unwrap();
    let map = g.get_or_insert_with(HashMap::new);
    for id in run_ids(m) {
        // Whole: wicket's run_finished is JSON, and its cause (e.g. "no room on this node") can
        // come after the first few hundred characters. The log trims it.
        map.insert(id, m.to_string());
    }
}

fn ended_message(run: &str) -> Option<String> {
    ENDED.lock().unwrap().as_mut().and_then(|m| m.remove(run))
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
    end_str(&serde_json::from_str(m).ok()?, "node")
}

/// A box's end in a few words for the job log: the status, cause and note wicket gave, rather
/// than the start of its message (whose sender's record fills the first few hundred characters).
fn end_words(why: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(why) else { return why.chars().take(300).collect() };
    let parts: Vec<String> = ["status", "cause", "note", "exit_status"].iter().filter_map(|k| end_str(&v, k).map(|x| format!("{k} {x}"))).collect();
    if parts.is_empty() { why.chars().take(300).collect() } else { parts.join(", ") }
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
    pub reach: &'a [String],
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
}

/// A child box's limits: its memory and cpus as the hard caps, and what its node reserves for it
/// (mf-a0a): its job's recent mean memory where mf has one, else its limit.
fn child_limits(child: &Child, box_timeout: Duration) -> Value {
    let mut l = json!({ "memory": child.memory, "cpus": child.cpus, "timeout": format!("{}s", box_timeout.as_secs()) });
    if let Some(mb) = child.memory_reserve {
        l["memory_reserve"] = json!(format!("{mb}m"));
    }
    l
}

/// How a box ended, and the node it ran on (spawn's answer, else its run_finished; None with an
/// older wicket that names neither).
#[derive(Debug)]
pub struct BoxEnd {
    pub ended: Ended,
    pub node: Option<String>,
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
fn run_bounded(r: &SpawnRunner, feed: &Feed, child: &Child, boxdir: &Path, log: &Path, timeout: Duration, result: Option<&Path>, mf_out: Option<&Path>, room_wait: Duration) -> Result<BoxEnd> {
    // Beside the box directory, not in it, so the tarball doesn't pack itself.
    let tarball = boxdir.with_extension("tar");
    pack(boxdir, &tarball)?;
    let log_path = log.to_path_buf();
    let f = std::fs::OpenOptions::new().create(true).append(true).open(log).map_err(|e| setup_failed(format!("opening {}: {e}", log.display())))?;
    let log = Arc::new(Mutex::new(f));
    let secret = secret();
    feed.slots.lock().unwrap().insert(secret.clone(), Slot { payload: Arc::new(tarball.clone()), log: log.clone(), exit: None, fetched: false, result: result.map(|p| Arc::new(p.to_path_buf())), out: mf_out.map(|p| Arc::new(p.to_path_buf())), node: None, received: Default::default(), git: child.git.map(|g| Arc::new(g.clone())), stop: if child.job_box { run_stop() } else { None } });
    // What a restart needs to adopt it (mf-vgm): only a box a job's own thread started is recorded.
    let record = BOX_JOB.with(|c| c.borrow().clone()).map(|job| BoxRecord {
        job,
        job_box: child.job_box,
        boxdir: boxdir.to_path_buf(),
        log: log_path.to_path_buf(),
        timeout,
        result: result.map(|p| p.to_path_buf()),
        out: mf_out.map(|p| p.to_path_buf()),
    });
    let ended = run_child(r, feed, child, &secret, &log, timeout, room_wait, record.as_ref());
    if let Some(rec) = &record {
        rec.ended(&secret);
    }
    let node = feed.node(&secret);
    feed.slots.lock().unwrap().remove(&secret);
    std::fs::remove_file(&tarball).ok();
    ended.map(|ended| BoxEnd { ended, node })
}

/// Packs a box directory as its box's payload: the checkout, the job's script and the prelude.
/// A failure here is mf's own setup, not the job's (mf-cgr: a sibling linking a fetched archive
/// while tar read it made "file changed as we read it" fail every wicket job one night).
fn pack(boxdir: &Path, tarball: &Path) -> Result<()> {
    // No test can make tar say "file changed as we read it" on purpose; this stands in for it.
    #[cfg(test)]
    if let Some(why) = tests::pack_refused(boxdir) {
        return Err(setup_failed(format!("packing the job: {why}")));
    }
    let out = Command::new("tar").arg("-C").arg(boxdir).arg("-cf").arg(tarball).arg(".").output().map_err(|e| setup_failed(format!("packing the job: {e}")))?;
    if !out.status.success() {
        return Err(setup_failed(format!("packing the job: {}", String::from_utf8_lossy(&out.stderr))));
    }
    Ok(())
}

/// Runs a box, and a box that ends for an infrastructure reason (not the job's own) once more,
/// with the node it failed on avoided (mf-30k). `infra` says why an end is the infrastructure's
/// (None: the job's own). Both ends are counted against the node they ran on, and the job's log
/// says "retried on <node>: <why>", or "retried: <why>" when its wicket names no node. A second
/// infrastructure failure is reported as any box's is. mf's own setup failing before the box starts
/// gets the same one retry, saying "retried: mf's own setup failed: <why>" (mf-cgr).
#[allow(clippy::too_many_arguments)]
pub fn run_retrying<F>(r: &SpawnRunner, feed: &Feed, child: &Child, boxdir: &Path, log: &Path, timeout: Duration, result: Option<&Path>, mf_out: Option<&Path>, root: &Path, infra: F) -> Result<BoxEnd>
where
    F: Fn(&Ended, &str) -> Option<String>,
{
    let mut avoid = crate::ci_nodes::avoid(root, None).unwrap_or_default();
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
                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
                    let _ = std::io::Write::write_all(&mut f, line.as_bytes());
                }
            }
            Err(e) => return Err(e),
        }
    };
    let Some(why) = infra(&first.ended, &log_since(log, from)) else { return Ok(first) };
    let node = first.node.clone();
    record_failure(root, node.as_deref(), &why);
    // Its one retry went on mf's setup: this retried box's end is the job's result, as a second
    // infrastructure failure is.
    if retried_setup {
        return Ok(first);
    }
    let line = match &node {
        Some(n) => format!("microforge: retried on {n}: {why}\n"),
        None => format!("microforge: retried: {why}\n"),
    };
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(log) {
        let _ = std::io::Write::write_all(&mut f, line.as_bytes());
    }
    // The failed node too, and any node that became suspect since the first spawn.
    if let Some(n) = &node
        && !avoid.contains(n) {
            avoid.push(n.clone());
        }
    for n in crate::ci_nodes::avoid(root, None).unwrap_or_default() {
        if !avoid.contains(&n) {
            avoid.push(n);
        }
    }
    // What the failed box sent is not the retried box's: an out or publish tar from the box that
    // ended, or its "too big" mark, would otherwise be read as the box that ran now.
    for p in [result, mf_out].into_iter().flatten() {
        std::fs::remove_file(p).ok();
        std::fs::remove_file(p.with_extension("toobig")).ok();
    }
    let asked = Nodes { avoid: &avoid, prefer: child.nodes.prefer, only: child.nodes.only };
    let from = log_len(log);
    let second = run(r, feed, &Child { nodes: asked, ..*child }, boxdir, log, timeout, result, mf_out)?;
    if let Some(why) = infra(&second.ended, &log_since(log, from)) {
        record_failure(root, second.node.as_deref(), &why);
    }
    Ok(second)
}

fn log_len(log: &Path) -> u64 {
    std::fs::metadata(log).map(|m| m.len()).unwrap_or(0)
}

/// What one attempt wrote to the job's log: the log is shared with the job's notices and an
/// earlier attempt, whose network errors are not this box's.
fn log_since(log: &Path, from: u64) -> String {
    use std::io::{Read, Seek};
    let mut s = Vec::new();
    if let Ok(mut f) = std::fs::File::open(log) {
        let _ = f.seek(std::io::SeekFrom::Start(from)).and_then(|_| f.read_to_end(&mut s));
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

/// Why a job box's end is the infrastructure's failure, not the job's own; None when the job
/// failed as itself (a real exit code, or its own timeout).
pub fn job_infrastructure(e: &Ended) -> Option<String> {
    match e {
        // mf's own bootstrap's code: the box never reached the job feed or got its job, so none
        // of the job ran (mf-lac).
        Ended::Exited(97) => Some("its box couldn't reach mf's job feed or fetch its job (exit 97)".into()),
        Ended::Box(why) if why.contains("never fetched its payload") => Some("its box never fetched its payload".into()),
        Ended::Box(why) if jobs_own_end(why) => None,
        Ended::Box(why) => Some(format!("its box ended without a status: {}", end_words(why))),
        _ => None,
    }
}

/// Whether wicket's word on a box's end (its run_finished) says the job ended it: its own
/// memory (an OOM kill) or its own time (wicket's "timeout" status). Running it elsewhere would
/// end the same way, and the node did nothing wrong, so it is neither retried nor scored.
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
        let n: f64 = it.next()?.parse().ok()?;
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
    let avoid = crate::ci_nodes::avoid(root, Some(node)).unwrap_or_default();
    let child = Child { name: "mf-ci-canary", image, memory, cpus, reach: &[], job_box: true, nodes: Nodes { avoid: &avoid, prefer: &[], only: &only }, git: None, memory_reserve: None };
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
}

/// How long mf waits before asking again for a box its node had no room for.
pub const NO_ROOM_RETRY: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(30) };

/// While a job waits for room, its reason is said again this often even though the refusal hasn't
/// changed (mf-7n5: a 2 h wait otherwise read as one line and no news).
const NO_ROOM_DETAIL_EVERY: Duration = if cfg!(test) { Duration::from_secs(10) } else { Duration::from_secs(600) };

/// wicket's subset rule: a child's memory_reserve may not be less than its parent zone's
/// (mf-a0a: a wrong or rolled-back zone reserve refused every job box before it started).
fn memory_reserve_refused(s: &str) -> bool {
    s.contains("memory_reserve") && s.contains("less than this zone's")
}

/// Whether a box was refused for something that frees up: room on its node, one of this box's
/// child slots (`max_children`; a child that ends gives its slot back), or its image reaching
/// its node.
fn no_room(s: &str) -> bool {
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

/// Jobs waiting for room, per box size, in the order they started waiting (mf-c4s): only the
/// oldest of a size asks for room, so a later job of the same size can't take the room an earlier
/// one waits for (each asking every 30 s on its own let wicket's merge-queue head be overtaken
/// for hours). Sizes don't hold each other up: a small job still starts while a big one waits.
static ROOM_QUEUE: Mutex<Vec<(String, u64, bool, Instant)>> = Mutex::new(Vec::new());

/// How long a waiting main or merge-queue job holds branch jobs back (mf-126). Past it, branch jobs
/// ask again: a queue job no node can take (2026-12-13: wicket's 7 GB test box with n2 down) held
/// every branch job of every size for as long as it waited.
const PRIORITY_HOLD: Duration = if cfg!(test) { Duration::from_secs(2) } else { Duration::from_secs(600) };
static ROOM_TICKET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A place in [`ROOM_QUEUE`], given up when dropped. `priority`: a job of main or of a merge-queue
/// candidate (mf-126), which no branch job overtakes for room.
struct RoomTicket {
    size: String,
    n: u64,
}

impl RoomTicket {
    fn new(child: &Child) -> RoomTicket {
        let size = format!("{}/{}", child.memory, child.cpus);
        let n = ROOM_TICKET.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ROOM_QUEUE.lock().unwrap().push((size.clone(), n, job_priority(), Instant::now()));
        RoomTicket { size, n }
    }

    /// Whether a job of this child's size waits for room now.
    fn anyone_waiting(child: &Child) -> bool {
        let size = format!("{}/{}", child.memory, child.cpus);
        ROOM_QUEUE.lock().unwrap().iter().any(|(s, ..)| *s == size)
    }

    /// Whether no older job of the same size is waiting. A job of main or a merge-queue candidate
    /// doesn't wait behind an older branch job: that one waits for it (mf-126), and each waiting on
    /// the other started no box at all for 50 min on 2026-12-12.
    fn first(&self) -> bool {
        let q = ROOM_QUEUE.lock().unwrap();
        let mine = q.iter().find(|(_, n, ..)| *n == self.n).is_some_and(|(_, _, p, _)| *p);
        !q.iter().any(|(s, n, p, _)| *s == self.size && *n < self.n && (*p || !mine))
    }

    /// Whether a job of main or a merge-queue candidate, of any size, has waited for room for less
    /// than PRIORITY_HOLD (mf-126): it holds branch jobs back that long, no longer.
    fn priority_waiting() -> bool {
        ROOM_QUEUE.lock().unwrap().iter().any(|(_, _, p, since)| *p && since.elapsed() < PRIORITY_HOLD)
    }
}

impl Drop for RoomTicket {
    fn drop(&mut self) {
        ROOM_QUEUE.lock().unwrap().retain(|(_, n, ..)| *n != self.n);
    }
}

/// How often a job waiting behind an older one of its size checks whether it's first.
const ROOM_TURN_POLL: Duration = if cfg!(test) { Duration::from_millis(50) } else { Duration::from_secs(1) };

/// How long a job may wait for room for its box (mf-1t0): past it, the job ends as not run (an
/// error, rerun with `mf ci run`), never as a test failure. Long, so in practice it waits.
pub const ROOM_WAIT_MAX: Duration = if cfg!(test) { Duration::from_secs(10) } else { Duration::from_secs(12 * 3600) };

#[allow(clippy::too_many_arguments)]
fn run_child(r: &SpawnRunner, feed: &Feed, child: &Child, secret: &str, log: &Mutex<File>, timeout: Duration, room_wait: Duration, record: Option<&BoxRecord>) -> Result<Ended> {
    let since = Instant::now();
    // A spawn refused for its memory_reserve clears it here, so the retry and any later room
    // retry carry none, and the refusal is logged once (mf-a0a).
    let mut child = *child;
    let not_run = |why: &str| anyhow::anyhow!("not run: no node had room for its box in {} min ({why}); mf ci run asks again", since.elapsed().as_secs() / 60);
    let kind = if child.job_box { "job" } else { "fetch" };
    // Others of its size already waiting: it queues behind them before asking at all.
    let mut waiting: Option<RoomTicket> = RoomTicket::anyone_waiting(&child).then(|| RoomTicket::new(&child));
    // The job log says when it began waiting for room, so a long wait reads as one (mf-og6).
    {
        let mut f = log.lock().unwrap();
        let _ = writeln!(f, "microforge: {kind} box waiting for room since {}", crate::base::now());
    }
    let priority = job_priority();
    // The last refusal said, and when: say it again only when it changes or ten minutes pass.
    let mut no_room_said: Option<(String, Instant)> = None;
    loop {
        // Its run already failed (a merge queue run, mf-b5a): it doesn't ask for a box at all. A
        // fetch box is never stopped with its run: other runs' jobs share it (mf-3i7), and would end
        // with the stopped run's end. Its job stops when the fetch is done and asks for its own box.
        if child.job_box && run_stopped() {
            return Err(anyhow::anyhow!("{STOPPED}"));
        }
        // A job of main or a merge-queue candidate waits for room (mf-126): a branch job doesn't ask
        // meanwhile, so the room that frees goes to it. Sizes otherwise don't hold each other up, and
        // on 2026-12-12 wicket main's 4-CPU build (the n2 fix's deploy waited on it) waited 40 min
        // while smaller branch jobs took each freed slot.
        if !priority && RoomTicket::priority_waiting() {
            if since.elapsed() >= room_wait {
                return Err(not_run("it waited for main's and the merge queue's jobs to get room"));
            }
            wait_for_room(ROOM_TURN_POLL);
            continue;
        }
        // Behind an older job of the same size: wait for it to get its room (or give up) first.
        if let Some(t) = &waiting
            && !t.first() {
                if since.elapsed() >= room_wait {
                    return Err(not_run("it waited behind older jobs of its size"));
                }
                wait_for_room(ROOM_TURN_POLL);
                continue;
            }
        // The job's time starts with its box (mf-1t0): waiting for room took none of it. Waits of an
        // hour and more for wicket's test boxes used to end those jobs as failures, no test run.
        let deadline = Instant::now() + timeout + GRACE;
        match try_child(r, feed, &mut child, secret, log, timeout, deadline, &mut waiting, record, since)? {
            Try::Ended(e) => return Ok(e),
            Try::NoRoom(why) => {
                if since.elapsed() + NO_ROOM_RETRY >= room_wait {
                    return Err(not_run(&why.chars().take(300).collect::<String>()));
                }
                if waiting.is_none() {
                    waiting = Some(RoomTicket::new(&child));
                }
                // One line for the phase, not one per 30 s attempt (mf-7n5), but with the reason
                // visible: the refusal's own text, again when it changes or every ten minutes.
                let detail: String = why.chars().take(300).collect();
                let say = no_room_said.as_ref().is_none_or(|(last, at)| last != &detail || at.elapsed() >= NO_ROOM_DETAIL_EVERY);
                if say {
                    let mut f = log.lock().unwrap();
                    let _ = writeln!(f, "microforge: no room on the node for the job's box yet; asking again every {}s until one has room; its timeout starts with its box ({detail})", NO_ROOM_RETRY.as_secs());
                    no_room_said = Some((detail, Instant::now()));
                }
                wait_for_room(NO_ROOM_RETRY);
            }
        }
    }
}

/// How long wicket keeps a CI child's run files once it ends.
const CHILD_FILES_RETENTION: &str = "1h";

/// `waiting`: the job's place in the room queue, given up once its box has fetched its job: the
/// room is its then, and the next job of its size may ask (held to the job's end, it let one job
/// of a size run at a time, 2026-12-05).
#[allow(clippy::too_many_arguments)]
fn try_child(r: &SpawnRunner, feed: &Feed, child: &mut Child, secret: &str, log: &Mutex<File>, timeout: Duration, deadline: Instant, waiting: &mut Option<RoomTicket>, record: Option<&BoxRecord>, room_since: Instant) -> Result<Try> {
    let kind = if child.job_box { "job" } else { "fetch" };
    let box_timeout = timeout + Duration::from_secs(60);
    let mut args = json!({
        "name": child.name,
        "kind": "program",
        "command": ["bash", "-c", BOOT, "mf-ci", r.gateway, feed.port.to_string(), secret, "/workspace"],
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
    if !child.reach.is_empty() {
        args["zone"]["reach"] = child.reach.iter().map(|h| json!({ "host": h, "methods": ["GET", "HEAD"] })).collect();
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
    let said = loop {
        match call(&r.gateway, "spawn", args.clone(), Duration::from_secs(60)) {
            Ok(s) => break s,
            // A wrong or rolled-back zone reserve must never fail CI (mf-a0a): say so once in the
            // job log, and ask again with no memory_reserve. A second refusal is reported as any.
            Err(e) if child.job_box && child.memory_reserve.is_some() && memory_reserve_refused(&format!("{e:#}")) => {
                let detail: String = format!("{e:#}").replace('\n', " ").chars().take(300).collect();
                let mut f = log.lock().unwrap();
                let _ = writeln!(f, "microforge: wicket refused its job box's memory_reserve ({detail}); asking again once without a reserve");
                child.memory_reserve = None;
                args["zone"]["limits"] = child_limits(child, box_timeout);
            }
            Err(e) if no_room(&format!("{e:#}")) => return Ok(Try::NoRoom(format!("{e:#}"))),
            Err(e) => return Err(e).context("starting the job's box"),
        }
    };
    let run = first_run_id(&said);
    if let (Some(rec), Some(id)) = (record, run.as_deref()) {
        rec.spawned(secret, id);
        #[cfg(test)]
        if tests::crash_after_spawn(&rec.job.sha) {
            panic!("test: the server stops after its box's spawn");
        }
    }
    // The node it ran on: spawn's answer names it, or its run_finished does later (mf-30k).
    feed.set_node(secret, node_of_answer(&said));
    {
        let mut f = log.lock().unwrap();
        let on = feed.node(secret).map(|n| format!(" on node {n}")).unwrap_or_default();
        let _ = writeln!(f, "microforge: got room for its {kind} box at {} after waiting {}s: {kind} box {}{on}", crate::base::now(), room_since.elapsed().as_secs(), run.as_deref().unwrap_or("(no run id in the answer)"));
    }
    let start_by = Instant::now() + r.start_timeout;
    let mut ended_at: Option<(Instant, String)> = None;
    let mut started = false;
    loop {
        if waiting.is_some() && feed.fetched(secret) {
            *waiting = None;
        }
        // Its box has its job: it runs from here (waiting for room ends), as the queue page shows.
        // A fetch box's fetch is still waiting for the job, not the job running (mf-og6).
        if feed.fetched(secret) && !started {
            started = true;
            {
                let mut f = log.lock().unwrap();
                let _ = writeln!(f, "microforge: {kind} box fetched its payload at {}: it runs from here", crate::base::now());
            }
            if child.job_box {
                box_started_now();
            }
        }
        if let Some(c) = feed.exit(secret) {
            return Ok(Try::Ended(Ended::Exited(c)));
        }
        if let Some((at, why)) = &ended_at {
            if !feed.fetched(secret) && no_room(why) {
                return Ok(Try::NoRoom(why.clone()));
            }
            // Its status may still be on its way after the box's end is known.
            if at.elapsed() > Duration::from_secs(5) {
                return Ok(Try::Ended(Ended::Box(why.clone())));
            }
        }
        if Instant::now() >= deadline {
            return Ok(Try::Ended(Ended::TimedOut));
        }
        if ended_at.is_none() && !feed.fetched(secret) && Instant::now() >= start_by {
            return Ok(Try::Ended(Ended::Box(format!(
                "its box ({}) never fetched its payload within {}s of starting: it didn't start, or can't reach the job feed",
                run.as_deref().unwrap_or("no run id"),
                r.start_timeout.as_secs()
            ))));
        }
        if ended_at.is_none() {
            // Only this job's own end: whichever job's thread reads a message files
            // a run_finished under the runs it names, and each job looks for its own.
            // Without a run id from spawn, mf waits for the status or the deadline.
            if let Some(m) = run.as_deref().and_then(ended_message) {
                feed.note_node(secret, node_of_end(&m));
                ended_at = Some((Instant::now(), m));
                continue;
            }
            match call(&r.gateway, "await_message", json!({ "timeout_seconds": 2 }), Duration::from_secs(15)) {
                Ok(m) if m.contains("run_finished") => file_ended(&m),
                Ok(m) if m.contains("message_id") => {
                    eprintln!("mf ci: a message while waiting for {}, not its end: {}", run.as_deref().unwrap_or("its box"), m.chars().take(300).collect::<String>());
                }
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_secs(2)),
            }
        } else {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// The children wicket says this run still has, by run id: true while a box runs, false once it
/// has ended (with its exit). A run wicket doesn't name has ended (or was never its child).
pub fn children_running(r: &SpawnRunner) -> Result<HashMap<String, bool>> {
    let said = call(&r.gateway, "children", json!({}), Duration::from_secs(30))?;
    Ok(parse_children(&said))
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
/// the secret it already knows, waits for its exit as `run_child` does, then forgets its record.
pub fn adopt_child(r: &SpawnRunner, feed: &Feed, b: &crate::store::SpawnBox, root: &Path) -> Result<BoxEnd> {
    let log_path = std::path::PathBuf::from(&b.log);
    let f = std::fs::OpenOptions::new().create(true).append(true).open(&log_path).map_err(|e| anyhow::anyhow!("opening {}: {e}", log_path.display()))?;
    let payload = b.tarball.clone().map(std::path::PathBuf::from).unwrap_or_default();
    // Its log may have been partly streamed before the restart: it is asked what mf has, and
    // starts from zero here so a broken stream sends the whole job log again rather than losing
    // its tail. A little duplication is better than a log with a hole in it.
    feed.slots.lock().unwrap().insert(b.secret.clone(), Slot {
        payload: Arc::new(payload),
        log: Arc::new(Mutex::new(f)),
        exit: None,
        fetched: true,
        result: b.result.clone().map(|p| Arc::new(std::path::PathBuf::from(p))),
        out: b.out.clone().map(|p| Arc::new(std::path::PathBuf::from(p))),
        node: None,
        received: Default::default(),
        stop: None,
        // An adopted box's git reads (mf-zpy) aren't recorded: a job past its install rarely
        // fetches again, and if it does it is refused, not given more.
        git: None,
    });
    {
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&log_path) {
            let _ = writeln!(f, "microforge: adopted its job's box {} after a restart at {}: it is still running", b.run_id, crate::base::now());
        }
    }
    let ended = wait_adopted(r, feed, &b.secret, &b.run_id, Duration::from_secs(b.timeout_s.max(0) as u64));
    let node = feed.node(&b.secret);
    feed.slots.lock().unwrap().remove(&b.secret);
    if let Ok(c) = crate::store::open(root)
        && let Err(e) = crate::store::spawn_box_remove(&c, &b.secret) {
            eprintln!("mf ci: forgetting adopted box {}: {e:#}", b.run_id);
        }
    ended.map(|ended| BoxEnd { ended, node })
}

/// Waits for an adopted box's status or end, as `run_child` does, without spawning it again.
fn wait_adopted(r: &SpawnRunner, feed: &Feed, secret: &str, run: &str, timeout: Duration) -> Result<Ended> {
    let deadline = Instant::now() + timeout + GRACE;
    let mut ended_at: Option<(Instant, String)> = None;
    loop {
        if let Some(c) = feed.exit(secret) {
            return Ok(Ended::Exited(c));
        }
        if let Some((at, why)) = &ended_at {
            // Its status may still be on its way after the box's end is known.
            if at.elapsed() > Duration::from_secs(5) {
                return Ok(Ended::Box(why.clone()));
            }
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        if Instant::now() >= deadline {
            return Ok(Ended::TimedOut);
        }
        if let Some(m) = ended_message(run) {
            feed.note_node(secret, node_of_end(&m));
            ended_at = Some((Instant::now(), m));
            continue;
        }
        match call(&r.gateway, "await_message", json!({ "timeout_seconds": 2 }), Duration::from_secs(15)) {
            Ok(m) if m.contains("run_finished") => file_ended(&m),
            Ok(m) if m.contains("message_id") => {
                eprintln!("mf ci: a message while waiting for adopted box {run}, not its end: {}", m.chars().take(300).collect::<String>());
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_secs(2)),
        }
    }
}

/// The test boxes' stand-in gateway, for the tests of what runs a box (ci.rs, mf-30k).
#[cfg(test)]
pub(crate) use tests::{BoxPlan, box_gateway, crash_next_spawn, fail_packing, passing_gateway, restart_gateway, SpawnGate};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A run id no other test's box answers to. mf files a box's end under the run ids its message
    /// names, in one map for the whole test process, and each job looks for its own: two mocks
    /// naming their boxes alike let one test's box end reach another test's job (mf-j9m, run 2662).
    fn test_run_id() -> String {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        format!("run_01testchild{}", N.fetch_add(1, Ordering::SeqCst))
    }

    /// Makes the next spawned box of commit `sha` stop its mf as a restart does, right after its
    /// record is in the store (mf-vgm's test): the box is already wicket's, and goes on without
    /// its parent. By commit, so another test spawning at the same time isn't stopped.
    static CRASH_AFTER_SPAWN: Mutex<Vec<String>> = Mutex::new(Vec::new());

    pub(crate) fn crash_next_spawn(sha: &str) {
        CRASH_AFTER_SPAWN.lock().unwrap().push(sha.to_string());
    }

    pub(crate) fn crash_after_spawn(sha: &str) -> bool {
        let mut g = CRASH_AFTER_SPAWN.lock().unwrap();
        match g.iter().position(|s| s == sha) {
            Some(i) => {
                g.remove(i);
                true
            }
            None => false,
        }
    }

    /// A gateway for a box that outlives its mf (mf-vgm): it runs the real bootstrap here, and
    /// `children` says whether that box still runs. `done` is set when its process exits.
    pub(crate) fn restart_gateway(feed: &Feed, dir: std::path::PathBuf) -> (String, String, Arc<AtomicBool>) {
        let feed_port = feed.port;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let run = test_run_id();
        let done = Arc::new(AtomicBool::new(false));
        let (r, d) = (run.clone(), done.clone());
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let cmd: Vec<String> = v["params"]["arguments"]["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                        assert_eq!(&cmd[..3], ["bash", "-c", BOOT]);
                        assert_eq!(v["params"]["arguments"]["survive_parent"], json!({ "grace": "1h" }), "a job's box outlives mf's run, so its next run can adopt it (mf-vgm)");
                        let mut args = cmd[3..].to_vec();
                        args[4] = dir.display().to_string();
                        let mut child = Command::new("bash").arg("-c").arg(BOOT).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                        let d = d.clone();
                        std::thread::spawn(move || {
                            child.wait().unwrap();
                            d.store(true, Ordering::SeqCst);
                        });
                        format!("started {r} on node local")
                    }
                    "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                    "children" => {
                        if d.load(Ordering::SeqCst) {
                            format!(r#"[{{"run":"{r}","name":"mf-ci-test","kind":"program","state":"ended","detail":"exit status: 0","adopted_from":null}}]"#)
                        } else {
                            format!(r#"[{{"run":"{r}","name":"mf-ci-test","kind":"program","state":"running","adopted_from":null}}]"#)
                        }
                    }
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(100));
                        if d.load(Ordering::SeqCst) {
                            format!(r#"{{"kind":"run_finished","run":"{r}","node":"local","status":"failed","cause":"oom"}}"#)
                        } else {
                            "no message".into()
                        }
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), run, done)
    }

    /// A stand-in gateway: `spawn` runs the bootstrap here as a process,
    /// `connect` answers with the feed's loopback address, and `await_message`
    /// reports the child's end once its process has exited and its status is in.
    fn mock_gateway(feed: &Feed, dir: std::path::PathBuf, post_status: bool) -> (String, Arc<AtomicBool>) {
        mock_gateway_with(feed, dir, post_status, false)
    }

    /// `break_stream`: the link drops as the job streams its log (mf-5nu), so the first upload fails.
    /// A box dir with a `.post-url` script sends the exit post where that says (a test's refused or
    /// unanswered first post).
    fn mock_gateway_with(feed: &Feed, dir: std::path::PathBuf, post_status: bool, break_stream: bool) -> (String, Arc<AtomicBool>) {
        let (feed_port, slots) = (feed.port, feed.slots.clone());
        let run = test_run_id();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let done = Arc::new(AtomicBool::new(false));
        let d = done.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let cmd: Vec<String> = v["params"]["arguments"]["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                        assert_eq!(&cmd[..3], ["bash", "-c", BOOT]);
                        assert!(v["params"]["arguments"]["zone"].get("reach").is_none(), "a job's zone has no reach");
                        assert_eq!(v["params"]["arguments"]["placement"], json!({ "any": true }), "a job's box goes wherever there's room (mf-7b2.25)");
                        assert_eq!(v["params"]["arguments"]["files_retention"], "1h", "a job's run files go an hour after it ends");
                        let mut args = cmd[3..].to_vec();
                        args[4] = dir.display().to_string();
                        let mut boot = BOOT.to_string();
                        if !post_status {
                            let silent = boot.replace("curl -sSf --max-time 5 --noproxy '*' --data \"$code\" \"$u/exit\" >/dev/null", "true");
                            assert_ne!(silent, boot, "the status post is what this test takes out");
                            boot = silent;
                        }
                        if dir.join(".post-url").exists() {
                            let routed = boot.replace("\"$u/exit\"", "\"$(bash \"$dir/.post-url\" \"$u\")\"");
                            assert_ne!(routed, boot, "the exit post's URL is where a .post-url test routes it");
                            boot = routed;
                        }
                        if break_stream {
                            let broken = boot.replace("{ curl -sS --noproxy '*' -H 'Expect:' -T - \"$u/log\" >/dev/null ||", "{ false ||");
                            assert_ne!(broken, boot, "the stream's upload is where the test breaks it");
                            boot = broken;
                        }
                        let d = d.clone();
                        // Its own words stay out of the test's output: a bootstrap's "log stream
                        // broke" (the break this mock makes on purpose) read, in CI's log, as the
                        // job's own stream breaking (mf-ezc).
                        let mut child = Command::new("bash").arg("-c").arg(boot).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                        std::thread::spawn(move || {
                            child.wait().unwrap();
                            d.store(true, Ordering::SeqCst);
                        });
                        format!("started {run} on node local")
                    }
                    "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    "expose" => {
                        assert_eq!(v["params"]["arguments"]["to"], "children", "the feed is offered to children only");
                        format!("exposed {}", v["params"]["arguments"]["port"])
                    }
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(300));
                        // wicket reports a box's end when its program exits, and the bootstrap
                        // posts its status before exiting; mf waits only 5 s for the status after
                        // the end (mf-j9m). Reporting the end before the post has reached the feed
                        // is a race between two threads that a box which does post its status
                        // can't have, so this mock doesn't either; a box that never posts one is
                        // over when its process is.
                        let posted = !post_status || slots.lock().unwrap().values().any(|s| s.exit.is_some());
                        if d.load(Ordering::SeqCst) && posted { format!(r#"{{"kind":"run_finished","run":"{run}","node":"local","status":"failed","cause":"oom"}}"#) } else { "no message".into() }
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).unwrap();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), done)
    }

    /// A gateway with room for `cap` boxes at once (mf-26g): a spawn past that is refused for want
    /// of room, as wicket refuses one. Each box runs the bootstrap here, in its own directory.
    /// It counts how many boxes started after the first refusal ran at once, at most.
    struct Capacity {
        running: std::sync::atomic::AtomicUsize,
        refused: AtomicBool,
        late_running: std::sync::atomic::AtomicUsize,
        late_max: std::sync::atomic::AtomicUsize,
        started: std::sync::atomic::AtomicUsize,
    }

    fn capacity_gateway(feed_port: u16, cap: usize, base: std::path::PathBuf) -> (String, Arc<Capacity>) {
        use std::sync::atomic::AtomicUsize;
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let port = server.server_addr().to_ip().unwrap().port();
        let st = Arc::new(Capacity { running: AtomicUsize::new(0), refused: AtomicBool::new(false), late_running: AtomicUsize::new(0), late_max: AtomicUsize::new(0), started: AtomicUsize::new(0) });
        let (srv, st2) = (server.clone(), st.clone());
        std::thread::spawn(move || {
            for mut req in srv.incoming_requests() {
                let (st, base) = (st2.clone(), base.clone());
                std::thread::spawn(move || {
                    let mut body = String::new();
                    std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                    let v: Value = serde_json::from_str(&body).unwrap();
                    let (err, text) = match v["params"]["name"].as_str().unwrap() {
                        "spawn" => {
                            // Taken or refused in one step, as wicket's scheduler does.
                            let took = st.running.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| (n < cap).then_some(n + 1)).is_ok();
                            if !took {
                                st.refused.store(true, Ordering::SeqCst);
                                (true, "not started: no room on this node for the box: memory".to_string())
                            } else {
                                let late = st.refused.load(Ordering::SeqCst);
                                if late {
                                    let now = st.late_running.fetch_add(1, Ordering::SeqCst) + 1;
                                    st.late_max.fetch_max(now, Ordering::SeqCst);
                                }
                                let i = st.started.fetch_add(1, Ordering::SeqCst);
                                let cmd: Vec<String> = v["params"]["arguments"]["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                                let mut args = cmd[3..].to_vec();
                                let dir = base.join(format!("box{i}"));
                                std::fs::create_dir_all(&dir).unwrap();
                                args[4] = dir.display().to_string();
                                let mut child = Command::new("bash").arg("-c").arg(BOOT).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                                let st = st.clone();
                                std::thread::spawn(move || {
                                    child.wait().unwrap();
                                    if late {
                                        st.late_running.fetch_sub(1, Ordering::SeqCst);
                                    }
                                    st.running.fetch_sub(1, Ordering::SeqCst);
                                });
                                (false, format!("started run_01cap{i}"))
                            }
                        }
                        "connect" => (false, format!("linked: parent at 127.0.0.1:{feed_port}")),
                        "expose" => (false, format!("exposed {}", v["params"]["arguments"]["port"])),
                        "await_message" => {
                            std::thread::sleep(Duration::from_millis(100));
                            (false, "no message".to_string())
                        }
                        other => panic!("unexpected tool {other}"),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": err, "content": [{ "type": "text", "text": text }] } });
                    req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
                });
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), st)
    }

    #[test]
    fn jobs_of_one_size_use_all_the_room_there_is_even_after_a_refusal() {
        // mf-26g, the property both of 2026-12-05's CI jams broke: a job waiting for room starts
        // as soon as there is room, so with room for K boxes, K run at once, before and after a
        // refusal. (mf-c4s let one box of a size run at a time once one was refused.)
        let (cap, n) = (2, 4);
        let feed = Feed::start(0).unwrap();
        let base = tempfile::tempdir().unwrap();
        let (gw, st) = capacity_gateway(feed.port, cap, base.path().to_path_buf());
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        feed.offer_to_children(&r.gateway).unwrap();
        // A size no other test uses: the room queue is shared by the tests running at once.
        let c = Child { name: "mf-ci-test", image: None, memory: "444m", cpus: 4, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        let jobs: Vec<_> = (0..n).map(|_| job_dir("sleep 0.6; exit 0")).collect();
        let logs = tempfile::tempdir().unwrap();
        let ended: Vec<Ended> = std::thread::scope(|sc| {
            let hs: Vec<_> = jobs
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    let (r, feed, c, log) = (&r, &feed, &c, logs.path().join(format!("log{i}")));
                    sc.spawn(move || run(r, feed, c, d.path(), &log, Duration::from_secs(30), None, None).unwrap().ended)
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(ended.iter().all(|e| *e == Ended::Exited(0)), "every job ran: {ended:?}");
        assert!(st.refused.load(Ordering::SeqCst), "the test needs a refusal: {n} jobs for room for {cap}");
        assert_eq!(st.late_max.load(Ordering::SeqCst), cap, "after a refusal, the waiting jobs filled all the room at once");
        assert!(!RoomTicket::anyone_waiting(&c), "no job left waiting");
    }

    #[test]
    fn a_job_waiting_for_room_keeps_no_other_job_out_of_its_slot() {
        // mf-26g, the morning of 2026-12-05: jobs waiting for room for big boxes held every CI
        // slot, and small jobs, with room enough, waited behind them. One slot here: the big job
        // never gets room (and gives up after the test's 10 s room wait); the small job must run
        // in the slot meanwhile.
        let feed = Feed::start(0).unwrap();
        let base = tempfile::tempdir().unwrap();
        let (no_room, _) = capacity_gateway(feed.port, 0, base.path().join("big"));
        let (room, _) = capacity_gateway(feed.port, 1, base.path().join("small"));
        feed.offer_to_children(&room).unwrap();
        let big = Child { name: "mf-ci-big", image: None, memory: "666m", cpus: 6, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        let small = Child { name: "mf-ci-small", image: None, memory: "222m", cpus: 2, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        let (bd, sd, logs) = (job_dir("exit 0"), job_dir("exit 0"), tempfile::tempdir().unwrap());
        let t0 = Instant::now();
        let (big_end, small_end) = std::thread::scope(|sc| {
            let b = sc.spawn(|| {
                let _slot = test_permit();
                let r = SpawnRunner { gateway: no_room.clone(), feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
                let e = run(&r, &feed, &big, bd.path(), &logs.path().join("big"), Duration::from_secs(30), None, None);
                assert!(format!("{:#}", e.unwrap_err()).contains("not run: no node had room"));
                t0.elapsed()
            });
            std::thread::sleep(Duration::from_millis(300));
            let s = sc.spawn(|| {
                let _slot = test_permit();
                let r = SpawnRunner { gateway: room.clone(), feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
                assert_eq!(run(&r, &feed, &small, sd.path(), &logs.path().join("small"), Duration::from_secs(30), None, None).unwrap().ended, Ended::Exited(0));
                t0.elapsed()
            });
            (b.join().unwrap(), s.join().unwrap())
        });
        assert!(small_end < big_end, "the small job ran while the big one waited ({small_end:?}), not after it gave up ({big_end:?})");
    }

    /// A stand-in for a link through wicket (2026-12-05): forwards to `to` until cut, then drops
    /// every connection and refuses new ones, as a link does when wicket re-executes.
    fn cuttable_link(to: u16) -> (u16, Arc<AtomicBool>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        l.set_nonblocking(true).unwrap();
        let cut = Arc::new(AtomicBool::new(false));
        let c = cut.clone();
        std::thread::spawn(move || {
            let mut open: Vec<std::net::TcpStream> = vec![];
            loop {
                if c.load(Ordering::SeqCst) {
                    for s in &open {
                        let _ = s.shutdown(std::net::Shutdown::Both);
                    }
                    return; // the listener goes: connecting is refused
                }
                match l.accept() {
                    Ok((a, _)) => {
                        a.set_nonblocking(false).unwrap();
                        let b = std::net::TcpStream::connect(("127.0.0.1", to)).unwrap();
                        open.push(a.try_clone().unwrap());
                        open.push(b.try_clone().unwrap());
                        let (mut a2, mut b2) = (a.try_clone().unwrap(), b.try_clone().unwrap());
                        let (mut a, mut b) = (a, b);
                        std::thread::spawn(move || {
                            let _ = std::io::copy(&mut a, &mut b);
                            let _ = b.shutdown(std::net::Shutdown::Write);
                        });
                        std::thread::spawn(move || {
                            let _ = std::io::copy(&mut b2, &mut a2);
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        (port, cut)
    }

    #[test]
    fn a_job_whose_link_is_cut_links_again_and_its_log_and_status_arrive() {
        // 2026-12-05: a wicket update cut every CI box's link to mf; each ran to its end, then
        // couldn't send the rest of its log or its status, and the run was thrown away.
        let feed = Feed::start(0).unwrap();
        let (link, cut) = cuttable_link(feed.port);
        let boxdir = job_dir("echo before; touch \"$MF_BOX/cut-now\"; sleep 2; for i in $(seq 50); do echo after-$i; done; exit 3");
        let childdir = tempfile::tempdir().unwrap();
        let logdir = tempfile::tempdir().unwrap();
        let logp = logdir.path().join("log");
        // A gateway whose first connect gives the link that will be cut, later ones the feed itself.
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let gw = format!("http://127.0.0.1:{}/mcp", server.server_addr().to_ip().unwrap().port());
        let (feed_port, dir, connects) = (feed.port, childdir.path().to_path_buf(), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        let n = connects.clone();
        let done = Arc::new(AtomicBool::new(false));
        let d = done.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let cmd: Vec<String> = v["params"]["arguments"]["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                        let mut args = cmd[3..].to_vec();
                        args[4] = dir.display().to_string();
                        let mut child = Command::new("bash").arg("-c").arg(BOOT).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                        let d = d.clone();
                        std::thread::spawn(move || {
                            child.wait().unwrap();
                            d.store(true, Ordering::SeqCst);
                        });
                        "started run_01relink".to_string()
                    }
                    "connect" => match n.fetch_add(1, Ordering::SeqCst) {
                        0 => format!("linked: parent at 127.0.0.1:{link}"),
                        _ => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    },
                    "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(200));
                        "no message".to_string()
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        let ended = std::thread::scope(|sc| {
            sc.spawn(|| {
                let t0 = Instant::now();
                while !childdir.path().join("cut-now").exists() && t0.elapsed() < Duration::from_secs(20) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                cut.store(true, Ordering::SeqCst);
            });
            run(&r, &feed, &c, boxdir.path(), &logp, Duration::from_secs(60), None, None).unwrap()
        });
        let log = std::fs::read_to_string(&logp).unwrap();
        assert_eq!(ended.ended, Ended::Exited(3), "its status arrived over a new link: {log}");
        assert!(log.contains("before") && log.contains("after-50\n"), "its whole log arrived: {log}");
        assert!(connects.load(Ordering::SeqCst) >= 2, "it linked again");
    }

    fn job_dir(script: &str) -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("work")).unwrap();
        std::fs::write(t.path().join("work/file.txt"), "from the checkout\n").unwrap();
        std::fs::write(t.path().join("run.sh"), format!("cd \"$MF_BOX/work\"\n{script}\n")).unwrap();
        t
    }

    fn go(script: &str, post_status: bool) -> (Ended, String) {
        go_with(script, post_status, false)
    }

    fn go_with(script: &str, post_status: bool, break_stream: bool) -> (Ended, String) {
        let feed = Feed::start(0).unwrap();
        let boxdir = job_dir(script);
        let childdir = tempfile::tempdir().unwrap();
        let (gw, _) = mock_gateway_with(&feed, childdir.path().to_path_buf(), post_status, break_stream);
        let logdir = tempfile::tempdir().unwrap();
        let logp = logdir.path().join("log");
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        feed.offer_to_children(&r.gateway).unwrap();
        let ended = run(&r, &feed, &c, boxdir.path(), &logp, Duration::from_secs(20), None, None).unwrap().ended;
        (ended, std::fs::read_to_string(&logp).unwrap())
    }

    #[test]
    fn a_box_whose_image_never_arrived_is_asked_for_again() {
        assert!(no_room("its box didn't start: getting image sha256:2b77 to node ovh: reading the image archive: the image delivery was cut off"));
        assert!(no_room("no room on this node for the box: memory"));
        assert!(!no_room("its box didn't start: the zone was refused"));
    }

    #[test]
    fn a_job_whose_log_stream_breaks_carries_on_and_its_log_arrives_after() {
        let (ended, log) = go_with("for i in $(seq 200); do echo line-$i; done; exit 4", true, true);
        assert_eq!(ended, Ended::Exited(4), "the job ran to its own end, not SIGPIPE: {log}");
        assert!(log.contains("line-1\n") && log.contains("line-200\n"), "the whole log arrived: {log}");
        assert_eq!(log.matches("line-100\n").count(), 1, "nothing sent twice");
    }

    #[test]
    fn a_job_long_enough_to_sample_reports_its_peak_memory() {
        let (ended, log) = go("sleep 3; exit 0", true);
        assert_eq!(ended, Ended::Exited(0));
        assert!(log.lines().any(|l| l.starts_with("mf-ci: peak memory ") && l.contains(" MiB (")), "{log}");
        assert!(log.lines().any(|l| l.starts_with("mf-ci: mean memory ") && l.contains(" MiB (over ")), "the mean a later box of the job reserves (mf-a0a): {log}");
    }

    #[test]
    fn a_job_leaves_its_checkout_but_not_its_build_output() {
        let feed = Feed::start(0).unwrap();
        let boxdir = job_dir("mkdir -p target/debug \"$MF_BOX/.cargo/registry\" \"$MF_BOX/.tmp\"; touch target/CACHEDIR.TAG target/debug/big; exit 1");
        let childdir = tempfile::tempdir().unwrap();
        let (gw, _) = mock_gateway(&feed, childdir.path().to_path_buf(), true);
        let logdir = tempfile::tempdir().unwrap();
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        feed.offer_to_children(&r.gateway).unwrap();
        let ended = run(&r, &feed, &c, boxdir.path(), &logdir.path().join("log"), Duration::from_secs(20), None, None).unwrap().ended;
        assert_eq!(ended, Ended::Exited(1), "a failed job is cleaned too, and its status kept");
        let d = childdir.path();
        assert!(d.join("work/file.txt").exists(), "the checkout stays");
        for gone in ["work/target", ".cargo", ".tmp"] {
            assert!(!d.join(gone).exists(), "{gone} is left behind");
        }
    }

    #[test]
    fn a_job_runs_in_its_child_and_its_output_and_status_come_back() {
        let (ended, log) = go("cat file.txt; echo to-stderr >&2; exit 3", true);
        assert_eq!(ended, Ended::Exited(3));
        assert!(log.contains("job box run_01testchild"), "{log}");
        assert!(log.contains("from the checkout"), "{log}");
        assert!(log.contains("to-stderr"), "{log}");
        // The box's peak memory follows the job's output, where the box exposes it (mf-dzc).
        if std::fs::read_to_string("/sys/fs/cgroup/memory.peak").is_ok() {
            assert!(log.contains("mf-ci: peak memory ") && log.contains(" MiB"), "{log}");
        }
    }

    #[test]
    fn a_passing_job_exits_zero() {
        let (ended, _) = go("true", true);
        assert_eq!(ended, Ended::Exited(0));
    }

    /// A link that takes a connection and never answers it, as a half-open one does: the other
    /// end is gone, but nothing closes the socket.
    fn unanswered() -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut open: Vec<std::net::TcpStream> = vec![];
            for s in l.incoming() {
                match s {
                    Ok(s) => open.push(s), // held open, unanswered
                    Err(_) => return,
                }
            }
        });
        port
    }

    #[test]
    fn an_exit_post_that_fails_the_first_time_is_tried_again_and_the_status_arrives() {
        // mf-j9m: under load a job's status was lost and the job read as a box failure. The first
        // post here goes into a half-open link, which never answers it: without a bound on each try
        // the box sat there until mf stopped waiting for it.
        let feed = Feed::start(0).unwrap();
        let boxdir = job_dir("true");
        let childdir = tempfile::tempdir().unwrap();
        // The first exit post goes to the unanswered link, later ones where they should go; each
        // is counted, so a test that never lost one can't pass for the wrong reason.
        std::fs::write(
            childdir.path().join(".post-url"),
            format!(
                "#!/bin/bash\n# $1 is the job feed: the first post is the one lost to the half-open link.\necho post >> \"$MF_BOX/posts\"\nif [ -e \"$MF_BOX/.posted-once\" ]; then echo \"$1/exit\"; else : > \"$MF_BOX/.posted-once\"; echo \"http://127.0.0.1:{}/exit\"; fi\n",
                unanswered()
            ),
        )
        .unwrap();
        let (gw, _) = mock_gateway(&feed, childdir.path().to_path_buf(), true);
        let logdir = tempfile::tempdir().unwrap();
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        feed.offer_to_children(&r.gateway).unwrap();
        let ended = run(&r, &feed, &c, boxdir.path(), &logdir.path().join("log"), Duration::from_secs(20), None, None).unwrap().ended;
        assert_eq!(ended, Ended::Exited(0), "the status arrived on the post after the one that went unanswered");
        let posts = std::fs::read_to_string(childdir.path().join("posts")).unwrap_or_default();
        assert!(posts.lines().count() >= 2, "the first post failed and another was made: {posts:?}");
    }

    #[test]
    fn a_box_that_ends_without_a_status_is_its_boxs_end() {
        let (ended, log) = go("echo partial", false);
        match ended {
            Ended::Box(why) => assert!(why.contains("oom"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert!(log.contains("partial"), "{log}");
    }

    /// mf-zpy: a box fetches the repos its job may read (ma's CI installing pen) through the feed,
    /// with git's own URL for this forge rewritten to it, and nothing else: no other repo, no push.
    #[test]
    fn a_box_fetches_only_the_repos_its_job_may_read_through_the_feed() {
        let feed = Feed::start(0).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let repos = dir.path().join("repos");
        let git = |args: &[&str], cwd: &std::path::Path| {
            let out = Command::new("git").args(args).current_dir(cwd).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
            (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        };
        std::fs::create_dir_all(&repos).unwrap();
        for name in ["pen", "secret"] {
            let src = dir.path().join(format!("src-{name}"));
            std::fs::create_dir_all(&src).unwrap();
            assert!(git(&["init", "-q", "-b", "main"], &src).0);
            std::fs::write(src.join("README"), name).unwrap();
            assert!(git(&["add", "."], &src).0 && git(&["commit", "-qm", "a"], &src).0);
            assert!(git(&["clone", "-q", "--bare", src.to_str().unwrap(), repos.join(format!("{name}.git")).to_str().unwrap()], dir.path()).0);
        }
        let logdir = tempfile::tempdir().unwrap();
        feed.slots.lock().unwrap().insert("s3cret".into(), Slot {
            payload: Arc::new(logdir.path().join("p.tar")),
            log: Arc::new(Mutex::new(File::create(logdir.path().join("l")).unwrap())),
            exit: None,
            fetched: false,
            result: None,
            out: None,
            node: None,
            received: Default::default(),
            git: Some(Arc::new(GitReads { repos_dir: repos.clone(), allowed: vec!["pen".into()] })),
            stop: None,
        });
        // As a box's run.sh sets it up: the forge's own URL goes to the feed.
        let cfg = GitConfig { urls: vec!["https://home1.local:20000/git/".into()], reads: [("ma".to_string(), vec!["pen".to_string()])].into() };
        let reads = cfg.for_repo("ma", &repos).unwrap();
        assert!(cfg.for_repo("wicket", &repos).is_none(), "a repo not listed fetches nothing");
        let lines = cfg.box_lines(Some(&reads));
        let feed_url = format!("http://127.0.0.1:{}/job/s3cret", feed.port);
        let clone = |url: &str, to: &str| {
            let out = Command::new("bash").arg("-c").arg(format!("{lines}git clone -q {url} {to}")).current_dir(dir.path()).env("MF_FEED", &feed_url).env("GIT_TERMINAL_PROMPT", "0").output().unwrap();
            (out.status.success(), String::from_utf8_lossy(&out.stderr).to_string())
        };
        let (ok, err) = clone("https://home1.local:20000/git/pen.git", "pen");
        assert!(ok, "{err}");
        assert_eq!(std::fs::read_to_string(dir.path().join("pen/README")).unwrap(), "pen");
        let (ok, err) = clone("https://home1.local:20000/git/secret.git", "secret");
        assert!(!ok && err.contains("403"), "another repo is refused: {err}");
        let (ok, _) = clone(&format!("{feed_url}/git/pen.git").replace("s3cret", "wrong"), "wrong");
        assert!(!ok, "another secret gets nothing");
        // No push, whatever the box tries.
        std::fs::write(dir.path().join("pen/x"), "x").unwrap();
        let pen = dir.path().join("pen");
        assert!(git(&["add", "x"], &pen).0 && git(&["commit", "-qm", "x"], &pen).0);
        let (ok, err) = git(&["push", "-q", &format!("{feed_url}/git/pen.git"), "HEAD:refs/heads/main"], &pen);
        assert!(!ok, "a push is refused: {err}");
        assert!(git(&["--git-dir", repos.join("pen.git").to_str().unwrap(), "log", "--oneline"], dir.path()).1.lines().count() == 1, "pen is unchanged");
    }

    #[test]
    fn a_box_reserves_its_jobs_mean_and_keeps_its_memory_as_the_limit() {
        // mf-a0a (Alex 2026-12-13: "reserve mean, limit to worst case").
        let c = Child { name: "j", image: None, memory: "7g", cpus: 4, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: Some(4608) };
        assert_eq!(child_limits(&c, Duration::from_secs(60)), json!({ "memory": "7g", "cpus": 4, "timeout": "60s", "memory_reserve": "4608m" }));
        let cold = Child { memory_reserve: None, ..c };
        assert!(child_limits(&cold, Duration::from_secs(60)).get("memory_reserve").is_none(), "no history: it reserves its limit, as before");
    }

    #[test]
    fn a_box_killed_for_memory_under_its_own_limit_is_the_nodes_not_the_jobs() {
        // mf-a0a review: with boxes reserving below their peak, wicket kills one under node memory
        // pressure; that is infrastructure (run again elsewhere), not the job's own failure.
        let end = |cause: &str| json!({ "status": "failed (exit status: 137)", "cause": cause }).to_string();
        assert!(jobs_own_end(&end("killed: out of memory (limit 3 GiB, peak 3 GiB)")), "at its limit: the job's own");
        assert!(!jobs_own_end(&end("killed: out of memory (limit 7 GiB, peak 4.2 GiB)")), "well under its limit: the node's");
        assert!(jobs_own_end(&end("killed: out of memory")), "no sizes: as before, the job's");
        // wicket's exact words (wicket-home/src/exitcause.rs's own tests, deployed fad557d).
        assert!(!jobs_own_end(&end("killed: out of memory (limit 5 GiB, peak 1.2 GiB): its node ran out of memory, not the box (boxes there may use more than they reserve)")), "wicket's node-pressure wording");
        assert!(jobs_own_end(&end("killed: out of memory (limit 512 MiB, peak 600 MiB)")), "over its limit: the job's");
        assert!(jobs_own_end(&json!({ "status": "timeout" }).to_string()));
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn the_feed_serves_only_the_current_jobs_secret() {
        let feed = Feed::start(0).unwrap();
        let logdir = tempfile::tempdir().unwrap();
        feed.slots.lock().unwrap().insert("s3cret".into(), Slot {
            payload: Arc::new({
                let p = logdir.path().join("p.tar");
                std::fs::write(&p, "payload").unwrap();
                p
            }),
            log: Arc::new(Mutex::new(File::create(logdir.path().join("l")).unwrap())),
            exit: None,
            fetched: false,
            result: None,
            out: None,
            node: None,
            received: Default::default(),
            stop: None,
            git: None,
        });
        let get = |p: &str| ureq::get(&format!("http://127.0.0.1:{}{p}", feed.port)).call();
        assert_eq!(get("/job/s3cret/payload").unwrap().into_string().unwrap(), "payload");
        assert!(matches!(get("/job/wrong/payload"), Err(ureq::Error::Status(404, _))));
        assert!(matches!(get("/job/s3cre/payload"), Err(ureq::Error::Status(404, _))));
        assert!(matches!(get("/"), Err(ureq::Error::Status(404, _))));
        feed.slots.lock().unwrap().clear();
        assert!(matches!(get("/job/s3cret/payload"), Err(ureq::Error::Status(404, _))));
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn a_box_is_told_its_run_no_longer_wants_it_once_the_run_stops() {
        // mf-b5a: a merge-queue run stops at its first failed job; the boxes of its other jobs ask
        // `alive` every 10 s and stop themselves on a 410.
        let feed = Feed::start(0).unwrap();
        let logdir = tempfile::tempdir().unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        feed.slots.lock().unwrap().insert("s3cret".into(), Slot {
            payload: Arc::new(logdir.path().join("p.tar")),
            log: Arc::new(Mutex::new(File::create(logdir.path().join("l")).unwrap())),
            exit: None,
            fetched: false,
            result: None,
            out: None,
            node: None,
            received: Default::default(),
            stop: Some(Arc::clone(&stop)),
            git: None,
        });
        let alive = || ureq::get(&format!("http://127.0.0.1:{}/job/s3cret/alive", feed.port)).call();
        assert_eq!(alive().unwrap().status(), 200, "a run that still wants its box");
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(alive(), Err(ureq::Error::Status(410, _))), "a stopped run's box is told to stop");
        // A run that isn't a merge queue's has no stop flag: always alive.
        set_run_stop(None);
        assert!(!run_stopped());
        set_run_stop(Some(Arc::clone(&stop)));
        assert!(run_stopped(), "a job of a stopped run asks for no box");
        set_run_stop(None);
    }

    #[test]
    fn a_freed_slot_goes_to_main_then_a_queue_candidate_then_a_branch_job_each_oldest_first() {
        // mf-h19: slots were taken in no order, so a branch job could take the slot a main job
        // waited for.
        let p: &'static Permits = Box::leak(Box::new(Permits::new(1)));
        let held = p.take();
        let order = Arc::new(Mutex::new(Vec::<&str>::new()));
        let mut threads = vec![];
        for (name, class) in [("branch1", 2u8), ("branch2", 2), ("queue", 1), ("main", 0)] {
            let order = order.clone();
            threads.push(std::thread::spawn(move || {
                set_job_class(class);
                let g = p.take();
                order.lock().unwrap().push(name);
                std::thread::sleep(Duration::from_millis(30));
                drop(g);
            }));
            // Each joins the line after the one before it.
            let until = Instant::now() + Duration::from_secs(5);
            while p.state.lock().unwrap().waiting.len() < threads.len() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        drop(held);
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(*order.lock().unwrap(), ["main", "queue", "branch1", "branch2"]);
    }

    #[test]
    fn a_branch_job_that_has_waited_long_ranks_with_the_queue_and_jobs_sharing_a_fetch_all_finish() {
        // mf-h19 review: (1) strict order must not starve a branch job without bound; (2) a slot
        // per job sharing one fetch, with main and queue jobs arriving while the waiters wait.
        let p: &'static Permits = Box::leak(Box::new(Permits::new(1)));
        let held = p.take();
        let order = Arc::new(Mutex::new(Vec::<&str>::new()));
        let mut threads = vec![];
        let mut join = |name: &'static str, class: u8, order: Arc<Mutex<Vec<&'static str>>>| {
            threads.push(std::thread::spawn(move || {
                set_job_class(class);
                let g = p.take();
                order.lock().unwrap().push(name);
                std::thread::sleep(Duration::from_millis(20));
                drop(g);
            }));
            let n = threads.len();
            let until = Instant::now() + Duration::from_secs(5);
            while p.state.lock().unwrap().waiting.len() < n && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        join("branch", 2, order.clone());
        std::thread::sleep(BRANCH_AGE + Duration::from_millis(200));
        join("queue1", 1, order.clone());
        join("queue2", 1, order.clone());
        join("main", 0, order.clone());
        drop(held);
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(*order.lock().unwrap(), ["main", "branch", "queue1", "queue2"], "the old branch job goes after main, ahead of the later queue jobs");

        // One slot per job sharing a fetch: a leader and two waiters hold all three; the waiters
        // give theirs back while they wait, so main's and the queue's jobs get them.
        let p: &'static Permits = Box::leak(Box::new(Permits::new(3)));
        let fetched = Arc::new((Mutex::new(false), Condvar::new()));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<&'static str>();
        let mut handles = vec![];
        for name in ["leader", "waiter1", "waiter2"] {
            let (fetched, done_tx) = (fetched.clone(), done_tx.clone());
            handles.push(std::thread::spawn(move || {
                set_job_class(2);
                let g = p.take();
                if name == "leader" {
                    let (m, c) = &*fetched;
                    // The fetch ends once the arrivals below have all run.
                    let mut ok = m.lock().unwrap();
                    while !*ok {
                        ok = c.wait(ok).unwrap();
                    }
                } else {
                    let (m, c) = &*fetched;
                    without_permit_in(p, || {
                        let mut ok = m.lock().unwrap();
                        while !*ok {
                            ok = c.wait(ok).unwrap();
                        }
                    });
                }
                drop(g);
                done_tx.send(name).unwrap();
            }));
        }
        // All three hold a slot; then the waiters release theirs. Main's and queue jobs arrive.
        let until = Instant::now() + Duration::from_secs(5);
        while p.state.lock().unwrap().free != 1 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        for (name, class) in [("main", 0u8), ("queue", 1)] {
            let done_tx = done_tx.clone();
            handles.push(std::thread::spawn(move || {
                set_job_class(class);
                drop(p.take());
                done_tx.send(name).unwrap();
            }));
        }
        let mut done = vec![];
        for _ in 0..2 {
            done.push(done_rx.recv_timeout(Duration::from_secs(10)).expect("main's and the queue's jobs get the slots the waiters gave back"));
        }
        done.sort();
        assert_eq!(done, ["main", "queue"]);
        *fetched.0.lock().unwrap() = true;
        fetched.1.notify_all();
        for _ in 0..3 {
            done.push(done_rx.recv_timeout(Duration::from_secs(10)).expect("the leader and its waiters all finish"));
        }
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn a_refused_offer_fails_with_wickets_answer_and_is_asked_again() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let gw = format!("http://127.0.0.1:{}/mcp", server.server_addr().to_ip().unwrap().port());
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let a = asked.clone();
        std::thread::spawn(move || {
            for r in server.incoming_requests() {
                let n = a.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (err, text) = if n == 0 { (true, "unknown argument: to") } else { (false, "exposed 0") };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": err, "content": [{ "type": "text", "text": text }] } });
                r.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        let feed = Feed::start(0).unwrap();
        let e = format!("{:#}", feed.offer_to_children(&gw).unwrap_err());
        assert!(e.contains("unknown argument: to") && e.contains("child boxes"), "{e}");
        feed.offer_to_children(&gw).unwrap();
        feed.offer_to_children(&gw).unwrap();
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2, "asked again after a refusal, then not again");
    }

    #[test]
    fn a_childs_end_reaches_its_own_job_whoever_reads_it() {
        file_ended(r#"{"kind":"run_finished","from":{"run":"run_01aaa"},"status":"failed"}"#);
        assert_eq!(ended_message("run_01bbb"), None);
        assert!(ended_message("run_01aaa").unwrap().contains("failed"));
        assert_eq!(ended_message("run_01aaa"), None, "taken once");
        assert_eq!(run_ids("x run_01a y run_02b run_ z"), ["run_01a", "run_02b"]);
    }

    #[test]
    fn only_the_job_boxs_payload_marks_when_the_job_started_running() {
        // mf-og6: a job's fetch box fetches its payload before its job box does, under the same
        // job thread. Only the job box's fetch starts the job's running time; the fetch box and
        // the wait for room are waiting.
        let (repo, run_no, job) = ("mf-og6-box", 99001, "ci/test");
        let feed = Feed::start(0).unwrap();
        let logs = tempfile::tempdir().unwrap();
        let fetch_log = logs.path().join("fetch.log");
        let fetch_dir = job_dir("true");
        let fetch_children = tempfile::tempdir().unwrap();
        let (fetch_gw, _) = mock_gateway(&feed, fetch_children.path().to_path_buf(), true);
        let r = SpawnRunner { gateway: fetch_gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        feed.offer_to_children(&r.gateway).unwrap();
        let fetch = Child { name: "mf-ci-test-fetch", image: None, memory: "1g", cpus: 1, reach: &[], job_box: false, nodes: Nodes::default(), git: None, memory_reserve: None };
        with_current_job(repo, run_no, job, || {
            run(&r, &feed, &fetch, fetch_dir.path(), &fetch_log, Duration::from_secs(20), None, None).unwrap()
        });
        assert!(running_since(repo, run_no).is_none(), "the fetch box's payload is not the job running");
        let text = std::fs::read_to_string(&fetch_log).unwrap();
        assert!(text.contains("fetch box waiting for room since") && text.contains("got room for its fetch box at") && text.contains("fetch box fetched its payload at"), "{text}");
        assert!(!text.contains("job box"), "a fetch box logs as a fetch box: {text}");

        // The job box, in the same job thread, is what starts it.
        let job_log = logs.path().join("job.log");
        let job_boxdir = job_dir("true");
        let job_children = tempfile::tempdir().unwrap();
        let (job_gw, _) = mock_gateway(&feed, job_children.path().to_path_buf(), true);
        let r = SpawnRunner { gateway: job_gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        let child = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        with_current_job(repo, run_no, job, || {
            run(&r, &feed, &child, job_boxdir.path(), &job_log, Duration::from_secs(20), None, None).unwrap()
        });
        assert!(running_since(repo, run_no).is_some(), "the job box's payload starts the job's running time");
        let text = std::fs::read_to_string(&job_log).unwrap();
        assert!(text.contains("job box waiting for room since") && text.contains("got room for its job box at") && text.contains("job box fetched its payload at"), "{text}");
        box_started_forget_for_test(repo, run_no, job);
    }

    #[test]
    fn children_says_which_boxes_still_run() {
        // wicket's answer as JSON, in either the list or the `children` member, and the older
        // line form: only a run that is running and not ended is one mf can adopt.
        let m = parse_children(r#"[{"run":"run_01a","state":"running"},{"run":"run_01b","state":"ended","detail":"exit status: 0"},{"run":"run_01c","state":"running","ended_at":5}]"#);
        assert_eq!((m.get("run_01a"), m.get("run_01b"), m.get("run_01c")), (Some(&true), Some(&false), Some(&false)));
        let m = parse_children(r#"{"children":[{"run_id":"run_02a","status":"running"}]}"#);
        assert_eq!(m.get("run_02a"), Some(&true));
        let m = parse_children("run_03a: running\nrun_03b: ended with exit 0");
        assert_eq!((m.get("run_03a"), m.get("run_03b")), (Some(&true), Some(&false)));
    }

    #[test]
    fn run_ids_are_read_from_spawns_answer() {
        assert_eq!(first_run_id("started program mf-ci-x: run run_01m8abc, zone z").as_deref(), Some("run_01m8abc"));
        assert_eq!(first_run_id("no id"), None);
    }
    /// A gateway whose children never run: `spawn` answers with a run id (and
    /// `first_spawn` for the first one), `await_message` with `message(i, run)` for the i'th and
    /// latest spawn or nothing. Its run ids are its own, as a test's box end must not reach
    /// another test's job (mf-j9m).
    fn idle_gateway(first_spawn: Option<&'static str>, message: fn(usize, &str) -> Option<String>) -> (String, Arc<std::sync::atomic::AtomicUsize>, String) {
        let run = test_run_id();
        let base = run.clone();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let gw = format!("http://127.0.0.1:{}/mcp", server.server_addr().to_ip().unwrap().port());
        let spawns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = spawns.clone();
        std::thread::spawn(move || {
            let mut last = (0, String::new());
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let (err, text) = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let i = n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        last = (i, format!("{run}i{i}"));
                        match (i, first_spawn) {
                            (0, Some(t)) => (true, t.to_string()),
                            _ => (false, format!("started {}", last.1)),
                        }
                    }
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(100));
                        (false, message(last.0, &last.1).unwrap_or_else(|| "no message".into()))
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": err, "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        (gw, spawns, base)
    }

    fn go_idle(gw: String, start_timeout: Duration, timeout: Duration) -> (BoxEnd, String, Duration) {
        let feed = Feed::start(0).unwrap();
        let boxdir = job_dir("true");
        let logdir = tempfile::tempdir().unwrap();
        let logp = logdir.path().join("log");
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout, fetch: None, git: Default::default() };
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        let t0 = Instant::now();
        let ended = run(&r, &feed, &c, boxdir.path(), &logp, timeout, None, None).unwrap();
        (ended, std::fs::read_to_string(&logp).unwrap(), t0.elapsed())
    }

    #[test]
    fn a_box_that_never_fetches_ends_the_job_at_the_start_deadline() {
        let (gw, _, run) = idle_gateway(None, |_, _| None);
        let (ended, _, took) = go_idle(gw, Duration::from_secs(1), Duration::from_secs(600));
        match ended.ended {
            Ended::Box(why) => assert!(why.contains("never fetched its payload") && why.contains(&format!("{run}i0")), "{why}"),
            other => panic!("{other:?}"),
        }
        assert!(took < Duration::from_secs(10), "waited {took:?}, not the start deadline");
    }

    #[test]
    fn a_branch_job_asks_for_no_room_while_a_main_or_queue_job_waits_for_it() {
        // mf-126, 2026-12-12: wicket main's 4-CPU build waited 40 min while smaller branch jobs took
        // each freed slot. While a job of main or a merge-queue candidate waits for room, any size,
        // a branch job doesn't ask; once it has its room, the branch job goes on.
        let held = std::thread::spawn(|| {
            set_job_priority(true);
            let main_job = Child { name: "m", image: None, memory: "888m", cpus: 8, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
            let t = RoomTicket::new(&main_job);
            std::thread::sleep(Duration::from_millis(800));
            drop(t);
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(RoomTicket::priority_waiting());
        let (gw, spawns, _) = idle_gateway(None, |_, _| None);
        let branch = std::thread::spawn(move || go_idle(gw, Duration::from_secs(1), Duration::from_secs(600)));
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(spawns.load(std::sync::atomic::Ordering::SeqCst), 0, "the branch job asked for a box while main's waited for room");
        held.join().unwrap();
        let _ = branch.join().unwrap();
        assert!(spawns.load(std::sync::atomic::Ordering::SeqCst) >= 1, "once main's job had its room, the branch job asked");
    }

    #[test]
    fn a_main_or_queue_job_doesnt_wait_behind_an_older_branch_job_of_its_size() {
        // 2026-12-12: the branch job waited for the queue's job (mf-126), the queue's job waited
        // behind the older branch job, and mf started no box for 50 min, every node idle.
        let c = Child { name: "d", image: None, memory: "777m", cpus: 7, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        let branch = RoomTicket::new(&c);
        let queue_job = std::thread::scope(|sc| {
            sc.spawn(|| {
                set_job_priority(true);
                let t = RoomTicket::new(&c);
                let first = t.first();
                set_job_priority(false);
                first
            })
            .join()
            .unwrap()
        });
        assert!(queue_job, "the queue's job waited behind an older branch job of its size");
        let older_branch = branch.first();
        assert!(older_branch);
        drop(branch);
    }

    #[test]
    fn a_main_or_queue_job_holds_branch_jobs_back_only_so_long() {
        // 2026-12-13: wicket's queue test box (7 GB) fit no node while n2 was down, and as it waited
        // no branch job of any size asked for room: CI started nothing for 15 min with room on home1.
        let held = std::thread::spawn(|| {
            set_job_priority(true);
            let big = Child { name: "q", image: None, memory: "999m", cpus: 9, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
            let t = RoomTicket::new(&big);
            std::thread::sleep(PRIORITY_HOLD * 3);
            drop(t);
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(RoomTicket::priority_waiting(), "a queue job that just began waiting holds branch jobs back");
        std::thread::sleep(PRIORITY_HOLD);
        assert!(!RoomTicket::priority_waiting(), "past PRIORITY_HOLD it no longer does");
        held.join().unwrap();
    }

    #[test]
    fn jobs_of_one_size_get_room_oldest_first_and_other_sizes_dont_wait() {
        // mf-c4s: a size no other test uses, as the queue is shared by tests running at once.
        let big = Child { name: "a", image: None, memory: "777m", cpus: 7, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        let small = Child { name: "b", image: None, memory: "333m", cpus: 3, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        assert!(!RoomTicket::anyone_waiting(&big));
        let first = RoomTicket::new(&big);
        let second = RoomTicket::new(&big);
        let other = RoomTicket::new(&small);
        assert!(RoomTicket::anyone_waiting(&big));
        assert!(first.first() && !second.first(), "the later one of a size waits behind the earlier");
        assert!(other.first(), "another size isn't held up");
        drop(first);
        assert!(second.first(), "the next in line goes once the first has room (or gives up)");
        drop(second);
        drop(other);
        assert!(!RoomTicket::anyone_waiting(&big) && !RoomTicket::anyone_waiting(&small));
    }

    #[test]
    fn a_job_gives_up_its_place_in_the_room_queue_once_its_box_has_its_job() {
        // 2026-12-05: held to the job's end, the place let one job of a size run at a time while
        // the rest of its size waited behind it, nodes idle.
        let feed = Feed::start(0).unwrap();
        let boxdir = job_dir("sleep 4; exit 0");
        let childdir = tempfile::tempdir().unwrap();
        let (gw, _) = mock_gateway(&feed, childdir.path().to_path_buf(), true);
        let logdir = tempfile::tempdir().unwrap();
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        // A size of its own: the room queue is shared by tests running at once.
        let c = Child { name: "mf-ci-test", image: None, memory: "555m", cpus: 5, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        feed.offer_to_children(&r.gateway).unwrap();
        // An older job of its size waits for room, so this one queues behind it.
        let older = RoomTicket::new(&c);
        let ended = std::thread::scope(|sc| {
            let job = sc.spawn(|| run(&r, &feed, &c, boxdir.path(), &logdir.path().join("log"), Duration::from_secs(30), None, None).unwrap().ended);
            std::thread::sleep(Duration::from_millis(500));
            assert!(childdir.path().read_dir().unwrap().next().is_none(), "it waited behind the older job");
            drop(older);
            let t0 = Instant::now();
            while RoomTicket::anyone_waiting(&c) {
                assert!(t0.elapsed() < Duration::from_secs(3), "its place was kept while its job ran");
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(!job.is_finished(), "the place went while the job still ran, not at its end");
            job.join().unwrap()
        });
        assert_eq!(ended, Ended::Exited(0));
    }

    #[test]
    fn no_room_on_the_node_asks_again_instead_of_failing() {
        // The first box's run ends at once for want of room; the second is refused at spawn; the third starts (and never fetches).
        let (gw, spawns, _) = idle_gateway(None, |i, run| {
            (i == 0).then(|| format!(r#"{{"kind":"run_finished","run":"{run}","status":"failed","cause":"its box didn't start: no room on this node for the box: memory"}}"#))
        });
        let (ended, log, _) = go_idle(gw, Duration::from_secs(1), Duration::from_secs(600));
        assert!(log.contains("no room on the node for the job's box yet"), "{log}");
        assert!(spawns.load(std::sync::atomic::Ordering::SeqCst) >= 2, "asked for a box again");
        match ended.ended {
            Ended::Box(why) => assert!(why.contains("never fetched"), "{why}"),
            other => panic!("{other:?}"),
        }

        let (gw, spawns, _) = idle_gateway(Some("no room on this node for the box: memory: its limit is 8192 MiB"), |_, _| None);
        let (_, log, _) = go_idle(gw, Duration::from_secs(1), Duration::from_secs(600));
        assert!(log.contains("no room on the node"), "{log}");
        assert_eq!(spawns.load(std::sync::atomic::Ordering::SeqCst), 2, "a refusal at spawn is asked again too");

        // All of this box's child slots taken: asked again too, as one frees when a child ends.
        let (gw, spawns, _) = idle_gateway(Some("not started: this box may start at most 4 boxes (theirs included), and has used 4"), |_, _| None);
        let (_, log, _) = go_idle(gw, Duration::from_secs(1), Duration::from_secs(600));
        assert!(log.contains("no room on the node"), "{log}");
        assert_eq!(spawns.load(std::sync::atomic::Ordering::SeqCst), 2, "a full set of child slots is asked again");
    }

    #[test]
    fn a_wait_for_room_is_one_line_per_reason_and_says_how_long_it_was() {
        // mf-7n5: wicket refused the box for want of room every 30 s, and each refusal was a line
        // in the job's log. Now the phase is one line carrying the reason, said again only when the
        // reason changes (a node's free memory, a revoked node) or ten minutes pass; the line that
        // says it got room says how long it waited.
        let gateway = |run: String, refusals: Vec<&'static str>| {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let gw = format!("http://127.0.0.1:{}/mcp", server.server_addr().to_ip().unwrap().port());
            let spawns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let n = spawns.clone();
            std::thread::spawn(move || {
                for mut req in server.incoming_requests() {
                    let mut body = String::new();
                    std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                    let v: Value = serde_json::from_str(&body).unwrap();
                    let (err, text) = match v["params"]["name"].as_str().unwrap() {
                        "spawn" => {
                            let i = n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            match refusals.get(i) {
                                Some(why) => (true, format!("error: {why}")),
                                None => (false, format!("started {run}i{i}")),
                            }
                        }
                        "await_message" => {
                            std::thread::sleep(Duration::from_millis(100));
                            (false, "no message".to_string())
                        }
                        other => panic!("unexpected tool {other}"),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": err, "content": [{ "type": "text", "text": text }] } });
                    req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
                }
            });
            (gw, spawns)
        };
        // The reason changing says a second line, with each refusal's own detail.
        let (gw, spawns) = gateway(test_run_id(), vec!["no room on this node wicket-n2 for a 1g box: 2 GB free", "no room on this node wicket-n3 for a 1g box: the build nodes were revoked"]);
        let (_, log, _) = go_idle(gw, Duration::from_secs(1), Duration::from_secs(600));
        assert!(spawns.load(std::sync::atomic::Ordering::SeqCst) >= 3, "the test needs two refusals before room");
        assert_eq!(log.matches("no room on the node for the job's box yet").count(), 2, "one line per reason, not one per refusal: {log}");
        assert!(log.contains("2 GB free") && log.contains("the build nodes were revoked"), "each refusal's detail is visible: {log}");
        assert!(log.contains("got room for its job box at ") && log.contains("after waiting "), "the line that says it got room says how long it waited: {log}");
        // The same refusal again is not a new line.
        let same = "no room on this node wicket-n2 for a 1g box: 2 GB free";
        let (gw, spawns) = gateway(test_run_id(), vec![same, same, same]);
        let (_, log, _) = go_idle(gw, Duration::from_secs(1), Duration::from_secs(600));
        assert!(spawns.load(std::sync::atomic::Ordering::SeqCst) >= 4, "the test needs three refusals before room");
        assert_eq!(log.matches("no room on the node for the job's box yet").count(), 1, "one line while the reason is unchanged: {log}");
        assert!(log.contains("2 GB free"), "the unchanged reason is still visible: {log}");
    }

    #[test]
    fn no_room_is_seen_however_long_the_end_message() {
        // As wicket sends it: the cause after a long "from" block.
        let (gw, spawns, _) = idle_gateway(None, |i, run| {
            (i == 0).then(|| {
                let pad = "x".repeat(900);
                format!(r#"{{"message_id":"m-1","kind":"run_finished","from":{{"agent":"mf-ci-ci-rust","run":"{run}","pad":"{pad}"}},"status":"failed","cause":"its box didn't start: no room on this node for the box: memory"}}"#)
            })
        });
        let (_, log, _) = go_idle(gw, Duration::from_secs(1), Duration::from_secs(600));
        assert!(log.contains("no room on the node for the job's box yet"), "{log}");
        assert!(spawns.load(std::sync::atomic::Ordering::SeqCst) >= 2, "asked for a box again");
    }

    #[test]
    fn the_schedulers_refusal_is_no_room_too() {
        // As wicket answers a spawn with {"any": true} when no node may take the box (run 1307).
        assert!(no_room("starting the job's box: gateway spawn: not started: no node of this tenant may take this box now: local (5.0 vCPU, 6477 MiB free), ovh (no label ci (wanted ci=true))"));
        assert!(!no_room("starting the job's box: gateway spawn: not started: image not allowed"));
        assert!(no_room("starting the job's box: gateway spawn: not started: the ledger is busy: another wicket process (wicketd, the console, the reconciler or a run) held its write lock for longer than this one waits (5 s); try again (sqlite: database is locked)"), "wicket's busy ledger is asked again, not a failure");
        assert!(no_room("starting the job's box: gateway spawn: the control host is unreachable (the control host is unreachable): this needs it. Retry this call in a minute; if it was a wait (await_grant, await_message), call it again."), "wicket's unreachable control host is asked again, not a failure (run 4384)");
    }

    #[test]
    fn no_room_when_the_room_is_held_for_waiting_wakes() {
        // As wicket refused run 4650's box: the room is held for wakes that asked first, and
        // asks again once they have started.
        let refusal = "starting the job's box: gateway spawn: not started: the room that would take this box is held for 2 waiting wake(s) that asked for it first (...): ask again once they have started";
        assert!(no_room(refusal), "wicket's room held for waiting wakes is no room, not a job failure: {refusal}");
    }

    #[test]
    fn no_room_takes_none_of_the_jobs_time_and_too_long_a_wait_is_not_run_not_a_failure() {
        // mf-1t0: a 1 s job whose node never has room keeps asking (its time starts with its box),
        // and past the room wait (10 s in tests; 2 s was too short for a busy CI box, run 2308) it ends as an error, never as the job failing.
        let (gw, spawns, _) = idle_gateway(None, |_, run| {
            Some(format!(r#"{{"kind":"run_finished","run":"{run}","status":"failed","cause":"no room on this node for the box"}}"#))
        });
        let feed = Feed::start(0).unwrap();
        let boxdir = job_dir("true");
        let logdir = tempfile::tempdir().unwrap();
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(200), fetch: None, git: Default::default() };
        // A size of its own: jobs of one size queue for room together, and other tests use 1g/1.
        let c = Child { name: "mf-ci-test", image: None, memory: "999m", cpus: 9, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        let e = run(&r, &feed, &c, boxdir.path(), &logdir.path().join("log"), Duration::from_secs(1), None, None).unwrap_err();
        assert!(format!("{e:#}").contains("not run: no node had room"), "{e:#}");
        assert!(spawns.load(std::sync::atomic::Ordering::SeqCst) >= 2, "it asked again past its own 1 s timeout");
    }

    /// What one spawn of a test's gateway does: the node its answer names (None: an older
    /// wicket, naming none), the node its run_finished names, and whether its box ends without
    /// posting a status (an infrastructure failure, mf-30k).
    type BoxAsk = (Vec<String>, Vec<String>, Vec<String>, Option<String>);

    #[derive(Clone, Copy)]
    pub(crate) struct BoxPlan {
        pub(crate) spawn: Option<&'static str>,
        pub(crate) end: Option<&'static str>,
        pub(crate) fails: bool,
    }

    /// A gateway for the boxes one run starts: each spawn runs the bootstrap here, in a directory
    /// of its own, as its plan says. Every spawn's `avoid` and `only` are kept, so a test sees
    /// what mf asked for.
    pub(crate) fn box_gateway(feed: &Feed, base: std::path::PathBuf, plans: [BoxPlan; 2]) -> (String, Arc<Mutex<Vec<BoxAsk>>>) {
        box_gateway_refusing(feed, base, plans, None)
    }

    /// `box_gateway`, with its first spawn refused with `refusal` (mf-a0a's reserve fallback test).
    fn box_gateway_refusing(feed: &Feed, base: std::path::PathBuf, plans: [BoxPlan; 2], refusal: Option<&'static str>) -> (String, Arc<Mutex<Vec<BoxAsk>>>) {
        let mut refusal = refusal;
        let feed_port = feed.port;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let asks: Arc<Mutex<Vec<BoxAsk>>> = Arc::new(Mutex::new(vec![]));
        let a = asks.clone();
        let run_base = test_run_id();
        std::thread::spawn(move || {
            let (mut i, mut last, mut done) = (0usize, String::new(), Arc::new(AtomicBool::new(false)));
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let args = &v["params"]["arguments"];
                        let names = |k: &str| -> Vec<String> { args[k].as_array().into_iter().flatten().filter_map(|x| x.as_str()).map(str::to_string).collect() };
                        a.lock().unwrap().push((names("avoid"), names("only"), names("prefer"), args["zone"]["limits"]["memory_reserve"].as_str().map(str::to_string)));
                        if let Some(why) = refusal.take() {
                            let text = format!("error: {why}");
                            let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": true, "content": [{ "type": "text", "text": text }] } });
                            req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
                            continue;
                        }
                        let run = format!("{run_base}b{i}");
                        last = run.clone();
                        let cmd: Vec<String> = args["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                        let mut boot = BOOT.to_string();
                        if plans[i].fails {
                            let silent = boot.replace("curl -sSf --max-time 5 --noproxy '*' --data \"$code\" \"$u/exit\" >/dev/null", "true");
                            assert_ne!(silent, boot, "the status post is what a failing box leaves out");
                            boot = silent;
                        }
                        let mut argv = cmd[3..].to_vec();
                        let dir = base.join(format!("box{i}"));
                        std::fs::create_dir_all(&dir).unwrap();
                        argv[4] = dir.display().to_string();
                        let mut child = Command::new("bash").arg("-c").arg(boot).args(&argv).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                        let d = Arc::new(AtomicBool::new(false));
                        let d2 = d.clone();
                        std::thread::spawn(move || {
                            child.wait().unwrap();
                            d2.store(true, Ordering::SeqCst);
                        });
                        done = d;
                        let on = plans[i].spawn.map(|n| format!(" on node {n}")).unwrap_or_default();
                        i += 1;
                        format!("started {run}{on}")
                    }
                    "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(300));
                        let at = i.saturating_sub(1);
                        if plans[at].fails && done.load(Ordering::SeqCst) {
                            let node = plans[at].end.map(|n| format!(",\"node\":\"{n}\"")).unwrap_or_default();
                            format!(r#"{{"kind":"run_finished","run":"{last}"{node},"status":"failed","cause":"its box didn't start: node lost"}}"#)
                        } else {
                            "no message".into()
                        }
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), asks)
    }

    fn run_job(gw: String, feed: &Feed, root: &Path, dir: &Path, log: &Path) -> BoxEnd {
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        run_retrying(&r, feed, &c, dir, log, Duration::from_secs(30), None, None, root, |e, _| job_infrastructure(e)).unwrap()
    }

    /// One box, with no retry after it: how a box alone records its node (mf-30k).
    fn run_one(gw: String, feed: &Feed, dir: &Path, log: &Path) -> BoxEnd {
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        run(&r, feed, &c, dir, log, Duration::from_secs(30), None, None).unwrap()
    }

    #[test]
    fn a_boxs_node_is_kept_from_spawns_answer_or_its_end() {
        // spawn's answer names it (and then its run_finished need not).
        let feed = Feed::start(0).unwrap();
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (gw, _) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n2"), end: None, fails: true }, BoxPlan { spawn: None, end: None, fails: false }]);
        let dir = job_dir("true");
        let log = root.path().join("job.log");
        let end = run_one(gw, &feed, dir.path(), &log);
        assert_eq!(end.node.as_deref(), Some("n2"));
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("job box ") && text.contains(" on node n2"), "{text}");

        // An answer that names none (an older wicket): its run_finished does.
        let feed = Feed::start(0).unwrap();
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (gw, _) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: None, end: Some("n3"), fails: true }, BoxPlan { spawn: None, end: None, fails: false }]);
        let dir = job_dir("true");
        let log = root.path().join("job.log");
        let end = run_one(gw, &feed, dir.path(), &log);
        assert_eq!(end.node.as_deref(), Some("n3"));

        // Neither does: mf has no node to score or avoid.
        let feed = Feed::start(0).unwrap();
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (gw, _) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: None, end: None, fails: true }, BoxPlan { spawn: None, end: None, fails: false }]);
        let dir = job_dir("true");
        let end = run_one(gw, &feed, dir.path(), &root.path().join("job.log"));
        assert_eq!(end.node, None);
    }

    #[test]
    fn a_fetch_that_exited_0_and_sent_its_crates_is_no_failure_whatever_cargo_retried() {
        // 2026-12-10 07:39: cargo retried past a "spurious network error", exited 0 and sent its
        // crates, and the box was counted against its node and run again.
        let out = "warning: spurious network error (3 tries remaining): connection reset\n  Downloaded serde v1";
        assert_eq!(fetch_infrastructure(&Ended::Exited(0), out, true), None);
        assert!(fetch_infrastructure(&Ended::Exited(101), out, true).unwrap().contains("network errors"));
    }

    #[test]
    fn an_attempt_is_judged_on_what_it_wrote_not_the_attempt_before() {
        let d = tempfile::tempdir().unwrap();
        let log = d.path().join("job.log");
        std::fs::write(&log, "microforge: fetching\nerror: failed to download: connection refused\n").unwrap();
        let from = log_len(&log);
        std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(b"error: lockfile needs updating\n").unwrap();
        let second = log_since(&log, from);
        assert_eq!(second, "error: lockfile needs updating\n");
        assert_eq!(fetch_infrastructure(&Ended::Exited(101), &second, false).filter(|w| w.contains("network")), None, "the first attempt's network error isn't the second's");
    }

    #[test]
    fn a_run_finished_is_read_from_its_body_as_wicket_sends_it() {
        let m = |body: &str| format!(r#"{{"message_id":"m-01","kind":"run_finished","from":{{"agent":"mf-ci-x","zone":"mf.mf-ci-x.01","run":"run_01abc","id":"spiffe://wicket/t/t0/z/mf.mf-ci-x.01/{}"}},"body":{body}}}"#, "a".repeat(200));
        let oom = m(r#"{"status":"failed","cause":"oom","node":"n2"}"#);
        assert_eq!(job_infrastructure(&Ended::Box(oom.clone())), None, "an OOM under body is the job's own");
        assert_eq!(node_of_end(&oom).as_deref(), Some("n2"));
        assert_eq!(job_infrastructure(&Ended::Box(m(r#"{"status":"timeout","cause":null,"node":"n2"}"#))), None);
        let lost = m(r#"{"status":"failed","cause":"its box didn't start: node lost","node":"n2"}"#);
        let why = job_infrastructure(&Ended::Box(lost)).unwrap();
        assert_eq!(why, "its box ended without a status: status failed, cause its box didn't start: node lost", "the log line names the status and cause, not the sender's record");
    }

    #[test]
    fn only_a_boxs_own_end_is_infrastructure_a_failing_step_is_the_jobs() {
        assert_eq!(job_infrastructure(&Ended::Exited(3)), None, "a real exit code is the job's own");
        assert_eq!(job_infrastructure(&Ended::TimedOut), None, "the job's own timeout");
        assert!(job_infrastructure(&Ended::Exited(97)).unwrap().contains("job feed"), "mf's bootstrap couldn't reach the feed");
        assert_eq!(job_infrastructure(&Ended::Box("its box (run_01x) never fetched its payload within 30s of starting".into())).as_deref(), Some("its box never fetched its payload"));
        assert!(job_infrastructure(&Ended::Box("lost".into())).unwrap().contains("without a status"));
        // The job's own memory or time: the same anywhere, and not the node's fault.
        assert_eq!(job_infrastructure(&Ended::Box(r#"{"status":"failed","cause":"oom","exit_status":137}"#.into())), None);
        assert_eq!(job_infrastructure(&Ended::Box(r#"{"kind":"run_finished","node":"n1","status":"timeout","cause":null}"#.into())), None);
        assert!(job_infrastructure(&Ended::Box(r#"{"status":"failed","cause":"its box didn't start: no image"}"#.into())).is_some());

        assert_eq!(fetch_infrastructure(&Ended::Exited(0), "", true), None, "its crates came back");
        assert!(fetch_infrastructure(&Ended::Exited(0), "", false).unwrap().contains("sent no output"));
        let net = "error: failed to download from `https://index.crates.io/in/de/index`: spurious network error (2 tries)";
        assert!(fetch_infrastructure(&Ended::Exited(1), net, false).unwrap().contains("network errors"));
        assert_eq!(fetch_infrastructure(&Ended::Exited(101), "error: the lock file at Cargo.lock needs to be updated", false), None, "a bad lockfile is the checkout's");
        assert_eq!(fetch_infrastructure(&Ended::TimedOut, "connection timed out", false), None, "its own timeout, not an end without a status");
        assert!(fetch_infrastructure(&Ended::Box("lost".into()), "", false).unwrap().contains("without a status"));
        assert_eq!(fetch_infrastructure(&Ended::Box(r#"{"status":"failed","cause":"oom"}"#.into()), "", false), None);
    }

    #[test]
    fn an_infrastructure_failure_runs_the_job_once_more_on_another_node() {
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n1"), end: Some("n1"), fails: true }, BoxPlan { spawn: Some("n2"), end: None, fails: false }]);
        let dir = job_dir("true");
        let log = root.path().join("job.log");
        // What the failed box (or a test) left where its outputs go isn't the retry's.
        let (sent, out) = (root.path().join("publish.tar"), root.path().join("out.tar"));
        std::fs::write(&sent, "from the failed box").unwrap();
        std::fs::write(out.with_extension("toobig"), "").unwrap();
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        let end = run_retrying(&r, &feed, &c, dir.path(), &log, Duration::from_secs(30), Some(&sent), Some(&out), root.path(), |e, _| job_infrastructure(e)).unwrap();
        assert_eq!(end.ended, Ended::Exited(0), "the retry ran, and its status came back");
        assert!(!sent.exists() && !out.with_extension("toobig").exists(), "the failed box's outputs and marks went before the retry");
        assert_eq!(end.node.as_deref(), Some("n2"));
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("retried on n1: its box ended without a status"), "{text}");
        assert!(text.contains(" on node n1") && text.contains(" on node n2"), "both boxes' nodes are in the log: {text}");
        let a = asks.lock().unwrap();
        assert_eq!(a.len(), 2, "one retry, not more");
        assert!(a[0].0.is_empty(), "the first box had nothing to avoid: {:?}", a[0]);
        assert!(a[1].0.iter().any(|n| n == "n1"), "the retry avoids the node it failed on: {:?}", a[1]);
        assert!(crate::ci_nodes::suspects(root.path()).unwrap().is_empty(), "one failure isn't a suspect node");
    }

    #[test]
    fn a_packing_failure_is_mfs_own_setup_so_the_job_is_retried_once_and_then_runs() {
        // mf-cgr: "packing the job: tar: ./.mf-fetched.tar: file changed as we read it" ended the
        // job as its own failure, and the merge queue dropped 69 wicket candidates on it. Packing
        // is mf's setup, before the box starts: it is tried once more, and the log says so.
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: None, end: None, fails: false }, BoxPlan { spawn: None, end: None, fails: false }]);
        let dir = job_dir("true");
        fail_packing(dir.path(), 1, "tar: ./.mf-fetched.tar: file changed as we read it");
        let log = root.path().join("job.log");
        let end = run_job(gw, &feed, root.path(), dir.path(), &log);
        assert_eq!(end.ended, Ended::Exited(0), "the job ran on the retry, and passed");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("microforge: retried: mf's own setup failed: packing the job: tar: ./.mf-fetched.tar: file changed as we read it"), "{text}");
        assert_eq!(text.matches("microforge: retried").count(), 1, "retried once: {text}");
        assert_eq!(asks.lock().unwrap().len(), 1, "the one box that started was the retry's");
    }

    #[test]
    fn a_second_setup_failure_is_mfs_and_no_box_ever_starts() {
        // Its one retry went on mf's setup: a second failure is still mf's (mf-cgr), not the job's,
        // and is reported as it is. No box ever started, so there is no job to have failed.
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: None, end: None, fails: false }, BoxPlan { spawn: None, end: None, fails: false }]);
        let dir = job_dir("true");
        fail_packing(dir.path(), 2, "tar: ./.mf-fetched.tar: file changed as we read it");
        let log = root.path().join("job.log");
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None };
        let e = run_retrying(&r, &feed, &c, dir.path(), &log, Duration::from_secs(30), None, None, root.path(), |e, _| job_infrastructure(e)).unwrap_err();
        assert!(is_setup_failure(&e), "mf's own, not the job's: {e:#}");
        assert!(format!("{e:#}").starts_with("packing the job: tar: "), "{e:#}");
        let text = std::fs::read_to_string(&log).unwrap();
        assert_eq!(text.matches("microforge: retried: mf's own setup failed").count(), 1, "retried once, then reported: {text}");
        assert!(asks.lock().unwrap().is_empty(), "no box was ever spawned");
    }

    #[test]
    fn a_retry_with_no_node_to_avoid_says_so_and_a_second_failure_is_reported_as_any() {
        // An older wicket names no node: the retry can't avoid one, and says just why.
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: None, end: None, fails: true }, BoxPlan { spawn: None, end: None, fails: false }]);
        let dir = job_dir("true");
        let log = root.path().join("job.log");
        let end = run_job(gw, &feed, root.path(), dir.path(), &log);
        assert_eq!(end.ended, Ended::Exited(0));
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("microforge: retried: its box ended without a status"), "{text}");
        assert!(!text.contains("retried on"), "{text}");
        assert!(asks.lock().unwrap()[1].0.is_empty(), "nothing to avoid without a node");

        // Its second box fails the same way: that is the job's result, after one retry only.
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, _) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n1"), end: Some("n1"), fails: true }, BoxPlan { spawn: Some("n2"), end: Some("n2"), fails: true }]);
        let dir = job_dir("true");
        let log = root.path().join("job.log");
        let end = run_job(gw, &feed, root.path(), dir.path(), &log);
        assert!(matches!(end.ended, Ended::Box(_)), "{:?}", end.ended);
        let text = std::fs::read_to_string(&log).unwrap();
        assert_eq!(text.matches("microforge: retried").count(), 1, "retried once, then reported: {text}");
        assert!(text.contains("retried on n1:"), "{text}");
    }

    #[test]
    fn a_profiles_prefer_and_only_go_with_the_job_box_and_its_retry() {
        // A heavy job on the fast node (mf's own tests on home1, Alex 2026-12-10): wicket is asked
        // for it on the first box and on the retry after an infrastructure failure.
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n1"), end: Some("n1"), fails: true }, BoxPlan { spawn: Some("local"), end: None, fails: false }]);
        let dir = job_dir("true");
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        feed.offer_to_children(&r.gateway).unwrap();
        let (prefer, only) = (vec!["local".to_string()], vec!["local".to_string(), "ovh".to_string()]);
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes { prefer: &prefer, only: &only, ..Default::default() }, git: None, memory_reserve: None };
        let end = run_retrying(&r, &feed, &c, dir.path(), &root.path().join("job.log"), Duration::from_secs(30), None, None, root.path(), |e, _| job_infrastructure(e)).unwrap();
        assert_eq!(end.ended, Ended::Exited(0));
        let asks = asks.lock().unwrap().clone();
        assert_eq!(asks.len(), 2, "{asks:?}");
        for (avoid, o, p, _) in &asks {
            assert_eq!((o, p), (&only, &prefer), "{asks:?}");
            let _ = avoid;
        }
        assert_eq!(asks[1].0, ["n1"], "the retry still avoids the node that failed");
    }

    #[test]
    fn a_refused_memory_reserve_spawns_again_once_without_a_reserve() {
        // mf-a0a: run 4418's text. If mf's zone reserves more than a job's remembered mean, wicket
        // refuses the child before it starts. One line in the job log, then the box starts without
        // a reserve; a second refusal is not swallowed.
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let refusal = "starting the job's box: gateway spawn: not started: survive_parent is only for a child within your zone, and this one isn't: - memory_reserve 512m: less than this zone's 8g (a child reserves at least what its parent does, up to its own memory)";
        let (gw, asks) = box_gateway_refusing(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n1"), end: None, fails: false }, BoxPlan { spawn: None, end: None, fails: false }], Some(refusal));
        let dir = job_dir("true");
        let log = root.path().join("job.log");
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: Some(512) };
        let end = run(&r, &feed, &c, dir.path(), &log, Duration::from_secs(30), None, None).unwrap();
        assert_eq!(end.ended, Ended::Exited(0));
        let a = asks.lock().unwrap().clone();
        assert_eq!(a.len(), 2, "the refused spawn then the retry: {a:?}");
        assert_eq!(a[0].3.as_deref(), Some("512m"), "the first spawn asked for the job's reserve: {a:?}");
        assert_eq!(a[1].3, None, "the retry carried no memory_reserve: {a:?}");
        let text = std::fs::read_to_string(&log).unwrap();
        let said: Vec<&str> = text.lines().filter(|l| l.contains("memory_reserve")).collect();
        assert_eq!(said.len(), 1, "one log line for the refusal: {text}");
        assert!(said[0].contains("less than this zone's 8g") && said[0].contains("without a reserve"), "{text}");
    }

    #[test]
    fn every_spawn_avoids_the_nodes_that_are_suspect() {
        let root = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now().timestamp();
        for i in 0..3 {
            crate::ci_nodes::record_failure(root.path(), "n7", now - i).unwrap();
        }
        let (base, logs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n1"), end: None, fails: false }, BoxPlan { spawn: None, end: None, fails: false }]);
        let dir = job_dir("true");
        let end = run_job(gw, &feed, root.path(), dir.path(), &logs.path().join("job.log"));
        assert_eq!(end.ended, Ended::Exited(0));
        assert!(asks.lock().unwrap()[0].0.iter().any(|n| n == "n7"), "the suspect node is avoided");
    }

    #[test]
    fn a_canary_asks_only_for_its_node_and_a_pass_clears_it() {
        let root = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now().timestamp();
        for (node, i) in [("n2", 0), ("m2", 1)] {
            for k in 0..3 {
                crate::ci_nodes::record_failure(root.path(), node, now - i - k).unwrap();
            }
        }
        let (base, logs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n2"), end: Some("n2"), fails: false }, BoxPlan { spawn: None, end: None, fails: false }]);
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        assert!(canary(&r, &feed, "n2", None, "1g", 1, root.path()).unwrap(), "the canary passed on n2");
        let left = crate::ci_nodes::suspects(root.path()).unwrap();
        assert!(left.iter().all(|s| s.node != "n2"), "n2 is back in CI: {left:?}");
        assert!(left.iter().any(|s| s.node == "m2"), "the other suspect is still avoided: {left:?}");
        let a = asks.lock().unwrap();
        assert_eq!(a[0].1, ["n2"], "the box may only be placed on the node under test");
        assert!(a[0].0.iter().any(|n| n == "m2") && !a[0].0.iter().any(|n| n == "n2"), "the others are avoided, not its own: {:?}", a[0]);
        let _ = logs;
    }

    #[test]
    fn a_canary_waits_its_own_time_for_room_not_a_jobs() {
        // A node with no room refuses every spawn; a canary mustn't then wait a job's room time
        // (12 hours on a server) before the next suspect is tried.
        let root = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now().timestamp();
        for i in 0..3 {
            crate::ci_nodes::record_failure(root.path(), "n2", now - i).unwrap();
        }
        let base = tempfile::tempdir().unwrap();
        let feed = Feed::start(0).unwrap();
        let (gw, _) = capacity_gateway(feed.port, 0, base.path().to_path_buf());
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        feed.offer_to_children(&r.gateway).unwrap();
        let t0 = Instant::now();
        let e = canary(&r, &feed, "n2", None, "1g", 1, root.path()).unwrap_err();
        assert!(format!("{e:#}").contains("not run: no node had room"), "{e:#}");
        assert!(t0.elapsed() < Duration::from_secs(6), "a canary's wait for room is its own, not a job's: {:?}", t0.elapsed());
        assert_eq!(crate::ci_nodes::suspects(root.path()).unwrap().len(), 1, "a canary that never started doesn't clear the node");
    }

    #[test]
    fn a_canary_that_lands_on_another_node_does_not_clear_it() {
        let root = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now().timestamp();
        for i in 0..3 {
            crate::ci_nodes::record_failure(root.path(), "n2", now - i).unwrap();
        }
        let (base, _logs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        // An older wicket (it ignores `only`) placed it on n3, and says so.
        let (gw, _) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n3"), end: Some("n3"), fails: false }, BoxPlan { spawn: None, end: None, fails: false }]);
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default() };
        assert!(!canary(&r, &feed, "n2", None, "1g", 1, root.path()).unwrap(), "a box on n3 didn't test n2");
        assert_eq!(crate::ci_nodes::suspects(root.path()).unwrap().len(), 1, "n2 is still avoided");
    }

    /// A gate a test opens to hold a spawned box's answer: the spawn is recorded, then waits until
    /// the test has the other job where it wants it (mf-3i7's shared-fetch tests).
    pub(crate) struct SpawnGate {
        open: Mutex<bool>,
        opened: std::sync::Condvar,
    }

    impl SpawnGate {
        pub(crate) fn shut() -> SpawnGate {
            SpawnGate { open: Mutex::new(false), opened: std::sync::Condvar::new() }
        }
        pub(crate) fn open(&self) {
            *self.open.lock().unwrap() = true;
            self.opened.notify_all();
        }
        fn wait(&self) {
            let mut o = self.open.lock().unwrap();
            while !*o {
                o = self.opened.wait(o).unwrap();
            }
        }
    }

    /// A gateway for boxes that pass, each spawn counted: the real bootstrap runs as the box, with
    /// `bin` first on its PATH (a test's stand-ins for cargo or npm), so what comes back is what its
    /// script sends. `gate`, when a test gives one, holds each spawn's answer until it opens it.
    pub(crate) fn passing_gateway(feed: &Feed, base: std::path::PathBuf, bin: &Path, gate: Option<Arc<SpawnGate>>) -> (String, Arc<Mutex<Vec<String>>>) {
        let feed_port = feed.port;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let spawns: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let s = spawns.clone();
        let run_base = test_run_id();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        std::thread::spawn(move || {
            let mut i = 0usize;
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let args = &v["params"]["arguments"];
                        let run = format!("{run_base}b{i}");
                        s.lock().unwrap().push(run.clone());
                        let cmd: Vec<String> = args["command"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
                        let mut argv = cmd[3..].to_vec();
                        let dir = base.join(format!("box{i}"));
                        std::fs::create_dir_all(&dir).unwrap();
                        argv[4] = dir.display().to_string();
                        // Started off this thread, so another spawn can be answered while a gate
                        // holds this box: a second box a test didn't want shows up as a second spawn.
                        let (path, gate) = (path.clone(), gate.clone());
                        std::thread::spawn(move || {
                            if let Some(g) = &gate {
                                g.wait();
                            }
                            let mut child = Command::new("bash").arg("-c").arg(BOOT).args(&argv).env("PATH", &path).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                            child.wait().unwrap();
                        });
                        i += 1;
                        format!("started {run} on node n1")
                    }
                    "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(300));
                        "no message".into()
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), spawns)
    }

    /// Box directories whose packing a test makes fail, with how many times and why (mf-cgr): no
    /// test can make tar say "file changed as we read it" on purpose, so this stands in for it.
    static PACK_FAILS: Mutex<Vec<(std::path::PathBuf, usize, String)>> = Mutex::new(Vec::new());

    /// Makes packing fail the next `times` times for a box directory under `under` (a test's box,
    /// or the data root's work directory a job's box is made under).
    pub(crate) fn fail_packing(under: &std::path::Path, times: usize, why: &str) {
        PACK_FAILS.lock().unwrap().push((under.to_path_buf(), times, why.to_string()));
    }

    /// Whether a test made this box directory's packing fail, and why (mf-cgr).
    pub(crate) fn pack_refused(boxdir: &std::path::Path) -> Option<String> {
        let mut g = PACK_FAILS.lock().unwrap();
        let i = g.iter().position(|(under, n, _)| *n > 0 && boxdir.starts_with(under))?;
        g[i].1 -= 1;
        Some(g[i].2.clone())
    }

    #[test]
    fn ci_spawn_does_not_depend_on_ci() {
        let src = include_str!("ci_spawn.rs");
        let needle = concat!("crate::ci", "::");
        assert!(!src.contains(needle), "ci_spawn.rs must not reach back into ci.rs (mf-3s4)");
    }
}
