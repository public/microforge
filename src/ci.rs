//! The CI worker. It takes jobs from the spool, runs the commit's `.ci/run`
//! in a throwaway checkout under bubblewrap, and writes the verdict itself
//! from the exit status it saw. The job gets no credentials, no network and
//! no view of the data root, so it cannot write its own result.
//!
//! How jobs run is set by `MF_ROOT/ci.toml`, which belongs to the server and
//! is never read from the branch under test. It is re-read for every job.

use crate::config::Root;
use crate::forge::{CiNote, Forge, now};
use crate::hooks::Job;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// `MF_ROOT/ci.toml`. Every field is optional.
///
/// ```toml
/// timeout_s = 1800
/// sandbox = "bwrap"            # or "none": no isolation, for tests only
/// # Host paths visible read-only in the job, as "path" or "host:inside".
/// ro_binds = ["/opt/toolchain", "/home/me/.cargo/registry:/tmp/cargo/registry"]
/// [env]                        # added to (or replacing) the job's defaults
/// PATH = "/opt/toolchain/bin:/usr/bin:/bin"
/// ```
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CiConfig {
    timeout_s: Option<u64>,
    sandbox: Option<String>,
    #[serde(default)]
    ro_binds: Vec<String>,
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

#[derive(Debug)]
pub struct Settings {
    pub timeout: Duration,
    pub sandbox: Sandbox,
    /// (host path, path inside the job)
    pub ro_binds: Vec<(PathBuf, PathBuf)>,
    pub env: BTreeMap<String, String>,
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
        let mut ro_binds = vec![];
        for b in cfg.ro_binds {
            let (host, inside) = b.split_once(':').unwrap_or((&b, &b));
            let (host, inside) = (PathBuf::from(host), PathBuf::from(inside));
            if !host.is_absolute() || !inside.is_absolute() {
                bail!("ci.toml: ro_binds must be absolute paths, got {b:?}");
            }
            ro_binds.push((host, inside));
        }
        let mut env = BTreeMap::from([
            ("PATH".to_string(), "/usr/local/bin:/usr/bin:/bin".to_string()),
            ("HOME".to_string(), "/tmp".to_string()),
            ("CI".to_string(), "1".to_string()),
        ]);
        env.extend(cfg.env);
        Ok(Settings { timeout: Duration::from_secs(cfg.timeout_s.unwrap_or(1800)), sandbox, ro_binds, env })
    }
}

