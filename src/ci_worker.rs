//! The CI worker's interface to the forge (mf-chb.4).
//!
//! A worker runs a claimed job's steps and hands the forge its output and outcome through four
//! calls: [`Worker::claim_job`] takes the next queued job (and [`Worker::finish_claim`] drops its
//! spool row), [`Worker::append_log`] appends to its log, [`Worker::post_result`] writes the CI
//! note, and [`Worker::publish_files`] publishes a passed job's files as a package version. The
//! forge side does every write, so the worker never grades itself and could later run elsewhere.
//!
//! Only the in-process implementation (`InProcess`) ships now. An HTTP implementation would need:
//! a worker token (an agent token scoped to the worker role/repos, authenticated on every call,
//! with the forge checking that the token owns the claimed job), a long-polled claim endpoint
//! returning a job and its lease, append-only log streaming in bounded chunks (resumable by
//! sequence/offset, raw bytes, one writer per attempt), idempotent result posting keyed by run,
//! job and attempt, and a streamed publish upload with the job's files and signatures checked on
//! the forge side. The worker process would have no access to the forge's data root.

use crate::base::CiNote;
use crate::hooks::Job;
use crate::workflow::{self, Publish};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};

/// What the forge needs to publish a passed job's files (mf-22u, mf-chb.4).
pub struct PublishRequest<'a> {
    pub repo: &'a str,
    pub repo_path: &'a Path,
    pub run: u64,
    pub attempt: u32,
    pub sha: &'a str,
    pub git_ref: &'a str,
    pub job_id: &'a str,
    pub publish: &'a Publish,
    pub dir: &'a Path,
    pub log_path: &'a Path,
}

/// The four calls a CI worker makes to the forge (mf-chb.4).
pub trait Worker: Send + Sync {
    /// Claim the oldest queued job this worker may take, with its spool row id.
    fn claim_job(&self, worker: &str, upto: i64) -> Result<Option<(i64, Job)>>;
    /// The claim is done (or given up): drop its spool row.
    fn finish_claim(&self, id: i64) -> Result<()>;
    /// Append bytes to a job's log, creating it if needed.
    fn append_log(&self, log: &Path, bytes: &[u8]) -> Result<()>;
    /// Write the run's CI note: job statuses, steps, summaries and the run's verdict.
    fn post_result(&self, repo: &str, note: &CiNote) -> Result<()>;
    /// Publish a passed job's files as a new version of its package.
    fn publish_files(&self, req: &PublishRequest<'_>) -> Result<()>;
}

/// Create a job's log file, truncating any earlier one.
pub fn create_log(log: &Path) -> Result<std::fs::File> {
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    // Nor where an earlier log's retry started (mf-9sp4).
    match std::fs::remove_file(log.with_extension("attempt")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => eprintln!("mf ci: removing an earlier retry's note for {}: {e}", log.display()),
        _ => {}
    }
    std::fs::File::create(log).with_context(|| format!("creating {}", log.display()))
}

/// Write a fresh log file (the run-level log before any job runs).
pub fn write_log(log: &Path, text: &str) -> Result<()> {
    let mut f = create_log(log)?;
    f.write_all(text.as_bytes())?;
    Ok(())
}

/// Open a job's log to add to it, creating it if absent.
pub fn open_log_to_append(log: &Path) -> Result<std::fs::File> {
    std::fs::OpenOptions::new().create(true).append(true).open(log).with_context(|| format!("opening {}", log.display()))
}

/// Append bytes to a log file, creating it if absent.
pub fn append_log(log: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut f = open_log_to_append(log)?;
    f.write_all(bytes)?;
    Ok(())
}

/// The publisher identity for CI-published packages.
pub const CI_PUBLISHER: &str = "mf-ci";

/// Where CI annotations live in git notes.
pub const ANNOTATION_NOTES: &str = "refs/notes/ci-annotations";

/// Store a job's annotations in the commit's annotations note (mf-pvx.2).
pub fn store_annotations(repo: &Path, sha: &str, job: &str, run: u64, list: &[Value]) -> Result<()> {
    crate::git::note_update(repo, ANNOTATION_NOTES, sha, |cur| {
        let mut all: serde_json::Map<String, Value> = cur.and_then(|c| serde_json::from_str(&c).ok()).unwrap_or_default();
        if list.is_empty() {
            all.remove(job);
        } else {
            all.insert(job.to_string(), serde_json::json!({ "run": run, "annotations": list }));
        }
        if all.is_empty() { None } else { Some(serde_json::to_string(&all).unwrap()) }
    })?;
    Ok(())
}

/// The files under `dir` each pattern matches (`*` within one name), as (path in the checkout,
/// file). Every pattern must match one or more; the same file name twice is refused, since a
/// package's files sit side by side.
pub fn publish_matches(dir: &Path, patterns: &[String]) -> Result<Vec<(String, PathBuf)>> {
    // A directory that isn't there matches nothing; one that can't be read is an error, not "no
    // file matched", which would last (mf-6k3t).
    fn walk(base: &Path, rel: &str, depth: usize, out: &mut Vec<String>) -> std::io::Result<()> {
        let rd = match std::fs::read_dir(base.join(rel)) {
            Ok(rd) => rd,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(()),
            Err(e) => return Err(e),
        };
        for e in rd {
            let e = e?;
            let name = e.file_name().to_string_lossy().to_string();
            let r = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            let ft = e.file_type()?;
            if depth > 1 && ft.is_dir() {
                walk(base, &r, depth - 1, out)?;
            } else if depth == 1 && ft.is_file() {
                out.push(r);
            }
        }
        Ok(())
    }
    let mut found: Vec<(String, PathBuf)> = vec![];
    for p in patterns {
        let mut names = vec![];
        walk(dir, "", p.split('/').count(), &mut names).with_context(|| format!("publish: looking for {p}"))?;
        let mut hits: Vec<String> = names.into_iter().filter(|n| workflow::path_match(p, n)).collect();
        hits.sort();
        if hits.is_empty() {
            bail!("publish: {p} matched no file");
        }
        for h in hits {
            if !found.iter().any(|(r, _)| *r == h) {
                found.push((h.clone(), dir.join(&h)));
            }
        }
    }
    let mut names: Vec<&str> = found.iter().map(|(r, _)| r.rsplit('/').next().unwrap_or(r)).collect();
    names.sort();
    if let Some(w) = names.windows(2).find(|w| w[0] == w[1]) {
        bail!("publish: two files named {} (a package's files sit side by side)", w[0]);
    }
    Ok(found)
}

#[cfg(test)]
mod tests;
