//! A job's marked log lines (mf-h97j): annotations a job reports while it runs.
//!
//! Each job attempt gets a random marker in `MF_MARK`. A whole log line of the form
//!
//! ```text
//! ::<MF_MARK> <kind>[ <key>=<value>]*::<message>
//! ```
//!
//! is a mark: `test-failed` (keys `test`, required, `classname`, `file`, `line`), `error`,
//! `warning` or `notice` (keys `file`, `line`, `title`, `gate`; a message), `progress` (keys
//! `n`, required, and `total`), or `waiting` (key `until`, required, in unix seconds; a message
//! saying what the job waits for, which the queue page and `mf queue` show until then, mf-pg06.8). Values escape `%`, CR, LF, space and `:` as `%25`, `%0D`, `%0A`,
//! `%20` and `%3A`; the message escapes `%`, CR and LF. Unknown keys are ignored; an unknown kind,
//! a missing required key, a bad escape or a line over 8 KiB makes the line ignored (named in the
//! job's log at its end). A line with another marker, or not at column 0, is ordinary output, so
//! output that echoes a log can't forge one.
//!
//! mf tails each running job's log (one thread for every job, not one each), records what failed
//! so far and the progress on the job in its CI note, and tells the branch's owner (`ci_running`),
//! debounced so a burst makes one notice. At the job's end its marks become annotations beside
//! `annotations.jsonl` and its JUnit report's. The verdict stays the job's exit code.
//!
//! The marker stays in the log on disk (the job's end and a restart's adoption read it), but a
//! served log (`mf ci log`, the live stream) shows a placeholder of the same length in its place.
//! After a restart an adopted job's log is read again from its start, so what was already told is
//! told again once.

use crate::base::{LiveJob, LiveTest};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const ENV: &str = "MF_MARK";
/// The longest a marked line may be.
pub const LINE_MAX: usize = 8 << 10;
/// The most errors a live report lists (the final annotations keep up to ANNOTATIONS_MAX).
const LIVE_ERRORS_MAX: usize = 20;
const LIVE_TESTS_MAX: usize = 100;
/// How often the watcher reads the logs, and the most it reads of one per tick.
const TICK: Duration = Duration::from_millis(500);
const READ_MAX: u64 = 1 << 20;
/// A burst of failures makes one notice: sent once none came for QUIET, or MAX_WAIT after the
/// first unsent one.
const QUIET: Duration = Duration::from_secs(2);
const MAX_WAIT: Duration = Duration::from_secs(10);
/// Progress alone updates the note at most this often, and tells nobody: each is a notes commit.
const PROGRESS_EVERY: Duration = Duration::from_secs(60);
/// How long a job's marker is kept in mf.db (for a restart that adopts its box).
const KEEP_S: i64 = 7 * 24 * 3600;

/// A fresh marker: 32 lowercase hex characters.
pub fn new_mark() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

pub(crate) fn setup(c: &rusqlite::Connection) -> rusqlite::Result<()> {
    c.execute_batch("CREATE TABLE IF NOT EXISTS job_marks (log TEXT PRIMARY KEY, mark TEXT NOT NULL, at INTEGER NOT NULL)")
}

/// Keeps job log `log`'s marker, so its end (or a restart's adoption of its box) reads its marks.
pub fn remember(root: &Path, log: &Path, mark: &str) -> anyhow::Result<()> {
    let c = crate::store::open(root)?;
    let at = chrono::Utc::now().timestamp();
    c.execute(
        "INSERT INTO job_marks (log, mark, at) VALUES (?1, ?2, ?3) ON CONFLICT(log) DO UPDATE SET mark = excluded.mark, at = excluded.at",
        rusqlite::params![log.display().to_string(), mark, at],
    )?;
    c.execute("DELETE FROM job_marks WHERE at < ?1", rusqlite::params![at - KEEP_S])?;
    Ok(())
}

/// Job log `log`'s marker, if it had one.
pub fn mark_of(root: &Path, log: &Path) -> Option<String> {
    use rusqlite::OptionalExtension;
    let c = crate::store::open(root).ok()?;
    c.query_row("SELECT mark FROM job_marks WHERE log = ?1", [log.display().to_string()], |r| r.get(0)).optional().ok().flatten()
}

/// What a served log shows in place of a job's marker (mf-h97j review): as long as it, so byte
/// offsets and lengths stay as they are on disk.
fn placeholder(len: usize) -> Vec<u8> {
    let mut p = b"MF_MARK".to_vec();
    p.resize(len.max(p.len()), b'.');
    p.truncate(len);
    p
}

