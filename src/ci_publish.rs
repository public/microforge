//! Publishing from CI (mf-b38.4, split out of ci.rs): which jobs publish and sign, holding a
//! signed run's files until its verdict, running a publishing job as main's workflow had it before
//! the merge (mf-spl.6), and the packages and release names forge and the tags ask about. It
//! changes with release signing, not with how a run is planned or a job executed.

use crate::base::{CiNote, Error, MAIN};
use crate::ci::{JobCtx, has_dependent, remove_dir_best_effort, workflow_files};
use crate::ci_worker::{Worker, publish_matches};
use crate::forge::{Forge, PublishFail};
use crate::git;
use crate::workflow::{self, PlannedJob};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Whether a publishing job's files wait for the run's gating jobs: always when signed (mf-3mx),
/// and when unsigned unless another planned job needs its package as soon as it passes (mf-1l4,
/// as mf's own deploy needs mf-main from the run that builds it).
/// Whether the signed publishers a consumer needs are already usable without waiting for this
/// run's release: each is kept from an earlier run (status pass, `run` naming another run), or
/// its package version is already in the store, or it passed in this run with nothing held to
/// release (it published nothing, e.g. no [release] key). A publisher still queued/running, or
/// whose files are held for release in this run, is not ready.
pub(crate) fn signed_publish_ready(forge: &Forge, repo: &str, sha: &str, run: u64, n: &CiNote, plan: &[PlannedJob], publishers: &[usize]) -> bool {
    publishers.iter().all(|&pi| {
        let j = &plan[pi];
        let Some(p) = &j.publish else { return true };
        let Some(st) = n.jobs.iter().find(|r| r.job == j.id) else { return false };
        // Held first: files are held until their publish is over, tries and all, and a publisher
        // kept from the run a restart cut off may still have its own to publish (mf-6k3t).
        if held_dir(forge, repo, sha).join(j.id.replace('/', "__")).exists() {
            return false;
        }
        if st.status == "pass" && st.run.is_some_and(|r| r != run) {
            return true;
        }
        match forge.package_version(repo, &p.package, &p.version_for(sha)) {
            Ok(v) => !v.unfinished,
            Err(_) => st.status == "pass",
        }
    })
}

pub(crate) fn hold_publish(plan: &[PlannedJob], job: &PlannedJob) -> bool {
    job.publish.as_ref().is_some_and(|p| !p.sign.is_empty() || !has_dependent(plan, &job.id))
}

/// The publish blocks of main's workflows that sign (mf-wgx.13): a tag releases their builds.
pub fn signed_publishes(repo: &Path) -> Vec<workflow::Publish> {
    let Ok(Some(main)) = git::resolve(repo, MAIN) else { return vec![] };
    let mut v: Vec<workflow::Publish> = match workflow_files(repo, &main).and_then(|f| workflow::plan(&f, "main")) {
        Ok(p) => p.into_iter().filter_map(|j| j.publish).filter(|p| !p.sign.is_empty()).collect(),
        Err(e) => {
            eprintln!("mf ci: {}: reading signed publishing workflows on main: {e:#}", repo.display());
            vec![]
        }
    };
    v.sort_by(|a, b| a.package.cmp(&b.package));
    v.dedup_by(|a, b| a.package == b.package);
    v
}

/// The package a signed build is released in under a tag (mf-wgx.13): `wicket-main` ->
/// `wicket-release`, anything else `<package>-release`. Its versions are tags, never commits.
pub fn release_package(package: &str) -> String {
    format!("{}-release", package.strip_suffix("-main").unwrap_or(package))
}

/// The packages main's workflows publish (`publish: package:`), read from main itself, never a
/// branch (mf-gah.2): their versions are CI's.
pub fn ci_packages(repo: &Path) -> Vec<String> {
    let Ok(Some(main)) = git::resolve(repo, MAIN) else { return vec![] };
    let mut v: Vec<String> = match workflow_files(repo, &main).and_then(|f| workflow::plan(&f, "main")) {
        Ok(p) => p.into_iter().filter_map(|j| j.publish.map(|p| p.package)).collect(),
        Err(e) => {
            eprintln!("mf ci: {}: reading published packages on main: {e:#}", repo.display());
            vec![]
        }
    };
    v.sort();
    v.dedup();
    v
}

