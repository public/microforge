//! The CI worker. It takes jobs from the spool, reads the commit's workflows
//! (`.mf/workflows/*.yml`), and runs each triggered job in a fresh checkout,
//! on an executor mf.toml's [ci] names: under bubblewrap on this host, or in a
//! one-job wicket box (`sandbox = "wicket"`). It writes every verdict itself,
//! from the exit status it saw: the job gets no credentials, no network and no
//! view of the data root, so it cannot write its own result.
//!
//! What a job gets is the server's business: mf.toml's `[ci]` defines runner
//! profiles, and a job's `runs-on` picks one. It is re-read for every run and is
//! never read from the branch under test.

use crate::ci_spawn::{self, SpawnRunner, box_started_now, clear_current_job, me, set_current_job, take_box_started, without_permit};
pub use crate::ci_spawn::{OUT_MAX_BYTES, OUT_MAX_FILES, job_box_started, running_since};
#[cfg(test)]
pub use crate::ci_spawn::box_started_for_test;
#[cfg(test)]
use crate::ci_spawn::test_permit;
use crate::base::{CiNote, JobResult, JobWarning, MAIN, now};
use crate::config::Root;
use crate::forge::Forge;
use crate::git;
use crate::hooks::Job;
pub use crate::ci_worker::{ANNOTATION_NOTES, CI_PUBLISHER};
use crate::ci_worker::Worker;
pub(crate) use crate::ci_worker::publish_matches;
#[cfg(test)]
pub(crate) use crate::ci_worker::store_annotations;
use crate::workflow::{self, PlannedJob};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// `[ci]` in the server's mf.toml (deploy/mf.toml.example, `mf config example`).
/// Nothing here has a built-in default: `sandbox`, `jobs`, `timeout_s` and
/// `[ci.env]` PATH and HOME are required, and so are `memory` and `cpus` for the
/// box sandboxes, `[ci.wicket] bin` for "wicket" and `[ci.spawn]` gateway and
/// feed_port for "spawn". `[ci]` itself is the `default` runner profile;
/// `[ci.profile.<name>]` inherits from it, and a job picks one with `runs-on`.
///
/// With "wicket" or "spawn" each job runs in a box with no reach, so no network,
/// and nothing of this host but its checkout and script. A box can't see host
/// paths, so there `ro_binds` and `overlays` name paths *in the image*, set up
/// before the job runs: a read-only path is linked where the job looks for it,
/// an overlay is copied there, writable.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CiConfig {
    timeout_s: Option<u64>,
    /// The most CI jobs this server runs at once, across all runs.
    jobs: Option<usize>,
    sandbox: Option<String>,
    wicket: Option<WicketConfig>,
    spawn: Option<SpawnConfig>,
    image: Option<String>,
    memory: Option<String>,
    cpus: Option<u32>,
    #[serde(default)]
    ro_binds: Vec<String>,
    #[serde(default)]
    overlays: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    profile: BTreeMap<String, ProfileConfig>,
}

/// `[wicket]`: how mf starts a job's box.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WicketConfig {
    bin: Option<String>,
    node: Option<String>,
}

/// `[spawn]`: an mf in a wicket box, starting each job's box through its gateway.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnConfig {
    gateway: Option<String>,
    feed_port: Option<u16>,
    start_timeout_s: Option<u64>,
    fetch: Option<FetchConfig>,
    /// The URLs that name this forge's git (mf-zpy), e.g. "https://home1.local:20000/git/".
    #[serde(default)]
    git_urls: Vec<String>,
    /// `[ci.spawn.git_reads]`: repo = [the repos its CI boxes may fetch], read-only (mf-zpy).
    #[serde(default)]
    git_reads: BTreeMap<String, Vec<String>>,
}

/// `[ci.spawn.fetch]`: the box that downloads a job's crates before it (mf-wgx.10).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchConfig {
    reach: Option<Vec<String>>,
    memory: Option<String>,
    cpus: Option<u32>,
    timeout_s: Option<u64>,
    seed: Option<String>,
    skip: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileConfig {
    timeout_s: Option<u64>,
    image: Option<String>,
    memory: Option<String>,
    cpus: Option<u32>,
    #[serde(default)]
    ro_binds: Vec<String>,
    #[serde(default)]
    overlays: Vec<String>,
    /// `false`: this profile's boxes get none of [ci]'s own ro_binds and overlays, only its own
    /// (mf-xxc: the web image has no cargo registry for [ci]'s binds to come from).
    inherit_binds: Option<bool>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    /// Before each job, a fetch box downloads the crates its lockfiles name ([ci.spawn.fetch]).
    fetch: Option<bool>,
    /// Jobs run by an outside runner (`mf runner`, mf-chb.9), not in this server's sandbox.
    runner: Option<bool>,
    /// For a runner profile: the repos, workflow files (stems) and refs it serves.
    repos: Option<Vec<String>>,
    workflows: Option<Vec<String>>,
    refs: Option<Vec<String>>,
    /// On main, this profile's jobs go to this runner profile instead, whose machine keeps a warm
    /// build cache (mf-7b2.5); everywhere else they run here, cold.
    warm: Option<String>,
    /// The wicket nodes its job boxes go to first (soft: another is used when none of these has
    /// room), and the only ones they may use (hard), for sandbox = "spawn" (wk-6ynry.81): a heavy
    /// job on the fast machine, as mf's own tests on home1 (Alex, 2026-12-10).
    #[serde(default)]
    prefer: Vec<String>,
    #[serde(default)]
    only: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Sandbox {
    Bwrap,
    /// Each job in a one-job wicket box.
    Wicket(WicketRunner),
    /// Each job in a child box of mf's own wicket box, started through its
    /// gateway (mf running as a wicket program: ci_spawn).
    Spawn(SpawnRunner),
    /// Runs the job directly. Only for places bwrap cannot run, such as
    /// microforge's own tests inside its CI.
    None,
    /// No CI on this server: every run is an `error` verdict saying so. For a
    /// server that has no way to sandbox jobs (mf in a wicket box, where bwrap
    /// can't nest), so a push never runs a job next to the data root.
    Off,
}

/// How jobs reach wicket.
#[derive(Debug, Clone, PartialEq)]
pub struct WicketRunner {
    pub bin: String,
    pub node: Option<String>,
}

/// A job's box, for `sandbox = "wicket"`.
#[derive(Debug, Clone, PartialEq)]
pub struct BoxSpec {
    /// None: the installation's agent image.
    pub image: Option<String>,
    pub memory: String,
    pub cpus: u32,
}

/// What a job running on one profile gets.
#[derive(Debug, Clone)]
pub struct Profile {
    /// The longest a job may run; a workflow's timeout-minutes can only lower it.
    pub timeout: Duration,
    /// (host path, path inside the job)
    pub ro_binds: Vec<(PathBuf, PathBuf)>,
    /// (host path, path inside the job): writable in the job, changes discarded.
    pub overlays: Vec<(PathBuf, PathBuf)>,
    pub env: BTreeMap<String, String>,
    pub boxed: BoxSpec,
    /// A fetch box first ([ci.spawn.fetch], mf-wgx.10).
    pub fetch: bool,
    /// Run by an outside runner, and what it serves (mf-chb.9).
    pub runner: Option<RunnerScope>,
    /// On main, run by this runner profile instead: a warm cache for trusted runs (mf-7b2.5).
    pub warm: Option<String>,
    /// Where its job boxes go (sandbox = "spawn"): the nodes tried first, and the only ones allowed.
    pub prefer: Vec<String>,
    pub only: Vec<String>,
}

/// What a runner profile serves: jobs of these repos, from these workflow files, on these refs.
#[derive(Debug, Clone, PartialEq)]
pub struct RunnerScope {
    pub repos: Vec<String>,
    pub workflows: Vec<String>,
    pub refs: Vec<String>,
}

#[derive(Debug)]
pub struct Settings {
    pub sandbox: Sandbox,
    pub profiles: BTreeMap<String, Profile>,
    /// The most jobs at once, across all runs.
    pub jobs: usize,
}



fn valid_memory(m: &str) -> bool {
    let (n, unit) = m.split_at(m.len().saturating_sub(1));
    matches!(unit, "k" | "m" | "g") && n.parse::<u64>().is_ok_and(|n| n > 0)
}

fn binds(list: &[String]) -> Result<Vec<(PathBuf, PathBuf)>> {
    list.iter()
        .map(|b| {
            let (host, inside) = b.split_once(':').unwrap_or((b, b));
            let (host, inside) = (PathBuf::from(host), PathBuf::from(inside));
            if !host.is_absolute() || !inside.is_absolute() {
                bail!("mf.toml: [ci] ro_binds and overlays must be absolute paths, got {b:?}");
            }
            Ok((host, inside))
        })
        .collect()
}

impl Settings {
    /// The `[ci]` table of the server's config file (mf.toml), re-read for every run.
    pub fn load(root: &Root) -> Result<Settings> {
        let ci = crate::config::serve::section(&root.config, "ci")?;
        let cfg: CiConfig = ci.try_into().with_context(|| format!("{}: [ci]", root.config.display()))?;
        Settings::from_config(cfg)
    }

    fn from_config(cfg: CiConfig) -> Result<Settings> {
        // Nothing here has a built-in default: what a job gets is this server's
        // own business, written down in mf.toml.
        fn need<T>(v: Option<T>, key: &str) -> Result<T> {
            v.with_context(|| format!("mf.toml: [ci] {key} is required"))
        }
        let jobs = need(cfg.jobs, "jobs")?;
        if jobs == 0 {
            bail!("mf.toml: [ci] jobs must be at least 1");
        }
        let has_wicket = cfg.wicket.is_some();
        let has_spawn = cfg.spawn.is_some();
        let sandbox = match need(cfg.sandbox.as_deref(), "sandbox (bwrap, wicket, spawn, off or none)")? {
            "bwrap" => Sandbox::Bwrap,
            "wicket" => {
                let w = need(cfg.wicket, "[ci.wicket] (for sandbox = \"wicket\")")?;
                Sandbox::Wicket(WicketRunner { bin: need(w.bin, "wicket.bin")?, node: w.node })
            }
            "spawn" => {
                let sp = need(cfg.spawn, "[ci.spawn] (for sandbox = \"spawn\")")?;
                let feed_port = need(sp.feed_port, "spawn.feed_port")?;
                if feed_port == 0 {
                    bail!("mf.toml: [ci.spawn] feed_port must be a port, not 0");
                }
                let start_timeout_s = need(sp.start_timeout_s, "spawn.start_timeout_s")?;
                if start_timeout_s == 0 {
                    bail!("mf.toml: [ci.spawn] start_timeout_s must be at least 1");
                }
                let fetch = match sp.fetch {
                    None => None,
                    Some(f) => {
                        let reach = need(f.reach, "spawn.fetch.reach")?;
                        if reach.is_empty() || reach.iter().any(|h| h.is_empty() || h.contains('/') || h.contains(':')) {
                            bail!("mf.toml: [ci.spawn.fetch] reach is a list of host names");
                        }
                        let memory = need(f.memory, "spawn.fetch.memory")?;
                        let cpus = need(f.cpus, "spawn.fetch.cpus")?;
                        if cpus == 0 || !valid_memory(&memory) {
                            bail!("mf.toml: [ci.spawn.fetch] memory must be like 512m or 2g and cpus at least 1");
                        }
                        let seed = PathBuf::from(need(f.seed, "spawn.fetch.seed")?);
                        if !seed.is_absolute() {
                            bail!("mf.toml: [ci.spawn.fetch] seed is an absolute path in the image");
                        }
                        Some(ci_spawn::Fetch {
                            reach,
                            memory,
                            cpus,
                            timeout: Duration::from_secs(need(f.timeout_s, "spawn.fetch.timeout_s")?),
                            seed,
                            skip: need(f.skip, "spawn.fetch.skip")?,
                        })
                    }
                };
                if !sp.git_reads.is_empty() && sp.git_urls.is_empty() {
                    bail!("mf.toml: [ci.spawn.git_reads] needs [ci.spawn] git_urls, the URLs that name this forge's git");
                }
                if let Some(u) = sp.git_urls.iter().find(|u| !(u.starts_with("https://") || u.starts_with("http://")) || !u.ends_with("/git/")) {
                    bail!("mf.toml: [ci.spawn] git_urls are like \"https://host:port/git/\", not {u:?}");
                }
                let git = ci_spawn::GitConfig { urls: sp.git_urls, reads: sp.git_reads };
                Sandbox::Spawn(SpawnRunner { gateway: need(sp.gateway, "spawn.gateway")?, feed_port, start_timeout: Duration::from_secs(start_timeout_s), fetch, git })
            }
            "none" => Sandbox::None,
            "off" => Sandbox::Off,
            other => bail!("mf.toml: [ci] sandbox must be \"bwrap\", \"wicket\", \"spawn\", \"off\" or \"none\", not {other:?}"),
        };
        if !matches!(sandbox, Sandbox::Wicket(_)) && has_wicket {
            bail!("mf.toml: [ci.wicket] is only for sandbox = \"wicket\"");
        }
        if !matches!(sandbox, Sandbox::Spawn(_)) && has_spawn {
            bail!("mf.toml: [ci.spawn] is only for sandbox = \"spawn\"");
        }
        let boxed = matches!(sandbox, Sandbox::Wicket(_) | Sandbox::Spawn(_));
        let on = matches!(sandbox, Sandbox::Bwrap | Sandbox::Wicket(_) | Sandbox::Spawn(_) | Sandbox::None);
        // CI=1 is mf's own, like MF_SHA: every job gets it. PATH and HOME are the server's to say.
        let mut env = BTreeMap::from([("CI".to_string(), "1".to_string())]);
        env.extend(cfg.env);
        if on {
            for k in ["PATH", "HOME"] {
                if !env.contains_key(k) {
                    bail!("mf.toml: [ci.env] {k} is required");
                }
            }
        }
        if !boxed && (cfg.image.is_some() || cfg.memory.is_some() || cfg.cpus.is_some()) {
            bail!("mf.toml: [ci] image, memory and cpus are only for sandbox = \"wicket\" or \"spawn\"");
        }
        let boxspec = match boxed {
            true => BoxSpec { image: cfg.image, memory: need(cfg.memory, "memory (a job box's, e.g. 2g)")?, cpus: need(cfg.cpus, "cpus (a job box's)")? },
            false => BoxSpec { image: None, memory: String::new(), cpus: 0 },
        };
        let default = Profile {
            timeout: Duration::from_secs(if on { need(cfg.timeout_s, "timeout_s")? } else { cfg.timeout_s.unwrap_or(0) }),
            ro_binds: binds(&cfg.ro_binds)?,
            overlays: binds(&cfg.overlays)?,
            env,
            boxed: boxspec,
            fetch: false,
            runner: None,
            warm: None,
            prefer: vec![],
            only: vec![],
        };
        let mut profiles = BTreeMap::new();
        for (name, pc) in cfg.profile {
            if name == "default" {
                bail!("mf.toml: [ci] itself is the default profile; don't name one [ci.profile.default]");
            }
            if !boxed && (pc.image.is_some() || pc.memory.is_some() || pc.cpus.is_some()) {
                bail!("mf.toml: [ci.profile.{name}] image, memory and cpus are only for sandbox = \"wicket\" or \"spawn\"");
            }
            let mut p = default.clone();
            if let Some(t) = pc.timeout_s {
                p.timeout = Duration::from_secs(t);
            }
            let pc_env = pc.env.clone();
            p.warm = pc.warm.clone();
            if !pc.prefer.is_empty() || !pc.only.is_empty() {
                if !matches!(&sandbox, Sandbox::Spawn(_)) {
                    bail!("mf.toml: [ci.profile.{name}] prefer and only name wicket nodes: they need sandbox = \"spawn\"");
                }
                p.prefer = pc.prefer.clone();
                p.only = pc.only.clone();
            }
            let has_box_keys = !pc.ro_binds.is_empty() || !pc.overlays.is_empty() || pc.image.is_some() || pc.memory.is_some() || pc.cpus.is_some() || pc.fetch.is_some() || pc.inherit_binds.is_some();
            if pc.inherit_binds == Some(false) {
                p.ro_binds.clear();
                p.overlays.clear();
            }
            p.ro_binds.extend(binds(&pc.ro_binds).with_context(|| format!("profile {name}"))?);
            p.overlays.extend(binds(&pc.overlays).with_context(|| format!("profile {name}"))?);
            p.env.extend(pc.env);
            p.boxed.image = pc.image.or(p.boxed.image);
            p.boxed.memory = pc.memory.unwrap_or(p.boxed.memory);
            p.boxed.cpus = pc.cpus.unwrap_or(p.boxed.cpus);
            if pc.fetch == Some(true) {
                if !matches!(&sandbox, Sandbox::Spawn(SpawnRunner { fetch: Some(_), .. })) {
                    bail!("mf.toml: [ci.profile.{name}] fetch = true needs sandbox = \"spawn\" and a [ci.spawn.fetch]");
                }
                p.fetch = true;
            }
            match pc.runner {
                Some(true) => {
                    let need_list = |v: Option<Vec<String>>, key: &str| -> Result<Vec<String>> {
                        match v {
                            Some(l) if !l.is_empty() => Ok(l),
                            _ => bail!("mf.toml: [ci.profile.{name}] runner = true needs {key} = [...]: what it serves"),
                        }
                    };
                    let refs = need_list(pc.refs, "refs")?;
                    if refs.iter().any(|r| !r.starts_with("refs/")) {
                        bail!("mf.toml: [ci.profile.{name}] refs are full ref names, like refs/heads/main");
                    }
                    p.runner = Some(RunnerScope { repos: need_list(pc.repos, "repos")?, workflows: need_list(pc.workflows, "workflows")?, refs });
                    // Its jobs run on another machine: none of [ci]'s environment or paths (they
                    // describe this server's sandbox), only CI=1 and what the profile says.
                    if has_box_keys {
                        bail!("mf.toml: [ci.profile.{name}] a runner profile takes no ro_binds, overlays, image, memory, cpus or fetch: its runner's machine has its own");
                    }
                    p.ro_binds.clear();
                    p.overlays.clear();
                    p.env = BTreeMap::from([("CI".to_string(), "1".to_string())]);
                    p.env.extend(pc_env.clone());
                    for k in ["PATH", "HOME"] {
                        if !p.env.contains_key(k) {
                            bail!("mf.toml: [ci.profile.{name}] a runner profile's env needs {k}: its runner's machine's own");
                        }
                    }
                }
                _ if pc.repos.is_some() || pc.workflows.is_some() || pc.refs.is_some() => {
                    bail!("mf.toml: [ci.profile.{name}] repos, workflows and refs are only for runner = true");
                }
                _ => {}
            }
            profiles.insert(name, p);
        }
        profiles.insert("default".to_string(), default);
        // A warm profile's cache is written by main's runs only, so no branch's code ever reads or
        // writes it: its runner serves main and nothing else.
        for (name, p) in &profiles {
            let Some(w) = &p.warm else { continue };
            let Some(scope) = profiles.get(w).and_then(|wp| wp.runner.as_ref()) else {
                bail!("mf.toml: [ci.profile.{name}] warm = {w:?}: no runner profile of that name");
            };
            if p.runner.is_some() {
                bail!("mf.toml: [ci.profile.{name}] a runner profile has no warm profile of its own");
            }
            if scope.refs != [MAIN.to_string()] {
                bail!("mf.toml: [ci.profile.{w}] is warm for {name}, so it must serve refs = [\"{MAIN}\"] and nothing else: a warm cache is for main's runs only");
            }
        }
        if boxed {
            for (name, p) in &profiles {
                if p.boxed.cpus == 0 || !valid_memory(&p.boxed.memory) {
                    bail!("mf.toml: profile {name}: memory must be like 512m or 2g and cpus at least 1");
                }
            }
        }
        Ok(Settings { sandbox, profiles, jobs })
    }
}


/// A run in progress that the sweep may cancel (mf-b5a).
pub(crate) struct LiveRun {
    repo: String,
    sha: String,
    git_ref: String,
    /// A merge queue candidate's run, not a branch's.
    queue: bool,
    since: Instant,
    stop: Arc<std::sync::atomic::AtomicBool>,
    /// Why it was cancelled, once it has been.
    cancelled: Arc<Mutex<Option<String>>>,
}

static LIVE: Mutex<Vec<LiveRun>> = Mutex::new(Vec::new());

/// Keeps a run in LIVE while it runs.
pub(crate) struct LiveGuard(Arc<std::sync::atomic::AtomicBool>);

impl Drop for LiveGuard {
    fn drop(&mut self) {
        LIVE.lock().unwrap().retain(|l| !Arc::ptr_eq(&l.stop, &self.0));
    }
}

impl LiveRun {
    pub(crate) fn add(repo: &str, sha: &str, git_ref: &str, queue: bool, stop: &Arc<std::sync::atomic::AtomicBool>, cancelled: &Arc<Mutex<Option<String>>>) -> LiveGuard {
        LIVE.lock().unwrap().push(LiveRun { repo: repo.into(), sha: sha.into(), git_ref: git_ref.into(), queue, since: Instant::now(), stop: Arc::clone(stop), cancelled: Arc::clone(cancelled) });
        LiveGuard(Arc::clone(stop))
    }
}

/// How long a merge queue candidate's run is left alone before the sweep may call it replaced: the
/// queue saves its candidate before it spools the run, but a step may be mid-way.
const CANDIDATE_GRACE: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 30 });

/// Stops the runs nobody needs (mf-b5a): a branch's run of a commit its branch no longer points at
/// (pushed again, or deleted), and a merge queue run of a commit that is no open entry's current
/// candidate (replaced, or dropped). Never main's, and never a queue's current candidate. A
/// stopped run's boxes end, its unstarted jobs ask for none, and it ends `superseded`. How many
/// it stopped.
pub fn cancel_unneeded(forge: &Forge) -> usize {
    let mut n = 0;
    let candidates: Vec<(String, String)> = crate::merge_queue::load(forge)
        .map(|v| v.into_iter().filter(|e| e.open() && e.state == "rebased").filter_map(|e| e.sha.map(|s| (e.repo, s))).collect())
        .unwrap_or_default();
    // Read before the lock: a repo read under it would hold up every run starting or ending.
    let live: Vec<(String, String, String, bool, Instant)> = LIVE.lock().unwrap().iter().filter(|l| l.git_ref != MAIN && !l.stop.load(std::sync::atomic::Ordering::SeqCst)).map(|l| (l.repo.clone(), l.sha.clone(), l.git_ref.clone(), l.queue, l.since)).collect();
    for (repo_name, sha, git_ref, queue, since) in live {
        let why = if queue {
            if since.elapsed() < CANDIDATE_GRACE || candidates.iter().any(|(r, s)| *r == repo_name && *s == sha) {
                continue;
            }
            format!("superseded: {} is no longer a merge queue candidate", &sha[..12.min(sha.len())])
        } else {
            let Ok(repo) = forge.repo(&repo_name) else { continue };
            // A read that fails is not a branch that moved.
            let Ok(head) = git::resolve(&repo, &git_ref) else { continue };
            if head.as_deref() == Some(sha.as_str()) {
                continue;
            }
            format!("superseded: {} no longer points at {}", git_ref.trim_start_matches("refs/heads/"), &sha[..12.min(sha.len())])
        };
        for l in LIVE.lock().unwrap().iter().filter(|l| l.repo == repo_name && l.sha == sha && l.git_ref == git_ref && l.queue == queue) {
            *l.cancelled.lock().unwrap() = Some(why.clone());
            l.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            eprintln!("mf ci: {repo_name}@{}: {why}: its run is stopped", &sha[..12.min(sha.len())]);
            n += 1;
        }
    }
    n
}

/// How far a worker has got with a commit it took from the spool (mf-gc2).
#[derive(Clone, Copy, Debug)]
enum Stage {
    /// Taken, and it will run: until it writes its running note, the commit's note is its run before's.
    Planning,
    /// Writing the note of run n: until it has, that note is the run before it.
    Run(u64),
    /// Taken, and it will run nothing (a merge spools main's head, which usually adds no job): no
    /// note of the commit's changes.
    Nothing,
}

/// A commit a worker has taken from the spool, and how far it has got: a second push of the same
/// commit waits in the spool rather than run beside the first (they share a note).
struct InFlight {
    repo: String,
    sha: String,
    stage: Stage,
    /// The spool row it took, so only that worker removes this flight: a newer take of the same
    /// commit (a merge spools main's head while its branch run ends) pushes its own. None for a
    /// run adopted after a restart, which took no row.
    spool: Option<i64>,
}

static IN_FLIGHT: Mutex<Vec<InFlight>> = Mutex::new(Vec::new());

/// Done with spool row `id`: its flight goes, and only its own.
fn flight_done(id: i64) {
    IN_FLIGHT.lock().unwrap().retain(|f| f.spool != Some(id));
}

/// Move the flight for (repo, sha), if a worker has one, to `stage`: the newest one, which the
/// worker that just took the commit pushed.
fn in_flight_stage(repo: &str, sha: &str, stage: Stage) {
    if let Some(f) = IN_FLIGHT.lock().unwrap().iter_mut().rev().find(|f| f.repo == repo && f.sha == sha) {
        f.stage = stage;
    }
}

/// The repos with a run a worker has taken and not finished (adopted after a restart too): runs
/// that may yet queue a runner's job (mf-nfh).
pub fn in_flight_repos() -> Vec<String> {
    let mut v: Vec<String> = IN_FLIGHT.lock().unwrap().iter().map(|f| f.repo.clone()).collect();
    v.sort();
    v.dedup();
    v
}

/// Whether a worker's flight on (repo, sha) may still change the commit's note, whose latest run is
/// `run`: a job taken and not planned yet may; one that will run nothing won't; and a flight
/// writing run `run` has already written its note (it keeps the commit in flight until it has
/// cleared the spool row too, so that window is a finished run, not one waiting for a worker).
/// Any flight of it may: the same commit can be taken again as the first finishes clearing up.
pub fn in_flight_waits(repo: &str, sha: &str, run: u64) -> bool {
    IN_FLIGHT
        .lock()
        .unwrap()
        .iter()
        .filter(|f| f.repo == repo && f.sha == sha)
        .any(|f| match f.stage {
            Stage::Nothing => false,
            Stage::Run(own) => own != run,
            Stage::Planning => true,
        })
}

/// Draining (mf-ils): no worker takes a new job; queued ones wait in the spool, and a restart
/// (which starts undrained) picks them up. Running ones finish.
static DRAINING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A queued drain's turn (mf-ils): workers still take commits spooled up to this id, none after.
/// i64::MAX: none.
static TURN: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(i64::MAX);
/// When its holder last asked for the turn (unix seconds). A turn nobody keeps asking for lapses
/// after TURN_LEASE (mf-ils): a deploy that died or lost mf mid-wait can't hold CI back.
static TURN_SEEN: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
pub const TURN_LEASE: i64 = if cfg!(test) { 3 } else { 120 };
/// When the turn in force was taken (unix seconds), and until when none may be taken again after
/// one hit TURN_MAX (mf-7b2.28): however its holder renews it, a turn holds CI back at most
/// TURN_MAX, and then CI runs freely for TURN_COOLDOWN, whatever waits on it.
static TURN_SINCE: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static TURN_COOLDOWN_UNTIL: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
pub const TURN_MAX: i64 = if cfg!(test) { 6 } else { 90 * 60 };
pub const TURN_COOLDOWN: i64 = if cfg!(test) { 6 } else { 10 * 60 };

/// The turn in force: i64::MAX when there's none or it lapsed (and then it's dropped).
fn live_turn() -> i64 {
    use std::sync::atomic::Ordering::SeqCst;
    let t = TURN.load(SeqCst);
    let now = chrono::Utc::now().timestamp();
    if t != i64::MAX && now - TURN_SEEN.load(SeqCst) > TURN_LEASE {
        if TURN.compare_exchange(t, i64::MAX, SeqCst, SeqCst).is_ok() {
            eprintln!("mf ci: a drain in turn lapsed (its holder stopped asking for {TURN_LEASE}s); CI goes on");
        }
        return i64::MAX;
    }
    if t != i64::MAX && now - TURN_SINCE.load(SeqCst) > TURN_MAX {
        if TURN.compare_exchange(t, i64::MAX, SeqCst, SeqCst).is_ok() {
            TURN_COOLDOWN_UNTIL.store(now + TURN_COOLDOWN, SeqCst);
            eprintln!("mf ci: a drain in turn held CI for {TURN_MAX}s, its most: dropped, and none taken for {TURN_COOLDOWN}s");
        }
        return i64::MAX;
    }
    t
}

/// Start or stop draining; then whether draining, and the (repo, commit) of every run still going.
/// Stopping also drops a queued drain's turn.
pub fn drain(on: Option<bool>) -> (bool, Vec<(String, String)>) {
    if let Some(on) = on {
        DRAINING.store(on, std::sync::atomic::Ordering::SeqCst);
        if !on {
            TURN.store(i64::MAX, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let running = IN_FLIGHT.lock().unwrap().iter().map(|f| (f.repo.clone(), f.sha.clone())).collect();
    (DRAINING.load(std::sync::atomic::Ordering::SeqCst), running)
}

/// Drain in turn, as a deploy waits (mf-ils): the commits spooled now still run, in their order;
/// those spooled from now on wait for the restarted server. A turn already taken stays where it
/// is. Returns it.
pub fn drain_in_turn(forge: &Forge) -> anyhow::Result<i64> {
    use std::sync::atomic::Ordering::SeqCst;
    live_turn();
    let now = chrono::Utc::now().timestamp();
    TURN_SEEN.store(now, SeqCst);
    // Just after a turn hit TURN_MAX, none is taken: CI runs (the waiter keeps waiting, untaken).
    if now < TURN_COOLDOWN_UNTIL.load(SeqCst) {
        return Ok(i64::MAX);
    }
    let last = crate::store::spool_last_id(&crate::store::open(&forge.root.dir)?)?;
    if TURN.compare_exchange(i64::MAX, last, SeqCst, SeqCst).is_ok() {
        TURN_SINCE.store(now, SeqCst);
    }
    Ok(TURN.load(SeqCst))
}

/// A queued drain's turn, and how many commits before it no worker has taken yet; None: no turn.
pub fn turn(forge: &Forge) -> anyhow::Result<Option<(i64, usize)>> {
    let t = live_turn();
    if t == i64::MAX {
        return Ok(None);
    }
    Ok(Some((t, crate::store::spool_unclaimed_upto(&crate::store::open(&forge.root.dir)?, t)?)))
}

/// The worker: as many runs at once as [ci] jobs allows (each run's
/// jobs share the same `jobs` permits), each taking the next commit from the
/// spool.
pub fn spawn_worker(forge: Arc<Forge>, jobs: usize) {
    crate::ci_spawn::set_permits(jobs);
    // Off the server's own thread, so it listens at once; the workers start
    // only once the sweep is done, so none of them takes a job first.
    let since = chrono::Utc::now();
    // This worker's heartbeat (mf-chb.3), first thing, so no recovery takes it for gone.
    let beat = |f: &Forge| crate::store::open(&f.root.dir).and_then(|c| crate::store::worker_beat(&c, me(), crate::serve_lock::holder(), chrono::Utc::now().timestamp()));
    if let Err(e) = beat(&forge) {
        eprintln!("mf ci: worker heartbeat: {e:#}");
    }
    let f = forge.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(WORKER_BEAT);
        if let Err(e) = beat(&f) {
            eprintln!("mf ci: worker heartbeat: {e:#}");
        }
    });
    // The leader recovers what gone workers left: at start, then whenever one goes stale.
    let f = forge.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(300));
        crate::serve_lock::as_leader(|| {
            let stale = crate::store::open(&f.root.dir).and_then(|c| crate::store::workers(&c)).map(|w| w.iter().any(|w| !worker_alive(w)));
            if stale.unwrap_or(false) {
                recover(&f, since);
            }
        });
    });
    std::thread::spawn(move || {
        // Recovery is the leader's alone (mf-chb.5), and touches only what this worker or a
        // gone one left (mf-chb.3): never a live peer's runs, claims or directories.
        crate::serve_lock::as_leader(|| recover(&forge, since));
        start_workers(forge, jobs);
    });
}

/// How often a CI worker beats, and how long without one before it's taken for gone.
const WORKER_BEAT: Duration = Duration::from_secs(10);
const WORKER_STALE: Duration = Duration::from_secs(60);

/// Whether a worker is alive: this one; not one inside an mf serve that no longer holds the
/// data root's serve.lock (only the holder serves, so that server is gone, however fresh its
/// last heartbeat); and one whose heartbeat is fresh.
fn worker_alive(w: &crate::store::Worker) -> bool {
    if w.id == me() {
        return true;
    }
    if let (Some(theirs), Some(mine)) = (w.serve.as_deref(), crate::serve_lock::holder())
        && theirs != mine
    {
        return false;
    }
    chrono::Utc::now().timestamp() - w.beat < WORKER_STALE.as_secs() as i64
}

/// A job's working directory's name starts with its worker's (mf-chb.3).
fn work_prefix(worker: &str) -> String {
    format!("mf-ci-{}-", worker.replace(':', "_"))
}

/// The workers alive now (this one always), and those gone.
fn workers_now(forge: &Forge) -> Result<(Vec<String>, Vec<String>)> {
    let c = crate::store::open(&forge.root.dir)?;
    let (mut alive, mut gone) = (vec![me().to_string()], vec![]);
    for w in crate::store::workers(&c)? {
        if worker_alive(&w) {
            if w.id != me() {
                alive.push(w.id);
            }
        } else {
            gone.push(w.id);
        }
    }
    Ok((alive, gone))
}

/// A run whose boxes a restart can adopt: the note the old server left, and the boxes to wait for.
struct BoxAdoption {
    repo: String,
    sha: String,
    resume: Resume,
}

/// Stops a recorded box a restarted mf does not adopt (mf-6ti) by keeping its secret in the job
/// feed with `alive` answering 410 (the box's watchdog ends the job), then forgets its record. The
/// feed keeps the slot until the box posts its exit or `survive_parent`'s hour passes.
fn stop_unadopted_box(feed: &ci_spawn::Feed, c: &rusqlite::Connection, b: &crate::store::SpawnBox) {
    feed.stop_unadopted(
        &b.secret,
        b.tarball.as_ref().map(std::path::PathBuf::from),
        std::path::Path::new(&b.log),
        b.result.as_ref().map(std::path::PathBuf::from),
        b.out.as_ref().map(std::path::PathBuf::from),
    );
    if let Err(e) = crate::store::spawn_box_remove(c, &b.secret) {
        eprintln!("mf ci: forgetting box {} of run {} {}: {e:#}", b.run_id, b.run, b.job);
    }
}

/// Takes over the boxes wicket still runs for jobs the old mf started (mf-vgm): each gets its
/// feed slot again with the secret it knows, its job stays claimed, and a run with at least one
/// running job box is resumed rather than queued again, its jobs still waiting for room started as
/// new. Any recorded box it does not adopt is stopped (mf-6ti). Returns those runs, and the
/// working directories a sweep must leave alone.
fn adopt_boxes(forge: &Forge, alive: &[String]) -> (Vec<BoxAdoption>, Vec<std::path::PathBuf>) {
    let (mut adoptions, mut keep) = (vec![], vec![]);
    let Ok(c) = crate::store::open(&forge.root.dir) else { return (adoptions, keep) };
    let records: Vec<crate::store::SpawnBox> = match crate::store::spawn_boxes(&c) {
        // Only a gone worker's boxes: this server's own are running with their threads.
        Ok(r) => r.into_iter().filter(|b| !alive.contains(&b.worker)).collect(),
        Err(e) => {
            eprintln!("mf ci: reading the boxes a stopped server started: {e:#}");
            return (adoptions, keep);
        }
    };
    if records.is_empty() {
        return (adoptions, keep);
    }
    let settings = match Settings::load(&forge.root) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mf ci: adopting boxes: server CI config: {e:#}");
            return (adoptions, keep);
        }
    };
    let r = match &settings.sandbox {
        Sandbox::Spawn(r) => r,
        _ => {
            // A config change away from spawn leaves no feed to adopt or stop boxes on: the runs
            // are queued again as any restart's were, and their records go.
            for b in &records {
                crate::store::spawn_box_remove(&c, &b.secret).ok();
            }
            return (adoptions, keep);
        }
    };
    let feed = match ci_spawn::Feed::shared(r.feed_port) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("mf ci: adopting boxes: {e:#}");
            // No feed to answer 410 on: just forget the records, without gateway calls that can't
            // stop anything when the feed itself didn't start.
            for b in &records {
                crate::store::spawn_box_remove(&c, &b.secret).ok();
            }
            return (adoptions, keep);
        }
    };
    if let Err(e) = feed.offer_to_children(&r.gateway) {
        eprintln!("mf ci: offering the job feed to the boxes a stopped server started: {e:#}");
    }
    let running = match ci_spawn::children_running(r) {
        Ok(m) => m,
        Err(e) => {
            // Wicket didn't say: no box is safe to adopt, and the runs are queued again.
            eprintln!("mf ci: asking wicket for the boxes a stopped server started: {e:#}");
            for b in &records {
                stop_unadopted_box(feed, &c, b);
            }
            return (adoptions, keep);
        }
    };
    let mut groups: HashMap<(String, String), Vec<crate::store::SpawnBox>> = HashMap::new();
    for b in records {
        groups.entry((b.repo.clone(), b.sha.clone())).or_default().push(b);
    }
    for ((name, sha), boxes) in groups {
        let repo = match forge.repo(&name) {
            Ok(r) => r,
            Err(_) => {
                for b in &boxes {
                    stop_unadopted_box(feed, &c, b);
                }
                continue;
            }
        };
        let note = match forge.ci_note(&repo, &sha) {
            Ok(Some(n)) if n.status == "running" => n,
            _ => {
                for b in &boxes {
                    stop_unadopted_box(feed, &c, b);
                }
                continue;
            }
        };
        // A record of another run of this commit (a rerun after a crash) is not this run's.
        let mut this_run = vec![];
        for b in boxes {
            if b.run == note.run as i64 {
                this_run.push(b);
            } else {
                stop_unadopted_box(feed, &c, &b);
            }
        }
        let boxes = this_run;
        if boxes.is_empty() {
            continue;
        }
        let open: Vec<String> = note.jobs.iter().filter(|j| matches!(j.status.as_str(), "queued" | "running")).map(|j| j.job.clone()).collect();
        let running_box = |job: &str| boxes.iter().any(|b| b.job_box && b.job == job && !b.run_id.is_empty() && running.get(&b.run_id).copied() == Some(true));
        // No recorded job box for this job: either it was waiting for room, or the old mf died
        // between wicket answering its spawn and the spawn_boxes record being written. Neither can
        // be adopted; starting it again is no worse than the old whole-run requeue, which did too.
        let no_box_record = |job: &str| !boxes.iter().any(|b| b.job_box && b.job == job);
        let adoptable = !open.is_empty() && open.iter().any(|job| running_box(job)) && open.iter().all(|job| running_box(job) || no_box_record(job));
        if !adoptable {
            // A box that ended meanwhile, or a run with no running box left, is queued again as
            // any restart's run was; its boxes are stopped so they don't outlive their feed.
            for b in &boxes {
                stop_unadopted_box(feed, &c, b);
            }
            continue;
        }
        let mut resume_note = note;
        resume_note.worker = Some(me().to_string());
        if let Err(e) = crate::ci_worker::InProcess::new(forge).post_result(&name, &resume_note) {
            eprintln!("mf ci: {name}@{sha}: taking over its boxes: {e:?}");
            for b in &boxes {
                stop_unadopted_box(feed, &c, b);
            }
            continue;
        }
        let spool = match crate::ci_worker::reassign_claim(forge, &name, &sha, me()) {
            Ok(id) => id,
            Err(e) => {
                eprintln!("mf ci: {name}@{sha}: keeping its job claimed while its box runs: {e:#}");
                None
            }
        };
        let mut adopted = HashMap::new();
        for b in &boxes {
            let take = b.job_box && !b.run_id.is_empty() && open.iter().any(|job| job == &b.job) && running.get(&b.run_id).copied() == Some(true) && !adopted.contains_key(&b.job);
            if take {
                keep.push(std::path::PathBuf::from(&b.dir));
                adopted.insert(b.job.clone(), b.clone());
            } else {
                // A fetch box, one that ended, or one for a job no longer open: no job comes back
                // to it.
                stop_unadopted_box(feed, &c, b);
            }
        }
        eprintln!("mf ci: {name}@{}: run {} goes on with the box of {}; taken over", &sha[..12.min(sha.len())], resume_note.run, open.join(", "));
        adoptions.push(BoxAdoption { repo: name, sha, resume: Resume { note: resume_note, boxes: adopted, spool } });
    }
    (adoptions, keep)
}

/// What gone workers left: their runs marked interrupted, their claims dropped, their jobs'
/// working directories removed; then they're forgotten. Leftovers naming no worker (from an
/// older mf) count as gone when they're older than this server.
fn recover(forge: &Arc<Forge>, since: chrono::DateTime<chrono::Utc>) {
    let (alive, gone) = match workers_now(forge) {
        Ok(w) => w,
        Err(e) => return eprintln!("mf ci: recovery: reading the workers: {e:#}"),
    };
    // The boxes wicket still runs are taken over first, so their runs' notes name this worker
    // before `interrupted` looks: it leaves them running, and their claims aren't dropped.
    let (box_adoptions, keep) = adopt_boxes(forge, &alive);
    // The adopted boxes' slots are up before the sweep and before any other recovery work: a box
    // that ends meanwhile posts its status to a feed that knows it (mf-vgm).
    for a in box_adoptions {
        let f = forge.clone();
        std::thread::spawn(move || {
            if let Err(e) = resume_run(&f, &a.repo, &a.sha, a.resume) {
                eprintln!("mf ci: {}@{}: finishing a run whose box the restart adopted: {e:#}", a.repo, &a.sha[..12.min(a.sha.len())]);
            }
        });
    }
    match interrupted(forge, since, &alive) {
        Ok((_, adopted)) => {
            for (name, sha) in adopted {
                let f = forge.clone();
                std::thread::spawn(move || {
                    if let Err(e) = adopt(&f, &name, &sha) {
                        eprintln!("mf ci: {name}@{}: finishing an adopted run: {e:#}", &sha[..12.min(sha.len())]);
                    }
                });
            }
        }
        Err(e) => eprintln!("mf ci: marking interrupted runs: {e:#}"),
    }
    // Jobs a gone worker had claimed: their runs are interrupted (marked above).
    match crate::ci_worker::drop_claims_but(forge, &alive) {
        Ok(0) => {}
        Ok(n) => eprintln!("mf ci: dropped {n} job(s) a stopped worker had claimed"),
        Err(e) => eprintln!("mf ci: dropping a stopped worker's claims: {e:#}"),
    }
    match sweep_work(&forge.root.work_dir(), since, &alive, &keep) {
        Ok(0) => {}
        Ok(n) => eprintln!("mf ci: removed {n} working director(ies) a stopped worker left"),
        Err(e) => eprintln!("mf ci: sweeping old working directories: {e:#}"),
    }
    if let Ok(c) = crate::store::open(&forge.root.dir) {
        for g in &gone {
            let _ = crate::store::worker_forget(&c, g);
        }
    }
}

/// Whether a leftover's owner is gone: a worker not alive, or none named (an older mf's) and
/// the leftover older than this server.
fn owner_gone(owner: Option<&str>, before_since: bool, alive: &[String]) -> bool {
    match owner {
        Some(w) => !alive.iter().any(|a| a == w),
        None => before_since,
    }
}

/// Remove the jobs' working directories made before `since` (this server's
/// start): their jobs died with the server that made them. Returns how many.
pub fn sweep_work(dir: &Path, since: chrono::DateTime<chrono::Utc>, alive: &[String], keep: &[std::path::PathBuf]) -> Result<usize> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Ok(0) };
    let since = std::time::SystemTime::from(since);
    let prefixes: Vec<String> = alive.iter().map(|a| work_prefix(a)).collect();
    let mut n = 0;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with("mf-ci-") || prefixes.iter().any(|p| name.starts_with(p.as_str())) {
            continue;
        }
        // An adopted box's directory is still its job's (mf-vgm), though the worker that made it
        // is gone.
        if keep.iter().any(|k| k.starts_with(e.path())) {
            continue;
        }
        // A worker-named directory whose worker isn't alive goes; an unnamed one (an older
        // mf's) only if it's older than this server.
        let named = name.strip_prefix("mf-ci-").is_some_and(|r| r.split('-').next().is_some_and(|w| w.contains('_')));
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < since);
        if named || old {
            std::fs::remove_dir_all(e.path()).with_context(|| format!("removing {}", e.path().display()))?;
            n += 1;
        }
    }
    Ok(n)
}

/// Commits in progress at once, per job permit: a commit whose jobs wait for room (mf-c4s) leaves
/// its worker busy, so twice as many workers as permits let other commits start meanwhile. Boxes
/// stay bounded by the permits (and wicket's max_children and the nodes' room).
const WORKERS_PER_PERMIT: usize = 2;

/// A worker's run of spool row `id` has its verdict: the row goes (its flight stays until the
/// worker is done, so a drain still waits for the work after the verdict). A run's worker
/// calls this as soon as its verdict is written, before the bookkeeping after it, so a rerun of the
/// commit is claimable then (mf-61h). It calls it again when it takes the next job, for a run that
/// ended before writing a verdict. Two workers still never run one commit at once: until the
/// verdict is written its row stays claimed.
fn spool_finished(forge: &Forge, id: i64) {
    if let Err(e) = crate::ci_worker::InProcess::new(forge).finish_claim(id) {
        eprintln!("mf ci: removing finished job {id} from the spool: {e:#}");
    }
}

fn start_workers(forge: Arc<Forge>, jobs: usize) {
    for _ in 0..jobs * WORKERS_PER_PERMIT {
        let forge = forge.clone();
        std::thread::spawn(move || {
            loop {
                match take(&forge) {
                    Ok(Some((id, job))) => {
                        if let Err(e) = run_commit(&forge, &job, Some(id)) {
                            eprintln!("mf ci: {}@{}: {e:#}", job.repo, &job.sha[..12.min(job.sha.len())]);
                        }
                        spool_finished(&forge, id);
                        // Still running until here, for a drain or a deploy: what follows the
                        // verdict (issue comments, wake events, a red main's issue) is lost if mf
                        // restarts in the middle of it.
                        flight_done(id);
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(300)),
                    Err(e) => {
                        eprintln!("mf ci: {e:#}");
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
            }
        });
    }
}

/// What a run the server stopped mid-way says, once the next server finds it.
pub const INTERRUPTED: &str = "interrupted: the server stopped during this run (mf ci run reruns it)";

/// A run the server stopped during, queued again by the restarted server (mf-26g).
pub const REQUEUED: &str = "the server stopped during this run: it runs again";

/// How many times a job may be cut off by a restart and queued again (mf-26g): a job that itself
/// brings the server down ends as an error, not in a loop.
const REQUEUE_MAX: u32 = 3;

/// At startup, before the worker takes a job: a note still `queued` or
/// `running` belongs to a run the previous server never finished (it was
/// stopped or restarted mid-job), since one worker runs one run at a time and
/// this one hasn't started. Each such note becomes an `error`, its unfinished
/// jobs too, so the gate says why and `mf ci run` may queue it again. Jobs
/// that passed stay passed. Only notes started before `since` (this worker's
/// start) are marked: one started later is another live server's, should two
/// ever share a data root. Returns how many notes it marked.
pub fn interrupted(forge: &Forge, since: chrono::DateTime<chrono::Utc>, alive: &[String]) -> Result<(usize, Vec<(String, String)>)> {
    let mut n = 0;
    let mut adopted = vec![];
    // Commits already waiting in the spool: a run queued again by an earlier restart isn't twice.
    let waiting: std::collections::HashSet<(String, String)> = crate::store::open(&forge.root.dir).and_then(|c| crate::store::spool_waiting(&c)).map(|v| v.into_iter().map(|j| (j.repo, j.sha)).collect()).unwrap_or_default();
    for name in forge.repo_list().map_err(|e| anyhow::anyhow!("{e:?}"))? {
        let repo = forge.repo(&name).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        for sha in git::note_list(&repo, crate::base::CI_NOTES)? {
            let Ok(Some(mut note)) = forge.ci_note(&repo, &sha) else { continue };
            if note.status != "queued" && note.status != "running" {
                continue;
            }
            // A time this worker can't read isn't one it wrote: the note predates it.
            let before = chrono::DateTime::parse_from_rfc3339(&note.started).map_or(true, |t| t < since);
            if !owner_gone(note.worker.as_deref(), before, alive) {
                continue;
            }
            // A run whose every unfinished job is a runner's, still beating (mf-7b2.24: the deploy
            // job that restarted this server), isn't cut off: this server takes it over.
            if adoptable(forge, &name, &note) {
                note.worker = Some(me().to_string());
                crate::ci_worker::InProcess::new(forge).post_result(&name, &note)?;
                eprintln!("mf ci: {name}@{}: run {} goes on with its runner job(s); taken over", &sha[..12.min(sha.len())], note.run);
                adopted.push((name.clone(), sha.clone()));
                continue;
            }
            // A restart is no verdict (mf-26g, 2026-12-05: a reboot's interrupted runs read as
            // failures, and the merge queue dropped a branch for one). The run is queued again:
            // its passed jobs are kept, the rest run. Not a scheduled run (a push's rerun would plan
            // other workflows), nor a job cut off REQUEUE_MAX times.
            let cut: Vec<&JobResult> = note.jobs.iter().filter(|j| j.status == "queued" || j.status == "running").collect();
            // Only a job whose box had started counts against the cap: one cut off while it waited
            // for room ran nothing that could have brought the server down (2026-12-13: a night of
            // restarts ended 15 waiting runs as errors no one reran).
            let again = note.pushed_by.as_deref() != Some("schedule") && cut.iter().all(|j| j.box_started.is_none() || j.attempt.unwrap_or(1) < REQUEUE_MAX);
            if again {
                for j in note.jobs.iter_mut().filter(|j| j.status == "queued" || j.status == "running") {
                    j.status = "queued".into();
                    j.summary = Some(REQUEUED.into());
                }
                note.status = "queued".into();
                note.summary = Some(REQUEUED.into());
                crate::ci_worker::InProcess::new(forge).post_result(&name, &note)?;
                if !waiting.contains(&(name.clone(), sha.clone())) {
                    let job = Job { repo: name.clone(), git_ref: note.git_ref.clone(), sha: sha.clone(), pushed_by: note.pushed_by.clone().unwrap_or_else(|| "mf".into()), on_behalf_of: note.on_behalf_of.clone(), scheduled: vec![] };
                    crate::ci_worker::enqueue(forge, &job)?;
                }
                eprintln!("mf ci: {name}@{}: run {} was interrupted; queued again", &sha[..12.min(sha.len())], note.run);
                n += 1;
                continue;
            }
            for j in note.jobs.iter_mut().filter(|j| j.status == "queued" || j.status == "running") {
                j.summary = Some(match j.status.as_str() {
                    "running" => INTERRUPTED.into(),
                    _ => "not run: the server stopped during this run".into(),
                });
                j.status = "error".into();
            }
            note.status = "error".into();
            note.summary = Some(INTERRUPTED.into());
            crate::ci_worker::InProcess::new(forge).post_result(&name, &note)?;
            eprintln!("mf ci: {name}@{}: run {} was interrupted; marked error", &sha[..12.min(sha.len())], note.run);
            concluded(forge, &name, &repo, &note);
            n += 1;
        }
    }
    Ok((n, adopted))
}

/// How long after its runner's last beat a runner job may still be taken over by a restarted
/// server: a restart takes a minute or two; the runner beats again once mf answers.
const ADOPT_WINDOW: i64 = 600;

/// Which of `running` a restart now would cut nothing of (mf-7b2.27), read in one pass: each
/// repo's notes read once for all of its runs and mf.db opened once, not a `git notes show` and a
/// database open per run. The queue page's drain line waits on this, and a process per run made it
/// take 0.9-4 s on a busy forge (mf-jvr, 2026-12-12). The same commit can be in flight twice (a
/// second take of it): one read serves both.
pub fn restart_safe_many(forge: &Forge, running: &[(String, String)]) -> Vec<bool> {
    let mut out = vec![false; running.len()];
    let mut by_repo: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, (repo, _)) in running.iter().enumerate() {
        by_repo.entry(repo.as_str()).or_default().push(i);
    }
    for (name, idx) in by_repo {
        let Ok(repo) = forge.repo(name) else { continue };
        let shas: Vec<String> = {
            let mut v: Vec<String> = idx.iter().map(|&i| running[i].1.clone()).collect();
            v.sort();
            v.dedup();
            v
        };
        let Ok(notes) = git::notes_for(&repo, crate::base::CI_NOTES, &shas) else { continue };
        let Ok(c) = crate::store::open(&forge.root.dir) else { continue };
        let now = chrono::Utc::now().timestamp();
        for i in idx {
            let Some(note) = notes.get(&running[i].1).and_then(|n| serde_json::from_str::<CiNote>(n).ok()) else { continue };
            if note.sha != running[i].1 {
                continue;
            }
            out[i] = adoptable_in(&c, name, &note, now);
        }
    }
    out
}

/// Whether a restart now would cut nothing of this run off (mf-7b2.27): everything it has left is
/// runner jobs, which the restarted server takes over. The recovery sweep asks it of one note;
/// the drain asks `restart_safe_many` of every running run at once.
fn adoptable(forge: &Forge, repo: &str, note: &CiNote) -> bool {
    let Ok(c) = crate::store::open(&forge.root.dir) else { return false };
    adoptable_in(&c, repo, note, chrono::Utc::now().timestamp())
}

fn adoptable_in(c: &rusqlite::Connection, repo: &str, note: &CiNote, now: i64) -> bool {
    let open: Vec<&JobResult> = note.jobs.iter().filter(|j| j.status == "queued" || j.status == "running").collect();
    !open.is_empty()
        && open.iter().all(|j| match crate::store::remote_for(c, repo, &note.sha, note.run as i64, &j.job) {
            Ok(Some(r)) => r.state != "claimed" || now - r.beat.or(r.claimed_at).unwrap_or(0) <= ADOPT_WINDOW,
            _ => false,
        })
}

/// Finishes a run taken over after a restart (mf-7b2.24): waits for its runner jobs, records
/// each as the run would have, then the run's verdict.
fn adopt(forge: &Forge, repo_name: &str, sha: &str) -> Result<()> {
    let repo = forge.repo(repo_name).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let note = forge.ci_note(&repo, sha).map_err(|e| anyhow::anyhow!("{e:?}"))?.context("its note is gone")?;
    // It writes the note of the run it takes over, so its flight is that run's from the start.
    IN_FLIGHT.lock().unwrap().push(InFlight { repo: repo_name.to_string(), sha: sha.to_string(), stage: Stage::Run(note.run), spool: None });
    struct Out<'a>(&'a str, &'a str);
    impl Drop for Out<'_> {
        fn drop(&mut self) {
            IN_FLIGHT.lock().unwrap().retain(|f| !(f.repo == self.0 && f.sha == self.1 && f.spool.is_none()));
        }
    }
    let _out = Out(repo_name, sha);
    let c = crate::store::open(&forge.root.dir)?;
    let adopted_at = chrono::Utc::now().timestamp();
    let open: Vec<String> = note.jobs.iter().filter(|j| j.status == "queued" || j.status == "running").map(|j| j.job.clone()).collect();
    for job in open {
        let r = crate::store::remote_for(&c, repo_name, sha, note.run as i64, &job)?.context("its runner job is gone")?;
        let outcome = await_remote(&c, r.id, &r.profile, Duration::from_secs(r.timeout_s.max(0) as u64), adopted_at);
        // As execute() does: after what the job (or its runner) logged, how it ended, so a
        // skipped job's log doesn't end on "waiting for a runner".
        if let Err(e) = &outcome {
            let _ = crate::ci_worker::append_log(Path::new(&r.log), format!("microforge: {e:#}\n").as_bytes());
        }
        let (status, summary) = match outcome {
            Ok(Outcome::Exited(0)) => ("pass", "exit 0".to_string()),
            Ok(Outcome::Exited(code)) => ("fail", format!("exit {code}")),
            Ok(Outcome::TimedOut) => ("fail", format!("timed out after {}s", r.timeout_s)),
            Ok(Outcome::BoxFailed(code)) => ("fail", format!("its runner reported {code}")),
            Err(e) if format!("{e:#}").starts_with(SUPERSEDED) => ("pending", format!("{e:#}")),
            Err(e) => ("error", format!("{e:#}")),
        };
        let mut note = forge.ci_note(&repo, sha).map_err(|e| anyhow::anyhow!("{e:?}"))?.context("its note is gone")?;
        if let Some(j) = note.jobs.iter_mut().find(|j| j.job == job) {
            j.status = status.into();
            j.summary = Some(summary);
            j.duration_s = r.claimed_at.map(|t| (chrono::Utc::now().timestamp() - t).max(0) as u64);
        }
        crate::ci_worker::InProcess::new(forge).post_result(repo_name, &note)?;
    }
    let mut note = forge.ci_note(&repo, sha).map_err(|e| anyhow::anyhow!("{e:?}"))?.context("its note is gone")?;
    settle_pending(forge, repo_name, &repo, &mut note)?;
    let (status, summary) = verdict(&note, &continue_on_error_jobs(&repo, sha, &note.git_ref));
    note.status = status.into();
    note.summary = Some(format!("{summary} (finished after a restart)"));
    note.duration_s = chrono::DateTime::parse_from_rfc3339(&note.started).ok().map(|t| (chrono::Utc::now().timestamp() - t.timestamp()).max(0) as u64);
    crate::ci_worker::InProcess::new(forge).post_result(repo_name, &note)?;
    eprintln!("mf ci: {repo_name}@{}: run {} taken over after a restart: {status}", &sha[..12.min(sha.len())], note.run);
    concluded(forge, repo_name, &repo, &note);
    Ok(())
}


/// The oldest spooled commit no other worker is running, claimed (mf-chb.1: one transaction in
/// the server's database, so no two workers or processes take it).
fn take(forge: &Forge) -> Result<Option<(i64, Job)>> {
    if DRAINING.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok(None);
    }
    // The claim and its flight are one step to a reader (mf-61h). A status read looks at the spool's
    // waiting rows first and then at the flights; once the row is claimed it is no longer waiting,
    // so until its flight is there the commit read as its last verdict: `mf ci wait` on a rerun
    // returned the run before's "fail" as final, in a loaded CI box. Holding the flights' lock from
    // before the claim until the flight is pushed makes a reader that saw the row claimed wait
    // for the flight.
    let mut flights = IN_FLIGHT.lock().unwrap();
    let Some((id, job)) = crate::ci_worker::InProcess::new(forge).claim_job(me(), live_turn())? else { return Ok(None) };
    #[cfg(test)]
    tests::after_claim(&job);
    flights.push(InFlight { repo: job.repo.clone(), sha: job.sha.clone(), stage: Stage::Planning, spool: Some(id) });
    drop(flights);
    // Whether it will run anything is known now: a job that won't (a merge spools main's head,
    // which usually adds nothing) changes no note, so it isn't a run waiting while it's planned.
    // It reads git, so it runs after the lock is let go.
    if !would_run(forge, &job) {
        // Its own flight: the spool's id with its commit, as tests run many data roots in one
        // process, each counting its spool from 1.
        if let Some(f) = IN_FLIGHT.lock().unwrap().iter_mut().find(|f| f.spool == Some(id) && f.repo == job.repo && f.sha == job.sha) {
            f.stage = Stage::Nothing;
        }
    }
    Ok(Some((id, job)))
}

fn next_run(forge: &Forge) -> Result<u64> {
    crate::store::next_run(&crate::store::open(&forge.root.dir)?)
}

/// The log file of one job of a run (`<run>-<workflow>.<job>.log`), or of the
/// run itself when it failed before any job started (`<run>.log`).
pub fn log_file(logs: &Path, run: u64, job: Option<&str>) -> PathBuf {
    match job {
        Some(j) => logs.join(format!("{run}-{}.log", j.replace('/', "."))),
        None => logs.join(format!("{run}.log")),
    }
}

/// Whether any other planned job needs `id`, directly or through a chain of needs.
fn has_dependent(plan: &[PlannedJob], id: &str) -> bool {
    let mut seen: Vec<String> = vec![];
    let mut todo = vec![id.to_string()];
    while let Some(cur) = todo.pop() {
        for j in plan {
            if j.needs.iter().any(|n| n == &cur) && !seen.contains(&j.id) {
                seen.push(j.id.clone());
                todo.push(j.id.clone());
            }
        }
    }
    !seen.is_empty()
}

/// Whether any job in `plan` depends on `job`'s package (directly or through a chain of needs).
fn depends_on(plan: &[PlannedJob], job: &str, ancestor: &str) -> bool {
    let mut seen = vec![];
    let mut todo = vec![job.to_string()];
    while let Some(cur) = todo.pop() {
        let Some(j) = plan.iter().find(|j| j.id == cur) else { continue };
        for n in &j.needs {
            if n == ancestor {
                return true;
            }
            if !seen.contains(n) {
                seen.push(n.clone());
                todo.push(n.clone());
            }
        }
    }
    false
}

/// Whether a publishing job's files wait for the run's gating jobs: always when signed (mf-3mx),
/// and when unsigned unless another planned job needs its package as soon as it passes (mf-1l4,
/// as mf's own deploy needs mf-main from the run that builds it).
/// Whether the signed publishers a consumer needs are already usable without waiting for this
/// run's release: each is kept from an earlier run (status pass, `run` naming another run), or
/// its package version is already in the store, or it passed in this run with nothing held to
/// release (it published nothing, e.g. no [release] key). A publisher still queued/running, or
/// whose files are held for release in this run, is not ready.
fn signed_publish_ready(forge: &Forge, repo: &str, sha: &str, run: u64, n: &CiNote, plan: &[PlannedJob], publishers: &[usize]) -> bool {
    publishers.iter().all(|&pi| {
        let j = &plan[pi];
        let Some(p) = &j.publish else { return true };
        let Some(st) = n.jobs.iter().find(|r| r.job == j.id) else { return false };
        if st.status == "pass" && st.run.is_some_and(|r| r != run) {
            return true;
        }
        if forge.package_version(repo, &p.package, &p.version_for(sha)).is_ok() {
            return true;
        }
        if held_dir(forge, repo, sha).join(j.id.replace('/', "__")).exists() {
            return false;
        }
        st.status == "pass"
    })
}

fn hold_publish(plan: &[PlannedJob], job: &PlannedJob) -> bool {
    job.publish.as_ref().is_some_and(|p| !p.sign.is_empty() || !has_dependent(plan, &job.id))
}

/// The jobs a run of `job` keeps from the commit's last note: those that passed, except a
/// publishing job (mf-22u) that passed on a branch, which runs again on main (only a run on
/// main publishes, so keeping its branch pass would publish nothing).
fn kept_jobs(repo: &Path, job: &Job, prior: Option<&CiNote>) -> Vec<JobResult> {
    let branch = job.git_ref.trim_start_matches("refs/heads/");
    // A scheduled run keeps every result of the commit's own run, whatever it was, and runs its
    // workflows again: the commit's verdict is then both.
    if !job.scheduled.is_empty() {
        return prior
            .iter()
            .flat_map(|n| n.jobs.iter().filter(|j| !job.scheduled.iter().any(|s| j.job.starts_with(&format!("{s}/")))).map(|j| JobResult { run: j.run.or(Some(n.run)), ..j.clone() }))
            .collect();
    }
    let mut kept: Vec<JobResult> = prior
        .iter()
        .flat_map(|n| n.jobs.iter().filter(|j| j.status == "pass").map(|j| JobResult { run: j.run.or(Some(n.run)), ..j.clone() }))
        .collect();
    if job.git_ref == MAIN && prior.is_some_and(|n| n.git_ref != MAIN) {
        let publishing: Vec<String> = workflow_files(repo, &job.sha)
            .and_then(|f| workflow::plan(&f, branch))
            .map(|p| p.into_iter().filter(|j| j.publish.is_some()).map(|j| j.id).collect())
            .unwrap_or_default();
        kept.retain(|k| !publishing.contains(&k.job));
    }
    kept
}

/// Whether a run of `job` would run any job: a commit that passed runs only the jobs this ref
/// adds (main's own, after a merge); with none, its verdict stays as it is.
fn runs_anything(repo: &Path, job: &Job, prior: Option<&CiNote>, kept: &[JobResult]) -> bool {
    if !job.scheduled.is_empty() || !prior.is_some_and(|n| n.status == "pass") {
        return true;
    }
    let branch = job.git_ref.trim_start_matches("refs/heads/");
    workflow_files(repo, &job.sha).and_then(|f| workflow::plan(&f, branch)).map(|p| p.iter().any(|j| !kept.iter().any(|k| k.job == j.id))).unwrap_or(false)
}

/// Whether a spooled job will run anything when a worker takes it (a merge spools main's head,
/// which usually adds nothing): one that won't is no run waiting, for status, wait and the queue.
pub fn would_run(forge: &Forge, job: &Job) -> bool {
    let Ok(repo) = forge.repo(&job.repo) else { return true };
    let prior = forge.ci_note(&repo, &job.sha).ok().flatten();
    let kept = kept_jobs(&repo, job, prior.as_ref());
    runs_anything(&repo, job, prior.as_ref(), &kept)
}

/// What wicket said of a box that ended without posting a status, with mf's own reading added
/// where it knows better (mf-lac): exit 97 is the child's bootstrap, which never reached mf's job
/// feed or got its job, so nothing of the job ran.
fn explain_box_end(why: &str) -> String {
    let w = why.to_ascii_lowercase();
    let exit_97 = w.contains("exit") && w.split(|c: char| !c.is_ascii_digit()).any(|n| n == "97");
    if exit_97 {
        format!("{why} (exit 97: the box couldn't reach mf's job feed or fetch its job, so nothing of the job ran; a rerun usually passes)")
    } else {
        why.to_string()
    }
}

/// A run's or job's time split as people read it: waiting up to the box's start, and running
/// from there. `total` is the measured duration, so the two always add up to it.
fn split_seconds(total: u64, started: Option<&str>, box_started: Option<&str>) -> (u64, u64) {
    let t = |s: &str| chrono::DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp());
    let waited = match (started.and_then(t), box_started.and_then(t)) {
        (Some(s), Some(b)) => (b - s).max(0) as u64,
        _ => total,
    }
    .min(total);
    (waited, total - waited)
}

/// A run a restarted server takes over because wicket still runs its jobs' boxes (mf-vgm): its
/// note as the old server left it, and the boxes to wait for, by job id.
struct Resume {
    note: CiNote,
    boxes: HashMap<String, crate::store::SpawnBox>,
    spool: Option<i64>,
}

/// Run every job a push of this commit triggers, and record one verdict. `spool` is the worker's
/// spool row, released as soon as the verdict is written.
fn run_commit(forge: &Forge, job: &Job, spool: Option<i64>) -> Result<()> {
    run_commit_after_verdict(forge, job, spool, None, || {})
}

/// Finishes a run whose job boxes a restarted mf adopted (mf-vgm): the same path as a run of its
/// own, from the note the old server was writing, waiting for each adopted box instead of spawning.
fn resume_run(forge: &Forge, repo_name: &str, sha: &str, resume: Resume) -> Result<()> {
    let spool = resume.spool;
    let note = &resume.note;
    let job = Job { repo: repo_name.into(), git_ref: note.git_ref.clone(), sha: sha.into(), pushed_by: note.pushed_by.clone().unwrap_or_else(|| "mf".into()), on_behalf_of: note.on_behalf_of.clone(), scheduled: vec![] };
    // In flight while it finishes, as a run of this process would be: a drain waits for it, and
    // a status read sees the run it is writing.
    IN_FLIGHT.lock().unwrap().push(InFlight { repo: repo_name.into(), sha: sha.into(), stage: Stage::Run(note.run), spool });
    struct Out<'a>(&'a str, &'a str, Option<i64>);
    impl Drop for Out<'_> {
        fn drop(&mut self) {
            IN_FLIGHT.lock().unwrap().retain(|f| !(f.repo == self.0 && f.sha == self.1 && f.spool == self.2));
        }
    }
    let _out = Out(repo_name, sha, spool);
    run_commit_after_verdict(forge, &job, spool, Some(resume), || {})
}

/// As run_commit, with `after_verdict` run once the verdict is written and the spool row released,
/// before the bookkeeping that follows: a test holds it there to see the rerun claimable in that
/// window. `resume` continues a run a restart took over instead of starting one.
fn run_commit_after_verdict(forge: &Forge, job: &Job, spool: Option<i64>, resume: Option<Resume>, after_verdict: impl FnOnce()) -> Result<()> {
    let repo = forge.repo(&job.repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let branch = job.git_ref.trim_start_matches("refs/heads/");
    let logs = forge.root.logs_dir().join(&job.repo);
    std::fs::create_dir_all(&logs)?;
    let write = |n: &CiNote| crate::ci_worker::InProcess::new(forge).post_result(&job.repo, n);
    // The commit's note before this run's (read once, before this run writes its own over it):
    // what passed is kept and each job's attempt counts on from it. None when resuming.
    let mut before: Option<(Option<CiNote>, Vec<JobResult>)> = None;
    let (run, mut note, resume_boxes, t0) = match resume {
        Some(r) => {
            let note = r.note;
            // The run's time began with the old server: its duration is the whole run's, not this
            // process's part of it.
            let started = chrono::DateTime::parse_from_rfc3339(&note.started).ok().map(|t| t.timestamp()).unwrap_or_else(|| chrono::Utc::now().timestamp());
            let age = (chrono::Utc::now().timestamp() - started).max(0) as u64;
            (note.run, note, r.boxes, Instant::now() - Duration::from_secs(age))
        }
        None => {
            // A job that passed for this commit is never run again. A commit that
            // passed runs only the jobs this ref adds (main's own jobs, after a merge);
            // with none, its verdict stays as it is.
            let prior = forge.ci_note(&repo, &job.sha).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            // A scheduled run joins the commit's own run's verdict, so it waits for that one to conclude:
            // a run still pending on a newer commit's (mf-3mx) would never settle under another run.
            if !job.scheduled.is_empty() && prior.as_ref().is_some_and(|n| matches!(n.status.as_str(), "queued" | "running" | "pending")) {
                eprintln!("mf ci: {}@{}: scheduled {} skipped: the commit's own run hasn't concluded", job.repo, &job.sha[..12.min(job.sha.len())], job.scheduled.join(", "));
                in_flight_stage(&job.repo, &job.sha, Stage::Nothing);
                return Ok(());
            }
            let kept = kept_jobs(&repo, job, prior.as_ref());
            if !runs_anything(&repo, job, prior.as_ref(), &kept) {
                // It writes no note, so its flight ends here: a status read isn't a run waiting for it.
                in_flight_stage(&job.repo, &job.sha, Stage::Nothing);
                return Ok(());
            }
            let run = next_run(forge)?;
            // From here this run's note is due: until it's written, a read sees the run before's, so the
            // flight must name the run that is coming.
            in_flight_stage(&job.repo, &job.sha, Stage::Run(run));
            let note = CiNote {
                status: "running".into(),
                run,
                sha: job.sha.clone(),
                git_ref: job.git_ref.clone(),
                started: now(),
                duration_s: None,
                waited_s: None,
                ran_s: None,
                summary: None,
                log: format!("mf ci log {run}"),
                pushed_by: Some(job.pushed_by.clone()).filter(|s| !s.is_empty()),
                on_behalf_of: job.on_behalf_of.clone(),
                jobs: vec![],
                worker: Some(me().to_string()),
            };
            write(&note)?;
            before = Some((prior, kept));
            (run, note, HashMap::new(), Instant::now())
        }
    };

    let finish = |note: &mut CiNote, status: &str, summary: String| -> Result<()> {
        note.status = status.into();
        note.summary = Some(summary);
        let total = t0.elapsed().as_secs();
        // The run's first job box: a kept job's box ran in an earlier run, so it isn't this
        // run's wait. With no box at all, all of its time was waiting.
        let first_box = note.jobs.iter().filter(|j| j.run.is_none()).filter_map(|j| j.box_started.as_deref()).min();
        let (waited_s, ran_s) = split_seconds(total, Some(&note.started), first_box);
        note.duration_s = Some(total);
        note.waited_s = Some(waited_s);
        note.ran_s = Some(ran_s);
        write(note)
    };
    // Planning failures (no workflows, a bad file, an unknown profile) are the
    // commit's own fault: an `error` verdict, explained in <run>.log.
    let fail_early = |note: &mut CiNote, why: String| -> Result<()> {
        crate::ci_worker::write_log(&log_file(&logs, run, None), &format!("microforge: {why}\n")).ok();
        finish(note, "error", why)?;
        if let Some(id) = spool {
            spool_finished(forge, id);
        }
        Ok(())
    };

    let settings = match Settings::load(&forge.root) {
        Ok(s) => s,
        Err(e) => return fail_early(&mut note, format!("server CI config: {e:#}")),
    };
    if settings.sandbox == Sandbox::Off {
        return fail_early(&mut note, "CI is off on this server (mf.toml: [ci] sandbox = \"off\")".into());
    }
    let main = git::resolve(&repo, MAIN).ok().flatten();
    let files = match workflow_files(&repo, &job.sha) {
        Ok(f) if f.is_empty() => return fail_early(&mut note, format!("no workflows in {} in this commit", workflow::DIR)),
        Ok(f) => f,
        Err(e) => return fail_early(&mut note, format!("{e:#}")),
    };
    // A scheduled run (`on: schedule`) plans the workflows that fired; a push's, the rest.
    // A merge queue candidate's run (mf-queue spools those) also runs `on: merge_queue` workflows.
    let trigger = match (job.scheduled.is_empty(), job.pushed_by == "mf-queue") {
        (false, _) => workflow::Trigger::Schedule(&job.scheduled),
        (true, true) => workflow::Trigger::Queue,
        (true, false) => workflow::Trigger::Push,
    };
    let mut plan = match workflow::plan_for(&files, branch, trigger).and_then(|p| workflow::check_env_keys(&p).map(|_| p)) {
        Ok(p) if p.is_empty() => return fail_early(&mut note, format!("no workflow job runs on a push to {branch}")),
        Ok(p) => p,
        Err(e) => return fail_early(&mut note, format!("{e:#}")),
    };
    if job.git_ref == MAIN {
        publish_from_main_before(&repo, &job.sha, &mut plan);
    }
    if let Some(j) = plan.iter().find(|j| !settings.profiles.contains_key(&j.runs_on)) {
        return fail_early(&mut note, format!("job {}: runs-on {:?} is not a runner profile on this server", j.id, j.runs_on));
    }
    // On main, a job whose profile has a warm runner (mf-7b2.5) goes to it, where that runner
    // serves the job's repo and workflow file; elsewhere it stays as planned, cold.
    for j in plan.iter_mut() {
        let Some(w) = settings.profiles[&j.runs_on].warm.clone() else { continue };
        let stem = j.id.split('/').next().unwrap_or("").to_string();
        let serves = settings.profiles[&w].runner.as_ref().is_some_and(|s| s.refs.iter().any(|r| r == &job.git_ref) && s.repos.iter().any(|r| r == &job.repo) && s.workflows.iter().any(|x| x == &stem));
        if serves {
            j.runs_on = w;
        }
    }
    // Runner profiles (mf-chb.9) serve only their repos, workflow files and refs. A job on a ref
    // its profile doesn't serve doesn't run here (main-only suites on a branch); one in a repo or
    // workflow file it doesn't serve is an error.
    let mut dropped = vec![];
    for j in &plan {
        if let Some(scope) = &settings.profiles[&j.runs_on].runner {
            let stem = j.id.split('/').next().unwrap_or("");
            if !scope.repos.iter().any(|r| r == &job.repo) || !scope.workflows.iter().any(|w| w == stem) {
                return fail_early(&mut note, format!("job {}: runs-on {:?} serves only repos {:?} and workflows {:?}", j.id, j.runs_on, scope.repos, scope.workflows));
            }
            if !scope.refs.iter().any(|r| r == &job.git_ref) {
                dropped.push(j.id.clone());
            }
        }
    }
    if !dropped.is_empty() {
        plan.retain(|j| !dropped.contains(&j.id));
        if let Some(j) = plan.iter().find(|j| j.needs.iter().any(|n| dropped.contains(n))) {
            return fail_early(&mut note, format!("job {} needs a job that runs only on its runner's refs, not {}", j.id, job.git_ref));
        }
        if plan.is_empty() {
            return fail_early(&mut note, format!("every job here runs only on refs its runner serves, not {}", job.git_ref));
        }
    }

    if let Some((prior, kept)) = before {
        // The planned jobs in order, those that passed before kept as they were;
        // then any other job that passed before (one a branch ran, main doesn't).
        note.jobs = plan
            .iter()
            .map(|j| match kept.iter().find(|k| k.job == j.id) {
                Some(k) => k.clone(),
                None => JobResult {
                    job: j.id.clone(),
                    runs_on: j.runs_on.clone(),
                    status: "queued".into(),
                    started: None,
                    duration_s: None,
                    waited_s: None,
                    ran_s: None,
                    summary: None,
                    run: None,
                    // One more than the last run of this commit on this ref had for it, if it had it.
                    attempt: Some(
                        prior
                            .as_ref()
                            .filter(|n| n.git_ref == job.git_ref)
                            .and_then(|n| n.jobs.iter().find(|r| r.job == j.id))
                            .map_or(1, |r| r.attempt.unwrap_or(1) + 1),
                    ),
                    steps: vec![],
                    box_started: None,
                    mf_setup: None,
                    warnings: vec![],
                },
            })
            .collect();
        note.jobs.extend(kept.iter().filter(|k| !plan.iter().any(|j| j.id == k.job)).cloned());
        // A resumed run's note is already the old server's: its jobs keep their statuses.
        write(&note)?;
    }

    // Whether a job here may publish: a run on main, of a commit on main (mf-22u).
    let may_publish = job.git_ref == MAIN && main.as_deref().is_some_and(|m| m == job.sha || git::is_ancestor(&repo, &job.sha, m).unwrap_or(false));
    // A publishing job on main builds alongside the run's gating jobs, not after its needs
    // (mf-1l4): its publish is held until the gating jobs pass instead. Only when its publish
    // is held: one another planned job needs waits for its needs, so it can't publish early
    // past its gate (mf-1l4 review).
    let builds_alongside: Vec<bool> = plan.iter().map(|j| may_publish && hold_publish(&plan, j)).collect();
    // A job that needs a signed publish's package is its consumer (e.g. mf's deploy needs the
    // signed mf-main the build job publishes). It waits for the signed publish to be released,
    // and it cannot itself hold that release: holding it until the consumer passes would make
    // the consumer wait for itself (A needs B, B is released only after A passes). The signed
    // publish still waits for every other gating job (the tests, the build itself).
    let signed_publisher_indices: Vec<usize> = plan.iter().enumerate().filter(|(_, j)| j.publish.as_ref().is_some_and(|p| !p.sign.is_empty())).map(|(i, _)| i).collect();
    let consumer_publishers: Vec<Vec<usize>> = plan.iter().map(|j| signed_publisher_indices.iter().copied().filter(|&pi| depends_on(&plan, &j.id, &plan[pi].id)).collect()).collect();
    let consumes_signed_publish: Vec<bool> = consumer_publishers.iter().map(|ps| !ps.is_empty()).collect();
    let signed_consumers: Vec<String> = plan.iter().zip(&consumes_signed_publish).filter(|(_, c)| **c).map(|(j, _)| j.id.clone()).collect();
    // Each job runs once everything it needs has passed, in a thread of its
    // own, holding one of the server's job permits; one whose needs failed is
    // skipped. Jobs that passed before (kept) are already done.
    let work_dir = forge.root.work_dir();
    let note_m = Mutex::new(note);
    let write_m = |n: &CiNote| write(n);
    // Signed files held (mf-3mx) go out once every gating job passed (Wicket, 2026-12-04): a
    // continue-on-error job still running doesn't hold them.
    let not_gating: Vec<String> = plan.iter().filter(|j| j.continue_on_error).map(|j| j.id.clone()).collect();
    let mut released = false;
    // A merge queue run stops at its first failed job (Alex, 2026-12-12, mf-b5a): one failure
    // decides the candidate, so its other jobs are stopped and those not started are skipped. A
    // branch's run finishes every job: its agent wants the whole picture.
    let queue_run = job.pushed_by == "mf-queue";
    let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = &stop_flag;
    // Listed while it runs, so the sweep (`cancel_unneeded`) can stop a run nobody needs (mf-b5a).
    let cancelled: Arc<Mutex<Option<String>>> = Arc::default();
    let _live = LiveRun::add(&job.repo, &job.sha, &job.git_ref, queue_run, &stop_flag, &cancelled);
    let stopped_summary = || cancelled.lock().unwrap().clone().unwrap_or_else(|| ci_spawn::STOPPED.to_string());
    std::thread::scope(|sc| -> Result<()> {
        let (done_tx, done_rx) = std::sync::mpsc::channel::<usize>();
        let mut started = vec![false; plan.len()];
        let mut running = 0usize;
        loop {
            {
                let mut n = note_m.lock().unwrap();
                for (i, pj) in plan.iter().enumerate() {
                    if started[i] {
                        continue;
                    }
                    if n.jobs[i].run.is_some() {
                        started[i] = true; // passed in an earlier run
                        continue;
                    }
                    if stop.load(std::sync::atomic::Ordering::SeqCst) {
                        n.jobs[i].status = "skipped".into();
                        n.jobs[i].summary = Some(stopped_summary());
                        started[i] = true;
                        write_m(&n)?;
                        continue;
                    }
                    let need = |name: &String| n.jobs.iter().find(|r| &r.job == name).map(|r| r.status.clone());
                    let states: Vec<(String, Option<String>)> = if builds_alongside[i] {
                        vec![]
                    } else {
                        pj.needs.iter().map(|x| (x.clone(), need(x))).collect()
                    };
                    if let Some((x, _)) = states.iter().find(|(_, st)| !matches!(st.as_deref(), Some("pass") | Some("queued") | Some("running"))) {
                        n.jobs[i].status = "skipped".into();
                        n.jobs[i].summary = Some(format!("needs {x}, which did not pass"));
                        started[i] = true;
                        write_m(&n)?;
                        continue;
                    }
                    if !states.iter().all(|(_, st)| st.as_deref() == Some("pass")) {
                        continue; // waits on a need still queued or running
                    }
                    if may_publish
                        && consumes_signed_publish[i]
                        && !released
                        && !signed_publish_ready(forge, &job.repo, &job.sha, run, &n, &plan, &consumer_publishers[i])
                    {
                        continue; // waits for the signed package it needs to be released
                    }
                    started[i] = true;
                    running += 1;
                    let done_tx = done_tx.clone();
                    let adopted = resume_boxes.get(&pj.id).cloned();
                    let hold_publish = hold_publish(&plan, pj);
                    let (note_m, settings, logs, repo, main, work_dir) = (&note_m, &settings, &logs, &repo, &main, &work_dir);
                    let write_m = &write_m;
                    sc.spawn(move || {
                        let profile = &settings.profiles[&pj.runs_on];
                        // Main's jobs, then a merge queue candidate's, then a branch's get a slot and
                        // room first, each oldest first (mf-126, mf-h19): set before the permit.
                        ci_spawn::set_job_class(if job.git_ref == MAIN { 0 } else if job.pushed_by == "mf-queue" { 1 } else { ci_spawn::CLASS_BRANCH });
                        // A runner's job (mf-chb.9) runs elsewhere: it takes none of this server's slots.
                        let _permit = profile.runner.is_none().then(crate::ci_spawn::take_permit);
                        ci_spawn::set_run_stop(Some(Arc::clone(stop)));
                        let timeout = match &adopted {
                            Some(b) => Duration::from_secs(b.timeout_s.max(0) as u64),
                            None => match pj.timeout_minutes {
                                Some(m) => profile.timeout.min(Duration::from_secs(m * 60)),
                                None => profile.timeout,
                            },
                        };
                        let old_started = note_m.lock().unwrap().jobs[i].started.clone();
                        if adopted.is_none() {
                            let mut n = note_m.lock().unwrap();
                            n.jobs[i].status = "running".into();
                            n.jobs[i].started = Some(now());
                            write_m(&n).ok();
                        }
                        // An adopted job's time began with its box in the old server.
                        let jt = match &old_started {
                            Some(s) if adopted.is_some() => {
                                let age = chrono::DateTime::parse_from_rfc3339(s).ok().map(|t| (chrono::Utc::now().timestamp() - t.timestamp()).max(0) as u64).unwrap_or(0);
                                Instant::now() - Duration::from_secs(age)
                            }
                            _ => Instant::now(),
                        };
                        let log = match &adopted {
                            Some(b) => std::path::PathBuf::from(&b.log),
                            None => log_file(logs, run, Some(&pj.id)),
                        };
                        let attempt = note_m.lock().unwrap().jobs[i].attempt.unwrap_or(1);
                        set_current_job(&job.repo, run, &pj.id);
                        let ctx = JobCtx { forge, repo_name: &job.repo, run, attempt, may_publish, hold_publish, repo, sha: &job.sha, git_ref: &job.git_ref, main: main.as_deref(), work: work_dir, scheduled: !job.scheduled.is_empty() };
                        let publish = pj.publish.as_ref().filter(|_| may_publish);
                        let outcome = match (&adopted, &profile.runner) {
                            (Some(b), _) => match &settings.sandbox {
                                Sandbox::Spawn(r) => match ci_spawn::Feed::shared(r.feed_port).and_then(|feed| ci_spawn::adopt_child(r, feed, b, &forge.root.dir)) {
                                    Ok(end) => spawn_box_result(&ctx, pj, &log, timeout, publish, b.result.as_ref().map(std::path::PathBuf::from).as_deref(), b.out.as_ref().map(std::path::PathBuf::from).as_deref(), end),
                                    Err(e) => Err(e),
                                },
                                _ => Err(anyhow::anyhow!("a spawned box was recorded for a server no longer using sandbox = \"spawn\"")),
                            },
                            (None, Some(_)) => execute_remote(&ctx, pj, &log, &pj.runs_on, profile, timeout),
                            (None, None) => ci_spawn::with_box_job(&forge.root.dir, &job.repo, &job.git_ref, &job.sha, run, &pj.id, || execute(&ctx, pj, &log, &settings.sandbox, profile, timeout)),
                        };
                        // An adopted box's working directory was the old server's tempdir; its files
                        // are read now, so it can go as a finished job's does.
                        if let Some(b) = &adopted {
                            let boxdir = std::path::PathBuf::from(&b.dir);
                            if let Some(tmp) = boxdir.parent()
                                && tmp.file_name().is_some_and(|n| n.to_string_lossy().starts_with("mf-ci-"))
                            {
                                std::fs::remove_dir_all(tmp).ok();
                            }
                        }
                        // When its box started running: kept on the job, no longer live.
                        clear_current_job();
                        let box_started = match &adopted {
                            Some(b) => chrono::DateTime::from_timestamp(b.started, 0).map(|t| t.to_rfc3339()),
                            None => take_box_started(&job.repo, run, &pj.id),
                        };
                        // mf's own setup failing is mf's, never the job's (mf-cgr): its summary says
                        // so, and the note keeps it for the queue to test the candidate again.
                        let mf_setup = matches!(&outcome, Err(e) if ci_spawn::is_setup_failure(e));
                        let (status, summary) = match outcome {
                            Ok(Outcome::Exited(0)) => ("pass", "exit 0".to_string()),
                            Ok(Outcome::Exited(c)) => ("fail", format!("exit {c}")),
                            Ok(Outcome::BoxFailed(-1)) => {
                                ("fail", format!("its box ended without a status: out of memory, stopped, or its {}s timeout (the log says which)", timeout.as_secs()))
                            }
                            Ok(Outcome::BoxFailed(c)) => {
                                ("fail", format!("its box failed or reached its {}s timeout (wicket run exited {c}; the log says which)", timeout.as_secs()))
                            }
                            Ok(Outcome::TimedOut) => ("fail", format!("timed out after {}s", timeout.as_secs())),
                            Err(e) => {
                                // After whatever the job (or its runner) already logged.
                                let _ = crate::ci_worker::append_log(&log, format!("microforge: {e:#}\n").as_bytes());
                                let summary = match mf_setup {
                                    true => format!("mf: {e:#}"),
                                    false => format!("{e:#}"),
                                };
                                // A runner job a newer main commit took over (mf-chb.9) is skipped, not failed.
                                // mf-3mx: it waits on the newer run, and takes its outcome.
                                if format!("{e:#}").starts_with(SUPERSEDED) { ("pending", summary) } else { ("error", summary) }
                            }
                        };
                        // A merge queue run (mf-b5a): a job that didn't pass once the run was stopped
                        // was stopped, not failed; the first gating job to fail stops the rest.
                        let (status, summary) = if status != "pass" && stop.load(std::sync::atomic::Ordering::SeqCst) {
                            ("skipped", stopped_summary())
                        } else {
                            if queue_run && matches!(status, "fail" | "error") && !pj.continue_on_error {
                                stop.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            (status, summary)
                        };
                        // The job's own summary line (mf-pvx.3) in place of "exit N"; mf's own
                        // words for a timeout, a box failure or an error win.
                        let steps = step_results(&log, pj);
                        // A failed job without its own summary says which step failed.
                        // (One step is the job: "exit N" says it all.)
                        let failed_step = steps.iter().position(|s| s.status == "fail").filter(|_| steps.len() > 1).map(|i| {
                            let n = i + 1;
                            match steps[i].name == format!("step {n}") {
                                true => format!("step {n} failed: {summary}"),
                                false => format!("step {n} ({}) failed: {summary}", steps[i].name),
                            }
                        });
                        let mut summary = match (status, summary.starts_with("exit ")) {
                            ("pass" | "fail", true) => job_summary(&log).or(failed_step).unwrap_or(summary),
                            _ => summary,
                        };
                        // Its annotations (mf-pvx.2), checked, on the commit; what was wrong, in its log.
                        // A test that passed only on retry is a warning on the passed job (mf-wqy.1),
                        // counted per test over time; it does not make the job or run fail.
                        let (list, mut warnings, wrong) = job_annotations_with_warnings(&log);
                        let mut said = vec![];
                        if !list.is_empty() {
                            said.push(format!("microforge: {} annotation(s) kept (mf ci annotations)", list.len()));
                        }
                        said.extend(wrong.iter().map(|w| format!("microforge: annotations.jsonl: {w}")));
                        if !warnings.is_empty() {
                            match crate::store::open(&forge.root.dir) {
                                Ok(c) => {
                                    let at = chrono::Utc::now().timestamp();
                                    for w in warnings.iter_mut() {
                                        match crate::store::flaky_test_record(&c, &job.repo, &w.test, w.file.as_deref(), w.line, w.retries, run, &pj.id, at) {
                                            Ok(n) => w.count = Some(n),
                                            Err(e) => said.push(format!("microforge: counting flaky test {}: {e:#}", w.test)),
                                        }
                                    }
                                }
                                Err(e) => said.push(format!("microforge: counting flaky tests: {e:#}")),
                            }
                        }
                        if let Err(e) = crate::ci_worker::store_annotations(repo, &job.sha, &pj.id, run, &list) {
                            said.push(format!("microforge: storing the annotations failed: {e:#}"));
                        }
                        if status == "pass" && !warnings.is_empty() {
                            let names: Vec<&str> = warnings.iter().map(|w| w.test.as_str()).collect();
                            let note = format!("pass with warnings: {} flaky test(s) passed only on retry ({})", warnings.len(), names.join(", "));
                            summary = if summary == "exit 0" { note } else { format!("{summary}; {note}") };
                        }
                        if !said.is_empty() {
                            let _ = crate::ci_worker::append_log(&log, format!("{}\n", said.join("\n")).as_bytes());
                        }
                        let mut n = note_m.lock().unwrap();
                        n.jobs[i].status = status.into();
                        n.jobs[i].summary = Some(summary);
                        n.jobs[i].steps = steps;
                        n.jobs[i].mf_setup = mf_setup.then_some(true);
                        n.jobs[i].warnings = warnings;
                        let total = jt.elapsed().as_secs();
                        let (waited_s, ran_s) = split_seconds(total, n.jobs[i].started.as_deref(), box_started.as_deref());
                        n.jobs[i].duration_s = Some(total);
                        n.jobs[i].waited_s = Some(waited_s);
                        n.jobs[i].ran_s = Some(ran_s);
                        n.jobs[i].box_started = box_started;
                        write_m(&n).ok();
                        done_tx.send(i).ok();
                    });
                }
            }
            if running == 0 {
                // Nothing running and nothing more can start: a need that never
                // started (e.g. one the plan lacks) leaves its job unrun.
                let mut n = note_m.lock().unwrap();
                for (i, _) in plan.iter().enumerate() {
                    if !started[i] {
                        n.jobs[i].status = "skipped".into();
                        n.jobs[i].summary = Some("its needs never ran".into());
                    }
                }
                write_m(&n)?;
                return Ok(());
            }
            done_rx.recv().ok();
            running -= 1;
            if !released && held_dir(forge, &job.repo, &job.sha).exists() {
                let n = note_m.lock().unwrap().clone();
                if n.jobs
                    .iter()
                    .filter(|j| !not_gating.contains(&j.job) && !(may_publish && signed_consumers.contains(&j.job)))
                    .all(|j| j.status == "pass")
                {
                    let mut gates = n;
                    gates.status = "pass".into();
                    release_held(forge, &job.repo, &repo, &gates);
                    released = true;
                }
            }
        }
    })?;
    let mut note = note_m.into_inner().unwrap();

    // A job marked continue-on-error (mf-pvx.9) keeps its own verdict but doesn't decide the run's.
    let allowed: Vec<String> = plan.iter().filter(|j| j.continue_on_error).map(|j| j.id.clone()).collect();
    // A job a newer main commit's run took over (mf-chb.9) is pending on it (mf-3mx), unless that
    // run has its verdict already.
    settle_pending(forge, &job.repo, &repo, &mut note)?;
    let (status, summary) = verdict(&note, &allowed);
    // A run cancelled as unneeded (mf-b5a) is no verdict on its commit: `superseded`.
    let (status, summary) = match cancelled.lock().unwrap().clone() {
        Some(why) if status != "pass" => ("superseded", why),
        _ => (status, summary),
    };
    finish(&mut note, status, summary.clone())?;
    // When this run was first queued, read while its spool row is still there (the release below
    // removes it).
    let queued_at = match status {
        "pass" => crate::store::open(&forge.root.dir).and_then(|c| crate::store::spool_added(&c, &job.repo, &job.sha)).ok().flatten(),
        _ => None,
    };
    // The run has concluded. Let a rerun of this commit be claimed now, not after the bookkeeping
    // below, which another run need not wait for (mf-61h). Its jobs are all done, and its verdict is
    // written, so no second worker can run this commit beside it.
    if let Some(id) = spool {
        spool_finished(forge, id);
    }
    after_verdict();
    // A passed run's waiting and running times, apart, for the queue page's estimates: waiting is in
    // the queue (from when it was first spooled) and for room (until its first box ran); running is
    // from its first box to its end.
    if status == "pass"
        && let Ok(c) = crate::store::open(&forge.root.dir)
    {
        let t = |s: &str| chrono::DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp());
        let (started, end) = (t(&note.started), chrono::Utc::now().timestamp());
        let queued = queued_at.as_deref().and_then(t).or(started);
        let first_box = note.jobs.iter().filter(|j| j.run.is_none()).filter_map(|j| j.box_started.as_deref().and_then(t)).min().or(started);
        if let (Some(q), Some(b)) = (queued, first_box) {
            let kind = match (job.git_ref == MAIN, job.pushed_by == "mf-queue") {
                (true, _) => crate::store::RUN_MAIN,
                (false, true) => crate::store::RUN_QUEUE,
                (false, false) => crate::store::RUN_BRANCH,
            };
            let _ = crate::store::run_time_add(&c, &job.repo, kind, (b - q).max(0) as u64, (end - b).max(0) as u64, end);
        }
    }
    concluded(forge, &job.repo, &repo, &note);
    // A branch's CI on its issue, when its state changed (mf-pvx.6).
    // Failures on main filed on the repo's Beads, when main's .mf/config.toml asks (mf-pvx.7).
    if job.git_ref == MAIN {
        crate::issues::main_finished(&forge.root, &job.repo, &note);
        // And the merge's queuer, and the repo's main watchers, told (main has no branch owner).
        crate::wake::main_finished(&forge.root, &job.repo, &note);
    }
    if job.git_ref != MAIN {
        crate::issues::ci_finished(&forge.root, &job.repo, &job.git_ref, &note);
        // A reviewer's --when-green request queues the branch now, or lapses (mf-6ub).
        if let Err(e) = crate::merge_queue::when_green_ci(forge, &job.repo, &job.git_ref, &note.sha, &note.status) {
            eprintln!("mf ci: {}@{}: a --when-green request: {e:#}", job.repo, &note.sha[..12.min(note.sha.len())]);
        }
    }

    // A failure on a branch already put up for review needs the owner to know
    // the request is stale; failures on unrequested work are the agent's.
    if status != "pass" && status != "superseded" && forge.ever_requested(&repo, &job.sha).unwrap_or(false) {
        let issue = crate::base::issue_of(&job.git_ref);
        crate::notify::send(&forge.root, crate::notify::Event {
            kind: "ci_failed",
            repo: &job.repo,
            git_ref: &job.git_ref,
            issue: issue.as_deref(),
            message: format!("CI {status} on {}/{branch} (run {run}, {summary}), which is up for review", job.repo),
        });
    }
    Ok(())
}

/// The publish blocks of main's workflows that sign (mf-wgx.13): a tag releases their builds.
pub fn signed_publishes(repo: &Path) -> Vec<workflow::Publish> {
    let Ok(Some(main)) = git::resolve(repo, MAIN) else { return vec![] };
    let mut v: Vec<workflow::Publish> = workflow_files(repo, &main)
        .and_then(|f| workflow::plan(&f, "main"))
        .map(|p| p.into_iter().filter_map(|j| j.publish).filter(|p| !p.sign.is_empty()).collect())
        .unwrap_or_default();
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
    let mut v: Vec<String> = workflow_files(repo, &main)
        .and_then(|f| workflow::plan(&f, "main"))
        .map(|p| p.into_iter().filter_map(|j| j.publish.map(|p| p.package)).collect())
        .unwrap_or_default();
    v.sort();
    v.dedup();
    v
}

/// The commit's workflow files, `(file stem, text)`, read from git (not a
/// checkout), sorted by name.
pub(crate) fn workflow_files(repo: &Path, sha: &str) -> Result<Vec<(String, String)>> {
    let listing = Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["ls-tree", "--name-only", &format!("{sha}:{}", workflow::DIR)])
        .stderr(Stdio::null())
        .output()?;
    if !listing.status.success() {
        return Ok(vec![]); // no such directory
    }
    let mut files = vec![];
    for name in String::from_utf8_lossy(&listing.stdout).lines() {
        let Some(stem) = name.strip_suffix(".yml").or_else(|| name.strip_suffix(".yaml")) else { continue };
        let blob = Command::new("git")
            .arg("--git-dir")
            .arg(repo)
            .args(["show", &format!("{sha}:{}/{name}", workflow::DIR)])
            .output()?;
        if !blob.status.success() {
            bail!("reading {}/{name}", workflow::DIR);
        }
        files.push((stem.to_string(), String::from_utf8(blob.stdout).with_context(|| format!("{name} is not UTF-8"))?));
    }
    files.sort();
    Ok(files)
}

enum Outcome {
    Exited(i32),
    /// `wicket run` ended non-zero: the job failed, timed out or was stopped
    /// (its exit code is wicket's, not the job's).
    BoxFailed(i32),
    TimedOut,
}

/// How long past the job's own timeout mf waits for its box to start and stop.
const BOX_GRACE: Duration = Duration::from_secs(120);

/// A job's box name: `mf-ci-<job id>`, as wicket's names allow (at most 32).
fn box_name(job: &PlannedJob) -> String {
    let slug: String = job.id.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    format!("mf-ci-{slug}").chars().take(32).collect::<String>().trim_end_matches('-').to_string()
}

/// The manifest of a job's box: a program with no reach (so no network), in
/// a zone of its own, within the profile's limits.
fn box_manifest(job: &PlannedJob, b: &BoxSpec, timeout: Duration) -> Result<String> {
    let name = box_name(job);
    let mut program = serde_json::json!({ "name": name, "command": ["bash", "/workspace/run.sh"] });
    if let Some(i) = &b.image {
        program["image"] = i.clone().into();
    }
    let m = serde_json::json!({
        "task": format!("mf ci job {}", job.id),
        "program": program,
        "zone": {
            "name": "mf-ci",
            "limits": { "memory": b.memory, "cpus": b.cpus, "timeout": format!("{}s", timeout.as_secs().max(1)) },
        },
    });
    Ok(serde_yaml::to_string(&m)?)
}

/// What the box runs: the job's environment, then its script, in its checkout.
#[cfg(test)]
fn box_prelude(env: &BTreeMap<String, String>) -> String {
    box_prelude_in(env, "/workspace", &[], &[])
}

/// The prelude with its box directory given as a shell word (`"$MF_BOX"` for a
/// spawned child, which unpacks its payload where its bootstrap says).
/// `ro` and `overlays` are the profile's paths in the image: each read-only one
/// linked at its path in the job, each overlay copied there, writable.
/// The job box's script, sending the files a passed job publishes to mf's feed before it ends
/// (mf-22u). Patterns are expanded in the checkout; one that matches nothing fails the job.
fn with_publish_upload(prelude: &str, dir: &str, patterns: &[String]) -> String {
    let q = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    let pats: Vec<String> = patterns.iter().map(|p| q(p)).collect();
    let tail = format!("exec bash {dir}/job.sh\n");
    let body = format!(
        r#"bash {dir}/job.sh
code=$?
if [ "$code" = 0 ]; then
  cd {dir}/work
  files=()
  for p in {pats}; do
    m=$(compgen -G "$p") || {{ echo "microforge: publish: $p matched no file" >&2; exit 96; }}
    while IFS= read -r f; do files+=("$f"); done <<< "$m"
  done
  tar -cf {dir}/.mf-publish.tar -- "${{files[@]}}" || {{ echo "microforge: publish: packing the files failed" >&2; exit 96; }}
  # Asked again on a fresh link if the first fails: a wicket update cuts the box's link (BOOT).
  sent=
  for i in 1 2 3 4 5; do
    curl -sSf --noproxy '*' -H 'Expect:' -T {dir}/.mf-publish.tar "$MF_FEED/result" && {{ sent=1; break; }}
    sleep 2; MF_FEED=$(bash {dir}/.mf-feed 2>/dev/null || echo "$MF_FEED")
  done
  [ -n "$sent" ] || {{ echo "microforge: publish: sending the files to mf failed" >&2; exit 96; }}
  echo "microforge: sent ${{#files[@]}} file(s) to publish"
fi
exit "$code"
"#,
        pats = pats.join(" ")
    );
    match prelude.strip_suffix(&tail) {
        Some(head) => format!("{head}{body}"),
        None => format!("{prelude}\n{body}"),
    }
}


/// What came of a job's $MF_OUT, for its log.
#[derive(Debug, PartialEq)]
pub enum OutKept {
    Empty,
    Kept { files: usize, bytes: u64, refused: Vec<String> },
    Dropped(String),
}

impl OutKept {
    pub fn say(&self) -> Option<String> {
        match self {
            OutKept::Empty => None,
            OutKept::Kept { files, bytes, refused } if refused.is_empty() => Some(format!("microforge: $MF_OUT: kept {files} file(s), {bytes} bytes")),
            OutKept::Kept { files, bytes, refused } => Some(format!(
                "microforge: $MF_OUT: kept {files} file(s), {bytes} bytes; refused {} (symlinks, hard links and special files aren't copied out): {}",
                refused.len(),
                refused.iter().take(10).cloned().collect::<Vec<_>>().join(", ")
            )),
            OutKept::Dropped(why) => Some(format!("microforge: $MF_OUT: kept nothing: {why}")),
        }
    }
}

/// Copy a job's output directory `src` to `dest` (mf-pvx.1): regular files and directories
/// only, never through a link; a symlink, a file with other hard links or anything else is
/// refused and named. Over OUT_MAX_FILES files or OUT_MAX_BYTES bytes, nothing is copied.
pub fn collect_out(src: &Path, dest: &Path) -> Result<OutKept> {
    use std::os::unix::fs::MetadataExt;
    let mut files: Vec<(PathBuf, u64)> = vec![];
    let mut dirs: Vec<PathBuf> = vec![];
    let mut refused = vec![];
    let mut bytes = 0u64;
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(src.join(&rel)) else { continue };
        for e in rd.flatten() {
            let r = rel.join(e.file_name());
            let m = std::fs::symlink_metadata(e.path())?;
            let ft = m.file_type();
            if ft.is_dir() {
                dirs.push(r.clone());
                stack.push(r);
            } else if ft.is_file() && m.nlink() == 1 {
                bytes += m.len();
                files.push((r, m.len()));
            } else {
                refused.push(r.display().to_string());
            }
            if files.len() > OUT_MAX_FILES {
                return Ok(OutKept::Dropped(format!("more than {OUT_MAX_FILES} files")));
            }
            if bytes > OUT_MAX_BYTES {
                return Ok(OutKept::Dropped(format!("more than {} MiB", OUT_MAX_BYTES >> 20)));
            }
        }
    }
    if files.is_empty() && refused.is_empty() {
        return Ok(OutKept::Empty);
    }
    refused.sort();
    std::fs::create_dir_all(dest)?;
    dirs.sort();
    for d in &dirs {
        std::fs::create_dir_all(dest.join(d))?;
    }
    for (r, _) in &files {
        // Opened without following a link the job might have swapped in since the walk.
        let mut from = std::fs::OpenOptions::new().read(true).custom_flags(O_NOFOLLOW).open(src.join(r)).with_context(|| format!("$MF_OUT/{}", r.display()))?;
        let mut to = std::fs::File::create(dest.join(r))?;
        std::io::copy(&mut std::io::Read::take(&mut from, OUT_MAX_BYTES), &mut to)?;
    }
    Ok(OutKept::Kept { files: files.len(), bytes, refused })
}

/// O_NOFOLLOW on Linux (x86_64 and aarch64 differ; mf builds for x86_64).
#[cfg(target_arch = "x86_64")]
const O_NOFOLLOW: i32 = 0o400000;
#[cfg(not(target_arch = "x86_64"))]
const O_NOFOLLOW: i32 = 0o100000;

/// Unpack a spawned box's $MF_OUT tarball into `dest` (mf-pvx.1). The listing is checked first:
/// only regular files and directories, with relative names and no `..`; anything else refuses
/// the whole of it, so nothing is unpacked through a link the archive made.
pub fn unpack_out(tarball: &Path, staging: &Path, dest: &Path) -> Result<OutKept> {
    let listing = Command::new("tar").arg("-tvf").arg(tarball).output().context("listing $MF_OUT's tarball")?;
    if !listing.status.success() {
        return Ok(OutKept::Dropped(format!("its tarball doesn't read: {}", String::from_utf8_lossy(&listing.stderr).trim())));
    }
    let names = Command::new("tar").arg("-tf").arg(tarball).output().context("listing $MF_OUT's tarball")?;
    for (long, name) in String::from_utf8_lossy(&listing.stdout).lines().zip(String::from_utf8_lossy(&names.stdout).lines()) {
        let kind = long.chars().next().unwrap_or('?');
        let bad_name = name.starts_with('/') || name.split('/').any(|p| p == "..");
        if !matches!(kind, '-' | 'd') || bad_name {
            return Ok(OutKept::Dropped(format!("{name}: only plain files and directories, by relative names, are copied out (symlinks and hard links are refused)")));
        }
    }
    std::fs::create_dir_all(staging)?;
    let out = Command::new("tar").arg("-xf").arg(tarball).arg("-C").arg(staging).args(["--no-same-owner", "--no-same-permissions"]).output().context("unpacking $MF_OUT")?;
    if !out.status.success() {
        return Ok(OutKept::Dropped(format!("unpacking it failed: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    collect_out(staging, dest)
}

/// The most of a job's `$MF_OUT/summary.md` mf keeps (mf-pvx.3).
pub const SUMMARY_MAX: usize = 64 << 10;

/// A job's own summary, if it left one: cut to SUMMARY_MAX (with a note saying so) in place,
/// and its one-line form for `mf status` and the queue.
pub fn job_summary(log_path: &Path) -> Option<String> {
    let p = out_dir(log_path).join("summary.md");
    let text = std::fs::read(&p).ok()?;
    let mut text = String::from_utf8_lossy(&text).into_owned();
    if text.len() > SUMMARY_MAX {
        let mut cut = SUMMARY_MAX;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str(&format!("\n\n*(cut by microforge: the summary is over {} KiB)*\n", SUMMARY_MAX >> 10));
        std::fs::write(&p, &text).ok()?;
    }
    one_line(&text)
}

/// A summary's first heading, or else its first line with text, as plain text of at most 200
/// characters: Markdown's marks dropped, so `## **3** tests failed` reads `3 tests failed`.
pub fn one_line(md: &str) -> Option<String> {
    let lines: Vec<&str> = md.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("```") && !l.starts_with("<!--")).collect();
    let pick = lines.iter().find(|l| l.starts_with('#')).or(lines.first())?;
    let mut s = pick.trim_start_matches('#').trim().to_string();
    // Links keep their text; images, emphasis, code marks and HTML-ish brackets go.
    let mut out = String::new();
    let mut chars = s.drain(..).peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' | '_' | '`' | '>' | '\\' => {}
            // An HTML tag goes whole.
            '<' => {
                for c in chars.by_ref() {
                    if c == '>' {
                        break;
                    }
                }
            }
            '!' if chars.peek() == Some(&'[') => {}
            '[' => {}
            ']' if chars.peek() == Some(&'(') => {
                for c in chars.by_ref() {
                    if c == ')' {
                        break;
                    }
                }
            }
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    let out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if out.is_empty() {
        return None;
    }
    Some(match out.char_indices().nth(200) {
        Some((i, _)) => format!("{}…", &out[..i]),
        None => out,
    })
}

/// Each planned step's outcome, from the markers the job's script wrote to its log (mf-pvx.4):
/// a step that ended says its exit; one that started and never ended failed (killed, timed
/// out); one that never started was skipped. The markers come from the job's own output, so
/// they inform; the job's status still comes from its exit.
pub fn step_results(log_path: &Path, job: &PlannedJob) -> Vec<crate::base::StepResult> {
    let log = std::fs::read_to_string(log_path).unwrap_or_default();
    let mut started = vec![false; job.steps.len()];
    let mut ended: Vec<Option<(i32, u64)>> = vec![None; job.steps.len()];
    for line in log.lines() {
        let Some(rest) = line.strip_prefix("::: step ") else { continue };
        let Some((n, tail)) = rest.split_once(": ") else { continue };
        let Some(i) = n.parse::<usize>().ok().and_then(|n| n.checked_sub(1)).filter(|i| *i < job.steps.len()) else { continue };
        let end = tail.strip_prefix("exit ").and_then(|t| t.split_once(" after ")).and_then(|(c, d)| Some((c.parse().ok()?, d.strip_suffix('s')?.parse().ok()?)));
        match end {
            Some(e) => ended[i] = Some(e),
            None => started[i] = true,
        }
    }
    job.steps
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let (status, duration_s) = match (ended[i], started[i]) {
                (Some((0, d)), _) => ("pass", Some(d)),
                (Some((_, d)), _) => ("fail", Some(d)),
                (None, true) => ("fail", None),
                (None, false) => ("skipped", None),
            };
            crate::base::StepResult { name: s.name.clone(), status: status.into(), duration_s }
        })
        .collect()
}

/// The longest a runner's job may wait for a runner to take it, and how long a runner may go
/// without a heartbeat before mf takes it for gone (mf-chb.9).
const REMOTE_QUEUE_MAX: Duration = Duration::from_secs(6 * 3600);
const REMOTE_QUIET_MAX: i64 = 120;

/// A job for an outside runner (`mf runner`, mf-chb.9): queued in mf.db for a runner of its
/// profile, which streams its log here, sends its $MF_OUT and reports its exit. mf ends it itself
/// if no runner takes it in REMOTE_QUEUE_MAX, its runner goes quiet, or it runs past its time.
fn execute_remote(ctx: &JobCtx, job: &PlannedJob, log_path: &Path, profile_name: &str, profile: &Profile, timeout: Duration) -> Result<Outcome> {
    if job.publish.is_some() && ctx.may_publish {
        bail!("publish: a runner's job can't publish (yet): its files would come from outside mf's sandbox");
    }
    let mut env = profile.env.clone();
    env.insert("MF_SHA".into(), ctx.sha.into());
    env.insert("MF_REF".into(), ctx.git_ref.into());
    env.insert("MF_JOB".into(), job.id.clone());
    if let Some(m) = ctx.main {
        env.insert("MF_BASE".into(), m.into());
    }
    let mut text = String::new();
    if let Some(n) = &job.notice {
        text.push_str(n);
        text.push('\n');
    }
    text.push_str(&format!("microforge: waiting for a runner of profile {profile_name}\n"));
    crate::ci_worker::write_log(log_path, &text)?;
    let c = crate::store::open(&ctx.forge.root.dir)?;
    let id = crate::store::remote_add(
        &c,
        &crate::store::RemoteJob {
            id: 0,
            profile: profile_name.into(),
            repo: ctx.repo_name.into(),
            sha: ctx.sha.into(),
            git_ref: ctx.git_ref.into(),
            job: job.id.clone(),
            run: ctx.run as i64,
            script: workflow::script(job),
            env: serde_json::to_string(&env)?,
            timeout_s: timeout.as_secs() as i64,
            log: log_path.display().to_string(),
            state: "queued".into(),
            claimed_by: None,
            claimed_at: None,
            beat: None,
            exit_code: None,
            timed_out: None,
            why: None,
            created: chrono::Utc::now().timestamp(),
        },
    )?;
    // A job that doesn't gate waits behind the gating ones on its runner (Wicket, 2026-12-04).
    if job.continue_on_error || ctx.scheduled {
        crate::store::remote_set_low(&c, id)?;
    }
    // On main, only the newest commit's runner job need run (Alex/Wicket, 2026-12-03): it holds
    // every commit before it. Older ones still waiting for a runner are skipped.
    if ctx.git_ref == MAIN
        && let Some(me) = crate::store::remote_get(&c, id)?
    {
        let why = format!("{SUPERSEDED}: {} runs it", &ctx.sha[..12]);
        if let Ok(n) = crate::store::remote_supersede(&c, &me, id, &why)
            && n > 0
        {
            eprintln!("mf ci: {}@{}: {} runner job(s) {} of older main commits skipped", ctx.repo_name, &ctx.sha[..12], n, job.id);
        }
    }
    await_remote(&c, id, profile_name, timeout, 0)
}

/// A run's verdict from its jobs (mf-3mx). A continue-on-error job (mf-pvx.9) keeps its own result
/// but decides nothing; a job pending on the newer main run that took it over keeps the run
/// pending, unless another job failed or errored.
fn verdict(note: &CiNote, allowed: &[String]) -> (&'static str, String) {
    let counted: Vec<&JobResult> = note.jobs.iter().filter(|j| !allowed.contains(&j.job)).collect();
    let let_through: Vec<&str> = note.jobs.iter().filter(|j| allowed.contains(&j.job) && j.status != "pass").map(|j| j.job.as_str()).collect();
    let count = |s: &str| counted.iter().filter(|j| j.status == s).count();
    let failed: Vec<&str> = counted.iter().filter(|j| j.status != "pass" && j.status != "pending").map(|j| j.job.as_str()).collect();
    let pending: Vec<&str> = counted.iter().filter(|j| j.status == "pending").map(|j| j.job.as_str()).collect();
    let warned = counted.iter().filter(|j| j.status == "pass" && !j.warnings.is_empty()).count();
    let warning_count: usize = counted.iter().filter(|j| j.status == "pass").map(|j| j.warnings.len()).sum();
    let (status, mut summary) = if count("error") > 0 {
        ("error", format!("{} of {} jobs errored", count("error"), counted.len()))
    } else if !failed.is_empty() {
        ("fail", format!("not passed: {}", failed.join(", ")))
    } else if !pending.is_empty() {
        ("pending", format!("waiting for the newer main run that runs {} for it", pending.join(", ")))
    } else if warning_count > 0 {
        ("pass", format!("{} job(s) passed with warnings ({}: {} flaky test(s) passed only on retry)", counted.len(), warned, warning_count))
    } else {
        ("pass", format!("{} job(s) passed", counted.len()))
    };
    if !let_through.is_empty() {
        summary.push_str(&format!("; not passed but continue-on-error: {}", let_through.join(", ")));
    }
    (status, summary)
}

/// The commit's continue-on-error jobs on `git_ref`, as its workflows plan them.
fn continue_on_error_jobs(repo: &Path, sha: &str, git_ref: &str) -> Vec<String> {
    workflow_files(repo, sha)
        .and_then(|f| workflow::plan(&f, git_ref.trim_start_matches("refs/heads/")))
        .map(|p| p.into_iter().filter(|j| j.continue_on_error).map(|j| j.id).collect())
        .unwrap_or_default()
}

/// The short sha of the commit whose run took a runner job over: its `why` ends ": <sha12> runs it".
fn superseder(why: &str) -> Option<&str> {
    let rest = why.strip_prefix(SUPERSEDED)?.strip_prefix(": ")?;
    let (by, tail) = rest.split_once(' ')?;
    (tail == "runs it" && by.len() >= 7 && by.bytes().all(|b| b.is_ascii_hexdigit())).then_some(by)
}

/// Each job of `note` pending on the newer main run that took it over (mf-3mx, Alex 2026-12-03)
/// takes that run's outcome, once it has one: passed, failed, or errored.
fn settle_pending(forge: &Forge, repo_name: &str, repo: &Path, note: &mut CiNote) -> Result<()> {
    if !note.jobs.iter().any(|j| j.status == "pending") {
        return Ok(());
    }
    let c = crate::store::open(&forge.root.dir)?;
    for j in note.jobs.iter_mut().filter(|j| j.status == "pending") {
        let Some(r) = crate::store::remote_for(&c, repo_name, &note.sha, note.run as i64, &j.job)? else { continue };
        let Some(by) = r.why.as_deref().and_then(superseder) else { continue };
        let Some(by_sha) = git::resolve(repo, by)? else { continue };
        let Some(by_note) = forge.ci_note(repo, &by_sha).map_err(|e| anyhow::anyhow!("{e:?}"))? else { continue };
        if matches!(by_note.status.as_str(), "queued" | "running" | "pending") {
            continue;
        }
        j.status = match by_note.status.as_str() {
            "pass" => "pass",
            "fail" => "fail",
            _ => "error",
        }
        .into();
        if by_note.status == "pass"
            && let Some(src) = by_note.jobs.iter().find(|x| x.job == j.job)
        {
            j.warnings = src.warnings.clone();
        }
        j.summary = Some(format!("{SUPERSEDED}: {by} ran it, and its run {} ended {}", by_note.run, by_note.status));
    }
    Ok(())
}

/// A run's verdict is in (mf-3mx): its held signed files are published (passed) or dropped, and an
/// older main run pending on this one takes its outcome, and so on down.
fn concluded(forge: &Forge, repo_name: &str, repo: &Path, note: &CiNote) {
    if matches!(note.status.as_str(), "queued" | "running" | "pending") {
        return;
    }
    if note.git_ref != MAIN {
        // The branch's owner hears its CI result once per current head (mf-wbi.3), and a green
        // head with no verdict becomes a review request itself when the repo has reviewers.
        crate::wake::ci_finished(&forge.root, repo_name, &note.git_ref, note);
        if note.status == "pass"
            && let Err(e) = forge.auto_request_review(repo_name, &note.git_ref, &note.sha)
        {
            eprintln!("mf ci: {repo_name}@{}: requesting review for its green head: {e:#}", &note.sha[..12.min(note.sha.len())]);
        }
    }
    release_held(forge, repo_name, repo, note);
    let Ok(c) = crate::store::open(&forge.root.dir) else { return };
    let Ok(rows) = crate::store::remote_superseded_by(&c, repo_name, &note.sha[..12.min(note.sha.len())]) else { return };
    for r in rows {
        let Ok(Some(mut dep)) = forge.ci_note(repo, &r.sha) else { continue };
        if dep.status != "pending" || dep.run as i64 != r.run {
            continue;
        }
        if let Err(e) = settle_pending(forge, repo_name, repo, &mut dep) {
            eprintln!("mf ci: {repo_name}@{}: settling its pending jobs: {e:#}", &r.sha[..12]);
            continue;
        }
        let (status, summary) = verdict(&dep, &continue_on_error_jobs(repo, &r.sha, &dep.git_ref));
        dep.status = status.into();
        dep.summary = Some(summary);
        if let Err(e) = crate::ci_worker::InProcess::new(forge).post_result(repo_name, &dep) {
            eprintln!("mf ci: {repo_name}@{}: {e:?}", &r.sha[..12]);
            continue;
        }
        eprintln!("mf ci: {repo_name}@{}: run {} took {}'s outcome: {status}", &r.sha[..12], dep.run, &note.sha[..12]);
        concluded(forge, repo_name, repo, &dep);
    }
}

/// Scheduled workflows (`on: schedule`, Wicket 2026-12-04: the full suite nightly): every ten
/// seconds each repo's main's crons are read, and one that matches this minute (UTC) queues one
/// run of its workflows on main's head, once per minute however often it is looked at.
pub fn spawn_scheduler(forge: Arc<Forge>) {
    std::thread::spawn(move || loop {
        if let Err(e) = fire_schedules(&forge, chrono::Utc::now()) {
            eprintln!("mf ci: schedules: {e:#}");
        }
        // A red main's follow-up, an hour on, when no one has claimed it (Alex, 2026-12-06).
        crate::wake::main_followups(&forge.root);
        // A canary on each node CI is avoiding, every ten minutes (mf-30k): one that passes there
        // takes the node back into CI, and no one has to put it back by hand. Its own thread: a
        // canary box can take a minute, and the schedules this loop fires must not wait for it.
        // Runs nobody needs any more (mf-b5a).
        crate::serve_lock::as_leader(|| {
            cancel_unneeded(&forge);
        });
        match crate::ci_nodes::due(&forge.root.dir, chrono::Utc::now().timestamp()) {
            Ok(true) => {
                let forge = forge.clone();
                std::thread::spawn(move || {
                    if let Err(e) = crate::ci_nodes::canary_suspects(&forge) {
                        eprintln!("mf ci: canaries: {e:#}");
                    }
                });
            }
            Ok(false) => {}
            Err(e) => eprintln!("mf ci: canaries: {e:#}"),
        }
        std::thread::sleep(Duration::from_secs(10));
    });
}

/// Queues the runs the schedules on each repo's main name for `t`'s minute (see `spawn_scheduler`):
/// how many it queued.
pub fn fire_schedules(forge: &Forge, t: chrono::DateTime<chrono::Utc>) -> Result<usize> {
    let minute = t.format("%Y-%m-%dT%H:%MZ").to_string();
    let c = crate::store::open(&forge.root.dir)?;
    let mut queued = 0;
    for name in forge.repo_list().map_err(|e| anyhow::anyhow!("{e:?}"))? {
        let Ok(repo) = forge.repo(&name) else { continue };
        let Some(main) = git::resolve(&repo, MAIN)? else { continue };
        let Ok(files) = workflow_files(&repo, &main) else { continue };
        let mut fired: Vec<String> = vec![];
        for (stem, cron) in workflow::schedules(&files) {
            if !fired.contains(&stem) && workflow::cron_matches(&cron, t).unwrap_or(false) && crate::store::schedule_fire(&c, &name, &stem, &minute)? {
                fired.push(stem);
            }
        }
        if fired.is_empty() {
            continue;
        }
        eprintln!("mf ci: {name}@{}: scheduled {} for {minute}", &main[..12], fired.join(", "));
        let job = Job { repo: name, git_ref: MAIN.into(), sha: main, pushed_by: "schedule".into(), on_behalf_of: None, scheduled: fired };
        crate::ci_worker::enqueue(forge, &job)?;
        queued += 1;
    }
    Ok(queued)
}

/// mf's wicket gateway (`[ci.spawn] gateway`), when it runs as a wicket program.
pub fn gateway(root: &crate::config::Root) -> Option<String> {
    match Settings::load(root).ok()?.sandbox {
        Sandbox::Spawn(r) => Some(r.gateway),
        _ => None,
    }
}

/// Why a runner job of an older main commit didn't run: a newer one's runs it.
pub const SUPERSEDED: &str = "skipped: superseded by a newer main commit";

/// Waits for runner job `id` to end (mf-chb.9): its outcome; or mf ends it when no runner takes
/// it, its runner goes quiet, or it runs past its time. A runner's last beat counts as no
/// earlier than `quiet_from` (a time): a run adopted after a restart (mf-7b2.24) gives its runner
/// time to beat again.
fn await_remote(c: &rusqlite::Connection, id: i64, profile_name: &str, timeout: Duration, quiet_from: i64) -> Result<Outcome> {
    let t0 = Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(if cfg!(test) { 0 } else { 2 }).max(Duration::from_millis(200)));
        let j = crate::store::remote_get(c, id)?.context("its runner job vanished from mf.db")?;
        if j.state == "claimed" {
            box_started_now();
        }
        let now = chrono::Utc::now().timestamp();
        match j.state.as_str() {
            "done" => {
                if let Some(why) = j.why {
                    bail!("{why}");
                }
                return Ok(match j.timed_out {
                    Some(true) => Outcome::TimedOut,
                    _ => Outcome::Exited(j.exit_code.unwrap_or(-1) as i32),
                });
            }
            "queued" if t0.elapsed() > REMOTE_QUEUE_MAX => {
                let why = format!("no runner of profile {profile_name} took it in {}h", REMOTE_QUEUE_MAX.as_secs() / 3600);
                crate::store::remote_end(c, id, &why)?;
                bail!("{why}");
            }
            "claimed" => {
                if now - j.beat.unwrap_or(now).max(quiet_from) > REMOTE_QUIET_MAX {
                    let why = format!("its runner ({}) stopped answering", j.claimed_by.unwrap_or_default());
                    crate::store::remote_end(c, id, &why)?;
                    bail!("{why}");
                }
                if now - j.claimed_at.unwrap_or(now) > timeout.as_secs() as i64 + REMOTE_QUIET_MAX {
                    crate::store::remote_end(c, id, "ran past its time")?;
                    return Ok(Outcome::TimedOut);
                }
            }
            _ => {}
        }
    }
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
fn only_narrows(now: &PlannedJob, was: &PlannedJob) -> bool {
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
    let base = git::resolve(repo, &base_ref(sha)).ok().flatten();
    let root = Command::new("git").arg("--git-dir").arg(repo).args(["rev-parse", "--verify", "-q", &format!("{sha}^")]).output().map(|o| !o.status.success()).unwrap_or(false);
    let before: Option<Vec<PlannedJob>> = base.as_ref().and_then(|b| workflow_files(repo, b).ok()).and_then(|f| workflow::plan(&f, "main").ok());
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

/// Where CI's annotations live (mf-pvx.2): one note per commit, `{ "<wf>/<job>": { run, annotations } }`.
/// Per job: annotations kept, and the longest a title and a message may be.
pub const ANNOTATIONS_MAX: usize = 200;
const TITLE_MAX: usize = 200;
const MESSAGE_MAX: usize = 8 << 10;

/// The annotations a job left in `$MF_OUT/annotations.jsonl`, checked, and what was wrong with
/// the rest (for its log). One JSON object per line: `level` (error, warning or notice),
/// `message` (Markdown), and optionally `gate`, `file`, `line` and `title` (plain text).
#[cfg(test)]
pub fn job_annotations(log_path: &Path) -> (Vec<serde_json::Value>, Vec<String>) {
    let (kept, _, wrong) = job_annotations_with_warnings(log_path);
    (kept, wrong)
}

/// As `job_annotations`, also returning the tests that passed only on a retry (mf-wqy.1): they
/// are warnings on a passing job, not failure annotations.
pub fn job_annotations_with_warnings(log_path: &Path) -> (Vec<serde_json::Value>, Vec<JobWarning>, Vec<String>) {
    let mut kept = vec![];
    let mut wrong = vec![];
    if let Ok(text) = std::fs::read_to_string(out_dir(log_path).join("annotations.jsonl")) {
        for (i, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
            let n = i + 1;
            if kept.len() == ANNOTATIONS_MAX {
                wrong.push(format!("more than {ANNOTATIONS_MAX}: the rest from line {n} are dropped"));
                break;
            }
            match check_annotation(line) {
                Ok(a) => kept.push(a),
                Err(e) => wrong.push(format!("line {n}: {e}")),
            }
        }
    }
    // A job's JUnit report becomes annotations itself (mf-i1t), so no per-repo script has to;
    // its tests passed only on retry become warnings (mf-wqy.1).
    let (junit, warnings, mut junit_wrong) = junit_annotations_and_warnings(log_path);
    wrong.append(&mut junit_wrong);
    for a in junit {
        if kept.len() == ANNOTATIONS_MAX {
            wrong.push(format!("more than {ANNOTATIONS_MAX}: the rest from junit.xml are dropped"));
            break;
        }
        kept.push(a);
    }
    (kept, warnings, wrong)
}

/// A job's JUnit report(s), as failure annotations (mf-i1t): each failed test says its name, the
/// file and line the report has, and the first lines of why. Reads `$MF_OUT/junit.xml` and any
/// `junit.xml` under `$MF_OUT` (nextest, cargo2junit, any JUnit writer), and names what it can't.
#[cfg(test)]
fn junit_annotations(log_path: &Path) -> (Vec<serde_json::Value>, Vec<String>) {
    let (kept, _, wrong) = junit_annotations_and_warnings(log_path);
    (kept, wrong)
}

fn junit_annotations_and_warnings(log_path: &Path) -> (Vec<serde_json::Value>, Vec<JobWarning>, Vec<String>) {
    let mut kept = vec![];
    let mut warnings = vec![];
    let mut wrong = vec![];
    let mut files = vec![];
    junit_files(&out_dir(log_path), 0, &mut files);
    for path in files.into_iter().take(8) {
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                wrong.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        match junit_report(&text) {
            Ok((mut a, mut w)) => {
                kept.append(&mut a);
                warnings.append(&mut w);
            }
            Err(e) => wrong.push(format!("{}: {e}", path.display())),
        }
    }
    (kept, warnings, wrong)
}

fn junit_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 3 || out.len() >= 8 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            junit_files(&p, depth + 1, out);
        } else if p.file_name().and_then(|n| n.to_str()) == Some("junit.xml") {
            out.push(p);
        }
    }
}

/// One JUnit document's failed testcases as annotations and its passed-on-retry testcases as
/// warnings (mf-wqy.1). A tiny XML reader: testcase/failure/flakyFailure tags, attributes, and
/// the text between them (reports are machine-written, not arbitrary HTML).
fn junit_report(text: &str) -> std::result::Result<(Vec<serde_json::Value>, Vec<JobWarning>), String> {
    let mut out = vec![];
    let mut warnings = vec![];
    let mut at = 0;
    while let Some(open) = text[at..].find("<testcase") {
        let start = at + open;
        let Some(gt) = text[start..].find('>').map(|n| start + n) else { break };
        let tag = &text[start..=gt];
        let attrs = xml_attrs(tag);
        if tag.ends_with("/>") {
            at = gt + 1;
            continue;
        }
        let Some(close) = text[gt..].find("</testcase>").map(|n| gt + n) else { break };
        let body = &text[gt + 1..close];
        {
            if let Some((tag_start, kind)) = ["failure", "error"].iter().filter_map(|k| {
                body.find(&format!("<{k}")).map(|n| (n, *k))
            }).min_by_key(|(n, _)| *n) {
                let fstart = gt + 1 + tag_start;
                let fgt = text[fstart..].find('>').map(|n| fstart + n).unwrap_or(text.len() - 1);
                let ftag = &text[fstart..=fgt];
                let fattrs = xml_attrs(ftag);
                let fbody = if ftag.ends_with("/>") { "" } else {
                    text[fgt + 1..].find(&format!("</{kind}>")).map(|n| &text[fgt + 1..fgt + 1 + n]).unwrap_or("")
                };
                let cleaned = xml_text(fbody);
                let name = attrs.get("name").cloned().unwrap_or_else(|| "a test".into());
                let mut file = attrs.get("file").cloned().filter(|f| !f.starts_with('/') && !f.split('/').any(|p| p == ".."));
                let mut line = attrs.get("line").and_then(|l| l.parse::<u64>().ok()).filter(|n| *n >= 1);
                if (file.is_none() || line.is_none())
                    && let Some((f, l)) = file_line(&cleaned)
                {
                    file.get_or_insert(f);
                    line.get_or_insert(l);
                }
                let first = cleaned.lines().map(str::trim).filter(|l| !l.is_empty()).take(5).collect::<Vec<_>>().join("\n");
                let why = if first.is_empty() { fattrs.get("message").cloned().unwrap_or_else(|| format!("the test {kind}")) } else { first };
                let place = match (&file, line) {
                    (Some(f), Some(l)) => format!(" at {f}:{l}"),
                    (Some(f), None) => format!(" at {f}"),
                    _ => String::new(),
                };
                let mut a = serde_json::json!({
                    "level": "error",
                    "gate": "tests",
                    "title": format!("test {name} failed"),
                    "message": format!("test {name} failed{place}: {}", why.chars().take(1000).collect::<String>()),
                });
                if let Some(f) = file { a["file"] = serde_json::json!(f); }
                if let Some(l) = line { a["line"] = serde_json::json!(l); }
                out.push(a);
            } else {
                // Nextest writes a <flakyFailure> for each failed attempt of a test that later
                // passed; a testcase with that and no failure/error is a warning, not a failure.
                let retries = body.matches("<flakyFailure").count();
                if retries > 0 {
                    let cleaned = xml_text(body);
                    let test = attrs.get("name").cloned().unwrap_or_else(|| "a test".into());
                    let mut file = attrs.get("file").cloned().filter(|f| !f.starts_with('/') && !f.split('/').any(|p| p == ".."));
                    let mut line = attrs.get("line").and_then(|l| l.parse::<u64>().ok()).filter(|n| *n >= 1);
                    if (file.is_none() || line.is_none())
                        && let Some((f, l)) = file_line(&cleaned)
                    {
                        file.get_or_insert(f);
                        line.get_or_insert(l);
                    }
                    warnings.push(JobWarning { kind: "flaky".into(), test, file, line, retries: retries as u64, count: None });
                }
            }
        }
        at = close + "</testcase>".len();
    }
    Ok((out, warnings))
}

fn xml_attrs(tag: &str) -> std::collections::HashMap<String, String> {
    let mut m = std::collections::HashMap::new();
    let b = tag.as_bytes();
    let mut i = tag.find(char::is_whitespace).unwrap_or(tag.len());
    while i < b.len() {
        while i < b.len() && (b[i] as char).is_whitespace() { i += 1; }
        let ks = i;
        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'-' || b[i] == b':') { i += 1; }
        if i == ks { i += 1; continue; }
        let key = tag[ks..i].to_string();
        while i < b.len() && (b[i] as char).is_whitespace() { i += 1; }
        if i >= b.len() || b[i] != b'=' { continue; }
        i += 1;
        while i < b.len() && (b[i] as char).is_whitespace() { i += 1; }
        if i >= b.len() || (b[i] != b'"' && b[i] != b'\'') { continue; }
        let quote = b[i]; i += 1;
        let vs = i;
        while i < b.len() && b[i] != quote { i += 1; }
        m.insert(key, xml_unescape(&tag[vs..i]));
        i += 1;
    }
    m
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// The text of an XML fragment with its tags removed, for a failure's first lines.
fn xml_text(s: &str) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < s.len() {
        if s[i..].starts_with('<')
            && let Some(n) = s[i..].find('>')
        {
            i += n + 1;
            continue;
        }
        let next = s[i..].find('<').map(|n| i + n).unwrap_or(s.len());
        out.push_str(&s[i..next]);
        i = next;
    }
    xml_unescape(&out)
}

/// `file.rs:42` in a failure's text, when the report has no file attributes.
fn file_line(text: &str) -> Option<(String, u64)> {
    for word in text.split(|c: char| c.is_whitespace() || "()[]{}\"',;`".contains(c)) {
        for (i, _) in word.match_indices(':') {
            let f = &word[..i];
            let digits: String = word[i + 1..].chars().take_while(char::is_ascii_digit).collect();
            let Ok(n) = digits.parse::<u64>() else { continue };
            let f = f.trim_start_matches("./");
            if n >= 1 && f.contains('.') && !f.starts_with('/') && !f.split('/').any(|p| p == "..") {
                return Some((f.to_string(), n));
            }
        }
    }
    None
}

fn check_annotation(line: &str) -> std::result::Result<serde_json::Value, String> {
    let v: serde_json::Value = serde_json::from_str(line).map_err(|e| format!("not JSON ({e})"))?;
    let o = v.as_object().ok_or("not a JSON object")?;
    let s = |k: &str| -> std::result::Result<Option<String>, String> {
        match o.get(k) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(format!("{k} must be a string")),
        }
    };
    let level = s("level")?.ok_or("no level")?;
    if !["error", "warning", "notice"].contains(&level.as_str()) {
        return Err(format!("level {level:?}: error, warning or notice"));
    }
    let message = s("message")?.ok_or("no message")?;
    if message.len() > MESSAGE_MAX {
        return Err(format!("message over {} KiB", MESSAGE_MAX >> 10));
    }
    let title = s("title")?;
    if let Some(t) = &title
        && (t.chars().count() > TITLE_MAX || t.chars().any(char::is_control))
    {
        return Err(format!("title: one line of at most {TITLE_MAX} characters"));
    }
    let gate = s("gate")?;
    if gate.as_ref().is_some_and(|g| g.len() > 64 || !g.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))) {
        return Err("gate: at most 64 letters, digits, '-', '_', '.' or '/'".into());
    }
    let file = s("file")?;
    if let Some(f) = &file
        && (f.len() > 1024 || f.starts_with('/') || f.split('/').any(|p| p == "..") || f.chars().any(char::is_control))
    {
        return Err("file: a path in the checkout".into());
    }
    let line_no = match o.get("line") {
        None | Some(serde_json::Value::Null) => None,
        Some(l) => Some(l.as_u64().filter(|n| *n >= 1).ok_or("line: a number from 1")?),
    };
    let mut out = serde_json::json!({ "level": level, "message": message });
    for (k, v) in [("gate", gate), ("file", file), ("title", title)] {
        if let Some(v) = v {
            out[k] = serde_json::json!(v);
        }
    }
    if let Some(l) = line_no {
        out["line"] = serde_json::json!(l);
    }
    Ok(out)
}

/// Where a job's $MF_OUT is kept: beside its log, `<run>-<job>.out/`.
pub fn out_dir(log_path: &Path) -> PathBuf {
    log_path.with_extension("out")
}

/// Say in the job's log what came of its $MF_OUT.
pub(crate) fn log_out(log_path: &Path, kept: Result<OutKept>) {
    let line = match kept {
        Ok(k) => k.say(),
        Err(e) => Some(format!("microforge: $MF_OUT: kept nothing: {e:#}")),
    };
    if let Some(l) = line {
        let _ = crate::ci_worker::append_log(log_path, format!("\n{l}\n").as_bytes());
    }
}

/// A spawned box's script, with $MF_OUT (mf-pvx.1): an empty directory for the job, sent to mf's
/// feed after the job, whatever its status.
fn with_out_upload(prelude: &str, dir: &str) -> String {
    let setup = format!("mkdir -p {dir}/out && export MF_OUT={dir}/out\n");
    let send = format!(
        r#"if [ -n "$(ls -A {dir}/out 2>/dev/null)" ]; then
  sent=
  tar -C {dir}/out -cf {dir}/.mf-out.tar . && for i in 1 2 3 4 5; do
    curl -sSf --noproxy '*' -H 'Expect:' -T {dir}/.mf-out.tar "$MF_FEED/out" && {{ sent=1; break; }}
    sleep 2; MF_FEED=$(bash {dir}/.mf-feed 2>/dev/null || echo "$MF_FEED")
  done
  [ -n "$sent" ] || echo "microforge: sending \$MF_OUT to mf failed" >&2
fi
"#
    );
    let exec = format!("exec bash {dir}/job.sh\n");
    let run = format!("bash {dir}/job.sh\ncode=$?\n");
    let exit = "exit \"$code\"\n";
    if let Some(head) = prelude.strip_suffix(&exec) {
        return format!("{head}{setup}{run}{send}{exit}");
    }
    // The publishing form: the job's run, then what it publishes, then its exit.
    match (prelude.split_once(&run), prelude.strip_suffix(exit)) {
        (Some((head, _)), Some(body)) => {
            let rest = &body[head.len() + run.len()..];
            format!("{head}{setup}{run}{rest}{send}{exit}")
        }
        _ => prelude.to_string(),
    }
}

/// Publishes a passed job's files on main (mf-22u): each as a file of `version` of the package,
/// and a `<file>.sig` for each `sign` names, signed with [release]'s key, the signatures last.
/// A publishing job's files are held in MF_ROOT/publish-held/<repo>/<sha>/<job>/ until the run's
/// gating jobs pass (mf-3mx, Alex 2026-12-03; mf-1l4): a signed build has passed everything,
/// e2e included, and an unsigned one goes live when the gate passes too. The run's end publishes
/// them or drops them. An unsigned publish that another planned job needs publishes at once, as
/// before, so that job can fetch it (mf's own deploy installs mf-main from the run that builds it).
fn publish_or_hold(ctx: &JobCtx, job: &PlannedJob, p: &workflow::Publish, dir: &Path, log_path: &Path) -> Result<()> {
    let worker = crate::ci_worker::InProcess::new(ctx.forge);
    let req = crate::ci_worker::PublishRequest { repo: ctx.repo_name, repo_path: ctx.repo, run: ctx.run, attempt: ctx.attempt, sha: ctx.sha, git_ref: ctx.git_ref, job_id: &job.id, publish: p, dir, log_path };
    if !ctx.hold_publish && p.sign.is_empty() {
        return worker.publish_files(&req);
    }
    let held = held_dir(ctx.forge, ctx.repo_name, ctx.sha).join(job.id.replace('/', "__"));
    let _ = std::fs::remove_dir_all(&held);
    let files = held.join("files");
    for (rel, path) in publish_matches(dir, &p.files)? {
        let to = files.join(&rel);
        std::fs::create_dir_all(to.parent().context("a held file's directory")?)?;
        std::fs::copy(&path, &to).with_context(|| format!("holding {rel}"))?;
    }
    let meta = serde_json::json!({ "job": job.id, "run": ctx.run, "attempt": ctx.attempt, "log": log_path, "publish": p });
    std::fs::write(held.join("publish.json"), serde_json::to_vec_pretty(&meta)?)?;
    let why = match p.sign.is_empty() {
        true => "so it waits for the run's gating jobs to pass (mf-1l4)",
        false => "is signed, so it waits for the run's gating jobs to pass (mf-3mx)",
    };
    let _ = worker.append_log(log_path, format!("microforge: publish: {} {why}\n", p.package).as_bytes());
    Ok(())
}

/// Where a commit's held publishing files wait for its run's gating jobs (mf-3mx, mf-1l4).
fn held_dir(forge: &Forge, repo_name: &str, sha: &str) -> PathBuf {
    forge.root.dir.join("publish-held").join(repo_name).join(sha)
}

/// A run's verdict is final (mf-3mx): passed, its held files are signed and published; anything
/// else, they are dropped. Also called mid-run once all the gating jobs have passed (mf-1l4).
fn release_held(forge: &Forge, repo_name: &str, repo: &Path, note: &CiNote) {
    let dir = held_dir(forge, repo_name, &note.sha);
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    let worker = crate::ci_worker::InProcess::new(forge);
    if note.status == "pass" {
        for e in entries.flatten() {
            let held = e.path();
            let meta: serde_json::Value = match std::fs::read(held.join("publish.json")).map_err(anyhow::Error::from).and_then(|b| Ok(serde_json::from_slice(&b)?)) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("mf ci: {repo_name}@{}: a held publish unreadable: {e:#}", &note.sha[..12]);
                    continue;
                }
            };
            let (Some(job_id), Ok(p), Some(log)) = (meta["job"].as_str(), serde_json::from_value::<workflow::Publish>(meta["publish"].clone()), meta["log"].as_str()) else { continue };
            let log = Path::new(log);
            let what = match p.sign.is_empty() {
                true => "publishing",
                false => "signing and publishing",
            };
            let _ = worker.append_log(log, format!("microforge: publish: run {}'s gating jobs all passed: {what} {}\n", note.run, p.package).as_bytes());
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
                let _ = worker.append_log(log, format!("microforge: {e:#}\n").as_bytes());
            }
        }
    } else {
        for e in entries.flatten() {
            let log = std::fs::read(e.path().join("publish.json")).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()).and_then(|m| m["log"].as_str().map(str::to_string));
            if let Some(l) = log {
                let _ = worker.append_log(Path::new(&l), format!("microforge: publish: run {} ended {}: nothing signed or published\n", note.run, note.status).as_bytes());
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The file a fetch box's crates come back in, in the job's box directory (and so its payload).
pub const FETCHED: &str = ".mf-fetched.tar";

/// How many passed fetches' archives the data root keeps (mf-3i7): later runs' jobs use them
/// instead of fetching again. The oldest goes when a new one is kept.
pub const FETCH_KEEP: usize = 6;

/// What a fetch box's payload was made of: how many lockfiles it will fetch, and a digest of
/// every lockfile it packed, by path and contents, which keys the fetch (mf-3i7).
struct FetchPayload {
    locks: usize,
    digest: Vec<u8>,
}

/// What a fetch's result depends on (mf-3i7), so jobs needing the same one share it: a sha256 of
/// the lockfiles' paths and contents, the image its box runs (whose cargo and npm decide what it
/// downloads), and the fetch settings that change what is fetched.
fn fetch_key(p: &FetchPayload, profile: &Profile, f: &ci_spawn::Fetch) -> String {
    use sha2::Digest;
    fn field(h: &mut sha2::Sha256, what: &str, v: &[u8]) {
        h.update(what.as_bytes());
        h.update([0]);
        h.update((v.len() as u64).to_be_bytes());
        h.update(v);
    }
    let mut h = sha2::Sha256::new();
    h.update(b"mf-fetch-v1\0");
    field(&mut h, "lockfiles", &p.digest);
    field(&mut h, "image", profile.boxed.image.as_deref().unwrap_or_default().as_bytes());
    // Its reach decides what it can download, its seed what it must, and its skip what it leaves out.
    field(&mut h, "reach", f.reach.join("\n").as_bytes());
    field(&mut h, "seed", f.seed.to_string_lossy().as_bytes());
    field(&mut h, "skip", f.skip.join("\n").as_bytes());
    hex::encode(h.finalize())
}

/// The fetch box's own payload: every lockfile (but those under `skip`), every Cargo.toml,
/// toolchain and cargo config file beside them, and an empty stand-in for every .rs file (cargo
/// reads a package's targets by their paths, never their contents, to fetch); and for npm
/// (mf-xxc), every package.json, package-lock.json and .npmrc. No other source.
fn fetch_payload(work: &Path, dir: &Path, f: &ci_spawn::Fetch) -> Result<FetchPayload> {
    use sha2::Digest;
    let out = Command::new("git").arg("-C").arg(work).args(["ls-files", "-z"]).output().context("listing the checkout")?;
    if !out.status.success() {
        bail!("git ls-files: {}", String::from_utf8_lossy(&out.stderr));
    }
    let src = dir.join("src");
    let mut locks = 0;
    let mut digest = sha2::Sha256::new();
    for rel in out.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let rel = String::from_utf8_lossy(rel).to_string();
        if rel.split('/').any(|p| p == "target") {
            continue;
        }
        let name = rel.rsplit('/').next().unwrap_or(&rel);
        if rel.split('/').any(|p| p == "node_modules") {
            continue;
        }
        let keep = matches!(name, "Cargo.toml" | "Cargo.lock" | "rust-toolchain" | "rust-toolchain.toml" | "package.json" | "package-lock.json" | ".npmrc")
            || ((rel.contains(".cargo/") || rel.starts_with(".cargo/")) && matches!(name, "config" | "config.toml"));
        let stub = rel.ends_with(".rs");
        if !keep && !stub {
            continue;
        }
        let to = src.join(&rel);
        std::fs::create_dir_all(to.parent().unwrap())?;
        if keep {
            let body = std::fs::read(work.join(&rel)).with_context(|| format!("copying {rel}"))?;
            std::fs::write(&to, &body)?;
            // What the fetch is keyed by (mf-3i7): every file the box gets but the empty .rs
            // stand-ins, its path and contents. The lockfiles decide most of what is fetched, but a
            // manifest, a toolchain file, cargo's config or an .npmrc (a registry, say) can too.
            digest.update(rel.as_bytes());
            digest.update([0]);
            digest.update(&body);
            digest.update([0]);
            if matches!(name, "Cargo.lock" | "package-lock.json")
                && !f.skip.iter().any(|s| rel.starts_with(s.as_str()))
            {
                locks += 1;
            }
        } else {
            std::fs::write(&to, "")?;
        }
    }
    let q = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    let skips: String = f.skip.iter().map(|s| format!(" -not -path {}", q(&format!("./{s}*")))).collect();
    let seed = q(&f.seed.to_string_lossy());
    std::fs::write(
        dir.join("run.sh"),
        format!(
            r#"#!/bin/bash
# A fetch box (mf-wgx.10): the crates this checkout's lockfiles name that the image lacks.
set -eu
export CARGO_HOME="$MF_BOX/.cargo" CARGO_NET_OFFLINE=false TMPDIR="$MF_BOX/.tmp"
mkdir -p "$CARGO_HOME/registry/cache" "$TMPDIR"
# Start from the image's registry: its crates linked (cargo then downloads only what's missing),
# its index copied.
if [ -d {seed}/cache ]; then
  for r in {seed}/cache/*/; do
    [ -d "$r" ] || continue
    n=$(basename "$r"); mkdir -p "$CARGO_HOME/registry/cache/$n"
    find "$r" -maxdepth 1 -type f -exec ln -s {{}} "$CARGO_HOME/registry/cache/$n/" \;
  done
fi
[ ! -d {seed}/index ] || cp -a {seed}/index "$CARGO_HOME/registry/"
touch "$MF_BOX/.since"; sleep 1
cd "$MF_BOX/src"
find . -name Cargo.lock -not -path '*/target/*'{skips} | sort | while read -r l; do
  echo "microforge: fetching for $l"
  cargo fetch --locked --manifest-path "$(dirname "$l")/Cargo.toml"
done
# npm (mf-xxc): each package-lock.json's packages into a cache of their own, scripts never run.
cd "$MF_BOX/src"
find . -name package-lock.json -not -path '*/node_modules/*'{skips} | sort | while read -r l; do
  echo "microforge: fetching npm packages for $l"
  (cd "$(dirname "$l")" && npm ci --ignore-scripts --no-audit --no-fund --offline=false --cache "$MF_BOX/.npm-cache" >/dev/null)
done
# Only what is new: downloaded crates, and the index entries cargo touched; and the npm cache.
cd "$CARGO_HOME"
find registry/cache registry/index -type f -newer "$MF_BOX/.since" > "$MF_BOX/.new" 2>/dev/null || : > "$MF_BOX/.new"
echo "microforge: $(grep -c '^registry/cache/' "$MF_BOX/.new" || true) crate(s) fetched"
tar -cf "$MF_BOX/fetched.tar" -T "$MF_BOX/.new"
if [ -d "$MF_BOX/.npm-cache" ]; then
  tar -rf "$MF_BOX/fetched.tar" -C "$MF_BOX" .npm-cache
  echo "microforge: npm cache $(du -sh "$MF_BOX/.npm-cache" | cut -f1)"
fi
curl -sSf --noproxy '*' -H 'Expect:' -T "$MF_BOX/fetched.tar" "$MF_FEED/result"
"#
        ),
    )?;
    Ok(FetchPayload { locks, digest: digest.finalize().to_vec() })
}

thread_local! {
    /// What the job this thread runs may fetch of this forge's git (mf-zpy), for its fetch box.
    static GIT_READS: std::cell::RefCell<Option<ci_spawn::GitReads>> = const { std::cell::RefCell::new(None) };
}

/// `lines` put after a run.sh's `#!` line, before the rest (mf-zpy's git setup); as is when empty.
fn git_lines_first(script: &str, lines: &str) -> String {
    if lines.is_empty() {
        return script.to_string();
    }
    match script.split_once('\n') {
        Some((first, rest)) if first.starts_with("#!") => format!("{first}\n{lines}{rest}"),
        _ => format!("{lines}{script}"),
    }
}

/// The archives of passed fetches, beside the work dirs in the data root (mf-3i7).
fn fetch_dir(root: &Path) -> PathBuf {
    root.join("fetch")
}

/// One fetch box other jobs wait for (mf-3i7), in this process.
struct SharedFetch {
    end: Mutex<Option<SharedEnd>>,
    done: Condvar,
    /// How many jobs wait for it (a test's, to know one has).
    #[cfg(test)]
    waiting: std::sync::atomic::AtomicUsize,
}

/// How a shared fetch ended, as a job waiting for it reads it.
#[derive(Clone)]
struct SharedEnd {
    /// The archive it kept, for a waiting job to link into its own box directory.
    kept: Option<PathBuf>,
    /// The run whose job started the box.
    run: u64,
    /// Why it failed, for a waiting job's log.
    why: Option<String>,
    /// Whether the first job ended with an error rather than a failed box: a waiting job ends
    /// as it did, with the same summary.
    error: bool,
}

/// The fetch boxes running in this process, by data root and key (mf-3i7). One process runs
/// every job, so jobs that need one fetch at once meet here rather than start a second box.
static FETCHING: Mutex<Option<HashMap<String, Arc<SharedFetch>>>> = Mutex::new(None);

fn fetch_id(root: &Path, key: &str) -> String {
    format!("{}:{key}", root.display())
}

/// The archive kept for `key`, and the run whose job fetched it (mf-3i7).
fn kept_fetch(root: &Path, key: &str) -> Option<(PathBuf, u64)> {
    let dir = fetch_dir(root);
    let run = std::fs::read_to_string(dir.join(format!("{key}.run"))).ok()?.trim().parse().ok()?;
    let tar = dir.join(format!("{key}.tar"));
    tar.is_file().then_some((tar, run))
}

/// Puts a kept archive where a job box's prelude looks for a fetch box's upload: a copy of its own
/// in the box directory, never a hard link. A link shares the cache's inode, whose change time
/// moves whenever another job links or unlinks it (or the cache drops it), and the job's packing
/// (`tar -c` of the box directory) then fails with "file changed as we read it" though no byte did:
/// that dropped every wicket candidate taking crates from one shared fetch (wk-gaox4).
fn take_fetch(tar: &Path, dest: &Path) -> Result<()> {
    std::fs::remove_file(dest).ok();
    std::fs::copy(tar, dest).with_context(|| format!("copying {} to {}", tar.display(), dest.display()))?;
    Ok(())
}

/// Keeps a passed fetch's archive for later runs and jobs (mf-3i7), then drops the oldest past
/// FETCH_KEEP. A copy, not a link: the box directory that made it keeps its own file, which the
/// cache's links and prunes never touch (see take_fetch).
fn keep_fetch(root: &Path, key: &str, run: u64, from: &Path) -> Result<PathBuf> {
    let dir = fetch_dir(root);
    std::fs::create_dir_all(&dir)?;
    let tar = dir.join(format!("{key}.tar"));
    let tmp = dir.join(format!(".{key}.tar.{}", std::process::id()));
    std::fs::remove_file(&tmp).ok();
    std::fs::copy(from, &tmp).with_context(|| format!("copying {} into {}", from.display(), dir.display()))?;
    std::fs::rename(&tmp, &tar)?;
    std::fs::write(dir.join(format!("{key}.run")), format!("{run}\n"))?;
    // The prune takes the fetch lock, as a job taking a kept archive does: what a job has just
    // linked into its own box directory is its own, but the lookup and the link are one step.
    let _pruning = FETCHING.lock().unwrap();
    // Oldest first, by when its run's job kept it (a kept archive never changes after that).
    let mut kept: Vec<(std::time::SystemTime, String)> = std::fs::read_dir(&dir)?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let old = name.strip_suffix(".tar")?.to_string();
            let at = std::fs::metadata(dir.join(format!("{old}.run"))).and_then(|m| m.modified()).or_else(|_| e.metadata().and_then(|m| m.modified())).ok()?;
            Some((at, old))
        })
        .collect();
    kept.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    while kept.len() > FETCH_KEEP {
        // Never the one just kept, even if the clock can't tell it from the others.
        let Some(i) = kept.iter().position(|(_, k)| k != key) else { break };
        let (_, old) = kept.remove(i);
        std::fs::remove_file(dir.join(format!("{old}.tar"))).ok();
        std::fs::remove_file(dir.join(format!("{old}.run"))).ok();
    }
    Ok(tar)
}

/// Ends a shared fetch: jobs waiting for it wake to its archive, or to its failure.
fn finish_fetch(id: &str, shared: &Arc<SharedFetch>, end: SharedEnd) {
    {
        let mut g = FETCHING.lock().unwrap();
        if let Some(m) = g.as_mut() {
            m.remove(id);
        }
        *shared.end.lock().unwrap() = Some(end);
    }
    shared.done.notify_all();
}

/// The job that started a shared fetch, so a job waiting for it can't wait forever if this one
/// dies before its box ends (mf-3i7).
struct FetchOwner {
    id: String,
    shared: Arc<SharedFetch>,
    run: u64,
    done: bool,
}

impl FetchOwner {
    fn finish(mut self, end: SharedEnd) {
        self.done = true;
        finish_fetch(&self.id, &self.shared, end);
    }
}

impl Drop for FetchOwner {
    fn drop(&mut self) {
        if !self.done {
            finish_fetch(&self.id, &self.shared, SharedEnd { kept: None, run: self.run, why: Some("the job that ran its fetch box ended before it did".into()), error: true });
        }
    }
}

/// Runs the one fetch box for `key`, keeping its archive and waking the jobs waiting for it.
#[allow(clippy::too_many_arguments)]
fn run_fetch_box(
    r: &SpawnRunner,
    f: &ci_spawn::Fetch,
    feed: &ci_spawn::Feed,
    dir: &Path,
    dest: &Path,
    profile: &Profile,
    name: &str,
    run: u64,
    log_path: &Path,
    root: &Path,
    key: &str,
    id: String,
    shared: Arc<SharedFetch>,
    locks: usize,
) -> Result<Option<Outcome>> {
    // Made before anything that can fail: a waiting job must be told either way.
    let owner = FetchOwner { id, shared, run, done: false };
    crate::ci_worker::append_log(log_path, format!("microforge: a fetch box for {locks} lockfile(s), reaching {}, started at {}\n", f.reach.join(", "), crate::base::now()).as_bytes())?;
    let fname = format!("{name}-fetch");
    let git = GIT_READS.with(|g| g.borrow().clone());
    let lines = r.git.box_lines(git.as_ref());
    if !lines.is_empty() {
        let run_sh = dir.join("run.sh");
        let script = std::fs::read_to_string(&run_sh)?;
        std::fs::write(&run_sh, git_lines_first(&script, &lines))?;
    }
    let child = ci_spawn::Child { name: &fname, image: profile.boxed.image.as_deref(), memory: &f.memory, cpus: f.cpus, reach: &f.reach, job_box: false, nodes: ci_spawn::Nodes::default(), git: git.as_ref(), memory_reserve: None };
    // A box that failed for the network's sake, not the checkout's, runs again once elsewhere
    // (mf-30k): what is in the log says which, and whether its crates came back at all.
    let infra = |e: &ci_spawn::Ended, out: &str| ci_spawn::fetch_infrastructure(e, out, dest.is_file());
    let end = match ci_spawn::run_retrying(r, feed, &child, dir, log_path, f.timeout, Some(dest), None, root, infra) {
        Ok(e) => e,
        Err(e) => {
            let why = format!("{e:#}");
            let _ = crate::ci_worker::append_log(log_path, format!("\nmicroforge: fetching crates or npm packages failed: {why}\n").as_bytes());
            owner.finish(SharedEnd { kept: None, run, why: Some(why), error: true });
            return Err(e);
        }
    };
    let ended_at = crate::base::now();
    let why = match end.ended {
        ci_spawn::Ended::Exited(0) if dest.is_file() => match keep_fetch(root, key, run, dest) {
            Ok(tar) => {
                crate::ci_worker::append_log(log_path, format!("microforge: the fetch box ended at {ended_at}\n").as_bytes())?;
                owner.finish(SharedEnd { kept: Some(tar), run, why: None, error: false });
                return Ok(None);
            }
            Err(e) => format!("its archive couldn't be kept: {e:#}"),
        },
        ci_spawn::Ended::Exited(0) => "it sent no crates".to_string(),
        ci_spawn::Ended::Exited(c) => format!("it exited {c}"),
        ci_spawn::Ended::Box(why) => explain_box_end(&why),
        ci_spawn::Ended::TimedOut => format!("it took longer than {}s", f.timeout.as_secs()),
    };
    crate::ci_worker::append_log(log_path, format!("\nmicroforge: fetching crates or npm packages failed at {ended_at}: {why}\n").as_bytes())?;
    owner.finish(SharedEnd { kept: None, run, why: Some(why), error: false });
    Ok(Some(Outcome::BoxFailed(-1)))
}

/// Runs a job's fetch, once per set of lockfiles (mf-3i7): an archive an earlier fetch kept, or
/// the box another job is running for the same key now, so a job starts no box of its own then.
/// Ok(None) when the crates are in `<boxdir>/.mf-fetched.tar` (or there was nothing to fetch);
/// Ok(Some(outcome)) when the job ends here, its log saying why.
#[allow(clippy::too_many_arguments)]
fn fetch_crates(r: &SpawnRunner, f: &ci_spawn::Fetch, feed: &ci_spawn::Feed, work: &Path, boxdir: &Path, profile: &Profile, name: &str, run: u64, log_path: &Path, root: &Path) -> Result<Option<Outcome>> {
    let dir = boxdir.with_extension("fetch");
    std::fs::create_dir_all(&dir)?;
    let payload = fetch_payload(work, &dir, f)?;
    if payload.locks == 0 {
        crate::ci_worker::append_log(log_path, b"microforge: no Cargo.lock or package-lock.json to fetch for\n")?;
        std::fs::remove_dir_all(&dir).ok();
        return Ok(None);
    }
    let key = fetch_key(&payload, profile, f);
    let short = &key[..12];
    let dest = boxdir.join(FETCHED);
    let id = fetch_id(root, &key);
    enum Claim {
        Kept(u64),
        Wait(Arc<SharedFetch>),
        First(Arc<SharedFetch>),
    }
    // The cache and the running boxes under one lock: between them a job must find one or the
    // other, never neither (a box that just ended has kept its archive first).
    let claim = {
        let mut g = FETCHING.lock().unwrap();
        let map = g.get_or_insert_with(HashMap::new);
        match (kept_fetch(root, &key), map.get(&id).cloned()) {
            (Some((tar, from_run)), _) => {
                // Taken under the lock the prune takes, so it can't go between the lookup and this.
                setup_retrying(log_path, || take_fetch(&tar, &dest))?;
                Claim::Kept(from_run)
            }
            (None, Some(s)) => Claim::Wait(s),
            (None, None) => {
                let s = Arc::new(SharedFetch { end: Mutex::new(None), done: Condvar::new(), #[cfg(test)] waiting: Default::default() });
                map.insert(id.clone(), s.clone());
                Claim::First(s)
            }
        }
    };
    let out = match claim {
        Claim::Kept(from_run) => {
            crate::ci_worker::append_log(log_path, format!("microforge: crates from an earlier fetch ({short}, run {from_run})\n").as_bytes())?;
            Ok(None)
        }
        Claim::Wait(shared) => {
            #[cfg(test)]
            shared.waiting.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // Without its job permit (mf-d9x): the job running the fetch box may need one back.
            let end = without_permit(|| {
                let mut e = shared.end.lock().unwrap();
                while e.is_none() {
                    e = shared.done.wait(e).unwrap();
                }
                e.clone().unwrap()
            });
            match &end.kept {
                Some(tar) => {
                    // Under the fetch lock, as the prune takes it: the archive it was told of is
                    // there to link, not taken by another key's keep before this job has it.
                    let linked = {
                        let _g = FETCHING.lock().unwrap();
                        tar.is_file().then(|| setup_retrying(log_path, || take_fetch(tar, &dest))).transpose()?
                    };
                    match linked {
                        Some(()) => {
                            crate::ci_worker::append_log(log_path, format!("microforge: crates from an earlier fetch ({short}, run {})\n", end.run).as_bytes())?;
                            Ok(None)
                        }
                        // Kept, then pruned before this job linked it (the oldest, and other keys
                        // were kept meanwhile): fetch it here instead, alone now that that box ended.
                        None => {
                            let s = Arc::new(SharedFetch { end: Mutex::new(None), done: Condvar::new(), #[cfg(test)] waiting: Default::default() });
                            FETCHING.lock().unwrap().get_or_insert_with(HashMap::new).insert(id.clone(), s.clone());
                            run_fetch_box(r, f, feed, &dir, &dest, profile, name, run, log_path, root, &key, id, s, payload.locks)
                        }
                    }
                }
                None => {
                    // The same end as the job whose box it was: the same outcome, and the same
                    // summary in the note (mf-3i7).
                    let why = end.why.clone().unwrap_or_default();
                    if end.error {
                        return Err(anyhow::anyhow!("{why}"));
                    }
                    crate::ci_worker::append_log(log_path, format!("\nmicroforge: fetching crates or npm packages failed: {why}\n").as_bytes())?;
                    Ok(Some(Outcome::BoxFailed(-1)))
                }
            }
        }
        Claim::First(shared) => run_fetch_box(r, f, feed, &dir, &dest, profile, name, run, log_path, root, &key, id, shared, payload.locks),
    };
    std::fs::remove_dir_all(&dir).ok();
    out
}

/// How many jobs this process has waiting for a fetch in `root`'s data root (mf-3i7's tests,
/// to know a second job reached the shared fetch rather than start a box).
#[cfg(test)]
fn fetch_waiters(root: &Path) -> usize {
    use std::sync::atomic::Ordering;
    let prefix = format!("{}:", root.display());
    FETCHING.lock().unwrap().as_ref().map_or(0, |m| m.iter().filter(|(k, _)| k.starts_with(&prefix)).map(|(_, s)| s.waiting.load(Ordering::SeqCst)).sum())
}

fn box_prelude_in(env: &BTreeMap<String, String>, dir: &str, ro: &[(PathBuf, PathBuf)], overlays: &[(PathBuf, PathBuf)]) -> String {
    let q = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    let qp = |p: &Path| q(&p.to_string_lossy());
    let mut s = String::from("#!/bin/bash\nset -e\n");
    for (from, _) in ro.iter().chain(overlays) {
        s.push_str(&format!("[ -e {f} ] || {{ echo \"microforge: {fs} is not in this image (mf.toml [ci] ro_binds/overlays)\" >&2; exit 97; }}\n", f = qp(from), fs = from.display()));
    }
    for (from, to) in ro {
        s.push_str(&format!("mkdir -p \"$(dirname {t})\" && ln -sfn {f} {t}\n", f = qp(from), t = qp(to)));
    }
    for (from, to) in overlays {
        s.push_str(&format!("mkdir -p {t} && cp -a {f}/. {t}/\n", f = qp(from), t = qp(to)));
    }
    s.push_str("set +e\n");
    for (k, v) in env {
        s.push_str(&format!("export {k}={}\n", q(v)));
    }
    // A box's /tmp is a small tmpfs: a profile may point TMPDIR at the workspace's disk.
    if env.contains_key("TMPDIR") {
        s.push_str("mkdir -p \"$TMPDIR\"\n");
    }
    // A fetch box's crates (mf-wgx.10): into CARGO_HOME's registry. A cache bound read-only from
    // the image becomes a directory of links to its crates first, so the new ones fit beside them.
    s.push_str(&format!(
        r#"if [ -f {dir}/{FETCHED} ]; then
  if tar -tf {dir}/{FETCHED} | grep -q '^registry/'; then
    c="${{CARGO_HOME:?a fetch profile sets CARGO_HOME}}/registry/cache"
    if [ -L "$c" ]; then
      from=$(readlink -f "$c"); rm "$c"; mkdir -p "$c"
      for r in "$from"/*/; do [ -d "$r" ] || continue; n=$(basename "$r"); mkdir -p "$c/$n"; find "$r" -maxdepth 1 -type f -exec ln -s {{}} "$c/$n/" \;; done
    fi
    tar -xf {dir}/{FETCHED} -C "$CARGO_HOME" --wildcards 'registry/*'
  fi
  # npm (mf-xxc): the packages the job's npm ci --offline reads.
  if tar -tf {dir}/{FETCHED} | grep -q '^\.npm-cache/'; then
    n="${{npm_config_cache:-$HOME/.npm}}"
    # The image's own cache (its npm_config_cache, /opt/npm-cache in CI's image) is read-only in a
    # box unless the profile copies it somewhere writable: then the fetched packages go to a cache
    # of the job's own, and npm is told so (wicket's ci/checks failed on every run, unpacking onto
    # the read-only one).
    if ! mkdir -p "$n" 2>/dev/null || [ ! -w "$n" ]; then
      n="$HOME/.npm-cache"; mkdir -p "$n"; export npm_config_cache="$n"
    fi
    tar -xf {dir}/{FETCHED} -C "$n" --strip-components=1 --wildcards '.npm-cache/*'
  fi
  rm -f {dir}/{FETCHED}
fi
"#
    ));
    s.push_str(&format!("export MF_WORK={dir}/work\ncd {dir}/work\nexec bash {dir}/job.sh\n"));
    s
}

/// Asks a process to stop (SIGTERM: `wicket run` then stops its box), and
/// kills it if it hasn't within 30 s.
fn stop(child: &mut std::process::Child) {
    let _ = Command::new("kill").arg("-TERM").arg(child.id().to_string()).status();
    let until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    child.kill().ok();
    child.wait().ok();
}

struct JobCtx<'a> {
    forge: &'a Forge,
    repo_name: &'a str,
    run: u64,
    /// This job's attempt at this commit: 1 the first time (mf-22u's claims).
    attempt: u32,
    /// Whether a job here may publish: a run on main, of a commit on main (mf-22u).
    may_publish: bool,
    /// Whether this publishing job's files wait for the run's gating jobs (mf-3mx, mf-1l4).
    hold_publish: bool,
    repo: &'a Path,
    sha: &'a str,
    git_ref: &'a str,
    main: Option<&'a str>,
    /// Where the job's working directory goes (MF_ROOT/work).
    work: &'a Path,
    /// A scheduled run's job: runners take it after the gating ones.
    scheduled: bool,
}



/// The checkout's tracked regular files that are LFS pointers, as (path in the checkout, oid).
///
/// `git ls-files` names the blobs and `git cat-file --batch-check` their sizes, so a file too big
/// to be a pointer is never opened; only the small blobs' contents are read and parsed.
fn lfs_pointers(work: &Path) -> Result<Vec<(PathBuf, String)>> {
    let out = Command::new("git").arg("-C").arg(work).args(["ls-files", "-s", "-z"]).output().context("listing the checkout for LFS pointers")?;
    if !out.status.success() {
        bail!("listing the checkout for LFS pointers: git ls-files: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let mut files: Vec<(PathBuf, String)> = vec![];
    for rec in out.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let Some(tab) = rec.iter().position(|b| *b == b'\t') else { continue };
        let mut meta = rec[..tab].split(|b| *b == b' ');
        let mode = meta.next().unwrap_or_default();
        let oid = meta.next().unwrap_or_default();
        // A symlink or submodule isn't a file whose contents are the pointer.
        if !matches!(mode, b"100644" | b"100755") {
            continue;
        }
        let Ok(oid) = std::str::from_utf8(oid) else { continue };
        files.push((PathBuf::from(std::ffi::OsStr::from_bytes(&rec[tab + 1..])), oid.to_string()));
    }
    if files.is_empty() {
        return Ok(vec![]);
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(work)
        .args(["cat-file", "--batch-check"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("asking git for the checkout's object sizes")?;
    {
        let stdin = child.stdin.as_mut().expect("the child's stdin");
        for (_, oid) in &files {
            writeln!(stdin, "{oid}")?;
        }
    }
    let sized = child.wait_with_output().context("asking git for the checkout's object sizes")?;
    if !sized.status.success() {
        bail!("asking git for the checkout's object sizes: {}", String::from_utf8_lossy(&sized.stderr).trim());
    }
    let mut small = std::collections::HashSet::new();
    for line in String::from_utf8_lossy(&sized.stdout).lines() {
        // `<oid> blob <size>`: anything else (a missing object, another type) can't be a pointer.
        let mut it = line.split(' ');
        let (Some(oid), Some("blob"), Some(size)) = (it.next(), it.next(), it.next().and_then(|s| s.parse::<u64>().ok())) else { continue };
        if size < crate::lfs::POINTER_MAX {
            small.insert(oid.to_string());
        }
    }
    let mut pointers = vec![];
    for (path, oid) in files {
        if !small.contains(&oid) {
            continue;
        }
        let Ok(bytes) = std::fs::read(work.join(&path)) else { continue };
        if let Some(p) = crate::lfs::parse_pointer(&bytes) {
            pointers.push((path, p.oid));
        }
    }
    Ok(pointers)
}

/// A forge error's words, for a job's log and summary (the enum itself has no Display).
fn forge_error_text(e: crate::base::Error) -> String {
    use crate::base::Error::*;
    match e {
        BadRequest(m) | Forbidden(m) | NotFound(m) | TooLarge(m) | TooMany(m) | Unavailable(m) => m,
        Refused(v) => v.get("error").and_then(serde_json::Value::as_str).unwrap_or("refused").to_string(),
        Internal(e) => format!("{e:#}"),
    }
}

/// Replace the checkout's LFS pointer files with their objects, for a job that asked (`lfs: true`).
/// This runs after the checkout and before the job's box or process starts, so every sandbox sees
/// the real files as ordinary checkout contents and neither it nor mf needs git-lfs.
fn materialize_lfs(ctx: &JobCtx, job: &PlannedJob, work: &Path) -> Result<()> {
    let lfs = crate::lfs::Lfs::for_forge(ctx.forge).map_err(|e| anyhow::anyhow!("reading [lfs]: {e:?}"))?;
    let Some(lfs) = lfs else {
        bail!("job {}: lfs: true, but LFS isn't enabled on this server (mf.toml has no [lfs])", job.id);
    };
    for (path, oid) in lfs_pointers(work)? {
        let (mut src, _) = lfs.download(ctx.repo_name, &oid).map_err(|e| anyhow::anyhow!("LFS: {}: {}", path.display(), forge_error_text(e)))?;
        let dest = work.join(&path);
        let mut out = std::fs::File::create(&dest).with_context(|| format!("writing the LFS object for {}", path.display()))?;
        std::io::copy(&mut src, &mut out).with_context(|| format!("writing the LFS object for {}", path.display()))?;
    }
    Ok(())
}

/// Runs one of mf's own setup steps for a job's box, and once more if it fails: that failure is
/// mf's, not the job's (mf-cgr: packing a box, writing its files, taking a fetched archive's copy),
/// so it is retried as a box that ended for the infrastructure's sake is, and the log says so in
/// the same words. A second failure is still mf's: the job ends as mf's, its summary starting
/// "mf:" and its result saying `mf_setup`, never as the job's own failure.
fn setup_retrying<T>(log: &Path, mut step: impl FnMut() -> Result<T>) -> Result<T> {
    match step() {
        Ok(v) => Ok(v),
        Err(e) => {
            let _ = crate::ci_worker::append_log(log, format!("microforge: retried: mf's own setup failed: {e:#}\n").as_bytes());
            step().map_err(|e| ci_spawn::setup_failed(format!("{e:#}")))
        }
    }
}

/// A size as mf.toml writes one ("2g", "512m", "1536m") in MiB.
fn parse_mb(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = n.parse().ok()?;
    match unit.trim_end_matches('b').trim_end_matches('i') {
        "" | "m" => Some(n),
        "g" => Some(n * 1024),
        "k" => Some(n / 1024),
        _ => None,
    }
}

/// A file's last `n` bytes as text (lossy), or None when it can't be read.
fn tail_of(path: &Path, n: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(n))).ok()?;
    let mut buf = vec![];
    f.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// The box's own mean (mf-a0a): the log's last "mf-ci: mean memory" line, which the box script writes
/// after the job ends, always; a job's own line of that kind is never the last, and "unknown" is none.
fn mean_memory_of(log: &str) -> Option<u64> {
    log.lines().rev().find_map(|l| l.strip_prefix("mf-ci: mean memory "))?.split_whitespace().next()?.parse().ok()
}

/// The mean memory a job's box reported at its end ("mf-ci: mean memory N MiB"), kept for the
/// reserve its next box asks for (mf-a0a).
fn record_job_memory(ctx: &JobCtx, job: &PlannedJob, log_path: &Path) {
    // Its last 4 KiB: the box's own lines come at the end (the reviewer's note: not the whole log).
    let Some(log) = tail_of(log_path, 4096) else { return };
    let Some(mb) = mean_memory_of(&log) else { return };
    if let Ok(c) = crate::store::open(&ctx.forge.root.dir) {
        let _ = crate::store::job_memory_add(&c, ctx.repo_name, &job.id, mb, chrono::Utc::now().timestamp());
    }
}

/// What a job's spawned box came to, from its end and what it sent back: its $MF_OUT kept, its
/// published files signed and stored. `sent` and `out_tar` are the feed's upload paths (None when
/// the box may send none), and are used by a run a restart took over as by its first server.
#[allow(clippy::too_many_arguments)]
fn spawn_box_result(ctx: &JobCtx, job: &PlannedJob, log_path: &Path, _timeout: Duration, publish: Option<&workflow::Publish>, sent: Option<&Path>, out_tar: Option<&Path>, end: ci_spawn::BoxEnd) -> Result<Outcome> {
    record_job_memory(ctx, job, log_path);
    if let Some(out_tar) = out_tar {
        if out_tar.with_extension("toobig").exists() {
            log_out(log_path, Ok(OutKept::Dropped(format!("more than {} MiB", OUT_MAX_BYTES >> 20))));
        } else if out_tar.exists() {
            let scratch = out_tar.with_extension("unpacked");
            log_out(log_path, unpack_out(out_tar, &scratch, &out_dir(log_path)));
        }
    }
    Ok(match end.ended {
        ci_spawn::Ended::Exited(0) if publish.is_some() => {
            let sent = sent.context("publishing job's files: its box sent none")?;
            let files = sent.with_extension("unpacked");
            std::fs::create_dir_all(&files)?;
            let out = Command::new("tar").arg("-xf").arg(sent).arg("-C").arg(&files).arg("--no-same-owner").output().context("unpacking the files to publish")?;
            if !out.status.success() {
                bail!("unpacking the files to publish: {}", String::from_utf8_lossy(&out.stderr).trim());
            }
            publish_or_hold(ctx, job, publish.unwrap(), &files, log_path)?;
            Outcome::Exited(0)
        }
        ci_spawn::Ended::Exited(c) => Outcome::Exited(c),
        ci_spawn::Ended::Box(why) => {
            let why: String = explain_box_end(&why).chars().take(1700).collect();
            crate::ci_worker::append_log(log_path, format!("\nmicroforge: the job's box ended without a status: {why}\n").as_bytes())?;
            Outcome::BoxFailed(-1)
        }
        ci_spawn::Ended::TimedOut => Outcome::TimedOut,
    })
}

/// One job: a fresh checkout, the job's steps as a script outside it, run in
/// the sandbox with the profile's paths and env.
fn execute(ctx: &JobCtx, job: &PlannedJob, log_path: &Path, sandbox: &Sandbox, profile: &Profile, timeout: Duration) -> Result<Outcome> {
    std::fs::create_dir_all(ctx.work)?;
    let tmp = tempfile::Builder::new().prefix(&work_prefix(me())).tempdir_in(ctx.work)?;
    // A box's /workspace is a copy of `box/`: its checkout, script and prelude, nothing else.
    let boxdir = tmp.path().join("box");
    std::fs::create_dir(&boxdir)?;
    let work = boxdir.join("work");
    // --no-local: git packs the objects for the clone rather than copying the
    // bare repo's files, so a gc there (git runs one after pushes and note
    // writes) can't remove a file mid-copy, which left jobs side by side
    // finding their commit missing. It also shares no object files with it.
    let run_git = |args: &[&str], dir: Option<&Path>| -> Result<()> {
        let mut c = Command::new("git");
        if let Some(d) = dir {
            c.arg("-C").arg(d);
        }
        let out = c.args(args).output()?;
        if !out.status.success() {
            bail!("could not check out {}: git {}: {}", ctx.sha, args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    };
    run_git(&["clone", "--quiet", "--no-local", "--no-checkout", &ctx.repo.to_string_lossy(), &work.to_string_lossy()], None)?;
    // A merge queue candidate (mf-grr.6) is on no branch, only under refs/mf/queue: fetch it by id.
    let have = Command::new("git").arg("-C").arg(&work).args(["cat-file", "-e", &format!("{}^{{commit}}", ctx.sha)]).status().is_ok_and(|s| s.success());
    if !have {
        run_git(&["fetch", "--quiet", "--upload-pack", "git -c uploadpack.allowAnySHA1InWant=true upload-pack", "origin", ctx.sha], Some(&work))?;
    }
    run_git(&["-c", "advice.detachedHead=false", "checkout", "--quiet", "--detach", ctx.sha], Some(&work))?;
    if job.lfs {
        materialize_lfs(ctx, job, &work)?;
    }
    run_git(&["remote", "remove", "origin"], Some(&work))?;
    // A local main, so jobs can compare against it (e.g. "what changed").
    if let Some(m) = ctx.main {
        run_git(&["branch", "--force", "main", m], Some(&work))?;
    }
    let script = boxdir.join("job.sh");

    let mut env = profile.env.clone();
    env.insert("MF_SHA".into(), ctx.sha.into());
    env.insert("MF_REF".into(), ctx.git_ref.into());
    env.insert("MF_JOB".into(), job.id.clone());
    if let Some(m) = ctx.main {
        env.insert("MF_BASE".into(), m.into());
    }

    // mf's own setup, before the job's box: its log and its files in the box. A failure here is
    // mf's, not the job's, so each is tried once more and a second failure is reported as mf's
    // (mf-cgr); the log says so in the same words a retried box's does.
    let log = setup_retrying(log_path, || {
        let mut log = crate::ci_worker::create_log(log_path)?;
        if let Some(n) = &job.notice {
            std::io::Write::write_all(&mut log, format!("{n}\n").as_bytes())?;
        }
        Ok(log)
    })?;
    setup_retrying(log_path, || Ok(std::fs::write(&script, workflow::script(job))?))?;
    let publish = job.publish.as_ref().filter(|_| ctx.may_publish);
    if job.publish.is_some() && !ctx.may_publish {
        setup_retrying(log_path, || crate::ci_worker::append_log(log_path, b"microforge: this job publishes only in a run on main; it publishes nothing here\n"))?;
    }
    if let Sandbox::Spawn(r) = sandbox {
        // What this repo's boxes may fetch of this forge's git (mf-zpy): the job's box, and its
        // fetch box (through GIT_READS, set for this thread while the job runs).
        let git_reads = r.git.for_repo(ctx.repo_name, &ctx.forge.root.repos_dir());
        GIT_READS.with(|g| *g.borrow_mut() = git_reads.clone());
        let mut prelude = box_prelude_in(&env, "\"$MF_BOX\"", &profile.ro_binds, &profile.overlays);
        prelude = git_lines_first(&prelude, &r.git.box_lines(git_reads.as_ref()));
        if let Some(p) = publish {
            prelude = with_publish_upload(&prelude, "\"$MF_BOX\"", &p.files);
        }
        prelude = with_out_upload(&prelude, "\"$MF_BOX\"");
        setup_retrying(log_path, || Ok(std::fs::write(boxdir.join("run.sh"), &prelude)?))?;
        let feed = ci_spawn::Feed::shared(r.feed_port)?;
        feed.offer_to_children(&r.gateway)?;
        let name = box_name(job);
        if let (true, Some(f)) = (profile.fetch, &r.fetch)
            && let Some(failed) = fetch_crates(r, f, feed, &work, &boxdir, profile, &name, ctx.run, log_path, &ctx.forge.root.dir)?
        {
            return Ok(failed);
        }
        // It reserves its job's recent mean memory, at most its limit (mf-a0a); none yet, its limit.
        let memory_reserve = crate::store::open(&ctx.forge.root.dir)
            .ok()
            .and_then(|c| crate::store::job_memory_reserve(&c, ctx.repo_name, &job.id).ok().flatten())
            .filter(|&mb| parse_mb(&profile.boxed.memory).is_none_or(|limit| mb < limit));
        let child = ci_spawn::Child { name: &name, image: profile.boxed.image.as_deref(), memory: &profile.boxed.memory, cpus: profile.boxed.cpus, reach: &[], job_box: true, nodes: ci_spawn::Nodes { prefer: &profile.prefer, only: &profile.only, ..Default::default() }, git: git_reads.as_ref(), memory_reserve };
        let sent = tmp.path().join("publish.tar");
        let out_tar = tmp.path().join("out.tar");
        // A box that ended for the infrastructure's sake runs once more on another node (mf-30k);
        // a real exit code is the job's own failure, and is reported as it is.
        let end = ci_spawn::run_retrying(r, feed, &child, &boxdir, log_path, timeout, publish.map(|_| sent.as_path()), Some(&out_tar), &ctx.forge.root.dir, |e, _| ci_spawn::job_infrastructure(e))?;
        return spawn_box_result(ctx, job, log_path, timeout, publish, publish.map(|_| sent.as_path()), Some(&out_tar), end);
    }
    // $MF_OUT (mf-pvx.1): beside the checkout, not in it. A wicket run's files stay in its box,
    // so that sandbox gets none.
    let out = boxdir.join("out");
    std::fs::create_dir(&out)?;
    let mut cmd = match sandbox {
        Sandbox::Bwrap => {
            let mut c = Command::new("bwrap");
            c.args(["--ro-bind", "/usr", "/usr"])
                .args(["--symlink", "usr/bin", "/bin"])
                .args(["--symlink", "usr/sbin", "/sbin"])
                .args(["--symlink", "usr/lib", "/lib"])
                .args(["--symlink", "usr/lib64", "/lib64"])
                .args(["--ro-bind", "/etc", "/etc"])
                .args(["--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp"]);
            for (host, inside) in &profile.ro_binds {
                c.arg("--ro-bind").arg(host).arg(inside);
            }
            for (host, inside) in &profile.overlays {
                c.arg("--overlay-src").arg(host).arg("--tmp-overlay").arg(inside);
            }
            c.arg("--bind").arg(&work).arg("/work");
            c.arg("--bind").arg(&out).arg("/mf/out");
            c.arg("--ro-bind").arg(&script).arg("/mf/job.sh");
            c.args(["--chdir", "/work", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv"]);
            for (k, v) in &env {
                c.arg("--setenv").arg(k).arg(v);
            }
            c.args(["--setenv", "MF_WORK", "/work", "--setenv", "MF_OUT", "/mf/out"]).args(["bash", "/mf/job.sh"]);
            c
        }
        Sandbox::Wicket(w) => {
            let prelude = box_prelude_in(&env, "/workspace", &profile.ro_binds, &profile.overlays);
            setup_retrying(log_path, || Ok(std::fs::write(boxdir.join("run.sh"), &prelude)?))?;
            let manifest = tmp.path().join("job.yaml");
            std::fs::write(&manifest, box_manifest(job, &profile.boxed, timeout)?)?;
            let mut c = Command::new(&w.bin);
            c.arg("run").arg("--workdir").arg(&boxdir);
            if let Some(n) = &w.node {
                c.arg("--node").arg(n);
            }
            c.arg(&manifest).env_clear();
            // Only what wicket itself needs to find its daemon; never mf's own environment.
            for k in ["PATH", "HOME", "WICKET_HOME", "WICKET_SOCKET", "XDG_RUNTIME_DIR"] {
                if let Some(v) = std::env::var_os(k) {
                    c.env(k, v);
                }
            }
            c
        }
        Sandbox::Off => bail!("CI is off on this server"),
        Sandbox::Spawn(_) => unreachable!("handled above"),
        Sandbox::None => {
            let mut c = Command::new("bash");
            c.arg(&script).current_dir(&work).env_clear().envs(&env).env("HOME", tmp.path()).env("MF_WORK", &work).env("MF_OUT", &out);
            c
        }
    };
    cmd.stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    let boxed = matches!(sandbox, Sandbox::Wicket(_));
    let what = match boxed {
        true => "starting the job's box (is wicket installed, and mf's user a wicket operator?)",
        false => "starting the job (is bubblewrap installed?)",
    };
    let mut child = cmd.spawn().context(what)?;
    box_started_now();
    // A box stops itself at its zone's timeout; mf waits a little longer for it.
    let deadline = Instant::now() + timeout + if boxed { BOX_GRACE } else { Duration::ZERO };
    loop {
        if let Some(st) = child.try_wait()? {
            let code = st.code().unwrap_or(-1);
            let outcome = match (boxed, code) {
                (true, 0) => Outcome::Exited(0),
                (true, c) => Outcome::BoxFailed(c),
                (false, c) => Outcome::Exited(c),
            };
            if !boxed {
                log_out(log_path, collect_out(&out, &out_dir(log_path)));
            }
            if let (Some(p), Outcome::Exited(0)) = (publish, &outcome) {
                if boxed {
                    bail!("publish: needs sandbox = \"spawn\", \"bwrap\" or \"none\" (a wicket run's files stay in its box)");
                }
                publish_or_hold(ctx, job, p, &work, log_path)?;
            }
            return Ok(outcome);
        }
        // Its run was stopped (mf-b5a): a decided or unneeded run's job ends here, not at its timeout.
        if ci_spawn::run_stopped() {
            match boxed {
                true => stop(&mut child),
                false => {
                    child.kill().ok();
                    child.wait().ok();
                }
            }
            return Ok(Outcome::BoxFailed(-1));
        }
        if Instant::now() >= deadline {
            match boxed {
                true => stop(&mut child),
                false => {
                    child.kill().ok();
                    child.wait().ok();
                }
            }
            return Ok(Outcome::TimedOut);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn recovery_leaves_a_live_workers_directories_and_runs_alone() {
        let t = tempfile::tempdir().unwrap();
        let work = t.path().join("work");
        // A little back: a file's time can be coarser than the clock's.
        let since = chrono::Utc::now() - chrono::Duration::seconds(10);
        let mk = |name: &str| std::fs::create_dir_all(work.join(name)).unwrap();
        // This worker's, a live peer's, a gone worker's (all newer than this server), and an
        // older mf's unnamed one, older than this server.
        mk(&format!("{}abc", work_prefix(me())));
        mk(&format!("{}abc", work_prefix("77:aaaaaaaaaaaa")));
        mk(&format!("{}abc", work_prefix("88:bbbbbbbbbbbb")));
        mk("mf-ci-XyZ123");
        std::fs::File::open(work.join("mf-ci-XyZ123")).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(3600)).unwrap();
        mk("mf-ci-Fresh9");
        let alive = vec![me().to_string(), "77:aaaaaaaaaaaa".to_string()];
        assert_eq!(sweep_work(&work, since, &alive, &[]).unwrap(), 2);
        let mut left: Vec<String> = std::fs::read_dir(&work).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        left.sort();
        let mut want = vec![format!("{}abc", work_prefix(me())), format!("{}abc", work_prefix("77:aaaaaaaaaaaa")), "mf-ci-Fresh9".to_string()];
        want.sort();
        assert_eq!(left, want, "the gone worker's and the old unnamed one go");
        // A run note: a live worker's stays running; a gone one's, or an old unnamed one's, ends.
        assert!(!owner_gone(Some("77:aaaaaaaaaaaa"), true, &alive));
        assert!(owner_gone(Some("88:bbbbbbbbbbbb"), false, &alive));
        assert!(owner_gone(None, true, &alive) && !owner_gone(None, false, &alive));
    }

    #[test]
    fn publish_files_puts_a_jobs_files_through_the_package_store() {
        // mf-chb.6: CI's publish path writes the package through the store seam too.
        use crate::ci_worker::{InProcess, PublishRequest, Worker};
        use crate::config::Principal;
        use crate::package_store::CountingStore;
        let d = tempfile::tempdir().unwrap();
        let root = crate::config::Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let store = std::sync::Arc::new(CountingStore::new(&d.path().join("store")));
        let forge = Forge::with_package_store(root.clone(), store.clone());
        let owner = Principal { user: "alex".into(), role: crate::config::Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        forge.repo_create(&owner, "r").unwrap();
        let dir = d.path().join("job");
        std::fs::create_dir_all(dir.join("dist")).unwrap();
        std::fs::write(dir.join("dist/site"), b"site").unwrap();
        let sha = "a".repeat(40);
        let p = workflow::Publish { package: "site".into(), version: "${MF_SHA}".into(), files: vec!["dist/site".into()], sign: vec![] };
        let log = d.path().join("job.log");
        let repo = forge.repo("r").unwrap();
        let worker = InProcess::new(&forge);
        let req = PublishRequest { repo: "r", repo_path: &repo, run: 7, attempt: 1, sha: &sha, git_ref: MAIN, job_id: "site/publish", publish: &p, dir: &dir, log_path: &log };
        worker.publish_files(&req).unwrap();
        let (mut r, size) = forge.package_file("r", "site", &sha, "site").unwrap();
        let mut got = String::new();
        r.read_to_string(&mut got).unwrap();
        assert_eq!((got.as_str(), size), ("site", 4));
        assert!(!root.dir.join("packages").exists(), "the root's own packages/ was never touched: {:?}", store.calls());
        let calls = store.calls();
        for need in ["stage", "put_file", "save_version", "version"] {
            assert!(calls.iter().any(|c| c == need), "{need} not called: {calls:?}");
        }
        assert!(std::fs::read_to_string(&log).unwrap().contains("published site"), "{:?}", std::fs::read_to_string(&log));
    }

    #[test]
    fn a_publishing_job_on_main_follows_main_before_the_merge_or_publishes_nothing() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("r.git");
        assert!(Command::new("git").args(["init", "-q", "--bare"]).arg(&repo).status().unwrap().success());
        let w = t.path().join("w");
        assert!(Command::new("git").args(["clone", "-q"]).arg(&repo).arg(&w).status().unwrap().success());
        let commit = |steps: &str, publish: bool| {
            std::fs::create_dir_all(w.join(".mf/workflows")).unwrap();
            let p = if publish { "    publish:\n      package: p\n      version: v\n      files: [a]\n" } else { "" };
            std::fs::write(w.join(".mf/workflows/b.yml"), format!("jobs:\n  b:\n    steps:\n      - run: {steps}\n{p}")).unwrap();
            assert!(Command::new("git").arg("-C").arg(&w).args(["add", "-A"]).status().unwrap().success());
            assert!(Command::new("git").arg("-C").arg(&w).args(["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-q", "-m", steps]).status().unwrap().success());
            assert!(Command::new("git").arg("-C").arg(&w).args(["push", "-q", "origin", "HEAD:refs/heads/main"]).status().unwrap().success());
            git::resolve(&repo, "refs/heads/main").unwrap().unwrap()
        };
        let plan_of = |sha: &str| {
            let mut p = workflow::plan(&workflow_files(&repo, sha).unwrap(), "main").unwrap();
            publish_from_main_before(&repo, sha, &mut p);
            p
        };
        // A repo's first commit publishes from its own workflows.
        let first = commit("echo one", true);
        let p = plan_of(&first);
        assert!(p[0].publish.is_some() && p[0].notice.is_none());
        // A later one with no record of main before it publishes nothing, saying why.
        let second = commit("echo two", true);
        let p = plan_of(&second);
        assert!(p[0].publish.is_none() && p[0].notice.as_deref().unwrap().contains("no record"));
        // With the record: main before's steps, whatever this commit's say.
        git::update_ref(&repo, &base_ref(&second), &first, git::ZERO, "test").unwrap();
        let p = plan_of(&second);
        assert_eq!(p[0].steps[0].run, "echo one");
        assert!(p[0].publish.is_some() && p[0].notice.as_deref().unwrap().contains("before this merge"));
        // A publishing job main didn't have before publishes nothing.
        let third_base = commit("echo three", false);
        let third = commit("echo four", true);
        git::update_ref(&repo, &base_ref(&third), &third_base, git::ZERO, "test").unwrap();
        let p = plan_of(&third);
        assert!(p[0].publish.is_none() && p[0].notice.as_deref().unwrap().contains("had no publishing job"));
        // Publishing less, the job otherwise unchanged: the commit's own list (a revert dropping a
        // file); publishing more, or anything else changed with it, still main before's.
        let write = |files: &str, sign: &str, steps: &str| {
            std::fs::write(w.join(".mf/workflows/b.yml"), format!("jobs:\n  b:\n    steps:\n      - run: {steps}\n    publish:\n      package: p\n      version: v\n      files: [{files}]\n      sign: [{sign}]\n")).unwrap();
            assert!(Command::new("git").arg("-C").arg(&w).args(["add", "-A"]).status().unwrap().success());
            assert!(Command::new("git").arg("-C").arg(&w).args(["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-q", "-m", files]).status().unwrap().success());
            assert!(Command::new("git").arg("-C").arg(&w).args(["push", "-q", "origin", "HEAD:refs/heads/main"]).status().unwrap().success());
            git::resolve(&repo, "refs/heads/main").unwrap().unwrap()
        };
        let wide = write("a, a.sha256, a.debug", "a", "echo five");
        let narrow = write("a, a.sha256", "a", "echo five");
        git::update_ref(&repo, &base_ref(&narrow), &wide, git::ZERO, "test").unwrap();
        let p = plan_of(&narrow);
        assert_eq!(p[0].publish.as_ref().unwrap().files, ["a", "a.sha256"], "the commit's narrower list");
        assert!(p[0].notice.as_deref().unwrap().contains("only publishes less"));
        let wider = write("a, a.sha256, a.debug, b", "a", "echo five");
        git::update_ref(&repo, &base_ref(&wider), &narrow, git::ZERO, "test").unwrap();
        assert_eq!(plan_of(&wider)[0].publish.as_ref().unwrap().files, ["a", "a.sha256"], "more files: main before's");
        let unsigned = write("a, a.sha256", "", "echo five");
        git::update_ref(&repo, &base_ref(&unsigned), &narrow, git::ZERO, "test").unwrap();
        assert_eq!(plan_of(&unsigned)[0].publish.as_ref().unwrap().sign, ["a"], "signing less: main before's");
        let other_steps = write("a", "a", "echo six");
        git::update_ref(&repo, &base_ref(&other_steps), &narrow, git::ZERO, "test").unwrap();
        assert_eq!(plan_of(&other_steps)[0].steps[0].run, "echo five", "steps changed too: main before's");
    }

    #[test]
    fn annotations_are_checked_capped_and_kept_per_job_on_the_commit() {
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("1-ci.lint.log");
        std::fs::create_dir_all(out_dir(&log)).unwrap();
        let lines = [
            r#"{"level":"error","gate":"clippy","file":"src/a.rs","line":3,"title":"unused","message":"```rust\nlet x = 1;\n```"}"#,
            r#"{"level":"fatal","message":"m"}"#,
            r#"{"level":"notice","file":"../etc/passwd","message":"m"}"#,
            r#"{"level":"warning","line":0,"message":"m"}"#,
            "not json",
            "",
            r#"{"level":"notice","message":"plain"}"#,
        ];
        std::fs::write(out_dir(&log).join("annotations.jsonl"), lines.join("\n")).unwrap();
        let (kept, wrong) = job_annotations(&log);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0]["file"], "src/a.rs");
        assert_eq!(kept[0]["line"], 3);
        assert_eq!(wrong.len(), 4, "{wrong:?}");
        assert!(wrong[0].starts_with("line 2: level") && wrong[1].starts_with("line 3: file") && wrong[3].starts_with("line 5: not JSON"), "{wrong:?}");
        // Past the cap the rest are dropped, saying so.
        let many: Vec<String> = (0..ANNOTATIONS_MAX + 5).map(|_| r#"{"level":"notice","message":"m"}"#.to_string()).collect();
        std::fs::write(out_dir(&log).join("annotations.jsonl"), many.join("\n")).unwrap();
        let (kept, wrong) = job_annotations(&log);
        assert_eq!(kept.len(), ANNOTATIONS_MAX);
        assert!(wrong[0].contains("dropped"), "{wrong:?}");
        // Stored per job beside the others; a job with none clears its own.
        let repo = t.path().join("r.git");
        assert!(Command::new("git").args(["init", "-q", "--bare"]).arg(&repo).status().unwrap().success());
        let w = t.path().join("w");
        assert!(Command::new("git").args(["clone", "-q"]).arg(&repo).arg(&w).status().unwrap().success());
        assert!(Command::new("git").arg("-C").arg(&w).args(["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-q", "--allow-empty", "-m", "x"]).status().unwrap().success());
        assert!(Command::new("git").arg("-C").arg(&w).args(["push", "-q", "origin", "HEAD:refs/heads/main"]).status().unwrap().success());
        let sha = git::resolve(&repo, "refs/heads/main").unwrap().unwrap();
        let a = vec![serde_json::json!({"level": "error", "message": "m"})];
        store_annotations(&repo, &sha, "ci/lint", 1, &a).unwrap();
        store_annotations(&repo, &sha, "ci/test", 1, &a).unwrap();
        store_annotations(&repo, &sha, "ci/lint", 2, &[]).unwrap();
        let note: serde_json::Value = serde_json::from_str(&git::note_show(&repo, ANNOTATION_NOTES, &sha).unwrap().unwrap()).unwrap();
        assert_eq!(note.as_object().unwrap().keys().collect::<Vec<_>>(), ["ci/test"]);
    }

    #[test]
    fn a_nextest_flaky_testcase_becomes_a_warning_not_a_failure_annotation() {
        // mf-wqy.1: nextest's <flakyFailure> on a testcase that finally passed is a warning,
        // with the test, its file:line and failed attempts; it is not a failure annotation.
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("1-ci.test.log");
        std::fs::create_dir_all(out_dir(&log)).unwrap();
        std::fs::write(out_dir(&log).join("junit.xml"), r#"<?xml version="1.0"?>
<testsuite name="pkg"><testcase name="tests::flaky" classname="pkg" timestamp="2026-12-17T09:05:06Z" time="0.03">
<flakyFailure message="panicked" type="test failure with exit code 101">thread &apos;tests::flaky&apos; panicked at src/lib.rs:8:9:
first attempt fails</flakyFailure></testcase>
<testcase name="tests::passes" classname="pkg" time="0.01"/></testsuite>"#).unwrap();
        let (ann, warnings, wrong) = job_annotations_with_warnings(&log);
        assert!(ann.is_empty(), "a passed-on-retry test is not a failure annotation: {ann:?}");
        assert!(wrong.is_empty(), "{wrong:?}");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let w = &warnings[0];
        assert_eq!((w.kind.as_str(), w.test.as_str(), w.retries, w.count), ("flaky", "tests::flaky", 1, None));
        assert_eq!((w.file.as_deref(), w.line), (Some("src/lib.rs"), Some(8)), "file:line, not the column: {w:?}");
        // A testcase with a failure and a flaky attempt is still a failure, not a warning.
        let log2 = t.path().join("2-ci.test.log");
        std::fs::create_dir_all(out_dir(&log2)).unwrap();
        std::fs::write(out_dir(&log2).join("junit.xml"), r#"<testsuite><testcase name="tests::still_fails"><flakyFailure>x</flakyFailure><failure message="no">failed</failure></testcase></testsuite>"#).unwrap();
        let (ann, warnings, _) = job_annotations_with_warnings(&log2);
        assert_eq!(ann.len(), 1);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn a_jobs_junit_report_becomes_failure_annotations() {
        // mf-i1t: nextest/cargo2junit's failed testcases become annotations by themselves: name,
        // file:line where the report has it (or finds it), and the failure's first lines.
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("1-ci.test.log");
        std::fs::create_dir_all(out_dir(&log).join("nested")).unwrap();
        std::fs::write(out_dir(&log).join("junit.xml"), r#"<?xml version="1.0"?>
<testsuites><testsuite name="test"><testcase name="a::passes" classname="a" file="src/a.rs" line="3"/>
<testcase name="b::fails" classname="b" file="src/b.rs" line="42"><failure message="assertion failed">thread 'b::fails' panicked at src/b.rs:42:
left: 1
right: 2</failure></testcase>
<testcase name="c::errors"><error>src/c.rs:7: boom</error></testcase>
</testsuite></testsuites>"#).unwrap();
        let (kept, wrong) = job_annotations(&log);
        assert!(wrong.is_empty(), "{wrong:?}");
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert_eq!((kept[0]["file"].as_str(), kept[0]["line"].as_u64()), (Some("src/b.rs"), Some(42)));
        assert!(kept[0]["message"].as_str().unwrap().starts_with("test b::fails failed at src/b.rs:42:"), "{:?}", kept[0]);
        assert!(kept[0]["message"].as_str().unwrap().contains("left: 1"), "{:?}", kept[0]);
        // No file attribute: the text's `src/c.rs:7` is the place.
        assert_eq!((kept[1]["file"].as_str(), kept[1]["line"].as_u64()), (Some("src/c.rs"), Some(7)));
        assert_eq!(kept[1]["title"], "test c::errors failed");
        // A report under a directory is read too.
        let nested = t.path().join("2-ci.other.log");
        std::fs::create_dir_all(out_dir(&nested).join("report")).unwrap();
        std::fs::write(out_dir(&nested).join("report/junit.xml"), r#"<testsuite><testcase name="d" file="d.rs" line="9"><failure>nope</failure></testcase></testsuite>"#).unwrap();
        assert_eq!(junit_annotations(&nested).0.len(), 1);
    }

    #[test]
    fn a_summarys_line_is_its_first_heading_as_plain_text() {
        assert_eq!(one_line("intro\n\n## **3** tests `failed`\nmore").as_deref(), Some("3 tests failed"));
        assert_eq!(one_line("```\ncode\n```\nplain [link](https://x.example) and ![img](y.png)").as_deref(), Some("code"));
        assert_eq!(one_line("plain [link](https://x.example) <b>bold</b>").as_deref(), Some("plain link bold"));
        assert_eq!(one_line("\n\n"), None);
        let long = format!("# {}", "x".repeat(300));
        assert_eq!(one_line(&long).unwrap().chars().count(), 201);
        // Cut to 64 KiB in place, saying so; the line comes from what's left.
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("1-ci.test.log");
        std::fs::create_dir_all(out_dir(&log)).unwrap();
        std::fs::write(out_dir(&log).join("summary.md"), format!("# Big\n{}", "é".repeat(SUMMARY_MAX))).unwrap();
        assert_eq!(job_summary(&log).as_deref(), Some("Big"));
        let kept = std::fs::read_to_string(out_dir(&log).join("summary.md")).unwrap();
        assert!(kept.len() < SUMMARY_MAX + 200 && kept.ends_with("over 64 KiB)*\n"), "{}", kept.len());
        assert_eq!(job_summary(&t.path().join("2-ci.none.log")), None);
    }

    #[test]
    fn mf_out_keeps_plain_files_refuses_links_and_drops_everything_over_the_caps() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("out"), t.path().join("kept"));
        std::fs::create_dir_all(src.join("reports")).unwrap();
        std::fs::write(src.join("summary.md"), "# ok").unwrap();
        std::fs::write(src.join("reports/a.xml"), "<a/>").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", src.join("passwd")).unwrap();
        std::fs::write(t.path().join("elsewhere"), "x").unwrap();
        std::fs::hard_link(t.path().join("elsewhere"), src.join("linked")).unwrap();
        match collect_out(&src, &dest).unwrap() {
            OutKept::Kept { files, bytes, refused } => {
                assert_eq!((files, bytes), (2, 8));
                assert_eq!(refused, ["linked", "passwd"]);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(std::fs::read_to_string(dest.join("reports/a.xml")).unwrap(), "<a/>");
        assert!(!dest.join("passwd").exists() && !dest.join("linked").exists());
        // Empty: nothing to say.
        let empty = t.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert_eq!(collect_out(&empty, &t.path().join("e2")).unwrap(), OutKept::Empty);
        assert_eq!(OutKept::Empty.say(), None);
        // Over the file count: nothing kept, and why.
        let many = t.path().join("many");
        std::fs::create_dir(&many).unwrap();
        for i in 0..=OUT_MAX_FILES {
            std::fs::write(many.join(i.to_string()), "").unwrap();
        }
        let k = collect_out(&many, &t.path().join("m2")).unwrap();
        assert!(matches!(&k, OutKept::Dropped(w) if w.contains("files")), "{k:?}");
        assert!(!t.path().join("m2").exists());
        assert!(k.say().unwrap().contains("kept nothing"));
    }

    #[test]
    fn mf_out_from_a_box_is_unpacked_only_when_it_holds_plain_files() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        std::fs::create_dir_all(src.join("d")).unwrap();
        std::fs::write(src.join("d/f"), "hi").unwrap();
        let tar = |name: &str, extra: &dyn Fn(&Path)| {
            extra(&src);
            let p = t.path().join(name);
            assert!(Command::new("tar").arg("-C").arg(&src).arg("-cf").arg(&p).arg(".").status().unwrap().success());
            p
        };
        let good = tar("good.tar", &|_| {});
        let k = unpack_out(&good, &t.path().join("s1"), &t.path().join("k1")).unwrap();
        assert!(matches!(k, OutKept::Kept { files: 1, bytes: 2, .. }), "{k:?}");
        assert_eq!(std::fs::read_to_string(t.path().join("k1/d/f")).unwrap(), "hi");
        // A symlink in the archive refuses all of it: nothing is unpacked through it.
        let bad = tar("bad.tar", &|s| std::os::unix::fs::symlink("/etc", s.join("etc")).unwrap());
        let k = unpack_out(&bad, &t.path().join("s2"), &t.path().join("k2")).unwrap();
        assert!(matches!(&k, OutKept::Dropped(w) if w.contains("symlinks")), "{k:?}");
        assert!(!t.path().join("s2").exists() && !t.path().join("k2").exists());
    }

    #[test]
    fn a_box_sends_its_mf_out_whatever_its_status() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let sent = t.path().join("sent.tar");
        std::fs::write(bin.join("curl"), format!("#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = -T ] && cp \"$2\" {}; shift; done\n", sent.display())).unwrap();
        Command::new("chmod").arg("+x").arg(bin.join("curl")).status().unwrap();
        for (exit, publish) in [("3", false), ("0", true)] {
            let b = t.path().join(format!("box-{exit}"));
            std::fs::create_dir_all(b.join("work/dist")).unwrap();
            std::fs::write(b.join("work/dist/a"), "a").unwrap();
            std::fs::write(b.join("job.sh"), format!("echo report > \"$MF_OUT/r.txt\"\nexit {exit}\n")).unwrap();
            let dir = b.display().to_string();
            let mut script = box_prelude_in(&BTreeMap::new(), &dir, &[], &[]);
            if publish {
                script = with_publish_upload(&script, &dir, &["dist/a".to_string()]);
            }
            let script = with_out_upload(&script, &dir);
            std::fs::remove_file(&sent).ok();
            let o = Command::new("bash").arg("-c").arg(&script).env("MF_FEED", "http://feed").env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
            assert_eq!(o.status.code(), Some(exit.parse().unwrap()), "{}", String::from_utf8_lossy(&o.stderr));
            let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&sent).output().unwrap().stdout).unwrap();
            assert!(listed.lines().any(|l| l == "./r.txt"), "{listed}");
        }
    }

    #[test]
    fn a_job_box_sends_what_it_publishes_only_when_it_passes() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let sent = t.path().join("sent.tar");
        std::fs::write(bin.join("curl"), format!("#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = -T ] && cp \"$2\" {}; shift; done\n", sent.display())).unwrap();
        Command::new("chmod").arg("+x").arg(bin.join("curl")).status().unwrap();
        let run = |exit: &str, pats: &[&str]| {
            let b = t.path().join(format!("box-{exit}-{}", pats.len()));
            std::fs::create_dir_all(b.join("work/dist")).unwrap();
            std::fs::write(b.join("work/dist/a.tar.gz"), "a").unwrap();
            std::fs::write(b.join("work/dist/a.tar.gz.sha256"), "h").unwrap();
            std::fs::write(b.join("work/dist/other"), "o").unwrap();
            std::fs::write(b.join("job.sh"), format!("exit {exit}\n")).unwrap();
            let pats: Vec<String> = pats.iter().map(|s| s.to_string()).collect();
            let script = with_publish_upload(&box_prelude_in(&BTreeMap::new(), &b.display().to_string(), &[], &[]), &b.display().to_string(), &pats);
            std::fs::remove_file(&sent).ok();
            let o = Command::new("bash").arg("-c").arg(&script).env("MF_FEED", "http://feed").env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
            (o.status.code(), String::from_utf8_lossy(&o.stderr).to_string())
        };
        let (code, _) = run("0", &["dist/*.tar.gz", "dist/*.sha256"]);
        assert_eq!(code, Some(0));
        let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&sent).output().unwrap().stdout).unwrap();
        let mut names: Vec<&str> = listed.lines().collect();
        names.sort();
        assert_eq!(names, ["dist/a.tar.gz", "dist/a.tar.gz.sha256"], "only what the patterns match");
        // A failed job sends nothing and keeps its exit code.
        let (code, _) = run("3", &["dist/*.tar.gz"]);
        assert_eq!(code, Some(3));
        assert!(!sent.exists());
        // A pattern that matches nothing fails the job.
        let (code, err) = run("0", &["dist/*.zip"]);
        assert_eq!(code, Some(96), "{err}");
        assert!(err.contains("dist/*.zip matched no file"), "{err}");
    }

    #[test]
    fn publish_matches_needs_every_pattern_and_distinct_names() {
        let d = tempfile::tempdir().unwrap();
        for f in ["dist/a.tar.gz", "dist/a.tar.gz.sha256", "x/a.tar.gz"] {
            std::fs::create_dir_all(d.path().join(f).parent().unwrap()).unwrap();
            std::fs::write(d.path().join(f), "z").unwrap();
        }
        let got = publish_matches(d.path(), &["dist/*.tar.gz".into(), "dist/*.sha256".into()]).unwrap();
        assert_eq!(got.iter().map(|(r, _)| r.as_str()).collect::<Vec<_>>(), ["dist/a.tar.gz", "dist/a.tar.gz.sha256"]);
        assert!(format!("{:#}", publish_matches(d.path(), &["dist/*.zip".into()]).unwrap_err()).contains("matched no file"));
        assert!(format!("{:#}", publish_matches(d.path(), &["dist/*.tar.gz".into(), "x/*.tar.gz".into()]).unwrap_err()).contains("two files named a.tar.gz"));
    }


    fn fetch_cfg(seed: &Path) -> ci_spawn::Fetch {
        ci_spawn::Fetch {
            reach: vec!["index.crates.io".into(), "static.crates.io".into()],
            memory: "1g".into(),
            cpus: 1,
            timeout: Duration::from_secs(60),
            seed: seed.to_path_buf(),
            skip: vec!["experiments/".into()],
        }
    }

    fn repo_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| assert!(Command::new("git").arg("-C").arg(d.path()).args(args).output().unwrap().status.success());
        run(&["init", "-q"]);
        for (f, body) in files {
            let p = d.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        run(&["add", "-A"]);
        d
    }

    #[test]
    fn a_fetch_payload_holds_manifests_and_empty_stand_ins_only() {
        let w = repo_with(&[
            ("Cargo.toml", "[workspace]\n"),
            ("Cargo.lock", "# lock\n"),
            ("rust-toolchain.toml", "[toolchain]\n"),
            (".cargo/config.toml", "[net]\n"),
            ("crates/a/Cargo.toml", "[package]\n"),
            ("crates/a/src/lib.rs", "pub fn secret_code() {}\n"),
            ("crates/a/benches/b.rs", "fn main() {}\n"),
            ("fuzz/Cargo.lock", "# lock\n"),
            ("experiments/x/Cargo.lock", "# lock\n"),
            ("README.md", "words\n"),
        ]);
        let out = tempfile::tempdir().unwrap();
        let locks = fetch_payload(w.path(), out.path(), &fetch_cfg(Path::new("/nonexistent"))).unwrap().locks;
        assert_eq!(locks, 2, "the root's and fuzz/'s, not experiments/'s");
        let src = out.path().join("src");
        for f in ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo/config.toml", "crates/a/Cargo.toml", "fuzz/Cargo.lock"] {
            assert!(src.join(f).is_file(), "{f}");
        }
        assert_eq!(std::fs::read_to_string(src.join("crates/a/src/lib.rs")).unwrap(), "", "a stand-in, not the source");
        assert_eq!(std::fs::read_to_string(src.join("crates/a/benches/b.rs")).unwrap(), "");
        assert!(!src.join("README.md").exists(), "nothing else");
        let run = std::fs::read_to_string(out.path().join("run.sh")).unwrap();
        assert!(run.contains("-not -path './experiments/*'") && run.contains("cargo fetch --locked"), "{run}");
    }

    #[test]
    fn a_fetch_box_sends_only_what_it_downloaded_and_a_job_box_adds_it_beside_the_images() {
        let t = tempfile::tempdir().unwrap();
        // The image's registry: one crate and an index entry.
        let seed = t.path().join("seed");
        std::fs::create_dir_all(seed.join("cache/reg")).unwrap();
        std::fs::write(seed.join("cache/reg/old-1.0.crate"), "old").unwrap();
        std::fs::create_dir_all(seed.join("index/reg/.cache")).unwrap();
        std::fs::write(seed.join("index/reg/.cache/old"), "i").unwrap();
        let w = repo_with(&[("Cargo.toml", "[package]\n"), ("Cargo.lock", "# lock\n"), ("src/main.rs", "fn main() {}\n")]);
        let boxdir = t.path().join("fetch");
        fetch_payload(w.path(), &boxdir, &fetch_cfg(&seed)).unwrap();
        // Stand-ins: a cargo that "downloads" one crate and touches the index, a curl that keeps the upload.
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("cargo"), "#!/bin/sh\nmkdir -p \"$CARGO_HOME/registry/cache/reg\"\necho new > \"$CARGO_HOME/registry/cache/reg/new-2.0.crate\"\necho i > \"$CARGO_HOME/registry/index/reg/.cache/new\"\n").unwrap();
        let sent = t.path().join("sent.tar");
        std::fs::write(bin.join("curl"), format!("#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = -T ] && cp \"$2\" {}; shift; done\n", sent.display())).unwrap();
        for f in ["cargo", "curl"] {
            Command::new("chmod").arg("+x").arg(bin.join(f)).status().unwrap();
        }
        let o = Command::new("bash").arg(boxdir.join("run.sh")).env("MF_BOX", &boxdir).env("MF_FEED", "http://feed")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
        assert!(o.status.success(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        assert!(String::from_utf8_lossy(&o.stdout).contains("1 crate(s) fetched"), "{}", String::from_utf8_lossy(&o.stdout));
        let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&sent).output().unwrap().stdout).unwrap();
        let mut names: Vec<&str> = listed.lines().collect();
        names.sort();
        assert_eq!(names, ["registry/cache/reg/new-2.0.crate", "registry/index/reg/.cache/new"], "only what's new");

        // The job's box: its cache bound read-only from the image, the fetched crates beside it.
        let job = t.path().join("job");
        std::fs::create_dir_all(job.join("work")).unwrap();
        std::fs::copy(&sent, job.join(FETCHED)).unwrap();
        std::fs::write(job.join("job.sh"), "ls \"$CARGO_HOME/registry/cache/reg\"; cat \"$CARGO_HOME/registry/index/reg/.cache/new\"\n").unwrap();
        let home = t.path().join("home");
        let mut env = BTreeMap::new();
        env.insert("CARGO_HOME".to_string(), home.display().to_string());
        let prelude = box_prelude_in(&env, &job.display().to_string(), &[(seed.join("cache"), home.join("registry/cache"))], &[(seed.join("index"), home.join("registry/index"))]);
        let o = Command::new("bash").arg("-c").arg(&prelude).output().unwrap();
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success() && out.contains("new-2.0.crate") && out.contains("old-1.0.crate") && out.contains('i'), "{out}{}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(std::fs::read_to_string(seed.join("cache/reg/old-1.0.crate")).unwrap(), "old", "the image's cache is untouched");
        assert!(!seed.join("cache/reg/new-2.0.crate").exists(), "nothing written into the image's cache");
    }

    #[test]
    fn a_fetch_box_fetches_npm_packages_and_a_job_box_gets_them_as_its_npm_cache() {
        // mf-xxc: a web project's package-lock.json, fetched into an npm cache the job reads offline.
        let t = tempfile::tempdir().unwrap();
        let seed = t.path().join("seed"); // an image with no cargo registry
        let w = repo_with(&[("package.json", "{}\n"), ("package-lock.json", "{}\n"), ("node_modules/x/package.json", "{}\n"), ("src/a.js", "x\n")]);
        let boxdir = t.path().join("fetch");
        assert_eq!(fetch_payload(w.path(), &boxdir, &fetch_cfg(&seed)).unwrap().locks, 1, "one lockfile");
        assert!(boxdir.join("src/package-lock.json").is_file() && boxdir.join("src/package.json").is_file());
        assert!(!boxdir.join("src/node_modules").exists() && !boxdir.join("src/src/a.js").exists(), "manifests only");
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // npm ci --cache <dir>: "downloads" one package into the cache.
        std::fs::write(bin.join("npm"), "#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = --cache ] && c=$2; shift; done\nmkdir -p \"$c/_cacache\" && echo pkg > \"$c/_cacache/lit\"\n").unwrap();
        let sent = t.path().join("sent.tar");
        std::fs::write(bin.join("curl"), format!("#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = -T ] && cp \"$2\" {}; shift; done\n", sent.display())).unwrap();
        for f in ["npm", "curl"] {
            Command::new("chmod").arg("+x").arg(bin.join(f)).status().unwrap();
        }
        let o = Command::new("bash").arg(boxdir.join("run.sh")).env("MF_BOX", &boxdir).env("MF_FEED", "http://feed")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
        assert!(o.status.success(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&sent).output().unwrap().stdout).unwrap();
        assert!(listed.lines().any(|l| l == ".npm-cache/_cacache/lit"), "{listed}");
        // The job's box: the packages in its npm cache, with no CARGO_HOME needed for them.
        let job = t.path().join("job");
        std::fs::create_dir_all(job.join("work")).unwrap();
        std::fs::copy(&sent, job.join(FETCHED)).unwrap();
        std::fs::write(job.join("job.sh"), "cat \"$npm_config_cache/_cacache/lit\"\n").unwrap();
        let mut env = BTreeMap::new();
        env.insert("npm_config_cache".to_string(), t.path().join("npmc").display().to_string());
        let prelude = box_prelude_in(&env, &job.display().to_string(), &[], &[]);
        let o = Command::new("bash").arg("-c").arg(&prelude).output().unwrap();
        assert!(o.status.success() && String::from_utf8_lossy(&o.stdout).contains("pkg"), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    }

    #[test]
    fn a_job_whose_npm_cache_is_read_only_gets_the_fetched_packages_in_one_of_its_own() {
        // CI's image sets npm_config_cache to /opt/npm-cache, read-only in a box unless the profile
        // copies it somewhere writable: wicket's ci/checks (wicket-small) unpacked the fetched
        // packages onto it and failed on every run. They go to $HOME/.npm-cache, and npm is told.
        if String::from_utf8_lossy(&Command::new("id").arg("-u").output().unwrap().stdout).trim() == "0" {
            eprintln!("SKIP: root writes a read-only directory anyway");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let stage = t.path().join("stage");
        std::fs::create_dir_all(stage.join(".npm-cache/_cacache")).unwrap();
        std::fs::write(stage.join(".npm-cache/_cacache/lit"), "pkg\n").unwrap();
        let job = t.path().join("job");
        std::fs::create_dir_all(job.join("work")).unwrap();
        assert!(Command::new("tar").arg("-cf").arg(job.join(FETCHED)).arg("-C").arg(&stage).arg(".npm-cache").status().unwrap().success());
        let ro = t.path().join("image-npm-cache");
        std::fs::create_dir_all(&ro).unwrap();
        Command::new("chmod").arg("555").arg(&ro).status().unwrap();
        let home = t.path().join("home");
        std::fs::write(job.join("job.sh"), "echo \"cache=$npm_config_cache\"; cat \"$npm_config_cache/_cacache/lit\"\n").unwrap();
        let mut env = BTreeMap::new();
        env.insert("npm_config_cache".to_string(), ro.display().to_string());
        env.insert("HOME".to_string(), home.display().to_string());
        let prelude = box_prelude_in(&env, &job.display().to_string(), &[], &[]);
        let o = Command::new("bash").arg("-c").arg(&prelude).output().unwrap();
        Command::new("chmod").arg("755").arg(&ro).status().unwrap();
        let out = String::from_utf8_lossy(&o.stdout).to_string();
        assert!(o.status.success() && out.contains("pkg"), "{out}{}", String::from_utf8_lossy(&o.stderr));
        assert!(out.contains(&format!("cache={}/.npm-cache", home.display())), "npm reads the job's own cache: {out}");
        assert!(std::fs::read_dir(&ro).unwrap().next().is_none(), "the image's cache is untouched");
    }

    #[test]
    fn a_fetch_box_that_ends_without_a_status_is_retried_on_another_node() {
        // mf-30k: the fetch box before a job goes through the same retry, so a node that can't
        // start it (or whose image/downloads fail) doesn't end the job as a test failure.
        use crate::ci_spawn::{BoxPlan, box_gateway};
        let root = tempfile::tempdir().unwrap();
        let t = tempfile::tempdir().unwrap();
        let w = repo_with(&[("package-lock.json", "{}\n")]);
        let boxdir = t.path().join("box");
        std::fs::create_dir_all(&boxdir).unwrap();
        let log = t.path().join("log");
        std::fs::write(&log, "").unwrap();
        let f = fetch_cfg(&t.path().join("seed"));
        let feed = ci_spawn::Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, t.path().join("boxes"), [BoxPlan { spawn: Some("n1"), end: Some("n1"), fails: true }, BoxPlan { spawn: Some("n2"), end: Some("n2"), fails: true }]);
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: Some(f.clone()), git: Default::default() };
        feed.offer_to_children(&r.gateway).unwrap();
        let profile = Profile { timeout: Duration::from_secs(60), ro_binds: vec![], overlays: vec![], env: BTreeMap::new(), boxed: BoxSpec { image: None, memory: "1g".into(), cpus: 1 }, fetch: true, runner: None, warm: None, prefer: vec![], only: vec![] };
        let out = fetch_crates(&r, &f, &feed, w.path(), &boxdir, &profile, "wf/job", 7, &log, root.path()).unwrap();
        assert!(matches!(out, Some(Outcome::BoxFailed(-1))), "a second fetch box that ends too ends the job");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("retried on n1: its fetch box ended without a status"), "{text}");
        assert!(text.contains("fetching crates or npm packages failed"), "{text}");
        let a = asks.lock().unwrap();
        assert_eq!(a.len(), 2, "one retry, not more: {:?}", *a);
        assert!(a[1].0.iter().any(|n| n == "n1"), "the retry avoids the node that failed: {:?}", a[1]);
    }

    /// Waits for a test's event, with a generous bound: no sleep decides that it happened.
    fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(v) = f() {
                return v;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A run in flight at a stopped mf whose box wicket still runs (mf-vgm): a running note, a
    /// claim by the old worker, and a box started through the real feed with its record in store.
    /// Its thread stops just after the record is written, as the old process did.
    fn old_box(f: &crate::testfx::Fx, feed: &'static ci_spawn::Feed, gateway: &str, sha: &str, run: u64, childdir: &Path, script: &str) -> (tempfile::TempDir, std::thread::JoinHandle<()>) {
        let git_ref = "refs/heads/agent/mf-vgm";
        let started = chrono::Utc::now().to_rfc3339();
        f.note_on(sha, git_ref, "running", run, &started);
        let mut note = f.forge.ci_note(&f.bare, sha).unwrap().unwrap();
        note.jobs[0].status = "running".into();
        note.jobs[0].started = Some(started.clone());
        note.worker = Some("old:gone".into());
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let job = crate::hooks::Job { repo: "r".into(), git_ref: git_ref.into(), sha: sha.into(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![] };
        crate::hooks::spool_job(&f.forge.root.dir, &job).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spool_claim(&c, "old:gone", i64::MAX).unwrap().is_some(), "the old worker claimed the run");

        std::fs::create_dir_all(f.forge.root.work_dir()).unwrap();
        let holder = tempfile::Builder::new().prefix("mf-ci-old-").tempdir_in(f.forge.root.work_dir()).unwrap();
        let boxdir = holder.path().join("box");
        std::fs::create_dir_all(boxdir.join("work")).unwrap();
        std::fs::write(boxdir.join("work/file.txt"), "from the checkout\n").unwrap();
        std::fs::write(boxdir.join("job.sh"), script).unwrap();
        std::fs::write(boxdir.join("run.sh"), "cd \"$MF_BOX/work\"\nexec bash \"$MF_BOX/job.sh\"\n").unwrap();
        let log = log_file(&f.forge.root.logs_dir().join("r"), run, Some("ci/test"));
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let (root, gw, feed_port, sha) = (f.forge.root.dir.clone(), gateway.to_string(), feed.port, sha.to_string());
        let _ = childdir;
        ci_spawn::crash_next_spawn(&sha);
        let h = std::thread::spawn(move || {
            let r = SpawnRunner { gateway: gw, feed_port, start_timeout: Duration::from_secs(60), fetch: None, git: Default::default() };
            let c = ci_spawn::Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: ci_spawn::Nodes::default(), git: None, memory_reserve: None };
            ci_spawn::with_box_job(&root, "r", "refs/heads/agent/mf-vgm", &sha, run, "ci/test", || {
                let _ = ci_spawn::run(&r, feed, &c, &boxdir, &log, Duration::from_secs(60), None, None);
            });
        });
        (holder, h)
    }

    fn wait_for_record(root: &Path, sha: &str) -> crate::store::SpawnBox {
        wait_for("the old box's record", || {
            let c = crate::store::open(root).ok()?;
            crate::store::spawn_boxes(&c).ok()?.into_iter().find(|b| b.sha == sha)
        })
    }

    #[test]
    fn a_box_still_running_after_a_restart_is_adopted_and_its_job_ends_passed() {
        // mf-vgm: a deploy restarts mf; wicket still runs the job's box, and the new mf serves its
        // feed slot again instead of queuing the run. The box posts its output and exit after the
        // restart, and the job passes on them.
        drop(test_permit());
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, _run, _done) = crate::ci_spawn::restart_gateway(feed, children.path().to_path_buf());
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit_file("agent/mf-vgm", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let go = children.path().join("go");
        let script = format!("echo before-the-restart > \"$MF_BOX/started\"\nwhile [ ! -e {go} ]; do sleep 0.05; done\necho after-the-restart\nexit 0\n", go = go.display());
        let (holder, old) = old_box(&f, feed, &gw, &sha, 42, children.path(), &script);
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        // The record is the old process's, as a real restart finds it.
        record.worker = "old:gone".into();
        crate::store::spawn_box_add(&crate::store::open(&f.forge.root.dir).unwrap(), &record).unwrap();
        wait_for("the old box to fetch its payload and run", || children.path().join("started").exists().then_some(()));
        // The old process's feed state is gone; its port (and wicket's box) is not.
        feed.drop_slot(&record.secret);

        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        // The new mf has its slot now: what the box sends from here reaches it.
        std::fs::write(&go, "").unwrap();
        let note = wait_for("the adopted job's verdict", || {
            let n = f.forge.ci_note(&f.bare, &sha).ok().flatten()?;
            (n.status != "running" && n.status != "queued").then_some(n)
        });
        assert_eq!(note.status, "pass", "{note:?}");
        assert_eq!(note.jobs[0].status, "pass", "{note:?}");
        assert_eq!(note.jobs[0].summary.as_deref(), Some("exit 0"), "{note:?}");
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), note.run, Some("ci/test"))).unwrap();
        assert!(log.contains("after-the-restart"), "the output the box sent after the restart is kept: {log}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "the box's record goes when its job ends");
        assert_eq!(crate::store::spool_waiting(&c).unwrap().len(), 0, "the run's spool row goes, not queued again");
        drop(holder);
    }

    #[test]
    fn a_box_that_ended_before_the_restart_is_queued_again() {
        // mf-vgm: wicket says the box ended while mf was down and it never posted a status. The
        // restarted mf requeues the run as it did before adoption existed.
        drop(test_permit());
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, _run, done) = crate::ci_spawn::restart_gateway(feed, children.path().to_path_buf());
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit_file("agent/mf-vgm-ended", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let (holder, old) = old_box(&f, feed, &gw, &sha, 43, children.path(), "echo ended-before-the-restart\nexit 0\n");
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        record.worker = "old:gone".into();
        crate::store::spawn_box_add(&crate::store::open(&f.forge.root.dir).unwrap(), &record).unwrap();
        wait_for("the old box's process to end", || done.load(std::sync::atomic::Ordering::SeqCst).then_some(()));
        feed.drop_slot(&record.secret);

        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(note.status, "queued", "a run whose box ended meanwhile is queued again: {note:?}");
        assert_eq!(note.jobs[0].status, "queued", "{note:?}");
        assert_eq!(note.summary.as_deref(), Some(REQUEUED), "{note:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "the ended box's record goes");
        let waiting = crate::store::spool_waiting(&c).unwrap();
        assert!(waiting.iter().any(|j| j.repo == "r" && j.sha == sha), "the run waits in the spool again: {waiting:?}");
        drop(holder);
    }

    /// A gateway for one restart's box adoption: `children` names the boxes still running, and
    /// `expose` accepts the job feed offer.
    fn adoption_gateway(running: &[&'static str]) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let list = serde_json::Value::Array(running.iter().map(|r| serde_json::json!({ "run": r, "state": "running" })).collect()).to_string();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str().unwrap() {
                    "expose" => "exposed".to_string(),
                    "children" => list.clone(),
                    other => panic!("unexpected tool {other}"),
                };
                let resp = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        format!("http://127.0.0.1:{port}/mcp")
    }

    /// A restart gateway for a run with more than one box (mf-6ti): each spawn runs the real
    /// bootstrap with a run id of its own and `children` reports every spawned box as running.
    fn multi_restart_gateway(feed: &ci_spawn::Feed, base: PathBuf) -> (String, Arc<Mutex<Vec<String>>>) {
        let feed_port = feed.port;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let spawns: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let sp = spawns.clone();
        let base_id = format!("run_01testmulti{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0));
        std::thread::spawn(move || {
            let mut i = 0usize;
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let run = format!("{base_id}b{i}");
                        sp.lock().unwrap().push(run.clone());
                        let cmd: Vec<String> = v["params"]["arguments"]["command"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
                        let mut args = cmd[3..].to_vec();
                        let dir = base.join(format!("box{i}"));
                        std::fs::create_dir_all(&dir).unwrap();
                        args[4] = dir.display().to_string();
                        i += 1;
                        let mut child = Command::new("bash").arg("-c").arg(ci_spawn::BOOT).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                        std::thread::spawn(move || {
                            child.wait().unwrap();
                        });
                        format!("started {run} on node local")
                    }
                    "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                    "children" => {
                        let list: Vec<serde_json::Value> = sp.lock().unwrap().iter().map(|r| serde_json::json!({ "run": r, "state": "running" })).collect();
                        serde_json::Value::Array(list).to_string()
                    }
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(50));
                        "no message".into()
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), spawns)
    }

    #[allow(clippy::result_large_err)]
    fn feed_alive(feed: &ci_spawn::Feed, secret: &str) -> std::result::Result<ureq::Response, ureq::Error> {
        ureq::get(&format!("http://127.0.0.1:{}/job/{secret}/alive", feed.port)).call()
    }

    #[test]
    fn a_resumed_run_starts_its_waiting_job_as_a_new_box_and_stops_an_unadopted_one() {
        // mf-6ti: a run with one job box still running and another waiting for room is resumed:
        // the running box is adopted, the waiting job is started as a new box, and a box that
        // cannot be adopted (here a fetch box) is stopped with wicket.
        drop(test_permit());
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, spawns) = multi_restart_gateway(feed, children.path().to_path_buf());
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n  wait:\n    runs-on: default\n    steps:\n      - run: 'true'\n";
        let sha = f.commit_file("agent/mf-vgm", Some("main"), ".mf/workflows/ci.yml", workflow);
        let go = children.path().join("go");
        let script = format!("echo started > \"$MF_BOX/started\"\nwhile [ ! -e {go} ]; do sleep 0.05; done\necho after-the-restart\nexit 0\n", go = go.display());
        let (holder, old) = old_box(&f, feed, &gw, &sha, 42, children.path(), &script);
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        record.worker = "old:gone".into();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::spawn_box_add(&c, &record).unwrap();
        // A fetch box of the same run, still "running": it is not adopted and must be stopped.
        let fetch = crate::store::SpawnBox {
            secret: "old-fetch".into(),
            worker: "old:gone".into(),
            run_id: "run_old_fetch".into(),
            repo: "r".into(),
            git_ref: "refs/heads/agent/mf-vgm".into(),
            sha: sha.clone(),
            run: 42,
            job: "ci/test".into(),
            log: children.path().join("fetch.log").display().to_string(),
            timeout_s: 60,
            started: 1,
            dir: children.path().join("fetch-dir").display().to_string(),
            tarball: None,
            result: None,
            out: None,
            job_box: false,
        };
        crate::store::spawn_box_add(&c, &fetch).unwrap();
        drop(c);
        wait_for("the old box to fetch its payload and run", || children.path().join("box0/started").exists().then_some(()));
        feed.drop_slot(&record.secret);
        // The old note's second job was still waiting for room: running, with no box behind it.
        let started = chrono::Utc::now().to_rfc3339();
        let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 42, "sha": sha, "ref": "refs/heads/agent/mf-vgm", "started": started,
            "log": "mf ci log 42", "pushed_by": "alex", "worker": "old:gone",
            "jobs": [
                { "job": "ci/test", "runs_on": "default", "status": "running", "attempt": 1, "started": started },
                { "job": "ci/wait", "runs_on": "default", "status": "running", "attempt": 1, "started": started }
            ]
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let forge = Arc::new(Forge::new(f.forge.root.clone()));
        recover(&forge, chrono::Utc::now());
        assert!(matches!(feed_alive(feed, "old-fetch"), Err(ureq::Error::Status(410, _))), "the unadopted fetch box is told 410 by the feed");
        feed.drop_slot("old-fetch");
        // Let the adopted job finish: the waiting job was waiting for room, and gets a box of its
        // own once the permit is free.
        std::fs::write(&go, "").unwrap();
        let done = wait_for("the resumed run's verdict", || {
            let n = f.forge.ci_note(&f.bare, &sha).ok().flatten()?;
            (n.status != "running" && n.status != "queued").then_some(n)
        });
        assert_eq!(done.status, "pass", "{done:?}");
        assert_eq!((done.jobs[0].status.as_str(), done.jobs[1].status.as_str()), ("pass", "pass"), "{done:?}");
        assert_eq!(spawns.lock().unwrap().len(), 2, "only the waiting job got a new box: {:?}", *spawns.lock().unwrap());
        let log1 = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), 42, Some("ci/test"))).unwrap();
        assert!(log1.contains("adopted its job's box") && log1.contains("after-the-restart"), "{log1}");
        assert!(log_file(&f.forge.root.logs_dir().join("r"), 42, Some("ci/wait")).is_file(), "the waiting job's new box wrote its log");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "all records are gone once the run ends");
        drop(holder);
    }

    #[test]
    fn an_unadopted_box_is_told_410_and_ends_its_job() {
        // mf-6ti review: a box that is not adopted must really stop. The feed answers its own
        // `alive` polling with 410 (the mf-b5a watchdog path), so the running job ends; no wicket
        // tool called "stop" is used.
        drop(test_permit());
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        feed.offer_to_children("http://test/mcp").ok();
        let children = tempfile::tempdir().unwrap();
        let (gw, _spawns) = multi_restart_gateway(feed, children.path().to_path_buf());
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit("agent/mf-6ti-unadopted", Some("main"), "f");
        let script = "echo started > \"$MF_BOX/started\"\nwhile [ \"$(curl -s -o /dev/null -w '%{http_code}' --noproxy '*' \"$MF_FEED/alive\" 2>/dev/null)\" != 410 ]; do sleep 0.05; done\necho stopped > \"$MF_BOX/stopped\"\n";
        let (holder, old) = old_box(&f, feed, &gw, &sha, 42, children.path(), script);
        assert!(old.join().is_err(), "the old worker stopped after spawning its box");
        let mut record = wait_for_record(&f.forge.root.dir, &sha);
        record.worker = "old:gone".into();
        crate::store::spawn_box_add(&crate::store::open(&f.forge.root.dir).unwrap(), &record).unwrap();
        wait_for("the old box's job to start", || children.path().join("box0/started").exists().then_some(()));
        assert!(feed_alive(feed, &record.secret).is_ok(), "the box is alive before the restart");
        // The run concluded meanwhile, so its box is not adopted.
        let mut note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        note.status = "fail".into();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let (adoptions, _) = adopt_boxes(&f.forge, &[]);
        assert!(adoptions.is_empty(), "a finished run adopts no box");
        wait_for("the unadopted box's job to end after alive answered 410", || children.path().join("box0/stopped").exists().then_some(()));
        wait_for("the box to finish and post its exit", || (!children.path().join("box0/.mf-peak").exists()).then_some(()));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "the unadopted box's record is gone");
        drop(holder);
    }

    #[test]
    fn a_restart_adopts_running_boxes_while_other_jobs_wait_and_stops_the_rest() {
        // mf-6ti: a run with one job's box still running and another job still waiting for room
        // used to be queued whole; now the running box is adopted, the waiting job is left to be
        // started new by the resumed run, and any recorded box that isn't adopted is stopped.
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let gw = adoption_gateway(&["run_old_first", "run_old_fetch", "run_old_other"]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {}\nstart_timeout_s = 60\n",
                feed.port
            ),
        )
        .unwrap();
        let sha = f.commit("agent/mf-6ti", Some("main"), "f");
        let started = chrono::Utc::now().to_rfc3339();
        let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 42, "sha": sha, "ref": "refs/heads/agent/mf-6ti", "started": started,
            "log": "mf ci log 42", "pushed_by": "alex", "worker": "old:gone",
            "jobs": [
                { "job": "ci/first", "runs_on": "default", "status": "running", "attempt": 1, "started": started },
                { "job": "ci/second", "runs_on": "default", "status": "running", "attempt": 1, "started": started }
            ]
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let dirs = tempfile::tempdir().unwrap();
        let mk = |secret: &str, run_id: &str, job: &str, job_box: bool, run: i64| crate::store::SpawnBox {
            secret: secret.into(),
            worker: "old:gone".into(),
            run_id: run_id.into(),
            repo: "r".into(),
            git_ref: "refs/heads/agent/mf-6ti".into(),
            sha: sha.clone(),
            run,
            job: job.into(),
            log: dirs.path().join(format!("{secret}.log")).display().to_string(),
            timeout_s: 60,
            started: 1,
            dir: dirs.path().join(format!("{secret}-dir")).display().to_string(),
            tarball: None,
            result: None,
            out: None,
            job_box,
        };
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let first = mk("s1", "run_old_first", "ci/first", true, 42);
        crate::store::spawn_box_add(&c, &first).unwrap();
        // A fetch box of this run, and a job box of another run of the commit: neither is adopted.
        crate::store::spawn_box_add(&c, &mk("s2", "run_old_fetch", "ci/first", false, 42)).unwrap();
        crate::store::spawn_box_add(&c, &mk("s3", "run_old_other", "ci/first", true, 41)).unwrap();
        drop(c);

        let (adoptions, keep) = adopt_boxes(&f.forge, &[]);
        assert_eq!(adoptions.len(), 1, "the run is resumed, not queued whole");
        let a = &adoptions[0];
        assert_eq!(a.repo, "r");
        assert_eq!(a.sha, sha);
        assert_eq!(a.resume.boxes.keys().map(String::as_str).collect::<Vec<_>>(), ["ci/first"], "only the running job box is adopted; the waiting job starts new");
        assert_eq!(a.resume.boxes["ci/first"].secret, "s1");
        assert_eq!(keep, vec![PathBuf::from(&first.dir)], "only the adopted box's working directory is kept");
        for secret in ["s2", "s3"] {
            assert!(matches!(feed_alive(feed, secret), Err(ureq::Error::Status(410, _))), "unadopted box {secret} is told 410 by the feed");
        }
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let left: Vec<String> = crate::store::spawn_boxes(&c).unwrap().into_iter().map(|b| b.secret).collect();
        assert_eq!(left, ["s1"], "only the adopted box is still on record");
        feed.drop_slot("s2");
        feed.drop_slot("s3");
        let after = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(after.status, "running");
        assert_eq!(after.worker.as_deref(), Some(me()), "the resumed run belongs to this worker");
    }

    #[test]
    fn a_restart_cuts_off_a_job_waiting_for_room_however_often_and_it_still_runs_again() {
        // 2026-12-13: jobs waiting for room were cut off by each of a night's restarts; past
        // REQUEUE_MAX they ended as errors, though no box of theirs had run. Only a job whose box
        // started counts toward the cap.
        let f = crate::testfx::fx();
        let write = |branch: &str, box_started: Option<&str>| {
            let sha = f.commit(branch, Some("main"), branch.trim_start_matches("agent/"));
            let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({
                "status": "running", "run": 7, "sha": sha, "ref": format!("refs/heads/{branch}"), "started": "2000-01-01T00:00:00Z",
                "log": "mf ci log 7", "pushed_by": "alex",
                "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "running", "attempt": REQUEUE_MAX, "box_started": box_started }],
            }))
            .unwrap();
            f.forge.write_ci_note(&f.bare, &n).unwrap();
            sha
        };
        let waiting = write("agent/waiting", None);
        let ran = write("agent/ran", Some("2000-01-01T00:01:00Z"));
        interrupted(&f.forge, chrono::Utc::now(), &[]).unwrap();
        let w = f.forge.ci_note(&f.bare, &waiting).unwrap().unwrap();
        assert_eq!((w.status.as_str(), w.summary.as_deref()), ("queued", Some(REQUEUED)), "never had a box: queued again {w:?}");
        let r = f.forge.ci_note(&f.bare, &ran).unwrap().unwrap();
        assert_eq!(r.status, "error", "its box ran, cut off REQUEUE_MAX times: it ends {r:?}");
    }

    #[test]
    fn a_job_whose_setup_fails_twice_ends_as_mfs_own_error_in_its_summary_and_its_result() {
        // mf-cgr: mf's own setup failing twice is still mf's, never the job's. The summary says so
        // and the job's result says `mf_setup`, which the merge queue reads to test a candidate
        // again rather than drop it (2026-12-11: one packing failure dropped 69 wicket candidates).
        drop(crate::ci_spawn::test_permit());
        let f = crate::testfx::fx();
        // The process has one job feed, on one port; it's this test's [ci.spawn] feed_port.
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let (gw, asks) = crate::ci_spawn::box_gateway(feed, f.d.path().join("boxes"), [
            crate::ci_spawn::BoxPlan { spawn: Some("n1"), end: None, fails: false },
            crate::ci_spawn::BoxPlan { spawn: Some("n1"), end: None, fails: false },
        ]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n",
                port = feed.port
            ),
        )
        .unwrap();
        crate::ci_spawn::fail_packing(&f.forge.root.work_dir(), 2, "tar: ./.mf-fetched.tar: file changed as we read it");
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n";
        let sha = f.commit_file("agent/mf-cgr-setup", Some("main"), ".mf/workflows/ci.yml", workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-cgr-setup".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![] };
        run_commit(&f.forge, &job, None).unwrap();
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(note.status, "error", "{note:?}");
        let j = &note.jobs[0];
        let summary = j.summary.as_deref().unwrap_or_default();
        assert!(summary.starts_with("mf: packing the job: tar: "), "the summary says it is mf's: {summary}");
        assert_eq!(j.mf_setup, Some(true), "the result records that it is mf's: {j:?}");
        assert!(asks.lock().unwrap().is_empty(), "no box was ever spawned: the failure was mf's setup, before it");
        let log = std::fs::read_to_string(log_file(&f.forge.root.logs_dir().join("r"), note.run, Some("ci/test"))).unwrap();
        assert_eq!(log.matches("microforge: retried: mf's own setup failed").count(), 1, "retried once, then reported: {log}");
    }

    #[test]
    fn a_job_with_three_recorded_means_spawns_reserving_them_and_a_new_one_its_limit() {
        // mf-a0a review: the wiring, at execute's level: the reserve is looked up per (repo, job)
        // and goes into the spawn's zone.limits; a job with no history spawns without one.
        drop(crate::ci_spawn::test_permit());
        let f = crate::testfx::fx();
        let feed = ci_spawn::Feed::shared(0).unwrap();
        let (gw, asks) = crate::ci_spawn::box_gateway(feed, f.d.path().join("boxes"), [
            crate::ci_spawn::BoxPlan { spawn: Some("n1"), end: None, fails: false },
            crate::ci_spawn::BoxPlan { spawn: Some("n1"), end: None, fails: false },
        ]);
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"2g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {port}\nstart_timeout_s = 60\n",
                port = feed.port
            ),
        )
        .unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n";
        // Each commit's files differ, so neither run is answered from the other's result.
        let run = |branch: &str| {
            let sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", &format!("{workflow}# {branch}\n"));
            let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha, pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![] };
            run_commit(&f.forge, &job, None).unwrap();
        };
        run("agent/mf-a0a-cold");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        for i in 0..3 {
            crate::store::job_memory_add(&c, "r", "ci/test", 800, 10 + i).unwrap();
        }
        run("agent/mf-a0a-warm");
        let a = asks.lock().unwrap().clone();
        assert_eq!(a.first().map(|x| x.3.clone()), Some(None), "no history: it reserves its limit: {a:?}");
        assert_eq!(a.last().map(|x| x.3.clone()), Some(Some("1024m".to_string())), "three means of 800: 1000 up to 1024: {a:?}");
    }

    /// A profile with `fetch = true`, as `[ci]` and `[ci.profile.*]` give one.
    fn fetch_profile() -> Profile {
        Profile { timeout: Duration::from_secs(60), ro_binds: vec![], overlays: vec![], env: BTreeMap::new(), boxed: BoxSpec { image: None, memory: "1g".into(), cpus: 1 }, fetch: true, runner: None, warm: None, prefer: vec![], only: vec![] }
    }

    /// Stand-ins for what a fetch box's npm does: puts one package in its cache, or fails as it
    /// would at a registry that refused the download.
    fn fake_fetch_bin(dir: &Path, code: i32) -> PathBuf {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let body = format!(
            "#!/bin/sh\nif [ {code} -ne 0 ]; then echo 'npm: the registry refused the download' >&2; exit {code}; fi\nc=\nwhile [ $# -gt 0 ]; do [ \"$1\" = --cache ] && c=$2; shift; done\nmkdir -p \"$c/_cacache\" && echo pkg > \"$c/_cacache/lit\"\n"
        );
        std::fs::write(bin.join("npm"), body).unwrap();
        assert!(Command::new("chmod").arg("+x").arg(bin.join("npm")).status().unwrap().success());
        bin
    }

    /// One job's fetch of run `run`, through the same path a job's `execute` takes.
    #[allow(clippy::too_many_arguments)]
    fn a_fetch(gw: &str, feed: &ci_spawn::Feed, f: &ci_spawn::Fetch, work: &Path, boxdir: &Path, log: &Path, root: &Path, run: u64) -> Result<Option<Outcome>> {
        std::fs::create_dir_all(boxdir).unwrap();
        std::fs::write(log, "").unwrap();
        let r = SpawnRunner { gateway: gw.to_string(), feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: Some(f.clone()), git: Default::default() };
        feed.offer_to_children(&r.gateway).unwrap();
        fetch_crates(&r, f, feed, work, boxdir, &fetch_profile(), "wf/job", run, log, root)
    }

    /// The keys of the archives the data root keeps now.
    fn kept_keys(root: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(fetch_dir(root))
            .map(|d| {
                d.flatten()
                    .filter_map(|e| e.file_name().to_string_lossy().to_string().strip_suffix(".tar").map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    /// The key a checkout's lockfiles and this fetch make (mf-3i7).
    fn key_of(work: &Path, probe: &Path, f: &ci_spawn::Fetch) -> String {
        fetch_key(&fetch_payload(work, probe, f).unwrap(), &fetch_profile(), f)
    }

    /// Waits for `until` (an event another thread works towards), with a generous bound.
    fn until(what: &str, mut ok: impl FnMut() -> bool) {
        let t0 = Instant::now();
        while !ok() && t0.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(ok(), "waited {} s for {what}", t0.elapsed().as_secs());
    }

    #[test]
    fn a_job_gets_a_fetched_archive_of_its_own_never_a_link_to_the_caches() {
        // wk-gaox4: a hard link shares the cache's inode; another job linking or unlinking it moved
        // its change time while this job's packing read it, and tar failed ("file changed as we
        // read it"). Each job's and the cache's archive are separate files, each its only link.
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("fetched.tar");
        std::fs::write(&src, b"the crates").unwrap();
        let kept = keep_fetch(root.path(), "k", 7, &src).unwrap();
        let (a, b) = (root.path().join("a.tar"), root.path().join("b.tar"));
        take_fetch(&kept, &a).unwrap();
        take_fetch(&kept, &b).unwrap();
        for p in [&src, &kept, &a, &b] {
            assert_eq!(std::fs::metadata(p).unwrap().nlink(), 1, "{} is its only link", p.display());
        }
        let inode = |p: &Path| std::fs::metadata(p).unwrap().ino();
        assert!(inode(&kept) != inode(&src) && inode(&a) != inode(&kept) && inode(&b) != inode(&a));
        assert_eq!(std::fs::read(&a).unwrap(), b"the crates");
    }

    #[test]
    fn several_jobs_take_one_kept_fetch_at_once_and_pack() {
        // mf-1gy: mf-3i7's tests ran jobs one at a time. Several jobs of one run taking a kept
        // archive at once while each packs its box is what made wk-gaox4's hard link fail: tar
        // saw the shared inode's change time move and said "file changed as we read it".
        use std::os::unix::fs::MetadataExt;
        const JOBS: usize = 8;
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let bin = fake_fetch_bin(t.path(), 0);
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &bin, None);
        let f = fetch_cfg(&t.path().join("seed"));
        let w = repo_with(&[("package-lock.json", "{}\n")]);
        // One fetch run first, kept for the run's jobs behind it.
        a_fetch(&gw, &feed, &f, w.path(), &t.path().join("seedjob"), &t.path().join("seedjob.log"), root.path(), 7).unwrap();
        assert_eq!(spawns.lock().unwrap().len(), 1, "the seed fetch started one box");
        let key = kept_keys(root.path()).pop().expect("a kept fetch archive");
        let kept = fetch_dir(root.path()).join(format!("{key}.tar"));
        // Make the archive big enough that packing and siblings taking it overlap in time.
        let payload = t.path().join("payload");
        std::fs::create_dir_all(&payload).unwrap();
        std::fs::write(payload.join("crates"), vec![b'x'; 4 << 20]).unwrap();
        let big = t.path().join("big.tar");
        assert!(Command::new("tar").arg("-C").arg(&payload).args(["-cf"]).arg(&big).arg(".").status().unwrap().success());
        std::fs::rename(&big, &kept).unwrap();

        let barrier = std::sync::Barrier::new(JOBS);
        let gw = gw.as_str();
        let work = w.path();
        let rootp = root.path();
        let keptp = kept.as_path();
        let tdir = t.path();
        let results: Vec<(u64, u64)> = std::thread::scope(|sc| {
            let handles: Vec<_> = (0..JOBS)
                .map(|i| {
                    let (feed, f, barrier) = (&feed, &f, &barrier);
                    sc.spawn(move || {
                        let boxdir = tdir.join(format!("job{i}"));
                        let log = tdir.join(format!("job{i}.log"));
                        std::fs::create_dir_all(&boxdir).unwrap();
                        std::fs::write(boxdir.join("job.txt"), format!("job {i}\n")).unwrap();
                        barrier.wait();
                        let out = a_fetch(gw, feed, f, work, &boxdir, &log, rootp, 8).unwrap();
                        assert!(out.is_none(), "job {i} did not use the kept fetch");
                        let tarball = boxdir.with_extension("tar");
                        let packed = Command::new("tar").arg("-C").arg(&boxdir).arg("-cf").arg(&tarball).arg(".").output().unwrap();
                        assert!(packed.status.success(), "job {i} packing failed: {}", String::from_utf8_lossy(&packed.stderr));
                        let listed = Command::new("tar").arg("-tf").arg(&tarball).output().unwrap();
                        assert!(listed.status.success());
                        assert!(String::from_utf8_lossy(&listed.stdout).lines().any(|l| l.trim_start_matches("./") == FETCHED), "job {i}'s tar has the crates");
                        let m = std::fs::metadata(boxdir.join(FETCHED)).unwrap();
                        (m.ino(), m.nlink())
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(spawns.lock().unwrap().len(), 1, "the kept fetch serves all jobs: no new fetch box");
        let kept_ino = std::fs::metadata(keptp).unwrap().ino();
        let mut inodes = std::collections::HashSet::new();
        for (i, (ino, nlink)) in results.into_iter().enumerate() {
            assert_eq!(nlink, 1, "job {i}'s archive is its own file, not a link to the cache's");
            assert_ne!(ino, kept_ino, "job {i}'s archive is not the kept file");
            assert!(inodes.insert(ino), "job {i}'s archive has an inode of its own");
        }
        for i in 0..JOBS {
            let log = std::fs::read_to_string(tdir.join(format!("job{i}.log"))).unwrap();
            assert!(log.contains("crates from an earlier fetch (") && log.contains(", run 7)"), "job {i}: {log}");
        }
    }

    #[test]
    fn two_jobs_with_the_same_lockfiles_in_a_run_start_one_fetch_box() {
        // mf-3i7: a run's jobs read the same lockfiles. The first fetches; the next uses what it
        // fetched, so a job waits for room for its job's box only.
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let bin = fake_fetch_bin(t.path(), 0);
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &bin, None);
        let f = fetch_cfg(&t.path().join("seed"));
        let w = repo_with(&[("package.json", "{}\n"), ("package-lock.json", "{}\n")]);
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        a_fetch(&gw, &feed, &f, w.path(), &a, &t.path().join("a.log"), root.path(), 7).unwrap();
        a_fetch(&gw, &feed, &f, w.path(), &b, &t.path().join("b.log"), root.path(), 7).unwrap();
        let boxes = spawns.lock().unwrap().clone();
        assert_eq!(boxes.len(), 1, "one fetch box for the run: {boxes:?}");
        assert!(a.join(FETCHED).is_file() && b.join(FETCHED).is_file(), "both job boxes have the crates at {FETCHED}");
        let log = std::fs::read_to_string(t.path().join("b.log")).unwrap();
        assert!(log.contains("microforge: crates from an earlier fetch (") && log.contains(", run 7)"), "{log}");
    }

    #[test]
    fn a_second_run_with_the_same_lockfiles_starts_no_fetch_box() {
        // mf-3i7: what a passed fetch kept serves the next run of the same lockfiles, image and
        // fetch settings.
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let bin = fake_fetch_bin(t.path(), 0);
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &bin, None);
        let f = fetch_cfg(&t.path().join("seed"));
        let w = repo_with(&[("package-lock.json", "{}\n")]);
        a_fetch(&gw, &feed, &f, w.path(), &t.path().join("a"), &t.path().join("a.log"), root.path(), 7).unwrap();
        assert_eq!(spawns.lock().unwrap().len(), 1);
        a_fetch(&gw, &feed, &f, w.path(), &t.path().join("b"), &t.path().join("b.log"), root.path(), 8).unwrap();
        let boxes = spawns.lock().unwrap().clone();
        assert_eq!(boxes.len(), 1, "the second run starts no box: {boxes:?}");
        assert!(t.path().join("b").join(FETCHED).is_file(), "the earlier archive is in its box directory");
        let log = std::fs::read_to_string(t.path().join("b.log")).unwrap();
        assert!(log.contains("crates from an earlier fetch (") && log.contains(", run 7)"), "the run that fetched it: {log}");
    }

    #[test]
    fn a_changed_npmrc_starts_a_fetch_and_a_changed_source_file_does_not() {
        // mf-3i7: a registry in .npmrc changes what is fetched though the lockfile doesn't; a
        // source file (the box gets only an empty stand-in for it) never does.
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let bin = fake_fetch_bin(t.path(), 0);
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &bin, None);
        let f = fetch_cfg(&t.path().join("seed"));
        let lock = ("package-lock.json", "{\"v\":1}\n");
        let a = repo_with(&[lock, (".npmrc", "registry=https://a.example/\n"), ("src/main.rs", "fn main() {}\n")]);
        let b = repo_with(&[lock, (".npmrc", "registry=https://a.example/\n"), ("src/main.rs", "fn main() { println!(); }\n")]);
        let c = repo_with(&[lock, (".npmrc", "registry=https://b.example/\n"), ("src/main.rs", "fn main() {}\n")]);
        a_fetch(&gw, &feed, &f, a.path(), &t.path().join("a"), &t.path().join("a.log"), root.path(), 7).unwrap();
        a_fetch(&gw, &feed, &f, b.path(), &t.path().join("b"), &t.path().join("b.log"), root.path(), 8).unwrap();
        assert_eq!(spawns.lock().unwrap().len(), 1, "a changed source file reuses the archive");
        a_fetch(&gw, &feed, &f, c.path(), &t.path().join("c"), &t.path().join("c.log"), root.path(), 9).unwrap();
        assert_eq!(spawns.lock().unwrap().len(), 2, "a changed .npmrc is fetched anew");
    }

    #[test]
    fn a_changed_lockfile_starts_a_fetch_of_its_own() {
        // mf-3i7: the key is the lockfiles' contents, so a changed one is fetched, not answered
        // from the archive of the one before it.
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let bin = fake_fetch_bin(t.path(), 0);
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &bin, None);
        let f = fetch_cfg(&t.path().join("seed"));
        let old = repo_with(&[("package-lock.json", "{\"v\":1}\n")]);
        let new = repo_with(&[("package-lock.json", "{\"v\":2}\n")]);
        a_fetch(&gw, &feed, &f, old.path(), &t.path().join("a"), &t.path().join("a.log"), root.path(), 7).unwrap();
        a_fetch(&gw, &feed, &f, old.path(), &t.path().join("b"), &t.path().join("b.log"), root.path(), 7).unwrap();
        assert_eq!(spawns.lock().unwrap().len(), 1, "the old lockfiles' archive serves again");
        a_fetch(&gw, &feed, &f, new.path(), &t.path().join("c"), &t.path().join("c.log"), root.path(), 8).unwrap();
        let boxes = spawns.lock().unwrap().clone();
        assert_eq!(boxes.len(), 2, "the changed lockfile is fetched: {boxes:?}");
        let log = std::fs::read_to_string(t.path().join("c.log")).unwrap();
        assert!(!log.contains("crates from an earlier fetch"), "{log}");
        let keys = kept_keys(root.path());
        assert!(keys.contains(&key_of(old.path(), &t.path().join("p1"), &f)) && keys.contains(&key_of(new.path(), &t.path().join("p2"), &f)), "{keys:?}");
    }

    #[test]
    fn a_failed_fetch_is_neither_kept_nor_reused() {
        // mf-3i7: a box that failed kept nothing, so the next job of those lockfiles fetches
        // again rather than use an archive that isn't there.
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let f = fetch_cfg(&t.path().join("seed"));
        let good = repo_with(&[("package-lock.json", "{\"v\":1}\n")]);
        let bad = repo_with(&[("package-lock.json", "{\"v\":2}\n")]);
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &fake_fetch_bin(t.path(), 0), None);
        a_fetch(&gw, &feed, &f, good.path(), &t.path().join("a"), &t.path().join("a.log"), root.path(), 7).unwrap();
        assert_eq!(kept_keys(root.path()).len(), 1, "a passed fetch is kept");
        // This box's npm fails as its own (no network errors): no retry, and nothing to keep.
        let bad_bin = fake_fetch_bin(&t.path().join("bad"), 3);
        let (bad_gw, bad_spawns) = ci_spawn::passing_gateway(&feed, t.path().join("bad-boxes"), &bad_bin, None);
        let out = a_fetch(&bad_gw, &feed, &f, bad.path(), &t.path().join("b"), &t.path().join("b.log"), root.path(), 8).unwrap();
        let failed = matches!(out, Some(Outcome::BoxFailed(-1)));
        assert!(failed, "the job ends where its fetch failed");
        assert_eq!(bad_spawns.lock().unwrap().len(), 1, "a failure of the box's own isn't retried");
        let key_b = key_of(bad.path(), &t.path().join("p"), &f);
        assert!(!fetch_dir(root.path()).join(format!("{key_b}.tar")).exists(), "a failed fetch is never kept");
        a_fetch(&gw, &feed, &f, bad.path(), &t.path().join("c"), &t.path().join("c.log"), root.path(), 9).unwrap();
        let boxes = spawns.lock().unwrap().clone();
        assert_eq!(boxes.len(), 2, "the same lockfiles fetch again after the failure: {boxes:?}");
        assert!(fetch_dir(root.path()).join(format!("{key_b}.tar")).exists(), "and what passed is kept");
    }

    #[test]
    fn the_oldest_fetch_archive_goes_when_the_bound_is_passed() {
        // mf-3i7: a data root keeps FETCH_KEEP archives, newest; the oldest goes as one is kept,
        // and never from under a job whose box meanwhile uses it.
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let bin = fake_fetch_bin(t.path(), 0);
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &bin, None);
        let f = fetch_cfg(&t.path().join("seed"));
        let mut keys = vec![];
        for i in 0..FETCH_KEEP + 1 {
            let w = repo_with(&[("package-lock.json", &format!("{{\"v\":{i}}}\n"))]);
            keys.push(key_of(w.path(), &t.path().join(format!("probe{i}")), &f));
            a_fetch(&gw, &feed, &f, w.path(), &t.path().join(format!("job{i}")), &t.path().join(format!("job{i}.log")), root.path(), i as u64 + 1).unwrap();
        }
        assert_eq!(spawns.lock().unwrap().len(), FETCH_KEEP + 1, "each new lockfile fetches");
        let kept = kept_keys(root.path());
        assert_eq!(kept.len(), FETCH_KEEP, "the bound holds: {kept:?}");
        assert!(!kept.contains(&keys[0]), "the oldest went: {kept:?}");
        assert!(kept.contains(keys.last().unwrap()));
        // The first job's box directory still has its archive: the cache dropped its link, not
        // the job's.
        let first = t.path().join("job0").join(FETCHED);
        assert!(first.is_file(), "the job's own link to the archive stays");
        let listed = String::from_utf8(Command::new("tar").arg("-tf").arg(&first).output().unwrap().stdout).unwrap();
        assert!(listed.contains(".npm-cache/_cacache/lit"), "{listed}");
    }

    /// mf-d9x: a job waiting on another job's work (a shared fetch box) gives its permit back
    /// meanwhile, so the job it waits for can take one. Held, the last permit stayed with the
    /// waiter and the other job never went on: with all 8 held that way, CI stopped for hours.
    #[test]
    fn a_job_waiting_on_another_gives_its_permit_back() {
        use std::sync::mpsc;
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (waiting_tx, waiting_rx) = mpsc::channel();
        let g = gate.clone();
        let waiter = std::thread::spawn(move || {
            let _permit = test_permit();
            without_permit(|| {
                waiting_tx.send(()).unwrap();
                let (m, c) = &*g;
                let mut done = m.lock().unwrap();
                while !*done {
                    done = c.wait(done).unwrap();
                }
            });
        });
        waiting_rx.recv_timeout(Duration::from_secs(10)).expect("the waiter took a permit and began waiting");
        // The job it waits for needs a permit (the test pool's only one) to go on and finish.
        let (ran_tx, ran_rx) = mpsc::channel();
        let g = gate.clone();
        std::thread::spawn(move || {
            let _permit = test_permit();
            ran_tx.send(()).unwrap();
            let (m, c) = &*g;
            *m.lock().unwrap() = true;
            c.notify_all();
        });
        let ran = ran_rx.recv_timeout(Duration::from_secs(10));
        if ran.is_err() {
            let (m, c) = &*gate;
            *m.lock().unwrap() = true;
            c.notify_all();
        }
        ran.expect("deadlock: the waiter kept the only permit, so the job it waits for never ran");
        waiter.join().unwrap();
    }

    #[test]
    fn two_jobs_asking_at_once_share_one_fetch_box() {
        // mf-3i7: jobs that need the same fetch at the same time share the first one's box; the
        // second waits in the process (no second box, no polling of files).
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let gate = Arc::new(ci_spawn::SpawnGate::shut());
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &fake_fetch_bin(t.path(), 0), Some(gate.clone()));
        let f = fetch_cfg(&t.path().join("seed"));
        let w = repo_with(&[("package-lock.json", "{}\n")]);
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        let (boxes, waiting) = std::thread::scope(|sc| {
            let ta = sc.spawn(|| a_fetch(&gw, &feed, &f, w.path(), &a, &t.path().join("a.log"), root.path(), 7));
            // Its box is at the gateway, held there: the fetch is this process's now.
            until("the first fetch box to start", || !spawns.lock().unwrap().is_empty());
            let tb = sc.spawn(|| a_fetch(&gw, &feed, &f, w.path(), &b, &t.path().join("b.log"), root.path(), 7));
            // It waits here, or starts a box of its own (which the gateway holds too).
            until("the second job to wait for the first", || fetch_waiters(root.path()) == 1 || spawns.lock().unwrap().len() > 1);
            let seen = (spawns.lock().unwrap().len(), fetch_waiters(root.path()));
            gate.open();
            ta.join().unwrap().unwrap();
            tb.join().unwrap().unwrap();
            seen
        });
        assert_eq!(boxes, 1, "one box, not two: {:?}", *spawns.lock().unwrap());
        assert_eq!(waiting, 1, "the second job waits for the first's box");
        assert!(a.join(FETCHED).is_file() && b.join(FETCHED).is_file(), "both jobs get the crates");
        let log = std::fs::read_to_string(t.path().join("b.log")).unwrap();
        assert!(log.contains("crates from an earlier fetch (") && log.contains(", run 7)"), "{log}");
    }

    #[test]
    fn a_stopped_runs_fetch_box_still_serves_the_job_of_another_run_waiting_for_it() {
        // mf-b5a review: a run stopped as superseded led the shared fetch, and the other run's job
        // waiting for it ended with the stopped run's end. The fetch box ignores its run's stop.
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let gate = Arc::new(ci_spawn::SpawnGate::shut());
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &fake_fetch_bin(t.path(), 0), Some(gate.clone()));
        let f = fetch_cfg(&t.path().join("seed"));
        let w = repo_with(&[("package-lock.json", "{}\n")]);
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        let (out_a, out_b) = std::thread::scope(|sc| {
            let ta = sc.spawn(|| {
                // Its run is already stopped.
                ci_spawn::set_run_stop(Some(Arc::new(std::sync::atomic::AtomicBool::new(true))));
                a_fetch(&gw, &feed, &f, w.path(), &a, &t.path().join("a.log"), root.path(), 7)
            });
            until("the stopped run's fetch box to start", || !spawns.lock().unwrap().is_empty());
            let tb = sc.spawn(|| a_fetch(&gw, &feed, &f, w.path(), &b, &t.path().join("b.log"), root.path(), 8));
            until("the other run's job to wait for it", || fetch_waiters(root.path()) == 1);
            gate.open();
            (ta.join().unwrap(), tb.join().unwrap())
        });
        assert!(matches!(out_a, Ok(None)), "the fetch itself passed");
        assert!(matches!(out_b, Ok(None)), "the other run's job gets the crates, not the stop");
        assert!(b.join(FETCHED).is_file());
    }

    #[test]
    fn jobs_that_share_a_failed_fetch_fail_as_the_first_did() {
        // mf-3i7: a shared box that fails ends every job waiting for it as it ended the first,
        // with the same summary, rather than each waiting for a box that will not come.
        let (root, t) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = ci_spawn::Feed::start(0).unwrap();
        let gate = Arc::new(ci_spawn::SpawnGate::shut());
        let (gw, spawns) = ci_spawn::passing_gateway(&feed, t.path().join("boxes"), &fake_fetch_bin(t.path(), 3), Some(gate.clone()));
        let f = fetch_cfg(&t.path().join("seed"));
        let w = repo_with(&[("package-lock.json", "{}\n")]);
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        let (out_a, out_b, boxes, waiting) = std::thread::scope(|sc| {
            let ta = sc.spawn(|| a_fetch(&gw, &feed, &f, w.path(), &a, &t.path().join("a.log"), root.path(), 7));
            until("the first fetch box to start", || !spawns.lock().unwrap().is_empty());
            let tb = sc.spawn(|| a_fetch(&gw, &feed, &f, w.path(), &b, &t.path().join("b.log"), root.path(), 7));
            // It waits here, or starts a box of its own (which the gateway holds too).
            until("the second job to wait for the first", || fetch_waiters(root.path()) == 1 || spawns.lock().unwrap().len() > 1);
            let seen = (spawns.lock().unwrap().len(), fetch_waiters(root.path()));
            gate.open();
            let (out_a, out_b) = (ta.join().unwrap().unwrap(), tb.join().unwrap().unwrap());
            (out_a, out_b, seen.0, seen.1)
        });
        assert!(matches!(out_a, Some(Outcome::BoxFailed(-1))), "the first job ends where its fetch failed");
        assert!(matches!(out_b, Some(Outcome::BoxFailed(-1))), "the waiting job fails as the first did");
        let seen = spawns.lock().unwrap().clone();
        assert_eq!(boxes, 1, "one box for both: {seen:?}");
        assert_eq!(waiting, 1, "the second job waits for the first's box");
        for who in ["a", "b"] {
            let log = std::fs::read_to_string(t.path().join(format!("{who}.log"))).unwrap();
            assert!(log.contains("fetching crates or npm packages failed"), "{who}: {log}");
        }
        assert!(kept_keys(root.path()).is_empty(), "a failed fetch is never kept");
    }

    #[test]
    fn a_profile_can_leave_cis_own_binds_out() {
        // mf-xxc: the web image has no cargo registry, so the web profile takes none of [ci]'s binds.
        let base = "ro_binds = [\"/usr/local/cargo/registry/cache:/workspace/.cargo/registry/cache\"]\noverlays = [\"/usr/local/cargo/registry/index:/workspace/.cargo/registry/index\"]\n";
        let s = parse(&format!("{base}[profile.rust]\n[profile.web]\ninherit_binds = false\noverlays = [\"/opt/x:/workspace/x\"]\n")).unwrap();
        assert_eq!((s.profiles["rust"].ro_binds.len(), s.profiles["rust"].overlays.len()), (1, 1), "a profile inherits [ci]'s binds by default");
        assert!(s.profiles["web"].ro_binds.is_empty(), "{:?}", s.profiles["web"].ro_binds);
        assert_eq!(s.profiles["web"].overlays.len(), 1, "only its own");
    }

    #[test]
    fn a_runner_profile_names_what_it_serves() {
        let host = "[profile.host]\nrunner = true\nrepos = [\"wicket\"]\nworkflows = [\"e2e\"]\nrefs = [\"refs/heads/main\"]\n";
        let e = parse(host).unwrap_err().to_string();
        assert!(e.contains("env needs PATH"), "{e}");
        let ok = parse(&format!("[env]\nCARGO_HOME = \"/workspace/.cargo\"\n{host}[profile.host.env]\nPATH = \"/home/ci/bin:/usr/bin\"\nHOME = \"/home/ci\"\n")).unwrap();
        assert_eq!(ok.profiles["host"].env.get("CARGO_HOME"), None, "none of [ci.env]");
        assert_eq!(ok.profiles["host"].env.get("CI").map(String::as_str), Some("1"));
        assert_eq!(ok.profiles["host"].env.get("HOME").map(String::as_str), Some("/home/ci"));
        assert_eq!(ok.profiles["host"].runner, Some(RunnerScope { repos: vec!["wicket".into()], workflows: vec!["e2e".into()], refs: vec!["refs/heads/main".into()] }));
        assert_eq!(ok.profiles["default"].runner, None);
        let e = parse(&format!("{host}ro_binds = [\"/x\"]\n")).unwrap_err().to_string();
        assert!(e.contains("takes no ro_binds"), "{e}");
        let e = parse("[profile.host]\nrunner = true\nrepos = [\"wicket\"]\nworkflows = [\"e2e\"]\n").unwrap_err().to_string();
        assert!(e.contains("refs"), "{e}");
        let e = parse("[profile.host]\nrunner = true\nrepos = [\"wicket\"]\nworkflows = [\"e2e\"]\nrefs = [\"main\"]\n").unwrap_err().to_string();
        assert!(e.contains("full ref names"), "{e}");
        let e = parse("[profile.box]\nrepos = [\"wicket\"]\n").unwrap_err().to_string();
        assert!(e.contains("only for runner = true"), "{e}");
    }

    /// The turn is process-wide: its tests take turns.
    static TURN_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_turn_holds_ci_at_most_turn_max_however_renewed() {
        let _g = TURN_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        use std::sync::atomic::Ordering::SeqCst;
        let now = chrono::Utc::now().timestamp();
        TURN_COOLDOWN_UNTIL.store(0, SeqCst);
        TURN.store(9, SeqCst);
        TURN_SEEN.store(now, SeqCst); // renewed just now
        TURN_SINCE.store(now - TURN_MAX - 1, SeqCst); // but taken longer ago than its most
        assert_eq!(live_turn(), i64::MAX, "dropped at TURN_MAX though renewed");
        assert!(TURN_COOLDOWN_UNTIL.load(SeqCst) > now, "and a cooldown starts");
        TURN_COOLDOWN_UNTIL.store(0, SeqCst);
    }

    #[test]
    fn a_turn_nobody_asks_for_lapses() {
        let _g = TURN_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        use std::sync::atomic::Ordering::SeqCst;
        let now = chrono::Utc::now().timestamp();
        TURN.store(7, SeqCst);
        TURN_SINCE.store(now, SeqCst);
        TURN_SEEN.store(now, SeqCst);
        assert_eq!(live_turn(), 7, "asked for just now: in force");
        TURN_SEEN.store(now - TURN_LEASE - 1, SeqCst);
        assert_eq!(live_turn(), i64::MAX, "its holder stopped asking: lapsed");
        assert_eq!(TURN.load(SeqCst), i64::MAX, "and dropped");
    }

    #[test]
    fn a_profile_names_the_nodes_its_jobs_prefer_and_may_use_only_with_spawn() {
        let ok = parse("sandbox = \"spawn\"\n[profile.rust]\nprefer = [\"local\"]\nonly = [\"local\", \"ovh\"]\n").unwrap();
        assert_eq!((ok.profiles["rust"].prefer.as_slice(), ok.profiles["rust"].only.as_slice()), (&["local".to_string()][..], &["local".to_string(), "ovh".to_string()][..]));
        assert!(ok.profiles.values().all(|p| p.prefer.is_empty() || p.only.len() == 2), "set on its own profile only");
        let e = parse("[profile.rust]\nprefer = [\"local\"]\n").unwrap_err().to_string();
        assert!(e.contains("need sandbox = \"spawn\""), "{e}");
    }

    #[test]
    fn a_warm_profile_is_a_runner_of_main_only() {
        let runner = |refs: &str| format!("[profile.warm]\nrunner = true\nrepos = [\"r\"]\nworkflows = [\"ci\"]\nrefs = [{refs}]\n[profile.warm.env]\nPATH = \"/bin\"\nHOME = \"/h\"\n");
        let ok = parse(&format!("[profile.rust]\nwarm = \"warm\"\n{}", runner("\"refs/heads/main\""))).unwrap();
        assert_eq!(ok.profiles["rust"].warm.as_deref(), Some("warm"));
        let e = parse("[profile.rust]\nwarm = \"nope\"\n").unwrap_err().to_string();
        assert!(e.contains("no runner profile"), "{e}");
        let e = parse(&format!("[profile.rust]\nwarm = \"warm\"\n{}", runner("\"refs/heads/main\", \"refs/heads/agent/x\""))).unwrap_err().to_string();
        assert!(e.contains("for main's runs only"), "{e}");
    }

    #[test]
    fn a_fetch_profile_needs_a_fetch_section() {
        let raw = |s: &str| Settings::from_config(toml::from_str(s).unwrap());
        let base = "sandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[env]\nPATH = \"/bin\"\nHOME = \"/tmp\"\n[spawn]\ngateway = \"http://g/mcp\"\nfeed_port = 8471\nstart_timeout_s = 60\n";
        let e = raw(&format!("{base}[profile.w]\nfetch = true\n")).unwrap_err().to_string();
        assert!(e.contains("[ci.spawn.fetch]"), "{e}");
        let fetch = "[spawn.fetch]\nreach = [\"index.crates.io\"]\nmemory = \"1g\"\ncpus = 1\ntimeout_s = 300\nseed = \"/usr/local/cargo/registry\"\nskip = []\n";
        let s = raw(&format!("{base}{fetch}[profile.w]\nfetch = true\n")).unwrap();
        assert!(s.profiles["w"].fetch && !s.profiles["default"].fetch);
        let e = raw(&format!("{base}{}", fetch.replace("seed = \"/usr/local/cargo/registry\"\n", ""))).unwrap_err().to_string();
        assert!(e.contains("spawn.fetch.seed"), "{e}");
    }

    use super::*;

    /// A `[ci]` body, with the required keys a test doesn't name filled in.
    fn parse(s: &str) -> Result<Settings> {
        let mut t: toml::Table = toml::from_str(s)?;
        t.entry("jobs").or_insert(4.into());
        t.entry("timeout_s").or_insert(1800.into());
        t.entry("sandbox").or_insert("bwrap".into());
        let boxed = matches!(t["sandbox"].as_str(), Some("wicket") | Some("spawn"));
        if boxed {
            t.entry("memory").or_insert("1g".into());
            t.entry("cpus").or_insert(1.into());
        }
        match t["sandbox"].as_str() {
            Some("wicket") => {
                if let toml::Value::Table(w) = t.entry("wicket").or_insert(toml::Value::Table(toml::Table::new())) {
                    w.entry("bin").or_insert("wicket".into());
                }
            }
            Some("spawn") => {
                if let toml::Value::Table(w) = t.entry("spawn").or_insert(toml::Value::Table(toml::Table::new())) {
                    w.entry("gateway").or_insert("http://gw/mcp".into());
                    w.entry("feed_port").or_insert(8471.into());
                    w.entry("start_timeout_s").or_insert(300.into());
                }
            }
            _ => {}
        }
        if let toml::Value::Table(env) = t.entry("env").or_insert(toml::Value::Table(toml::Table::new())) {
            env.entry("PATH").or_insert("/usr/bin:/bin".into());
            env.entry("HOME").or_insert("/tmp".into());
        }
        Settings::from_config(toml::Value::Table(t).try_into()?)
    }

    #[test]
    fn every_setting_is_the_configs_to_say() {
        let raw = |s: &str| Settings::from_config(toml::from_str(s).unwrap());
        let full = "sandbox = \"bwrap\"\njobs = 2\ntimeout_s = 60\n[env]\nPATH = \"/bin\"\nHOME = \"/tmp\"\n";
        assert!(raw(full).is_ok());
        for (missing, why) in [("sandbox", "sandbox"), ("jobs", "jobs"), ("timeout_s", "timeout_s"), ("PATH", "PATH"), ("HOME", "HOME")] {
            let cut: String = full.lines().filter(|l| !l.starts_with(missing)).map(|l| format!("{l}\n")).collect();
            let e = raw(&cut).unwrap_err().to_string();
            assert!(e.contains(why) && e.contains("required"), "{missing}: {e}");
        }
        let spawn = "sandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[env]\nPATH = \"/bin\"\nHOME = \"/tmp\"\n";
        assert!(raw(spawn).unwrap_err().to_string().contains("[ci.spawn]"));
        let keys = ["gateway = \"http://g/mcp\"", "feed_port = 8471", "start_timeout_s = 300"];
        assert!(raw(&format!("{spawn}[spawn]\n{}\n", keys.join("\n"))).is_ok());
        for (i, name) in ["spawn.gateway", "spawn.feed_port", "spawn.start_timeout_s"].iter().enumerate() {
            let rest: Vec<&str> = keys.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, k)| *k).collect();
            let e = raw(&format!("{spawn}[spawn]\n{}\n", rest.join("\n"))).unwrap_err().to_string();
            assert!(e.contains(name), "{name}: {e}");
        }
        let wicket = spawn.replace("\"spawn\"", "\"wicket\"");
        assert!(raw(&format!("{wicket}[wicket]\nnode = \"n\"\n")).unwrap_err().to_string().contains("wicket.bin"));
        assert!(raw(&format!("{}[wicket]\nbin = \"wicket\"\n", wicket.replace("memory = \"1g\"\n", ""))).unwrap_err().to_string().contains("memory"));
    }

    #[test]
    fn default_profile() {
        let s = parse("").unwrap();
        assert_eq!(s.sandbox, Sandbox::Bwrap);
        let d = &s.profiles["default"];
        assert_eq!(d.timeout, Duration::from_secs(1800));
        assert_eq!(d.env["HOME"], "/tmp");
    }

    #[test]
    fn named_profiles_inherit_and_extend() {
        let s = parse(
            r#"
            timeout_s = 600
            ro_binds = ["/opt/common"]
            [env]
            LANG = "C.UTF-8"
            [profile.rust]
            timeout_s = 3600
            ro_binds = ["/home/me/reg:/tmp/cargo/registry"]
            overlays = ["/home/me/db:/tmp/cargo/advisory-dbs"]
            env = { PATH = "/opt/rust/bin:/usr/bin" }
            "#,
        )
        .unwrap();
        let r = &s.profiles["rust"];
        assert_eq!(r.overlays, [(PathBuf::from("/home/me/db"), PathBuf::from("/tmp/cargo/advisory-dbs"))]);
        assert!(s.profiles["default"].overlays.is_empty());
        assert_eq!(r.timeout, Duration::from_secs(3600));
        assert_eq!(r.ro_binds.len(), 2);
        assert_eq!(r.ro_binds[1].1, PathBuf::from("/tmp/cargo/registry"));
        assert_eq!(r.env["PATH"], "/opt/rust/bin:/usr/bin");
        assert_eq!(r.env["LANG"], "C.UTF-8");
        assert_eq!(s.profiles["default"].timeout, Duration::from_secs(600));
    }

    fn job(id: &str) -> PlannedJob {
        PlannedJob { id: id.into(), runs_on: "default".into(), lfs: false, needs: vec![], env: BTreeMap::new(), timeout_minutes: None, continue_on_error: false, publish: None, steps: vec![], notice: None }
    }

    #[test]
    fn a_publishing_job_holds_its_publish_unless_a_job_needs_it_or_it_is_signed() {
        let publish = |sign: &[&str]| workflow::Publish { package: "site".into(), version: "${MF_SHA}".into(), files: vec!["a".into()], sign: sign.iter().map(|s| s.to_string()).collect() };
        let mut b = job("site/build");
        b.publish = Some(publish(&[]));
        let mut gate = job("site/gate");
        assert!(hold_publish(&[gate.clone(), b.clone()], &b), "an unsigned publish waits for its gate");
        gate.needs = vec!["site/build".into()];
        assert!(!hold_publish(&[gate.clone(), b.clone()], &b), "a job that needs the package can fetch it at once");
        let mut mid = job("site/mid");
        mid.needs = vec!["site/build".into()];
        let mut end = job("site/end");
        end.needs = vec!["site/mid".into()];
        assert!(!hold_publish(&[b.clone(), mid, end], &b), "even through a chain of needs");
        let mut signed = b.clone();
        signed.publish = Some(publish(&["a"]));
        assert!(hold_publish(&[gate, signed.clone()], &signed), "a signed publish always waits");
    }

    #[test]
    fn a_job_depends_on_a_signed_publisher_through_its_needs() {
        let mut signed = job("site/build");
        signed.publish = Some(workflow::Publish { package: "mf-main".into(), version: "${MF_SHA}".into(), files: vec!["a".into()], sign: vec!["a".into()] });
        let mut deploy = job("site/deploy");
        deploy.needs = vec!["site/build".into()];
        let mut wrap = job("site/wrap");
        wrap.needs = vec!["site/deploy".into()];
        let gate = job("site/gate");
        assert!(depends_on(&[signed.clone(), deploy.clone(), gate.clone()], &deploy.id, &signed.id));
        assert!(depends_on(&[signed.clone(), deploy, wrap, gate.clone()], "site/wrap", &signed.id), "through a chain of needs");
        assert!(!depends_on(&[signed.clone(), gate.clone()], &gate.id, &signed.id), "an independent gate does not depend on the publish");
        assert!(!depends_on(&[signed, gate], "site/gate", "site/missing"), "a missing ancestor is no dependency");
    }

    #[test]
    fn wicket_profiles_name_their_box() {
        let s = parse(
            r#"
            sandbox = "wicket"
            memory = "2g"
            [wicket]
            node = "build1"
            [profile.rust]
            image = "registry.example.com/ci-rust:1"
            cpus = 4
            "#,
        )
        .unwrap();
        assert_eq!(s.sandbox, Sandbox::Wicket(WicketRunner { bin: "wicket".into(), node: Some("build1".into()) }));
        assert_eq!(s.profiles["default"].boxed, BoxSpec { image: None, memory: "2g".into(), cpus: 1 });
        let rust = BoxSpec { image: Some("registry.example.com/ci-rust:1".into()), memory: "2g".into(), cpus: 4 };
        assert_eq!(s.profiles["rust"].boxed, rust);
    }

    #[test]
    fn wicket_settings_are_refused_where_they_cant_apply() {
        // In a box, ro_binds and overlays are paths in the image.
        assert!(parse("sandbox = \"wicket\"\nro_binds = [\"/opt/rust\"]").is_ok());
        assert!(parse("sandbox = \"spawn\"\n[profile.rust]\noverlays = [\"/a:/b\"]").is_ok());
        // Box settings without a box.
        assert!(parse("[wicket]\nbin = \"wicket\"").is_err());
        assert!(parse("image = \"x:1\"").is_err());
        assert!(parse("[profile.rust]\ncpus = 2").is_err());
        // Limits wicket would refuse later.
        assert!(parse("sandbox = \"wicket\"\nmemory = \"lots\"").is_err());
        assert!(parse("sandbox = \"wicket\"\ncpus = 0").is_err());
        assert!(parse("sandbox = \"wicket\"\nmemory = \"0g\"").is_err());
        assert_eq!(parse("sandbox = \"off\"").unwrap().sandbox, Sandbox::Off);
    }

    /// The box has no reach (so no network) and its own zone, within the job's limits.
    #[test]
    fn a_jobs_box_has_no_reach() {
        let b = BoxSpec { image: Some("ci:1".into()), memory: "2g".into(), cpus: 2 };
        let y = box_manifest(&job("ci/Rust_Tests.with.a.very.long.name"), &b, Duration::from_secs(600)).unwrap();
        let m: serde_json::Value = serde_yaml::from_str(&y).unwrap();
        assert_eq!(m["program"]["name"], "mf-ci-ci-rust-tests-with-a-very");
        assert_eq!(m["program"]["image"], "ci:1");
        assert_eq!(m["program"]["command"], serde_json::json!(["bash", "/workspace/run.sh"]));
        let zone = serde_json::json!({ "name": "mf-ci", "limits": { "memory": "2g", "cpus": 2, "timeout": "600s" } });
        assert_eq!(m["zone"], zone);
        assert!(m["zone"].get("reach").is_none() && m["zone"].get("inject").is_none());
        let none = box_manifest(&job("a/b"), &BoxSpec { image: None, memory: "1g".into(), cpus: 1 }, Duration::ZERO).unwrap();
        let m: serde_json::Value = serde_yaml::from_str(&none).unwrap();
        assert!(m["program"].get("image").is_none());
        assert_eq!(m["zone"]["limits"]["timeout"], "1s");
    }

    #[test]
    fn the_box_prelude_quotes_its_env() {
        let env = BTreeMap::from([("A".to_string(), "it's $HOME".to_string())]);
        let p = box_prelude(&env);
        assert!(p.contains("export A='it'\\''s $HOME'\n"), "{p}");
        assert!(p.ends_with("cd /workspace/work\nexec bash /workspace/job.sh\n"));
    }

    #[test]
    fn jobs_at_once() {
        assert_eq!(parse("jobs = 2").unwrap().jobs, 2);
        assert!(parse("jobs = 0").is_err());
    }

    #[test]
    fn spawn_settings() {
        let s = parse("sandbox = \"spawn\"\nmemory = \"2g\"\n[spawn]\ngateway = \"http://g/mcp\"\nfeed_port = 8471\nstart_timeout_s = 300\n[profile.rust]\nimage = \"ci-rust@sha256:00\"\n").unwrap();
        assert_eq!(s.sandbox, Sandbox::Spawn(SpawnRunner { gateway: "http://g/mcp".into(), feed_port: 8471, start_timeout: Duration::from_secs(300), fetch: None, git: Default::default() }));
        assert_eq!(s.profiles["rust"].boxed.image.as_deref(), Some("ci-rust@sha256:00"));
        assert_eq!(s.profiles["rust"].boxed.memory, "2g");
        let s = parse("sandbox = \"spawn\"\n[spawn]\ngateway = \"http://gw:1/mcp\"\nfeed_port = 9000\nstart_timeout_s = 60\n").unwrap();
        assert_eq!(s.sandbox, Sandbox::Spawn(SpawnRunner { gateway: "http://gw:1/mcp".into(), feed_port: 9000, start_timeout: Duration::from_secs(60), fetch: None, git: Default::default() }));
        for bad in [
            "sandbox = \"spawn\"\n[spawn]\nfeed_port = 0\n",
            "sandbox = \"bwrap\"\n[spawn]\n",
            "sandbox = \"wicket\"\n[spawn]\n",
            "sandbox = \"spawn\"\n[wicket]\n",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_box_end_with_exit_97_says_the_job_never_reached_mf() {
        let e = explain_box_end(r#"{"kind":"run_finished","status":"failed","exit_status":97,"output_tail":""}"#);
        assert!(e.contains("couldn't reach mf's job feed"), "{e}");
        assert_eq!(explain_box_end(r#"{"status":"failed","cause":"oom","exit_status":137}"#), r#"{"status":"failed","cause":"oom","exit_status":137}"#);
        assert!(!explain_box_end("ran for 97 seconds").contains("job feed"), "97 alone isn't the bootstrap's exit");
    }

    /// mf serve refuses a [release] key CI jobs could read (mf-gah.6).
    #[test]
    fn a_release_key_jobs_could_read_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let shared = d.path().join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let hidden = d.path().join("hidden.pem");
        let exposed = shared.join("key.pem");
        std::fs::write(&hidden, "k").unwrap();
        std::fs::write(&exposed, "k").unwrap();
        let rc = |k: &std::path::Path| crate::release::ReleaseConfig { key_file: k.to_path_buf(), environment: "mf-ci".into() };
        let bwrap = parse(&format!("ro_binds = [\"{}:/cache\"]", shared.display())).unwrap();
        let e = format!("{:#}", crate::release::check_key_hidden(&rc(&exposed), &bwrap).unwrap_err());
        assert!(e.contains("every CI job could read it"), "{e}");
        crate::release::check_key_hidden(&rc(&hidden), &bwrap).expect("a key outside what jobs see");
        let etc_key = std::path::Path::new("/etc/hostname");
        if etc_key.exists() {
            assert!(crate::release::check_key_hidden(&rc(etc_key), &bwrap).is_err(), "/etc is bound into every bwrap job");
        }
        let none = parse("sandbox = \"none\"").unwrap();
        let e = format!("{:#}", crate::release::check_key_hidden(&rc(&hidden), &none).unwrap_err());
        assert!(e.contains("sandbox = \"none\""), "{e}");
        let off = parse("sandbox = \"off\"").unwrap();
        crate::release::check_key_hidden(&rc(&exposed), &off).unwrap();
    }

    #[test]
    fn the_shipped_in_box_spawn_config_parses() {
        let doc: toml::Table = toml::from_str(include_str!("../deploy/wicket/program/mf.toml")).unwrap();
        let s = Settings::from_config(doc["ci"].clone().try_into().unwrap()).unwrap();
        assert!(matches!(s.sandbox, Sandbox::Spawn(_)));
        assert_eq!(s.profiles["wicket"].boxed.memory, "7g");
        assert_eq!(s.profiles["wicket-medium"].boxed.memory, "4g");
        // The web image has no cargo registry: its profile takes none of [ci]'s binds (mf-xxc),
        // or every job box ends at once (exit 97, "not in this image").
        assert!(s.profiles["web"].ro_binds.is_empty() && s.profiles["web"].overlays.is_empty(), "{:?} {:?}", s.profiles["web"].ro_binds, s.profiles["web"].overlays);
        // What mf spawns must be what mf.yaml lets it: the CI image among zone.images, and every
        // profile's box within the zone's limits (each child's ceiling; mf's own box is zone.own's,
        // wicket wk-avss5), or wicket refuses the spawn at run time.
        let y: serde_yaml::Value = serde_yaml::from_str(include_str!("../deploy/wicket/mf.yaml")).unwrap();
        let images: Vec<&str> = y["zone"]["images"].as_sequence().unwrap().iter().filter_map(|v| v.as_str()).collect();
        let gib = |m: &str| m.trim_end_matches('g').parse::<u64>().unwrap();
        assert!(y["program"].get("children").is_none(), "program.children and zone.own are refused together");
        let (max_mem, max_cpus) = (gib(y["zone"]["limits"]["memory"].as_str().unwrap()), y["zone"]["limits"]["cpus"].as_u64().unwrap());
        // mf's own box stays small, and reaches B2 alone: the secrets it holds are bound to that.
        assert_eq!(y["zone"]["own"]["limits"]["memory"].as_str(), Some("2g"));
        assert_eq!(y["zone"]["own"]["limits"]["cpus"].as_u64(), Some(4), "mf's own box gets 4 cpus (mf-2vd)");
        let own: Vec<&str> = y["zone"]["own"]["reach"].as_sequence().unwrap().iter().filter_map(|r| r["host"].as_str()).collect();
        assert_eq!(own, ["s3.eu-central-003.backblazeb2.com"]);
        for (name, p) in &s.profiles {
            assert!(images.contains(&p.boxed.image.as_deref().unwrap()), "profile {name}'s image isn't in mf.yaml's zone.images");
            assert!(gib(&p.boxed.memory) <= max_mem && u64::from(p.boxed.cpus) <= max_cpus, "profile {name} is bigger than mf.yaml's zone.limits");
        }
        assert_eq!(s.profiles["wicket"].env["npm_config_offline"], "true");
        assert_eq!(s.profiles["wicket"].overlays.len(), 3, "the default profile's two and npm's");
        assert_eq!(s.profiles["rust"].env["CARGO_HOME"], "/workspace/.cargo");
        assert_eq!(s.profiles["rust"].env["CARGO_NET_OFFLINE"], "true");
    }

    #[test]
    fn in_a_box_paths_in_the_image_are_linked_or_copied_before_the_job() {
        let ro = [(PathBuf::from("/usr/local/cargo/registry/cache"), PathBuf::from("/workspace/cargo/registry/cache"))];
        let ov = [(PathBuf::from("/opt/npm cache"), PathBuf::from("/workspace/npm"))];
        let p = box_prelude_in(&BTreeMap::new(), "/workspace", &ro, &ov);
        assert!(p.contains("[ -e '/usr/local/cargo/registry/cache' ] || "), "{p}");
        assert!(p.contains("ln -sfn '/usr/local/cargo/registry/cache' '/workspace/cargo/registry/cache'"), "{p}");
        assert!(p.contains("cp -a '/opt/npm cache'/. '/workspace/npm'/"), "{p}");
        // They run before the job, which stays last.
        assert!(p.find("ln -sfn").unwrap() < p.find("exec bash").unwrap());
        // Run for real: a link and a writable copy appear, the image's originals untouched.
        let t = tempfile::tempdir().unwrap();
        let (img, job) = (t.path().join("img"), t.path().join("job"));
        std::fs::create_dir_all(img.join("ro")).unwrap();
        std::fs::create_dir_all(img.join("ov")).unwrap();
        std::fs::write(img.join("ov/f"), "orig").unwrap();
        std::fs::create_dir_all(job.join("work")).unwrap();
        std::fs::write(job.join("job.sh"), "test -L ../ro && echo changed > ../ov/f").unwrap();
        let p = box_prelude_in(&BTreeMap::new(), &job.display().to_string(), &[(img.join("ro"), job.join("ro"))], &[(img.join("ov"), job.join("ov"))]);
        let st = Command::new("bash").arg("-c").arg(&p).status().unwrap();
        assert!(st.success());
        assert_eq!(std::fs::read_to_string(job.join("ov/f")).unwrap().trim(), "changed");
        assert_eq!(std::fs::read_to_string(img.join("ov/f")).unwrap(), "orig");
        // A path the image lacks stops the job, saying which.
        let p = box_prelude_in(&BTreeMap::new(), &job.display().to_string(), &[(img.join("nope"), job.join("x"))], &[]);
        let o = Command::new("bash").arg("-c").arg(&p).output().unwrap();
        assert_eq!(o.status.code(), Some(97));
        assert!(String::from_utf8_lossy(&o.stderr).contains("is not in this image"));
    }

    #[test]
    fn a_spawned_jobs_prelude_runs_where_its_payload_was_unpacked() {
        let p = box_prelude_in(&BTreeMap::new(), "\"$MF_BOX\"", &[], &[]);
        assert!(p.contains("cd \"$MF_BOX\"/work\n"), "{p}");
        assert!(p.contains("exec bash \"$MF_BOX\"/job.sh\n"), "{p}");
        assert!(box_prelude(&BTreeMap::new()).contains("cd /workspace/work\n"));
        let t = BTreeMap::from([("TMPDIR".to_string(), "/workspace/.tmp".to_string())]);
        assert!(box_prelude(&t).contains("mkdir -p \"$TMPDIR\"\n"));
        assert!(!box_prelude(&BTreeMap::new()).contains("TMPDIR"));
    }

    #[test]
    fn a_commit_whose_run_finished_reads_passed_while_its_worker_is_still_in_flight() {
        // mf-gc2: a fast-forwarded main is the branch run's sha, and its worker keeps (repo, sha)
        // in flight until it has cleared the spool row, after the note already says pass. Under
        // load that window is long enough for a status read to land in it.
        let f = crate::testfx::fx();
        let sha = f.commit("main", None, "gc2-in-flight");
        f.note(&sha, "pass", 7, "2026-12-06T10:00:00Z");
        let flight = |stage: Stage| IN_FLIGHT.lock().unwrap().push(InFlight { repo: "r".into(), sha: sha.clone(), stage, spool: Some(0) });
        let unflight = || IN_FLIGHT.lock().unwrap().retain(|f| f.repo != "r" || f.sha != sha);
        let ci = || f.forge.status("r", "main").unwrap()["ci"].clone();
        // The flight is the run that wrote this note: it is only clearing up, not waiting.
        flight(Stage::Run(7));
        let st = ci();
        assert_eq!(st["status"], "pass", "a run that wrote its note isn't waiting for a worker: {st}");
        // Taken again while that flight clears up (a merge spools the same commit): it waits.
        flight(Stage::Planning);
        let st = ci();
        assert_eq!(st["status"], "queued", "a second take isn't hidden by the run before it: {st}");
        // Taken for a rerun and not planned yet: a real run still waits.
        unflight();
        flight(Stage::Planning);
        let st = ci();
        assert_eq!(st["status"], "queued", "a rerun taken and not yet run waits: {st}");
        // Taken, and it will run nothing (a merge spools main's head): nothing of it waits.
        unflight();
        flight(Stage::Nothing);
        let st = ci();
        assert_eq!(st["status"], "pass", "a flight that will run nothing isn't waiting: {st}");
        unflight();
    }

    #[test]
    fn a_job_that_runs_nothing_sets_its_own_flight_not_another_roots_with_the_same_id() {
        // Tests run many data roots in one process, each counting its spool from 1: take() must
        // settle its own flight's stage, not the first flight with the same spool id (this made
        // a_workers_flight_says_whether_it_will_change_the_note fail now and then).
        let f = crate::testfx::fx();
        let sha = f.commit("main", None, "flight-of-its-own");
        f.note(&sha, "pass", 3, "2026-12-11T00:00:00Z");
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![] };
        crate::hooks::spool_job(&f.forge.root.dir, &job).unwrap();
        let id = crate::store::spool_waiting(&crate::store::open(&f.forge.root.dir).unwrap()).unwrap().len() as i64;
        let decoy = "another-roots-commit-with-the-same-spool-id";
        IN_FLIGHT.lock().unwrap().insert(0, InFlight { repo: "elsewhere".into(), sha: decoy.into(), stage: Stage::Planning, spool: Some(id) });
        let (got, _) = take(&f.forge).unwrap().unwrap();
        assert_eq!(got, id, "the decoy shares the taken job's spool id");
        let stage = |repo: &str, sha: &str| IN_FLIGHT.lock().unwrap().iter().find(|x| x.repo == repo && x.sha == sha).map(|x| format!("{:?}", x.stage));
        assert_eq!(stage("r", &sha).as_deref(), Some("Nothing"), "its own flight: a job that runs nothing");
        assert_eq!(stage("elsewhere", decoy).as_deref(), Some("Planning"), "the other root's flight is left alone");
        IN_FLIGHT.lock().unwrap().retain(|x| !((x.repo == "r" && x.sha == sha) || x.sha == decoy));
    }

    #[test]
    fn a_workers_flight_says_whether_it_will_change_the_note() {
        // mf-gc2: the status read leans on the flight's stage, so the worker must set it: Nothing
        // for a job that will run nothing, and the run number once the note it writes is due.
        let f = crate::testfx::fx();
        let sha = f.commit("main", None, "gc2-nothing");
        f.note(&sha, "pass", 7, "2026-12-06T10:00:00Z");
        let spool = |f: &crate::testfx::Fx, sha: &str| {
            let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: sha.into(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![] };
            crate::hooks::spool_job(&f.forge.root.dir, &job).unwrap();
        };
        let unflight = |sha: &str| IN_FLIGHT.lock().unwrap().retain(|x| x.repo != "r" || x.sha != sha);
        // A merge spools main's head, which adds no job: taken, it still isn't a run waiting.
        spool(&f, &sha);
        let _ = take(&f.forge).unwrap().unwrap();
        assert!(!in_flight_waits("r", &sha, 7), "a job that runs nothing isn't a run waiting");
        let st = f.forge.status("r", "main").unwrap();
        assert_eq!(st["ci"]["status"], "pass", "{st}");
        unflight(&sha);

        // A commit whose run is due: once the worker has planned run n, a note still saying the run
        // before is a run coming, not the finished run the read sees.
        let g = crate::testfx::fx();
        let sha = g.commit("main", None, "gc2-planned");
        spool(&g, &sha);
        let (_, job) = take(&g.forge).unwrap().unwrap();
        assert!(in_flight_waits("r", &sha, 7), "taken and not planned: a run is coming");
        run_commit(&g.forge, &job, None).unwrap();
        let note = g.forge.ci_note(&g.bare, &sha).unwrap().unwrap();
        assert_eq!((note.status.as_str(), note.run), ("error", 1), "no [ci] config fails the run: {note:?}");
        assert!(!in_flight_waits("r", &sha, note.run), "the note written is its own run's, not a wait");
        let st = g.forge.status("r", "main").unwrap();
        assert_eq!(st["ci"]["status"], "error", "the run that wrote this note isn't waiting: {st}");
        unflight(&sha);
    }

    /// Called by `take` just after a claim, while it holds the flights' lock (mf-61h's test).
    type AfterClaim = Box<dyn Fn(&crate::hooks::Job) + Send>;
    static AFTER_CLAIM: Mutex<Option<AfterClaim>> = Mutex::new(None);

    pub(super) fn after_claim(job: &crate::hooks::Job) {
        if let Some(f) = AFTER_CLAIM.lock().unwrap().as_ref() {
            f(job);
        }
    }

    #[test]
    fn a_claimed_rerun_never_reads_as_the_verdict_before_it() {
        // mf-61h: between a worker claiming a rerun and its flight being there, a status read saw
        // neither (the row no longer waiting, no flight yet) and gave the run before's "fail" as the
        // commit's result: `mf ci wait` on the rerun returned at once, in a loaded CI box. A read in
        // that moment must say queued.
        drop(crate::ci_spawn::test_permit());
        let f = crate::testfx::fx();
        std::fs::write(&f.forge.root.config, "[ci]\nsandbox = \"none\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/bin:/bin\"\nHOME = \"/tmp\"\n").unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: exit 1\n";
        let branch = "agent/mf-61h-claimed";
        let sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![] };
        crate::hooks::spool_job(&f.forge.root.dir, &job).unwrap();
        let (id, taken) = take(&f.forge).unwrap().unwrap();
        run_commit(&f.forge, &taken, Some(id)).unwrap();
        flight_done(id);
        let ci = |forge: &Forge| forge.status("r", branch).unwrap()["ci"]["status"].as_str().unwrap_or_default().to_string();
        assert_eq!(ci(&f.forge), "fail", "run 1's verdict");
        // A rerun, and a worker held just after claiming it.
        crate::hooks::spool_job(&f.forge.root.dir, &job).unwrap();
        let (claimed_tx, claimed_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (claimed_tx, go_rx) = (Mutex::new(claimed_tx), Mutex::new(go_rx));
        let mine = sha.clone();
        *AFTER_CLAIM.lock().unwrap() = Some(Box::new(move |j| {
            if j.sha == mine {
                claimed_tx.lock().unwrap().send(()).unwrap();
                let _ = go_rx.lock().unwrap().recv_timeout(Duration::from_secs(30));
            }
        }));
        std::thread::scope(|sc| {
            let worker = sc.spawn(|| take(&f.forge).unwrap().unwrap());
            claimed_rx.recv_timeout(Duration::from_secs(30)).expect("the worker claimed the rerun");
            let read = sc.spawn(|| ci(&f.forge));
            // The read can't finish while the claim's flight isn't there; with it there, it says queued.
            std::thread::sleep(Duration::from_millis(300));
            go_tx.send(()).unwrap();
            let (id, _) = worker.join().unwrap();
            assert_eq!(read.join().unwrap(), "queued", "a rerun just claimed is queued, not the run before's verdict");
            flight_done(id);
        });
        *AFTER_CLAIM.lock().unwrap() = None;
    }

    #[test]
    fn a_rerun_is_claimable_once_the_runs_verdict_is_written() {
        // mf-61h: a worker clears its spool row only after run_commit has returned, and run_commit
        // keeps working after it writes the verdict. That window held a rerun of the same commit
        // behind the first run's row under load, until `mf ci wait` timed out. The row must go as
        // the verdict is written, while a run still going keeps its row claimed (the spool's test).
        drop(crate::ci_spawn::test_permit());
        let f = crate::testfx::fx();
        std::fs::write(&f.forge.root.config, "[ci]\nsandbox = \"none\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/bin:/bin\"\nHOME = \"/tmp\"\n").unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: exit 1\n";
        let sha = f.commit_file("agent/mf-61h-rerun", Some("main"), ".mf/workflows/ci.yml", workflow);
        let job = |sha: &str| crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/mf-61h-rerun".into(), sha: sha.into(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![] };
        crate::hooks::spool_job(&f.forge.root.dir, &job(&sha)).unwrap();
        let (id, taken) = take(&f.forge).unwrap().unwrap();
        // Hold the worker just after the verdict is written and its row released, where it used to
        // keep working with the row still claimed.
        let (verdict_tx, verdict_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        struct Release(std::sync::mpsc::Sender<()>);
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        std::thread::scope(|sc| {
            let forge = &f.forge;
            let run = sc.spawn(move || {
                run_commit_after_verdict(forge, &taken, Some(id), None, move || {
                    let _ = verdict_tx.send(());
                    let _ = go_rx.recv();
                })
                .unwrap()
            });
            verdict_rx.recv_timeout(Duration::from_secs(120)).expect("the run reached its verdict");
            let release = Release(go_tx);
            let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
            assert_eq!(note.status, "fail", "the first run's verdict is written: {note:?}");
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            crate::store::spool_add(&c, &job(&sha)).unwrap();
            let rerun = crate::store::spool_claim(&c, "next", i64::MAX).unwrap();
            let flight_running = drain(None).1.iter().any(|(r, s)| r == "r" && s == &sha);
            if let Some((id, _)) = &rerun {
                crate::store::spool_done(&c, *id).unwrap();
            }
            drop(release);
            run.join().unwrap();
            flight_done(id);
            assert_eq!(rerun.as_ref().map(|(_, j)| j.sha.as_str()), Some(sha.as_str()), "a rerun is claimable as soon as the first run's verdict is written");
            assert!(flight_running, "a drain still waits for the run's work after its verdict");
        });
    }

    #[test]
    fn a_runs_and_its_jobs_time_split_into_waiting_and_running_and_add_up() {
        // mf-og6: the job's box start (not a fetch box's) divides its time; the run's starts with
        // its first job box. The two each add up to the duration kept for older readers.
        // A job permit, as the worker's threads have: run_commit's job threads take one.
        drop(crate::ci_spawn::test_permit());
        let f = crate::testfx::fx();
        std::fs::write(&f.forge.root.config, "[ci]\nsandbox = \"none\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/bin:/bin\"\nHOME = \"/tmp\"\n").unwrap();
        let d = tempfile::tempdir().unwrap();
        let (started, go) = (d.path().join("started"), d.path().join("go"));
        let workflow = format!("jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          touch \"{}\"\n          while [ ! -e \"{}\" ]; do sleep 0.05; done\n", started.display(), go.display());
        let sha = f.commit_file("main", None, ".mf/workflows/ci.yml", &workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![] };
        std::thread::scope(|sc| {
            let run = sc.spawn(|| run_commit(&f.forge, &job, None).unwrap());
            // Wait for the job's own script to be running (an event, not a guess at a delay),
            // then let it end.
            let t0 = Instant::now();
            while !started.exists() && t0.elapsed() < Duration::from_secs(30) {
                std::thread::sleep(Duration::from_millis(20));
            }
            let saw = started.exists();
            std::fs::write(&go, "").unwrap();
            run.join().unwrap();
            assert!(saw, "the job never began its script");
        });
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        assert_eq!(note.status, "pass", "{note:?}");
        let j = &note.jobs[0];
        assert!(j.box_started.is_some(), "the job box's start is kept: {j:?}");
        let (total, waited, ran) = (j.duration_s.unwrap(), j.waited_s.unwrap(), j.ran_s.unwrap());
        assert_eq!(waited + ran, total, "the job's split adds up to its duration: {j:?}");
        let (nt, nw, nr) = (note.duration_s.unwrap(), note.waited_s.unwrap(), note.ran_s.unwrap());
        assert_eq!(nw + nr, nt, "the run's split adds up to its duration: {note:?}");
        assert!(nw <= nt);
    }

    #[test]
    fn a_finished_runs_cleanup_leaves_a_newer_take_of_the_same_commit_in_flight() {
        // mf-gc2: a merge spools main's head (the branch's own sha) while the branch run ends, so
        // the worker that finishes must not remove the flight the next take just pushed.
        let put = |spool: i64| IN_FLIGHT.lock().unwrap().push(InFlight { repo: "r".into(), sha: "gc2-same-commit".into(), stage: Stage::Planning, spool: Some(spool) });
        put(1);
        put(2);
        flight_done(1);
        assert!(in_flight_waits("r", "gc2-same-commit", 7), "the newer take is still a run coming");
        flight_done(2);
        assert!(!in_flight_waits("r", "gc2-same-commit", 7), "both flights are done");
    }

    #[test]
    fn one_of_mfs_own_setup_steps_is_tried_once_more_and_a_second_failure_is_still_mfs() {
        // mf-cgr: a failure in mf's own setup before the box starts (writing the box's files, its
        // log, taking a fetched archive's copy) is mf's, not the job's. It is tried once more,
        // saying so, and a second failure is still mf's (the note's summary then starts "mf:").
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("job.log");
        let n = std::sync::atomic::AtomicUsize::new(0);
        let v = setup_retrying(&log, || {
            if n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return Err(anyhow::anyhow!("writing the box's run.sh: no space left on device"));
            }
            Ok(7)
        })
        .unwrap();
        assert_eq!(v, 7, "the second try's answer");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("microforge: retried: mf's own setup failed: writing the box's run.sh: no space left on device"), "{text}");
        let err = setup_retrying(&log, || Err::<(), _>(anyhow::anyhow!("copying the fetched archive into the box: input/output error"))).unwrap_err();
        assert!(ci_spawn::is_setup_failure(&err), "a second failure is still mf's: {err:#}");
        assert!(format!("{err:#}").starts_with("copying the fetched archive into the box"), "{err:#}");
    }

    #[test]
    fn a_job_passing_only_after_a_retry_is_pass_with_warnings_and_counts_over_time() {
        // mf-wqy.1: a nextest flaky test keeps the job/run pass so gates and queues go on, says
        // "pass with warnings" on the job and run, and is counted per test across runs.
        drop(crate::ci_spawn::test_permit());
        let f = crate::testfx::fx();
        ci_config(&f, None);
        let workflow = |tag: &str| {
            format!(
                "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: |\n          # {tag}\n          mkdir -p \"$MF_OUT\"\n          printf '%s\\n' '<testsuite><testcase name=\"tests::flaky\" classname=\"pkg\"><flakyFailure message=\"panicked\">thread &apos;tests::flaky&apos; panicked at src/lib.rs:8:9: first attempt fails</flakyFailure></testcase></testsuite>' > \"$MF_OUT/junit.xml\"\n"
            )
        };
        let note = run_ci_job(&f, "agent/mf-wqy-flaky-a", "", &workflow("one"));
        assert_eq!(note.status, "pass", "warnings do not fail the run: {note:?}");
        let j = &note.jobs[0];
        assert_eq!(j.status, "pass");
        assert_eq!(j.warnings.len(), 1, "{j:?}");
        let w = &j.warnings[0];
        assert_eq!((w.kind.as_str(), w.test.as_str(), w.file.as_deref(), w.line, w.retries, w.count), ("flaky", "tests::flaky", Some("src/lib.rs"), Some(8), 1, Some(1)));
        assert!(j.summary.as_deref().unwrap_or("").contains("pass with warnings"), "{j:?}");
        assert!(note.summary.as_deref().unwrap_or("").contains("passed with warnings"), "{note:?}");
        // A second run on another commit with the same test counts it again for the repo.
        let note2 = run_ci_job(&f, "agent/mf-wqy-flaky-b", "", &workflow("two"));
        let w2 = &note2.jobs[0].warnings[0];
        assert_eq!(w2.count, Some(2), "{note2:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let n: i64 = c.query_row("SELECT count FROM flaky_tests WHERE repo = 'r' AND test = 'tests::flaky'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
    }

    /// The fixture's mf.toml with CI that runs on this host, plus [lfs] when `lfs` is given.
    fn ci_config(f: &crate::testfx::Fx, lfs: Option<&crate::testfx::FakeS3>) {
        let mut cfg = "[ci]\nsandbox = \"none\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n".to_string();
        if let Some(s3) = lfs {
            let secret = f.d.path().join("lfs.secret");
            std::fs::write(&secret, "s").unwrap();
            cfg.push_str(&format!("[lfs]\ncache_gb = 1\nmax_object_mb = 8\n[lfs.s3]\nendpoint = \"{}\"\nbucket = \"b\"\nregion = \"r\"\nprefix = \"mf/\"\naccess_key_id = \"k\"\nsecret_file = \"{}\"\n", s3.url, secret.display()));
        }
        std::fs::write(&f.forge.root.config, cfg).unwrap();
    }

    fn upload_lfs(f: &crate::testfx::Fx, body: &[u8]) -> String {
        use sha2::Digest;
        let oid = hex::encode(sha2::Sha256::digest(body));
        let lfs = crate::lfs::Lfs::for_forge(&f.forge).unwrap().unwrap();
        lfs.upload("r", &oid, body.len() as u64, &mut std::io::Cursor::new(body)).unwrap();
        oid
    }

    fn pointer(body: &[u8]) -> String {
        use sha2::Digest;
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n", hex::encode(sha2::Sha256::digest(body)), body.len())
    }

    /// Run one job on `branch` with `workflow`, the commit also holding `pointer` as big.bin.
    fn run_ci_job(f: &crate::testfx::Fx, branch: &str, pointer: &str, workflow: &str) -> crate::base::CiNote {
        let _sha = f.commit_file(branch, Some("main"), "big.bin", pointer);
        let sha = f.commit_file(branch, None, ".mf/workflows/ci.yml", workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![] };
        run_commit(&f.forge, &job, None).unwrap();
        f.forge.ci_note(&f.bare, &sha).unwrap().unwrap()
    }

    #[test]
    fn ci_with_lfs_true_gets_the_objects_and_without_it_gets_the_pointers() {
        drop(crate::ci_spawn::test_permit());
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        ci_config(&f, Some(&s3));
        let body = b"the real LFS object, offline\n";
        let _oid = upload_lfs(&f, body);
        // No cached copy: the job's object is rebuilt from the store (its S3 here) as CI would.
        std::fs::remove_dir_all(f.forge.root.dir.join("lfs/cache")).unwrap();
        let ptr = pointer(body);
        let with_lfs = "jobs:\n  test:\n    lfs: true\n    steps:\n      - run: test \"$(cat big.bin)\" = 'the real LFS object, offline'\n";
        let note = run_ci_job(&f, "agent/mf-1l2.3-real", &ptr, with_lfs);
        assert_eq!(note.status, "pass", "lfs: true reads the object's bytes: {note:?}");
        // Without lfs: true the job sees the pointer file the commit holds, as it always has.
        let without = "jobs:\n  test:\n    steps:\n      - run: grep -q '^oid sha256:' big.bin\n";
        let note = run_ci_job(&f, "agent/mf-1l2.3-pointer", &ptr, without);
        assert_eq!(note.status, "pass", "without it the pointer stays: {note:?}");
    }

    #[test]
    fn a_job_with_lfs_true_whose_object_is_missing_fails_before_it_runs_naming_the_file() {
        drop(crate::ci_spawn::test_permit());
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        ci_config(&f, Some(&s3));
        let ptr = pointer(b"never uploaded\n");
        let ran = f.d.path().join("ran");
        let workflow = format!("jobs:\n  test:\n    lfs: true\n    steps:\n      - run: touch '{}'\n", ran.display());
        let note = run_ci_job(&f, "agent/mf-1l2.3-missing", &ptr, &workflow);
        assert_eq!(note.status, "error", "{note:?}");
        let summary = note.jobs[0].summary.as_deref().unwrap_or_default();
        assert!(summary.contains("big.bin"), "the summary names the file: {summary}");
        assert!(!ran.exists(), "the job's step never ran");
    }

    #[test]
    fn a_job_with_lfs_true_on_a_server_without_lfs_says_lfs_is_not_enabled() {
        drop(crate::ci_spawn::test_permit());
        let f = crate::testfx::fx();
        ci_config(&f, None);
        let workflow = "jobs:\n  test:\n    lfs: true\n    steps:\n      - run: 'true'\n";
        let note = run_ci_job(&f, "agent/mf-1l2.3-no-store", "version https://git-lfs.github.com/spec/v1\n", workflow);
        assert_eq!(note.status, "error", "{note:?}");
        let summary = note.jobs[0].summary.as_deref().unwrap_or_default();
        assert!(summary.contains("LFS isn't enabled on this server"), "{summary}");
    }

    #[test]
    fn rejects_bad_config() {
        assert!(parse(r#"sandbox = "docker""#).is_err());
        assert!(parse(r#"ro_binds = ["relative/path"]"#).is_err());
        assert!(parse(r#"typo_field = 1"#).is_err());
        assert!(parse("[profile.default]\ntimeout_s = 1").is_err());
    }
    #[test]
    fn mf_toml_sizes_read_as_mib_and_a_boxs_mean_is_kept() {
        assert_eq!((parse_mb("2g"), parse_mb("512m"), parse_mb("1536M"), parse_mb("7GiB"), parse_mb("x")), (Some(2048), Some(512), Some(1536), Some(7168), None));
    }

    #[test]
    fn only_the_boxs_own_last_mean_line_counts_never_one_the_job_printed() {
        // mf-a0a review: a job printing "mf-ci: mean memory 1 MiB" mustn't set its next reserve.
        let job_then_box = "mf-ci: mean memory 1 MiB (over 9 samples)\nmore output\nmf-ci: peak memory 900 MiB (sampled)\nmf-ci: mean memory 812 MiB (over 40 samples)\n";
        assert_eq!(mean_memory_of(job_then_box), Some(812));
        let short_job = "mf-ci: mean memory 1 MiB (over 9 samples)\nmf-ci: mean memory unknown (no sample)\n";
        assert_eq!(mean_memory_of(short_job), None, "the box said it had no sample: the job's own line doesn't count");
    }


    #[test]
    fn a_failing_branch_run_tells_its_owner_once_with_the_failing_job() {
        // mf-wbi.3: when a run on the branch's current head concludes, its owner hears through
        // wicket with the failing job, the failure's first lines and the log command.
        drop(crate::ci_spawn::test_permit());
        let f = crate::testfx::fx();
        let (url, got) = crate::testfx::fake_gateway();
        std::fs::write(
            &f.forge.root.config,
            format!("[ci]\nsandbox = \"none\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/bin:/bin\"\nHOME = \"/tmp\"\n[wake]\ngateway = \"{url}\"\n"),
        )
        .unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", crate::wake::WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        let branch = "agent/mf-8-fail";
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: echo boom >&2; exit 3\n";
        let sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", workflow);
        crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), "dev1").unwrap();
        let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![] };
        run_commit(&f.forge, &job, None).unwrap();
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        let b = &sent[0]["body"];
        assert_eq!(
            (sent[0]["to"].as_str(), b["kind"].as_str(), b["status"].as_str(), b["sha"].as_str()),
            (Some("spiffe://t/z/wicket-dev/a/dev1"), Some("ci_finished"), Some("fail"), Some(sha.as_str())),
            "{sent:?}"
        );
        assert_eq!(b["jobs"][0]["job"], "ci/test", "{b}");
        assert_eq!(b["jobs"][0]["summary"], "exit 3", "{b}");
        assert!(b["log"].as_str().unwrap().starts_with("mf ci log "), "{b}");
    }

    #[test]
    fn a_green_branch_run_requests_review_itself_and_a_draft_does_not() {
        // mf-wbi.3: in a repo with reviewers, a passing head with no verdict records itself as
        // requested and tells the reviewers, with the commit message as notes; a draft head
        // tells nobody.
        drop(crate::ci_spawn::test_permit());
        let f = crate::testfx::fx();
        let (url, got) = crate::testfx::fake_gateway();
        std::fs::write(
            &f.forge.root.config,
            format!("[ci]\nsandbox = \"none\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/bin:/bin\"\nHOME = \"/tmp\"\n[wake]\ngateway = \"{url}\"\n"),
        )
        .unwrap();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "rev1", crate::wake::WICKET, "spiffe://t/z/wicket-review/a/rev1").unwrap();
        let workflow = "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n";
        let branch = "agent/mf-9-green";
        let sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", workflow);
        let job = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{branch}"), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![] };
        run_commit(&f.forge, &job, None).unwrap();
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        let b = &sent[0]["body"];
        assert_eq!(
            (sent[0]["to"].as_str(), b["kind"].as_str(), b["branch"].as_str(), b["sha"].as_str(), b["ci"].as_str()),
            (Some("spiffe://t/z/wicket-review/a/rev1"), Some("review_requested"), Some(branch), Some(sha.as_str()), Some("pass")),
            "{sent:?}"
        );
        let row = f.forge.queue(Some("r")).unwrap().as_array().unwrap().iter().find(|r| r["ref"] == format!("refs/heads/{branch}")).cloned().unwrap();
        assert_eq!((row["requested"].as_bool(), row["note"].as_str()), (Some(true), Some(".mf/workflows/ci.yml")), "{row}");

        // A draft head whose CI passes asks nobody; a push starts a new head that does ask.
        let draft = "agent/mf-10-draft";
        let dsha = f.commit_file(draft, Some("main"), ".mf/workflows/ci.yml", workflow);
        f.forge.review_draft(&f.owner, "r", draft, true).unwrap();
        let djob = crate::hooks::Job { repo: "r".into(), git_ref: format!("refs/heads/{draft}"), sha: dsha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![] };
        run_commit(&f.forge, &djob, None).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(got.lock().unwrap().len(), 1, "a draft green head tells nobody: {:?}", got.lock().unwrap());
        assert_ne!(f.forge.review_show("r", draft).unwrap()["requested"], true);
    }

}
