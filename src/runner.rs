//! `mf runner` (mf-chb.9): an outside runner for one runner profile. It takes that profile's jobs
//! from mf, runs each where mf's own sandbox can't (wicket's Docker/gVisor suites, in a VM over
//! ssh), streams its output back, sends its $MF_OUT and reports its exit. mf writes the verdict.
//!
//! Per job: the commit is cloned here with the runner's token (the machine that runs the job
//! never holds one), shipped with the job's script and a small `run.sh` (its environment, then
//! the script under `timeout`), run, its $MF_OUT fetched, and its directory removed, along with
//! any containers it left, before the next.

use crate::client::Client;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Where jobs run.
pub enum Exec {
    /// In a directory here (for tests, or a machine that is itself the sandbox).
    Local,
    /// On another machine over ssh: `target` is user@host.
    Ssh { target: String, port: u16, key: Option<PathBuf>, known_hosts: Option<PathBuf> },
}

/// The job's directory on the machine that runs it, for ssh.
const REMOTE_DIR: &str = "mf-job";

pub struct Runner {
    pub client: Client,
    pub profile: String,
    pub exec: Exec,
    /// Where jobs are staged here.
    pub workdir: PathBuf,
    /// Take one job, then stop: waiting while mf still plans a run that may hand it one.
    pub once: bool,
    /// The machine jobs run on, started for a job and stopped when idle (mf-myo.3).
    pub machine: Machine,
}

/// Starting and stopping the machine jobs run on (mf-myo.3): ci-vm held ~7 GB of home1 idle, and
/// boots in ~10 s. Without commands it's always up.
#[derive(Default)]
pub struct Machine {
    pub start: Option<String>,
    pub stop: Option<String>,
    /// How long no job may come before it's stopped.
    pub idle_stop: Duration,
}

