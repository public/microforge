//! `[ci]` in the server's mf.toml: how CI runs jobs (mf-b38.4, split out of ci.rs). Settings are
//! re-read for every run and never come from the branch under test. What parses and checks them
//! changes with mf.toml's `[ci]`, not with how a run is planned or a job executed, and the files
//! that only need to know what a profile or the sandbox is (release, ci_nodes, wake, issues) read
//! them here rather than through ci.rs.

use crate::base::MAIN;
use crate::config::Root;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use crate::ci_spawn::{self, SpawnRunner};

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
    /// The most job processes this server starts itself at once, across all runs (bwrap, none,
    /// wicket run). It bounds nothing else (mf-8o9.3.4): runs aren't held back by it, and a spawn
    /// sandbox's boxes wait in the line for wicket's room.
    jobs: Option<usize>,
    sandbox: Option<String>,
    wicket: Option<WicketConfig>,
    spawn: Option<SpawnConfig>,
    image: Option<String>,
    memory: Option<String>,
    cpus: Option<u32>,
    /// `false`: no reserve is sent, so wicket reserves each job box's whole `cpus` limit (mf-v3lw). Default on.
    cpu_reserve: Option<bool>,
    /// `[ci.cpus_reserve.<repo>]`: job id = the vCPUs its box reserves (mf-v3lw).
    #[serde(default)]
    cpus_reserve: BTreeMap<String, BTreeMap<String, f64>>,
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
    /// What people call wicket's built-in node "local" (mf-8h24), e.g. "home1".
    local_node: Option<String>,
    /// The most GitHub boxes at once (mf-200p; default 6): each mostly sleeps, but takes one of
    /// mf's child slots from job boxes while it waits for GitHub's run. 0: no job goes to GitHub.
    github_boxes: Option<usize>,
}

/// One entry of `[ci.spawn.fetch] reach`: a host name, or `{ host, paths }` to reach it only at
/// those paths (mf-zumk).
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ReachConfig {
    Host(String),
    Paths(PathsConfig),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PathsConfig {
    host: String,
    paths: Vec<String>,
}

/// `[ci.spawn.fetch]`: the box that downloads a job's crates before it (mf-wgx.10).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchConfig {
    reach: Option<Vec<ReachConfig>>,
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
    /// Its job boxes keep a warm cargo build directory on their node (mf-9yp, wicket's warm
    /// directories), for sandbox = "spawn": a job starts from the last build main published.
    warm_target: Option<bool>,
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

/// The vCPUs a zone reserves at least (wicket's subset rule refuses a child's reserve below it).
pub const CPU_RESERVE_FLOOR: f64 = 0.25;

/// What each job box reserves of its node's vCPUs (mf-v3lw), beside its `cpus` limit.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CpuReserve {
    /// `[ci] cpu_reserve = false`: no reserve is sent, so wicket reserves the box's whole `cpus` limit.
    pub off: bool,
    /// repo -> job id -> vCPUs, fixed numbers from `[ci.cpus_reserve.<repo>]`.
    pub values: BTreeMap<String, BTreeMap<String, f64>>,
}

