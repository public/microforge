//! A running job's log as Server-Sent Events (mf-huo): the CI page reads new lines as they're
//! written instead of re-downloading the whole log every two seconds.
//!
//! `GET /api/repos/<repo>/ci/log/<run>/stream?job=<job>&sha=<commit>[&from=<offset>]` answers
//! `text/event-stream`: from byte `from` (or the `Last-Event-ID` a reconnecting EventSource sends)
//! each chunk appended to the job's log is one event, its data the chunk as a JSON string (so a
//! chunk that splits a line arrives exactly), its id the byte offset after it. A comment every 15 s
//! keeps proxies from closing a quiet stream. Once the job has ended and its log is all sent, an
//! `end` event carries its status and the stream closes. At most 32 streams at once, each for at
//! most two hours; past either the page falls back to polling.

use crate::base::Error;
use crate::forge::Forge;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Streams open now, across the process.
static OPEN: AtomicUsize = AtomicUsize::new(0);
const MAX_OPEN: usize = 32;
const HEARTBEAT: Duration = Duration::from_secs(15);
const MAX_AGE: Duration = Duration::from_secs(2 * 3600);
const POLL: Duration = Duration::from_millis(250);
/// The most of the log one event carries.
const CHUNK: usize = 32 * 1024;

pub struct LogTail {
    path: PathBuf,
    offset: u64,
    forge: Forge,
    repo: String,
    sha: String,
    run: u64,
    job: String,
    out: Vec<u8>,
    sent: usize,
    last_write: Instant,
    started: Instant,
    ended: bool,
    /// The job attempt's MF_MARK, hidden from what is sent (mf-h97j review); looked up until found.
    mark: Option<String>,
}

impl Drop for LogTail {
    fn drop(&mut self) {
        OPEN.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A stream of `job`'s log in `run` (of commit `sha`), from byte `from`.
pub fn open(forge: &Forge, repo: &str, run: u64, job: &str, sha: &str, from: u64) -> Result<LogTail, Error> {
    forge.repo(repo)?;
    if job.is_empty() || !job.chars().all(|c| c.is_ascii_alphanumeric() || "-_/".contains(c)) {
        return Err(Error::BadRequest("invalid job name".into()));
    }
    if !(7..=40).contains(&sha.len()) || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Error::BadRequest("sha: the run's commit".into()));
    }
    if OPEN.fetch_add(1, Ordering::SeqCst) >= MAX_OPEN {
        OPEN.fetch_sub(1, Ordering::SeqCst);
        return Err(Error::TooMany(format!("{MAX_OPEN} log streams are open already: poll instead")));
    }
    let path = crate::ci::log_file(&forge.root.logs_dir().join(repo), run, Some(job));
    Ok(LogTail {
        path,
        offset: from,
        forge: Forge::new(forge.root.clone()),
        repo: repo.into(),
        sha: sha.into(),
        run,
        job: job.into(),
        out: Vec::new(),
        sent: 0,
        last_write: Instant::now(),
        started: Instant::now(),
        ended: false,
        mark: None,
    })
}

impl LogTail {
    /// What the log has past `offset`, at most CHUNK of it.
    fn more(&mut self) -> std::io::Result<Vec<u8>> {
        let Ok(mut f) = std::fs::File::open(&self.path) else { return Ok(vec![]) };
        f.seek(SeekFrom::Start(self.offset))?;
        let mut buf = Vec::new();
        f.take(CHUNK as u64).read_to_end(&mut buf)?;
        Ok(buf)
    }

    /// The job's status once it has ended (or its run is no longer the commit's), else None.
    fn ended_as(&self) -> Option<String> {
        let repo = self.forge.repo(&self.repo).ok()?;
        let note = match self.forge.ci_note(&repo, &self.sha) {
            Ok(Some(n)) => n,
            _ => return Some("unknown".into()),
        };
        if note.run != self.run {
            return Some("superseded by a later run".into());
        }
        match note.jobs.iter().find(|j| j.job == self.job).map(|j| j.status.as_str()) {
            Some("queued" | "running") => None,
            Some(s) => Some(s.to_string()),
            None if matches!(note.status.as_str(), "queued" | "running") => None,
            None => Some(note.status),
        }
    }

    /// The next event to send, waiting for one; None once the stream is over.
    fn next_event(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        loop {
            if self.ended {
                return Ok(None);
            }
            let mut chunk = self.more()?;
            if self.mark.is_none() {
                self.mark = crate::marks::mark_of(&self.forge.root.dir, &self.path);
            }
            if let Some(m) = &self.mark {
                // A possible start of the marker at the end waits for the rest, unless the job
                // has ended and nothing more comes.
                let hold = crate::marks::held_back(&chunk, m);
                if hold > 0 && !(hold == chunk.len() && self.ended_as().is_some()) {
                    chunk.truncate(chunk.len() - hold);
                }
                crate::marks::redact(&self.path, self.offset, &mut chunk, m);
            }
            // A character split at the end waits for the rest of it, unless nothing more comes.
            let cut = cut_character(&chunk);
            if cut > 0 && !(cut == chunk.len() && self.ended_as().is_some()) {
                chunk.truncate(chunk.len() - cut);
            }
            if !chunk.is_empty() {
                self.offset += chunk.len() as u64;
                let text = String::from_utf8_lossy(&chunk);
                return Ok(Some(format!("id: {}\ndata: {}\n\n", self.offset, serde_json::Value::String(text.into_owned())).into_bytes()));
            }
            // All of it sent: ended now, the status follows; still running, a heartbeat or a wait.
            if let Some(status) = self.ended_as() {
                if self.more()?.is_empty() {
                    self.ended = true;
                    return Ok(Some(format!("event: end\ndata: {}\n\n", serde_json::json!({ "status": status, "offset": self.offset })).into_bytes()));
                }
                continue;
            }
            if self.started.elapsed() > MAX_AGE {
                self.ended = true;
                return Ok(Some(b"event: timeout\ndata: {}\n\n".to_vec()));
            }
            if self.last_write.elapsed() > HEARTBEAT {
                return Ok(Some(b": still running\n\n".to_vec()));
            }
            std::thread::sleep(POLL);
        }
    }
}

/// How many bytes at the end of `chunk` start a UTF-8 character that isn't all there yet.
fn cut_character(chunk: &[u8]) -> usize {
    let Some(start) = chunk.iter().rposition(|b| b & 0xC0 != 0x80) else { return 0 };
    match std::str::from_utf8(&chunk[start..]) {
        Err(e) if e.error_len().is_none() => chunk.len() - start,
        _ => 0,
    }
}

impl Read for LogTail {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.sent == self.out.len() {
            match self.next_event()? {
                Some(ev) => {
                    self.out = ev;
                    self.sent = 0;
                    self.last_write = Instant::now();
                }
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.out.len() - self.sent);
        buf[..n].copy_from_slice(&self.out[self.sent..self.sent + n]);
        self.sent += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_character_split_at_a_chunks_end_waits() {
        let crab = "a🦀".as_bytes();
        assert_eq!((2..=4).map(|n| super::cut_character(&crab[..n])).collect::<Vec<_>>(), [1, 2, 3]);
        for whole in [&b""[..], b"a", crab, "é".as_bytes(), b"a\xff", b"\x80\x80"] {
            assert_eq!(super::cut_character(whole), 0, "{whole:?}");
        }
    }
}