/// Where mf records main as it was before a commit was merged onto it (mf-spl.6).
pub fn base_ref(sha: &str) -> String {
    format!("refs/mf/base/{sha}")
}

/// On main, a job that publishes (and so may sign) runs as main's workflows had it before this
/// commit was merged, never as the merged commit says (mf-spl.6): a branch can't change what
/// gets signed by merging. One main didn't have as a publishing job publishes nothing this time,
/// and so does every publishing job of a commit mf has no record of main before (one merged by
/// an older mf), except a repo's first commit.
/// Whether `now` is `was` but publishing a subset of its files, each signed exactly as before:
/// trusted, as it can only publish less.
pub(crate) fn only_narrows(now: &PlannedJob, was: &PlannedJob) -> bool {
    let (Some(np), Some(wp)) = (&now.publish, &was.publish) else { return false };
    let same_job = format!("{:?}", (&now.runs_on, &now.needs, &now.env, &now.timeout_minutes, now.continue_on_error, &now.steps))
        == format!("{:?}", (&was.runs_on, &was.needs, &was.env, &was.timeout_minutes, was.continue_on_error, &was.steps));
    same_job
        && np.package == wp.package
        && np.version == wp.version
        && !np.files.is_empty()
        && np.files.iter().all(|f| wp.files.contains(f))
        && np.files.iter().all(|f| np.sign.contains(f) == wp.sign.contains(f))
        && np.sign.iter().all(|s| np.files.contains(s))
}

pub fn publish_from_main_before(repo: &Path, sha: &str, plan: &mut [PlannedJob]) {
    if !plan.iter().any(|j| j.publish.is_some()) {
        return;
    }
    let base = match git::resolve(repo, &base_ref(sha)) {
        Ok(base) => base,
        Err(e) => {
            eprintln!("mf ci: {}@{}: reading main before the merge: {e:#}", repo.display(), &sha[..12.min(sha.len())]);
            None
        }
    };
    let root = match Command::new("git").arg("--git-dir").arg(repo).args(["rev-parse", "--verify", "-q", &format!("{sha}^")]).output() {
        Ok(o) => !o.status.success(),
        Err(e) => {
            eprintln!("mf ci: {}@{}: checking whether it is main's root commit: {e}", repo.display(), &sha[..12.min(sha.len())]);
            false
        }
    };
    let before: Option<Vec<PlannedJob>> = match &base {
        Some(b) => match workflow_files(repo, b).and_then(|f| workflow::plan(&f, "main")) {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("mf ci: {}@{}: reading main's workflows before the merge ({b}): {e:#}", repo.display(), &sha[..12.min(sha.len())]);
                None
            }
        },
        None => None,
    };
    for j in plan.iter_mut().filter(|j| j.publish.is_some()) {
        match (&base, &before) {
            (Some(b), Some(bp)) => match bp.iter().find(|x| x.id == j.id && x.publish.is_some()) {
                // Only publishing less than main did, the job otherwise as main had it: the
                // commit's own (2026-12-06: wicket's revert of dist/*.debug failed its own build,
                // as main's job before it still asked for the file the revert stopped making).
                Some(was) if only_narrows(j, was) => {
                    j.notice = Some(format!("microforge: this job publishes, and it only publishes less than main's workflow had it before this merge ({}), so it runs as this commit has it", &b[..12]));
                }
                Some(was) => {
                    let mut was = was.clone();
                    was.notice = Some(format!("microforge: this job publishes, so it runs as main's workflow had it before this merge ({}), not as this commit has it", &b[..12]));
                    *j = was;
                }
                None => {
                    j.publish = None;
                    j.notice = Some(format!("microforge: main before this merge ({}) had no publishing job {}: it publishes nothing until a later merge", &b[..12], j.id));
                }
            },
            _ if root => {}
            _ => {
                j.publish = None;
                j.notice = Some("microforge: mf has no record of main before this commit was merged, so this job publishes nothing (mf-spl.6)".into());
            }
        }
    }
}