impl CpuReserve {
    /// What a job's box asks to reserve: its configured value, or with none (no history) its whole
    /// `limit`; never below the zone's floor nor above the limit. None when off.
    pub fn for_job(&self, repo: &str, job: &str, limit: u32) -> Option<f64> {
        if self.off {
            return None;
        }
        let limit = f64::from(limit);
        let v = self.values.get(repo).and_then(|m| m.get(job)).copied().unwrap_or(limit);
        Some(v.min(limit).max(CPU_RESERVE_FLOOR))
    }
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
    /// Whether its job boxes keep a warm cargo build directory (mf-9yp).
    pub warm_target: bool,
    /// Where its job boxes go (sandbox = "spawn"): the nodes tried first, and the only ones allowed.
    pub prefer: Vec<String>,
    pub only: Vec<String>,
    /// What its job boxes reserve of the node's vCPUs (mf-v3lw).
    pub cpu_reserve: CpuReserve,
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
                        let reach: Vec<ci_spawn::Reach> = need(f.reach, "spawn.fetch.reach")?
                            .into_iter()
                            .map(|r| match r {
                                ReachConfig::Host(host) => Ok(ci_spawn::Reach { host, paths: vec![] }),
                                ReachConfig::Paths(p) if !p.paths.is_empty() && p.paths.iter().all(|g| g.starts_with('/')) => Ok(ci_spawn::Reach { host: p.host, paths: p.paths }),
                                ReachConfig::Paths(p) => bail!("mf.toml: [ci.spawn.fetch] reach: {}'s paths are globs starting with /", p.host),
                            })
                            .collect::<Result<_>>()?;
                        if reach.is_empty() || reach.iter().any(|r| r.host.is_empty() || r.host.contains('/') || r.host.contains(':')) {
                            bail!("mf.toml: [ci.spawn.fetch] reach is a list of host names, each alone or as {{ host, paths }}");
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
                Sandbox::Spawn(SpawnRunner { gateway: need(sp.gateway, "spawn.gateway")?, feed_port, start_timeout: Duration::from_secs(start_timeout_s), fetch, git, local_node: sp.local_node.filter(|n| !n.is_empty()), github_boxes: sp.github_boxes.unwrap_or(crate::ci_github::BOXES_AT_ONCE) })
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
            warm_target: false,
            prefer: vec![],
            only: vec![],
            cpu_reserve: CpuReserve { off: cfg.cpu_reserve == Some(false), values: cfg.cpus_reserve },
        };
        if let Some((r, j, v)) = default.cpu_reserve.values.iter().flat_map(|(r, m)| m.iter().map(move |(j, v)| (r, j, *v))).find(|(_, _, v)| !v.is_finite() || *v <= 0.0) {
            bail!("mf.toml: [ci.cpus_reserve.{r}] {j} = {v}: a number of vCPUs above 0");
        }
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
            if pc.warm_target == Some(true) {
                if !matches!(&sandbox, Sandbox::Spawn(_)) {
                    bail!("mf.toml: [ci.profile.{name}] warm_target keeps a wicket warm directory: it needs sandbox = \"spawn\"");
                }
                p.warm_target = true;
            }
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

/// What a quick check of bubblewrap found: `bwrap --ro-bind / / --unshare-all true`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BwrapCheck {
    Works,
    Missing,
    Refused(String),
    /// The check couldn't tell (it timed out, say): say nothing rather than guess.
    Unknown,
}

/// How long a bubblewrap check may take before it is killed (a short limit: mf serve warns and
/// starts, and a failed job's hint doesn't hang).
const BWRAP_CHECK_LIMIT: Duration = Duration::from_secs(3);

/// What running `sandbox = "none"` means, in the same words the docs use.
const SANDBOX_NONE: &str = "run tests as your user with nothing in between (only for trying mf out with code you trust)";

/// Checks whether bubblewrap can make a sandbox here, in a few seconds at most.
pub fn bwrap_check() -> BwrapCheck {
    bwrap_check_at(std::path::Path::new("bwrap"), BWRAP_CHECK_LIMIT)
}

/// bubblewrap's own first stderr line, trimmed and at most 200 characters: what it said failed.
fn first_stderr_line(stderr: &str) -> Option<String> {
    stderr.lines().map(str::trim).find(|l| !l.is_empty()).map(|l| l.chars().take(200).collect())
}

