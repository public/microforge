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

/// How long a started machine has to answer ssh: under mf's 120 s (REMOTE_QUIET_MAX) between a
/// job's beats, the last being the log line saying the machine starts.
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
        // This claim's id (mf-g9fu), repeated until mf answers it: a claim whose answer was lost
        // gets the same job when repeated, and no other runner gets it meanwhile.
        let mut claim_id: Option<String> = None;
        let mut failing_since: Option<Instant> = None;
        loop {
            if let (true, Some(cmd)) = (up, &self.machine.stop)
                && idle_since.elapsed() >= self.machine.idle_stop {
                    match sh("stopping the machine", cmd) {
                        Ok(()) => {
                            eprintln!("mf runner: no job for {}s: the machine is stopped", idle_since.elapsed().as_secs());
                            up = false;
                        }
                        Err(e) => eprintln!("mf runner: {e:#}"),
                    }
                }
            let wait_s = if self.once { 2 } else { 20 };
            let cid = claim_id.get_or_insert_with(new_claim_id).clone();
            let answer = match self.client.post("/api/ci/runner/claim", json!({ "profile": self.profile, "wait_s": wait_s, "claim_id": cid })) {
                Ok(v) => {
                    claim_id = None;
                    failing_since = None;
                    v
                }
                Err(e) => {
                    eprintln!("mf runner: claiming: {e:#}");
                    // A one-shot runner repeats a claim whose answer was lost (mf away, a reset)
                    // for a while too: mf may have marked a job claimed for it (mf-g9fu).
                    let since = *failing_since.get_or_insert_with(Instant::now);
                    if self.once && !(crate::client::transient(&e) && since.elapsed() < START_PATIENCE) {
                        return Err(e);
                    }
                    std::thread::sleep(CLAIM_PAUSE);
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
            // Before anything runs, mf hears this claim has it: if mf handed it to another claim
            // meanwhile, or can't be told, it isn't run here (a job never runs twice), and a
            // job mf never heard start is mf's to hand out again.
            if !job.is_null() && !self.start(&job, &cid) {
                if self.once {
                    return Ok(());
                }
                continue;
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
                match started.and_then(|_| self.run_job(&job, &cid)) {
                    Ok((code, timed_out)) => eprintln!("mf runner: job {id}: exit {code}{}", if timed_out { " (timed out)" } else { "" }),
                    Err(e) => {
                        // Say why in the job's own log, then report it failed.
                        eprintln!("mf runner: job {id}: {e:#}");
                        let _ = self.client.send_raw("POST", &format!("/api/ci/runner/jobs/{id}/log"), format!("\nmf runner: {e:#}\n").as_bytes());
                        let _ = self.done(id, json!({ "exit": 255, "timed_out": false, "claim_id": cid }));
                    }
                }
                idle_since = Instant::now();
            }
            if self.once && !job.is_null() {
                return Ok(());
            }
        }
    }

    /// Tells mf this claim has started `job` (its first beat, with the claim's id): whether to run
    /// it. A refusal (mf handed it to another claim, or ended it) is final. mf away is retried, as
    /// long as a result is (DONE_PATIENCE): mf may have taken the start and lost its answer, and
    /// then never hands the job out again. Retrying is safe however long mf was away: a job mf
    /// ended meanwhile (its runner quiet for REMOTE_QUIET_MAX), or handed to another claim, refuses
    /// the beat, and nothing runs.
    fn start(&self, job: &Value, cid: &str) -> bool {
        let id = job["id"].as_i64().unwrap_or(0);
        let t0 = Instant::now();
        loop {
            match self.client.post(&format!("/api/ci/runner/jobs/{id}/beat"), json!({ "claim_id": cid })) {
                Ok(_) => return true,
                Err(e) if crate::client::transient(&e) && t0.elapsed() < DONE_PATIENCE => {
                    eprintln!("mf runner: job {id}: telling mf it starts: {e:#}; retrying");
                    std::thread::sleep(START_PAUSE);
                }
                Err(e) => {
                    eprintln!("mf runner: job {id}: not run: mf didn't take its start: {e:#}");
                    return false;
                }
            }
        }
    }

    /// A job's result to mf: repeated while mf is away or restarting (a deploy restarts mf while
    /// its own deploy job runs here, mf-g9fu), so the result lands on the restarted mf.
    fn done(&self, id: i64, body: Value) -> Result<Value> {
        let t0 = Instant::now();
        loop {
            match self.client.post(&format!("/api/ci/runner/jobs/{id}/done"), body.clone()) {
                Err(e) if crate::client::transient(&e) && t0.elapsed() < DONE_PATIENCE => {
                    eprintln!("mf runner: job {id}: sending its result: {e:#}; retrying");
                    std::thread::sleep(START_PAUSE);
                }
                r => return r,
            }
        }
    }

    /// $MF_OUT's tarball to mf: repeated while mf is away, as a result is (mf takes the same
    /// tarball twice as once).
    fn send_out(&self, id: i64, tarball: &Path) -> Result<()> {
        let t0 = Instant::now();
        loop {
            let r = std::fs::File::open(tarball).context("opening $MF_OUT's tarball").and_then(|f| self.client.send_raw("PUT", &format!("/api/ci/runner/jobs/{id}/out"), f));
            match r {
                Err(e) if crate::client::transient(&e) && t0.elapsed() < DONE_PATIENCE => {
                    eprintln!("mf runner: job {id}: sending its $MF_OUT: {e:#}; retrying");
                    std::thread::sleep(START_PAUSE);
                }
                r => return r.map(|_| ()),
            }
        }
    }

    /// A job that ran to its end, to mf: its $MF_OUT, then its own exit. mf out of reach never
    /// turns it into a failure: $MF_OUT not sent is said in its log, and a result mf never took
    /// (DONE_PATIENCE) is left to mf, which ends the job when its runner goes quiet.
    fn report(&self, id: i64, dir: &Path, code: i64, timed_out: bool, cid: &str) {
        let tarball = dir.join("out.tar");
        let packed = match &self.exec {
            Exec::Local => Command::new("tar").arg("-C").arg(dir.join("out")).args(["-cf"]).arg(&tarball).arg(".").status().map(|s| s.success()).context("packing $MF_OUT"),
            Exec::Ssh { .. } => std::fs::File::create(&tarball)
                .context("packing $MF_OUT")
                .and_then(|f| Ok(self.exec.ssh(&format!("tar -C ~/{REMOTE_DIR}/out -cf - .")).stdout(f).status().context("fetching $MF_OUT")?.success())),
        };
        let sent = match packed {
            Ok(true) if out_has_files(&tarball) => self.send_out(id, &tarball),
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        };
        if let Err(e) = sent {
            eprintln!("mf runner: job {id}: $MF_OUT not sent: {e:#}");
            let _ = self.client.send_raw("POST", &format!("/api/ci/runner/jobs/{id}/log"), format!("\nmf runner: $MF_OUT not sent: {e:#}\n").as_bytes());
        }
        if let Err(e) = self.done(id, json!({ "exit": code, "timed_out": timed_out, "claim_id": cid })) {
            eprintln!("mf runner: job {id}: its result (exit {code}) not taken: {e:#}");
        }
    }

    /// One job, start to end: its exit status and whether it ran out of time. An error is a job
    /// that didn't run to its end; once it has, its result is sent (`report`) and this is Ok.
    fn run_job(&self, job: &Value, cid: &str) -> Result<(i64, bool)> {
        let id = job["id"].as_i64().context("a job without an id")?;
        let (repo, sha, script) = (job["repo"].as_str().context("repo")?, job["sha"].as_str().context("sha")?, job["script"].as_str().context("script")?);
        let timeout_s = job["timeout_s"].as_u64().unwrap_or(3600);
        std::fs::create_dir_all(&self.workdir)?;
        let stage = tempfile::Builder::new().prefix("mf-runner-").tempdir_in(&self.workdir)?;
        let dir = stage.path();
        // The commit, cloned here: the token stays on this machine.
        let work = dir.join("work");
        let mut git = crate::ci::checkout_git();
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
            let o = crate::ci::checkout_git().arg("-C").arg(&work).args(&args).output()?;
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

        // $MF_OUT back, if it holds anything, and the job's own exit.
        self.report(id, dir, code, timed_out, cid);
        // Gone before the next job: its directory, and any containers it started.
        if let Exec::Ssh { .. } = &self.exec {
            let _ = self.exec.ssh(&format!("sudo -n rm -rf ~/{REMOTE_DIR}; docker ps -aq | xargs -r docker rm -f >/dev/null 2>&1; true")).output();
        }
        Ok((code, timed_out))
    }
}