/// Hides `mark` in `buf`, the bytes of the log at `path` from offset `at`: every byte of an
/// occurrence that overlaps `buf`, one split across two reads too (the bytes around `buf` are read
/// from the file), becomes the placeholder's byte at the same place.
pub fn redact(path: &Path, at: u64, buf: &mut [u8], mark: &str) {
    use std::os::unix::fs::FileExt;
    let m = mark.len();
    if m == 0 || buf.is_empty() {
        return;
    }
    let before_at = at.saturating_sub(m as u64 - 1);
    let mut before = vec![0u8; (at - before_at) as usize];
    let mut after = vec![0u8; m - 1];
    let (nb, na) = match std::fs::File::open(path) {
        Ok(f) => (f.read_at(&mut before, before_at).unwrap_or(0), f.read_at(&mut after, at + buf.len() as u64).unwrap_or(0)),
        Err(_) => (0, 0),
    };
    // Bytes the file didn't give (a short read) can't be part of a match: start after them.
    let before = &before[..nb];
    let start = at - nb as u64;
    let mut window = Vec::with_capacity(before.len() + buf.len() + na);
    window.extend_from_slice(before);
    window.extend_from_slice(buf);
    window.extend_from_slice(&after[..na]);
    let ph = placeholder(m);
    let mut i = 0;
    while let Some(k) = window[i..].windows(m).position(|w| w == mark.as_bytes()) {
        let o = start + (i + k) as u64;
        for (j, b) in ph.iter().enumerate() {
            let pos = o + j as u64;
            if pos >= at && pos < at + buf.len() as u64 {
                buf[(pos - at) as usize] = *b;
            }
        }
        i += k + 1;
    }
}

/// How many of `buf`'s last bytes could be the start of `mark` (fewer than all of it): a stream
/// holds them back until it knows (mf-h97j review: a marker split across two events).
pub fn held_back(buf: &[u8], mark: &str) -> usize {
    let m = mark.as_bytes();
    (1..m.len().min(buf.len() + 1)).rev().find(|&k| buf.ends_with(&m[..k])).unwrap_or(0)
}

/// One marked line.
#[derive(Debug, Clone, PartialEq)]
pub enum Mark {
    TestFailed { test: String, classname: Option<String>, file: Option<String>, line: Option<u64>, message: String },
    /// An annotation, as `annotations.jsonl` has it (checked).
    Annotation(serde_json::Value),
    Progress { n: u64, total: Option<u64> },
    /// The job waits for something until then, and says what (mf-pg06.8).
    Waiting { until: i64, why: String },
}

fn unescape(s: &str) -> Result<String, String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s.get(i + 1..i + 3).filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit())).ok_or_else(|| format!("bad escape at byte {i}"))?;
            out.push(u8::from_str_radix(hex, 16).map_err(|e| e.to_string())?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "not UTF-8 once unescaped".to_string())
}

/// Line `line`'s mark under marker `mark`: None when it is ordinary output, an error when it is
/// marked but wrong.
pub fn parse_line(line: &str, mark: &str) -> Option<Result<Mark, String>> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let rest = line.strip_prefix("::")?.strip_prefix(mark)?.strip_prefix(' ')?;
    if mark.is_empty() {
        return None;
    }
    Some(parse_rest(line.len(), rest))
}

fn parse_rest(len: usize, rest: &str) -> Result<Mark, String> {
    if len > LINE_MAX {
        return Err(format!("over {} KiB", LINE_MAX >> 10));
    }
    let (head, message) = rest.split_once("::").ok_or("no '::' before its message")?;
    let message = unescape(message)?;
    let mut words = head.split(' ').filter(|w| !w.is_empty());
    let kind = words.next().ok_or("no kind")?;
    let keys = parse_keys(words)?;
    let num = |k: &str| -> Result<Option<u64>, String> { keys.get(k).map(|v| v.parse::<u64>().map_err(|_| format!("{k}: not a number"))).transpose() };
    match kind {
        "test-failed" => test_failed(&keys, num("line")?, message),
        "error" | "warning" | "notice" => {
            let mut a = serde_json::json!({ "level": kind, "message": message });
            for k in ["file", "title", "gate"] {
                if let Some(v) = keys.get(k) {
                    a[k] = serde_json::json!(v);
                }
            }
            if let Some(l) = num("line")? {
                a["line"] = serde_json::json!(l);
            }
            crate::ci::check_annotation(&a.to_string()).map(Mark::Annotation)
        }
        "progress" => Ok(Mark::Progress { n: num("n")?.ok_or("progress needs n=")?, total: num("total")? }),
        "waiting" => {
            let until = num("until")?.and_then(|u| i64::try_from(u).ok()).ok_or("waiting needs until=, unix seconds")?;
            let why: String = message.split_whitespace().collect::<Vec<_>>().join(" ").trim_end_matches('.').chars().take(200).collect();
            if why.is_empty() {
                return Err("waiting needs a message: what it waits for".into());
            }
            Ok(Mark::Waiting { until, why })
        }
        other => Err(format!("unknown kind {other:?}")),
    }
}