fn bwrap_check_at(bin: &std::path::Path, limit: Duration) -> BwrapCheck {
    let Ok(mut stderr) = tempfile::tempfile() else { return BwrapCheck::Unknown };
    let Ok(child_stderr) = stderr.try_clone() else { return BwrapCheck::Unknown };
    let mut child = match Command::new(bin)
        .args(["--ro-bind", "/", "/", "--unshare-all", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(child_stderr))
        .spawn()
    {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BwrapCheck::Missing,
        Err(e) => return BwrapCheck::Refused(e.to_string()),
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(s)) if s.success() => return BwrapCheck::Works,
            Ok(Some(s)) => {
                use std::io::{Read as _, Seek as _, SeekFrom};
                let _ = stderr.seek(SeekFrom::Start(0));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                while raw.len() < 4096 {
                    match stderr.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let take = n.min(4096 - raw.len());
                            raw.extend_from_slice(&buf[..take]);
                        }
                    }
                }
                let said = String::from_utf8_lossy(&raw);
                let why = first_stderr_line(&said).unwrap_or_else(|| format!("bwrap --ro-bind / / --unshare-all true failed: {s}"));
                return BwrapCheck::Refused(why);
            }
            Ok(None) => {
                if start.elapsed() >= limit {
                    let _ = child.kill();
                    let _ = child.wait();
                    return BwrapCheck::Unknown;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return BwrapCheck::Unknown;
            }
        }
    }
}

fn bwrap_refused(why: &str) -> String {
    format!(
        "bubblewrap is installed but can't make a sandbox here ({why}): check whether this system allows user namespaces and bwrap's setuid helper, or set sandbox = \"none\" in [ci] of mf.toml to {SANDBOX_NONE}"
    )
}

/// Why a job with `sandbox = "bwrap"` can't start here, naming the package and the setting.
pub fn bwrap_job_error(check: &BwrapCheck) -> Option<String> {
    match check {
        BwrapCheck::Works | BwrapCheck::Unknown => None,
        BwrapCheck::Missing => Some(format!(
            "starting the job: bubblewrap is not installed: install the bubblewrap package (on Debian or Ubuntu: sudo apt install bubblewrap), or set sandbox = \"none\" in [ci] of mf.toml to {SANDBOX_NONE}"
        )),
        BwrapCheck::Refused(why) => Some(format!("starting the job: {}", bwrap_refused(why))),
    }
}

/// The hint added to a failed `sandbox = "bwrap"` job's log and summary, when the check after it
/// is sure bubblewrap can't make a sandbox here. Unknown or Missing says nothing.
pub fn bwrap_failed_hint(check: &BwrapCheck) -> Option<String> {
    match check {
        BwrapCheck::Refused(why) => Some(bwrap_refused(why)),
        BwrapCheck::Works | BwrapCheck::Missing | BwrapCheck::Unknown => None,
    }
}

/// What `mf serve` warns at its start when bubblewrap can't run, without stopping or changing
/// anything.
pub fn bwrap_serve_warning(check: &BwrapCheck) -> Option<String> {
    match check {
        BwrapCheck::Works | BwrapCheck::Unknown => None,
        BwrapCheck::Missing => Some(format!(
            "bubblewrap is not installed: CI jobs with sandbox = \"bwrap\" will fail to start; install the bubblewrap package (on Debian or Ubuntu: sudo apt install bubblewrap), or set sandbox = \"none\" in [ci] of mf.toml to {SANDBOX_NONE}"
        )),
        BwrapCheck::Refused(why) => Some(format!(
            "bubblewrap can't make a sandbox here ({why}): CI jobs with sandbox = \"bwrap\" will fail to start; check whether this system allows user namespaces and bwrap's setuid helper, or set sandbox = \"none\" in [ci] of mf.toml to {SANDBOX_NONE}"
        )),
    }
}

/// mf's wicket gateway (`[ci.spawn] gateway`), when it runs as a wicket program.
pub fn gateway(root: &crate::config::Root) -> Option<String> {
    let settings = match Settings::load(root) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mf ci: reading the gateway setting: {e:#}");
            return None;
        }
    };
    match settings.sandbox {
        Sandbox::Spawn(r) => Some(r.gateway),
        _ => None,
    }
}

