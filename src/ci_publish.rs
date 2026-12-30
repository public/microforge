//! Publishing from CI (mf-b38.4, split out of ci.rs): which jobs publish and sign, holding a
//! signed run's files until its verdict, running a publishing job as main's workflow had it before
//! the merge (mf-spl.6), and the packages and release names forge and the tags ask about. It
//! changes with release signing, not with how a run is planned or a job executed.

use crate::base::{CiNote, Error, JobResult, MAIN};
use crate::ci::{JobCtx, WorkflowFileError, depends_on, has_dependent, read_workflow_files, remove_dir_best_effort, workflow_files};
use crate::ci_worker::{Worker, publish_matches};
use crate::forge::{Forge, PublishFail};
use crate::git;
use crate::hooks::Job;
use crate::workflow::{self, PlannedJob};
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Whether a publishing job's files wait for the run's gating jobs: always when signed (mf-3mx),
/// and when unsigned unless another planned job needs its package as soon as it passes (mf-1l4,
/// as mf's own deploy needs mf-main from the run that builds it).
/// What the store has of one publishing job's package for a commit (mf-hvgm).
#[derive(Debug)]
pub(crate) enum Stored {
    /// CI's, finished, with its signatures.
    Whole,
    /// CI's publish of it began and never finished.
    Unfinished,
    /// A version of that name that CI didn't publish for this commit: whose it is. Never ours.
    Foreign(String),
    Missing,
    /// The store couldn't be asked: nobody knows.
    Unreadable(String),
}

/// One look at the store, which takes no lock and never waits.
pub(crate) fn stored(forge: &Forge, repo: &str, sha: &str, job: &str, p: &workflow::Publish) -> Stored {
    let v = match forge.package_version(repo, &p.package, &p.version_for(sha)) {
        Ok(v) => v,
        Err(Error::NotFound(_)) => return Stored::Missing,
        Err(e) => return Stored::Unreadable(format!("{e:?}")),
    };
    if v.created_by != crate::ci_worker::CI_PUBLISHER {
        return Stored::Foreign(format!("uploaded by {}, not by CI", v.created_by));
    }
    if let Some(of) = v.commit.as_deref().filter(|c| *c != sha) {
        return Stored::Foreign(format!("published by CI for commit {}", &of[..12.min(of.len())]));
    }
    // One before mf-6k3t may be half-made and not say so: each pattern it signs has a signature.
    let has = |name: &str| v.files.iter().any(|f| f.name == name);
    let signed = p.sign.iter().all(|s| {
        let last = s.rsplit('/').next().unwrap_or(s);
        v.files.iter().any(|f| workflow::path_match(last, &f.name) && has(&format!("{}.sig", f.name)))
    });
    match v.unfinished || !signed || v.job.as_deref().is_some_and(|j| j != job) {
        true => Stored::Unfinished,
        false => Stored::Whole,
    }
}

/// Why a commit's version that isn't in the store is meant not to be: someone deleted it, or
/// retention expired it.
enum Removed {
    No,
    Deleted,
    Expired,
}

fn removed(forge: &Forge, repo: &str, package: &str, version: &str) -> Result<Removed> {
    let c = crate::store::open(&forge.root.dir)?;
    Ok(match () {
        () if crate::store::deleted_get(&c, repo, package, version)? => Removed::Deleted,
        () if crate::store::expired_get(&c, repo, package, version)?.is_some() => Removed::Expired,
        () => Removed::No,
    })
}

/// A signing publish on a server with no [release] key publishes nothing, and its job passes.
fn publishes_nothing(forge: &Forge, p: &workflow::Publish) -> bool {
    !p.sign.is_empty() && matches!(crate::release::ReleaseConfig::load(&forge.root), Ok(None))
}

/// The jobs a run keeps from the commit's last note, and what was found of their packages.
#[derive(Debug, Default)]
pub(crate) struct Kept {
    pub(crate) jobs: Vec<JobResult>,
    /// Why the store couldn't say whether a kept job's package is there: the job stays kept.
    pub(crate) unread: Vec<String>,
    /// A publishing job that passed on main isn't kept, as its package is lost: it runs again.
    pub(crate) lost: bool,
}