fn parse_keys<'a>(words: impl Iterator<Item = &'a str>) -> Result<std::collections::HashMap<String, String>, String> {
    let mut keys = std::collections::HashMap::new();
    for w in words {
        let (k, v) = w.split_once('=').ok_or_else(|| format!("{w:?} is not key=value"))?;
        if k.is_empty() || !k.bytes().all(|c| c.is_ascii_lowercase() || c == b'_') {
            return Err(format!("bad key {k:?}"));
        }
        if keys.insert(k.to_string(), unescape(v)?).is_some() {
            return Err(format!("key {k} twice"));
        }
    }
    Ok(keys)
}

fn test_failed(keys: &std::collections::HashMap<String, String>, line: Option<u64>, message: String) -> Result<Mark, String> {
    let test = keys.get("test").cloned().filter(|t| !t.is_empty()).ok_or("test-failed needs test=")?;
    let classname = keys.get("classname").cloned().filter(|c| !c.is_empty());
    if [Some(&test), classname.as_ref()].into_iter().flatten().any(|v| v.chars().any(char::is_control) || v.len() > 1024) {
        return Err("test, classname: one line of at most 1 KiB".into());
    }
    let file = keys.get("file").cloned();
    if file.as_ref().is_some_and(|f| f.len() > 1024 || f.starts_with('/') || f.split('/').any(|p| p == "..") || f.chars().any(char::is_control)) {
        return Err("file: a path in the checkout".into());
    }
    if line == Some(0) {
        return Err("line: a number from 1".into());
    }
    Ok(Mark::TestFailed { test, classname, file, line, message })
}

/// What a job's marks have said so far.
#[derive(Debug, Default, Clone)]
pub struct Marks {
    pub tests: Vec<Mark>,
    pub annotations: Vec<serde_json::Value>,
    pub progress: Option<(u64, Option<u64>)>,
    /// The last `waiting` mark: until when, and for what.
    pub waiting: Option<(i64, String)>,
    pub wrong: Vec<String>,
}

impl Marks {
    /// Adds one log line: whether it was a new failure or error (worth telling).
    pub fn add_line(&mut self, line: &str, mark: &str, n: usize) -> bool {
        match parse_line(line, mark) {
            None => false,
            Some(Err(e)) => {
                if self.wrong.len() < 20 {
                    self.wrong.push(format!("marked line {n}: {e}"));
                }
                false
            }
            Some(Ok(Mark::Progress { n, total })) => {
                self.progress = Some((n, total));
                false
            }
            Some(Ok(Mark::Waiting { until, why })) => {
                self.waiting = Some((until, why));
                false
            }
            Some(Ok(m @ Mark::TestFailed { .. })) => {
                let key = |m: &Mark| match m {
                    Mark::TestFailed { test, classname, .. } => (classname.clone(), test.clone()),
                    _ => (None, String::new()),
                };
                if self.tests.iter().any(|t| key(t) == key(&m)) || self.tests.len() + self.annotations.len() >= crate::ci::ANNOTATIONS_MAX {
                    return false;
                }
                self.tests.push(m);
                true
            }
            Some(Ok(Mark::Annotation(a))) => {
                if self.tests.len() + self.annotations.len() >= crate::ci::ANNOTATIONS_MAX {
                    return false;
                }
                let error = a["level"] == "error";
                self.annotations.push(a);
                error
            }
        }
    }

    /// A whole log's marks.
    #[cfg(test)]
    pub fn of_text(text: &str, mark: &str) -> Marks {
        let mut m = Marks::default();
        for (i, l) in text.lines().enumerate() {
            m.add_line(l, mark, i + 1);
        }
        m
    }

