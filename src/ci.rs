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

use crate::ci_spawn::{self, SpawnRunner};
use crate::config::Root;
use crate::forge::{CiNote, Forge, JobResult, MAIN, now};
use crate::git;
use crate::hooks::Job;
use crate::workflow::{self, PlannedJob};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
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
    #[serde(default)]
    env: BTreeMap<String, String>,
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
        let ci = crate::config::section(&root.config, "ci")?;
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
                Sandbox::Spawn(SpawnRunner { gateway: need(sp.gateway, "spawn.gateway")?, feed_port, start_timeout: Duration::from_secs(start_timeout_s) })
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
            p.ro_binds.extend(binds(&pc.ro_binds).with_context(|| format!("profile {name}"))?);
            p.overlays.extend(binds(&pc.overlays).with_context(|| format!("profile {name}"))?);
            p.env.extend(pc.env);
            p.boxed.image = pc.image.or(p.boxed.image);
            p.boxed.memory = pc.memory.unwrap_or(p.boxed.memory);
            p.boxed.cpus = pc.cpus.unwrap_or(p.boxed.cpus);
            profiles.insert(name, p);
        }
        profiles.insert("default".to_string(), default);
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

/// At most this many CI jobs at once, across every run: [ci] jobs, as
/// it was when the server started.
struct Permits {
    free: Mutex<usize>,
    freed: Condvar,
}

impl Permits {
    fn take(&self) -> PermitGuard<'_> {
        let mut f = self.free.lock().unwrap();
        while *f == 0 {
            f = self.freed.wait(f).unwrap();
        }
        *f -= 1;
        PermitGuard(self)
    }
}

struct PermitGuard<'a>(&'a Permits);

impl Drop for PermitGuard<'_> {
    fn drop(&mut self) {
        *self.0.free.lock().unwrap() += 1;
        self.0.freed.notify_one();
    }
}

static PERMITS: OnceLock<Permits> = OnceLock::new();

fn permits() -> &'static Permits {
    PERMITS.get().expect("spawn_worker sets the job permits before any job runs")
}

/// The commits whose run is in progress: a second push of the same commit
/// waits in the spool rather than run beside the first (they share a note).
static IN_FLIGHT: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// The worker: as many runs at once as [ci] jobs allows (each run's
/// jobs share the same `jobs` permits), each taking the next commit from the
/// spool.
pub fn spawn_worker(forge: Arc<Forge>, jobs: usize) {
    let _ = PERMITS.set(Permits { free: Mutex::new(jobs), freed: Condvar::new() });
    // Off the server's own thread, so it listens at once; the workers start
    // only once the sweep is done, so none of them takes a job first.
    let since = chrono::Utc::now();
    std::thread::spawn(move || {
        if let Err(e) = interrupted(&forge, since) {
            eprintln!("mf ci: marking interrupted runs: {e:#}");
        }
        match sweep_work(&forge.root.work_dir(), since) {
            Ok(0) => {}
            Ok(n) => eprintln!("mf ci: removed {n} working director(ies) a stopped server left"),
            Err(e) => eprintln!("mf ci: sweeping old working directories: {e:#}"),
        }
        start_workers(forge, jobs);
    });
}

/// Remove the jobs' working directories made before `since` (this server's
/// start): their jobs died with the server that made them. Returns how many.
pub fn sweep_work(dir: &Path, since: chrono::DateTime<chrono::Utc>) -> Result<usize> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Ok(0) };
    let since = std::time::SystemTime::from(since);
    let mut n = 0;
    for e in rd.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < since);
        if old && e.file_name().to_string_lossy().starts_with("mf-ci-") {
            std::fs::remove_dir_all(e.path()).with_context(|| format!("removing {}", e.path().display()))?;
            n += 1;
        }
    }
    Ok(n)
}

