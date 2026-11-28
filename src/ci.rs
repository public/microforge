//! The CI worker. It takes jobs from the spool, reads the commit's workflows
//! (`.mf/workflows/*.yml`), and runs each triggered job in a fresh checkout
//! under bubblewrap. It writes every verdict itself, from the exit status it
//! saw: the job gets no credentials, no network and no view of the data root,
//! so it cannot write its own result.
//!
//! What a job gets is the server's business: `MF_ROOT/ci.toml` defines runner
//! profiles, and a job's `runs-on` picks one. It is re-read for every run and is
//! never read from the branch under test.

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
use std::sync::Arc;
use std::time::{Duration, Instant};

/// `MF_ROOT/ci.toml`. Every field is optional. The top level is the
/// `default` runner profile; `[profile.<name>]` inherits from it.
///
/// ```toml
/// timeout_s = 1800
/// sandbox = "bwrap"            # or "none": no isolation, for tests only
/// # Host paths visible read-only in the job, as "path" or "host:inside".
/// ro_binds = []
/// # Host directories the job sees as a writable copy, thrown away after the
/// # job (e.g. a cache a tool insists on locking): "path" or "host:inside".
/// overlays = []
/// [env]
/// LANG = "C.UTF-8"
///
/// [profile.rust]               # runs-on: rust
/// timeout_s = 3600
/// ro_binds = ["/opt/rust", "/home/me/.cargo/registry:/tmp/cargo/registry"]
/// env = { PATH = "/opt/rust/bin:/usr/bin:/bin", CARGO_HOME = "/tmp/cargo" }
/// ```
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CiConfig {
    timeout_s: Option<u64>,
    sandbox: Option<String>,
    #[serde(default)]
    ro_binds: Vec<String>,
    #[serde(default)]
    overlays: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    profile: BTreeMap<String, ProfileConfig>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileConfig {
    timeout_s: Option<u64>,
    #[serde(default)]
    ro_binds: Vec<String>,
    #[serde(default)]
    overlays: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sandbox {
    Bwrap,
    /// Runs the job directly. Only for places bwrap cannot run, such as
    /// microforge's own tests inside its CI.
    None,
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
}

#[derive(Debug)]
pub struct Settings {
    pub sandbox: Sandbox,
    pub profiles: BTreeMap<String, Profile>,
}

fn binds(list: &[String]) -> Result<Vec<(PathBuf, PathBuf)>> {
    list.iter()
        .map(|b| {
            let (host, inside) = b.split_once(':').unwrap_or((b, b));
            let (host, inside) = (PathBuf::from(host), PathBuf::from(inside));
            if !host.is_absolute() || !inside.is_absolute() {
                bail!("ci.toml: ro_binds must be absolute paths, got {b:?}");
            }
            Ok((host, inside))
        })
        .collect()
}

impl Settings {
    pub fn load(root: &Root) -> Result<Settings> {
        let p = root.dir.join("ci.toml");
        let cfg: CiConfig = match std::fs::read_to_string(&p) {
            Ok(s) => toml::from_str(&s).with_context(|| format!("parsing {}", p.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => CiConfig::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", p.display())),
        };
        Settings::from_config(cfg)
    }

    fn from_config(cfg: CiConfig) -> Result<Settings> {
        let sandbox = match cfg.sandbox.as_deref().unwrap_or("bwrap") {
            "bwrap" => Sandbox::Bwrap,
            "none" => Sandbox::None,
            other => bail!("ci.toml: sandbox must be \"bwrap\" or \"none\", not {other:?}"),
        };
        let mut env = BTreeMap::from([
            ("PATH".to_string(), "/usr/local/bin:/usr/bin:/bin".to_string()),
            ("HOME".to_string(), "/tmp".to_string()),
            ("CI".to_string(), "1".to_string()),
        ]);
        env.extend(cfg.env);
        let default = Profile {
            timeout: Duration::from_secs(cfg.timeout_s.unwrap_or(1800)),
            ro_binds: binds(&cfg.ro_binds)?,
            overlays: binds(&cfg.overlays)?,
            env,
        };
        let mut profiles = BTreeMap::new();
        for (name, pc) in cfg.profile {
            if name == "default" {
                bail!("ci.toml: the top level is the default profile; don't name one [profile.default]");
            }
            let mut p = default.clone();
            if let Some(t) = pc.timeout_s {
                p.timeout = Duration::from_secs(t);
            }
            p.ro_binds.extend(binds(&pc.ro_binds).with_context(|| format!("profile {name}"))?);
            p.overlays.extend(binds(&pc.overlays).with_context(|| format!("profile {name}"))?);
            p.env.extend(pc.env);
            profiles.insert(name, p);
        }
        profiles.insert("default".to_string(), default);
        Ok(Settings { sandbox, profiles })
    }
}

pub fn spawn_worker(forge: Arc<Forge>) {
    std::thread::spawn(move || {
        if let Err(e) = interrupted(&forge, chrono::Utc::now()) {
            eprintln!("mf ci: marking interrupted runs: {e:#}");
        }
        loop {
            if let Err(e) = drain(&forge) {
                eprintln!("mf ci: {e:#}");
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    });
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

fn drain(forge: &Forge) -> Result<()> {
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
        std::fs::remove_file(&f).ok();
        match job {
            Ok(job) => {
                if let Err(e) = run_commit(forge, &job) {
                    eprintln!("mf ci: {}@{}: {e:#}", job.repo, &job.sha[..12.min(job.sha.len())]);
                }
            }
            Err(e) => eprintln!("mf ci: dropping {}: {e:#}", f.display()),
        }
    }
    Ok(())
}

fn next_run(forge: &Forge) -> Result<u64> {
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

    for (i, pj) in plan.iter().enumerate() {
        if note.jobs[i].run.is_some() {
            continue; // passed in an earlier run
        }
        let blocked = pj.needs.iter().find(|n| note.jobs.iter().any(|r| &&r.job == n && r.status != "pass"));
        if let Some(n) = blocked {
            note.jobs[i].status = "skipped".into();
            note.jobs[i].summary = Some(format!("needs {n}, which did not pass"));
            write(&note)?;
            continue;
        }
        note.jobs[i].status = "running".into();
        note.jobs[i].started = Some(now());
        write(&note)?;
        let profile = &settings.profiles[&pj.runs_on];
        let timeout = match pj.timeout_minutes {
            Some(m) => profile.timeout.min(Duration::from_secs(m * 60)),
            None => profile.timeout,
        };
        let jt = Instant::now();
        let log = log_file(&logs, run, Some(&pj.id));
        let ctx = JobCtx { repo: &repo, sha: &job.sha, git_ref: &job.git_ref, main: main.as_deref() };
        let (status, summary) = match execute(&ctx, pj, &log, settings.sandbox, profile, timeout) {
            Ok(Outcome::Exited(0)) => ("pass", "exit 0".to_string()),
            Ok(Outcome::Exited(c)) => ("fail", format!("exit {c}")),
            Ok(Outcome::TimedOut) => ("fail", format!("timed out after {}s", timeout.as_secs())),
            Err(e) => {
                std::fs::write(&log, format!("microforge: {e:#}\n")).ok();
                ("error", format!("{e:#}"))
            }
        };
        note.jobs[i].status = status.into();
        note.jobs[i].summary = Some(summary);
        note.jobs[i].duration_s = Some(jt.elapsed().as_secs());
        write(&note)?;
    }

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
    TimedOut,
}

struct JobCtx<'a> {
    repo: &'a Path,
    sha: &'a str,
    git_ref: &'a str,
    main: Option<&'a str>,
}

/// One job: a fresh checkout, the job's steps as a script outside it, run in
/// the sandbox with the profile's paths and env.
fn execute(ctx: &JobCtx, job: &PlannedJob, log_path: &Path, sandbox: Sandbox, profile: &Profile, timeout: Duration) -> Result<Outcome> {
    let tmp = tempfile::Builder::new().prefix("mf-ci-").tempdir()?;
    let work = tmp.path().join("work");
    let g = |args: &[&str]| -> Result<bool> {
        Ok(Command::new("git").arg("-C").arg(&work).args(args).stdout(Stdio::null()).status()?.success())
    };
    // --no-hardlinks: the job must not share object files with the bare repo.
    let cloned = Command::new("git")
        .args(["clone", "--quiet", "--no-hardlinks", "--no-checkout"])
        .arg(ctx.repo)
        .arg(&work)
        .status()?
        .success();
    if !cloned
        || !g(&["-c", "advice.detachedHead=false", "checkout", "--quiet", "--detach", ctx.sha])?
        || !g(&["remote", "remove", "origin"])?
    {
        bail!("could not check out {}", ctx.sha);
    }
    // A local main, so jobs can compare against it (e.g. "what changed").
    if let Some(m) = ctx.main {
        g(&["branch", "--force", "main", m])?;
    }
    let script = tmp.path().join("job.sh");
    std::fs::write(&script, workflow::script(job))?;

    let mut env = profile.env.clone();
    env.insert("MF_SHA".into(), ctx.sha.into());
    env.insert("MF_REF".into(), ctx.git_ref.into());
    env.insert("MF_JOB".into(), job.id.clone());
    if let Some(m) = ctx.main {
        env.insert("MF_BASE".into(), m.into());
    }

    let log = std::fs::File::create(log_path)?;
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
        Sandbox::None => {
            let mut c = Command::new("bash");
            c.arg(&script).current_dir(&work).env_clear().envs(&env).env("HOME", tmp.path()).env("MF_WORK", &work);
            c
        }
    };
    cmd.stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    let mut child = cmd.spawn().context("starting the job (is bubblewrap installed?)")?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(st) = child.try_wait()? {
            return Ok(Outcome::Exited(st.code().unwrap_or(-1)));
        }
        if Instant::now() >= deadline {
            child.kill().ok();
            child.wait().ok();
            return Ok(Outcome::TimedOut);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<Settings> {
        Settings::from_config(toml::from_str(s)?)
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
    fn rejects_bad_config() {
        assert!(parse(r#"sandbox = "docker""#).is_err());
        assert!(parse(r#"ro_binds = ["relative/path"]"#).is_err());
        assert!(parse(r#"typo_field = 1"#).is_err());
        assert!(parse("[profile.default]\ntimeout_s = 1").is_err());
    }
}