    /// The final annotations: failed tests as errors (as a JUnit failure's, checked as
    /// annotations.jsonl's are), each saying whether it is a failed test, then the rest.
    pub fn final_annotations(&self) -> Vec<(serde_json::Value, bool)> {
        let mut out = vec![];
        for t in &self.tests {
            if let Mark::TestFailed { test, classname, file, line, message } = t {
                let label = crate::ci::test_label(classname.as_deref(), test);
                let place = match (file, line) {
                    (Some(f), Some(l)) => format!(" at {f}:{l}"),
                    (Some(f), None) => format!(" at {f}"),
                    _ => String::new(),
                };
                let why = message.lines().map(str::trim).filter(|l| !l.is_empty()).take(5).collect::<Vec<_>>().join("\n");
                // One line of at most TITLE_MAX characters, the name cut to fit.
                let room = crate::ci::TITLE_MAX - "test  failed".len();
                let short = if label.chars().count() > room { format!("{}…", label.chars().take(room - 1).collect::<String>()) } else { label.clone() };
                let mut a = serde_json::json!({
                    "level": "error", "gate": "tests", "title": format!("test {short} failed"),
                    "message": if why.is_empty() { format!("test {label} failed{place}") } else { format!("test {label} failed{place}: {}", why.chars().take(1000).collect::<String>()) },
                });
                if let Some(f) = file {
                    a["file"] = serde_json::json!(f);
                }
                if let Some(l) = line {
                    a["line"] = serde_json::json!(l);
                }
                if let Ok(a) = crate::ci::check_annotation(&a.to_string()) {
                    out.push((a, true));
                }
            }
        }
        out.extend(self.annotations.iter().map(|a| (a.clone(), false)));
        out
    }

    /// What the CI note shows of a running job.
    pub fn live(&self) -> LiveJob {
        LiveJob {
            failed: self
                .tests
                .iter()
                .take(LIVE_TESTS_MAX)
                .filter_map(|t| match t {
                    Mark::TestFailed { test, classname, file, line, .. } => Some(LiveTest { test: test.clone(), classname: classname.clone(), file: file.clone(), line: *line }),
                    _ => None,
                })
                .collect(),
            errors: self.annotations.iter().filter(|a| a["level"] == "error").take(LIVE_ERRORS_MAX).map(|a| a["title"].as_str().or(a["message"].as_str()).unwrap_or("").chars().take(200).collect()).collect(),
            progress_n: self.progress.map(|p| p.0),
            progress_total: self.progress.and_then(|p| p.1),
            waiting: self.waiting.clone().map(|(until, why)| crate::base::LiveWait { until, why }),
        }
    }
}

/// A finished job's marks, from its whole log.
pub fn of_log(root: &Path, log: &Path) -> Option<Marks> {
    use std::io::{BufRead as _, Read as _};
    let mark = mark_of(root, log)?;
    // Of a job run again, only its latest attempt's (mf-9sp4). By bytes of the file (output need
    // not be UTF-8); lines are still numbered as the whole log's.
    let mut r = std::io::BufReader::new(std::fs::File::open(log).ok()?);
    let (mut left, mut before) = (crate::ci_spawn::attempt_start(log), 0);
    while left > 0 {
        let chunk = r.fill_buf().ok()?;
        if chunk.is_empty() {
            break;
        }
        let n = chunk.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        before += chunk[..n].iter().filter(|b| **b == b'\n').count();
        r.consume(n);
        left -= n as u64;
    }
    let mut bytes = Vec::new();
    r.take(64 << 20).read_to_end(&mut bytes).ok()?;
    let mut m = Marks::default();
    for (i, l) in String::from_utf8_lossy(&bytes).lines().enumerate() {
        m.add_line(l, &mark, before + i + 1);
    }
    Some(m)
}

/// What a running job's watcher calls with its live report, on a thread of its own (a slow note
/// write holds up no other job's): `tell` when it has news to tell (failures or errors since the
/// last time), else only to update the note (progress). It answers whether the job is still
/// there to report on; once not, its watch goes.
pub type OnLive = Box<dyn Fn(LiveJob, bool) -> bool + Send + Sync>;