/// Publishes a passed job's files on main (mf-22u): each as a file of `version` of the package,
/// and a `<file>.sig` for each `sign` names, signed with [release]'s key, the signatures last.
/// A publishing job's files are held in MF_ROOT/publish-held/<repo>/<sha>/<job>/ until the run's
/// gating jobs pass (mf-3mx, Alex 2026-12-03; mf-1l4): a signed build has passed everything,
/// e2e included, and an unsigned one goes live when the gate passes too. The run's end publishes
/// them or drops them. An unsigned publish that another planned job needs publishes at once, as
/// before, so that job can fetch it (mf's own deploy installs mf-main from the run that builds it).
pub(crate) fn publish_or_hold(ctx: &JobCtx, job: &PlannedJob, p: &workflow::Publish, dir: &Path, log_path: &Path) -> Result<()> {
    let worker = crate::forge::InProcess::new(ctx.forge);
    let req = crate::ci_worker::PublishRequest { repo: ctx.repo_name, repo_path: ctx.repo, run: ctx.run, attempt: ctx.attempt, sha: ctx.sha, git_ref: ctx.git_ref, job_id: &job.id, publish: p, dir, log_path };
    if !ctx.hold_publish && p.sign.is_empty() {
        return worker.publish_files(&req);
    }
    // Never into a directory that is being published (a rerun of the commit, mf-6k3t).
    let lock = held_lock(ctx.forge, ctx.repo_name, ctx.sha);
    let _g = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let held = held_dir(ctx.forge, ctx.repo_name, ctx.sha).join(job.id.replace('/', "__"));
    // What an earlier run of this job held and put up goes first: it runs again (mf-6k3t). Left
    // there, this run could never publish the version, so the job fails and keeps the record of it.
    anyhow::ensure!(remove_half_made(ctx.forge, ctx.repo_name, ctx.sha, &held), "publish: {}: removing the version an earlier run half-made failed (mf's log says why): run it again", p.package);
    remove_dir_best_effort(&held);
    let files = held.join("files");
    for (rel, path) in publish_matches(dir, &p.files)? {
        let to = files.join(&rel);
        std::fs::create_dir_all(to.parent().context("a held file's directory")?)?;
        std::fs::copy(&path, &to).with_context(|| format!("holding {rel}"))?;
    }
    let meta = serde_json::json!({ "job": job.id, "run": ctx.run, "attempt": ctx.attempt, "log": log_path, "publish": p });
    write_meta(&held, &meta)?;
    let why = match p.sign.is_empty() {
        true => "so it waits for the run's gating jobs to pass (mf-1l4)",
        false => "is signed, so it waits for the run's gating jobs to pass (mf-3mx)",
    };
    if let Err(e) = worker.append_log(log_path, format!("microforge: publish: {} {why}\n", p.package).as_bytes()) {
        eprintln!("mf ci: {}@{}: logging publishing {}: {e:#}", ctx.repo_name, &ctx.sha[..12.min(ctx.sha.len())], p.package);
    }
    Ok(())
}

/// Held while a commit's held files are written or published: once per (repo, sha) (mf-6k3t).
fn held_lock(forge: &Forge, repo_name: &str, sha: &str) -> std::sync::Arc<std::sync::Mutex<()>> {
    forge.releasing.lock().unwrap().entry((repo_name.into(), sha.into())).or_default().clone()
}

pub(crate) fn being_published(forge: &Forge, repo_name: &str, sha: &str) -> bool {
    matches!(held_lock(forge, repo_name, sha).try_lock(), Err(std::sync::TryLockError::WouldBlock))
}

/// Where a commit's held publishing files wait for its run's gating jobs (mf-3mx, mf-1l4).
pub(crate) fn held_dir(forge: &Forge, repo_name: &str, sha: &str) -> PathBuf {
    forge.root.dir.join("publish-held").join(repo_name).join(sha)
}

/// What a held publish says of its tries (mf-6k3t), kept in its publish.json from its first try:
/// that it is there says the publish is due.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Owed {
    tries: u32,
    /// Milliseconds since the epoch.
    next_at: u64,
    error: String,
}