/// A main run keeps a publishing job's pass only if its package is there, or is still owed, or was
/// never to be (mf-hvgm): a run that failed after the job passed dropped its held files, and a
/// pass kept from it would publish nothing, ever.
pub(crate) fn recheck_publishers(forge: &Forge, repo: &Path, job: &Job, prior: &CiNote, kept: &mut Kept) {
    let short = &job.sha[..12.min(job.sha.len())];
    let branch_prior = prior.git_ref != MAIN;
    let mut plan = match workflow_files(repo, &job.sha).and_then(|f| workflow::plan(&f, "main")) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("mf ci: {}@{short}: reading publishing workflows: {e:#}", job.repo);
            return;
        }
    };
    // What the run itself will plan: a publish block main didn't have before the merge is not run.
    publish_from_main_before(repo, &job.sha, workflow::Trigger::Push, &mut plan);
    let on_main = match git::resolve(repo, MAIN).and_then(|m| match m {
        Some(m) => Ok(m == job.sha || git::is_ancestor(repo, &job.sha, &m)?),
        None => Ok(false),
    }) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("mf ci: {}@{short}: checking whether it is on main: {e:#}", job.repo);
            true
        }
    };
    // Files are held until their publish is over. A run that ended otherwise than in a pass, or
    // whose gating jobs main's head took, is about to drop them (it writes its verdict first).
    let still_due = !branch_prior && matches!(prior.status.as_str(), "pass" | "running" | "queued" | "pending") && !prior.jobs.iter().any(crate::ci::handed_to_head);
    let held = held_dir(forge, &job.repo, &job.sha);
    let mut drop = vec![];
    let mut expired = vec![];
    for j in &plan {
        let Some(p) = &j.publish else { continue };
        let Some(k) = kept.jobs.iter().find(|k| k.job == j.id) else { continue };
        if !on_main || publishes_nothing(forge, p) {
            if branch_prior {
                drop.push(j.id.clone());
            }
            continue;
        }
        // Held before the store: a publish lets its files go only once its version is whole.
        if still_due && held_meta(&held.join(j.id.replace('/', "__"))).is_ok_and(|m| m["run"].as_u64() == k.run) {
            continue;
        }
        let version = p.version_for(&job.sha);
        let found = match stored(forge, &job.repo, &job.sha, &j.id, p) {
            Stored::Whole => continue,
            Stored::Missing => removed(forge, &job.repo, &p.package, &version).map_err(|e| format!("{e:#}")),
            Stored::Unfinished | Stored::Foreign(_) => Ok(Removed::No),
            Stored::Unreadable(why) => Err(why),
        };
        match found {
            // Deleted on purpose: no automatic run brings it back.
            Ok(Removed::Deleted) => {}
            Ok(Removed::Expired) => expired.push(j.id.clone()),
            Ok(Removed::No) => {
                drop.push(j.id.clone());
                kept.lost |= !branch_prior;
            }
            // A branch's pass is never enough for main: publish, which looks again.
            Err(_) if branch_prior => drop.push(j.id.clone()),
            Err(why) => {
                eprintln!("mf ci: {}@{short}: {}: reading whether {} {version} is published: {why}", job.repo, j.id, p.package);
                kept.unread.push(format!("{} {version}: {why}", p.package));
            }
        }
    }
    // What retention expired is built again only for a job still to run that needs it.
    for id in expired {
        if plan.iter().any(|d| depends_on(&plan, &d.id, &id) && (drop.contains(&d.id) || !kept.jobs.iter().any(|k| k.job == d.id))) {
            drop.push(id);
            kept.lost |= !branch_prior;
        }
    }
    kept.jobs.retain(|k| !drop.contains(&k.job));
}