struct Watch {
    log: PathBuf,
    mark: String,
    offset: u64,
    lines: usize,
    partial: Vec<u8>,
    marks: Marks,
    news_since: Option<Instant>,
    last_news: Instant,
    progress_said: Option<(u64, Option<u64>)>,
    waiting_said: Option<(i64, String)>,
    progress_at: Instant,
    on_live: std::sync::Arc<OnLive>,
    /// A call of on_live under way (one at a time; the next one carries the latest report), and
    /// whether one said the job is gone.
    busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
    gone: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// The running jobs whose logs the watcher tails (mf-h97j).
static WATCHES: Mutex<Vec<Watch>> = Mutex::new(Vec::new());
/// Whether the watcher's thread has started.
static WATCHER: std::sync::Once = std::sync::Once::new();

/// Tails job log `log` for marks under `mark` until `unwatch`.
pub fn watch(log: &Path, mark: &str, on_live: OnLive) {
    let now = Instant::now();
    let mut w = WATCHES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    w.retain(|x| x.log != log);
    w.push(Watch { log: log.to_path_buf(), mark: mark.into(), offset: 0, lines: 0, partial: vec![], marks: Marks::default(), news_since: None, last_news: now, progress_said: None, waiting_said: None, progress_at: now, on_live: std::sync::Arc::new(on_live), busy: Default::default(), gone: Default::default() });
    drop(w);
    WATCHER.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("mf-marks".into()).spawn(|| {
            loop {
                std::thread::sleep(TICK);
                // A panic in one tick (a log it can't read) leaves the watcher running.
                if std::panic::catch_unwind(tick).is_err() {
                    eprintln!("mf ci: the marked-line watcher's tick panicked; it goes on");
                }
            }
        }) {
            eprintln!("mf ci: starting the marked-line watcher: {e}");
        }
    });
}

/// Whether `log` is tailed now.
#[cfg(test)]
fn watching(log: &Path) -> bool {
    WATCHES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().any(|w| w.log == log)
}

/// What `log`'s watch has gathered was an earlier attempt's: it reads on from `from` (mf-9sp4).
pub fn restart(log: &Path, from: u64) {
    for w in WATCHES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter_mut().filter(|w| w.log == log) {
        w.offset = from;
        w.partial.clear();
        w.marks = Marks::default();
        w.news_since = None;
    }
}

/// Stops tailing `log`.
pub fn unwatch(log: &Path) {
    WATCHES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|x| x.log != log);
}

fn read_new(w: &mut Watch) {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(&w.log) else { return };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    // A log written again from the start (a retried box) is read again from the start.
    if len < w.offset {
        w.offset = 0;
        w.partial.clear();
    }
    if len == w.offset || f.seek(SeekFrom::Start(w.offset)).is_err() {
        return;
    }
    let mut buf = Vec::new();
    if f.take(READ_MAX).read_to_end(&mut buf).is_err() {
        return;
    }
    w.offset += buf.len() as u64;
    for chunk in buf.split_inclusive(|b| *b == b'\n') {
        if !chunk.ends_with(b"\n") {
            // A line not ended yet; one past the limit is no mark, and isn't kept whole.
            if w.partial.len() + chunk.len() <= LINE_MAX + 2 {
                w.partial.extend_from_slice(chunk);
            } else {
                w.partial = b"\0".to_vec();
            }
            continue;
        }
        let mut line = std::mem::take(&mut w.partial);
        line.extend_from_slice(&chunk[..chunk.len() - 1]);
        w.lines += 1;
        if line.first() == Some(&0) {
            continue;
        }
        if w.marks.add_line(&String::from_utf8_lossy(&line), &w.mark, w.lines) {
            w.news_since.get_or_insert_with(Instant::now);
            w.last_news = Instant::now();
        }
    }
}