/// What a pass over a commit's held publishes left.
#[derive(Default)]
pub(crate) struct Pass {
    /// Jobs whose publish is given up on, and why. Their files stay until their error is written.
    pub(crate) gave_up: Vec<(String, String)>,
    /// What still has to be published, as a person reads it.
    pub(crate) owed: Vec<String>,
    /// How long until the first of them is tried again.
    pub(crate) wait: Option<Duration>,
    /// Another server has the root: nothing more is done here.
    pub(crate) overtaken: bool,
}

/// How a run's summary says a publish is owed.
pub(crate) const PUBLISHING: &str = "publishing: ";
/// How a job given up on says why.
pub(crate) const PUBLISH_FAILED: &str = "publish failed: ";

fn millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn held_meta(held: &Path) -> Result<serde_json::Value> {
    Ok(serde_json::from_slice(&std::fs::read(held.join("publish.json"))?)?)
}

/// Whether a record that couldn't be read may be read at another try: the file is there and the
/// read failed. One that isn't there, or doesn't parse, stays so.
fn may_pass(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() != std::io::ErrorKind::NotFound)
}

fn write_meta(held: &Path, meta: &serde_json::Value) -> Result<()> {
    // Renamed into place: a release under way must never read half of it.
    let tmp = held.join("publish.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(meta)?)?;
    std::fs::rename(&tmp, held.join("publish.json"))?;
    Ok(())
}

/// Whether a publish of the commit has been tried and isn't done: the run that does it must not be
/// taken over by main's head.
pub(crate) fn publish_due(forge: &Forge, repo_name: &str, sha: &str) -> bool {
    std::fs::read_dir(held_dir(forge, repo_name, sha)).is_ok_and(|d| d.flatten().any(|e| held_meta(&e.path()).is_ok_and(|m| !m["owed"].is_null())))
}

/// Removes the version a held publish half-made, if it did: only one of its run and job. False
/// when that couldn't be done (mf.db locked, say): the held record is what says to try again.
fn remove_half_made(forge: &Forge, repo_name: &str, sha: &str, held: &Path) -> bool {
    let meta = match held_meta(held) {
        Ok(m) => m,
        Err(e) if may_pass(&e) => {
            eprintln!("mf ci: {repo_name}@{}: reading {}: {e:#}", &sha[..12.min(sha.len())], held.display());
            return false;
        }
        // A record that doesn't parse, or isn't there, names no version.
        Err(_) => return true,
    };
    let Ok(p) = serde_json::from_value::<workflow::Publish>(meta["publish"].clone()) else { return true };
    let version = p.version_for(sha);
    let done = match forge.package_version(repo_name, &p.package, &version) {
        Ok(v) if v.unfinished && v.run == meta["run"].as_u64() && v.job.as_deref().is_none_or(|j| meta["job"].as_str() == Some(j)) && v.commit.as_deref() == Some(sha) && v.created_by == crate::ci_worker::CI_PUBLISHER => forge.remove_version(repo_name, &p.package, &version).map(|_| ()),
        Ok(_) | Err(Error::NotFound(_)) => Ok(()),
        Err(e) => Err(e),
    };
    if let Err(e) = &done {
        eprintln!("mf ci: {repo_name}@{}: removing the half-made {} {version}: {e:?}", &sha[..12.min(sha.len())], p.package);
    }
    done.is_ok()
}

/// One try at each held publish of a passed run that is due. `tries` counts them beside
/// publish.json, which a full disk may keep from saying so.
pub(crate) fn publish_pass(forge: &Forge, repo_name: &str, repo: &Path, note: &CiNote, tries: &mut HashMap<PathBuf, u32>) -> Pass {
    let mut pass = Pass::default();
    let dir = held_dir(forge, repo_name, &note.sha);
    let lock = held_lock(forge, repo_name, &note.sha);
    let _g = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Ok(entries) = std::fs::read_dir(&dir) else { return pass };
    let worker = crate::forge::InProcess::new(forge);
    let short = &note.sha[..12.min(note.sha.len())];
    for e in entries.flatten() {
        let held = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        let job = note.jobs.iter().find(|j| j.job.replace('/', "__") == name);
        // Not yet: a job of the run is still at it, or putting its files there.
        if job.is_some_and(|j| matches!(j.status.as_str(), "queued" | "running")) || (job.is_none() && !held.join("publish.json").exists()) {
            continue;
        }
        // Its job ended without a pass and before it wrote what to publish (a hold cut short):
        // there is nothing to publish (mf-6k3t).
        if job.is_some_and(|j| j.status != "pass") && matches!(held.join("publish.json").try_exists(), Ok(false)) {
            remove_dir_best_effort(&held);
            continue;
        }
        let job_name = job.map_or_else(|| name.clone(), |j| j.job.clone());
        // Given up on already (its files stay while its half-made version can't be removed).
        if let Some(why) = job.filter(|j| j.status == "error").and_then(|j| j.summary.as_deref()?.strip_prefix(PUBLISH_FAILED)) {
            pass.gave_up.push((job_name, why.to_string()));
            continue;
        }
        let limit = forge.publish_later.len() as u32 + 1;
        let read = held_meta(&held).and_then(|m| {
            let p: workflow::Publish = serde_json::from_value(m["publish"].clone())?;
            let log = PathBuf::from(m["log"].as_str().context("it names no log")?);
            m["job"].as_str().context("it names no job")?;
            let owed: Option<Owed> = serde_json::from_value(m["owed"].clone())?;
            Ok((m, p, log, owed))
        });
        let (mut meta, p, log, owed) = match read {
            Ok(r) => {
                forge.publish_unread.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&held);
                r
            }
            // Tried again, as a publish is: the tries are the server's, as the record can't say them.
            Err(e) if may_pass(&e) => {
                eprintln!("mf ci: {repo_name}@{short}: reading a held publish: {}: {e:#}", held.display());
                let now = millis();
                let mut unread = forge.publish_unread.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let (tries, next_at) = unread.entry(held.clone()).or_default();
                if *next_at <= now && *tries < limit {
                    *tries += 1;
                    *next_at = now + forge.publish_later.get(*tries as usize - 1).copied().unwrap_or_default().as_millis() as u64;
                }
                let why = format!("the record of what to publish can't be read: {e:#}");
                if *tries >= limit {
                    pass.gave_up.push((job_name, why));
                } else {
                    let wait = Duration::from_millis(next_at.saturating_sub(now));
                    pass.wait = Some(pass.wait.map_or(wait, |w| w.min(wait)));
                    pass.owed.push(format!("{job_name}: {why} (try {tries} of {limit})"));
                }
                continue;
            }
            Err(e) => {
                eprintln!("mf ci: {repo_name}@{short}: a held publish unreadable: {}: {e:#}", held.display());
                pass.gave_up.push((job_name, format!("the record of what to publish is unreadable or incomplete: {e:#}")));
                continue;
            }
        };
        // Only what the run the note names for the job held: its own, or the one it was kept from.
        let expected = job.and_then(|j| j.run).unwrap_or(note.run);
        if let Some(of) = meta["run"].as_u64().filter(|r| *r != expected) {
            // A newer run's is that run's to publish or drop.
            if of <= note.run && remove_half_made(forge, repo_name, &note.sha, &held) {
                eprintln!("mf ci: {repo_name}@{short}: {job_name}: dropping what run {of} held: run {expected}'s is wanted");
                remove_dir_best_effort(&held);
            }
            continue;
        }
        let say = |line: String| {
            if let Err(e) = worker.append_log(&log, format!("microforge: {line}\n").as_bytes()) {
                eprintln!("mf ci: {repo_name}@{short}: logging publishing {}: {e:#}", p.package);
            }
        };
        let first = owed.is_none();
        let mut owed = owed.unwrap_or_default();
        owed.tries = owed.tries.max(tries.get(&held).copied().unwrap_or(0));
        if owed.tries >= limit {
            pass.gave_up.push((job_name, owed.error));
            continue;
        }
        let now = millis();
        if owed.next_at > now {
            let wait = Duration::from_millis(owed.next_at - now);
            pass.wait = Some(pass.wait.map_or(wait, |w| w.min(wait)));
            pass.owed.push(format!("{}: {} (try {} of {limit})", p.package, owed.error, owed.tries));
            continue;
        }
        if first {
            let what = match p.sign.is_empty() {
                true => "publishing",
                false => "signing and publishing",
            };
            say(format!("publish: run {}'s gating jobs all passed: {what} {}", note.run, p.package));
        }
        let keep = |meta: &mut serde_json::Value, owed: &Owed| {
            meta["owed"] = serde_json::json!(owed);
            if let Err(e) = write_meta(&held, meta) {
                eprintln!("mf ci: {repo_name}@{short}: keeping the tries of {}: {e:#}", p.package);
            }
        };
        if first {
            keep(&mut meta, &owed);
        }
        let files = held.join("files");
        let req = crate::ci_worker::PublishRequest {
            repo: repo_name,
            repo_path: repo,
            run: meta["run"].as_u64().unwrap_or(note.run),
            attempt: meta["attempt"].as_u64().unwrap_or(1) as u32,
            sha: &note.sha,
            git_ref: &note.git_ref,
            job_id: meta["job"].as_str().unwrap_or_default(),
            publish: &p,
            dir: &files,
            log_path: &log,
        };
        let (e, lasting) = match crate::forge::publish_tries(&worker, &req) {
            Ok(()) => {
                remove_dir_best_effort(&held);
                continue;
            }
            Err(PublishFail::Overtaken) => {
                pass.overtaken = true;
                return pass;
            }
            Err(PublishFail::Passing(e)) => (e, false),
            Err(PublishFail::Lasting(e)) => (e, true),
        };
        let error = format!("{e:#}");
        owed.tries = if lasting { limit } else { owed.tries + 1 };
        owed.error = error.clone();
        tries.insert(held.clone(), owed.tries);
        let later = forge.publish_later.get(owed.tries as usize - 1).copied().filter(|_| !lasting);
        owed.next_at = now + later.unwrap_or_default().as_millis() as u64;
        keep(&mut meta, &owed);
        eprintln!("mf ci: {repo_name}@{short}: publishing {}: {error}", p.package);
        match later {
            Some(wait) => {
                say(format!("{error}; trying again in {} s (try {} of {limit} done)", wait.as_secs(), owed.tries));
                pass.wait = Some(pass.wait.map_or(wait, |w| w.min(wait)));
                pass.owed.push(format!("{}: {error} (try {} of {limit})", p.package, owed.tries));
            }
            None => {
                say(format!("{error}; giving up"));
                pass.gave_up.push((job_name, error));
            }
        }
    }
    // Only what is done with goes: a job still running may be holding files beside it.
    let _ = std::fs::remove_dir(&dir);
    pass
}

