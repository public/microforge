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
use crate::config::Principal;
use crate::forge::Forge;
use crate::hooks::Job;
use crate::workflow::{self, Publish};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::io::{Read, Write};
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
    fn claim_job(&self, worker: &str, upto: i64) -> Result<Option<(i64, Job)>> {
        let c = crate::store::open(&self.forge.root.dir)?;
        crate::store::spool_claim(&c, worker, upto)
    }

    fn finish_claim(&self, id: i64) -> Result<()> {
        finish_claim(self.forge, id)
    }

    fn append_log(&self, log: &Path, bytes: &[u8]) -> Result<()> {
        append_log(log, bytes)
    }

    fn post_result(&self, repo: &str, note: &CiNote) -> Result<()> {
        let path = self.forge.repo(repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        self.forge.write_ci_note(&path, note).map_err(|e| anyhow::anyhow!("{e:?}"))
    }

    fn publish_files(&self, req: &PublishRequest<'_>) -> Result<()> {
        publish_files(self, req)
    }
}

/// Create a job's log file, truncating any earlier one.
pub fn create_log(log: &Path) -> Result<std::fs::File> {
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::File::create(log).with_context(|| format!("creating {}", log.display()))
}

/// Write a fresh log file (the run-level log before any job runs).
pub fn write_log(log: &Path, text: &str) -> Result<()> {
    let mut f = create_log(log)?;
    f.write_all(text.as_bytes())?;
    Ok(())
}

/// Append bytes to a log file, creating it if absent.
pub fn append_log(log: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(log).with_context(|| format!("opening {}", log.display()))?;
    f.write_all(bytes)?;
    Ok(())
}

/// Drop a finished claim's spool row.
pub fn finish_claim(forge: &Forge, id: i64) -> Result<()> {
    let c = crate::store::open(&forge.root.dir)?;
    crate::store::spool_done(&c, id)?;
    Ok(())
}

/// Reassign a recovered run's spool claim to this worker (mf-chb.3).
pub fn reassign_claim(forge: &Forge, repo: &str, sha: &str, worker: &str) -> Result<Option<i64>> {
    let c = crate::store::open(&forge.root.dir)?;
    crate::store::spool_reassign(&c, repo, sha, worker)
}

/// Drop the claims of workers that are no longer alive (mf-chb.3).
pub fn drop_claims_but(forge: &Forge, alive: &[String]) -> Result<usize> {
    let c = crate::store::open(&forge.root.dir)?;
    crate::store::spool_drop_claims_but(&c, alive)
}