/// How long a one-shot runner repeats a claim while mf is away.
const START_PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 60 });
/// How long a runner keeps telling mf a job starts, and sending its $MF_OUT and result, while mf
/// is away: past a deploy's restart, and a rollback's. Between tries, START_PAUSE.
const DONE_PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 600 });
const START_PAUSE: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 5_000 });
/// How long a runner waits to claim again after a claim failed.
const CLAIM_PAUSE: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 10_000 });

/// A claim's id: random, so no two claims, of this runner or another, share one.
fn new_claim_id() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

/// Whether a tarball holds any file (an empty $MF_OUT packs to just its `./` entry).
fn out_has_files(tarball: &Path) -> bool {
    // A plain tar only, and tar given no PATH: a box's file can't make it start a decompressor.
    if !crate::ci::is_plain_tar(tarball).unwrap_or(false) {
        return false;
    }
    let tar = std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join("tar")).find(|t| t.is_file())).unwrap_or_else(|| PathBuf::from("/usr/bin/tar"));
    Command::new(tar).arg("-tf").arg(tarball).env("PATH", "/nonexistent").output().is_ok_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l != "./" && l != "."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    /// One request the fake mf took: its method and path, its JSON body, and how to answer it
    /// (None: close the connection without an answer, as run 10596's claim saw).
    type Answer = Box<dyn Fn(&str, &Value) -> Option<(u16, Value)> + Send>;

    /// A fake mf on a local port: each request is sent on the channel, then answered by `answer`.
    fn fake_mf(answer: Answer) -> (String, mpsc::Receiver<(String, Value)>) {
        fake_mf_serving(answer, None)
    }

    /// A git repo `nope` with one commit, for a fake mf to serve over git's dumb HTTP: its sha.
    fn a_repo(root: &Path) -> String {
        let bare = root.join("git/nope.git");
        let work = root.join("w");
        let git = |dir: &Path, args: &[&str]| {
            let o = Command::new("git").arg("-C").arg(dir).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&bare).unwrap();
        git(&work, &["init", "-q"]);
        std::fs::write(work.join("f"), "f").unwrap();
        git(&work, &["add", "f"]);
        git(&work, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "c"]);
        git(&bare, &["init", "-q", "--bare"]);
        git(&work, &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/main"]);
        git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git(&bare, &["update-server-info"]);
        git(&work, &["rev-parse", "HEAD"])
    }

    /// A job that runs (its repo served from `a_repo`), leaves a file in $MF_OUT and exits 3.
    fn a_job_that_runs(sha: &str) -> Value {
        json!({ "job": { "id": 7, "repo": "nope", "sha": sha, "ref": "refs/heads/main", "job": "build/deploy", "run": 1, "script": "echo made > \"$MF_OUT/made\"; exit 3", "env": {}, "timeout_s": 60 } })
    }

    /// fake_mf, also serving the files under `git_root` (GETs of /git/...), as git's dumb HTTP.
    fn fake_mf_serving(answer: Answer, git_root: Option<PathBuf>) -> (String, mpsc::Receiver<(String, Value)>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { return };
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                if r.read_line(&mut line).is_err() {
                    continue;
                }
                let mut parts = line.split_whitespace();
                let what = format!("{} {}", parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                let mut len = 0usize;
                let mut chunked = false;
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
                        break;
                    }
                    let h = h.to_ascii_lowercase();
                    if let Some(v) = h.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    chunked |= h.starts_with("transfer-encoding:") && h.contains("chunked");
                }
                if let (Some(root), Some(path)) = (&git_root, what.strip_prefix("GET /git/")) {
                    let path = path.split('?').next().unwrap_or("");
                    match std::fs::read(root.join("git").join(path)) {
                        Ok(b) => {
                            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", b.len());
                            let _ = s.write_all(&b);
                        }
                        Err(_) => {
                            let _ = write!(s, "HTTP/1.1 404 X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        }
                    }
                    continue;
                }
                let mut body = vec![0u8; len];
                let _ = r.read_exact(&mut body);
                // A raw body (a log chunk, a tarball) comes chunked: read whole before answering,
                // or closing races the client's upload.
                while chunked {
                    let mut size = String::new();
                    if r.read_line(&mut size).unwrap_or(0) == 0 {
                        break;
                    }
                    let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
                    let mut chunk = vec![0u8; n + 2];
                    let _ = r.read_exact(&mut chunk);
                    body.extend_from_slice(&chunk[..n]);
                    chunked = n > 0;
                }
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let reply = answer(&what, &body);
                let _ = tx.send((what, body));
                if let Some((code, v)) = reply {
                    let b = v.to_string();
                    let _ = write!(s, "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len());
                }
                // Dropped: closed, answered or not.
            }
        });
        (url, rx)
    }

    fn runner(url: &str, workdir: &Path) -> Runner {
        Runner { client: Client { url: url.into(), token: Some("t".into()), json: true }, profile: "deploy".into(), exec: Exec::Local, workdir: workdir.into(), once: true, machine: Machine::default() }
    }

    fn the_job() -> Value {
        json!({ "job": { "id": 7, "repo": "nope", "sha": "0".repeat(40), "ref": "refs/heads/main", "job": "build/deploy", "run": 1, "script": "touch \"$MF_WORK/../ran\"", "env": {}, "timeout_s": 60 } })
    }

    #[test]
    fn a_claim_whose_answer_is_dropped_is_repeated_with_its_id_and_a_refused_start_runs_nothing() {
        // mf-g9fu: the first claim's connection closes unanswered; the runner repeats the claim
        // with the same id, gets the job, and runs it only once mf takes its start.
        let claims = Arc::new(Mutex::new(0));
        let n = claims.clone();
        let (url, rx) = fake_mf(Box::new(move |what, _| match what {
            "POST /api/ci/runner/claim" => {
                let mut n = n.lock().unwrap();
                *n += 1;
                if *n == 1 { None } else { Some((200, the_job())) }
            }
            "POST /api/ci/runner/jobs/7/beat" => Some((409, json!({ "error": "runner job 7 was handed to another claim of this runner: don't run it" }))),
            _ => Some((404, json!({ "error": "no route" }))),
        }));
        let d = tempfile::tempdir().unwrap();
        runner(&url, d.path()).run().unwrap();
        let seen: Vec<(String, Value)> = rx.try_iter().collect();
        let what: Vec<&str> = seen.iter().map(|(w, _)| w.as_str()).collect();
        assert_eq!(what, ["POST /api/ci/runner/claim", "POST /api/ci/runner/claim", "POST /api/ci/runner/jobs/7/beat"], "no clone, no log, no done: {seen:?}");
        let cid = seen[0].1["claim_id"].as_str().expect("a claim id").to_string();
        assert_eq!(cid.len(), 32);
        assert_eq!(seen[1].1["claim_id"], cid, "the repeat carries the same id");
        assert_eq!(seen[2].1["claim_id"], cid, "and so does its start");
        assert!(std::fs::read_dir(d.path()).map(|r| r.count() == 0).unwrap_or(true), "nothing staged");
    }

    #[test]
    fn a_taken_start_runs_the_job_and_its_result_carries_the_claim_id() {
        let (url, rx) = fake_mf(Box::new(move |what, _| match what {
            "POST /api/ci/runner/claim" => Some((200, the_job())),
            "POST /api/ci/runner/jobs/7/beat" | "POST /api/ci/runner/jobs/7/log" | "POST /api/ci/runner/jobs/7/done" => Some((200, json!({ "ok": true }))),
            _ => Some((404, json!({ "error": "no route" }))),
        }));
        let d = tempfile::tempdir().unwrap();
        runner(&url, d.path()).run().unwrap();
        let seen: Vec<(String, Value)> = rx.try_iter().collect();
        let cid = seen[0].1["claim_id"].clone();
        assert_eq!(seen[1], ("POST /api/ci/runner/jobs/7/beat".to_string(), json!({ "claim_id": cid })), "{seen:?}");
        // The clone of repo nope fails here (the fake serves no git): the runner reports it failed,
        // under its claim.
        let done = seen.iter().find(|(w, _)| w == "POST /api/ci/runner/jobs/7/done").expect("a result");
        assert_eq!(done.1, json!({ "exit": 255, "timed_out": false, "claim_id": cid }));
    }

    #[test]
    fn a_result_sent_while_mf_restarts_is_sent_again_until_taken() {
        // mf-g9fu: a deploy restarts mf while its own deploy job runs here; the job's result, sent
        // in the restart's window of 502s, lands on the restarted mf.
        let dones = Arc::new(Mutex::new(0));
        let n = dones.clone();
        let (url, rx) = fake_mf(Box::new(move |what, _| match what {
            "POST /api/ci/runner/claim" => Some((200, the_job())),
            "POST /api/ci/runner/jobs/7/done" => {
                let mut n = n.lock().unwrap();
                *n += 1;
                if *n <= 2 { Some((502, json!({ "error": "bad gateway" }))) } else { Some((200, json!({ "ok": true }))) }
            }
            "POST /api/ci/runner/jobs/7/beat" | "POST /api/ci/runner/jobs/7/log" => Some((200, json!({ "ok": true }))),
            _ => Some((404, json!({ "error": "no route" }))),
        }));
        let d = tempfile::tempdir().unwrap();
        runner(&url, d.path()).run().unwrap();
        let what: Vec<String> = rx.try_iter().map(|(w, _)| w).collect();
        assert_eq!(what.iter().filter(|w| *w == "POST /api/ci/runner/jobs/7/done").count(), 3, "sent until taken, then no more: {what:?}");
    }

    #[test]
    fn a_new_runner_on_the_build_before_runs_a_job_once_and_a_lost_answer_runs_nothing() {
        // mf-g9fu, an mf rolled back to the build before (or not yet deployed) with this runner:
        // that build ignores the claim id, answers every beat of the job's runner {"ok":true}, and
        // has nothing to hand back. A job is run once; one whose answer was lost runs nowhere (mf
        // ends it when quiet, as it always did), never twice.
        let old_mf = |drop_first: bool| -> Answer {
            let queued = Arc::new(Mutex::new(true));
            let first = Arc::new(Mutex::new(true));
            Box::new(move |what, _| match what {
                "POST /api/ci/runner/claim" => {
                    let mut q = queued.lock().unwrap();
                    if !*q {
                        return Some((200, json!({ "job": null, "pending": false })));
                    }
                    *q = false;
                    let mut f = first.lock().unwrap();
                    if std::mem::take(&mut *f) && drop_first { None } else { Some((200, the_job())) }
                }
                "POST /api/ci/runner/jobs/7/beat" | "POST /api/ci/runner/jobs/7/log" | "POST /api/ci/runner/jobs/7/done" => Some((200, json!({ "ok": true }))),
                _ => Some((404, json!({ "error": "no route" }))),
            })
        };
        let (url, rx) = fake_mf(old_mf(false));
        let d = tempfile::tempdir().unwrap();
        runner(&url, d.path()).run().unwrap();
        let what: Vec<String> = rx.try_iter().map(|(w, _)| w).collect();
        assert_eq!(what.iter().filter(|w| *w == "POST /api/ci/runner/jobs/7/beat").count(), 1, "its start, taken: {what:?}");
        assert_eq!(what.iter().filter(|w| *w == "POST /api/ci/runner/jobs/7/done").count(), 1, "run once, its result sent: {what:?}");
        let (url, rx) = fake_mf(old_mf(true));
        let d = tempfile::tempdir().unwrap();
        runner(&url, d.path()).run().unwrap();
        let what: Vec<String> = rx.try_iter().map(|(w, _)| w).collect();
        assert_eq!(what, ["POST /api/ci/runner/claim", "POST /api/ci/runner/claim"], "nothing run: {what:?}");
    }

    /// A runner on a fake mf serving `a_repo`, whose job's start, $MF_OUT and result get 502s (mf
    /// away) for as long as `away` says, by how many of each it has seen: what mf was sent.
    fn a_job_run_while_mf_is_away(away: impl Fn(&str, usize, Instant) -> bool + Send + 'static) -> Vec<(String, Value)> {
        let d = tempfile::tempdir().unwrap();
        let sha = a_repo(d.path());
        let seen: Arc<Mutex<std::collections::HashMap<String, usize>>> = Arc::default();
        let t0 = Instant::now();
        let (url, rx) = fake_mf_serving(
            Box::new(move |what, _| {
                let n = {
                    let mut seen = seen.lock().unwrap();
                    let n = seen.entry(what.to_string()).or_default();
                    *n += 1;
                    *n
                };
                match what {
                    "POST /api/ci/runner/claim" => Some((200, a_job_that_runs(&sha))),
                    _ if away(what, n, t0) => Some((502, json!({ "error": "bad gateway" }))),
                    "POST /api/ci/runner/jobs/7/beat" | "POST /api/ci/runner/jobs/7/log" | "POST /api/ci/runner/jobs/7/done" => Some((200, json!({ "ok": true }))),
                    "PUT /api/ci/runner/jobs/7/out" => Some((200, json!({ "ok": true, "kept": "Kept" }))),
                    _ => Some((404, json!({ "error": "no route" }))),
                }
            }),
            Some(d.path().into()),
        );
        let w = tempfile::tempdir().unwrap();
        runner(&url, w.path()).run().unwrap();
        rx.try_iter().collect()
    }

    fn dones(seen: &[(String, Value)]) -> Vec<i64> {
        seen.iter().filter(|(w, _)| w == "POST /api/ci/runner/jobs/7/done").map(|(_, b)| b["exit"].as_i64().unwrap()).collect()
    }

    #[test]
    fn a_start_sent_while_mf_is_away_longer_than_a_minute_is_sent_until_mf_answers() {
        // mf-g9fu: mf may have taken the start and lost its answer; it stays away past
        // START_PATIENCE (a deploy that fails and rolls back). The runner goes on telling it, and
        // runs the job when mf answers.
        let seen = a_job_run_while_mf_is_away(|what, _, t0| what == "POST /api/ci/runner/jobs/7/beat" && t0.elapsed() < START_PATIENCE + Duration::from_secs(1));
        assert_eq!(dones(&seen), [3], "run, its own exit reported: {seen:?}");
        let cids: std::collections::HashSet<&Value> = seen.iter().filter(|(w, _)| w != "PUT /api/ci/runner/jobs/7/out").map(|(_, b)| &b["claim_id"]).filter(|c| !c.is_null()).collect();
        assert_eq!(cids.len(), 1, "every start under the one claim");
    }

    #[test]
    fn a_jobs_out_sent_while_mf_restarts_is_sent_again_and_its_own_exit_reported() {
        // mf-g9fu: a 502 on $MF_OUT made a job that worked fail with 255.
        let seen = a_job_run_while_mf_is_away(|what, n, _| what == "PUT /api/ci/runner/jobs/7/out" && n <= 2);
        assert_eq!(seen.iter().filter(|(w, _)| w == "PUT /api/ci/runner/jobs/7/out").count(), 3, "sent until taken: {seen:?}");
        assert_eq!(dones(&seen), [3], "{seen:?}");
    }

    #[test]
    fn a_job_whose_out_mf_never_takes_reports_its_own_exit() {
        let seen = a_job_run_while_mf_is_away(|what, _, _| what == "PUT /api/ci/runner/jobs/7/out");
        assert_eq!(dones(&seen), [3], "never 255 for a job that ran to its end: {seen:?}");
    }

    #[test]
    fn a_result_mf_never_takes_is_not_followed_by_a_failure() {
        let seen = a_job_run_while_mf_is_away(|what, _, _| what == "POST /api/ci/runner/jobs/7/done");
        let d = dones(&seen);
        assert!(d.len() > 1 && d.iter().all(|e| *e == 3), "repeated, always its own exit: {d:?}");
    }
}