/// The held files are not to be published: the versions they half-made go, then they do. Those
/// whose version couldn't be removed stay, for the dispatcher's sweep to try again. So do those a
/// run newer than `run` holds; with `only`, so do all but those jobs'.
pub(crate) fn drop_held(forge: &Forge, repo_name: &str, sha: &str, run: u64, only: Option<&[(String, String)]>, why: &str) {
    let lock = held_lock(forge, repo_name, sha);
    let _g = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = held_dir(forge, repo_name, sha);
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    let worker = crate::forge::InProcess::new(forge);
    for e in entries.flatten() {
        let held = e.path();
        if only.is_some_and(|jobs| !jobs.iter().any(|(j, _)| j.replace('/', "__") == e.file_name().to_string_lossy())) {
            continue;
        }
        if held_meta(&held).is_ok_and(|m| m["run"].as_u64().is_some_and(|r| r > run)) || !remove_half_made(forge, repo_name, sha, &held) {
            continue;
        }
        if let Ok(m) = held_meta(&held)
            && let Some(log) = m["log"].as_str()
            && let Err(e) = worker.append_log(Path::new(log), format!("microforge: publish: {why}: nothing signed or published\n").as_bytes())
        {
            eprintln!("mf ci: {repo_name}@{}: logging dropped publish: {e:#}", &sha[..12.min(sha.len())]);
        }
        remove_dir_best_effort(&held);
    }
    let _ = std::fs::remove_dir(&dir);
}