pub fn spawn_worker(forge: Arc<Forge>) {
    std::thread::spawn(move || {
        loop {
            if let Err(e) = drain(&forge) {
                eprintln!("mf ci: {e:#}");
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    });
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
                if let Err(e) = run_job(forge, &job) {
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

fn run_job(forge: &Forge, job: &Job) -> Result<()> {
    let repo = forge.repo(&job.repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    // One run per commit: a commit that passed is never run again.
    if let Some(n) = forge.ci_note(&repo, &job.sha).map_err(|e| anyhow::anyhow!("{e:?}"))? {
        if n.status == "pass" {
            return Ok(());
        }
    }
    let run = next_run(forge)?;
    let log_dir = forge.root.logs_dir().join(&job.repo);
    std::fs::create_dir_all(&log_dir)?;
    let log_path = log_dir.join(format!("{run}.log"));
    let mut note = CiNote {
        status: "running".into(),
        run,
        sha: job.sha.clone(),
        git_ref: job.git_ref.clone(),
        started: now(),
        duration_s: None,
        summary: None,
        log: format!("mf ci log {run}"),
    };
    let write = |n: &CiNote| forge.write_ci_note(&repo, n).map_err(|e| anyhow::anyhow!("{e:?}"));
    write(&note)?;

    let t0 = Instant::now();
    let result = Settings::load(&forge.root).and_then(|s| {
        let out = execute(&repo, &job.sha, &log_path, &s);
        out.map(|o| (o, s.timeout))
    });
    let (status, summary) = match result {
        Ok((Outcome::Exited(0), _)) => ("pass", "exit 0".to_string()),
        Ok((Outcome::Exited(c), _)) => ("fail", format!("exit {c}")),
        Ok((Outcome::TimedOut, t)) => ("fail", format!("timed out after {}s", t.as_secs())),
        Ok((Outcome::NoScript, _)) => ("error", "no executable .ci/run in this commit".to_string()),
        Err(e) => {
            std::fs::write(&log_path, format!("microforge: {e:#}\n")).ok();
            ("error", format!("{e:#}"))
        }
    };
    note.status = status.into();
    note.summary = Some(summary.clone());
    note.duration_s = Some(t0.elapsed().as_secs());
    write(&note)?;
    // A failure on a branch already put up for review needs the owner to know
    // the request is stale; failures on unrequested work are the agent's.
    if status != "pass" && forge.ever_requested(&repo, &job.sha).unwrap_or(false) {
        let issue = crate::forge::issue_of(&job.git_ref);
        let branch = job.git_ref.trim_start_matches("refs/heads/");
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

enum Outcome {
    Exited(i32),
    TimedOut,
    NoScript,
}

fn execute(repo: &Path, sha: &str, log_path: &Path, settings: &Settings) -> Result<Outcome> {
    let tmp = tempfile::Builder::new().prefix("mf-ci-").tempdir()?;
    let work = tmp.path().join("work");
    // --no-hardlinks: the job must not share object files with the bare repo.
    let ok = Command::new("git")
        .args(["clone", "--quiet", "--no-hardlinks", "--no-checkout"])
        .arg(repo)
        .arg(&work)
        .status()?
        .success()
        && Command::new("git")
            .arg("-C")
            .arg(&work)
            .args(["-c", "advice.detachedHead=false", "checkout", "--quiet", "--detach", sha])
            .status()?
            .success()
        && Command::new("git")
            .arg("-C")
            .arg(&work)
            .args(["remote", "remove", "origin"])
            .status()?
            .success();
    if !ok {
        bail!("could not check out {sha}");
    }
    let script = work.join(".ci/run");
    let executable = std::fs::metadata(&script)
        .map(|m| {
            use std::os::unix::fs::PermissionsExt;
            m.is_file() && m.permissions().mode() & 0o111 != 0
        })
        .unwrap_or(false);
    if !executable {
        std::fs::write(log_path, "microforge: no executable .ci/run\n")?;
        return Ok(Outcome::NoScript);
    }

    let log = std::fs::File::create(log_path)?;
    let mut cmd = match settings.sandbox {
        Sandbox::Bwrap => {
            let mut c = Command::new("bwrap");
            c.args(["--ro-bind", "/usr", "/usr"])
                .args(["--symlink", "usr/bin", "/bin"])
                .args(["--symlink", "usr/sbin", "/sbin"])
                .args(["--symlink", "usr/lib", "/lib"])
                .args(["--symlink", "usr/lib64", "/lib64"])
                .args(["--ro-bind", "/etc", "/etc"])
                .args(["--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp"]);
            for (host, inside) in &settings.ro_binds {
                c.arg("--ro-bind").arg(host).arg(inside);
            }
            c.arg("--bind")
                .arg(&work)
                .arg("/work")
                .args(["--chdir", "/work"])
                .args(["--unshare-all", "--die-with-parent", "--new-session", "--clearenv"]);
            for (k, v) in &settings.env {
                c.arg("--setenv").arg(k).arg(v);
            }
            c.args(["--setenv", "MF_SHA", sha]).arg("./.ci/run");
            c
        }
        Sandbox::None => {
            let mut c = Command::new(&script);
            c.current_dir(&work).env_clear().envs(&settings.env).env("HOME", tmp.path()).env("MF_SHA", sha);
            c
        }
    };
    cmd.stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    let mut child = cmd.spawn().context("starting the job (is bubblewrap installed?)")?;
    let deadline = Instant::now() + settings.timeout;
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
    fn defaults() {
        let s = parse("").unwrap();
        assert_eq!(s.sandbox, Sandbox::Bwrap);
        assert_eq!(s.timeout, Duration::from_secs(1800));
        assert_eq!(s.env["HOME"], "/tmp");
    }

    #[test]
    fn binds_and_env() {
        let s = parse(
            r#"
            timeout_s = 60
            ro_binds = ["/opt/tc", "/home/me/reg:/tmp/cargo/registry"]
            [env]
            PATH = "/opt/tc/bin:/usr/bin"
            "#,
        )
        .unwrap();
        assert_eq!(s.ro_binds[0], (PathBuf::from("/opt/tc"), PathBuf::from("/opt/tc")));
        assert_eq!(s.ro_binds[1].1, PathBuf::from("/tmp/cargo/registry"));
        assert_eq!(s.env["PATH"], "/opt/tc/bin:/usr/bin");
        assert_eq!(s.env["CI"], "1");
    }

    #[test]
    fn rejects_bad_config() {
        assert!(parse(r#"sandbox = "docker""#).is_err());
        assert!(parse(r#"ro_binds = ["relative/path"]"#).is_err());
        assert!(parse(r#"typo_field = 1"#).is_err());
    }
}