/// Whether the signed publishers a consumer needs have their packages ready for it.
#[derive(Debug, PartialEq)]
pub(crate) enum Ready {
    Yes,
    /// Still at work, or their files are held for this run's release.
    Wait,
    /// The store couldn't be asked: ask again, for a while.
    Unreadable(String),
    /// The package isn't coming: the consumer can't run.
    Never(String),
}

pub(crate) fn signed_publish_ready(forge: &Forge, repo: &str, sha: &str, n: &CiNote, plan: &[PlannedJob], publishers: &[usize]) -> Ready {
    let mut all = Ready::Yes;
    for &pi in publishers {
        let j = &plan[pi];
        let Some(p) = &j.publish else { continue };
        let Some(st) = n.jobs.iter().find(|r| r.job == j.id) else { return Ready::Wait };
        // Held first: files are held until their publish is over, tries and all, and a publisher
        // kept from the run a restart cut off may still have its own to publish (mf-6k3t).
        if held_dir(forge, repo, sha).join(j.id.replace('/', "__")).exists() {
            all = Ready::Wait;
            continue;
        }
        if publishes_nothing(forge, p) {
            continue;
        }
        let version = p.version_for(sha);
        let what = format!("{} {version}", p.package);
        let one = match stored(forge, repo, sha, &j.id, p) {
            Stored::Whole => continue,
            Stored::Unreadable(why) => Ready::Unreadable(format!("can't read the package store to see whether {what} is published: {why}")),
            _ if st.status != "pass" => Ready::Wait,
            // It passed and nothing is held, so no publish of it is to come: waiting wouldn't end.
            Stored::Unfinished => Ready::Never(format!("{what} isn't published whole by {} and nothing is left to finish it: `mf package delete {} {version}`, then `mf ci run main` builds it again", j.id, p.package)),
            // Uploaded by hand: deleting it and running main again is the repair. CI's own build of
            // another commit is that commit's: left alone.
            Stored::Foreign(whose) if whose.starts_with("uploaded by ") => Ready::Never(format!("{what} was {whose}: `mf package delete {} {version}`, then `mf ci run main` builds it again", p.package)),
            Stored::Foreign(whose) => Ready::Never(format!("{what} was {whose}")),
            Stored::Missing => match removed(forge, repo, &p.package, &version) {
                Ok(Removed::Deleted) => Ready::Never(format!("{what} was deleted: `mf ci run main` builds it again")),
                Ok(Removed::Expired) => Ready::Never(format!("{what} expired (retention): `mf ci run main` builds it again")),
                Ok(Removed::No) => Ready::Never(format!("{what} isn't published: `mf ci run main` builds it again")),
                Err(e) => Ready::Unreadable(format!("can't tell why {what} is missing: {e:#}")),
            },
        };
        match one {
            Ready::Never(_) => return one,
            Ready::Unreadable(_) => all = one,
            _ if all == Ready::Yes => all = one,
            _ => {}
        }
    }
    all
}

pub(crate) fn hold_publish(plan: &[PlannedJob], job: &PlannedJob) -> bool {
    job.publish.as_ref().is_some_and(|p| !p.sign.is_empty() || !has_dependent(plan, &job.id))
}

/// The publish blocks that sign among what a push of main runs (mf-wgx.13): a tag releases their
/// builds, so none that only something else makes.
pub fn signed_publishes(repo: &Path) -> Result<Vec<workflow::Publish>> {
    let Some(main) = git::resolve(repo, MAIN)? else {
        if git::ref_absent(repo, MAIN)? {
            return Ok(vec![]);
        }
        bail!("main's commit can't be read");
    };
    let plan = workflow_files(repo, &main).and_then(|f| workflow::plan(&f, "main")).context("reading main's workflows")?;
    let mut v: Vec<workflow::Publish> = plan.into_iter().filter_map(|j| j.publish).filter(|p| !p.sign.is_empty()).collect();
    v.sort_by(|a, b| a.package.cmp(&b.package));
    v.dedup_by(|a, b| a.package == b.package);
    Ok(v)
}