/// Says on the note that a job's publish was given up on. The caller writes it, and only then
/// drops the files: stopped between the two, the job is an error, never a pass with nothing held.
pub(crate) fn mark_publish_failed(n: &mut CiNote, gave_up: &[(String, String)]) -> String {
    for (job, why) in gave_up {
        if let Some(j) = n.jobs.iter_mut().find(|j| &j.job == job) {
            j.status = "error".into();
            j.summary = Some(format!("{PUBLISH_FAILED}{why}"));
        }
    }
    format!("{PUBLISH_FAILED}{}", gave_up.iter().map(|(j, w)| format!("{j}: {w}")).collect::<Vec<_>>().join("; "))
}

/// `summary` without what it said of a publish owed, and with `owed` if there is one.
fn with_owed(summary: Option<&str>, owed: &[String]) -> Option<String> {
    let was = summary.and_then(|s| match s.find(PUBLISHING) {
        Some(i) => Some(s[..i].trim_end_matches("; ")).filter(|s| !s.is_empty()),
        None => Some(s),
    });
    if owed.is_empty() {
        return was.map(str::to_string);
    }
    let now = format!("{PUBLISHING}{}", owed.join("; "));
    Some(was.map_or(now.clone(), |w| format!("{w}; {now}")))
}

pub(crate) fn owed_summary(n: &mut CiNote, owed: &[String]) {
    n.summary = with_owed(n.summary.as_deref(), owed);
}