/// Clears a watch's busy flag when its call ends, however it ends.
struct Idle(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for Idle {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

fn tick() {
    use std::sync::atomic::Ordering::SeqCst;
    type Call = (std::sync::Arc<OnLive>, LiveJob, bool, Idle, std::sync::Arc<std::sync::atomic::AtomicBool>);
    let mut calls: Vec<Call> = vec![];
    {
        let mut ws = WATCHES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // A job whose run is gone without a verdict reports nothing more.
        ws.retain(|w| !w.gone.load(SeqCst));
        let now = Instant::now();
        for w in ws.iter_mut() {
            read_new(w);
            let tell = w.news_since.is_some_and(|s| now.duration_since(w.last_news) >= QUIET || now.duration_since(s) >= MAX_WAIT);
            let progress = w.marks.progress != w.progress_said && now.duration_since(w.progress_at) >= PROGRESS_EVERY;
            // One call at a time per job: what this one would say waits for the next tick.
            // What a job waits for is on its note at once: somebody may be asking.
            let waits = w.marks.waiting != w.waiting_said;
            if !(tell || progress || waits) || w.busy.swap(true, SeqCst) {
                continue;
            }
            if tell {
                w.news_since = None;
            }
            w.progress_said = w.marks.progress;
            w.waiting_said = w.marks.waiting.clone();
            w.progress_at = now;
            calls.push((w.on_live.clone(), w.marks.live(), tell, Idle(w.busy.clone()), w.gone.clone()));
        }
    }
    for (f, live, tell, idle, gone) in calls {
        let spawned = std::thread::Builder::new().name("mf-marks-live".into()).spawn(move || {
            let _idle = idle;
            if !f(live, tell) {
                gone.store(true, SeqCst);
            }
        });
        if let Err(e) = spawned {
            eprintln!("mf ci: reporting a running job's marks: {e}; the next tick tries again");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn a_marked_line_parses_by_its_kind_and_anything_else_is_ordinary_output() {
        let p = |l: &str| parse_line(l, M);
        // The first '::' ends the keys: an unescaped ':' in a value cuts it there.
        assert!(matches!(p(&format!("::{M} test-failed test=a::b")).unwrap().unwrap(), Mark::TestFailed { ref test, ref message, .. } if test == "a" && message == "b"));
        assert_eq!(
            p(&format!("::{M} test-failed test=a%3A%3Ab classname=pkg file=src/lib.rs line=8::boom%0Asecond%25\r")).unwrap().unwrap(),
            Mark::TestFailed { test: "a::b".into(), classname: Some("pkg".into()), file: Some("src/lib.rs".into()), line: Some(8), message: "boom\nsecond%".into() }
        );
        assert_eq!(p(&format!("::{M} progress n=3 total=10 extra=x::")).unwrap().unwrap(), Mark::Progress { n: 3, total: Some(10) }, "unknown keys are ignored");
        let a = p(&format!("::{M} warning file=src/a.rs line=2 title=slow%20test::took 3s :: really")).unwrap().unwrap();
        assert_eq!(a, Mark::Annotation(serde_json::json!({ "level": "warning", "message": "took 3s :: really", "file": "src/a.rs", "line": 2, "title": "slow test" })));
        // Ordinary output: no marker, another marker, not at column 0, an empty marker.
        assert_eq!(p("::error file=a.rs::x"), None);
        assert_eq!(p(&format!("::{} error::x", "f".repeat(32))), None);
        assert_eq!(p(&format!(" ::{M} error::x")), None);
        assert_eq!(parse_line(":: error::x", ""), None);
        // Marked but wrong: named, never taken.
        for bad in [format!("::{M} bogus::x"), format!("::{M} test-failed file=a.rs::x"), format!("::{M} error::%zz"), format!("::{M} error file=/etc/passwd::x"), format!("::{M} progress n=-1::"), format!("::{M} error::{}", "x".repeat(LINE_MAX))] {
            assert!(p(&bad).unwrap().is_err(), "{bad}");
        }
    }

    #[test]
    fn a_waiting_mark_says_on_the_live_report_what_the_job_waits_for_and_until_when() {
        // mf-pg06.8: a deploy script's wait, which mf can't know otherwise.
        let log = format!("::{M} waiting until=1798290000::one  deploy per 30 minutes.\n::{M} waiting until=1798290600::room on home1\n");
        let m = Marks::of_text(&log, M);
        assert_eq!(m.live().waiting.map(|w| (w.until, w.why)), Some((1798290600, "room on home1".to_string())), "the last one stands");
        assert!(m.final_annotations().is_empty() && m.wrong.is_empty(), "{:?}", m.wrong);
        for bad in [format!("::{M} waiting::room"), format!("::{M} waiting until=soon::room"), format!("::{M} waiting until=1798290000::")] {
            assert!(parse_line(&bad, M).unwrap().is_err(), "{bad}");
        }
        assert_eq!(parse_line(&format!("::{M} waiting until=1798290000::a.\tb"), M).unwrap().unwrap(), Mark::Waiting { until: 1798290000, why: "a. b".into() });
    }

    #[test]
    fn marks_become_live_reports_and_final_annotations() {
        let log = format!(
            "x\n::{M} progress n=1 total=3::\n::{M} test-failed test=t1 classname=pkg file=src/a.rs line=3::boom\n::{M} test-failed test=t1 classname=pkg::again\n::{M} error title=lint::bad thing\n::{M} nope::\n::{} test-failed test=forged::\n"
            , "f".repeat(32)
        );
        let m = Marks::of_text(&log, M);
        let live = m.live();
        assert_eq!((live.failed.len(), live.failed[0].test.as_str(), live.errors.clone(), live.progress_n, live.progress_total), (1, "t1", vec!["lint".to_string()], Some(1), Some(3)), "{live:?}");
        let a: Vec<serde_json::Value> = m.final_annotations().into_iter().map(|(a, _)| a).collect();
        assert_eq!(a.len(), 2, "{a:?}");
        assert_eq!((a[0]["title"].as_str(), a[0]["file"].as_str(), a[0]["line"].as_u64(), a[0]["gate"].as_str()), (Some("test pkg::t1 failed"), Some("src/a.rs"), Some(3), Some("tests")));
        assert!(a[0]["message"].as_str().unwrap().contains("boom"));
        assert_eq!(a[1]["level"], "error");
        assert_eq!(m.wrong.len(), 1, "the unknown kind is named: {:?}", m.wrong);
    }

    #[test]
    fn a_marked_failure_mid_run_tells_the_owner_once_and_shows_before_the_job_ends() {
        let f = crate::testfx::fx();
        let (url, got) = crate::testfx::fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n[ci]\nsandbox = \"none\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", crate::wake::WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        let branch = "agent/mf-9-live";
        crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), "dev1").unwrap();
        let go = f.d.path().join("go");
        // A burst of two failures, a forged line, a line with no marker, progress; then the job
        // waits for the test to let it end.
        let workflow = format!(
            r#"jobs:
  test:
    runs-on: default
    steps:
      - run: |
          echo "::$MF_MARK progress n=1 total=4::"
          echo "::$MF_MARK test-failed test=t1 classname=pkg file=src/a.rs line=3::boom"
          echo "::$MF_MARK error title=lint::bad thing"
          echo "::$MF_MARK warning title=dup file=src/a.rs line=3::first"
          echo "::$MF_MARK warning title=dup file=src/a.rs line=9::second"
          echo "::ffffffffffffffffffffffffffffffff test-failed test=forged::x"
          echo "::error test-failed test=unmarked::x"
          while [ ! -e {go} ]; do sleep 0.1; done
          exit 1
"#,
            go = go.display()
        );
        let sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", &workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        let forge = f.forge.clone();
        let running = std::thread::spawn(move || crate::ci::run_commit(&forge, &job, None).unwrap());
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        let b = &sent[0]["body"];
        assert_eq!(sent[0]["to"], "spiffe://t/z/wicket-dev/a/dev1", "{sent:?}");
        assert_eq!((b["kind"].as_str(), b["branch"].as_str(), b["sha"].as_str(), b["job"].as_str()), (Some("ci_running"), Some(branch), Some(sha.as_str()), Some("ci/test")), "{b}");
        assert_eq!(b["failed"], serde_json::json!([{ "test": "t1", "classname": "pkg", "file": "src/a.rs", "line": 3 }]), "only the marked failure: {b}");
        assert_eq!(b["errors"], serde_json::json!(["lint"]), "{b}");
        assert_eq!(b["progress"], serde_json::json!({ "n": 1, "total": 4 }), "{b}");
        let mark = mark_of(&f.forge.root.dir, &crate::ci::log_file(&f.forge.root.logs_dir().join("r"), b["run"].as_u64().unwrap(), Some("ci/test"))).unwrap();
        assert!(!sent[0].to_string().contains(&mark), "the notice never carries the marker");
        // The note shows it while the job still runs.
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(note.jobs[0].status, "running", "{note:?}");
        let live = note.jobs[0].live.clone().expect("a live report on the running job");
        assert_eq!((live.failed.len(), live.failed[0].test.as_str(), live.progress_n), (1, "t1", Some(1)), "{live:?}");
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(got.lock().unwrap().len(), 1, "a burst is one notice: {:?}", got.lock().unwrap());
        std::fs::write(&go, "").unwrap();
        running.join().unwrap();
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!((note.status.as_str(), note.jobs[0].live.is_none()), ("fail", true), "the verdict is the exit code; the live report goes: {note:?}");
        // Its final annotations come from the marked lines, never the forged or unmarked ones.
        let ann = f.forge.ci_annotations("r", &sha).unwrap();
        let list = ann["jobs"]["ci/test"]["annotations"].as_array().cloned().unwrap_or_default();
        let titles: Vec<&str> = list.iter().filter_map(|a| a["title"].as_str()).collect();
        assert_eq!(titles, vec!["test pkg::t1 failed", "lint", "dup", "dup"], "two marks with one title are both kept: {ann}");
        assert!(!ann.to_string().contains("forged") && !ann.to_string().contains("unmarked"), "{ann}");
        // The served log hides the marker: its marked lines show MF_MARK in its place.
        let (mut stream, len) = f.forge.run_log_stream("r", note.run, Some("ci/test")).unwrap();
        let mut served = String::new();
        std::io::Read::read_to_string(&mut stream, &mut served).unwrap();
        assert_eq!(served.len() as u64, len, "the same length as on disk");
        assert!(!served.contains(&mark) && served.contains("::MF_MARK......................... test-failed test=t1"), "{served}");
        // And so does the live stream (SSE), from any offset.
        for from in [0, 40] {
            let mut tail = crate::logstream::open(&f.forge, "r", note.run, "ci/test", &sha, from).unwrap();
            let mut events = String::new();
            std::io::Read::read_to_string(&mut tail, &mut events).unwrap();
            assert!(events.contains("event: end") && !events.contains(&mark) && events.contains("MF_MARK"), "{events}");
        }
        let disk = std::fs::read_to_string(crate::ci::log_file(&f.forge.root.logs_dir().join("r"), note.run, Some("ci/test"))).unwrap();
        assert!(disk.contains(&mark), "kept on disk, for the job's end and adoption");
    }

    #[test]
    fn a_marker_split_across_two_reads_is_hidden_in_both_and_a_stream_holds_back_its_start() {
        // Not periodic, so two markers side by side are two matches, not three.
        const M: &str = "7f3a9c0e5b2d8146a0c9e7f1b3d5a2c4";
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("1-ci.test.log");
        let text = format!("x ::{M} error::a\n{M}{M}\n");
        std::fs::write(&p, &text).unwrap();
        let mut whole = text.clone().into_bytes();
        redact(&p, 0, &mut whole, M);
        let ph = String::from_utf8(placeholder(M.len())).unwrap();
        assert_eq!(String::from_utf8(whole.clone()).unwrap(), format!("x ::{ph} error::a\n{ph}{ph}\n"));
        for cut in 1..text.len() {
            let (mut a, mut b) = (text.as_bytes()[..cut].to_vec(), text.as_bytes()[cut..].to_vec());
            redact(&p, 0, &mut a, M);
            redact(&p, cut as u64, &mut b, M);
            a.extend(b);
            assert_eq!(a, whole, "cut at {cut}");
        }
        assert_eq!(held_back(format!("y ::{}", &M[..5]).as_bytes(), M), 5);
        assert_eq!(held_back(b"y\n", M), 0);
        assert_eq!(held_back(M.as_bytes(), M), 0, "a whole marker is redacted, not held");
    }

    #[test]
    fn a_watch_whose_job_is_gone_goes_and_a_panicking_report_leaves_the_watcher_running() {
        let d = tempfile::tempdir().unwrap();
        let (gone, panics) = (d.path().join("1-ci.gone.log"), d.path().join("1-ci.panics.log"));
        let line = format!("::{M} test-failed test=t::x\n");
        std::fs::write(&gone, &line).unwrap();
        std::fs::write(&panics, &line).unwrap();
        watch(&panics, M, Box::new(|_, _| panic!("a report that panics")));
        let told = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let t = told.clone();
        watch(&gone, M, Box::new(move |_, _| {
            t.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            false
        }));
        let deadline = Instant::now() + Duration::from_secs(30);
        while watching(&gone) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!watching(&gone), "a job that is gone stops being tailed");
        assert_eq!(told.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(watching(&panics), "the panicking job's watch is still there, and so is the watcher");
        unwatch(&panics);
    }

    #[test]
    fn a_failed_tests_title_is_one_short_line() {
        assert!(parse_line(&format!("::{M} test-failed test=a%0Ab::x"), M).unwrap().is_err(), "no newline in a test's name");
        let long = "t".repeat(300);
        let m = Marks::of_text(&format!("::{M} test-failed test={long}::x\n"), M);
        let a = m.final_annotations();
        let title = a[0].0["title"].as_str().unwrap();
        assert!(title.chars().count() <= crate::ci::TITLE_MAX && title.starts_with("test ttt") && title.ends_with("… failed"), "{title}");
        assert!(a[0].0["message"].as_str().unwrap().contains(&long), "the message keeps the whole name");
    }
}
