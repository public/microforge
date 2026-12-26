//! Publishing from CI (mf-b38.4, split out of ci.rs): which jobs publish and sign, holding a
//! signed run's files until its verdict, running a publishing job as main's workflow had it before
//! the merge (mf-spl.6), and the packages and release names forge and the tags ask about. It
//! changes with release signing, not with how a run is planned or a job executed.

use crate::base::{CiNote, MAIN};
use crate::ci::{JobCtx, has_dependent, remove_dir_best_effort, workflow_files};
use crate::ci_worker::{Worker, publish_matches};
use crate::forge::Forge;
use crate::git;
use crate::workflow::{self, PlannedJob};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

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
        if st.status == "pass" && st.run.is_some_and(|r| r != run) {
            return true;
        }
        // Held first: files are held until their publish is over, tries and all (mf-6k3t).
        if held_dir(forge, repo, sha).join(j.id.replace('/', "__")).exists() {
            return false;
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
    let held = held_dir(ctx.forge, ctx.repo_name, ctx.sha).join(job.id.replace('/', "__"));
    remove_dir_best_effort(&held);
    let files = held.join("files");
    for (rel, path) in publish_matches(dir, &p.files)? {
        let to = files.join(&rel);
        std::fs::create_dir_all(to.parent().context("a held file's directory")?)?;
        std::fs::copy(&path, &to).with_context(|| format!("holding {rel}"))?;
    }
    let meta = serde_json::json!({ "job": job.id, "run": ctx.run, "attempt": ctx.attempt, "log": log_path, "publish": p });
    // Renamed into place: a release under way must never read half of it, and drop the files.
    let tmp = held.join("publish.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&meta)?)?;
    std::fs::rename(&tmp, held.join("publish.json"))?;
    let why = match p.sign.is_empty() {
        true => "so it waits for the run's gating jobs to pass (mf-1l4)",
        false => "is signed, so it waits for the run's gating jobs to pass (mf-3mx)",
    };
    if let Err(e) = worker.append_log(log_path, format!("microforge: publish: {} {why}\n", p.package).as_bytes()) {
        eprintln!("mf ci: {}@{}: logging publishing {}: {e:#}", ctx.repo_name, &ctx.sha[..12.min(ctx.sha.len())], p.package);
    }
    Ok(())
}

/// Where a commit's held publishing files wait for its run's gating jobs (mf-3mx, mf-1l4).
pub(crate) fn held_dir(forge: &Forge, repo_name: &str, sha: &str) -> PathBuf {
    forge.root.dir.join("publish-held").join(repo_name).join(sha)
}

/// A run's verdict is final (mf-3mx): passed, its held files are signed and published; anything
/// else, they are dropped. Also called mid-run once all the gating jobs have passed (mf-1l4). A run
/// whose gating jobs were stopped because main's head runs them (mf-myo.4) may pass on the jobs
/// left, but those stopped never passed here: its held files are dropped too.
pub(crate) fn release_held(forge: &Forge, repo_name: &str, repo: &Path, note: &CiNote) {
    let dir = held_dir(forge, repo_name, &note.sha);
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    let worker = crate::forge::InProcess::new(forge);
    let handed: Vec<&str> = note.jobs.iter().filter(|j| crate::ci::handed_to_head(j)).map(|j| j.job.as_str()).collect();
    if note.status == "pass" && handed.is_empty() {
        for e in entries.flatten() {
            let held = e.path();
            // None yet: a job of the run is still putting its files there.
            if !held.join("publish.json").exists() {
                continue;
            }
            let meta: serde_json::Value = match std::fs::read(held.join("publish.json")).map_err(anyhow::Error::from).and_then(|b| Ok(serde_json::from_slice(&b)?)) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("mf ci: {repo_name}@{}: a held publish unreadable: {e:#}", &note.sha[..12]);
                    remove_dir_best_effort(&held);
                    continue;
                }
            };
            let (Some(job_id), Ok(p), Some(log)) = (meta["job"].as_str(), serde_json::from_value::<workflow::Publish>(meta["publish"].clone()), meta["log"].as_str()) else {
                // Left behind, it would keep its consumers from ever being ready.
                eprintln!("mf ci: {repo_name}@{}: a held publish incomplete: {}", &note.sha[..12], held.display());
                remove_dir_best_effort(&held);
                continue;
            };
            let log = Path::new(log);
            let what = match p.sign.is_empty() {
                true => "publishing",
                false => "signing and publishing",
            };
            if let Err(e) = worker.append_log(log, format!("microforge: publish: run {}'s gating jobs all passed: {what} {}\n", note.run, p.package).as_bytes()) {
                eprintln!("mf ci: {repo_name}@{}: logging publishing {}: {e:#}", &note.sha[..12], p.package);
            }
            let files = held.join("files");
            let req = crate::ci_worker::PublishRequest {
                repo: repo_name,
                repo_path: repo,
                run: meta["run"].as_u64().unwrap_or(note.run),
                attempt: meta["attempt"].as_u64().unwrap_or(1) as u32,
                sha: &note.sha,
                git_ref: &note.git_ref,
                job_id,
                publish: &p,
                dir: &files,
                log_path: log,
            };
            if let Err(e) = worker.publish_files(&req) {
                eprintln!("mf ci: {repo_name}@{}: publishing {}: {e:#}", &note.sha[..12], p.package);
                if let Err(log_err) = worker.append_log(log, format!("microforge: {e:#}\n").as_bytes()) {
                    eprintln!("mf ci: {repo_name}@{}: logging publishing {}: {log_err:#}", &note.sha[..12], p.package);
                }
            }
            remove_dir_best_effort(&held);
        }
        // Only what is done with goes: a job still running may be holding files beside it.
        let _ = std::fs::remove_dir(&dir);
    } else {
        for e in entries.flatten() {
            let path = e.path().join("publish.json");
            let log = match std::fs::read(&path) {
                Ok(b) => match serde_json::from_slice::<serde_json::Value>(&b) {
                    Ok(m) => m["log"].as_str().map(str::to_string),
                    Err(e) => {
                        eprintln!("mf ci: {repo_name}@{}: unreadable held publish {}: {e}", &note.sha[..12], path.display());
                        None
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => {
                    eprintln!("mf ci: {repo_name}@{}: reading held publish {}: {e}", &note.sha[..12], path.display());
                    None
                }
            };
            let why = match handed.is_empty() {
                true => format!("run {} ended {}", note.run, note.status),
                false => format!("run {}'s {} never passed here (main's head runs them)", note.run, handed.join(", ")),
            };
            if let Some(l) = log
                && let Err(e) = worker.append_log(Path::new(&l), format!("microforge: publish: {why}: nothing signed or published\n").as_bytes())
            {
                eprintln!("mf ci: {repo_name}@{}: logging dropped publish: {e:#}", &note.sha[..12]);
            }
        }
        remove_dir_best_effort(&dir);
    }
}