/// The package a signed build is released in under a tag (mf-wgx.13): `wicket-main` ->
/// `wicket-release`, anything else `<package>-release`. Its versions are tags, never commits.
pub fn release_package(package: &str) -> String {
    format!("{}-release", package.strip_suffix("-main").unwrap_or(package))
}

/// Why mf can't tell what main's workflows publish.
#[derive(Debug)]
pub enum Unknown {
    /// A workflow file on main doesn't read as one: so until someone repairs it.
    Broken { file: String, why: anyhow::Error },
    /// git or the disk failed: it may work the next time.
    Failed(anyhow::Error),
}

/// The publish blocks of every workflow on main, whatever starts it: push, schedule or merge
/// queue. A publish block of a workflow that never runs on main is its own business (and isn't
/// checked); anything else in main's workflow files that doesn't read is Broken. Empty where
/// there is no main, or it has no workflows.
pub fn publishers(repo: &Path) -> Result<Vec<workflow::Publish>, Unknown> {
    if let Some(main) = git::resolve(repo, MAIN).map_err(Unknown::Failed)? {
        let files = read_workflow_files(repo, &main).map_err(|e| match e {
            WorkflowFileError::Broken { file, why } => Unknown::Broken { file, why },
            WorkflowFileError::Failed(e) => Unknown::Failed(e),
        })?;
        let mut v = vec![];
        for w in files {
            let read = || -> Result<Vec<workflow::Publish>> {
                let wf = workflow::parse(&w.text)?;
                let runs = workflow::runs_on_main(&wf);
                let mut v = vec![];
                for p in wf.jobs.values().filter_map(|j| j.publish.as_ref()) {
                    // A publish block of a workflow that never runs on main can't publish
                    // anything, so it isn't checked.
                    match workflow::check_publish(p) {
                        Ok(p) => v.push(p),
                        Err(_) if !runs => {}
                        Err(e) => return Err(e),
                    }
                }
                Ok(v)
            };
            v.extend(read().map_err(|why| Unknown::Broken { file: w.file, why })?);
        }
        return Ok(v);
    }
    // (`resolve` says None for a ref whose commit can't be read, too.)
    match git::ref_absent(repo, MAIN).map_err(Unknown::Failed)? {
        true => Ok(vec![]),
        false => Err(Unknown::Failed(anyhow::anyhow!("{}: main's commit can't be read", repo.display()))),
    }
}

/// The packages whose versions are CI's alone to create, read from main itself, never a branch
/// (mf-gah.2): those any of its workflows publishes, and the release package of each that signs.
pub fn ci_packages(repo: &Path) -> Result<Vec<String>, Unknown> {
    let mut v: Vec<String> = publishers(repo)?.into_iter().flat_map(|p| [(!p.sign.is_empty()).then(|| release_package(&p.package)), Some(p.package)]).flatten().collect();
    v.sort();
    v.dedup();
    Ok(v)
}

/// Where mf records main as it was before a commit was merged onto it (mf-spl.6).
pub fn base_ref(sha: &str) -> String {
    format!("refs/mf/base/{sha}")
}

/// Whether `now` is `was` but publishing a subset of its files, each signed exactly as before:
/// trusted, as it can only publish less.
pub(crate) fn only_narrows(now: &PlannedJob, was: &PlannedJob) -> bool {
    let (Some(np), Some(wp)) = (&now.publish, &was.publish) else { return false };
    // The whole job but its publish block, so that a new field of it is compared too.
    let rest = |j: &PlannedJob| format!("{:?}", PlannedJob { publish: None, ..j.clone() });
    rest(now) == rest(was)
        && np.package == wp.package
        && np.version == wp.version
        && !np.files.is_empty()
        && np.files.iter().all(|f| wp.files.contains(f))
        && np.files.iter().all(|f| np.sign.contains(f) == wp.sign.contains(f))
        && np.sign.iter().all(|s| np.files.contains(s))
}