fn sh(what: &str, cmd: &str) -> Result<()> {
    let o = Command::new("sh").arg("-c").arg(cmd).stdin(Stdio::null()).output().with_context(|| format!("{what}: running {cmd}"))?;
    if !o.status.success() {
        bail!("{what}: {cmd} exited {}: {}", o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(())
}

/// How long a started machine has to answer ssh: under mf's 120 s for a claimed job's first beat.
const SSH_UP_MAX: Duration = Duration::from_secs(90);

fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

impl Exec {
    fn ssh(&self, remote: &str) -> Command {
        let Exec::Ssh { target, port, key, known_hosts } = self else { unreachable!() };
        let mut c = Command::new("ssh");
        c.args(["-p", &port.to_string(), "-o", "BatchMode=yes", "-o", "ServerAliveInterval=30", "-o", "ConnectTimeout=20"]);
        if let Some(k) = key {
            c.arg("-i").arg(k);
        }
        if let Some(h) = known_hosts {
            c.arg("-o").arg(format!("UserKnownHostsFile={}", h.display()));
        }
        c.arg(target).arg(remote);
        c
    }
}

impl Runner {
    /// Starts the machine (when it has a start command), and waits for its ssh to answer.
    fn start_machine(&self) -> Result<()> {
        let Some(cmd) = &self.machine.start else { return Ok(()) };
        let t0 = Instant::now();
        sh("starting the machine", cmd)?;
        if let Exec::Ssh { .. } = &self.exec {
            loop {
                let up = self.exec.ssh("true").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
                if up {
                    break;
                }
                if t0.elapsed() > SSH_UP_MAX {
                    bail!("the machine didn't answer ssh within {}s of starting", SSH_UP_MAX.as_secs());
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
        eprintln!("mf runner: the machine is up after {}s", t0.elapsed().as_secs());
        Ok(())
    }

    pub fn run(&self) -> Result<()> {
        eprintln!("mf runner: taking jobs of profile {} from {}", self.profile, self.client.url);
        // Its state at the start is unknown: taken as up, so an idle one is stopped, and starting
        // one already up is harmless (the command is idempotent, as `systemctl start` is).
        let mut up = true;
        let mut idle_since = Instant::now();
        let mut waiting = false;
        loop {
            if let (true, Some(cmd)) = (up, &self.machine.stop) {
                if idle_since.elapsed() >= self.machine.idle_stop {
                    match sh("stopping the machine", cmd) {
                        Ok(()) => {
                            eprintln!("mf runner: no job for {}s: the machine is stopped", idle_since.elapsed().as_secs());
                            up = false;
                        }
                        Err(e) => eprintln!("mf runner: {e:#}"),
                    }
                }
            }
            let wait_s = if self.once { 2 } else { 20 };
            let answer = match self.client.post("/api/ci/runner/claim", json!({ "profile": self.profile, "wait_s": wait_s })) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("mf runner: claiming: {e:#}");
                    if self.once {
                        return Err(e);
                    }
                    std::thread::sleep(Duration::from_secs(10));
                    continue;
                }
            };
            let job = answer["job"].clone();
            // A one-shot runner stops once nothing is due. A run mf is still planning (spooled, or
            // taken by a worker that hasn't queued its jobs yet) may hand it one in a moment: mf
            // says so, and it waits for that run rather than stopping in the gap (mf-nfh).
            if job.is_null() && self.once {
                if !answer["pending"].as_bool().unwrap_or(false) {
                    return Ok(());
                }
                if !waiting {
                    eprintln!("mf runner: waiting: this profile's runs are still being planned");
                    waiting = true;
                }
            }
            if !job.is_null() {
                let id = job["id"].as_i64().unwrap_or(0);
                eprintln!("mf runner: job {id}: {} {} at {}", job["repo"].as_str().unwrap_or("?"), job["job"].as_str().unwrap_or("?"), &job["sha"].as_str().unwrap_or("?")[..12.min(job["sha"].as_str().unwrap_or("").len())]);
                let started = match up {
                    true => Ok(()),
                    false => {
                        let _ = self.client.send_raw("POST", &format!("/api/ci/runner/jobs/{id}/log"), b"mf runner: starting the machine for this job\n".as_slice());
                        self.start_machine()
                    }
                };
                up = up || started.is_ok();
                match started.and_then(|_| self.run_job(&job)) {
                    Ok((code, timed_out)) => eprintln!("mf runner: job {id}: exit {code}{}", if timed_out { " (timed out)" } else { "" }),
                    Err(e) => {
                        // Say why in the job's own log, then report it failed.
                        eprintln!("mf runner: job {id}: {e:#}");
                        let _ = self.client.send_raw("POST", &format!("/api/ci/runner/jobs/{id}/log"), format!("\nmf runner: {e:#}\n").as_bytes());
                        let _ = self.client.post(&format!("/api/ci/runner/jobs/{id}/done"), json!({ "exit": 255, "timed_out": false }));
                    }
                }
                idle_since = Instant::now();
            }
            if self.once && !job.is_null() {
                return Ok(());
            }
        }
    }

    /// One job, start to end: its exit status and whether it ran out of time.
    fn run_job(&self, job: &Value) -> Result<(i64, bool)> {
        let id = job["id"].as_i64().context("a job without an id")?;
        let (repo, sha, script) = (job["repo"].as_str().context("repo")?, job["sha"].as_str().context("sha")?, job["script"].as_str().context("script")?);
        let timeout_s = job["timeout_s"].as_u64().unwrap_or(3600);
        std::fs::create_dir_all(&self.workdir)?;
        let stage = tempfile::Builder::new().prefix("mf-runner-").tempdir_in(&self.workdir)?;
        let dir = stage.path();
        // The commit, cloned here: the token stays on this machine.
        let work = dir.join("work");
        let mut git = Command::new("git");
        git.args(["clone", "--quiet", "--no-checkout"]).arg(format!("{}/git/{repo}.git", self.client.url.trim_end_matches('/'))).arg(&work).env("GIT_TERMINAL_PROMPT", "0");
        let mut cfg = vec![];
        if let Some(t) = &self.client.token {
            cfg.push(("http.extraHeader".to_string(), format!("Authorization: Bearer {t}")));
        }
        if let Ok(ca) = std::env::var("MF_CA_FILE") {
            cfg.push(("http.sslCAInfo".to_string(), ca));
        }
        git.env("GIT_CONFIG_COUNT", cfg.len().to_string());
        for (i, (k, v)) in cfg.iter().enumerate() {
            git.env(format!("GIT_CONFIG_KEY_{i}"), k).env(format!("GIT_CONFIG_VALUE_{i}"), v);
        }
        let o = git.output().context("running git clone")?;
        if !o.status.success() {
            bail!("cloning {repo}: {}", String::from_utf8_lossy(&o.stderr).trim());
        }
        for args in [vec!["-c", "advice.detachedHead=false", "checkout", "--quiet", "--detach", sha], vec!["remote", "remove", "origin"]] {
            let o = Command::new("git").arg("-C").arg(&work).args(&args).output()?;
            if !o.status.success() {
                bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim());
            }
        }
        std::fs::write(dir.join("job.sh"), script)?;
        // run.sh: the job's environment, then its script under `timeout`, from wherever it lands.
        let mut run = String::from("#!/bin/bash\nD=$(cd \"$(dirname \"$0\")\" && pwd)\n");
        for (k, v) in job["env"].as_object().into_iter().flatten() {
            if crate::workflow::valid_env_key(k) {
                run.push_str(&format!("export {k}={}\n", q(v.as_str().unwrap_or(""))));
            }
        }
        run.push_str(&format!("export MF_WORK=\"$D/work\" MF_OUT=\"$D/out\"\nmkdir -p \"$MF_OUT\"\ncd \"$D/work\"\nexec timeout --kill-after=30 {timeout_s} bash \"$D/job.sh\" 2>&1\n"));
        std::fs::write(dir.join("run.sh"), run)?;
        std::fs::create_dir_all(dir.join("out"))?;

        // Shipped (over ssh), then run with its output streamed to mf.
        let mut cmd = match &self.exec {
            Exec::Local => {
                let mut c = Command::new("bash");
                c.arg(dir.join("run.sh"));
                c
            }
            Exec::Ssh { .. } => {
                let mut tar = Command::new("tar").arg("-C").arg(dir).args(["-cf", "-", "."]).stdout(Stdio::piped()).spawn().context("packing the job")?;
                let packed = tar.stdout.take().context("packing the job: no pipe")?;
                let o = self.exec.ssh(&format!("rm -rf ~/{REMOTE_DIR} && mkdir ~/{REMOTE_DIR} && tar -x -C ~/{REMOTE_DIR}")).stdin(packed).output().context("shipping the job over ssh");
                // Reaped either way: an unwaited tar stays a zombie of the runner for good.
                let packed_ok = tar.wait().map(|s| s.success()).unwrap_or(false);
                let o = o?;
                if !packed_ok {
                    bail!("packing the job: tar failed");
                }
                if !o.status.success() {
                    bail!("shipping the job: {}", String::from_utf8_lossy(&o.stderr).trim());
                }
                self.exec.ssh(&format!("bash ~/{REMOTE_DIR}/run.sh"))
            }
        };
        let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("starting the job")?;
        let pending: Arc<Mutex<Vec<u8>>> = Arc::default();
        let done = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = [child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>), child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>)]
            .into_iter()
            .flatten()
            .map(|mut r| {
                let pending = pending.clone();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 16 << 10];
                    while let Ok(n) = r.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        pending.lock().unwrap().extend_from_slice(&buf[..n]);
                    }
                })
            })
            .collect();
        // The streamer: what arrived, to the job's log, every second (each post is a heartbeat too).
        let streamer = {
            let (pending, done) = (pending.clone(), done.clone());
            let client = Client { url: self.client.url.clone(), token: self.client.token.clone(), json: false };
            std::thread::spawn(move || {
                let mut last_beat = Instant::now();
                loop {
                    let finished = done.load(Ordering::SeqCst);
                    let chunk: Vec<u8> = std::mem::take(&mut *pending.lock().unwrap());
                    if !chunk.is_empty() {
                        if let Err(e) = client.send_raw("POST", &format!("/api/ci/runner/jobs/{id}/log"), chunk.as_slice()) {
                            eprintln!("mf runner: job {id}: sending its log: {e:#}");
                        }
                        last_beat = Instant::now();
                    } else if last_beat.elapsed() > Duration::from_secs(30) {
                        let _ = client.post(&format!("/api/ci/runner/jobs/{id}/beat"), json!({}));
                        last_beat = Instant::now();
                    }
                    if finished {
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            })
        };
        let status = child.wait()?;
        for r in readers {
            let _ = r.join();
        }
        done.store(true, Ordering::SeqCst);
        let _ = streamer.join();
        let code = status.code().unwrap_or(-1) as i64;
        let timed_out = code == 124 || code == 137;

        // $MF_OUT back, if it holds anything.
        let tarball = dir.join("out.tar");
        let packed = match &self.exec {
            Exec::Local => Command::new("tar").arg("-C").arg(dir.join("out")).args(["-cf"]).arg(&tarball).arg(".").status()?.success(),
            Exec::Ssh { .. } => {
                let f = std::fs::File::create(&tarball)?;
                self.exec.ssh(&format!("tar -C ~/{REMOTE_DIR}/out -cf - .")).stdout(f).status()?.success()
            }
        };
        if packed && out_has_files(&tarball) {
            self.client.send_raw("PUT", &format!("/api/ci/runner/jobs/{id}/out"), std::fs::File::open(&tarball)?).context("sending $MF_OUT")?;
        }
        self.client.post(&format!("/api/ci/runner/jobs/{id}/done"), json!({ "exit": code, "timed_out": timed_out })).context("reporting the exit")?;
        // Gone before the next job: its directory, and any containers it started.
        if let Exec::Ssh { .. } = &self.exec {
            let _ = self.exec.ssh(&format!("sudo -n rm -rf ~/{REMOTE_DIR}; docker ps -aq | xargs -r docker rm -f >/dev/null 2>&1; true")).output();
        }
        Ok((code, timed_out))
    }
}

/// Whether a tarball holds any file (an empty $MF_OUT packs to just its `./` entry).
fn out_has_files(tarball: &Path) -> bool {
    Command::new("tar").arg("-tf").arg(tarball).output().is_ok_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l != "./" && l != "."))
}