#[cfg(test)]
/// A `[ci]` body, with the required keys a test doesn't name filled in.
pub(crate) fn parse(s: &str) -> Result<Settings> {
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

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn cpu_reserve_settings() {
        // mf-v3lw: a configured value, the full limit for a job with none, the zone's floor, the off switch (none sent).
        let s = parse("sandbox = \"spawn\"\ncpus = 4\n[spawn]\ngateway = \"http://g/mcp\"\nfeed_port = 1\nstart_timeout_s = 60\n[cpus_reserve.wicket]\n\"tests/tests\" = 3.5\n\"ci/checks\" = 0.1\n[cpus_reserve.microforge]\ntest = 3\n").unwrap();
        let cr = &s.profiles["default"].cpu_reserve;
        assert_eq!(cr.for_job("wicket", "tests/tests", 4), Some(3.5));
        assert_eq!(cr.for_job("microforge", "test", 4), Some(3.0));
        assert_eq!(cr.for_job("microforge", "new-job", 4), Some(4.0), "no value: its whole limit, not 1");
        assert_eq!(cr.for_job("wicket", "ci/checks", 4), Some(0.25), "never below the zone's floor");
        assert_eq!(cr.for_job("microforge", "test", 2), Some(2.0), "never above its limit");
        let off = parse("sandbox = \"spawn\"\ncpu_reserve = false\n[spawn]\ngateway = \"http://g/mcp\"\nfeed_port = 1\nstart_timeout_s = 60\n[cpus_reserve.microforge]\ntest = 3\n").unwrap();
        assert_eq!(off.profiles["default"].cpu_reserve.for_job("microforge", "test", 4), None, "off: none sent (wicket reserves the whole limit)");
        assert!(parse("[cpus_reserve.microforge]\ntest = 0\n").is_err());
    }

    #[test]
    fn spawn_settings() {
        let s = parse("sandbox = \"spawn\"\nmemory = \"2g\"\n[spawn]\ngateway = \"http://g/mcp\"\nfeed_port = 8471\nstart_timeout_s = 300\n[profile.rust]\nimage = \"ci-rust@sha256:00\"\n").unwrap();
        assert_eq!(s.sandbox, Sandbox::Spawn(SpawnRunner { gateway: "http://g/mcp".into(), feed_port: 8471, start_timeout: Duration::from_secs(300), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 }));
        assert_eq!(s.profiles["rust"].boxed.image.as_deref(), Some("ci-rust@sha256:00"));
        assert_eq!(s.profiles["rust"].boxed.memory, "2g");
        let s = parse("sandbox = \"spawn\"\n[spawn]\ngateway = \"http://gw:1/mcp\"\nfeed_port = 9000\nstart_timeout_s = 60\n").unwrap();
        assert_eq!(s.sandbox, Sandbox::Spawn(SpawnRunner { gateway: "http://gw:1/mcp".into(), feed_port: 9000, start_timeout: Duration::from_secs(60), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 }));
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
    fn a_fetch_reach_with_paths_names_at_least_one() {
        // mf-zumk: none would be the whole host.
        let with = |paths: &str| parse(&format!("sandbox = \"spawn\"\n[spawn]\ngateway = \"http://g/mcp\"\nfeed_port = 1\nstart_timeout_s = 60\n[spawn.fetch]\nmemory = \"1g\"\ncpus = 1\ntimeout_s = 60\nseed = \"/seed\"\nskip = []\nreach = [{{ host = \"codeload.github.com\", paths = {paths} }}]\n"));
        with("[\"/public/*/tar.gz/**\"]").unwrap();
        for bad in ["[]", "[\"public/**\"]"] {
            let e = format!("{:#}", with(bad).unwrap_err());
            assert!(e.contains("paths are globs starting with /"), "{bad}: {e}");
        }
    }

    #[test]
    fn the_shipped_in_box_spawn_config_parses() {
        let doc: toml::Table = toml::from_str(include_str!("../deploy/wicket/program/mf.toml")).unwrap();
        let s = Settings::from_config(doc["ci"].clone().try_into().unwrap()).unwrap();
        // The fetch box's codeload is at public's archives alone (mf-zumk), and mf's own zone reaches it.
        let Sandbox::Spawn(runner) = &s.sandbox else { panic!("spawn") };
        let codeload = runner.fetch.as_ref().unwrap().reach.iter().find(|r| r.host == "codeload.github.com").expect("codeload");
        assert_eq!(codeload.paths, ["/public/*/tar.gz/**"]);
        let zone: serde_yaml::Value = serde_yaml::from_str(include_str!("../deploy/wicket/mf.yaml")).unwrap();
        assert!(zone["zone"]["reach"].as_sequence().unwrap().iter().any(|r| r["host"].as_str() == Some("codeload.github.com") && r["paths"][0].as_str() == Some("/public/*/tar.gz/**")));
        assert_eq!(s.profiles["wicket"].boxed.memory, "7g");
        assert_eq!(s.profiles["wicket-medium"].boxed.memory, "4g");
        // The reserves Alex approved (mf-v3lw, 2026-12-22), by workflow stem/job, each within the
        // limit of the profile its job runs on.
        let r = |p: &str, repo: &str, job: &str| s.profiles[p].cpu_reserve.for_job(repo, job, s.profiles[p].boxed.cpus);
        assert_eq!(r("rust", "microforge", "ci/test"), Some(3.0));
        assert_eq!(r("rust", "microforge", "build/build"), Some(2.5));
        assert_eq!(r("wicket-medium", "wicket", "tests/tests"), Some(3.5), "tests/tests runs on wicket");
        assert_eq!(r("wicket", "wicket", "tests/tests"), Some(3.5));
        assert_eq!(r("wicket-medium", "wicket", "tests/clippy"), Some(3.0));
        assert_eq!(r("wicket-medium", "wicket", "ci/clippy"), Some(2.75));
        assert_eq!(r("wicket-small", "wicket", "ci/checks"), Some(1.5));
        assert_eq!(r("wicket", "wicket", "build/build"), Some(3.25));
        assert_eq!(r("rust", "footprint", "ci/test"), Some(3.0));
        assert_eq!(r("rust", "footprint", "build/build"), Some(1.5));
        // mf's own tests: compiling the unit-test harness peaks over 2 GiB (mf-pte4).
        assert_eq!(s.profiles["rust"].boxed.memory, "3g");
        // mf-ika0: mf's own jobs prefer wicket-n2 then home1 (ovh only when neither has room),
        // footprint's `rust` stays on home1; the cpus are the same, the memory is mf's own (mf-bo6c).
        assert_eq!(s.profiles["mf-rust"].prefer, ["wicket-n2", "local"]);
        assert_eq!(s.profiles["rust"].prefer, ["local"]);
        assert_eq!((s.profiles["mf-rust"].boxed.memory.as_str(), s.profiles["mf-rust"].boxed.cpus), ("4g", s.profiles["rust"].boxed.cpus));
        assert_eq!(r("mf-rust", "microforge", "ci/test"), Some(3.0));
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
        assert_eq!(y["zone"]["own"]["limits"]["memory"].as_str(), Some("3g"));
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

    fn fake_bwrap(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("bwrap");
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn the_bubblewrap_check_says_missing_refused_and_works_and_keeps_a_short_time_limit() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(bwrap_check_at(&d.path().join("missing"), Duration::from_secs(1)), BwrapCheck::Missing);
        let refused = fake_bwrap(d.path(), "#!/bin/sh\necho 'bwrap: Creating new namespace failed: Operation not permitted' >&2\nexit 1\n");
        match bwrap_check_at(&refused, Duration::from_secs(1)) {
            BwrapCheck::Refused(why) => assert_eq!(why, "bwrap: Creating new namespace failed: Operation not permitted"),
            other => panic!("expected Refused, got {other:?}"),
        }
        // Only the first stderr line, trimmed and at most 200 characters.
        let many = fake_bwrap(d.path(), "#!/bin/sh\necho '  first line  ' >&2\necho 'second line' >&2\nexit 1\n");
        match bwrap_check_at(&many, Duration::from_secs(1)) {
            BwrapCheck::Refused(why) => assert_eq!(why, "first line"),
            other => panic!("expected Refused, got {other:?}"),
        }
        let long_line = "x".repeat(250);
        let long = fake_bwrap(d.path(), &format!("#!/bin/sh\necho '{long_line}' >&2\nexit 1\n"));
        match bwrap_check_at(&long, Duration::from_secs(1)) {
            BwrapCheck::Refused(why) => assert_eq!(why, "x".repeat(200)),
            other => panic!("expected Refused, got {other:?}"),
        }
        let works = fake_bwrap(d.path(), "#!/bin/sh\nexit 0\n");
        assert_eq!(bwrap_check_at(&works, Duration::from_secs(1)), BwrapCheck::Works);
        let slow = fake_bwrap(d.path(), "#!/bin/sh\nexec sleep 30\n");
        let t = std::time::Instant::now();
        assert_eq!(bwrap_check_at(&slow, Duration::from_millis(100)), BwrapCheck::Unknown, "a timeout can't tell: no guess");
        assert!(t.elapsed() < Duration::from_secs(3), "the check has a short time limit: {:?}", t.elapsed());
        for (check, want) in [(BwrapCheck::Missing, "bubblewrap package"), (BwrapCheck::Refused("boom".into()), "sandbox = \"none\"")] {
            let text = bwrap_job_error(&check).unwrap();
            assert!(text.contains("bubblewrap") && text.contains("sandbox = \"none\"") && text.contains("as your user") && text.contains("only for trying mf out with code you trust") && text.contains(want), "{text}");
            let warn = bwrap_serve_warning(&check).unwrap();
            assert!(warn.contains("bubblewrap") && warn.contains("sandbox = \"none\"") && warn.contains("as your user"), "{warn}");
        }
        let refused = BwrapCheck::Refused("bwrap: Creating new namespace failed: Operation not permitted".into());
        let hint = bwrap_failed_hint(&refused).unwrap();
        assert!(hint.contains("bwrap: Creating new namespace failed: Operation not permitted") && hint.contains("sandbox = \"none\"") && !hint.contains("starting the job"), "{hint}");
        for check in [BwrapCheck::Works, BwrapCheck::Missing, BwrapCheck::Unknown] {
            assert!(bwrap_failed_hint(&check).is_none(), "no hint for {check:?}");
        }
        assert!(bwrap_job_error(&BwrapCheck::Unknown).is_none());
        assert!(bwrap_serve_warning(&BwrapCheck::Works).is_none());
        assert!(bwrap_serve_warning(&BwrapCheck::Unknown).is_none());
    }

    #[test]
    fn the_host_config_example_loads_has_a_localhost_web_section_and_no_our_installation() {
        let text = include_str!("../deploy/mf.toml.example");
        for bad in ["/home/alexs", "alex", "/home/", "microforge/ci-rust", "cpus_reserve.microforge", "cpus_reserve.wicket", "cpus_reserve.footprint"] {
            assert!(!text.contains(bad), "the host example still mentions our installation: {bad}");
        }
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("mf.toml");
        std::fs::write(&path, text).unwrap();
        let serve = crate::config::serve::Serve::load(&path).unwrap();
        assert_eq!(serve.listen, "127.0.0.1:8470");
        let mut root = crate::config::Root::new(d.path());
        root.config = path.clone();
        let ci = Settings::load(&root).unwrap();
        assert_eq!(ci.sandbox, Sandbox::Bwrap);
        assert!(crate::passkeys::WebConfig::load(&root).unwrap().is_none(), "the [web] example starts commented out");
        let mut out = Vec::new();
        let lines: Vec<&str> = text.lines().collect();
        let mut i = 0;
        let mut saw_web = false;
        while i < lines.len() {
            if lines[i].trim() == "# [web]" {
                saw_web = true;
                out.push("[web]".to_string());
                i += 1;
                while i < lines.len() && lines[i].trim_start().starts_with("# ") {
                    out.push(lines[i].trim_start().strip_prefix("# ").unwrap().to_string());
                    i += 1;
                }
                continue;
            }
            out.push(lines[i].to_string());
            i += 1;
        }
        assert!(saw_web, "the host example has a commented [web] section");
        std::fs::write(&path, out.join("\n")).unwrap();
        let web = crate::passkeys::WebConfig::load(&root).unwrap().expect("the commented [web] example works when uncommented");
        assert_eq!((web.origin.as_str(), web.rp_id.as_str()), ("http://localhost:8470", "localhost"));
    }
}