/// Queue a CI run (a rescheduled or interrupted run): the forge side writes the spool.
pub fn enqueue(forge: &Forge, job: &Job) -> Result<()> {
    crate::hooks::spool_job(&forge.root.dir, job)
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
    fn walk(base: &Path, rel: &str, depth: usize, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(base.join(rel)) else { return };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let r = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            let ft = match e.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if depth > 1 && ft.is_dir() {
                walk(base, &r, depth - 1, out);
            } else if depth == 1 && ft.is_file() {
                out.push(r);
            }
        }
    }
    let mut found: Vec<(String, PathBuf)> = vec![];
    for p in patterns {
        let mut names = vec![];
        walk(dir, "", p.split('/').count(), &mut names);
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

/// Publish a passed job's files on main as a package version (mf-22u), signing the files `sign`
/// names with [release]'s key, signatures last. Called by the forge side of [`Worker`].
fn publish_files(worker: &InProcess<'_>, req: &PublishRequest<'_>) -> Result<()> {
    let forge = worker.forge;
    let p = req.publish;
    let say = |s: String| {
        let _ = worker.append_log(req.log_path, format!("microforge: {s}\n").as_bytes());
    };
    let files = publish_matches(req.dir, &p.files)?;
    let signing: Vec<&(String, PathBuf)> = files.iter().filter(|(r, _)| p.sign.iter().any(|s| workflow::path_match(s, r))).collect();
    let key = if signing.is_empty() {
        None
    } else {
        match crate::release::ReleaseConfig::load(&forge.root)? {
            // No signing set up on this server yet: publish nothing, rather than a version with
            // files and no .sig (which installers take for an upload cut short), and pass.
            None => {
                say(format!("publish: {} would be signed, but this server has no [release] (its key) yet: published nothing", p.package));
                return Ok(());
            }
            // Set up but its key unreadable: a real fault, so the job errors.
            Some(rc) => Some((crate::release::load_key(&rc.key_file)?, rc.environment)),
        }
    };
    let version = p.version_for(req.sha);
    if forge.package_version(req.repo, &p.package, &version).is_ok() {
        bail!("publish: {} {version} exists already (versions never change: delete it to publish again)", p.package);
    }
    let ci = Principal { user: CI_PUBLISHER.into(), role: crate::config::Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
    let up = |name: &str, body: &mut dyn Read| forge.package_upload_meta(&ci, req.repo, &p.package, &version, name, body, Some(req.run), Some(req.sha)).map_err(|e| anyhow::anyhow!("publish: {name}: {e:?}"));
    let mut sums = vec![];
    for (rel, path) in &files {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let info = up(name, &mut std::fs::File::open(path)?)?;
        say(format!("published {} {version}: {name} ({} bytes, sha256 {})", p.package, info.size, info.sha256));
        sums.push((rel.clone(), name.to_string(), info.sha256));
    }
    if let Some((key, environment)) = key {
        let stem = req.job_id.split('/').next().unwrap_or("");
        let workflow = [".yml", ".yaml"]
            .iter()
            .map(|ext| format!("{}/{stem}{ext}", workflow::DIR))
            .find(|f| crate::git::read_blob(req.repo_path, &format!("{}:{f}", req.sha)).ok().flatten().is_some())
            .unwrap_or_else(|| format!("{}/{stem}.yml", workflow::DIR));
        let prov = crate::release::Provenance { repo: req.repo, commit: req.sha, git_ref: req.git_ref, workflow: &workflow, run_id: req.run, run_attempt: req.attempt, environment: &environment };
        let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        for (rel, name, sha) in &sums {
            if !signing.iter().any(|(r, _)| r == rel) {
                continue;
            }
            let sig = crate::release::sign(&key, name, sha, &prov, at);
            up(&format!("{name}.sig"), &mut sig.as_bytes())?;
            say(format!("signed {name}: {name}.sig (key {})", crate::release::public(&key).1));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base::{CiNote, JobResult};

    #[test]
    fn the_in_process_worker_claims_appends_posts_and_publishes() {
        let f = crate::testfx::fx();
        let sha = f.commit("agent/x", Some("main"), "work.txt");
        let job = Job { repo: "r".into(), git_ref: "refs/heads/agent/x".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![] };
        enqueue(&f.forge, &job).unwrap();
        let worker = InProcess::new(&f.forge);
        let (id, got) = worker.claim_job("test:1", i64::MAX).unwrap().expect("a queued job");
        assert_eq!((got.repo.as_str(), got.sha.as_str()), ("r", sha.as_str()));
        assert!(worker.claim_job("test:1", i64::MAX).unwrap().is_none(), "a claimed job is not claimed twice");

        let log = f.forge.root.logs_dir().join("r").join("1.log");
        worker.append_log(&log, b"hello ").unwrap();
        worker.append_log(&log, b"world\n").unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "hello world\n");

        let note = CiNote {
            status: "pass".into(),
            run: 1,
            sha: sha.clone(),
            git_ref: "refs/heads/agent/x".into(),
            started: "2026-12-16T00:00:00Z".into(),
            duration_s: Some(0),
            waited_s: None,
            ran_s: None,
            summary: Some("passed".into()),
            log: "mf ci log 1".into(),
            pushed_by: Some("alex".into()),
            on_behalf_of: None,
            jobs: vec![JobResult { job: "ci/test".into(), runs_on: "default".into(), status: "pass".into(), started: None, duration_s: Some(0), waited_s: None, ran_s: None, summary: Some("exit 0".into()), run: None, attempt: Some(1), steps: vec![], box_started: None, mf_setup: None, warnings: vec![] }],
            worker: Some("test:1".into()),
        };
        worker.post_result("r", &note).unwrap();
        assert_eq!(f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().status, "pass");
        worker.finish_claim(id).unwrap();
        assert!(crate::store::spool_waiting(&crate::store::open(&f.forge.root.dir).unwrap()).unwrap().is_empty());

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dist")).unwrap();
        std::fs::write(dir.path().join("dist/a"), "payload").unwrap();
        let p = Publish { package: "pkg".into(), version: "${MF_SHA}".into(), files: vec!["dist/a".into()], sign: vec![] };
        worker
            .publish_files(&PublishRequest { repo: "r", repo_path: &f.bare, run: 1, attempt: 1, sha: &sha, git_ref: "refs/heads/agent/x", job_id: "ci/test", publish: &p, dir: dir.path(), log_path: &log })
            .unwrap();
        let v = f.forge.package_version("r", "pkg", &sha).unwrap();
        assert_eq!(v.files.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(), vec!["a"]);
        assert!(std::fs::read_to_string(&log).unwrap().contains("published pkg"));
    }

    /// mf-chb.4: ci.rs writes no CI state itself: notes, logs, packages and spool go through
    /// this module's worker interface (the non-test code is read from disk).
    #[test]
    fn ci_writes_only_through_the_worker_interface() {
        let src = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ci.rs")).unwrap();
        let live = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(&src);
        let direct = ["write_ci_note", "package_upload", "spool_claim", "spool_done", "spool_reassign", "spool_drop_claims_but", "hooks::spool_job", "OpenOptions::new().append", "OpenOptions::new().create(true).append"];
        for needle in direct {
            assert!(!live.contains(needle), "ci.rs still writes CI state directly: {needle}");
        }
    }
}