/// On main, a job that publishes (and so may sign) runs as main's workflows had it before this
/// commit was merged, never as the merged commit says (mf-spl.6): a branch can't change what
/// gets signed by merging. A scheduled run is held to what main's same schedules planned before,
/// any other run to what a push planned. One main didn't have so as a publishing job publishes
/// nothing this time, and so does every publishing job of a commit mf has no record of main
/// before (one merged by an older mf), except a repo's first commit. Each says why in
/// `unpublished`, which the job's summary shows.
pub fn publish_from_main_before(repo: &Path, sha: &str, trigger: workflow::Trigger, plan: &mut [PlannedJob]) {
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
    // A schedule-only workflow is in no push's plan (mf-k72x).
    let (planned, such) = match trigger {
        workflow::Trigger::Schedule(_) => (trigger, "scheduled publishing job"),
        workflow::Trigger::Push | workflow::Trigger::Queue => (workflow::Trigger::Push, "publishing job"),
    };
    let before: Option<Vec<PlannedJob>> = match &base {
        Some(b) => match workflow_files(repo, b).and_then(|f| workflow::plan_for(&f, "main", planned)) {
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
                    j.notice = Some(format!("microforge: main before this merge ({}) had no {such} {}: it publishes nothing until a later merge", &b[..12], j.id));
                    j.unpublished = Some(format!("main before this merge ({}) had no such {such}", &b[..12]));
                }
            },
            _ if root => {}
            _ => {
                j.publish = None;
                j.notice = Some("microforge: mf has no record of main before this commit was merged, so this job publishes nothing (mf-spl.6)".into());
                // Also where there is a record but main's workflows there can't be read.
                j.unpublished = Some(match &base {
                    Some(b) => format!("main's workflows before this merge ({}) can't be read", &b[..12]),
                    None => "mf has no record of main before this merge".into(),
                });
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
    let mut older = vec![];
    for e in entries.flatten() {
        let held = e.path();
        if only.is_some_and(|jobs| !jobs.iter().any(|(j, _)| j.replace('/', "__") == e.file_name().to_string_lossy())) {
            continue;
        }
        if held_meta(&held).is_ok_and(|m| m["run"].as_u64().is_some_and(|r| r > run)) || !remove_half_made(forge, repo_name, sha, &held) {
            continue;
        }
        if let Ok(m) = held_meta(&held) {
            let mut line = format!("publish: {why}: nothing signed or published");
            // An older run's files, which its note still says it built (mf-hvgm).
            if let (Some(of), Some(package), Some(job)) = (m["run"].as_u64().filter(|r| *r < run), m["publish"]["package"].as_str(), m["job"].as_str()) {
                line = format!("publish: {why}: run {of}'s {package} was built, not published");
                eprintln!("mf ci: {repo_name}@{}: {line}", &sha[..12.min(sha.len())]);
                older.push((of, job.to_string(), format!("built, not published: {why}")));
            }
            if let Some(log) = m["log"].as_str()
                && let Err(e) = worker.append_log(Path::new(log), format!("microforge: {line}\n").as_bytes())
            {
                eprintln!("mf ci: {repo_name}@{}: logging dropped publish: {e:#}", &sha[..12.min(sha.len())]);
            }
        }
        remove_dir_best_effort(&held);
    }
    let _ = std::fs::remove_dir(&dir);
    drop(_g);
    if older.is_empty() {
        return;
    }
    let noted = forge.repo(repo_name).and_then(|repo| {
        forge.update_ci_note(&repo, sha, |n| {
            let mut changed = false;
            for (of, job, said) in &older {
                if let Some(j) = n.jobs.iter_mut().find(|j| &j.job == job && j.run == Some(*of)) {
                    j.summary = Some(said.clone());
                    changed = true;
                }
            }
            changed
        })
    });
    if let Err(e) = noted {
        eprintln!("mf ci: {repo_name}@{}: noting the dropped publish: {e:?}", &sha[..12.min(sha.len())]);
    }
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
            if pass.gave_up.iter().all(|(j, _)| n.jobs.iter().any(|r| &r.job == j && crate::ci::may_fail(r, &allowed))) {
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