fn start_workers(forge: Arc<Forge>, jobs: usize) {
    for _ in 0..jobs {
        let forge = forge.clone();
        std::thread::spawn(move || {
            loop {
                match take(&forge) {
                    Ok(Some(job)) => {
                        if let Err(e) = run_commit(&forge, &job) {
                            eprintln!("mf ci: {}@{}: {e:#}", job.repo, &job.sha[..12.min(job.sha.len())]);
                        }
                        IN_FLIGHT.lock().unwrap().retain(|k| k != &(job.repo.clone(), job.sha.clone()));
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

/// At startup, before the worker takes a job: a note still `queued` or
/// `running` belongs to a run the previous server never finished (it was
/// stopped or restarted mid-job), since one worker runs one run at a time and
/// this one hasn't started. Each such note becomes an `error`, its unfinished
/// jobs too, so the gate says why and `mf ci run` may queue it again. Jobs
/// that passed stay passed. Only notes started before `since` (this worker's
/// start) are marked: one started later is another live server's, should two
/// ever share a data root. Returns how many notes it marked.
pub fn interrupted(forge: &Forge, since: chrono::DateTime<chrono::Utc>) -> Result<usize> {
    let mut n = 0;
    for name in forge.repo_list().map_err(|e| anyhow::anyhow!("{e:?}"))? {
        let repo = forge.repo(&name).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        for sha in git::note_list(&repo, crate::forge::CI_NOTES)? {
            let Ok(Some(mut note)) = forge.ci_note(&repo, &sha) else { continue };
            if note.status != "queued" && note.status != "running" {
                continue;
            }
            // A time this worker can't read isn't one it wrote: the note predates it.
            let before = chrono::DateTime::parse_from_rfc3339(&note.started).map_or(true, |t| t < since);
            if !before {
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
            forge.write_ci_note(&repo, &note).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            eprintln!("mf ci: {name}@{}: run {} was interrupted; marked error", &sha[..12.min(sha.len())], note.run);
            n += 1;
        }
    }
    Ok(n)
}

/// The oldest spooled commit no other worker is running, taken out of the spool.
fn take(forge: &Forge) -> Result<Option<Job>> {
    static TAKING: Mutex<()> = Mutex::new(());
    let _g = TAKING.lock().unwrap();
    let mut files: Vec<PathBuf> = std::fs::read_dir(forge.root.spool_dir())?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter(|p| !p.file_name().unwrap().to_string_lossy().starts_with('.'))
        .collect();
    files.sort();
    for f in files {
        let job: Result<Job> = std::fs::read(&f)
            .context("reading job")
            .and_then(|b| serde_json::from_slice(&b).context("parsing job"));
        match job {
            Ok(job) => {
                let key = (job.repo.clone(), job.sha.clone());
                let mut fl = IN_FLIGHT.lock().unwrap();
                if fl.contains(&key) {
                    continue; // its commit is running: later
                }
                fl.push(key);
                std::fs::remove_file(&f).ok();
                return Ok(Some(job));
            }
            Err(e) => {
                eprintln!("mf ci: dropping {}: {e:#}", f.display());
                std::fs::remove_file(&f).ok();
            }
        }
    }
    Ok(None)
}

fn next_run(forge: &Forge) -> Result<u64> {
    static NEXT: Mutex<()> = Mutex::new(());
    let _g = NEXT.lock().unwrap();
    let p = forge.root.logs_dir().join("next-run");
    let n: u64 = std::fs::read_to_string(&p).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(1);
    std::fs::write(&p, (n + 1).to_string())?;
    Ok(n)
}

/// The log file of one job of a run (`<run>-<workflow>.<job>.log`), or of the
/// run itself when it failed before any job started (`<run>.log`).
pub fn log_file(logs: &Path, run: u64, job: Option<&str>) -> PathBuf {
    match job {
        Some(j) => logs.join(format!("{run}-{}.log", j.replace('/', "."))),
        None => logs.join(format!("{run}.log")),
    }
}

/// Run every job a push of this commit triggers, and record one verdict.
fn run_commit(forge: &Forge, job: &Job) -> Result<()> {
    let repo = forge.repo(&job.repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let branch = job.git_ref.trim_start_matches("refs/heads/");
    // A job that passed for this commit is never run again. A commit that
    // passed runs only the jobs this ref adds (main's own jobs, after a merge);
    // with none, its verdict stays as it is.
    let prior = forge.ci_note(&repo, &job.sha).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let kept: Vec<JobResult> = prior
        .iter()
        .flat_map(|n| n.jobs.iter().filter(|j| j.status == "pass").map(|j| JobResult { run: j.run.or(Some(n.run)), ..j.clone() }))
        .collect();
    if prior.as_ref().is_some_and(|n| n.status == "pass") {
        let adds = workflow_files(&repo, &job.sha)
            .and_then(|f| workflow::plan(&f, branch))
            .map(|p| p.iter().any(|j| !kept.iter().any(|k| k.job == j.id)))
            .unwrap_or(false);
        if !adds {
            return Ok(());
        }
    }
    let run = next_run(forge)?;
    let logs = forge.root.logs_dir().join(&job.repo);
    std::fs::create_dir_all(&logs)?;
    let mut note = CiNote {
        status: "running".into(),
        run,
        sha: job.sha.clone(),
        git_ref: job.git_ref.clone(),
        started: now(),
        duration_s: None,
        summary: None,
        log: format!("mf ci log {run}"),
        pushed_by: Some(job.pushed_by.clone()).filter(|s| !s.is_empty()),
        on_behalf_of: job.on_behalf_of.clone(),
        jobs: vec![],
    };
    let write = |n: &CiNote| forge.write_ci_note(&repo, n).map_err(|e| anyhow::anyhow!("{e:?}"));
    write(&note)?;
    let t0 = Instant::now();

    let finish = |note: &mut CiNote, status: &str, summary: String| -> Result<()> {
        note.status = status.into();
        note.summary = Some(summary);
        note.duration_s = Some(t0.elapsed().as_secs());
        write(note)
    };
    // Planning failures (no workflows, a bad file, an unknown profile) are the
    // commit's own fault: an `error` verdict, explained in <run>.log.
    let fail_early = |note: &mut CiNote, why: String| -> Result<()> {
        std::fs::write(log_file(&logs, run, None), format!("microforge: {why}\n")).ok();
        finish(note, "error", why)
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
    let plan = match workflow::plan(&files, branch).and_then(|p| workflow::check_env_keys(&p).map(|_| p)) {
        Ok(p) if p.is_empty() => return fail_early(&mut note, format!("no workflow job runs on a push to {branch}")),
        Ok(p) => p,
        Err(e) => return fail_early(&mut note, format!("{e:#}")),
    };
    if let Some(j) = plan.iter().find(|j| !settings.profiles.contains_key(&j.runs_on)) {
        return fail_early(&mut note, format!("job {}: runs-on {:?} is not a runner profile on this server", j.id, j.runs_on));
    }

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
                summary: None,
                run: None,
            },
        })
        .collect();
    note.jobs.extend(kept.iter().filter(|k| !plan.iter().any(|j| j.id == k.job)).cloned());
    write(&note)?;

    // Each job runs once everything it needs has passed, in a thread of its
    // own, holding one of the server's job permits; one whose needs failed is
    // skipped. Jobs that passed before (kept) are already done.
    let work_dir = forge.root.work_dir();
    let note_m = Mutex::new(note);
    let write_m = |n: &CiNote| write(n);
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
                    let need = |name: &String| n.jobs.iter().find(|r| &r.job == name).map(|r| r.status.clone());
                    let states: Vec<(String, Option<String>)> = pj.needs.iter().map(|x| (x.clone(), need(x))).collect();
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
                    started[i] = true;
                    running += 1;
                    let done_tx = done_tx.clone();
                    let (note_m, settings, logs, repo, main, work_dir) = (&note_m, &settings, &logs, &repo, &main, &work_dir);
                    let write_m = &write_m;
                    sc.spawn(move || {
                        let _permit = permits().take();
                        let profile = &settings.profiles[&pj.runs_on];
                        let timeout = match pj.timeout_minutes {
                            Some(m) => profile.timeout.min(Duration::from_secs(m * 60)),
                            None => profile.timeout,
                        };
                        {
                            let mut n = note_m.lock().unwrap();
                            n.jobs[i].status = "running".into();
                            n.jobs[i].started = Some(now());
                            write_m(&n).ok();
                        }
                        let jt = Instant::now();
                        let log = log_file(logs, run, Some(&pj.id));
                        let ctx = JobCtx { repo, sha: &job.sha, git_ref: &job.git_ref, main: main.as_deref(), work: work_dir };
                        let (status, summary) = match execute(&ctx, pj, &log, &settings.sandbox, profile, timeout) {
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
                                std::fs::write(&log, format!("microforge: {e:#}\n")).ok();
                                ("error", format!("{e:#}"))
                            }
                        };
                        let mut n = note_m.lock().unwrap();
                        n.jobs[i].status = status.into();
                        n.jobs[i].summary = Some(summary);
                        n.jobs[i].duration_s = Some(jt.elapsed().as_secs());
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
        }
    })?;
    let mut note = note_m.into_inner().unwrap();

    let count = |s: &str| note.jobs.iter().filter(|j| j.status == s).count();
    let (status, summary) = if count("error") > 0 {
        ("error", format!("{} of {} jobs errored", count("error"), note.jobs.len()))
    } else if count("pass") == note.jobs.len() {
        ("pass", format!("{} job(s) passed", note.jobs.len()))
    } else {
        let failed: Vec<&str> = note.jobs.iter().filter(|j| j.status != "pass").map(|j| j.job.as_str()).collect();
        ("fail", format!("not passed: {}", failed.join(", ")))
    };
    finish(&mut note, status, summary.clone())?;

    // A failure on a branch already put up for review needs the owner to know
    // the request is stale; failures on unrequested work are the agent's.
    if status != "pass" && forge.ever_requested(&repo, &job.sha).unwrap_or(false) {
        let issue = crate::forge::issue_of(&job.git_ref);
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

/// The commit's workflow files, `(file stem, text)`, read from git (not a
/// checkout), sorted by name.
fn workflow_files(repo: &Path, sha: &str) -> Result<Vec<(String, String)>> {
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
    repo: &'a Path,
    sha: &'a str,
    git_ref: &'a str,
    main: Option<&'a str>,
    /// Where the job's working directory goes (MF_ROOT/work).
    work: &'a Path,
}

/// One job: a fresh checkout, the job's steps as a script outside it, run in
/// the sandbox with the profile's paths and env.
fn execute(ctx: &JobCtx, job: &PlannedJob, log_path: &Path, sandbox: &Sandbox, profile: &Profile, timeout: Duration) -> Result<Outcome> {
    std::fs::create_dir_all(ctx.work)?;
    let tmp = tempfile::Builder::new().prefix("mf-ci-").tempdir_in(ctx.work)?;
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
    run_git(&["-c", "advice.detachedHead=false", "checkout", "--quiet", "--detach", ctx.sha], Some(&work))?;
    run_git(&["remote", "remove", "origin"], Some(&work))?;
    // A local main, so jobs can compare against it (e.g. "what changed").
    if let Some(m) = ctx.main {
        run_git(&["branch", "--force", "main", m], Some(&work))?;
    }
    let script = boxdir.join("job.sh");
    std::fs::write(&script, workflow::script(job))?;

    let mut env = profile.env.clone();
    env.insert("MF_SHA".into(), ctx.sha.into());
    env.insert("MF_REF".into(), ctx.git_ref.into());
    env.insert("MF_JOB".into(), job.id.clone());
    if let Some(m) = ctx.main {
        env.insert("MF_BASE".into(), m.into());
    }

    let log = std::fs::File::create(log_path)?;
    if let Sandbox::Spawn(r) = sandbox {
        std::fs::write(boxdir.join("run.sh"), box_prelude_in(&env, "\"$MF_BOX\"", &profile.ro_binds, &profile.overlays))?;
        let feed = ci_spawn::Feed::shared(r.feed_port)?;
        feed.offer_to_children(&r.gateway)?;
        let name = box_name(job);
        let child = ci_spawn::Child { name: &name, image: profile.boxed.image.as_deref(), memory: &profile.boxed.memory, cpus: profile.boxed.cpus };
        return Ok(match ci_spawn::run(r, feed, &child, &boxdir, log, timeout)? {
            ci_spawn::Ended::Exited(c) => Outcome::Exited(c),
            ci_spawn::Ended::Box(why) => {
                let mut f = std::fs::OpenOptions::new().append(true).open(log_path)?;
                std::io::Write::write_all(&mut f, format!("\nmicroforge: the job's box ended without a status: {why}\n").as_bytes())?;
                Outcome::BoxFailed(-1)
            }
            ci_spawn::Ended::TimedOut => Outcome::TimedOut,
        });
    }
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
            c.arg("--ro-bind").arg(&script).arg("/mf/job.sh");
            c.args(["--chdir", "/work", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv"]);
            for (k, v) in &env {
                c.arg("--setenv").arg(k).arg(v);
            }
            c.args(["--setenv", "MF_WORK", "/work"]).args(["bash", "/mf/job.sh"]);
            c
        }
        Sandbox::Wicket(w) => {
            std::fs::write(boxdir.join("run.sh"), box_prelude_in(&env, "/workspace", &profile.ro_binds, &profile.overlays))?;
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
            c.arg(&script).current_dir(&work).env_clear().envs(&env).env("HOME", tmp.path()).env("MF_WORK", &work);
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
    // A box stops itself at its zone's timeout; mf waits a little longer for it.
    let deadline = Instant::now() + timeout + if boxed { BOX_GRACE } else { Duration::ZERO };
    loop {
        if let Some(st) = child.try_wait()? {
            let code = st.code().unwrap_or(-1);
            return Ok(match (boxed, code) {
                (true, 0) => Outcome::Exited(0),
                (true, c) => Outcome::BoxFailed(c),
                (false, c) => Outcome::Exited(c),
            });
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
        PlannedJob { id: id.into(), runs_on: "default".into(), needs: vec![], env: BTreeMap::new(), timeout_minutes: None, steps: vec![] }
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
        assert_eq!(s.sandbox, Sandbox::Spawn(SpawnRunner { gateway: "http://g/mcp".into(), feed_port: 8471, start_timeout: Duration::from_secs(300) }));
        assert_eq!(s.profiles["rust"].boxed.image.as_deref(), Some("ci-rust@sha256:00"));
        assert_eq!(s.profiles["rust"].boxed.memory, "2g");
        let s = parse("sandbox = \"spawn\"\n[spawn]\ngateway = \"http://gw:1/mcp\"\nfeed_port = 9000\nstart_timeout_s = 60\n").unwrap();
        assert_eq!(s.sandbox, Sandbox::Spawn(SpawnRunner { gateway: "http://gw:1/mcp".into(), feed_port: 9000, start_timeout: Duration::from_secs(60) }));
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
    fn the_shipped_in_box_spawn_config_parses() {
        let doc: toml::Table = toml::from_str(include_str!("../deploy/wicket/program/mf.toml")).unwrap();
        let s = Settings::from_config(doc["ci"].clone().try_into().unwrap()).unwrap();
        assert!(matches!(s.sandbox, Sandbox::Spawn(_)));
        assert_eq!(s.profiles["wicket"].boxed.memory, "8g");
        // What mf spawns must be what mf.yaml lets it: the CI image among zone.images, and every
        // profile's box within program.children, or wicket refuses the spawn at run time.
        let y: serde_yaml::Value = serde_yaml::from_str(include_str!("../deploy/wicket/mf.yaml")).unwrap();
        let images: Vec<&str> = y["zone"]["images"].as_sequence().unwrap().iter().filter_map(|v| v.as_str()).collect();
        let gib = |m: &str| m.trim_end_matches('g').parse::<u64>().unwrap();
        let (max_mem, max_cpus) = (gib(y["program"]["children"]["memory"].as_str().unwrap()), y["program"]["children"]["cpus"].as_u64().unwrap());
        for (name, p) in &s.profiles {
            assert!(images.contains(&p.boxed.image.as_deref().unwrap()), "profile {name}'s image isn't in mf.yaml's zone.images");
            assert!(gib(&p.boxed.memory) <= max_mem && u64::from(p.boxed.cpus) <= max_cpus, "profile {name} is bigger than program.children");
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
    fn rejects_bad_config() {
        assert!(parse(r#"sandbox = "docker""#).is_err());
        assert!(parse(r#"ro_binds = ["relative/path"]"#).is_err());
        assert!(parse(r#"typo_field = 1"#).is_err());
        assert!(parse("[profile.default]\ntimeout_s = 1").is_err());
    }
}