/// A run's verdict is final (mf-3mx): passed, its held files are signed and published; anything
/// else, they are dropped. A publish that fails here for what may pass stays held, and is tried
/// again by the dispatcher's sweep (mf-6k3t). A run whose gating jobs were stopped because main's
/// head runs them (mf-myo.4) may pass on the jobs left, but those stopped never passed here: its
/// held files are dropped too.
pub(crate) fn release_held(forge: &Forge, repo_name: &str, repo: &Path, note: &CiNote) {
    if !held_dir(forge, repo_name, &note.sha).exists() {
        return;
    }
    let handed: Vec<&str> = note.jobs.iter().filter(|j| crate::ci::handed_to_head(j)).map(|j| j.job.as_str()).collect();
    if note.status != "pass" || !handed.is_empty() {
        let why = match handed.is_empty() {
            true => format!("run {} ended {}", note.run, note.status),
            false => format!("run {}'s {} never passed here (main's head runs them)", note.run, handed.join(", ")),
        };
        drop_held(forge, repo_name, &note.sha, note.run, None, &why);
        return;
    }
    let pass = publish_pass(forge, repo_name, repo, note, &mut HashMap::new());
    if pass.overtaken {
        return;
    }
    // The note as it is now, changed under the lock its writers take: a later run of the commit
    // has its own.
    let failed = pass.owed.is_empty() && !pass.gave_up.is_empty();
    let written = forge.update_ci_note(repo, &note.sha, |n| {
        if n.run != note.run || !matches!(n.status.as_str(), "pass" | "error") {
            return false;
        }
        let before = serde_json::to_value(&*n).ok();
        if failed {
            let why = mark_publish_failed(n, &pass.gave_up);
            // A continue-on-error job's counts for the run as any failure of such a job does.
            let allowed = crate::ci::continue_on_error_jobs(repo, &n.sha, &n.git_ref);
            if pass.gave_up.iter().all(|(j, _)| allowed.contains(j)) {
                n.summary = Some(crate::ci::verdict(n, &allowed).1);
            } else {
                n.summary = Some(why);
                n.status = "error".into();
            }
            crate::ci_causes::decide_and_keep(forge, repo_name, n);
        } else {
            owed_summary(n, &pass.owed);
        }
        serde_json::to_value(&*n).ok() != before
    });
    let (n, changed) = match written {
        Ok(Some(w)) => w,
        Ok(None) => return,
        Err(e) => {
            eprintln!("mf ci: {repo_name}@{}: writing the CI note for its publish: {e:?}", &note.sha[..12.min(note.sha.len())]);
            return;
        }
    };
    if failed && n.run == note.run {
        drop_held(forge, repo_name, &note.sha, note.run, Some(&pass.gave_up), "given up");
        // Only for main's head: an older commit's end, found at a restart or by the sweep, says
        // nothing about main now.
        if changed && n.status == "error" && n.git_ref == MAIN && git::resolve(repo, MAIN).ok().flatten().as_deref() == Some(n.sha.as_str()) {
            crate::issues::main_finished(&forge.root, repo_name, &n);
            crate::wake::main_finished(&forge.root, repo_name, &n);
        }
    }
}
