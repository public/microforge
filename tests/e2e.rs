//! The whole micro loop, through the real binary over real HTTP:
//! an agent pushes work, cannot land it, CI grades it from outside,
//! the owner approves and merges.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const MF: &str = env!("CARGO_BIN_EXE_mf");

struct Server {
    child: Child,
    url: String,
    /// False where bwrap cannot run (inside microforge's own CI sandbox):
    /// jobs then run unsandboxed and the sandbox checks are skipped.
    sandboxed: bool,
    /// The server's stderr, read in the background: printed only if the test fails (mf-7n5), so a
    /// passing run's log isn't interleaved with "mf serve: listening on ...".
    stderr: Option<std::thread::JoinHandle<Vec<u8>>>,
    /// The lines it printed before it listened (warnings at start).
    startup: String,
}

/// Can bwrap make a sandbox here? Not when we are already inside one.
fn bwrap_works() -> bool {
    Command::new("bwrap")
        .args(["--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin", "--symlink", "usr/lib", "/lib"])
        .args(["--symlink", "usr/lib64", "/lib64", "--unshare-all", "true"])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

impl Drop for Server {
    fn drop(&mut self) {
        let failed = std::thread::panicking();
        let _ = self.child.kill();
        let _ = self.child.wait();
        // A passing test never waits for the reader: a child of mf (a runner, a job with no
        // sandbox) may still hold the pipe. A failing one waits only briefly for what it has,
        // then lets the reader go (mf-7n5 review).
        if !failed {
            return;
        }
        let Some(h) = self.stderr.take() else { return };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !h.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if h.is_finished()
            && let Ok(b) = h.join()
                && !b.is_empty() {
                    eprintln!("--- mf serve stderr (the test failed) ---\n{}", String::from_utf8_lossy(&b));
                }
    }
}

/// Spawn a server with its stderr read in the background: a passing test prints none of it, a
/// failing one prints all of it when its Server drops (mf-7n5).
fn spawn_captured(cmd: &mut Command) -> (Child, Option<std::thread::JoinHandle<Vec<u8>>>) {
    cmd.stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let stderr = child.stderr.take().map(|mut e| std::thread::spawn(move || { let mut b = Vec::new(); let _ = e.read_to_end(&mut b); b }));
    (child, stderr)
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// One HTTP call recorded by a fake server: method, path and JSON body.
type Call = (String, String, serde_json::Value);

/// A Vec a fake server thread appends to, with a condition wait: tests wait on the condition
/// with a deadline instead of polling on a sleep.
struct WaitVec<T> {
    inner: std::sync::Mutex<Vec<T>>,
    cv: std::sync::Condvar,
}

impl<T> Default for WaitVec<T> {
    fn default() -> Self {
        Self { inner: std::sync::Mutex::new(Vec::new()), cv: std::sync::Condvar::new() }
    }
}

impl<T> std::ops::Deref for WaitVec<T> {
    type Target = std::sync::Mutex<Vec<T>>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<T: std::fmt::Debug> WaitVec<T> {
    fn push(&self, v: T) {
        self.inner.lock().unwrap().push(v);
        self.cv.notify_all();
    }

    fn wait<R>(&self, what: &str, timeout: Duration, mut f: impl FnMut(&Vec<T>) -> Option<R>) -> R {
        let deadline = Instant::now() + timeout;
        let mut g = self.inner.lock().unwrap();
        loop {
            if let Some(r) = f(&g) {
                return r;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "never: {what}: {:?}", *g);
            let (next, _) = self.cv.wait_timeout(g, left).unwrap();
            g = next;
        }
    }

    fn wait_until(&self, what: &str, timeout: Duration, mut f: impl FnMut(&Vec<T>) -> bool) {
        self.wait(what, timeout, |v| f(v).then_some(()));
    }
}

fn start(root: &Path) -> Server {
    let sandboxed = bwrap_works();
    if !sandboxed {
        eprintln!("SKIP: bwrap cannot create a sandbox here; jobs run unsandboxed and sandbox checks are skipped");
    }
    let sandbox = if sandboxed { "bwrap" } else { "none" };
    start_with(root, &format!("timeout_s = 20\nsandbox = \"{sandbox}\"\n"), sandboxed)
}

/// The test server's mf.toml: its port, and a `[ci]` body with the required
/// keys the test doesn't name filled in.
fn write_config(root: &Path, listen: &str, ci_body: &str) {
    let mut ci: toml::Table = toml::from_str(ci_body).unwrap();
    ci.entry("jobs").or_insert(4.into());
    ci.entry("timeout_s").or_insert(20.into());
    ci.entry("sandbox").or_insert("none".into());
    if let Some("wicket") = ci["sandbox"].as_str() {
        ci.entry("memory").or_insert("1g".into());
        ci.entry("cpus").or_insert(1.into());
        if let toml::Value::Table(w) = ci.entry("wicket").or_insert(toml::Value::Table(toml::Table::new())) {
            w.entry("bin").or_insert("wicket".into());
        }
    }
    if let toml::Value::Table(env) = ci.entry("env").or_insert(toml::Value::Table(toml::Table::new())) {
        env.entry("PATH").or_insert("/usr/local/bin:/usr/bin:/bin".into());
        env.entry("HOME").or_insert("/tmp".into());
    }
    let mut doc = toml::Table::new();
    doc.insert("serve".into(), toml::Value::Table(toml::Table::from_iter([("listen".to_string(), listen.into())])));
    doc.insert("ci".into(), toml::Value::Table(ci));
    std::fs::write(root.join("mf.toml"), toml::to_string(&doc).unwrap()).unwrap();
}

/// Change the running server's `[ci]` (re-read for every run).
fn edit_ci(root: &Path, f: impl FnOnce(&mut toml::Table)) {
    let p = root.join("mf.toml");
    let mut doc: toml::Table = toml::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
    f(doc.get_mut("ci").unwrap().as_table_mut().unwrap());
    std::fs::write(&p, toml::to_string(&doc).unwrap()).unwrap();
}

fn start_with(root: &Path, ci_toml: &str, sandboxed: bool) -> Server {
    start_serving(root, ci_toml, "", sandboxed)
}

/// As start_with, with more `[serve]` keys (`max_requests = 1`...).
fn start_serving(root: &Path, ci_toml: &str, serve_extra: &str, sandboxed: bool) -> Server {
    start_serving_with_listen(root, ci_toml, serve_extra, sandboxed, "127.0.0.1:0")
}

/// Start the test's server, on `listen` (`127.0.0.1:0` unless a test needs a fixed port), and
/// read the address it really bound from its own output. Waiting on `healthz` alone was not
/// enough (mf-5n5): tests choose ports with `free_port()`, which closes the socket it probed, so
/// another test's server starting on that port first answered this test's `healthz`; this test
/// then talked to that server and its first command got its 401. If our child exits (the address
/// was taken), that is this test's error, never another server's answer.
fn start_serving_with_listen(root: &Path, ci_toml: &str, serve_extra: &str, sandboxed: bool, listen: &str) -> Server {
    start_serving_how(root, ci_toml, serve_extra, sandboxed, listen, &|_| {})
}

/// As start_serving_with_listen, with `how` setting up mf serve's command (its PATH, say).
fn start_serving_how(root: &Path, ci_toml: &str, serve_extra: &str, sandboxed: bool, listen: &str, how: &dyn Fn(&mut Command)) -> Server {
    std::fs::create_dir_all(root).unwrap();
    write_config(root, listen, ci_toml);
    if !serve_extra.is_empty() {
        let p = root.join("mf.toml");
        let mut doc: toml::Table = toml::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        let extra: toml::Table = toml::from_str(serve_extra).unwrap();
        doc.get_mut("serve").unwrap().as_table_mut().unwrap().extend(extra);
        std::fs::write(&p, toml::to_string(&doc).unwrap()).unwrap();
    }
    let mut cmd = Command::new(MF);
    cmd.args(["serve", "--root"]).arg(root).args(["--listen", listen]).stderr(Stdio::piped());
    how(&mut cmd);
    let mut child = cmd.spawn().unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    let mut seen = String::new();
    let url = loop {
        line.clear();
        match err.read_line(&mut line) {
            Ok(0) => {
                let _ = child.wait();
                panic!("server did not start on {listen}:\n{seen}");
            }
            Ok(_) => {
                seen.push_str(&line);
                if let Some((_, url)) = line.split_once("listening on ") {
                    let url = url.trim().to_string();
                    if url.starts_with("http://") {
                        break url;
                    }
                }
            }
            Err(e) => panic!("reading the server's output: {e}"),
        }
    };
    // Keep the rest of the log, and never let the pipe fill and stop the server; hold it until the
    // test ends, which prints it only if the test failed (mf-7n5), so a passing run's log isn't
    // interleaved with "mf serve: listening on ...".
    let startup = seen.clone();
    let stderr = std::thread::spawn(move || {
        let mut b = seen.into_bytes();
        let _ = err.read_to_end(&mut b);
        b
    });
    // A restart of this root uses the address this server really holds, not the placeholder.
    let p = root.join("mf.toml");
    let mut doc: toml::Table = toml::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
    doc["serve"].as_table_mut().unwrap().insert("listen".into(), url.trim_start_matches("http://").into());
    std::fs::write(&p, toml::to_string(&doc).unwrap()).unwrap();
    Server { child, url, sandboxed, stderr: Some(stderr), startup }
}

fn token(root: &Path, user: &str, role: &str) -> String {
    // --new-person: made if new, and the same person again if not (mf-spl.7.3).
    let out = Command::new(MF).args(["token", "add", "--user", user, "--role", role, "--new-person", "--root"]).arg(root).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn automatic_reviewer_is_off_until_restart_and_adopts_the_exact_child() {
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};
    let fake = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let gateway = format!("http://{}/mcp", fake.server_addr());
    let called = Arc::new(WaitVec::<String>::default());
    let child = Arc::new(Mutex::new(None::<Value>));
    let inbox = Arc::new(Mutex::new(std::collections::VecDeque::<String>::new()));
    let principal = "spiffe://wicket.test/t/t0/z/mf-review/a/reviewer";
    let run = "run_01mb3pyew73935kfqbrx3g3ytt";
    let delegation = "d-01mb3pyew73935kfqbrx3g3ytd";
    let (calls, box_, messages) = (called.clone(), child.clone(), inbox.clone());
    std::thread::spawn(move || {
        for mut req in fake.incoming_requests() {
            let rpc: Value = serde_json::from_reader(req.as_reader()).unwrap();
            let tool = rpc["params"]["name"].as_str().unwrap_or("");
            let args = &rpc["params"]["arguments"];
            let answer = match tool {
                "await_message" => messages.lock().unwrap().pop_front().unwrap_or_else(|| "no message".into()),
                "expose" => "offered".into(),
                "spawn" if args["kind"] == "agent" => {
                    *box_.lock().unwrap() = Some(json!({"name":args["name"],"meta":args["meta"],"run":run,"kind":"agent","state":"running"}));
                    json!({"principal":principal,"run":run,"delegation":delegation}).to_string()
                }
                "children" => json!({"children":box_.lock().unwrap().iter().collect::<Vec<_>>()}).to_string(),
                "delegations" => json!({"delegations":box_.lock().unwrap().iter().map(|b| json!({"name":b["name"],"principal":principal,"run":run,"delegation":delegation,"state":"working"})).collect::<Vec<_>>()}).to_string(),
                "stop_child" => "stopped".into(),
                _ => "unused".into(),
            };
            calls.push(tool.to_owned()); // Never retain spawn arguments (the task contains a credential).
            let body = json!({"jsonrpc":"2.0","id":rpc["id"],"result":{"content":[{"type":"text","text":answer}]}});
            let _ = req.respond(tiny_http::Response::from_string(body.to_string()));
        }
    });
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let work = tmp.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let port = free_port();
    let ci = format!("sandbox = 'spawn'\nmemory = '1g'\ncpus = 1\n[spawn]\ngateway = '{gateway}'\nfeed_port = {port}\nstart_timeout_s = 30\n");
    let start = || start_serving_how(&root, &ci, "", false, "127.0.0.1:0", &|cmd| { cmd.env("MF_TEST_LOCK_STALE_MS", "600"); });
    let off = start();
    let owner = token(&root, "owner", "owner");
    ok(&mf(&off, &owner, &["repo", "create", "r"]));
    let bare = root.join("repos/r.git");
    ok(&git(&work, &["init", "-q", "-b", "main"]));
    std::fs::create_dir(work.join(".mf")).unwrap();
    std::fs::write(work.join(".mf/config.toml"), "auto_reviewer_count = 1\nreviewers = ['reviewer']\n").unwrap();
    std::fs::write(work.join(".mf/reviewer.yaml"), "zone: {limits: {timeout: 5m}}\nagent: {harness: acp}\n").unwrap();
    ok(&git(&work, &["add", "."]));
    ok(&git(&work, &["commit", "-qm", "set up review"]));
    ok(&git(&work, &["checkout", "-qb", "agent/mf-1-review"]));
    std::fs::write(work.join("change.txt"), "review this\n").unwrap();
    ok(&git(&work, &["add", "change.txt"]));
    ok(&git(&work, &["commit", "-qm", "change"]));
    let head = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_owned();
    let git_ref = "refs/heads/agent/mf-1-review";
    ok(&git(&bare, &["fetch", "-q", work.to_str().unwrap(), "main:refs/heads/main", "agent/mf-1-review:refs/heads/agent/mf-1-review"]));
    let note = json!({"status":"pass","run":1,"sha":head,"ref":git_ref,"started":"2026-12-01T00:00:00Z","log":"test","jobs":[]}).to_string();
    ok(&git(&bare, &["notes", "--ref=ci", "add", "-m", &note, &head]));
    ok(&mf(&off, &owner, &["-R", "r", "review", "request", "agent/mf-1-review"]));
    // The first server didn't install a sink or pump, even after the count changed on main.
    assert!(!off.startup.contains("starting reviewers"));
    assert!(!called.lock().unwrap().iter().any(|t| t == "await_message"));
    drop(off);

    let db = rusqlite::Connection::open(root.join("mf.db")).unwrap();
    db.busy_timeout(Duration::from_secs(1)).unwrap();
    let srv = start();
    called.wait_until("automatic reviewer spawn", Duration::from_secs(25), |c| c.iter().any(|t| t == "spawn"));
    let wait = |what: &str, pred: &dyn Fn() -> bool| {
        let until = Instant::now() + Duration::from_secs(30);
        while !pred() {
            assert!(Instant::now() < until, "never: {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    wait("bound reviewer", &|| db.query_row("SELECT run FROM auto_review_attempts WHERE state = 'active'", [], |r| r.get::<_, String>(0)).ok().as_deref() == Some(run));
    let exposed = called.lock().unwrap().iter().filter(|t| *t == "expose").count();
    drop(srv);
    let restarted = start();
    called.wait_until("feed re-exposed after restart", Duration::from_secs(25), |c| c.iter().filter(|t| *t == "expose").count() > exposed);
    assert!(restarted.startup.contains("starting reviewers"));

    // Simulated program-parent delivery, modeled on a captured agent-parent report:
    // envelope time and identity are gateway metadata, not claimed by the review task.
    inbox.lock().unwrap().push_back(json!({
        "message_id":"m-01mb3pyew73935kfqbrx3g3msg", "kind":"report", "priority":"next",
        "from":{"agent":"reviewer","zone":"mf-review","verified_by":"wicket","relation":"your child","kind":"agent","id":principal,"run":run},
        "body":{"delegation":delegation,"turn":1,"status":"turn_ended","report":format!("Evidence from the fixture\nVERDICT: CHANGES {head}"),"note":"child ended its turn"},
        "sent_at":chrono::Utc::now().to_rfc3339(),
    }).to_string());
    wait("review completed", &|| db.query_row("SELECT state FROM auto_review_heads WHERE head = ?1", [&head], |r| r.get::<_, String>(0)).ok().as_deref() == Some("complete"));
    assert_eq!(called.lock().unwrap().iter().filter(|t| *t == "spawn").count(), 1, "the restart adopted the same reviewer");
    let shown = ok(&mf(&restarted, &owner, &["-R", "r", "review", "show", "agent/mf-1-review"]));
    assert!(shown.contains("changes") && shown.contains("reviewer") && shown.contains(run), "{shown}");
}

#[test]
fn a_test_server_never_takes_another_servers_health_for_its_own() {
    // mf-5n5: a test must fail on its own server not starting, never send its first command to
    // another test's server (which would answer 401 for a token it has never seen).
    let fake = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = fake.server_addr().to_ip().unwrap().port();
    std::thread::spawn(move || {
        for req in fake.incoming_requests() {
            let _ = req.respond(tiny_http::Response::from_string("ok\n"));
        }
    });
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let got = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        start_serving_with_listen(&root, "sandbox = \"none\"\n", "", false, &format!("127.0.0.1:{port}"))
    }));
    assert!(got.is_err(), "the test server reported a foreign health check as its own");
}

#[test]
fn a_server_named_by_no_proxy_is_called_directly_and_another_still_uses_the_proxy() {
    fn whoami_with(url: &str, envs: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(MF);
        cmd.args(["whoami"])
            .env("MF_URL", url)
            .env("MF_TOKEN", "tok")
            .env_remove("MF_REPO")
            .env_remove("MF_TOKEN_INJECTED")
            .env_remove("MF_CA_FILE");
        for k in ["http_proxy", "HTTP_PROXY", "https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY", "no_proxy", "NO_PROXY"] {
            cmd.env_remove(k);
        }
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.current_dir(outside_any_checkout()).output().unwrap()
    }
    let serve = |server: tiny_http::Server, seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>| {
        std::thread::spawn(move || {
            for req in server.incoming_requests() {
                seen.lock().unwrap().push(req.url().to_string());
                let reply = tiny_http::Response::from_string(r#"{"user":"proxy-test","role":"owner"}"#)
                    .with_header(tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap());
                let _ = req.respond(reply);
            }
        });
    };
    // A server not on loopback, named by NO_PROXY: called directly, though the proxy port refuses.
    let direct = tiny_http::Server::http("0.0.0.0:0").unwrap();
    let direct_port = direct.server_addr().to_ip().unwrap().port();
    let direct_seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    serve(direct, direct_seen.clone());
    let dead_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let dead_proxy = format!("http://127.0.0.1:{dead_port}");
    let direct_url = format!("http://0.0.0.0:{direct_port}");
    let out = whoami_with(&direct_url, &[("HTTP_PROXY", &dead_proxy), ("http_proxy", &dead_proxy), ("NO_PROXY", "0.0.0.0")]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("proxy-test"), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(direct_seen.lock().unwrap().iter().any(|u| u.contains("/api/whoami")), "direct server saw {:?}", direct_seen.lock().unwrap());

    // A server not named still goes through the proxy (a dead target is only reachable via it).
    let proxy = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let proxy_port = proxy.server_addr().to_ip().unwrap().port();
    let proxy_seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    serve(proxy, proxy_seen.clone());
    let proxy_url = format!("http://127.0.0.1:{proxy_port}");
    let out = whoami_with("http://0.0.0.0:9", &[("HTTP_PROXY", &proxy_url), ("http_proxy", &proxy_url), ("NO_PROXY", "other.invalid")]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("proxy-test"), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(proxy_seen.lock().unwrap().iter().any(|u| u.contains("/api/whoami")), "proxy saw {:?}", proxy_seen.lock().unwrap());
}

fn mf(s: &Server, tok: &str, args: &[&str]) -> Output {
    Command::new(MF).args(args).env("MF_URL", &s.url).env("MF_TOKEN", tok).env_remove("MF_REPO").current_dir(outside_any_checkout()).output().unwrap()
}

/// An empty directory no git checkout holds, for mf commands that take no clone (mf-shve): run in
/// the test's own working directory, a command without -R took its repo from whatever checkout
/// that was (a CI job's, whose origin is its feed's).
fn outside_any_checkout() -> &'static Path {
    static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    DIR.get_or_init(|| tempfile::tempdir().unwrap()).path()
}

fn git(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=agent", "-c", "user.email=agent@example.invalid", "-c", "credential.helper="])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap()
}

fn ok(o: &Output) -> String {
    assert!(o.status.success(), "expected success\nstdout: {}\nstderr: {}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).to_string()
}

fn refused(o: &Output, why: &str) -> String {
    let err = String::from_utf8_lossy(&o.stderr).to_string() + &String::from_utf8_lossy(&o.stdout);
    assert!(!o.status.success(), "expected refusal ({why}), got success: {err}");
    err
}

/// Refused, and the error says `why`.
fn refused_says(o: &Output, why: &str) {
    let err = refused(o, why);
    assert!(err.contains(why), "expected {why:?} in: {err}");
}

fn write_ci(dir: &Path, body: &str) {
    // One workflow, one job, one step running `body`.
    let p = dir.join(".mf/workflows/ci.yml");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let indented: String = body.lines().map(|l| format!("          {l}\n")).collect();
    std::fs::write(&p, format!("jobs:\n  ci:\n    steps:\n      - run: |\n{indented}")).unwrap();
}

fn json(o: &Output) -> serde_json::Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|_| panic!("not JSON: {}", String::from_utf8_lossy(&o.stdout)))
}

/// A text another process writes in pieces, read again until it holds all of `want` (or the
/// generous deadline passes, so a wrong guess fails with what did arrive). The notify command
/// appends its event line, then the message it was given: a read between the two holds half a
/// message, so what a check then reads has to be all of what it asks for (run 2853, mf-egf).
fn wait_for_text(want: &[&str], mut read: impl FnMut() -> String) -> String {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let got = read();
        if want.iter().all(|w| got.contains(w)) || Instant::now() > deadline {
            return got;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_notify_message_is_read_once_all_of_it_is_written() {
    // The first sight of the inbox is its event line alone, as run 2853's read was: the wait has to
    // look again until the message on stdin is there too, not stop at the line naming the event.
    let mut reads = 0;
    let got = wait_for_text(&["[ci_failed mf-12]", "which is up for review"], || {
        reads += 1;
        if reads == 1 { "[ci_failed mf-12]\n".to_string() } else { "[ci_failed mf-12]\nCI fail on n/agent/mf-12-notify (run 7, step 3 failed), which is up for review\n".to_string() }
    });
    assert_eq!(reads, 2, "the first read held the event line only, and it was read: {got}");
    assert!(got.contains("[ci_failed mf-12]") && got.contains("which is up for review"), "{got}");
}

#[test]
fn the_gate_holds_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let root: PathBuf = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let s = start(&root);

    // No token, no access.
    let anon = Command::new("git")
        .args(["ls-remote", &format!("{}/git/demo.git", s.url)])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    refused(&anon, "anonymous git");

    // Any token creates repos: roles are labels only (mf-8n4).
    ok(&mf(&s, &agent, &["repo", "create", "demo"]));
    assert!(ok(&mf(&s, &agent, &["repo", "list"])).contains("demo"));

    // The agent clones and pushes an agent/* branch whose CI passes.
    // The CI script also checks it cannot see the data root.
    let work = tmp.path().join("work");
    let remote = format!("{}/git/demo.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    std::fs::write(work.join("README"), "hello\n").unwrap();
    let hidden = if s.sandboxed { format!("test ! -e {}\n", root.join("mf.db").display()) } else { String::new() };
    write_ci(&work, &format!("test -f README\n{hidden}echo ci-ran-ok"));
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-1-demo"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "first"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-1-demo"]));
    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();

    // Any branch may be pushed; main, tags and the server's notes may not.
    refused(&git(&work, &["push", "-q", "origin", "HEAD:main"]), "agent push to main");
    ok(&git(&work, &["push", "-q", "origin", "HEAD:feature/x"]));
    refused(&git(&work, &["push", "-q", "origin", "HEAD:refs/tags/v1"]), "agent push of a tag");
    ok(&git(&work, &["notes", "--ref=ci", "add", "-m", "{\"status\":\"pass\"}", "HEAD"]));
    refused(&git(&work, &["push", "-q", "origin", "refs/notes/ci"]), "agent forging a CI note");

    // CI grades the commit from outside the job.
    let w = mf(&s, &agent, &["-R", "demo", "ci", "wait", "agent/mf-1-demo", "--timeout", "60", "--json"]);
    let ci = json(&w);
    assert!(w.status.success(), "CI should pass: {ci}");
    assert_eq!(ci["ci"]["status"], "pass");
    assert_eq!(ci["ci"]["sha"], sha.as_str());
    let run = ci["ci"]["run"].as_u64().unwrap().to_string();
    assert!(ok(&mf(&s, &agent, &["-R", "demo", "ci", "log", &run])).contains("ci-ran-ok"));

    // Green CI is the gate: no approval needed, so the agent's token merges.
    let st = json(&mf(&s, &agent, &["-R", "demo", "status", "agent/mf-1-demo", "--json"]));
    assert_eq!(st["mergeable"], true, "{st}");

    // No token pushes main directly, whatever it was minted as.
    let owner_remote = format!("{}/git/demo.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    refused(&git(&work, &["push", "-q", &owner_remote, "HEAD:main"]), "owner push to main");

    // Merge: main moves to exactly the green commit.
    ok(&mf(&s, &agent, &["-R", "demo", "merge", "agent/mf-1-demo"]));
    let ls = ok(&git(&work, &["ls-remote", "origin", "refs/heads/main"]));
    assert!(ls.starts_with(&sha), "main should be {sha}, got {ls}");

    // A new push is a new commit, and here its CI fails.
    write_ci(&work, "echo failing on purpose\nexit 3");
    ok(&git(&work, &["commit", "-q", "-am", "break ci"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-1-demo"]));
    let w = mf(&s, &agent, &["-R", "demo", "ci", "wait", "agent/mf-1-demo", "--timeout", "60", "--json"]);
    assert!(!w.status.success());
    assert_eq!(json(&w)["ci"]["status"], "fail");
    let err = refused(&mf(&s, &agent, &["-R", "demo", "merge", "agent/mf-1-demo"]), "merging red work");
    assert!(err.contains("CI is fail"), "{err}");
}

/// `sandbox = "off"`: no job runs; every push gets an error verdict that says why.
#[test]
fn a_jobs_mf_out_reaches_the_worker_without_its_links() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    // bwrap where it works (MF_OUT bound in), else none (MF_OUT on the host).
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "out"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/out.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "mkdir -p \"$MF_OUT/reports\" \"$MF_OUT/artifacts/cov\"\necho 91% > \"$MF_OUT/artifacts/cov/total.txt\"\necho '# all good' > \"$MF_OUT/summary.md\"\necho r > \"$MF_OUT/reports/r.txt\"\nln -s /etc/passwd \"$MF_OUT/passwd\"\necho '{\"level\":\"warning\",\"gate\":\"lint\",\"file\":\"src/a.rs\",\"line\":7,\"title\":\"tidy\",\"message\":\"do X\"}' > \"$MF_OUT/annotations.jsonl\"\necho 'nonsense' >> \"$MF_OUT/annotations.jsonl\"\necho '<testsuite><testcase name=\"demo::works\" file=\"src/demo.rs\" line=\"12\"><failure message=\"assertion failed\">left: 1\nright: 2</failure></testcase></testsuite>' > \"$MF_OUT/junit.xml\"");
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-9-out"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "out"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-9-out"]));
    let ci = json(&mf(&s, &owner, &["-R", "out", "ci", "wait", "agent/mf-9-out", "--timeout", "60", "--json"]));
    assert_eq!(ci["ci"]["status"], "pass", "{ci}");
    let run = ci["ci"]["run"].as_u64().unwrap();
    let kept = root.join(format!("logs/out/{run}-ci.ci.out"));
    assert_eq!(std::fs::read_to_string(kept.join("summary.md")).unwrap(), "# all good\n");
    assert_eq!(std::fs::read_to_string(kept.join("reports/r.txt")).unwrap(), "r\n");
    assert!(std::fs::symlink_metadata(kept.join("passwd")).is_err(), "the symlink isn't copied out");
    let log = ok(&mf(&s, &owner, &["-R", "out", "ci", "log", &run.to_string()]));
    assert!(log.contains("$MF_OUT: kept 5 file(s)") && log.contains("refused 1") && log.contains("passwd"), "{log}");
    // Its artifacts (mf-pvx.5): listed and fetched by run and path, with an agent's token.
    let agent = token(&root, "alex", "agent");
    let listed = ok(&mf(&s, &agent, &["-R", "out", "ci", "artifact", &run.to_string()]));
    assert!(listed.contains("ci/ci  cov/total.txt  4 bytes"), "{listed}");
    let to = tmp.path().join("total.txt");
    ok(&mf(&s, &agent, &["-R", "out", "ci", "artifact", &run.to_string(), "cov/total.txt", "-o", to.to_str().unwrap()]));
    assert_eq!(std::fs::read_to_string(&to).unwrap(), "91%\n");
    refused_says(&mf(&s, &agent, &["-R", "out", "ci", "artifact", &run.to_string(), "../summary.md"]), "a path inside");
    refused_says(&mf(&s, &agent, &["-R", "out", "ci", "artifact", &run.to_string(), "nope.txt"]), "has no artifact nope.txt");
    // Its annotations (mf-pvx.2, mf-i1t): the good JSON one kept, the bad line named in the log,
    // and the JUnit report's failed test made into one by mf itself.
    assert!(log.contains("2 annotation(s) kept") && log.contains("line 2: not JSON"), "{log}");
    let a = ok(&mf(&s, &owner, &["-R", "out", "ci", "annotations", "agent/mf-9-out"]));
    assert!(a.contains("===== ci/ci (run ") && a.contains("warning [lint] src/a.rs:7: tidy\n    do X"), "{a}");
    assert!(a.contains("error [tests] src/demo.rs:12: test demo::works failed") && a.contains("left: 1"), "{a}");
    // `mf ci status` leads with them (mf-i1t), before the jobs.
    let st = ok(&mf(&s, &owner, &["-R", "out", "ci", "status", "agent/mf-9-out"]));
    assert!(st.starts_with("annotations:") && st.contains("test demo::works failed at src/demo.rs:12"), "{st}");
    // Its summary.md (mf-pvx.3): its heading is the job's line, in place of "exit 0"...
    assert_eq!(ci["ci"]["jobs"][0]["summary"], "all good", "{ci}");
    // ...and mf ci summary prints it as text.
    assert_eq!(ok(&mf(&s, &owner, &["-R", "out", "ci", "summary", &run.to_string()])), "===== ci/ci\n# all good\n");
    assert_eq!(ok(&mf(&s, &owner, &["-R", "out", "ci", "summary", &run.to_string(), "--job", "ci/ci"])), "# all good\n");
    refused_says(&mf(&s, &owner, &["-R", "out", "ci", "summary", "999"]), "no job of run 999 left a summary");
}

#[test]
fn a_failed_job_names_its_failed_step_and_the_steps_after_it_are_skipped() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "steps"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/steps.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    std::fs::create_dir_all(work.join(".mf/workflows")).unwrap();
    std::fs::write(work.join(".mf/workflows/ci.yml"), "jobs:\n  t:\n    steps:\n      - name: fmt\n        run: 'true'\n      - name: test\n        run: exit 3\n      - name: build\n        run: 'true'\n").unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-11-steps"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "steps"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-11-steps"]));
    let ci = json(&mf(&s, &owner, &["-R", "steps", "ci", "wait", "agent/mf-11-steps", "--timeout", "60", "--json"]));
    assert_eq!(ci["ci"]["status"], "fail", "{ci}");
    let j = &ci["ci"]["jobs"][0];
    assert_eq!(j["summary"], "step 2 (test) failed: exit 3", "{j}");
    let st: Vec<(&str, &str)> = j["steps"].as_array().unwrap().iter().map(|x| (x["name"].as_str().unwrap(), x["status"].as_str().unwrap())).collect();
    assert_eq!(st, [("fmt", "pass"), ("test", "fail"), ("build", "skipped")]);
    let out = String::from_utf8(mf(&s, &owner, &["-R", "steps", "ci", "status", "agent/mf-11-steps"]).stdout).unwrap();
    assert!(out.contains("fail     step 2: test") && out.contains("skipped  step 3: build"), "{out}");
}

#[test]
fn a_runner_profile_runs_on_main_through_mf_runner_and_never_on_a_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let ci = "sandbox = \"none\"\n[profile.host]\nrunner = true\nrepos = [\"rr\"]\nworkflows = [\"e2e\"]\nrefs = [\"refs/heads/main\"]\n[profile.host.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n";
    let s = start_with(&root, ci, false);
    ok(&mf(&s, &owner, &["repo", "create", "rr"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/rr.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    std::fs::write(work.join(".mf/workflows/e2e.yml"), "jobs:\n  suite:\n    runs-on: host\n    steps:\n      - run: |\n          echo suite-ran-on-the-runner\n          echo '# runner suite: all good' > \"$MF_OUT/summary.md\"\n").unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-12-runner"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "runner"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-12-runner"]));
    // On a branch the runner's job isn't planned at all: the branch passes on its other jobs.
    let br = json(&mf(&s, &owner, &["-R", "rr", "ci", "wait", "agent/mf-12-runner", "--timeout", "60", "--json"]));
    assert_eq!(br["ci"]["status"], "pass", "{br}");
    let jobs: Vec<&str> = br["ci"]["jobs"].as_array().unwrap().iter().map(|j| j["job"].as_str().unwrap()).collect();
    assert_eq!(jobs, ["ci/ci"], "{br}");
    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    ok(&mf(&s, &owner, &["-R", "rr", "merge", "agent/mf-12-runner"]));
    // A runner token: its profile's jobs, its repo, nothing else.
    let rtok = ok(&mf(&s, &owner, &["token", "add", "--agent", "runner.host", "--repos", "rr", "--expires", "1d"])).trim().to_string();
    refused_says(&mf(&s, &rtok, &["-R", "rr", "queue"]), "only runs its profile's jobs");
    // On main it waits for a runner; mf runner --local takes it, runs it, reports it.
    let note = |sha: &str| json(&mf(&s, &owner, &["-R", "rr", "commit", sha, "--json"]));
    let deadline = Instant::now() + Duration::from_secs(120);
    while note(&sha)["ci"]["jobs"].as_array().is_none_or(|j| !j.iter().any(|x| x["job"] == "e2e/suite" && x["status"] == "running")) {
        assert!(Instant::now() < deadline, "main's runner job never queued: {}", note(&sha));
        std::thread::sleep(Duration::from_millis(200));
    }
    let staged = tmp.path().join("runner");
    // Its machine (mf-myo.3): stopped once idle (here at once: --idle-stop 0), started for the job.
    let machine = tmp.path().join("machine");
    let (start_cmd, stop_cmd) = (format!("echo start >> '{}'", machine.display()), format!("echo stop >> '{}'", machine.display()));
    let r = Command::new(MF)
        .args(["runner", "--profile", "host", "--local", "--once", "--idle-stop", "0", "--start-cmd", &start_cmd, "--stop-cmd", &stop_cmd, "--workdir"])
        .arg(&staged)
        .env("MF_URL", &s.url)
        .env("MF_TOKEN", &rtok)
        .output()
        .unwrap();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(std::fs::read_to_string(&machine).unwrap(), "stop\nstart\n", "{}", String::from_utf8_lossy(&r.stderr));
    assert!(String::from_utf8_lossy(&r.stderr).contains("exit 0"), "{}", String::from_utf8_lossy(&r.stderr));
    let deadline = Instant::now() + Duration::from_secs(120);
    let main_ci = loop {
        let n = note(&sha);
        if n["ci"]["ref"] == "refs/heads/main" && !matches!(n["ci"]["status"].as_str(), Some("running" | "queued")) {
            break n;
        }
        assert!(Instant::now() < deadline, "main's run never finished: {n}");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(main_ci["ci"]["status"], "pass", "{main_ci}");
    let suite = main_ci["ci"]["jobs"].as_array().unwrap().iter().find(|j| j["job"] == "e2e/suite").unwrap().clone();
    assert_eq!(suite["summary"], "runner suite: all good", "{suite}");
    let run = main_ci["ci"]["run"].as_u64().unwrap();
    let log = ok(&mf(&s, &owner, &["-R", "rr", "ci", "log", &run.to_string(), "--job", "e2e/suite"]));
    assert!(log.contains("waiting for a runner of profile host") && log.contains("starting the machine for this job") && log.contains("suite-ran-on-the-runner") && log.contains("$MF_OUT: kept 1 file(s)"), "{log}");
    // Its staging directory is gone, and nothing is left for a runner to take.
    assert_eq!(std::fs::read_dir(&staged).unwrap().count(), 0);
    let none = Command::new(MF).args(["runner", "--profile", "host", "--local", "--once", "--workdir"]).arg(&staged).env("MF_URL", &s.url).env("MF_TOKEN", &rtok).output().unwrap();
    assert!(none.status.success() && !String::from_utf8_lossy(&none.stderr).contains("job "), "{}", String::from_utf8_lossy(&none.stderr));
    // A token of another profile, or none, can't claim.
    let other = ok(&mf(&s, &owner, &["token", "add", "--agent", "runner.other", "--repos", "rr", "--expires", "1d"])).trim().to_string();
    let c = Command::new(MF).args(["runner", "--profile", "host", "--local", "--once", "--workdir"]).arg(&staged).env("MF_URL", &s.url).env("MF_TOKEN", &other).output().unwrap();
    assert!(!c.status.success() && String::from_utf8_lossy(&c.stderr).contains("not host"), "{}", String::from_utf8_lossy(&c.stderr));
}

#[test]
fn a_warm_profile_takes_mains_jobs_and_a_branch_builds_cold() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let ci = "sandbox = \"none\"\n[profile.rust]\nwarm = \"warm\"\n[profile.warm]\nrunner = true\nrepos = [\"wm\"]\nworkflows = [\"build\"]\nrefs = [\"refs/heads/main\"]\n[profile.warm.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\nCARGO_TARGET_DIR = \"/kept/target\"\n";
    let s = start_with(&root, ci, false);
    ok(&mf(&s, &owner, &["repo", "create", "wm"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/wm.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    std::fs::create_dir_all(work.join(".mf/workflows")).unwrap();
    // The tests on every branch; the release build on main only, as mf's own workflows.
    std::fs::write(work.join(".mf/workflows/ci.yml"), "jobs:\n  test:\n    runs-on: rust\n    steps:\n      - run: echo \"target=${CARGO_TARGET_DIR:-cold}\"\n").unwrap();
    std::fs::write(work.join(".mf/workflows/build.yml"), "on:\n  push:\n    branches: [main]\njobs:\n  build:\n    runs-on: rust\n    steps:\n      - run: echo \"target=${CARGO_TARGET_DIR:-cold}\"\n").unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-15-warm"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "warm"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-15-warm"]));
    // A branch: in this server's sandbox, cold, never the warm runner's cache.
    let br = json(&mf(&s, &owner, &["-R", "wm", "ci", "wait", "agent/mf-15-warm", "--timeout", "60", "--json"]));
    assert_eq!(br["ci"]["status"], "pass", "{br}");
    let run = br["ci"]["run"].as_u64().unwrap().to_string();
    let log = ok(&mf(&s, &owner, &["-R", "wm", "ci", "log", &run, "--job", "ci/test"]));
    assert!(log.contains("target=cold") && !log.contains("waiting for a runner"), "{log}");
    // Main: the same job waits for the warm runner, which runs it with its kept cache.
    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    ok(&mf(&s, &owner, &["-R", "wm", "merge", "agent/mf-15-warm"]));
    let rtok = ok(&mf(&s, &owner, &["token", "add", "--agent", "runner.warm", "--repos", "wm", "--expires", "1d"])).trim().to_string();
    let note = |sha: &str| json(&mf(&s, &owner, &["-R", "wm", "commit", sha, "--json"]));
    let deadline = Instant::now() + Duration::from_secs(120);
    while note(&sha)["ci"]["jobs"].as_array().is_none_or(|j| !j.iter().any(|x| x["job"] == "build/build" && x["status"] == "running")) {
        assert!(Instant::now() < deadline, "main's run never started: {}", note(&sha));
        std::thread::sleep(Duration::from_millis(200));
    }
    let staged = tmp.path().join("runner");
    let r = Command::new(MF).args(["runner", "--profile", "warm", "--local", "--once", "--workdir"]).arg(&staged).env("MF_URL", &s.url).env("MF_TOKEN", &rtok).output().unwrap();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    let deadline = Instant::now() + Duration::from_secs(120);
    let main_ci = loop {
        let n = note(&sha);
        if !matches!(n["ci"]["status"].as_str(), Some("running" | "queued")) {
            break n;
        }
        assert!(Instant::now() < deadline, "main's run never finished: {n}");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(main_ci["ci"]["status"], "pass", "{main_ci}");
    let run = main_ci["ci"]["run"].as_u64().unwrap().to_string();
    let log = ok(&mf(&s, &owner, &["-R", "wm", "ci", "log", &run, "--job", "build/build"]));
    assert!(log.contains("waiting for a runner of profile warm") && log.contains("target=/kept/target"), "{log}");
    let jobs: Vec<(&str, &str)> = main_ci["ci"]["jobs"].as_array().unwrap().iter().map(|j| (j["job"].as_str().unwrap(), j["runs_on"].as_str().unwrap())).collect();
    assert_eq!(jobs, [("build/build", "warm"), ("ci/test", "rust")], "the branch's tests kept; the build warm");
}

#[test]
fn a_runner_job_outlives_a_restart_and_the_restarted_server_finishes_its_run() {
    // mf-7b2.24: a deploy job restarts the server that runs its CI run; the restarted server takes
    // the run over, and the job's result lands there.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let ci = "sandbox = \"none\"\n[profile.deploy]\nrunner = true\nrepos = [\"dj\"]\nworkflows = [\"deploy\"]\nrefs = [\"refs/heads/main\"]\ntimeout_s = 300\n[profile.deploy.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n";
    let s = start_with(&root, ci, false);
    ok(&mf(&s, &owner, &["repo", "create", "dj"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/dj.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    let marker = tmp.path().join("restarted");
    let started = tmp.path().join("started");
    std::fs::write(
        work.join(".mf/workflows/deploy.yml"),
        format!("on:\n  push:\n    branches: [main]\njobs:\n  deploy:\n    runs-on: deploy\n    steps:\n      - run: |\n          touch {}\n          while [ ! -e {} ]; do sleep 0.2; done\n          echo deployed-after-the-restart\n", started.display(), marker.display()),
    )
    .unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-17-deploy"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "deploy"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-17-deploy"]));
    assert_eq!(json(&mf(&s, &owner, &["-R", "dj", "ci", "wait", "agent/mf-17-deploy", "--timeout", "60", "--json"]))["ci"]["status"], "pass");
    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    ok(&mf(&s, &owner, &["-R", "dj", "merge", "agent/mf-17-deploy"]));
    let rtok = ok(&mf(&s, &owner, &["token", "add", "--agent", "runner.deploy", "--repos", "dj", "--expires", "1d"])).trim().to_string();
    let mut runner = Command::new(MF)
        .args(["runner", "--profile", "deploy", "--local", "--once", "--workdir"])
        .arg(tmp.path().join("runner"))
        .env("MF_URL", &s.url)
        .env("MF_TOKEN", &rtok)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let note = |s: &Server| json(&mf(s, &owner, &["-R", "dj", "commit", &sha, "--json"]));
    let deadline = Instant::now() + Duration::from_secs(120);
    while !started.exists() {
        assert!(Instant::now() < deadline, "the deploy job never started: {}", note(&s));
        std::thread::sleep(Duration::from_millis(200));
    }
    // A drain needn't wait for it (mf-7b2.27): all it has left is a runner's job, which a restart
    // doesn't cut off.
    let d: serde_json::Value = ureq::get(&format!("{}/api/ci/drain", s.url)).set("Authorization", &format!("Bearer {owner}")).call().unwrap().into_json().unwrap();
    assert!(d["running"].as_array().unwrap().iter().all(|r| r["sha"] != sha.as_str()), "{d}");
    assert!(d["on_runners"].as_array().unwrap().iter().any(|r| r["sha"] == sha.as_str()), "{d}");
    // The restart, as a deploy's: the same address, a new process.
    let url = s.url.clone();
    drop(s);
    let (child, stderr) = spawn_captured(Command::new(MF).args(["serve", "--root"]).arg(&root));
    let s = Server { child, url, sandboxed: false, stderr, startup: String::new() };
    let deadline = Instant::now() + Duration::from_secs(120);
    while ureq::get(&format!("{}/healthz", s.url)).call().is_err() {
        assert!(Instant::now() < deadline, "the server did not come back");
        std::thread::sleep(Duration::from_millis(50));
    }
    let n = note(&s);
    assert_eq!(n["ci"]["status"], "running", "taken over, not marked interrupted: {n}");
    // Its runner restarted then (mf-g9fu) would claim again: the job it runs, already started,
    // isn't handed to it a second time.
    let again: serde_json::Value = ureq::post(&format!("{}/api/ci/runner/claim", s.url))
        .set("Authorization", &format!("Bearer {rtok}"))
        .send_json(serde_json::json!({ "profile": "deploy", "wait_s": 0 }))
        .unwrap()
        .into_json()
        .unwrap();
    assert!(again["job"].is_null(), "the running deploy job is never handed out again: {again}");
    std::fs::write(&marker, "").unwrap();
    assert!(runner.wait().unwrap().success());
    let deadline = Instant::now() + Duration::from_secs(120);
    let n = loop {
        let n = note(&s);
        if n["ci"]["status"] != "running" {
            break n;
        }
        assert!(Instant::now() < deadline, "the restarted server never finished the run: {n}");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(n["ci"]["status"], "pass", "{n}");
    assert!(n["ci"]["summary"].as_str().unwrap().contains("after a restart"), "{n}");
    let log = ok(&mf(&s, &owner, &["-R", "dj", "ci", "log", &n["ci"]["run"].to_string(), "--job", "deploy/deploy"]));
    assert!(log.contains("deployed-after-the-restart"), "{log}");
}

#[test]
fn a_one_shot_runner_waits_for_a_run_still_being_planned() {
    // mf-nfh: a merge spools main's run, and a worker plans its jobs a moment later. A runner
    // --once that asks in that moment used to get no job and stop, leaving the run waiting for a
    // runner that had gone (under a loaded server the moment outlasts its short claim).
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let ci = "sandbox = \"none\"\njobs = 1\ntimeout_s = 120\n[profile.deploy]\nrunner = true\nrepos = [\"dj\"]\nworkflows = [\"deploy\"]\nrefs = [\"refs/heads/main\"]\ntimeout_s = 300\n[profile.deploy.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n";
    let s = start_with(&root, ci, false);
    ok(&mf(&s, &owner, &["repo", "create", "dj"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/dj.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    let started = tmp.path().join("started");
    std::fs::write(
        work.join(".mf/workflows/deploy.yml"),
        format!("on:\n  push:\n    branches: [main]\njobs:\n  deploy:\n    runs-on: deploy\n    steps:\n      - run: |\n          touch {}\n          echo deploy-ran\n", started.display()),
    )
    .unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-nfh-deploy"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "deploy"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-nfh-deploy"]));
    assert_eq!(json(&mf(&s, &owner, &["-R", "dj", "ci", "wait", "agent/mf-nfh-deploy", "--timeout", "60", "--json"]))["ci"]["status"], "pass");
    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    let note = |sha: &str| json(&mf(&s, &owner, &["-R", "dj", "commit", sha, "--json"]));
    // A drain (mf-ils) keeps main's run in the spool, unplanned, as a server busy with other
    // commits once did through its worker pool (mf-8o9.3.4 removed that pool).
    ok(&mf(&s, &owner, &["ci", "drain"]));
    // Merged now: its run is spooled, and nothing plans it while CI drains.
    ok(&mf(&s, &owner, &["-R", "dj", "merge", "agent/mf-nfh-deploy"]));
    let rtok = ok(&mf(&s, &owner, &["token", "add", "--agent", "runner.deploy", "--repos", "dj", "--expires", "1d"])).trim().to_string();
    let mut runner = Command::new(MF)
        .args(["runner", "--profile", "deploy", "--local", "--once", "--workdir"])
        .arg(tmp.path().join("runner"))
        .env("MF_URL", &s.url)
        .env("MF_TOKEN", &rtok)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Its stderr says it asked and found nothing while main's run was still being planned: the
    // handshake showing the job is queued only after its first empty claim.
    let (tx, rx) = std::sync::mpsc::channel();
    let stderr = runner.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        use std::io::BufRead;
        let mut said = String::new();
        for line in std::io::BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            let _ = tx.send(line.clone());
            said.push_str(&line);
            said.push('\n');
        }
        said
    });
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(l) if l.contains("still being planned") => break,
            Ok(_) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let _ = runner.kill();
                panic!("the runner never waited for main's run to be planned: {}", note(&sha));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!("the runner stopped instead of waiting for main's run to be planned: {} / {}", reader.join().unwrap_or_default(), note(&sha)),
        }
    }
    // CI goes on: it is planned now.
    ok(&mf(&s, &owner, &["ci", "drain", "--off"]));
    let deadline = Instant::now() + Duration::from_secs(120);
    while !started.exists() {
        assert!(Instant::now() < deadline, "the deploy job never started: {}", note(&sha));
        std::thread::sleep(Duration::from_millis(200));
    }
    let status = runner.wait().unwrap();
    let said = reader.join().unwrap();
    assert!(status.success(), "{said}");
    let deadline = Instant::now() + Duration::from_secs(120);
    let n = loop {
        let n = note(&sha);
        if !matches!(n["ci"]["status"].as_str(), Some("running" | "queued")) {
            break n;
        }
        assert!(Instant::now() < deadline, "main's run never finished: {n}");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(n["ci"]["status"], "pass", "{n}");
    let log = ok(&mf(&s, &owner, &["-R", "dj", "ci", "log", &n["ci"]["run"].to_string(), "--job", "deploy/deploy"]));
    assert!(log.contains("waiting for a runner of profile deploy") && log.contains("deploy-ran"), "{log}");
    assert!(said.contains("job ") && said.contains("exit 0"), "{said}");
}

#[test]
fn a_developer_token_pushes_its_branches_and_never_merges_and_a_reviewer_merges() {
    // mf-ufy.3: wicket's agents push agent/* and ask a reviewer agent, who merges.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    ok(&mf(&s, &owner, &["repo", "create", "sc"]));
    ok(&mf(&s, &owner, &["repo", "create", "other"]));
    let dev = ok(&mf(&s, &owner, &["token", "add", "--agent", "dev1", "--repos", "sc", "--push", "agent/*", "--no-merge", "--expires", "1d"])).trim().to_string();
    let rev = ok(&mf(&s, &owner, &["token", "add", "--agent", "rev1", "--repos", "sc", "--push", "agent/*", "--expires", "1d"])).trim().to_string();
    let listed = ok(&mf(&s, &owner, &["token", "list"]));
    assert!(listed.contains("dev1 for alex") && listed.contains("pushes agent/*, no merge"), "{listed}");
    // whoami's text says this token's own limits, not every token's (mf-qxyn.2).
    let devwho = ok(&mf(&s, &dev, &["whoami"]));
    assert!(devwho.contains("may push only branches matching agent/*") && devwho.contains("may not approve, merge"), "{devwho}");
    assert!(!devwho.contains("may push any branch") && !devwho.contains("merge on green CI") && !devwho.contains("own its branch"), "{devwho}");
    let revwho = ok(&mf(&s, &rev, &["whoami"]));
    assert!(revwho.contains("may push only branches matching agent/*") && revwho.contains("merge on green CI"), "{revwho}");
    assert!(!revwho.contains("may push any branch") && !revwho.contains("administer"), "{revwho}");
    let work = tmp.path().join("work");
    let remote = |t: &str, r: &str| format!("{}/git/{r}.git", s.url.replace("http://", &format!("http://x:{t}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote(&dev, "sc")]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-18-dev"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "dev"]));
    // Its branches go; any other is refused by the update hook.
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-18-dev"]));
    let other = git(&work, &["push", "origin", "agent/mf-18-dev:feature/x"]);
    assert!(!other.status.success() && String::from_utf8_lossy(&other.stderr).contains("pushes only agent/*"), "{}", String::from_utf8_lossy(&other.stderr));
    // Its repos only.
    let elsewhere = git(&work, &["push", &remote(&dev, "other"), "agent/mf-18-dev"]);
    assert!(!elsewhere.status.success());
    // It reads CI, asks for review, runs CI; it never merges, queues, approves or mints.
    let ci = json(&mf(&s, &dev, &["-R", "sc", "ci", "wait", "agent/mf-18-dev", "--timeout", "60", "--json"]));
    assert_eq!(ci["ci"]["status"], "pass", "{ci}");
    ok(&mf(&s, &dev, &["-R", "sc", "review", "request", "agent/mf-18-dev"]));
    ok(&mf(&s, &dev, &["-R", "sc", "ci", "run", "agent/mf-18-dev"]));
    refused_says(&mf(&s, &dev, &["-R", "sc", "merge", "agent/mf-18-dev"]), "--no-merge");
    refused_says(&mf(&s, &dev, &["-R", "sc", "merge", "--queue", "--force", "agent/mf-18-dev"]), "--no-merge");
    refused_says(&mf(&s, &dev, &["-R", "sc", "approve", "agent/mf-18-dev"]), "--no-merge");
    refused_says(&mf(&s, &dev, &["token", "add", "--agent", "sub", "--expires", "1h"]), "--no-merge");
    // The reviewer merges, and can't mint a token that pushes more than it does.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let st = json(&mf(&s, &rev, &["-R", "sc", "ci", "status", "agent/mf-18-dev", "--json"]));
        if st["ci"]["status"] == "pass" {
            break;
        }
        assert!(Instant::now() < deadline, "the rerun never passed: {st}");
        std::thread::sleep(Duration::from_millis(200));
    }
    ok(&mf(&s, &rev, &["-R", "sc", "merge", "agent/mf-18-dev"]));
    refused_says(&mf(&s, &rev, &["token", "add", "--agent", "sub", "--push", "feature/*", "--expires", "1h"]), "pushes only agent/*");
    let audit = ok(&mf(&s, &owner, &["-R", "sc", "audit", "show"]));
    assert!(audit.contains("rev1 for alex"), "the merge names its agent: {audit}");
}

#[test]
fn a_grants_role_decides_what_a_principal_may_do_on_a_repo() {
    // mf-hz1.2: four roles replace token flags. One token (read-only, so read everywhere) whose
    // principal is given each role on `sc` in turn; `other` it never gets a grant on.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    ok(&mf(&s, &owner, &["repo", "create", "sc"]));
    ok(&mf(&s, &owner, &["repo", "create", "other"]));
    let fp = ok(&mf(&s, &owner, &["token", "add", "--agent", "fpdev1", "--repos", "sc", "--expires", "1d"])).trim().to_string();
    // The token's flags became a grant: maintain on sc. The owner narrows it to read.
    assert!(ok(&mf(&s, &owner, &["-R", "sc", "grant", "list"])).contains("fpdev1 maintain on sc"));
    ok(&mf(&s, &owner, &["-R", "sc", "grant", "add", "fpdev1", "read"]));
    let work = tmp.path().join("work");
    let remote = |t: &str, r: &str| format!("{}/git/{r}.git", s.url.replace("http://", &format!("http://x:{t}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote(&owner, "sc")]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-hz-grant"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "grant"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-hz-grant"]));
    let ci = json(&mf(&s, &owner, &["-R", "sc", "ci", "wait", "agent/mf-hz-grant", "--timeout", "60", "--json"]));
    assert_eq!(ci["ci"]["status"], "pass", "{ci}");
    let push_as_fp = |branch: &str| git(&work, &["push", &remote(&fp, "sc"), &format!("agent/mf-hz-grant:{branch}")]);

    // read: fetches and reads; pushes, review requests, merges, grants and CI runs are refused.
    ok(&git(&work, &["ls-remote", &remote(&fp, "sc")]));
    assert!(!push_as_fp("agent/fp-read").status.success());
    refused_says(&mf(&s, &fp, &["-R", "sc", "review", "request", "agent/mf-hz-grant"]), "read-only");
    refused_says(&mf(&s, &fp, &["-R", "sc", "merge", "agent/mf-hz-grant"]), "read-only");
    refused_says(&mf(&s, &fp, &["-R", "sc", "grant", "add", "fpdev1", "admin"]), "grants");

    // write: pushes agent/* only, requests review, runs CI; never merges or approves.
    ok(&mf(&s, &owner, &["-R", "sc", "grant", "add", "fpdev1", "write"]));
    ok(&push_as_fp("agent/fp-write"));
    assert!(!push_as_fp("feature/x").status.success());
    ok(&mf(&s, &fp, &["-R", "sc", "review", "request", "agent/mf-hz-grant"]));
    ok(&mf(&s, &fp, &["-R", "sc", "ci", "run", "agent/mf-hz-grant"]));
    refused_says(&mf(&s, &fp, &["-R", "sc", "merge", "--queue", "agent/mf-hz-grant"]), "--no-merge");
    refused_says(&mf(&s, &fp, &["-R", "sc", "approve", "agent/mf-hz-grant"]), "--no-merge");
    refused_says(&mf(&s, &fp, &["-R", "sc", "grant", "add", "fpdev1", "admin"]), "grants");
    // No grant on `other`: nothing there, not even a fetch.
    assert!(!git(&work, &["ls-remote", &remote(&fp, "other")]).status.success());

    // maintain: approves and merges, and still manages no grants.
    ok(&mf(&s, &owner, &["-R", "sc", "grant", "add", "fpdev1", "maintain"]));
    refused_says(&mf(&s, &fp, &["-R", "sc", "grant", "add", "fpdev1", "admin"]), "grants");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let st = json(&mf(&s, &fp, &["-R", "sc", "ci", "status", "agent/mf-hz-grant", "--json"]));
        if st["ci"]["status"] == "pass" {
            break;
        }
        assert!(Instant::now() < deadline, "the rerun never passed: {st}");
        std::thread::sleep(Duration::from_millis(200));
    }
    ok(&mf(&s, &fp, &["-R", "sc", "merge", "agent/mf-hz-grant"]));

    // admin: a person's token manages the repo's grants; only on the repos it is admin of.
    let carol = token(&root, "carol", "owner");
    ok(&mf(&s, &owner, &["-R", "sc", "grant", "add", "carol", "maintain"]));
    ok(&mf(&s, &owner, &["-R", "other", "grant", "add", "carol", "read"]));
    refused_says(&mf(&s, &carol, &["-R", "sc", "grant", "add", "newdev", "write"]), "grants");
    ok(&mf(&s, &owner, &["-R", "sc", "grant", "add", "carol", "admin"]));
    ok(&mf(&s, &carol, &["-R", "sc", "grant", "add", "newdev", "write", "--expires", "1d"]));
    let listed = ok(&mf(&s, &carol, &["-R", "sc", "grant", "list"]));
    assert!(listed.contains("newdev write on sc") && listed.contains("carol admin on sc"), "{listed}");
    refused_says(&mf(&s, &carol, &["-R", "other", "grant", "add", "newdev", "write"]), "grants");
    ok(&mf(&s, &carol, &["-R", "sc", "grant", "rm", "newdev"]));

    // Without its grant on sc, its token reaches nothing there.
    ok(&mf(&s, &owner, &["-R", "sc", "grant", "rm", "fpdev1"]));
    refused_says(&mf(&s, &fp, &["-R", "sc", "review", "request", "agent/mf-hz-grant"]), "no grant");
}

#[test]
fn two_deploys_on_a_one_slot_runner_never_wait_on_each_other() {
    // mf-7b2.28: 2026-12-02 a deploy job held the only deploy runner while its drain waited for the
    // next commit's run, whose deploy job was queued behind it on that runner. Now a drain leaves
    // runner-only runs out of its wait, so two deploys merged back to back both finish.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let ci = "sandbox = \"none\"\n[profile.deploy]\nrunner = true\nrepos = [\"dd\"]\nworkflows = [\"deploy\"]\nrefs = [\"refs/heads/main\"]\ntimeout_s = 300\n[profile.deploy.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n";
    let s = start_with(&root, ci, false);
    let mf_dir = Path::new(MF).parent().unwrap().display().to_string();
    let url = s.url.clone();
    let tok = owner.clone();
    edit_ci(&root, move |ci| {
        let env = ci["profile"]["deploy"]["env"].as_table_mut().unwrap();
        env.insert("PATH".into(), format!("{mf_dir}:/usr/local/bin:/usr/bin:/bin").into());
        env.insert("MF_URL".into(), url.into());
        env.insert("MF_TOKEN".into(), tok.into());
    });
    ok(&mf(&s, &owner, &["repo", "create", "dd"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/dd.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    // As deploy.sh does: take a turn, wait for what's ahead (not its own run), then "restart".
    std::fs::write(
        work.join(".mf/workflows/deploy.yml"),
        "on:\n  push:\n    branches: [main]\njobs:\n  deploy:\n    runs-on: deploy\n    steps:\n      - run: mf ci drain --in-turn --wait 60 --except \"dd@$MF_SHA\" && echo deployed-$MF_SHA\n",
    )
    .unwrap();
    let land = |branch: &str, file: &str| -> String {
        std::fs::write(work.join(file), "x\n").unwrap();
        ok(&git(&work, &["checkout", "-q", "-B", branch]));
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", branch]));
        ok(&git(&work, &["push", "-q", "origin", branch]));
        assert_eq!(json(&mf(&s, &owner, &["-R", "dd", "ci", "wait", branch, "--timeout", "60", "--json"]))["ci"]["status"], "pass");
        ok(&mf(&s, &owner, &["-R", "dd", "merge", branch]));
        ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string()
    };
    // Two merges back to back: two deploy jobs for one runner slot.
    let first = land("agent/mf-19-one", "one");
    let second = land("agent/mf-19-two", "two");
    let rtok = ok(&mf(&s, &owner, &["token", "add", "--agent", "runner.deploy", "--repos", "dd", "--expires", "1d"])).trim().to_string();
    // Killed however the test ends, so a failure can't leave it holding the test's output open.
    struct Reap(std::process::Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _runner = Reap(
        Command::new(MF)
            .args(["runner", "--profile", "deploy", "--local", "--workdir"])
            .arg(tmp.path().join("runner"))
            .env("MF_URL", &s.url)
            .env("MF_TOKEN", &rtok)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let status = |sha: &str| json(&mf(&s, &owner, &["-R", "dd", "commit", sha, "--json"]))["ci"]["status"].as_str().unwrap_or("").to_string();
    let deadline = Instant::now() + Duration::from_secs(120);
    while status(&first) != "pass" || status(&second) != "pass" {
        assert!(Instant::now() < deadline, "the two deploys never both finished: {} {}", status(&first), status(&second));
        std::thread::sleep(Duration::from_millis(300));
    }
    // And the turn is gone: CI isn't held. The run lets go of it just after its note says pass
    // (2026-12-05: checked at once, it failed run 2138 under load), so it gets a few seconds.
    let drain = || -> serde_json::Value { ureq::get(&format!("{}/api/ci/drain", s.url)).set("Authorization", &format!("Bearer {owner}")).call().unwrap().into_json().unwrap() };
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let d = drain();
        if d["turn"].is_null() || d["running"].as_array().unwrap().is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "the turn is still held: {d}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_runner_job_skipped_after_a_restart_says_so_in_its_log() {
    // Run 1289 (wicket, 2026-12-03): its e2e queued, mf restarted and took the run over, then a
    // newer main commit's e2e skipped it. Its log ended on "waiting for a runner", which read as
    // stuck. The restarted server's run says how the job ended, as a first server's does.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let ci = "sandbox = \"none\"\n[profile.host]\nrunner = true\nrepos = [\"ra\"]\nworkflows = [\"e2e\"]\nrefs = [\"refs/heads/main\"]\ntimeout_s = 300\n[profile.host.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n";
    let s = start_with(&root, ci, false);
    ok(&mf(&s, &owner, &["repo", "create", "ra"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/ra.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    std::fs::write(work.join(".mf/workflows/e2e.yml"), "on:\n  push:\n    branches: [main]\njobs:\n  suite:\n    runs-on: host\n    steps:\n      - run: echo suite\n").unwrap();
    let note = |s: &Server, sha: &str| json(&mf(s, &owner, &["-R", "ra", "commit", sha, "--json"]));
    let land = |s: &Server, branch: &str, file: &str| -> String {
        std::fs::write(work.join(file), "x\n").unwrap();
        ok(&git(&work, &["checkout", "-q", "-B", branch]));
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", branch]));
        ok(&git(&work, &["push", "-q", "origin", branch]));
        assert_eq!(json(&mf(s, &owner, &["-R", "ra", "ci", "wait", branch, "--timeout", "60", "--json"]))["ci"]["status"], "pass");
        ok(&mf(s, &owner, &["-R", "ra", "merge", branch]));
        let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
        let deadline = Instant::now() + Duration::from_secs(120);
        while !note(s, &sha)["ci"]["jobs"].as_array().is_some_and(|j| j.iter().any(|x| x["job"] == "e2e/suite" && x["status"] == "running")) {
            assert!(Instant::now() < deadline, "its runner job never queued: {}", note(s, &sha));
            std::thread::sleep(Duration::from_millis(200));
        }
        sha
    };
    let older = land(&s, "agent/one", "one");
    // The restart: the same address, a new process, which takes the waiting run over.
    let url = s.url.clone();
    drop(s);
    let (child, stderr) = spawn_captured(Command::new(MF).args(["serve", "--root"]).arg(&root));
    let s = Server { child, url, sandboxed: false, stderr, startup: String::new() };
    let deadline = Instant::now() + Duration::from_secs(120);
    while ureq::get(&format!("{}/healthz", s.url)).call().is_err() {
        assert!(Instant::now() < deadline, "the server did not come back");
        std::thread::sleep(Duration::from_millis(50));
    }
    let newer = land(&s, "agent/two", "two");
    let deadline = Instant::now() + Duration::from_secs(120);
    let n = loop {
        let n = note(&s, &older);
        if n["ci"]["status"] != "running" {
            break n;
        }
        assert!(Instant::now() < deadline, "the older run never finished: {n}");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(n["ci"]["status"], "pending", "pending on the newer run (mf-3mx): {n}");
    let log = ok(&mf(&s, &owner, &["-R", "ra", "ci", "log", &n["ci"]["run"].to_string(), "--job", "e2e/suite"]));
    assert!(log.trim_end().ends_with(&format!("superseded by a newer main commit: {} runs it", &newer[..12])), "{log}");
}

#[test]
fn only_the_newest_main_commits_runner_job_runs() {
    // mf-chb.9 (Wicket, 2026-12-03): main merges faster than a 90-minute e2e queued them all on the
    // one runner. Now a newer main commit's runner job skips an older one still waiting.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let ci = "sandbox = \"none\"\n[profile.host]\nrunner = true\nrepos = [\"nm\"]\nworkflows = [\"e2e\"]\nrefs = [\"refs/heads/main\"]\ntimeout_s = 300\n[profile.host.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n";
    let s = start_with(&root, ci, false);
    ok(&mf(&s, &owner, &["repo", "create", "nm"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/nm.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    std::fs::write(work.join(".mf/workflows/e2e.yml"), "on:\n  push:\n    branches: [main]\njobs:\n  suite:\n    runs-on: host\n    steps:\n      - run: echo suite-ran-for-$MF_SHA\n").unwrap();
    let note = |sha: &str| json(&mf(&s, &owner, &["-R", "nm", "commit", sha, "--json"]));
    let queued = |sha: &str| note(sha)["ci"]["ref"] == "refs/heads/main" && note(sha)["ci"]["jobs"].as_array().is_some_and(|j| j.iter().any(|x| x["job"] == "e2e/suite" && x["status"] == "running"));
    let land = |branch: &str, file: &str| -> String {
        std::fs::write(work.join(file), "x\n").unwrap();
        ok(&git(&work, &["checkout", "-q", "-B", branch]));
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", branch]));
        ok(&git(&work, &["push", "-q", "origin", branch]));
        assert_eq!(json(&mf(&s, &owner, &["-R", "nm", "ci", "wait", branch, "--timeout", "60", "--json"]))["ci"]["status"], "pass");
        ok(&mf(&s, &owner, &["-R", "nm", "merge", branch]));
        let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
        let deadline = Instant::now() + Duration::from_secs(120);
        while !queued(&sha) {
            assert!(Instant::now() < deadline, "its runner job never queued: {}", note(&sha));
            std::thread::sleep(Duration::from_millis(200));
        }
        sha
    };
    let older = land("agent/mf-20-one", "one");
    let newer = land("agent/mf-20-two", "two");
    // The older commit's runner job doesn't run: its run is pending on the newer one's (mf-3mx).
    let deadline = Instant::now() + Duration::from_secs(120);
    let n = loop {
        let n = note(&older);
        if n["ci"]["status"] != "running" {
            break n;
        }
        assert!(Instant::now() < deadline, "the older run never finished: {n}");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(n["ci"]["status"], "pending", "{n}");
    let suite = n["ci"]["jobs"].as_array().unwrap().iter().find(|j| j["job"] == "e2e/suite").unwrap().clone();
    assert_eq!(suite["status"], "pending", "{suite}");
    assert!(suite["summary"].as_str().unwrap().contains("superseded by a newer main commit"), "{suite}");
    // Its log, which said it was waiting for a runner, says it was skipped (not still waiting).
    let run = n["ci"]["run"].as_u64().unwrap().to_string();
    let log = ok(&mf(&s, &owner, &["-R", "nm", "ci", "log", &run, "--job", "e2e/suite"]));
    assert!(log.trim_end().ends_with(&format!("superseded by a newer main commit: {} runs it", &newer[..12])), "{log}");
    // The runner gets only the newer commit's job.
    let rtok = ok(&mf(&s, &owner, &["token", "add", "--agent", "runner.host", "--repos", "nm", "--expires", "1d"])).trim().to_string();
    let r = Command::new(MF).args(["runner", "--profile", "host", "--local", "--once", "--workdir"]).arg(tmp.path().join("runner")).env("MF_URL", &s.url).env("MF_TOKEN", &rtok).output().unwrap();
    assert!(String::from_utf8_lossy(&r.stderr).contains(&newer[..12]), "{}", String::from_utf8_lossy(&r.stderr));
    let deadline = Instant::now() + Duration::from_secs(120);
    while note(&newer)["ci"]["status"] != "pass" {
        assert!(Instant::now() < deadline, "the newer run never passed: {}", note(&newer));
        std::thread::sleep(Duration::from_millis(200));
    }
    // The older run took the newer one's outcome.
    let deadline = Instant::now() + Duration::from_secs(120);
    while note(&older)["ci"]["status"] != "pass" {
        assert!(Instant::now() < deadline, "the older run never took the newer one's outcome: {}", note(&older));
        std::thread::sleep(Duration::from_millis(200));
    }
    let none = Command::new(MF).args(["runner", "--profile", "host", "--local", "--once", "--workdir"]).arg(tmp.path().join("runner")).env("MF_URL", &s.url).env("MF_TOKEN", &rtok).output().unwrap();
    assert!(!String::from_utf8_lossy(&none.stderr).contains("job "), "nothing left for the runner: {}", String::from_utf8_lossy(&none.stderr));
}

#[test]
fn bubblewrap_refusing_is_named_with_package_and_setting_and_serve_only_warns() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let bwrap = bin.join("bwrap");
    // Present, but like a system that refuses user namespaces: exits with a message.
    std::fs::write(&bwrap, "#!/bin/sh\necho 'bwrap: Creating new namespace failed: Operation not permitted' >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&bwrap, std::fs::Permissions::from_mode(0o755)).unwrap();
    let old_path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{old_path}", bin.display());
    let s = start_serving_how(&root, "sandbox = \"bwrap\"\n", "", false, "127.0.0.1:0", &|c| {
        c.env("PATH", &path);
    });
    assert!(
        s.startup.contains("mf serve: warning:")
            && s.startup.contains("bubblewrap")
            && s.startup.contains("sandbox = \"none\"")
            && s.startup.contains("as your user")
            && s.startup.contains("bwrap: Creating new namespace failed: Operation not permitted"),
        "serve warns but starts:\n{}",
        s.startup
    );
    ok(&mf(&s, &owner, &["repo", "create", "br"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/br.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    ok(&git(&work, &["checkout", "-q", "-b", "agent/br-1"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "x"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/br-1"]));
    let o = mf(&s, &owner, &["-R", "br", "ci", "wait", "agent/br-1", "--timeout", "60", "--json"]);
    assert!(!o.status.success(), "refusing bubblewrap makes the job fail, not pass");
    let v = json(&o);
    assert_eq!(v["ci"]["status"], "fail", "{v}");
    let summary = v["ci"]["jobs"].as_array().unwrap().iter().filter_map(|j| j["summary"].as_str()).collect::<Vec<_>>().join(" ");
    for want in [
        "bubblewrap",
        "bwrap: Creating new namespace failed: Operation not permitted",
        "sandbox = \"none\"",
        "as your user",
        "only for trying mf out with code you trust",
    ] {
        assert!(summary.contains(want), "{want:?} in {summary:?} ({v})");
    }
    fn has_bwrap_note(dir: &std::path::Path) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else { return false };
        for e in entries.flatten() {
            let p = e.path();
            if p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".bwrap-note")) {
                return true;
            }
            if p.is_dir() && has_bwrap_note(&p) {
                return true;
            }
        }
        false
    }
    assert!(!has_bwrap_note(&root), "a failed job leaves no bwrap-note file beside its log");
    // A working fake bwrap (not sandboxing, but running the job) lets the same server pass it.
    std::fs::write(
        &bwrap,
        "#!/bin/sh\nwork=; script=;\nwhile [ $# -gt 0 ]; do case \"$1\" in --bind) if [ \"$3\" = /work ]; then work=$2; fi; shift 3;; --ro-bind) if [ \"$3\" = /mf/job.sh ]; then script=$2; fi; shift 3;; --setenv) export \"$2=$3\"; shift 3;; *) shift;; esac; done\n[ -n \"$script\" ] || exit 0\ncd \"$work\" || exit 1\nexec bash \"$script\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&bwrap, std::fs::Permissions::from_mode(0o755)).unwrap();
    ok(&mf(&s, &owner, &["-R", "br", "ci", "run", "agent/br-1"]));
    let deadline = Instant::now() + Duration::from_secs(60);
    let v = loop {
        let v = json(&mf(&s, &owner, &["-R", "br", "ci", "status", "agent/br-1", "--json"]));
        if matches!(v["ci"]["status"].as_str(), Some("pass" | "fail" | "error")) && v["ci"]["sha"] == v["sha"] {
            break v;
        }
        assert!(Instant::now() < deadline, "rerun never finished: {v}");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(v["ci"]["status"], "pass", "{v}");
    // Without bubblewrap at all, a job says which package to install and never runs.
    std::fs::remove_file(&bwrap).unwrap();
    std::fs::write(work.join("without-bwrap.txt"), "x").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "without bwrap"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/br-1"]));
    let deadline = Instant::now() + Duration::from_secs(60);
    let v = loop {
        let v = json(&mf(&s, &owner, &["-R", "br", "ci", "status", "agent/br-1", "--json"]));
        if v["ci"]["status"] == "error" && v["ci"]["sha"] == v["sha"] {
            break v;
        }
        assert!(Instant::now() < deadline, "missing bubblewrap never finished: {v}");
        std::thread::sleep(Duration::from_millis(200));
    };
    let summary = v["ci"]["jobs"].as_array().unwrap().iter().filter_map(|j| j["summary"].as_str()).collect::<Vec<_>>().join(" ");
    for want in ["bubblewrap is not installed", "bubblewrap package", "sandbox = \"none\"", "as your user"] {
        assert!(summary.contains(want), "{want:?} in {summary:?} ({v})");
    }
}

#[test]
fn a_runner_blocked_by_read_only_or_no_merge_says_it_can_only_fetch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let add = |extra: &str| -> String {
        let o = Command::new(MF)
            .args(["token", "add", "--user", "alex", "--role", "agent", "--agent", "runner.host", "--repos", "rr", "--expires", "1d", extra, "--root"])
            .arg(&root)
            .output()
            .unwrap();
        ok(&o).trim().to_string()
    };
    let ro = add("--read-only");
    let nm = add("--no-merge");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    ok(&mf(&s, &owner, &["repo", "create", "rr"]));
    for (tok, flag) in [(&ro, "read-only flag"), (&nm, "--no-merge flag")] {
        let who = ok(&mf(&s, tok, &["whoami"]));
        let want = format!("runner: its {flag} blocks the runner's calls; may only fetch its repos with git only (no LFS)");
        assert!(who.lines().any(|l| l == want), "{who}");
        assert!(!who.contains("run the \"host\" profile's jobs"), "{who}");
        match ureq::post(&format!("{}/api/ci/runner/claim", s.url)).set("Authorization", &format!("Bearer {tok}")).set("content-type", "application/json").send_string("{}") {
            Err(ureq::Error::Status(403, _)) => {}
            Ok(_) => panic!("a blocked runner token claimed a job"),
            Err(e) => panic!("expected 403 from claim: {e}"),
        }
    }
}

#[test]
fn a_continue_on_error_job_fails_on_its_own_and_the_run_still_passes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "coe"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/coe.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    std::fs::create_dir_all(work.join(".mf/workflows")).unwrap();
    std::fs::write(work.join(".mf/workflows/ci.yml"), "jobs:\n  test:\n    steps:\n      - run: 'true'\n  suites:\n    continue-on-error: true\n    steps:\n      - run: exit 2\n").unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-13-coe"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "coe"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-13-coe"]));
    let ci = json(&mf(&s, &owner, &["-R", "coe", "ci", "wait", "agent/mf-13-coe", "--timeout", "60", "--json"]));
    assert_eq!(ci["ci"]["status"], "pass", "{ci}");
    let st: Vec<(&str, &str)> = ci["ci"]["jobs"].as_array().unwrap().iter().map(|j| (j["job"].as_str().unwrap(), j["status"].as_str().unwrap())).collect();
    assert_eq!(st, [("ci/suites", "fail"), ("ci/test", "pass")]);
    assert!(ci["ci"]["summary"].as_str().unwrap().contains("not passed but continue-on-error: ci/suites"), "{ci}");
    // It merges: the run passed.
    ok(&mf(&s, &owner, &["-R", "coe", "merge", "agent/mf-13-coe"]));
}

#[test]
#[allow(clippy::result_large_err)]
fn a_passkey_is_enrolled_once_and_approves_exactly_one_action() {
    use base64::Engine;
    use p256::ecdsa::signature::Signer;
    use p256::elliptic_curve::Generate;
    use sha2::Digest;
    let b64u = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    let unb64u = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    // Without [web] there are no passkeys.
    refused_says(&mf(&s, &owner, &["passkey", "enrol"]), "no [web]");
    let port = s.url.rsplit(':').next().unwrap().to_string();
    let origin = format!("http://localhost:{port}");
    let conf = root.join("mf.toml");
    std::fs::write(&conf, format!("{}\n[web]\norigin = \"{origin}\"\nrp_id = \"localhost\"\n", std::fs::read_to_string(&conf).unwrap())).unwrap();
    // The enrolment page needs no token; its code is its key.
    let out = ok(&mf(&s, &owner, &["passkey", "enrol"]));
    let url = out.lines().find(|l| l.contains("/ui/enrol?code=")).unwrap().trim().to_string();
    assert!(url.starts_with(&format!("{origin}/ui/enrol?code=")), "{url}");
    let code = url.rsplit('=').next().unwrap().to_string();
    let page = ureq::get(&format!("{}/ui/enrol?code={code}", s.url)).call().unwrap().into_string().unwrap();
    assert!(page.contains("navigator.credentials.create"));
    let post = |path: &str, body: serde_json::Value| ureq::post(&format!("{}{path}", s.url)).send_json(body);
    let opts: serde_json::Value = post("/api/passkeys/enrol/options", serde_json::json!({ "code": code })).unwrap().into_json().unwrap();
    assert_eq!((opts["rp"]["id"].as_str(), opts["user"]["name"].as_str()), (Some("localhost"), Some("alex")));
    // The authenticator: a P-256 key, as a browser's would answer.
    let key = p256::ecdsa::SigningKey::generate();
    let rp_hash = sha2::Sha256::digest(b"localhost").to_vec();
    let cred_id = b"test-passkey-1".to_vec();
    let mut ad = rp_hash.clone();
    ad.push(0x45); // user present, verified, attested credential data
    ad.extend_from_slice(&0u32.to_be_bytes());
    ad.extend_from_slice(&[0u8; 16]);
    ad.extend_from_slice(&(cred_id.len() as u16).to_be_bytes());
    ad.extend_from_slice(&cred_id);
    let pt = key.verifying_key().to_sec1_point(false);
    let cose = ciborium::Value::Map(vec![
        (1.into(), 2.into()),
        (3.into(), (-7).into()),
        ((-1).into(), 1.into()),
        ((-2).into(), ciborium::Value::Bytes(pt.x().unwrap().to_vec())),
        ((-3).into(), ciborium::Value::Bytes(pt.y().unwrap().to_vec())),
    ]);
    ciborium::ser::into_writer(&cose, &mut ad).unwrap();
    let att = ciborium::Value::Map(vec![("fmt".into(), "none".into()), ("attStmt".into(), ciborium::Value::Map(vec![])), ("authData".into(), ciborium::Value::Bytes(ad))]);
    let mut att_bytes = vec![];
    ciborium::ser::into_writer(&att, &mut att_bytes).unwrap();
    let cdj = |ty: &str, ch: &str, origin: &str| serde_json::json!({ "type": ty, "challenge": ch, "origin": origin, "crossOrigin": false }).to_string().into_bytes();
    let enrol = serde_json::json!({ "code": code, "name": "laptop", "clientDataJSON": b64u(&cdj("webauthn.create", opts["challenge"].as_str().unwrap(), &origin)), "attestationObject": b64u(&att_bytes) });
    let done: serde_json::Value = post("/api/passkeys/enrol/finish", enrol.clone()).unwrap().into_json().unwrap();
    assert_eq!((done["user"].as_str(), done["name"].as_str()), (Some("alex"), Some("laptop")));
    // The code is spent.
    assert!(matches!(post("/api/passkeys/enrol/finish", enrol), Err(ureq::Error::Status(403, _))));
    assert!(ok(&mf(&s, &owner, &["passkey", "list"])).contains("laptop"));
    // An approval of one exact action, signed by that passkey.
    let asked = ok(&mf(&s, &owner, &["passkey", "approve", "merge agent/x at 0123abcd into main"]));
    let aurl = asked.lines().find(|l| l.contains("/ui/approve/")).unwrap().trim().to_string();
    let id = aurl.rsplit('/').next().unwrap().to_string();
    let ao: serde_json::Value = ureq::get(&format!("{}/api/approvals/{id}/options", s.url)).call().unwrap().into_json().unwrap();
    assert_eq!(ao["action"], "merge agent/x at 0123abcd into main");
    // The challenge is made when the person starts to sign, for the text the page shows (mf-elq1).
    let ch: serde_json::Value = post(&format!("/api/approvals/{id}/challenge"), serde_json::json!({ "action": ao["action"] })).unwrap().into_json().unwrap();
    let sign = |origin: &str, count: u32| {
        let c = cdj("webauthn.get", ch["challenge"].as_str().unwrap(), origin);
        let mut a = rp_hash.clone();
        a.push(0x05);
        a.extend_from_slice(&count.to_be_bytes());
        let mut msg = a.clone();
        msg.extend_from_slice(&sha2::Sha256::digest(&c));
        let sig: p256::ecdsa::Signature = key.sign(&msg);
        serde_json::json!({ "challenge_id": ch["challenge_id"], "id": b64u(&cred_id), "clientDataJSON": b64u(&c), "authenticatorData": b64u(&a), "signature": b64u(sig.to_der().as_bytes()) })
    };
    // Signed on another site, it's refused; signed here, it approves; once approved, that's that.
    assert!(matches!(post(&format!("/api/approvals/{id}/finish"), sign("https://evil.example", 1)), Err(ureq::Error::Status(403, _))));
    let approved: serde_json::Value = post(&format!("/api/approvals/{id}/finish"), sign(&origin, 1)).unwrap().into_json().unwrap();
    assert_eq!(approved["state"], "approved");
    assert!(matches!(post(&format!("/api/approvals/{id}/finish"), sign(&origin, 2)), Err(ureq::Error::Status(409, _))));
    let st = json(&mf(&s, &owner, &["--json", "passkey", "approve", "anything", "--wait", "0"]));
    assert_eq!(st["state"], "waiting", "a fresh approval waits: {st}");
    // Sign-in: the passkey signs a fresh challenge; the browser gets a session cookie.
    let signin = ureq::get(&format!("{}/ui/signin", s.url)).call().unwrap();
    // The pages' look (mf-v5v): ma's stylesheets and fonts and mf.css, served without a token, and
    // only from here (no inline styles, no fonts from elsewhere).
    let csp = signin.header("Content-Security-Policy").unwrap_or_default().to_string();
    assert!(csp.contains("style-src 'self'") && csp.contains("font-src 'self'") && !csp.contains("style-src 'unsafe-inline'"), "{csp}");
    let page = signin.into_string().unwrap();
    assert!(page.contains("navigator.credentials.get"));
    assert!(page.contains("/ui/static/ma/ma.css") && page.contains("/ui/static/mf.css") && !page.contains("<style"), "{page}");
    for (path, kind) in [("mf.css", "text/css"), ("ma/ma.css", "text/css"), ("ma/styles/tokens.css", "text/css"), ("ma/fonts/IBMPlexSans-Regular-Latin1.woff2", "font/woff2")] {
        let r = ureq::get(&format!("{}/ui/static/{path}", s.url)).call().unwrap();
        assert!(r.content_type().starts_with(kind), "{path}: {}", r.content_type());
    }
    assert!(matches!(ureq::get(&format!("{}/ui/static/ma/secrets.css", s.url)).call(), Err(ureq::Error::Status(404, _))), "only the assets, by name");
    let so: serde_json::Value = post("/api/signin/options", serde_json::json!({})).unwrap().into_json().unwrap();
    let signin = |count: u32| {
        let c = cdj("webauthn.get", so["challenge"].as_str().unwrap(), &origin);
        let mut a = rp_hash.clone();
        a.push(0x05);
        a.extend_from_slice(&count.to_be_bytes());
        let mut msg = a.clone();
        msg.extend_from_slice(&sha2::Sha256::digest(&c));
        let sig: p256::ecdsa::Signature = key.sign(&msg);
        serde_json::json!({ "challenge_id": so["id"], "id": b64u(&cred_id), "clientDataJSON": b64u(&c), "authenticatorData": b64u(&a), "signature": b64u(sig.to_der().as_bytes()) })
    };
    let r = post("/api/signin/finish", signin(3)).unwrap();
    let set = r.header("Set-Cookie").unwrap().to_string();
    assert!(set.starts_with("mf_session=") && set.contains("HttpOnly") && set.contains("Secure") && set.contains("SameSite=Strict"), "{set}");
    let cookie = set.split(';').next().unwrap().to_string();
    // Each challenge signs in once.
    assert!(matches!(post("/api/signin/finish", signin(4)), Err(ureq::Error::Status(403, _))));
    // Signed in: the person, reading only.
    let who: serde_json::Value = ureq::get(&format!("{}/api/whoami", s.url)).set("Cookie", &cookie).call().unwrap().into_json().unwrap();
    assert_eq!((who["user"].as_str(), who["role"].as_str(), who["read_only"].as_bool()), (Some("alex"), Some("owner"), Some(true)), "{who}");
    let ask = ureq::post(&format!("{}/api/approvals", s.url)).set("Cookie", &cookie).send_json(serde_json::json!({ "action": "x" }));
    assert!(matches!(ask, Err(ureq::Error::Status(403, _))), "a session changes nothing");
    // The CI page (mf-ys9.4): a repo's branches and their runs, to the signed-in person.
    ok(&mf(&s, &owner, &["repo", "create", "pg"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/pg.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "echo page-log-line");
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-14-page"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "page"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-14-page"]));
    let ci = json(&mf(&s, &owner, &["-R", "pg", "ci", "wait", "agent/mf-14-page", "--timeout", "60", "--json"]));
    assert_eq!(ci["ci"]["status"], "pass", "{ci}");
    let agent = ureq::builder().redirects(0).build();
    let r = agent.get(&format!("{}/ui/ci/pg/agent/mf-14-page", s.url)).call().unwrap();
    assert_eq!((r.status(), r.header("Location")), (303, Some("/ui/signin?next=/ui/ci/pg/agent/mf-14-page")), "not signed in: to sign in, and back");
    let r = agent.get(&format!("{}/", s.url)).call().unwrap();
    assert_eq!((r.status(), r.header("Location")), (303, Some("/ui/needs")), "the front door is what needs you (mf-ys9.2)");
    // No token: git is asked for one (Basic), a browser elsewhere isn't (no password box).
    match agent.get(&format!("{}/api/repos", s.url)).call() {
        Err(ureq::Error::Status(401, r)) => assert!(r.header("WWW-Authenticate").is_none()),
        other => panic!("{other:?}"),
    }
    match agent.get(&format!("{}/git/pg.git/info/refs?service=git-upload-pack", s.url)).call() {
        Err(ureq::Error::Status(401, r)) => assert!(r.header("WWW-Authenticate").is_some()),
        other => panic!("{other:?}"),
    }
    let page = agent.get(&format!("{}/ui/ci/pg/agent/mf-14-page", s.url)).set("Cookie", &cookie).call().unwrap().into_string().unwrap();
    assert!(page.contains("/ci/branches") && page.contains("textContent"));
    let bs: serde_json::Value = ureq::get(&format!("{}/api/repos/pg/ci/branches", s.url)).set("Cookie", &cookie).call().unwrap().into_json().unwrap();
    assert_eq!((bs[0]["ref"].as_str(), bs[0]["status"].as_str()), (Some("refs/heads/agent/mf-14-page"), Some("pass")), "{bs}");
    let run = bs[0]["run"].as_u64().unwrap();
    let log = ureq::get(&format!("{}/api/repos/pg/ci/log/{run}?job=ci/ci", s.url)).set("Cookie", &cookie).call().unwrap().into_string().unwrap();
    assert!(log.contains("page-log-line"), "{log}");
    // A head waiting for its first run shows as queued, and first, not blank among the rest.
    ok(&mf(&s, &owner, &["ci", "drain"]));
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-15-waits"]));
    std::fs::write(work.join("w"), "w").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "waits"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-15-waits"]));
    let bs: serde_json::Value = ureq::get(&format!("{}/api/repos/pg/ci/branches", s.url)).set("Cookie", &cookie).call().unwrap().into_json().unwrap();
    assert_eq!((bs[0]["ref"].as_str(), bs[0]["status"].as_str()), (Some("refs/heads/agent/mf-15-waits"), Some("queued")), "{bs}");
    ok(&mf(&s, &owner, &["ci", "drain", "--off"]));
    ok(&git(&work, &["checkout", "-q", "agent/mf-14-page"]));
    // A rerun from the page: only with the page's header.
    let rerun = |hdr: bool| {
        let mut q = ureq::post(&format!("{}/api/repos/pg/ci/run", s.url)).set("Cookie", &cookie);
        if hdr {
            q = q.set("X-MF-Page", "1");
        }
        q.send_json(serde_json::json!({ "ref": "agent/mf-14-page" }))
    };
    assert!(matches!(rerun(false), Err(ureq::Error::Status(403, _))));
    let again: serde_json::Value = rerun(true).unwrap().into_json().unwrap();
    assert_eq!(again["ref"], "refs/heads/agent/mf-14-page", "{again}");
    // The review page (mf-t50.6) is read-only (Alex, 2026-12-09): a session can't open or answer
    // threads, even with the page's header, nor give a verdict.
    let wf = ".mf/workflows/ci.yml";
    let thread = |hdr: bool| {
        let mut q = ureq::post(&format!("{}/api/repos/pg/review/threads", s.url)).set("Cookie", &cookie);
        if hdr {
            q = q.set("X-MF-Page", "1");
        }
        q.send_json(serde_json::json!({ "ref": "agent/mf-14-page", "act": "open", "path": wf, "from": 1, "body": "From the page." }))
    };
    assert!(matches!(thread(false), Err(ureq::Error::Status(403, _))), "without the page's header, a session writes nothing");
    let made: serde_json::Value = thread(true).unwrap().into_json().unwrap();
    assert_eq!((made["thread"]["id"].as_str(), made["thread"]["state"].as_str()), (Some("r1"), Some("open")), "{made}");
    let posted: serde_json::Value = ureq::get(&format!("{}/api/repos/pg/review/threads?ref=agent/mf-14-page&open=1", s.url)).set("Cookie", &cookie).call().unwrap().into_json().unwrap();
    assert!(posted["threads"].as_array().unwrap().iter().any(|t| t["id"] == "r1"), "{posted}");
    let verdict = ureq::post(&format!("{}/api/repos/pg/review", s.url)).set("Cookie", &cookie).set("X-MF-Page", "1").send_json(serde_json::json!({ "ref": "agent/mf-14-page", "verdict": "approve" }));
    assert!(matches!(verdict, Err(ureq::Error::Status(403, _))), "a verdict is not the page's");
    let d: serde_json::Value = ureq::get(&format!("{}/api/repos/pg/diff?ref=agent/mf-14-page", s.url)).set("Cookie", &cookie).call().unwrap().into_json().unwrap();
    assert!(d["files"].as_array().unwrap().iter().any(|f| f["path"] == wf), "{d}");
    let page = agent.get(&format!("{}/ui/review/pg/agent/mf-14-page", s.url)).set("Cookie", &cookie).call().unwrap().into_string().unwrap();
    assert!(page.contains("/review/threads") && page.contains("X-MF-Page") && page.contains("lineId(f.path, n)") && page.contains("/ui/static/highlight.js"), "the review page opens a thread from a line, with anchors and a vendored highlighter");
    // Never for git.
    assert!(matches!(ureq::get(&format!("{}/git/rr.git/info/refs?service=git-upload-pack", s.url)).set("Cookie", &cookie).call(), Err(ureq::Error::Status(401, _))));
    // Signed out, the cookie is nothing.
    let out = ureq::post(&format!("{}/api/signout", s.url)).set("Cookie", &cookie).call().unwrap();
    assert!(out.header("Set-Cookie").unwrap().contains("Max-Age=0"));
    assert!(matches!(ureq::get(&format!("{}/api/whoami", s.url)).set("Cookie", &cookie).call(), Err(ureq::Error::Status(401, _))));
    // Human-only paths (mf-spl.1): main's .mf/policy.toml names them; a merge changing one waits
    // for the person's passkey approval of exactly that merge.
    let approve = |id: &str, count: u32| {
        let o: serde_json::Value = ureq::get(&format!("{}/api/approvals/{id}/options", s.url)).call().unwrap().into_json().unwrap();
        let ch: serde_json::Value = post(&format!("/api/approvals/{id}/challenge"), serde_json::json!({ "action": o["action"] })).unwrap().into_json().unwrap();
        let c = cdj("webauthn.get", ch["challenge"].as_str().unwrap(), &origin);
        let mut a = rp_hash.clone();
        a.push(0x05);
        a.extend_from_slice(&count.to_be_bytes());
        let mut msg = a.clone();
        msg.extend_from_slice(&sha2::Sha256::digest(&c));
        let sig: p256::ecdsa::Signature = key.sign(&msg);
        let body = serde_json::json!({ "challenge_id": ch["challenge_id"], "id": b64u(&cred_id), "clientDataJSON": b64u(&c), "authenticatorData": b64u(&a), "signature": b64u(sig.to_der().as_bytes()) });
        post(&format!("/api/approvals/{id}/finish"), body).unwrap();
        o["action"].as_str().unwrap().to_string()
    };
    // In pg, whose agent/mf-14-page (a workflow, its CI passed) is main's first merge.
    let hp = work.clone();
    let land = |branch: &str, files: &[(&str, &str)]| {
        ok(&git(&hp, &["checkout", "-q", "-B", branch]));
        for (p, body) in files {
            let f = hp.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, body).unwrap();
        }
        ok(&git(&hp, &["add", "-A"]));
        ok(&git(&hp, &["commit", "-q", "-m", branch]));
        ok(&git(&hp, &["push", "-q", "origin", branch]));
        let ci = json(&mf(&s, &owner, &["-R", "pg", "ci", "wait", branch, "--timeout", "60", "--json"]));
        assert_eq!(ci["ci"]["status"], "pass", "{ci}");
        mf(&s, &owner, &["-R", "pg", "merge", branch])
    };
    // No policy yet: an ordinary merge goes through (once the page's rerun above is done).
    let ci = json(&mf(&s, &owner, &["-R", "pg", "ci", "wait", "agent/mf-14-page", "--timeout", "180", "--json"]));
    assert_eq!(ci["ci"]["status"], "pass", "{ci}");
    ok(&mf(&s, &owner, &["-R", "pg", "merge", "agent/mf-14-page"]));
    // The policy itself is human-only from the start.
    // A held merge says which paths and links its approval; the id is the link's last part.
    let held = |r: &Output| -> (String, String) {
        let t = String::from_utf8_lossy(&r.stderr).to_string();
        assert!(!r.status.success() && t.contains("waits for alex's passkey approval"), "{t}");
        let id = t.split("/ui/approve/").nth(1).unwrap().split(',').next().unwrap().trim().to_string();
        (t, id)
    };
    // The policy itself is human-only from the start.
    let (t, id) = held(&land("agent/mf-16-policy", &[(".mf/policy.toml", "human_only = [\".mf/workflows/**\"]\n")]));
    assert!(t.contains("human-only paths (.mf/policy.toml)"), "{t}");
    // Asked again, the same approval (no second one); approved, the merge goes through.
    let (_, id2) = held(&mf(&s, &owner, &["-R", "pg", "merge", "agent/mf-16-policy"]));
    assert_eq!(id2, id);
    // The dashboard (mf-ys9.2) lists it for alex while it waits, with each repo's main. Signed
    // in again (the cookie above was signed out), with a fresh challenge.
    let so2: serde_json::Value = post("/api/signin/options", serde_json::json!({})).unwrap().into_json().unwrap();
    let c2 = cdj("webauthn.get", so2["challenge"].as_str().unwrap(), &origin);
    let mut a2 = rp_hash.clone();
    a2.push(0x05);
    a2.extend_from_slice(&5u32.to_be_bytes());
    let mut msg2 = a2.clone();
    msg2.extend_from_slice(&sha2::Sha256::digest(&c2));
    let sig2: p256::ecdsa::Signature = key.sign(&msg2);
    let r2 = post("/api/signin/finish", serde_json::json!({ "challenge_id": so2["id"], "id": b64u(&cred_id), "clientDataJSON": b64u(&c2), "authenticatorData": b64u(&a2), "signature": b64u(sig2.to_der().as_bytes()) })).unwrap();
    let cookie = r2.header("Set-Cookie").unwrap().split(';').next().unwrap().to_string();
    let needs = |c: &str| -> serde_json::Value { ureq::get(&format!("{}/api/needs", s.url)).set("Cookie", c).call().unwrap().into_json().unwrap() };
    let n = needs(&cookie);
    assert_eq!(n["user"], "alex", "{n}");
    let waiting = n["approvals"].as_array().unwrap();
    assert!(waiting.iter().any(|a| a["id"] == id.as_str() && a["action"].as_str().unwrap().contains(".mf/policy.toml") && a["url"] == format!("/ui/approve/{id}").as_str()), "{n}");
    assert!(n["mains"].as_array().unwrap().iter().any(|m| m["repo"] == "pg"), "{n}");
    let page = agent.get(&format!("{}/ui/needs", s.url)).set("Cookie", &cookie).call().unwrap().into_string().unwrap();
    assert!(page.contains("/api/needs") && !page.contains("/api/queue") && page.contains("textContent"), "drawn from /api/needs alone, as text");
    let queue = agent.get(&format!("{}/ui/queue", s.url)).set("Cookie", &cookie).call().unwrap().into_string().unwrap();
    assert!(queue.contains("/api/merge-queue") && !queue.contains("/api/queue") && !queue.contains("/api/ci/drain") && queue.contains("textContent"), "the queue page reads only the merge queue, from the API, as text: what holds it up comes with it (mf-pg06.8)");
    // mf-gs3: one queue page per repo, a branches page for what isn't queued, and the logo's home.
    let repoq = agent.get(&format!("{}/ui/queue/pg", s.url)).set("Cookie", &cookie).call().unwrap().into_string().unwrap();
    assert!(repoq.contains("'/api/repos/' + encodeURIComponent(repo) + '/merge-queue'") && !repoq.contains("/api/queue") && repoq.contains("'/ui/branches/' + encodeURIComponent(repo)") && repoq.contains("class=\"mf-logo\" href=\"/ui/needs\""), "{repoq}");
    assert!(!repoq.contains("Waiting for CI") && !repoq.contains("Green, not queued"), "the queue page is only the queue: {repoq}");
    let branches = agent.get(&format!("{}/ui/branches/pg", s.url)).set("Cookie", &cookie).call().unwrap().into_string().unwrap();
    assert!(branches.contains("CI passed, not queued") && !branches.contains("CI passed, and not in a queue."), "{branches}");
    assert!(branches.contains("await get('/api/queue?repo=' + encodeURIComponent(repo) + '&all=1')") && branches.contains("ready to merge"), "{branches}");
    let action = approve(&id, 10);
    assert!(!needs(&cookie)["approvals"].as_array().unwrap().iter().any(|a| a["id"] == id.as_str()), "approved, it no longer waits");
    assert!(action.contains("into main of pg") && action.contains(".mf/policy.toml"), "{action}");
    ok(&mf(&s, &owner, &["-R", "pg", "merge", "agent/mf-16-policy"]));
    // Now a workflow change waits (and a change elsewhere doesn't: agent/mf-1ta-notes below).
    ok(&git(&hp, &["fetch", "-q", "origin", "main"]));
    ok(&git(&hp, &["checkout", "-q", "-B", "main", "FETCH_HEAD"]));
    let (t, other) = held(&land("agent/mf-16-wf", &[(".mf/workflows/ci.yml", "jobs:\n  ci:\n    steps:\n      - run: echo changed\n")]));
    assert!(t.contains("human-only paths (.mf/workflows/ci.yml)"), "{t}");
    // Its own approval, not the policy merge's.
    assert_ne!(other, id);
    approve(&other, 11);
    ok(&mf(&s, &owner, &["-R", "pg", "merge", "agent/mf-16-wf"]));
    // mf-1ta: rebased onto a newer main (as the merge queue does) over a commit that doesn't touch
    // them, the same human-only change keeps its approval: no second one.
    let to_main = || {
        ok(&git(&hp, &["fetch", "-q", "origin", "main"]));
        ok(&git(&hp, &["checkout", "-q", "-B", "main", "FETCH_HEAD"]));
    };
    let wf = |say: &str| format!("jobs:\n  ci:\n    steps:\n      - run: echo {say}\n");
    to_main();
    let (_, third) = held(&land("agent/mf-1ta-wf", &[(".mf/workflows/ci.yml", &wf("third"))]));
    approve(&third, 12);
    to_main();
    ok(&land("agent/mf-1ta-notes", &[("NOTES", "elsewhere\n")]));
    ok(&git(&hp, &["checkout", "-q", "agent/mf-1ta-wf"]));
    ok(&git(&hp, &["fetch", "-q", "origin", "main"]));
    ok(&git(&hp, &["rebase", "-q", "FETCH_HEAD"]));
    ok(&git(&hp, &["push", "-q", "-f", "origin", "agent/mf-1ta-wf"]));
    let ci = json(&mf(&s, &owner, &["-R", "pg", "ci", "wait", "agent/mf-1ta-wf", "--timeout", "60", "--json"]));
    assert_eq!(ci["ci"]["status"], "pass", "{ci}");
    ok(&mf(&s, &owner, &["-R", "pg", "merge", "agent/mf-1ta-wf"]));
    // Another human-only change on the same branch is another approval.
    to_main();
    let (_, fourth) = held(&land("agent/mf-1ta-wf2", &[(".mf/workflows/ci.yml", &wf("fourth"))]));
    approve(&fourth, 13);
    std::fs::write(hp.join(".mf/workflows/ci.yml"), wf("fifth")).unwrap();
    ok(&git(&hp, &["commit", "-q", "-am", "fifth"]));
    ok(&git(&hp, &["push", "-q", "origin", "agent/mf-1ta-wf2"]));
    let ci = json(&mf(&s, &owner, &["-R", "pg", "ci", "wait", "agent/mf-1ta-wf2", "--timeout", "60", "--json"]));
    assert_eq!(ci["ci"]["status"], "pass", "{ci}");
    let (_, fifth) = held(&mf(&s, &owner, &["-R", "pg", "merge", "agent/mf-1ta-wf2"]));
    assert_ne!(fifth, fourth, "a changed human-only file asks again");
    // The dashboard (mf-ys9.2) shows that ask while it stands, and not once its branch moves on.
    assert!(needs(&cookie)["approvals"].as_array().unwrap().iter().any(|a| a["id"] == fifth.as_str()));
    std::fs::write(hp.join("NOTES2"), "moved on\n").unwrap();
    ok(&git(&hp, &["add", "-A"]));
    ok(&git(&hp, &["commit", "-q", "-m", "moved on"]));
    ok(&git(&hp, &["push", "-q", "origin", "agent/mf-1ta-wf2"]));
    assert!(!needs(&cookie)["approvals"].as_array().unwrap().iter().any(|a| a["id"] == fifth.as_str()), "an ask for a commit its branch has moved past is no longer shown");
    let _ = unb64u;
    let log = std::fs::read_to_string(root.join("audit.jsonl")).unwrap();
    assert!(log.contains("passkey_add") && log.contains("\"approval\"") && log.contains("\"signin\""), "{log}");
}

#[test]
#[allow(clippy::result_large_err)]
fn the_mf_cli_falls_back_to_the_server_binary_until_a_signed_build_exists() {
    // mf-smm: until a signed mf-main build exists (or with no [release] key), the no-token
    // /api/cli/mf and mf.sha256 still install the server's own binary (streamed) for existing
    // cloud setups, while /api/cli/mf.sig is 404 so the pinned setup refuses unsigned input.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "priv"]));
    let get = |path: &str| ureq::get(&format!("{}{path}", s.url)).call();
    let mut bin = vec![];
    std::io::Read::read_to_end(&mut get("/api/cli/mf").unwrap().into_reader(), &mut bin).unwrap();
    assert_eq!(bin, std::fs::read(MF).unwrap(), "the server's own binary while unsigned");
    let own_sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bin));
    assert_eq!(get("/api/cli/mf.sha256").unwrap().into_string().unwrap(), format!("{own_sha}  mf\n"));
    assert!(matches!(get("/api/cli/mf.sig"), Err(ureq::Error::Status(404, _))), "no signature until a signed build");
    // Everything else still needs a token.
    for path in ["/api/repos", "/api/repos/priv/packages", "/api/queue"] {
        assert!(matches!(get(path), Err(ureq::Error::Status(401, _))), "{path} without a token");
    }
}

#[test]
#[allow(clippy::result_large_err)]
fn the_signed_mf_cli_is_served_with_no_token_and_verifies_with_the_pinned_key_and_setup_script() {
    use base64::Engine;
    // mf-smm: CI publishes mf-main signed (sign: in build.yml); a no-token URL serves the latest
    // signed package's mf and mf.sig (never the server's own binary), and deploy/cloud/setup.sh
    // installs it with no token after checking the pinned key.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let ci = "sandbox = \"none\"\n[profile.host]\nrunner = true\nrepos = [\"microforge\"]\nworkflows = [\"build\"]\nrefs = [\"refs/heads/main\"]\ntimeout_s = 300\n[profile.host.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n";
    let s = start_with(&root, ci, false);
    let key = root.join("release.pem");
    ok(&Command::new(MF).args(["release", "keygen", "--out"]).arg(&key).output().unwrap());
    let pubkey = ok(&Command::new(MF).args(["release", "pubkey", "--key"]).arg(&key).output().unwrap());
    let field = |name: &str| pubkey.lines().find_map(|l| l.strip_prefix(name)).unwrap_or("").trim().to_string();
    let raw = {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(field("public key ")).unwrap()
    };
    let pem = {
        let mut der = vec![0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
        der.extend_from_slice(&raw);
        let body = base64::engine::general_purpose::STANDARD.encode(&der);
        format!("-----BEGIN PUBLIC KEY-----\n{body}\n-----END PUBLIC KEY-----\n")
    };
    let mut conf = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    conf.push_str(&format!("\n[release]\nkey_file = \"{}\"\nenvironment = \"mf-ci\"\n", key.display()));
    std::fs::write(root.join("mf.toml"), conf).unwrap();
    ok(&mf(&s, &owner, &["repo", "create", "microforge"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/microforge.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    std::fs::create_dir_all(work.join(".mf/workflows")).unwrap();
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    std::fs::create_dir_all(work.join("deploy/wicket")).unwrap();
    std::fs::copy(repo_root.join("deploy/verify-release.sh"), work.join("deploy/verify-release.sh")).unwrap();
    std::fs::copy(repo_root.join("deploy/backup.sh"), work.join("deploy/backup.sh")).unwrap();
    std::fs::copy(repo_root.join("deploy/wicket/build.sh"), work.join("deploy/wicket/build.sh")).unwrap();
    std::fs::write(work.join("deploy/release-signing.pub"), &pem).unwrap();
    // The deploy job writes beside it and renames: the wait below reads the file once it exists,
    // and curl's own -o file exists (empty) before its buffered body is written (mf-3z5b's CI 9148).
    let deploy_fetched = tmp.path().join("deploy-fetched");
    std::fs::write(work.join(".mf/workflows/ci.yml"), "jobs:\n  quick:\n    steps:\n      - run: 'true'\n").unwrap();
    let signed_wf = format!(
        "on:\n  push:\n    branches: [main]\njobs:\n  check:\n    steps:\n      - run: sleep 1\n  build:\n    steps:\n      - run: |\n          mkdir -p dist\n          printf '#!/bin/sh\\necho mf published build\\n' > dist/mf\n          chmod 755 dist/mf\n          (cd dist && sha256sum mf > mf.sha256)\n    publish:\n      package: mf-main\n      version: ${{MF_SHA}}\n      files: [dist/mf, dist/mf.sha256]\n      sign: [dist/mf]\n  deploy:\n    needs: build\n    steps:\n      - run: |\n          /usr/bin/curl -fsS {}/api/cli/mf -o \"{out}.part\" && mv \"{out}.part\" \"{out}\"\n",
        s.url,
        out = deploy_fetched.display()
    );
    std::fs::write(work.join(".mf/workflows/build.yml"), &signed_wf).unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-smm-build"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "signed cli build"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-smm-build"]));
    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    ok(&mf(&s, &owner, &["-R", "microforge", "ci", "wait", "agent/mf-smm-build", "--timeout", "180"]));
    ok(&mf(&s, &owner, &["-R", "microforge", "merge", "agent/mf-smm-build"]));
    wait_for(Duration::from_secs(180), Duration::from_millis(100), || {
        let published = api_get(&s, &owner, &format!("/api/repos/microforge/packages/mf-main/{sha}")).is_some_and(|v| v["unfinished"] != true && v.to_string().contains("mf.sig"));
        if published {
            Ok(())
        } else {
            Err(format!("signed mf-main {sha} never published"))
        }
    });
    let pkg_file = |file: &str| -> Vec<u8> {
        let r = ureq::get(&format!("{}/api/repos/microforge/packages/mf-main/{sha}/{file}", s.url))
            .set("Authorization", &format!("Bearer {owner}"))
            .call()
            .unwrap_or_else(|e| panic!("package file {file}: {e}"));
        let mut v = vec![];
        std::io::Read::read_to_end(&mut r.into_reader(), &mut v).unwrap();
        v
    };
    let published = pkg_file("mf");
    let published_sig = String::from_utf8(pkg_file("mf.sig")).unwrap();
    let get = |path: &str| ureq::get(&format!("{}{path}", s.url)).call();
    let bin = {
        let mut v = vec![];
        std::io::Read::read_to_end(&mut get("/api/cli/mf").unwrap().into_reader(), &mut v).unwrap();
        v
    };
    assert_eq!(bin, published, "the published signed CLI, not the server binary");
    assert_ne!(bin, std::fs::read(MF).unwrap(), "not the running server's binary");
    // The real workflow shape: a signed publish, an independent gating job, and a dependent job
    // that fetches the signed package; the dependent sees it (no A-needs-B/B-waits-for-A deadlock).
    let deploy_deadline = Instant::now() + Duration::from_secs(30);
    wait_for(Duration::from_secs(30), Duration::from_millis(25), || {
        if deploy_fetched.exists() {
            Ok(())
        } else if Instant::now() >= deploy_deadline {
            let note = String::from_utf8_lossy(&mf(&s, &owner, &["-R", "microforge", "commit", &sha, "--json"]).stdout).to_string();
            let log = mf(&s, &owner, &["-R", "microforge", "ci", "log", &sha, "--job", "build/deploy"]).stdout;
            Err(format!("the dependent deploy job never fetched the signed CLI; note: {note}; log: {}", String::from_utf8_lossy(&log)))
        } else {
            Err("the dependent deploy job has not fetched the signed CLI yet".to_string())
        }
    });
    assert_eq!(std::fs::read(&deploy_fetched).unwrap(), bin, "deploy fetched the signed published build");
    let sig = get("/api/cli/mf.sig").unwrap().into_string().unwrap();
    assert_eq!(sig, published_sig);
    let sum = get("/api/cli/mf.sha256").unwrap().into_string().unwrap();
    let want = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bin));
    assert_eq!(sum, format!("{want}  mf\n"));
    // deploy/wicket/build.sh accepts the signed build for its commit with the pinned key.
    let built = Command::new("sh").arg(work.join("deploy/wicket/build.sh")).arg(&sha).env("MF_URL", &s.url).env("MF_TOKEN", &owner).env("PATH", "/usr/bin:/bin").output().unwrap();
    let said_built = ok(&built);
    assert!(said_built.contains("fetched program/mf"), "{said_built}");
    assert_eq!(std::fs::read(work.join("deploy/wicket/program/mf")).unwrap(), bin);

    // `mf release verify` and deploy/verify-release.sh both accept it with the pinned key and
    // refuse a changed artifact or a wrong key.
    let art = tmp.path().join("mf");
    std::fs::write(&art, &bin).unwrap();
    let sigfile = tmp.path().join("mf.sig");
    std::fs::write(&sigfile, &sig).unwrap();
    let pkfile = tmp.path().join("release-signing.pub");
    std::fs::write(&pkfile, &pem).unwrap();
    ok(&Command::new(MF).args(["release", "verify"]).arg(&art).arg(&sigfile).arg("--pubkey").arg(&pkfile).output().unwrap());
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy");
    ok(&Command::new("sh").arg(scripts.join("verify-release.sh")).arg(&pkfile).arg(&art).arg(&sigfile).arg("mf").output().unwrap());
    let wrong = tmp.path().join("wrong.pub");
    std::fs::write(&wrong, format!("-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n", base64::engine::general_purpose::STANDARD.encode([0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00].iter().copied().chain(std::iter::repeat_n(1u8, 32)).collect::<Vec<_>>()))).unwrap();
    refused(&Command::new("sh").arg(scripts.join("verify-release.sh")).arg(&wrong).arg(&art).arg(&sigfile).arg("mf").output().unwrap(), "a wrong pinned key refuses the signature");
    std::fs::write(&art, b"tampered").unwrap();
    refused(&Command::new("sh").arg(scripts.join("verify-release.sh")).arg(&pkfile).arg(&art).arg(&sigfile).arg("mf").output().unwrap(), "a changed artifact refuses");
    std::fs::write(&art, &bin).unwrap();

    // deploy/cloud/setup.sh: a fresh session with no token installs and runs it, with the pinned
    // key written into the script (the test substitutes its release key for the committed one).
    let setup_script = std::fs::read_to_string(scripts.join("cloud/setup.sh")).unwrap();
    let start = setup_script.find("<<'EOF_RELEASE_PUBKEY'\n").unwrap() + "<<'EOF_RELEASE_PUBKEY'\n".len();
    let end = setup_script[start..].find("EOF_RELEASE_PUBKEY").unwrap() + start;
    let script = format!("{}{}{}", &setup_script[..start], pem, &setup_script[end..]);
    let setup = tmp.path().join("setup.sh");
    std::fs::write(&setup, script).unwrap();
    let home = tmp.path().join("cloud-home");
    std::fs::create_dir_all(&home).unwrap();
    let o = Command::new("sh").arg(&setup).env("MF_URL", &s.url).env("HOME", &home).env_remove("MF_TOKEN").env_remove("MF_TOKEN_FILE").env_remove("MF_TOKEN_INJECTED").output().unwrap();
    let said = ok(&o);
    assert!(said.contains("installed mf") && said.contains("mf published build"), "{said}");
    let installed = home.join(".local/bin/mf");
    assert!(installed.is_file());
    assert_eq!(std::fs::read(&installed).unwrap(), bin);

    // A merge whose pre-merge main doesn't sign publishes an unsigned mf-main: a commit whose own
    // build.yml declares no sign for mf (older/unsigned workflow) still deploys as before, and
    // /api/cli still serves the newest build whose signature verifies.
    const NO_SIGN: &str = "jobs:\n  build:\n    steps:\n      - run: |\n          mkdir -p dist\n          printf '#!/bin/sh\\necho mf published build\\n' > dist/mf\n          chmod 755 dist/mf\n          (cd dist && sha256sum mf > mf.sha256)\n    publish:\n      package: mf-main\n      version: ${MF_SHA}\n      files: [dist/mf, dist/mf.sha256]\n";
    let merge_branch = |branch: &str, file: &[u8]| -> String {
        ok(&git(&work, &["fetch", "-q", "origin"]));
        ok(&git(&work, &["checkout", "-q", "-B", branch, "origin/main"]));
        std::fs::write(work.join(".mf/workflows/build.yml"), file).unwrap();
        ok(&git(&work, &["add", ".mf/workflows/build.yml"]));
        ok(&git(&work, &["commit", "-q", "-m", branch]));
        ok(&git(&work, &["push", "-q", "origin", branch]));
        let head = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
        ok(&mf(&s, &owner, &["-R", "microforge", "ci", "wait", branch, "--timeout", "180"]));
        ok(&mf(&s, &owner, &["-R", "microforge", "merge", branch]));
        head
    };
    let wait_files = |version: &str, signed: bool| -> serde_json::Value {
        wait_for(Duration::from_secs(180), Duration::from_millis(100), || {
            let ready = api_get(&s, &owner, &format!("/api/repos/microforge/packages/mf-main/{version}")).is_some_and(|v| {
                let files: Vec<&str> = v["files"].as_array().unwrap().iter().filter_map(|f| f["name"].as_str()).collect();
                v["unfinished"] != true && files.contains(&"mf.sha256") && files.contains(&"mf.sig") == signed
            });
            if ready { Ok(()) } else { Err(format!("mf-main {version} never published (signed={signed})")) }
        });
        json(&mf(&s, &owner, &["-R", "microforge", "package", "show", "mf-main", version, "--json"]))
    };
    // The merge that removes sign was built by main's still-signing workflow: signed.
    let signed2 = merge_branch("agent/mf-smm-remove-sign", NO_SIGN.as_bytes());
    wait_files(&signed2, true);
    let unsigned = format!("{NO_SIGN}# no sign\n");
    let unsigned_sha = merge_branch("agent/mf-smm-unsigned", unsigned.as_bytes());
    let v = wait_files(&unsigned_sha, false);
    let names: Vec<&str> = v["files"].as_array().unwrap().iter().filter_map(|f| f["name"].as_str()).collect();
    assert!(names.contains(&"mf") && !names.contains(&"mf.sig"), "{v}");
    let unsigned_build = Command::new("sh").arg(work.join("deploy/wicket/build.sh")).arg(&unsigned_sha).env("MF_URL", &s.url).env("MF_TOKEN", &owner).env("PATH", "/usr/bin:/bin").output().unwrap();
    let said_unsigned = ok(&unsigned_build);
    assert!(said_unsigned.contains("fetched program/mf"), "{said_unsigned}");
    assert_eq!(std::fs::read(work.join("deploy/wicket/program/mf")).unwrap(), bin);
    let mut again = vec![];
    std::io::Read::read_to_end(&mut get("/api/cli/mf").unwrap().into_reader(), &mut again).unwrap();
    assert_eq!(again, bin, "the newest signed build is still served");
    let again_sig = get("/api/cli/mf.sig").unwrap().into_string().unwrap();
    let sig_json: serde_json::Value = serde_json::from_str(&again_sig).unwrap();
    let claims: serde_json::Value = serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(sig_json["payload"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(claims["commit"], signed2.as_str(), "not the unsigned version's signature");
}

#[test]
fn build_sh_requires_a_signature_only_when_the_commit_declares_one() {
    use base64::Engine;
    // mf-smm review: build.sh requires a signature according to the workflow that built the
    // version (main before the merge, refs/mf/base/<sha>, else the commit's own build.yml): an
    // old unsigned workflow deploys with just its sha256 as before, mf-smm's own merge built by
    // main's pre-merge unsigned workflow still deploys, and once main's workflow signs, the next
    // merge publishes a signed package which build.sh requires and accepts.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let ci = "sandbox = \"none\"\n[profile.host]\nrunner = true\nrepos = [\"microforge\"]\nworkflows = [\"build\"]\nrefs = [\"refs/heads/main\"]\ntimeout_s = 300\n[profile.host.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n";
    let s = start_with(&root, ci, false);
    let key = root.join("release.pem");
    ok(&Command::new(MF).args(["release", "keygen", "--out"]).arg(&key).output().unwrap());
    let pubkey = ok(&Command::new(MF).args(["release", "pubkey", "--key"]).arg(&key).output().unwrap());
    let mut conf = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    conf.push_str(&format!("\n[release]\nkey_file = \"{}\"\nenvironment = \"mf-ci\"\n", key.display()));
    std::fs::write(root.join("mf.toml"), conf).unwrap();
    let raw = {
        let line = pubkey.lines().find_map(|l| l.strip_prefix("public key ")).unwrap_or("").trim();
        base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(line).unwrap()
    };
    let mut der = vec![0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
    der.extend_from_slice(&raw);
    let pem = format!("-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n", base64::engine::general_purpose::STANDARD.encode(&der));
    ok(&mf(&s, &owner, &["repo", "create", "microforge"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/microforge.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    std::fs::create_dir_all(work.join(".mf/workflows")).unwrap();
    std::fs::create_dir_all(work.join("deploy/wicket")).unwrap();
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    std::fs::copy(repo_root.join("deploy/verify-release.sh"), work.join("deploy/verify-release.sh")).unwrap();
    std::fs::copy(repo_root.join("deploy/backup.sh"), work.join("deploy/backup.sh")).unwrap();
    std::fs::copy(repo_root.join("deploy/wicket/build.sh"), work.join("deploy/wicket/build.sh")).unwrap();
    std::fs::write(work.join("deploy/release-signing.pub"), &pem).unwrap();
    const BODY: &str = "jobs:\n  build:\n    steps:\n      - run: |\n          mkdir -p dist\n          printf '#!/bin/sh\\necho mf build\\n' > dist/mf\n          chmod 755 dist/mf\n          (cd dist && sha256sum mf > mf.sha256)\n    publish:\n      package: mf-main\n      version: ${MF_SHA}\n      files: [dist/mf, dist/mf.sha256]\n";
    const SIGN: &str = "jobs:\n  build:\n    steps:\n      - run: |\n          mkdir -p dist\n          printf '#!/bin/sh\\necho mf build\\n' > dist/mf\n          chmod 755 dist/mf\n          (cd dist && sha256sum mf > mf.sha256)\n    publish:\n      package: mf-main\n      version: ${MF_SHA}\n      files: [dist/mf, dist/mf.sha256]\n      sign: [dist/mf]\n";
    let wait_pkg = |version: &str, signed: bool| {
        wait_for(Duration::from_secs(180), Duration::from_millis(100), || {
            let ready = api_get(&s, &owner, &format!("/api/repos/microforge/packages/mf-main/{version}")).is_some_and(|v| {
                let files: Vec<&str> = v["files"].as_array().unwrap().iter().filter_map(|f| f["name"].as_str()).collect();
                v["unfinished"] != true && files.contains(&"mf.sha256") && files.contains(&"mf.sig") == signed
            });
            if ready { Ok(()) } else { Err(format!("mf-main {version} never published (signed={signed})")) }
        });
    };
    let merge_wf = |branch: &str, wf: &str, first: bool| -> String {
        if first {
            ok(&git(&work, &["checkout", "-q", "-b", branch]));
        } else {
            ok(&git(&work, &["fetch", "-q", "origin"]));
            ok(&git(&work, &["checkout", "-q", "-B", branch, "origin/main"]));
        }
        std::fs::write(work.join(".mf/workflows/build.yml"), wf).unwrap();
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", branch]));
        ok(&git(&work, &["push", "-q", "origin", branch]));
        let head = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
        ok(&mf(&s, &owner, &["-R", "microforge", "ci", "wait", branch, "--timeout", "180"]));
        ok(&mf(&s, &owner, &["-R", "microforge", "merge", branch]));
        head
    };
    let build_sh = |sha: &str| Command::new("sh").arg(work.join("deploy/wicket/build.sh")).arg(sha).env("MF_URL", &s.url).env("MF_TOKEN", &owner).env("PATH", "/usr/bin:/bin").output().unwrap();
    // 1. Old workflow (no sign): unsigned package deploys as before.
    let sha1 = merge_wf("agent/mf-old", BODY, true);
    wait_pkg(&sha1, false);
    let said = ok(&build_sh(&sha1));
    assert!(said.contains("fetched program/mf"), "{said}");
    assert_eq!(std::fs::read(work.join("deploy/wicket/program/mf")).unwrap(), b"#!/bin/sh\necho mf build\n");
    // 2. Commit declares sign, but main before the merge was unsigned: its package is unsigned
    //    and build.sh uses that pre-merge workflow, so mf-smm's own merge still deploys.
    let sha2 = merge_wf("agent/mf-new", SIGN, false);
    wait_pkg(&sha2, false);
    let said = ok(&build_sh(&sha2));
    assert!(said.contains("fetched program/mf"), "{said}");
    assert_eq!(std::fs::read(work.join("deploy/wicket/program/mf")).unwrap(), b"#!/bin/sh\necho mf build\n");
    // 3. Now main's workflow signs: the next merge publishes a signed package build.sh accepts.
    let sha3 = merge_wf("agent/mf-live", &format!("# live\n{SIGN}"), false);
    wait_pkg(&sha3, true);
    let said = ok(&build_sh(&sha3));
    assert!(said.contains("fetched program/mf"), "{said}");
    assert_eq!(std::fs::read(work.join("deploy/wicket/program/mf")).unwrap(), b"#!/bin/sh\necho mf build\n");
    // 4. Once the pre-merge workflow declares sign, a package whose mf.sig doesn't verify is
    //    refused instead of deployed.
    let sig_path = root.join("packages/microforge/mf-main").join(&sha3).join("mf.sig");
    let sig_len = std::fs::metadata(&sig_path).unwrap().len() as usize;
    std::fs::write(&sig_path, vec![b'x'; sig_len]).unwrap();
    refused_says(&build_sh(&sha3), "not signed by the pinned release key");
}

#[test]
fn a_rerun_of_main_deploys_against_the_signed_package_an_earlier_run_published() {
    use base64::Engine;
    // mf-smm review round 2: main run 1 publishes a signed mf-main and its deploy fails (e.g. the
    // room probe); rerun the same sha with `mf ci run main`, keeping the passed build job. The
    // dependent deploy must run again against the already-published package, not be skipped
    // waiting for a release that cannot happen because the publisher is kept from the earlier run.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    let key = root.join("release.pem");
    ok(&Command::new(MF).args(["release", "keygen", "--out"]).arg(&key).output().unwrap());
    let pubkey = ok(&Command::new(MF).args(["release", "pubkey", "--key"]).arg(&key).output().unwrap());
    let mut conf = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    conf.push_str(&format!("\n[release]\nkey_file = \"{}\"\nenvironment = \"mf-ci\"\n", key.display()));
    std::fs::write(root.join("mf.toml"), conf).unwrap();
    let _raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(pubkey.lines().find_map(|l| l.strip_prefix("public key ")).unwrap_or("").trim()).unwrap();
    ok(&mf(&s, &owner, &["repo", "create", "microforge"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/microforge.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    std::fs::create_dir_all(work.join(".mf/workflows")).unwrap();
    std::fs::write(work.join(".mf/workflows/ci.yml"), "jobs:\n  quick:\n    steps:\n      - run: 'true'\n").unwrap();
    let fail = tmp.path().join("fail-deploy");
    let fetched = tmp.path().join("fetched-mf");
    std::fs::write(&fail, "1").unwrap();
    let wf = format!(
        "on:\n  push:\n    branches: [main]\njobs:\n  build:\n    steps:\n      - run: |\n          mkdir -p dist\n          printf '#!/bin/sh\\necho published mf\\n' > dist/mf\n    publish:\n      package: mf-main\n      version: ${{MF_SHA}}\n      files: [dist/mf]\n      sign: [dist/mf]\n  deploy:\n    needs: build\n    steps:\n      - run: |\n          if [ -f \"{}\" ]; then echo first deploy fails; exit 1; fi\n          /usr/bin/curl -fsS {}/api/cli/mf -o \"{}\"\n",
        fail.display(),
        s.url,
        fetched.display()
    );
    std::fs::write(work.join(".mf/workflows/build.yml"), wf).unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-rerun-deploy"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "signed build and deploy"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-rerun-deploy"]));
    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    ok(&mf(&s, &owner, &["-R", "microforge", "ci", "wait", "agent/mf-rerun-deploy", "--timeout", "180"]));
    ok(&mf(&s, &owner, &["-R", "microforge", "merge", "agent/mf-rerun-deploy"]));
    let note = |sha: &str| json(&mf(&s, &owner, &["-R", "microforge", "commit", sha, "--json"]));
    let job = |n: &serde_json::Value, id: &str| -> Option<serde_json::Value> {
        n["ci"]["jobs"].as_array().and_then(|js| js.iter().find(|j| j["job"] == id).cloned())
    };
    let first = {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let n = note(&sha);
            if n["ci"]["status"] == "fail"
                && job(&n, "build/build").is_some_and(|j| j["status"] == "pass")
                && job(&n, "build/deploy").is_some_and(|j| j["status"] == "fail")
            {
                break n;
            }
            assert!(Instant::now() < deadline, "main run 1 never failed at deploy: {n}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let first_run = first["ci"]["run"].as_u64().unwrap();
    assert!(!fetched.exists(), "the failing deploy stopped before fetching");
    let pkg = mf(&s, &owner, &["-R", "microforge", "package", "show", "mf-main", &sha, "--json"]);
    assert!(pkg.status.success() && String::from_utf8_lossy(&pkg.stdout).contains("mf.sig"), "the signed package was published: {}", String::from_utf8_lossy(&pkg.stdout) + String::from_utf8_lossy(&pkg.stderr));
    std::fs::remove_file(&fail).unwrap();
    ok(&mf(&s, &owner, &["-R", "microforge", "ci", "run", "main"]));
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let n = note(&sha);
        let run = n["ci"]["run"].as_u64();
        if run.is_some_and(|r| r > first_run) {
            if n["ci"]["status"] == "fail" {
                panic!("the rerun failed: {n}");
            }
            if n["ci"]["status"] == "pass" {
                let deploy = job(&n, "build/deploy").unwrap_or(serde_json::Value::Null);
                assert_eq!(deploy["status"], "pass", "the kept build's deploy reran and passed: {n}");
                assert_eq!(std::fs::read(&fetched).unwrap_or_default(), b"#!/bin/sh\necho published mf\n", "deploy fetched the signed published package");
                break;
            }
        }
        assert!(Instant::now() < deadline, "the main rerun never ran its deploy against the published package: {n}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_merge_queue_workflow_runs_on_the_candidate_and_not_on_a_branch_push() {
    // Alex, 2026-12-06: wicket's full tests ran about 7 times per change. With `on: merge_queue` they
    // run once, on the candidate that lands; a branch push runs only its quick checks.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let tok = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &tok, &["repo", "create", "mq"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/mq.git", s.url.replace("http://", &format!("http://agent:{tok}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &tok, &[&["-R", "mq"], args].concat());
    std::fs::create_dir_all(work.join(".mf/workflows")).unwrap();
    std::fs::write(work.join(".mf/workflows/ci.yml"), "jobs:\n  checks:\n    steps:\n      - run: 'true'\n").unwrap();
    std::fs::write(work.join(".mf/workflows/tests.yml"), "on:\n  push:\n    branches: [main]\n  merge_queue: {}\njobs:\n  full:\n    steps:\n      - run: 'true'\n").unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-50-base"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "base"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-50-base"]));
    let _ = a(&["ci", "wait", "agent/mf-50-base", "--timeout", "60"]);
    ok(&a(&["merge", "agent/mf-50-base"]));
    // A branch one commit on main: its push runs only ci/checks.
    std::fs::write(work.join("f"), "x").unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-51-change"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "change"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-51-change"]));
    let ci = json(&a(&["ci", "wait", "agent/mf-51-change", "--timeout", "60", "--json"]));
    assert_eq!(ci["ci"]["status"], "pass", "{ci}");
    let jobs: Vec<&str> = ci["ci"]["jobs"].as_array().unwrap().iter().map(|j| j["job"].as_str().unwrap()).collect();
    assert_eq!(jobs, ["ci/checks"], "a branch push doesn't run the queue's tests: {ci}");
    // Queued, its candidate runs the full tests too, though the branch is already one commit on main.
    ok(&a(&["merge", "--queue", "--force", "agent/mf-51-change"]));
    let bare = root.join("repos/mq.git");
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let main = ok(&Command::new("git").arg("--git-dir").arg(&bare).args(["log", "-1", "--format=%s", "main"]).output().unwrap());
        if main.trim() == "change" {
            break;
        }
        assert!(Instant::now() < deadline, "never merged: {}", ok(&a(&["queue"])));
        std::thread::sleep(Duration::from_millis(200));
    }
    let landed = ok(&Command::new("git").arg("--git-dir").arg(&bare).args(["rev-parse", "main"]).output().unwrap());
    let n = json(&a(&["commit", landed.trim(), "--json"]));
    let jobs: Vec<String> = n["ci"]["jobs"].as_array().unwrap().iter().map(|j| j["job"].as_str().unwrap().to_string()).collect();
    assert!(jobs.contains(&"tests/full".to_string()), "the landed commit's run had the full tests: {n}");
    // The queue page links a row to its candidate's run: the CI API answers for one commit.
    let out = Command::new("curl").args(["-s", "-H", &format!("Authorization: Bearer {tok}")]).arg(format!("{}/api/repos/mq/ci?ref=agent/mf-51-change&sha={}", s.url, landed.trim())).output().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["sha"] == landed.trim() && v["ci"]["jobs"].as_array().unwrap().iter().any(|j| j["job"] == "tests/full"), "{v}");
}

#[test]
fn ci_off_runs_nothing_and_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"off\"\n", false);
    ok(&mf(&s, &owner, &["repo", "create", "off"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/off.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let marker = tmp.path().join("ran");
    write_ci(&work, &format!("touch {}", marker.display()));
    ok(&git(&work, &["checkout", "-q", "-b", "off"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "off"]));
    ok(&git(&work, &["push", "-q", "origin", "off"]));
    let w = mf(&s, &owner, &["-R", "off", "ci", "wait", "off", "--timeout", "60", "--json"]);
    let ci = json(&w);
    assert_eq!(ci["ci"]["status"], "error", "{ci}");
    assert!(ci["ci"]["summary"].as_str().unwrap_or("").contains("CI is off"), "{ci}");
    assert!(!marker.exists(), "no job ran");
}

#[test]
fn ci_has_no_network() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    if !s.sandboxed {
        return;
    }
    ok(&mf(&s, &owner, &["repo", "create", "net"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/net.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    // Reaching the forge itself from inside a job must fail.
    write_ci(&work, &format!("if (exec 3<>/dev/tcp/127.0.0.1/{}) 2>/dev/null; then exit 1; fi", s.url.rsplit(':').next().unwrap()));
    // Steps run in bash, so /dev/tcp is available to try.
    ok(&git(&work, &["checkout", "-q", "-b", "probe"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "probe"]));
    ok(&git(&work, &["push", "-q", "origin", "probe"]));
    let w = mf(&s, &owner, &["-R", "net", "ci", "wait", "probe", "--timeout", "60", "--json"]);
    assert_eq!(json(&w)["ci"]["status"], "pass", "job could reach the network");
}

/// The same gate with each job in a one-job wicket box (mf-7b2.3). Needs wicket, an agent image
/// for its build, and this user a wicket operator, so it runs only with MF_TEST_WICKET=1.
#[test]
fn ci_in_wicket_boxes() {
    if std::env::var_os("MF_TEST_WICKET").is_none() {
        eprintln!("SKIP: set MF_TEST_WICKET=1 to run CI jobs in wicket boxes");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "timeout_s = 300\nsandbox = \"wicket\"\nmemory = \"512m\"\n", true);
    ok(&mf(&s, &owner, &["repo", "create", "boxed"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/boxed.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    // The job sees its checkout and env, and neither the forge nor its data root.
    let port = s.url.rsplit(':').next().unwrap().to_string();
    std::fs::write(work.join("README"), "hello\n").unwrap();
    let users = root.join("mf.db");
    write_ci(
        &work,
        &format!(
            "test -f README\ntest \"$MF_JOB\" = ci/ci\ntest -n \"$MF_SHA\"\ntest ! -e {}\n\
             if (exec 3<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null; then echo reached-the-forge; exit 1; fi\necho boxed-ok",
            users.display()
        ),
    );
    ok(&git(&work, &["checkout", "-q", "-b", "boxed"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "boxed"]));
    ok(&git(&work, &["push", "-q", "origin", "boxed"]));
    let w = mf(&s, &owner, &["-R", "boxed", "ci", "wait", "boxed", "--timeout", "600", "--json"]);
    let ci = json(&w);
    let run = ci["ci"]["run"].as_u64().unwrap().to_string();
    let log = ok(&mf(&s, &owner, &["-R", "boxed", "ci", "log", &run]));
    assert_eq!(ci["ci"]["status"], "pass", "{ci}\n{log}");
    assert!(log.contains("boxed-ok"), "the job's own output comes back: {log}");
    // A job that fails, fails.
    write_ci(&work, "echo failing; exit 7");
    ok(&git(&work, &["commit", "-qam", "fail"]));
    ok(&git(&work, &["push", "-q", "origin", "boxed"]));
    let w = mf(&s, &owner, &["-R", "boxed", "ci", "wait", "boxed", "--timeout", "600", "--json"]);
    assert_eq!(json(&w)["ci"]["status"], "fail");
}

#[test]
fn git_credential_helper_keeps_tokens_out_of_urls() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "cred"]));
    let token_file = tmp.path().join("agent-token");
    std::fs::write(&token_file, format!("{agent}\n")).unwrap();
    let helper = format!("{MF} git-credential --token-file {}", token_file.display());
    let clone = |dest: &str, helper: &str| {
        Command::new("git")
            .args(["-c", &format!("credential.helper={helper}"), "clone", "-q", &format!("{}/git/cred.git", s.url), dest])
            .current_dir(tmp.path())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("MF_TOKEN")
            .output()
            .unwrap()
    };
    ok(&clone("a", &helper));
    let cfg = std::fs::read_to_string(tmp.path().join("a/.git/config")).unwrap();
    assert!(!cfg.contains(&agent), "token leaked into .git/config");
    std::fs::write(&token_file, "mf_wrong\n").unwrap();
    refused(&clone("b", &helper), "clone with a bad token");
}

#[test]
fn backup_and_restore_keep_the_gate_state() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "keep"]));
    ok(&mf(&s, &owner, &["repo", "create", "empty"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/keep.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "echo ok");
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-2-keep"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "keep me"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-2-keep"]));
    ok(&mf(&s, &agent, &["-R", "keep", "ci", "wait", "agent/mf-2-keep", "--timeout", "60"]));
    ok(&mf(&s, &owner, &["-R", "keep", "approve", "agent/mf-2-keep"]));
    let before = json(&mf(&s, &owner, &["-R", "keep", "status", "agent/mf-2-keep", "--json"]));
    let kept_sha = before["sha"].as_str().unwrap().to_string();
    let kept_archive = format!("refs/mf/archived/agent/mf-2-keep/{}", &kept_sha[..12]);
    ok(&Command::new("git").args(["--git-dir"]).arg(root.join("repos/keep.git")).args(["update-ref", &kept_archive, &kept_sha]).output().unwrap());
    let build = tmp.path().join("build.tar.gz");
    std::fs::write(&build, "a build").unwrap();
    ok(&mf(&s, &owner, &["-R", "keep", "package", "upload", "builds", "v1", build.to_str().unwrap()]));
    std::fs::create_dir_all(root.join("beads")).unwrap();
    std::fs::write(root.join("beads/keep.sql.gz"), "a Beads dump").unwrap();
    drop(s);

    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy");
    let backups = tmp.path().join("backups");
    // Run from a directory that is not a git repo, as systemd does.
    // The off-box copy is a local directory here (rsync needs no ssh for that).
    let dest = tmp.path().join("offbox");
    std::fs::create_dir_all(&dest).unwrap();
    // The off-box copy needs rsync, which a CI job's box (the CI image) lacks: there, packages
    // are restored from the data root itself.
    let rsync = Command::new("rsync").arg("--version").output().is_ok_and(|o| o.status.success());
    let mut backup = Command::new("sh");
    backup.arg(scripts.join("backup.sh")).current_dir(tmp.path()).env("MF_ROOT", &root).env("MF", MF).env("MF_BACKUP_DIR", &backups);
    if rsync {
        backup.env("MF_BACKUP_DEST", &dest);
    } else {
        eprintln!("SKIP: no rsync here; the off-box copy isn't checked");
        std::fs::create_dir_all(dest.join("packages")).unwrap();
        let cp = Command::new("cp").arg("-r").arg(root.join("packages/.")).arg(dest.join("packages")).status().unwrap();
        assert!(cp.success());
    }
    ok(&backup.output().unwrap());
    let tarball = std::fs::read_dir(&backups).unwrap().next().unwrap().unwrap().path();
    if rsync {
        assert!(dest.join(tarball.file_name().unwrap()).is_file());
    }
    assert_eq!(std::fs::read_to_string(dest.join("packages/keep/builds/v1/build.tar.gz")).unwrap(), "a build");

    let restored = tmp.path().join("restored");
    ok(&Command::new("sh").arg(scripts.join("restore.sh")).arg("--unverified").arg(&tarball).arg(&restored).arg(dest.join("packages")).env("MF_BIN", MF).output().unwrap());
    refused(&Command::new("sh").arg(scripts.join("restore.sh")).arg(&tarball).arg(&restored).env("MF_BIN", MF).output().unwrap(), "restoring over a non-empty root");
    assert_eq!(std::fs::read_to_string(restored.join("mf.toml")).unwrap(), std::fs::read_to_string(root.join("mf.toml")).unwrap());
    assert_eq!(std::fs::read_to_string(restored.join("beads/keep.sql.gz")).unwrap(), "a Beads dump", "the Beads dumps go with the backup");

    // Same tokens, same repos, same CI and review notes, same gate.
    let s2 = start(&restored);
    let repos = ok(&mf(&s2, &agent, &["repo", "list"]));
    assert!(repos.contains("keep") && repos.contains("empty"), "{repos}");
    let after = json(&mf(&s2, &owner, &["-R", "keep", "status", "agent/mf-2-keep", "--json"]));
    assert_eq!(after["sha"], before["sha"]);
    assert_eq!(after["ci"], before["ci"]);
    assert_eq!(after["reviews"], before["reviews"]);
    assert_eq!(after["mergeable"], true);
    let head = Command::new("git").arg("--git-dir").arg(restored.join("repos/keep.git")).args(["symbolic-ref", "HEAD"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), "refs/heads/main");
    let restored_archive = Command::new("git").arg("--git-dir").arg(restored.join("repos/keep.git")).args(["rev-parse", "--verify", &kept_archive]).output().unwrap();
    assert!(restored_archive.status.success(), "an archived ref is backed up and restored: {}", String::from_utf8_lossy(&restored_archive.stderr));
    assert_eq!(String::from_utf8_lossy(&restored_archive.stdout).trim(), kept_sha);
    assert!(Command::new("git").arg("--git-dir").arg(restored.join("repos/keep.git")).args(["cat-file", "-e", &format!("{kept_sha}^{{commit}}")]).status().unwrap().success());
    let remote2 = format!("{}/git/keep.git", s2.url.replace("http://", &format!("http://agent:{agent}@")));
    refused(&git(&work, &["push", "-q", &remote2, "HEAD:main"]), "agent push to main after restore");
    ok(&mf(&s2, &owner, &["-R", "keep", "merge", "agent/mf-2-keep"]));
    let got = tmp.path().join("got");
    ok(&mf(&s2, &agent, &["-R", "keep", "package", "download", "builds", "v1", "build.tar.gz", "-o", got.to_str().unwrap()]));
    assert_eq!(std::fs::read_to_string(&got).unwrap(), "a build");
}

#[test]
fn beads_dumps_upload_to_their_repo_and_land_in_the_data_root() {
    // mf-8i1.1: the Beads box PUTs each nightly gzip-compressed dolt dump to
    // /api/repos/<repo>/beads-dump; mf stores it at beads/<repo>.sql.gz in its data root for the
    // next signed backup, refusing a non-gzip body or an oversized one without replacing the
    // last good dump. Only a token that may write the repo (not a reader) may upload.
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write as _;
    let gz = |sql: &[u8]| {
        let mut e = GzEncoder::new(Vec::new(), Compression::default());
        e.write_all(sql).unwrap();
        e.finish().unwrap()
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "beads"]));
    ok(&mf(&s, &owner, &["repo", "create", "other"]));
    let put = |repo: &str, tok: Option<&str>, body: &[u8]| -> (u16, serde_json::Value) {
        let mut r = ureq::request("PUT", &format!("{}/api/repos/{repo}/beads-dump", s.url));
        if let Some(t) = tok {
            r = r.set("Authorization", &format!("Bearer {t}"));
        }
        match r.set("Content-Type", "application/gzip").send_bytes(body) {
            Ok(r) => (r.status(), r.into_json().unwrap_or(serde_json::Value::Null)),
            Err(ureq::Error::Status(code, r)) => (code, serde_json::from_str(&r.into_string().unwrap_or_default()).unwrap_or(serde_json::Value::Null)),
            Err(e) => panic!("PUT /api/repos/{repo}/beads-dump: {e}"),
        }
    };
    let first = gz(b"CREATE DATABASE beads; USE beads; CREATE TABLE issues (id int);\n");
    let (status, info) = put("beads", Some(&agent), &first);
    assert_eq!(status, 200, "agent upload: {info}");
    assert_eq!(info["repo"], "beads");
    assert_eq!(info["path"], "beads/beads.sql.gz");
    assert_eq!(info["bytes"], first.len() as u64);
    assert!(info["sql_bytes"].as_u64().unwrap() > 0);
    assert_eq!(std::fs::read(root.join("beads/beads.sql.gz")).unwrap(), first);
    let audit = json(&mf(&s, &owner, &["-R", "beads", "audit", "show", "--json"]));
    let upload = audit["lines"].as_array().unwrap().iter().find(|l| l["event"] == "beads_dump_upload").expect("accepted upload audited");
    assert_eq!((upload["repo"].as_str(), upload["actor"].as_str(), upload["role"].as_str()), (Some("beads"), Some("alex"), Some("agent")));
    assert_eq!((upload["bytes"].as_u64(), upload["sql_bytes"].as_u64(), upload["sha256"].as_str()), (Some(first.len() as u64), info["sql_bytes"].as_u64(), info["sha256"].as_str()));

    // A non-gzip body is refused and leaves the last good dump in place; the refusal is audited too.
    let (status, body) = put("beads", Some(&agent), b"not gzip");
    assert_eq!(status, 400, "{body}");
    assert_eq!(std::fs::read(root.join("beads/beads.sql.gz")).unwrap(), first);
    let audit = json(&mf(&s, &owner, &["-R", "beads", "audit", "show", "--json"]));
    let rejected = audit["lines"].as_array().unwrap().iter().find(|l| l["event"] == "beads_dump_rejected").expect("rejected upload audited");
    assert_eq!((rejected["repo"].as_str(), rejected["actor"].as_str(), rejected["bytes"].as_u64()), (Some("beads"), Some("alex"), Some(8)));
    assert!(rejected["error"].as_str().unwrap_or("").contains("gzip"), "{rejected}");

    // A small gzip that expands past the decompressed cap is refused as a bomb, keeps the last
    // good dump, and is audited as a rejection (mf-8i1.1 review).
    let bomb = gz(&vec![b'0'; 1 << 20]);
    let (status, body) = put("beads", Some(&agent), &bomb);
    assert_eq!(status, 400, "{body}");
    assert!(body["error"].as_str().unwrap_or("").contains("expands"), "{body}");
    assert_eq!(std::fs::read(root.join("beads/beads.sql.gz")).unwrap(), first);
    let audit = json(&mf(&s, &owner, &["-R", "beads", "audit", "show", "--json"]));
    assert_eq!(audit["lines"].as_array().unwrap().iter().filter(|l| l["event"] == "beads_dump_rejected").count(), 2, "{audit}");
    // A token limited to another repo reaches nothing here; a reader reaches nothing here.
    let scoped = {
        let out = Command::new(MF)
            .args(["token", "add", "--user", "alex", "--role", "agent", "--repos", "other", "--expires", "2h", "--root"])
            .arg(&root)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    assert_eq!(put("beads", Some(&scoped), &first).0, 403);
    let reader = {
        let out = Command::new(MF)
            .args(["token", "add", "--user", "alex", "--role", "agent", "--read-only", "--root"])
            .arg(&root)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    assert_eq!(put("beads", Some(&reader), &first).0, 403);
    assert_eq!(put("beads", None, &first).0, 401);
    // Another valid upload replaces it atomically and reports the new sizes.
    let second = gz(b"CREATE DATABASE beads; USE beads; CREATE TABLE issues (id int); INSERT INTO issues VALUES (1);\n");
    let (status, info) = put("beads", Some(&owner), &second);
    assert_eq!(status, 200, "{info}");
    assert_eq!(info["bytes"], second.len() as u64);
    assert_eq!(std::fs::read(root.join("beads/beads.sql.gz")).unwrap(), second);
    assert!(!std::fs::read_dir(root.join("beads")).unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains("tmp")));
}

#[test]
fn review_threads_from_the_cli() {
    // mf-t50.3: a point on lines of a file, answered and settled from the command line. The rules
    // are unit-tested in review.rs; this is the CLI and the HTTP route.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "dev1", "agent");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "th"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/th.git", s.url.replace("http://", &format!("http://dev1:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    std::fs::write(work.join("lib.txt"), "one\ntwo\nthree\n").unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-4-th"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "lib"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-4-th"]));
    let b = "agent/mf-4-th";
    let o = |args: &[&str]| mf(&s, &owner, &[&["-R", "th"], args].concat());
    let a = |args: &[&str]| mf(&s, &agent, &[&["-R", "th"], args].concat());
    ok(&o(&["review", "comment", b, "lib.txt:2-3", "-m", "1. say 2 and 3"]));
    let v = json(&a(&["review", "threads", b, "--open", "--json"]));
    assert_eq!((v["threads"][0]["id"].as_str(), v["threads"][0]["anchor"]["snippet"].as_str()), (Some("r1"), Some("two\nthree")), "{v}");
    assert!(ok(&a(&["review", "show", b])).contains("1 thread(s) to act on"), "review show points at the threads");
    ok(&a(&["review", "reply", b, "r1", "-m", "Done."]));
    ok(&a(&["review", "addressed", b, "r1"]));
    refused(&a(&["review", "resolve", b, "r1"]), "only its opener or an owner resolves it");
    ok(&o(&["review", "resolve", b, "r1"]));
    let text = ok(&a(&["review", "threads", b]));
    assert!(text.contains("r1 resolved on lib.txt:2-3") && text.contains("reply dev1: Done."), "{text}");
    assert!(json(&a(&["review", "threads", b, "--open", "--json"]))["threads"].as_array().unwrap().is_empty());
    // A thread on the whole file, with no line to point at (mf-1l2.4): `path`, no `:line`.
    ok(&o(&["review", "comment", b, "lib.txt", "-m", "The file as a whole."]));
    let v = json(&a(&["review", "threads", b, "--open", "--json"]));
    assert_eq!((v["threads"][0]["id"].as_str(), v["threads"][0]["anchor"]["path"].as_str(), v["threads"][0]["anchor"]["lines"].is_null()), (Some("r2"), Some("lib.txt"), true), "{v}");
    assert!(ok(&a(&["review", "threads", b])).contains("r2 open on lib.txt at"), "{}", ok(&a(&["review", "threads", b])));
}

#[test]
fn a_review_round_with_requested_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "rev"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/rev.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "echo ok");
    std::fs::write(work.join("lib.txt"), "v1\n").unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-3-rev"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "v1"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-3-rev"]));
    let b = "agent/mf-3-rev";
    ok(&mf(&s, &agent, &["-R", "rev", "ci", "wait", b, "--timeout", "60"]));
    assert!(json(&mf(&s, &agent, &["-R", "rev", "review", "show", b, "--json"]))["review"].is_null());

    // Any token reviews (mf-8n4); changes need comments.
    refused(&mf(&s, &owner, &["-R", "rev", "review", "changes", b, "-m", "  "]), "changes without comments");

    // Approve, then change your mind: the latest verdict counts.
    ok(&mf(&s, &owner, &["-R", "rev", "approve", b]));
    let comments = "1. lib.txt:1 — say v2\n2. add a changelog line";
    ok(&mf(&s, &owner, &["-R", "rev", "review", "changes", b, "-m", comments]));
    let st = json(&mf(&s, &owner, &["-R", "rev", "status", b, "--json"]));
    assert_eq!(st["approved"], false);
    assert_eq!(st["verdict"], "changes");
    // A review is a note for the author, not a lock: the gate is CI.
    assert_eq!(st["mergeable"], true, "{st}");

    // The agent reads the comments, pushes a fix, and can still read them.
    let shown = json(&mf(&s, &agent, &["-R", "rev", "review", "show", b, "--json"]));
    assert_eq!(shown["review"]["comments"], comments);
    assert_eq!(shown["for_head"], true);
    std::fs::write(work.join("lib.txt"), "v2\n").unwrap();
    ok(&git(&work, &["commit", "-q", "-am", "v2"]));
    ok(&git(&work, &["push", "-q", "origin", b]));
    let shown = json(&mf(&s, &agent, &["-R", "rev", "review", "show", b, "--json"]));
    assert_eq!(shown["for_head"], false);
    assert_eq!(shown["commits_since"], 1);
    assert_eq!(shown["review"]["verdict"], "changes");
    assert!(ok(&mf(&s, &agent, &["-R", "rev", "review", "show", b])).contains("say v2"));

    // The fix is green; a review on it is recorded, and the merge lands.
    ok(&mf(&s, &agent, &["-R", "rev", "ci", "wait", b, "--timeout", "60"]));
    ok(&mf(&s, &owner, &["-R", "rev", "review", "approve", b, "-m", "thanks"]));
    let merged = json(&mf(&s, &owner, &["-R", "rev", "merge", b, "--json"]));
    assert_eq!((merged["issue"].as_str(), merged.get("next")), (Some("mf-3"), None), "no close hint (mf-tj0.7): the merge goes on the issue, closing is the coordinator's");
    // After the merge, the branch still shows its final review.
    let shown = json(&mf(&s, &agent, &["-R", "rev", "review", "show", b, "--json"]));
    assert_eq!(shown["review"]["verdict"], "approve");
    assert_eq!(shown["review"]["comments"], "thanks");
}

#[test]
fn review_requests_work_whatever_the_ci() {
    // mf-a2w: a request is recorded whatever the head's CI (the reviewer decides whether it is
    // worth a look), and asking again with no verdict since is the same request.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "req"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/req.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let b = "agent/mf-4-req";
    write_ci(&work, "exit 1");
    ok(&git(&work, &["checkout", "-q", "-b", b]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "red"]));
    ok(&git(&work, &["push", "-q", "origin", b]));
    refused(&mf(&s, &agent, &["-R", "req", "ci", "wait", b, "--timeout", "60"]), "red CI");
    ok(&mf(&s, &agent, &["-R", "req", "review", "request", b]));
    assert!(ok(&mf(&s, &agent, &["-R", "req", "review", "request", b])).contains("already"));
    let st = json(&mf(&s, &owner, &["-R", "req", "status", b, "--json"]));
    assert_eq!(st["issue"], "mf-4");
    assert_eq!(st["requested"], true);
    assert_eq!(st["approved"], false, "a request is not an approval");

    // The commit now holds the agent's request and then the owner's changes:
    // review show returns the owner's verdict, never the request.
    ok(&mf(&s, &owner, &["-R", "req", "review", "changes", b, "-m", "1. explain why"]));
    let shown = json(&mf(&s, &agent, &["-R", "req", "review", "show", b, "--json"]));
    assert_eq!(shown["review"]["verdict"], "changes");
    assert_eq!(shown["review"]["comments"], "1. explain why");
}

#[test]
fn review_request_entries_carry_the_note_the_predecessor_verdict_and_the_stack() {
    // mf-nqs: through the CLI, a request's -m/-F note and --replaces reach the queue, where the
    // reviewer reads the note (first line in the by-state view), the last verdict on the branch
    // this one replaces, what the author added since, and the branch it is stacked on.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "nq"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/nq.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &agent, &[&["-R", "nq"], args].concat());
    let o = |args: &[&str]| mf(&s, &owner, &[&["-R", "nq"], args].concat());

    // Main first, through the gate: the stack is above it.
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-0-root"]));
    write_ci(&work, "echo ok");
    std::fs::write(work.join("root"), "root\n").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "root"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-0-root"]));
    ok(&o(&["ci", "wait", "agent/mf-0-root", "--timeout", "60"]));
    ok(&o(&["merge", "agent/mf-0-root"]));
    ok(&git(&work, &["fetch", "-q", "origin"]));

    // A stack: one branch, and a second built on its head.
    ok(&git(&work, &["checkout", "-q", "-B", "agent/mf-1-base", "origin/main"]));
    std::fs::write(work.join("base"), "base\n").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "base"]));
    let base_sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-2-next", "agent/mf-1-base"]));
    std::fs::write(work.join("next"), "next\n").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "next"]));
    let next_sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-1-base", "agent/mf-2-next"]));
    // The base's request with -m; the owner asks for changes on it.
    ok(&o(&["review", "request", "agent/mf-1-base", "-m", "tested: cargo test --bin mf"]));
    ok(&o(&["review", "changes", "agent/mf-1-base", "-m", "1. say why"]));
    // The next branch's request: the note from a file, and the predecessor it continues.
    let note = tmp.path().join("note.txt");
    std::fs::write(&note, "tested: the unit suite\nnot run: the network\nfail-without-fix: the new test times out").unwrap();
    ok(&a(&["review", "request", "agent/mf-2-next", "-F", note.to_str().unwrap(), "--replaces", "agent/mf-1-base"]));

    let q = json(&a(&["queue", "--json"]));
    let next = q.as_array().unwrap().iter().find(|i| i["ref"] == "refs/heads/agent/mf-2-next").unwrap();
    assert_eq!(next["note"], "tested: the unit suite\nnot run: the network\nfail-without-fix: the new test times out", "the whole note: {next}");
    assert_eq!((next["last_verdict"]["sha"].as_str(), next["last_verdict"]["kind"].as_str()), (Some(base_sha.as_str()), Some("changes")), "the predecessor's last verdict: {next}");
    assert_eq!(next["since"], serde_json::json!({ "commits": 1, "merges": 0 }), "this branch's own commit since it: {next}");
    assert_eq!((next["stacked_on"].as_str(), next["sha"].as_str(), next["pushed_since_request"].as_bool()), (Some("agent/mf-1-base"), Some(next_sha.as_str()), Some(false)), "{next}");
    let human = ok(&a(&["queue", "--by-state"]));
    assert!(human.contains("note: tested: the unit suite") && !human.contains("not run: the network"), "the note's first line only: {human}");
    assert!(human.contains(&format!("since changes on {}: 1 commit", &base_sha[..12])), "{human}");

    // A push since the request: the entry says so, still for the reviewer.
    std::fs::write(work.join("more"), "more\n").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "more"]));
    let more_sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-2-next"]));
    let q = json(&a(&["queue", "--json"]));
    let next = q.as_array().unwrap().iter().find(|i| i["ref"] == "refs/heads/agent/mf-2-next").unwrap();
    assert_eq!((next["sha"].as_str(), next["pushed_since_request"].as_bool(), next["since"]["commits"].as_u64()), (Some(more_sha.as_str()), Some(true), Some(2)), "{next}");
    let human = ok(&a(&["queue", "--by-state"]));
    assert!(human.contains("pushed since request") && human.contains("note: tested: the unit suite"), "{human}");
}

#[test]
fn a_version_is_its_makers_and_cis_packages_are_cis() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let other = token(&root, "bob", "agent");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "pv"]));
    let f = tmp.path().join("a.tar.gz");
    std::fs::write(&f, b"a").unwrap();
    let g = tmp.path().join("b.tar.gz");
    std::fs::write(&g, b"b").unwrap();
    // alex makes v1; bob can't add to it, alex can.
    ok(&mf(&s, &owner, &["-R", "pv", "package", "upload", "builds", "v1", f.to_str().unwrap()]));
    refused_says(&mf(&s, &other, &["-R", "pv", "package", "upload", "builds", "v1", g.to_str().unwrap()]), "only it adds files");
    ok(&mf(&s, &owner, &["-R", "pv", "package", "upload", "builds", "v1", g.to_str().unwrap()]));
    // A package main's workflow publishes is CI's: no token creates a version in it (mf-gah.2).
    let work = tmp.path().join("work");
    let remote = format!("{}/git/pv.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    std::fs::create_dir_all(work.join(".mf/workflows")).unwrap();
    std::fs::write(work.join(".mf/workflows/build.yml"), "on:\n  push:\n    branches: [main]\njobs:\n  build:\n    runs-on: default\n    steps:\n      - run: mkdir -p dist && echo x > dist/x\n    publish:\n      package: pv-main\n      version: ${MF_SHA}\n      files: [dist/x]\n").unwrap();
    write_ci(&work, "true");
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-60-ci-pkg"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "publish"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-60-ci-pkg"]));
    ok(&mf(&s, &owner, &["-R", "pv", "ci", "wait", "agent/mf-60-ci-pkg", "--timeout", "60"]));
    ok(&mf(&s, &owner, &["-R", "pv", "merge", "agent/mf-60-ci-pkg"]));
    refused_says(&mf(&s, &owner, &["-R", "pv", "package", "upload", "pv-main", &"f".repeat(40), f.to_str().unwrap()]), "published by CI");
    // Other packages are as before.
    ok(&mf(&s, &other, &["-R", "pv", "package", "upload", "bobs", "v1", f.to_str().unwrap()]));
}

#[test]
fn a_read_only_token_fetches_and_reads_and_writes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "wicket"]));
    // Something to read: a branch, and a package version with a file.
    let work = tmp.path().join("work");
    let remote = |t: &str| format!("{}/git/wicket.git", s.url.replace("http://", &format!("http://alex:{t}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote(&owner)]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-1-x"]));
    write_ci(&work, "true");
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "x"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-1-x"]));
    let build = tmp.path().join("build.tar.gz");
    std::fs::write(&build, b"bytes").unwrap();
    ok(&mf(&s, &owner, &["-R", "wicket", "package", "upload", "builds", "v1", build.to_str().unwrap()]));

    let o = mf(&s, &owner, &["token", "add", "--agent", "follower", "--repos", "wicket", "--expires", "2d", "--read-only"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("read-only"), "{}", String::from_utf8_lossy(&o.stderr));
    let ro = ok(&o).trim().to_string();
    assert!(ok(&mf(&s, &owner, &["token", "list"])).contains("follower for alex (agent) wicket, read-only"));
    // It reads: the API's GETs, package files, and a git clone.
    let r = |args: &[&str]| mf(&s, &ro, &[&["-R", "wicket"], args].concat());
    ok(&r(&["queue"]));
    ok(&r(&["ci", "status", "agent/mf-1-x"]));
    ok(&r(&["package", "list"]));
    let got = tmp.path().join("got");
    ok(&r(&["package", "download", "builds", "v1", "build.tar.gz", "-o", got.to_str().unwrap()]));
    assert_eq!(std::fs::read(&got).unwrap(), b"bytes");
    let mine = tmp.path().join("mine");
    ok(&Command::new("git").args(["clone", "-q", &remote(&ro)]).arg(&mine).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    // It writes nothing: no push, merge, CI run, review, publish, delete or mint.
    ok(&git(&mine, &["checkout", "-q", "-b", "agent/mf-2-y"]));
    std::fs::write(mine.join("y"), "y").unwrap();
    ok(&git(&mine, &["add", "-A"]));
    ok(&git(&mine, &["commit", "-q", "-m", "y"]));
    let push = git(&mine, &["push", "-q", "origin", "agent/mf-2-y"]);
    assert!(!push.status.success(), "a read-only token pushed");
    refused_says(&r(&["merge", "agent/mf-1-x"]), "read-only");
    refused_says(&r(&["ci", "run", "agent/mf-1-x"]), "read-only");
    refused_says(&r(&["review", "request", "agent/mf-1-x"]), "read-only");
    refused_says(&r(&["package", "upload", "builds", "v2", build.to_str().unwrap()]), "read-only");
    refused_says(&r(&["token", "add", "--agent", "x", "--expires", "1h", "--read-only"]), "read-only");
    // A writing token may mint a read-only one; a read-only token is never widened (unit tests).
}

/// The client's own check, before any request: over the API a token is an agent's. The API's own
/// limits on minting are unit tests (client.rs, token_api.rs).
#[test]
fn a_token_minted_over_the_api_names_its_agent() {
    let o = Command::new(MF).args(["token", "add", "--expires", "1h"]).env_remove("MF_ROOT").env("MF_URL", "http://127.0.0.1:9").env("MF_TOKEN", "mf_unused").output().unwrap();
    refused_says(&o, "--agent");
}

/// `mf token add` without --root drops no flag: --role other than agent and --new-person are
/// refused before any request, and plain --role agent / --read-only over the API still work.
#[test]
fn token_add_over_the_api_refuses_root_only_flags() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    let add = |args: &[&str]| {
        Command::new(MF)
            .args(["token", "add"])
            .args(args)
            .env("MF_URL", &s.url)
            .env("MF_TOKEN", &owner)
            .env_remove("MF_ROOT")
            .env_remove("MF_REPO")
            .current_dir(outside_any_checkout())
            .output()
            .unwrap()
    };
    let before = json(&mf(&s, &owner, &["--json", "token", "list"]));
    assert_eq!(before.as_array().unwrap().len(), 1, "{before}");
    let r = refused(&add(&["--agent", "foo", "--role", "reader", "--expires", "1h"]), "--role reader");
    assert!(r.contains("--role reader needs --root") && r.contains("--read-only"), "{r}");
    let r = refused(&add(&["--agent", "foo", "--role", "owner", "--expires", "1h"]), "--role owner");
    assert!(r.contains("--role owner needs --root"), "{r}");
    let r = refused(&add(&["--user", "newbie", "--agent", "foo", "--new-person", "--expires", "1h"]), "--new-person");
    assert!(r.contains("--new-person needs --root"), "{r}");
    let after = json(&mf(&s, &owner, &["--json", "token", "list"]));
    assert_eq!(after.as_array().unwrap().len(), 1, "no token minted: {after}");
    // The refusal is the client's own, before any request.
    let o = Command::new(MF)
        .args(["token", "add", "--agent", "foo", "--role", "reader"])
        .env("MF_URL", "http://127.0.0.1:9")
        .env("MF_TOKEN", "mf_unused")
        .env_remove("MF_ROOT")
        .output()
        .unwrap();
    let r = refused(&o, "--role reader");
    assert!(r.contains("--role reader needs --root") && !r.contains("talking to"), "{r}");
    // Plain --role agent works over the API, and --read-only gives a read-only token.
    let plain = ok(&add(&["--agent", "plain", "--role", "agent", "--expires", "1h"])).trim().to_string();
    assert!(plain.starts_with("mf_"));
    let ro = ok(&add(&["--agent", "follower", "--expires", "1h", "--read-only"])).trim().to_string();
    assert!(ro.starts_with("mf_"));
    let rows = json(&mf(&s, &owner, &["--json", "token", "list"]));
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 3, "{rows:?}");
    let row = |agent: &str| rows.iter().find(|t| t["agent"] == agent).unwrap_or_else(|| panic!("no {agent}: {rows:?}"));
    assert_eq!((row("plain")["read_only"].as_bool(), row("follower")["read_only"].as_bool()), (Some(false), Some(true)));
    assert!(ok(&mf(&s, &owner, &["token", "list"])).contains("follower for alex (agent) all repos, read-only"));
}

#[test]
fn serve_caps_requests_at_once_push_size_and_token_minting() {
    use std::io::{Read, Write};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_serving(&root, "sandbox = \"none\"\n", "max_requests = 1\nmax_push_mib = 1\nmax_tokens = 3\nmints_per_hour = 2\n", false);
    ok(&mf(&s, &owner, &["repo", "create", "proj"]));
    let addr = s.url.strip_prefix("http://").unwrap().to_string();
    let auth = format!("Basic {}", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, format!("x:{owner}")));
    // A push over max_push_mib is refused by its declared length, before any of it is read.
    let mut c = std::net::TcpStream::connect(&addr).unwrap();
    write!(c, "POST /git/proj.git/git-receive-pack HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\nContent-Type: application/x-git-receive-pack-request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", 2 << 20).unwrap();
    // The answer comes before any of the body, and the connection isn't kept for more. (Generous:
    // with max_requests = 1 under load it can wait its turn behind another request.)
    c.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut got = String::new();
    let mut buf = [0u8; 4096];
    while !got.contains("max_push_mib") {
        let n = c.read(&mut buf).unwrap();
        assert!(n > 0, "closed early: {got}");
        got.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    assert!(got.starts_with("HTTP/1.1 413"), "{got}");
    drop(c);
    // A slow client holds the one request slot (its body never comes): the next request is
    // turned away at once with 503, /healthz is the health view and says busy too (mf-78k), /livez
    // is the liveness probe and still answers, and once the slow one is gone all is well.
    // It's the slow one that holds the slot only once nothing else was in it: one turned away
    // (with 503 at once) tries again.
    let slow = loop {
        let mut slow = std::net::TcpStream::connect(&addr).unwrap();
        write!(slow, "POST /git/proj.git/git-receive-pack HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\nContent-Type: application/x-git-receive-pack-request\r\nContent-Length: 100000\r\n\r\n").unwrap();
        slow.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        match slow.read(&mut buf) {
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break slow,
            _ => continue,
        }
    };
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        match ureq::get(&format!("{}/api/repos", s.url)).set("Authorization", &format!("Bearer {owner}")).call() {
            Err(ureq::Error::Status(503, r)) => {
                assert!(r.into_string().unwrap().contains("too many requests"));
                break;
            }
            other => {
                assert!(Instant::now() < deadline, "never busy: {:?}", other.map(|r| r.status()));
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    match ureq::get(&format!("{}/healthz", s.url)).call() {
        Err(ureq::Error::Status(503, r)) => assert!(r.into_string().unwrap().contains("too many requests")),
        other => panic!("/healthz should see the busy server: {:?}", other.map(|r| r.status())),
    }
    assert_eq!(ureq::get(&format!("{}/livez", s.url)).call().unwrap().status(), 200);
    drop(slow);
    let deadline = Instant::now() + Duration::from_secs(120);
    while ureq::get(&format!("{}/api/repos", s.url)).set("Authorization", &format!("Bearer {owner}")).call().is_err() {
        assert!(Instant::now() < deadline, "the slot never came back");
        std::thread::sleep(Duration::from_millis(50));
    }
    // The owner's own token (made on the host, not minted) and two minted ones make three live
    // tokens, the most allowed...
    ok(&mf(&s, &owner, &["token", "add", "--agent", "a", "--expires", "1h"]));
    ok(&mf(&s, &owner, &["token", "add", "--agent", "b", "--expires", "1h"]));
    refused_says(&mf(&s, &owner, &["token", "add", "--agent", "c", "--expires", "1h"]), "max_tokens");
    // ...and revoking one makes room, but not this hour: two were minted in it.
    let id = json(&mf(&s, &owner, &["token", "list", "--json"])).as_array().unwrap().iter().find(|t| t["agent"] == "a").unwrap()["id"].as_str().unwrap().to_string();
    ok(&mf(&s, &owner, &["token", "revoke", &id]));
    refused_says(&mf(&s, &owner, &["token", "add", "--agent", "c", "--expires", "1h"]), "mints_per_hour");
}

#[test]
fn a_client_that_goes_quiet_is_cut_off_and_its_slot_comes_back() {
    use std::io::{Read, Write};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_serving(&root, "sandbox = \"none\"\n", "max_requests = 1\nheader_timeout_s = 1\nio_timeout_s = 2\n", false);
    ok(&mf(&s, &owner, &["repo", "create", "proj"]));
    let addr = s.url.strip_prefix("http://").unwrap().to_string();
    // Closed by mf, within `within`: a read sees the end (or a reset), not a timeout of its own.
    let closed_within = |c: &mut std::net::TcpStream, within: Duration| {
        let t0 = Instant::now();
        c.set_read_timeout(Some(within + Duration::from_secs(5))).unwrap();
        let mut buf = [0u8; 4096];
        loop {
            match c.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => break,
                Err(e) => panic!("still open after {:?}: {e}", t0.elapsed()),
            }
        }
        assert!(t0.elapsed() <= within + Duration::from_secs(2), "closed only after {:?}", t0.elapsed());
    };
    // Connected, sending nothing; then half a request's headers.
    let mut c = std::net::TcpStream::connect(&addr).unwrap();
    closed_within(&mut c, Duration::from_secs(1));
    let mut c = std::net::TcpStream::connect(&addr).unwrap();
    write!(c, "GET /api/repos HTTP/1.1\r\nHo").unwrap();
    closed_within(&mut c, Duration::from_secs(1));
    // A push whose body stops: its read fails after io_timeout_s, the push is refused, and the
    // one request slot comes back while the client is still connected.
    let auth = format!("Basic {}", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, format!("x:{owner}")));
    let mut slow = std::net::TcpStream::connect(&addr).unwrap();
    write!(slow, "POST /git/proj.git/git-receive-pack HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\nContent-Type: application/x-git-receive-pack-request\r\nContent-Length: 100000\r\n\r\n0123456789").unwrap();
    slow.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut got = String::new();
    let mut buf = [0u8; 4096];
    while !got.contains("stalled") {
        let n = slow.read(&mut buf).unwrap();
        assert!(n > 0, "closed without an answer: {got}");
        got.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    assert!(got.starts_with("HTTP/1.1 400"), "{got}");
    // The slot frees just after the answer goes out: allow it a moment.
    let deadline = Instant::now() + Duration::from_secs(5);
    while ureq::get(&format!("{}/api/repos", s.url)).set("Authorization", &format!("Bearer {owner}")).call().is_err() {
        assert!(Instant::now() < deadline, "the slot never came back after the stalled push");
        std::thread::sleep(Duration::from_millis(50));
    }
    // A client that stops reading a big answer doesn't hold its slot either: a clone of a repo
    // that's too big to buffer is out of scope here, so a slow reader of a package will do.
    let big = tmp.path().join("big");
    std::fs::write(&big, vec![7u8; 16 << 20]).unwrap();
    ok(&mf(&s, &owner, &["-R", "proj", "package", "upload", "big", "v1", big.to_str().unwrap()]));
    let mut reader = std::net::TcpStream::connect(&addr).unwrap();
    write!(reader, "GET /api/repos/proj/packages/big/v1/big HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {owner}\r\n\r\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        std::thread::sleep(Duration::from_millis(500));
        match ureq::get(&format!("{}/api/repos", s.url)).set("Authorization", &format!("Bearer {owner}")).call() {
            Ok(r) if r.status() == 200 => break,
            other => assert!(Instant::now() < deadline, "the slot never came back: {:?}", other.map(|r| r.status())),
        }
    }
    drop(reader);
}

#[test]
fn a_pinned_version_is_listed_and_kept_from_deletion_until_unpinned() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    ok(&mf(&s, &owner, &["repo", "create", "proj"]));
    let build = tmp.path().join("build.tar.gz");
    std::fs::write(&build, "a build").unwrap();
    ok(&mf(&s, &owner, &["-R", "proj", "package", "upload", "builds", "v1", build.to_str().unwrap()]));
    assert_eq!(ok(&mf(&s, &owner, &["-R", "proj", "package", "pins"])).trim(), "no pins");
    ok(&mf(&s, &owner, &["-R", "proj", "package", "pin", "builds", "v1"]));
    refused_says(&mf(&s, &owner, &["-R", "proj", "package", "pin", "builds", "v9"]), "no version v9");
    assert!(ok(&mf(&s, &owner, &["-R", "proj", "package", "pins"])).contains("builds v1  pinned by alex"));
    refused_says(&mf(&s, &owner, &["-R", "proj", "package", "delete", "builds", "v1"]), "is pinned");
    ok(&mf(&s, &owner, &["-R", "proj", "package", "unpin", "builds", "v1"]));
    refused_says(&mf(&s, &owner, &["-R", "proj", "package", "unpin", "builds", "v1"]), "isn't pinned");
    ok(&mf(&s, &owner, &["-R", "proj", "package", "delete", "builds", "v1"]));
    // mf.toml's [retention] is checked like the rest, and named at start.
    let conf = root.join("mf.toml");
    let was = std::fs::read_to_string(&conf).unwrap();
    std::fs::write(&conf, format!("{was}\n[retention]\nlog_days = 14\n")).unwrap();
    refused_says(&Command::new(MF).args(["config", "check", "--config"]).arg(&conf).output().unwrap(), "versions");
    // So is who may read the backup status.
    std::fs::write(&conf, format!("{was}\n[wake]\nbackup_readers = \"watcher\"\n")).unwrap();
    refused_says(&Command::new(MF).args(["config", "check", "--config"]).arg(&conf).output().unwrap(), "[wake] backup_readers");
}

#[test]
fn the_client_goes_through_the_environments_proxy_in_absolute_form() {
    use std::io::{Read, Write};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let tok = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &tok, &["repo", "create", "px"]));
    let server_port: u16 = s.url.rsplit(':').next().unwrap().parse().unwrap();
    // A stand-in HTTP proxy: ureq sends its request in absolute form (GET http://mf.invalid:port/...);
    // the proxy records each request line, forwards it to the real server, and relays the answer.
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let pport = proxy.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen2 = seen.clone();
    std::thread::spawn(move || {
        for c in proxy.incoming().flatten() {
            let seen = seen2.clone();
            std::thread::spawn(move || {
                let mut c = c;
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if c.read(&mut b).unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(b[0]);
                }
                let line = String::from_utf8_lossy(&head).lines().next().unwrap_or("").to_string();
                seen.lock().unwrap().push(line.clone());
                if !line.starts_with(&format!("GET http://mf.invalid:{server_port}/")) || !line.ends_with(" HTTP/1.1") {
                    c.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").ok();
                    return;
                }
                let mut up = std::net::TcpStream::connect(("127.0.0.1", server_port)).unwrap();
                up.write_all(&head).unwrap();
                let (mut c2, mut up2) = (c.try_clone().unwrap(), up.try_clone().unwrap());
                std::thread::spawn(move || {
                    std::io::copy(&mut c2, &mut up2).ok();
                    up2.shutdown(std::net::Shutdown::Write).ok();
                });
                std::io::copy(&mut up, &mut c).ok();
                c.shutdown(std::net::Shutdown::Write).ok();
            });
        }
    });
    let no_proxy_env = |c: &mut Command| {
        for k in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy", "HTTP_PROXY", "http_proxy"] {
            c.env_remove(k);
        }
    };
    let run = |args: &[&str]| {
        let mut c = Command::new(MF);
        c.args(args).env("MF_URL", format!("http://mf.invalid:{server_port}")).env("MF_TOKEN", &tok).env_remove("MF_REPO");
        no_proxy_env(&mut c);
        c.env("HTTP_PROXY", format!("http://127.0.0.1:{pport}"));
        c.output().unwrap()
    };
    assert!(ok(&run(&["whoami"])).starts_with("alex"));
    // A call with a query string (the queue of one repo) goes the same way.
    ok(&run(&["queue", "-R", "px"]));
    let lines = seen.lock().unwrap().clone();
    assert!(!lines.is_empty() && lines.iter().all(|l| l.starts_with(&format!("GET http://mf.invalid:{server_port}/api/"))), "{lines:?}");
    // A server on loopback still skips the proxy even when the environment names one.
    let before = seen.lock().unwrap().len();
    let mut c = Command::new(MF);
    c.args(["whoami"]).env("MF_URL", &s.url).env("MF_TOKEN", &tok).env_remove("MF_REPO");
    no_proxy_env(&mut c);
    c.env("HTTP_PROXY", format!("http://127.0.0.1:{pport}")).env("HTTPS_PROXY", format!("http://127.0.0.1:{pport}"));
    assert!(ok(&c.output().unwrap()).starts_with("alex"));
    assert_eq!(seen.lock().unwrap().len(), before, "a loopback server bypassed the proxy");
}

#[test]
fn merge_by_issue_or_epic_merges_a_stack_in_order_and_stops_where_one_cant() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let tok = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &tok, &["repo", "create", "st"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/st.git", s.url.replace("http://", &format!("http://agent:{tok}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &tok, &[&["-R", "st"], args].concat());
    let commit = |branch: &str, base: Option<&str>, file: &str| {
        match base {
            None => ok(&git(&work, &["checkout", "-q", "-b", branch])),
            Some(b) => ok(&git(&work, &["checkout", "-q", "-B", branch, b])),
        };
        write_ci(&work, "echo ok");
        std::fs::write(work.join(file), branch).unwrap();
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", branch]));
    };
    // The branches pushed at once, then each one's CI waited for. The queue tests queue with
    // --force: they test the queue, not its gate on a branch's own CI (mf-983, a unit test), which on
    // a loaded CI box made them wait on CI timing.
    let push = |branches: &[&str]| {
        ok(&git(&work, &[&["push", "-q", "origin"], branches].concat()));
        for b in branches {
            let _ = a(&["ci", "wait", b, "--timeout", "180"]);
        }
    };
    commit("agent/mf-60-base", None, "base");
    push(&["agent/mf-60-base"]);
    ok(&a(&["merge", "agent/mf-60-base"]));
    // A stack under epic mf-61: .2 on top of .1, each with its own CI.
    commit("agent/mf-61.1-first", Some("agent/mf-60-base"), "one");
    commit("agent/mf-61.2-second", Some("agent/mf-61.1-first"), "two");
    push(&["agent/mf-61.1-first", "agent/mf-61.2-second"]);
    // By epic: both, the ancestor first, each a fast-forward.
    let o = a(&["merge", "mf-61"]);
    let said = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(o.status.success(), "{said}");
    assert!(said.contains("merge 2 branch(es), in this order: agent/mf-61.1-first, agent/mf-61.2-second"), "{said}");
    // Two siblings under issue mf-62: the second can't fast-forward once the first lands; the batch stops there.
    commit("agent/mf-62-a", Some("agent/mf-61.2-second"), "a");
    commit("agent/mf-62-b", Some("agent/mf-61.2-second"), "b");
    commit("agent/mf-62-c", Some("agent/mf-61.2-second"), "c");
    push(&["agent/mf-62-a", "agent/mf-62-b", "agent/mf-62-c"]);
    let o = a(&["merge", "mf-62"]);
    let err = String::from_utf8_lossy(&o.stderr).to_string();
    assert!(!o.status.success(), "{err}");
    assert!(err.contains("merge stopped at agent/mf-62-b; not done: agent/mf-62-c"), "{err}");
    // A name that is no issue with branches is taken as a branch.
    refused(&a(&["merge", "mf-999"]), "an id with no branches, taken as a branch that doesn't exist");
}

#[test]
fn a_signed_build_waits_for_the_whole_run_and_a_superseded_run_takes_the_newer_ones_outcome() {
    // mf-3mx (Alex, 2026-12-03): mf signs and publishes a run's files only once the whole run
    // passes, e2e included; a runner job skipped as superseded is pending on the newer run, and
    // its outcome is that run's.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let ci = "sandbox = \"none\"\n[profile.host]\nrunner = true\nrepos = [\"sg\"]\nworkflows = [\"e2e\"]\nrefs = [\"refs/heads/main\"]\ntimeout_s = 300\n[profile.host.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n";
    let s = start_with(&root, ci, false);
    let key = root.join("release.pem");
    ok(&Command::new(MF).args(["release", "keygen", "--out"]).arg(&key).output().unwrap());
    let mut conf = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    conf.push_str(&format!("\n[release]\nkey_file = \"{}\"\nenvironment = \"mf-ci\"\n", key.display()));
    std::fs::write(root.join("mf.toml"), conf).unwrap();
    ok(&mf(&s, &owner, &["repo", "create", "sg"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/sg.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    std::fs::write(
        work.join(".mf/workflows/build.yml"),
        "on:\n  push:\n    branches: [main]\njobs:\n  build:\n    steps:\n      - run: mkdir -p dist && echo built > dist/w-x.tar.gz\n    publish:\n      package: w-main\n      version: ${MF_SHA}\n      files: [dist/w-x.tar.gz]\n      sign: [dist/w-x.tar.gz]\n",
    )
    .unwrap();
    // The e2e passes where the commit's VERDICT file says pass.
    std::fs::write(work.join(".mf/workflows/e2e.yml"), "on:\n  push:\n    branches: [main]\njobs:\n  suite:\n    runs-on: host\n    steps:\n      - run: test \"$(cat VERDICT)\" = pass\n").unwrap();
    let note = |sha: &str| json(&mf(&s, &owner, &["-R", "sg", "commit", sha, "--json"]));
    let suite = |sha: &str| note(sha)["ci"]["jobs"].as_array().unwrap().iter().find(|j| j["job"] == "e2e/suite").cloned().unwrap_or_default();
    let published = |sha: &str| mf(&s, &owner, &["-R", "sg", "package", "show", "w-main", sha, "--json"]).status.success();
    let api_note = |sha: &str| api_get(&s, &owner, &format!("/api/repos/sg/commits/{sha}")).unwrap_or_default();
    let api_suite = |sha: &str| api_note(sha)["ci"]["jobs"].as_array().into_iter().flatten().find(|j| j["job"] == "e2e/suite").cloned().unwrap_or_default();
    let api_published = |sha: &str| api_get(&s, &owner, &format!("/api/repos/sg/packages/w-main/{sha}")).is_some_and(|v| v["unfinished"] != true);
    let wait_for = |what: &str, f: &dyn Fn() -> bool| {
        crate::wait_for(Duration::from_secs(60), Duration::from_millis(100), || f().then_some(()).ok_or_else(|| format!("never: {what}")));
    };
    let land = |branch: &str, verdict: &str| -> String {
        std::fs::write(work.join("VERDICT"), verdict).unwrap();
        std::fs::write(work.join(branch.replace('/', "-")), "x\n").unwrap();
        ok(&git(&work, &["checkout", "-q", "-B", branch]));
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", branch]));
        ok(&git(&work, &["push", "-q", "origin", branch]));
        assert_eq!(json(&mf(&s, &owner, &["-R", "sg", "ci", "wait", branch, "--timeout", "60", "--json"]))["ci"]["status"], "pass");
        ok(&mf(&s, &owner, &["-R", "sg", "merge", branch]));
        let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
        wait_for("its e2e queued", &|| api_suite(&sha)["status"] == "running");
        sha
    };
    let runner = || {
        let rtok = ok(&mf(&s, &owner, &["token", "add", "--agent", "runner.host", "--repos", "sg", "--expires", "1d"])).trim().to_string();
        let r = Command::new(MF).args(["runner", "--profile", "host", "--local", "--once", "--workdir"]).arg(tmp.path().join("runner")).env("MF_URL", &s.url).env("MF_TOKEN", &rtok).output().unwrap();
        String::from_utf8_lossy(&r.stderr).to_string()
    };

    // A's build passed and its e2e waits for a runner: nothing is signed or published yet.
    let a = land("agent/a", "pass");
    wait_for("A's build done", &|| api_note(&a)["ci"]["jobs"].as_array().unwrap().iter().any(|j| j["job"] == "build/build" && j["status"] == "pass"));
    assert!(!published(&a), "published before its e2e ran");
    // B lands: A's e2e is superseded, and A's run is pending on B's, still unpublished.
    let b = land("agent/b", "fail");
    wait_for("A pending", &|| api_note(&a)["ci"]["status"] == "pending");
    assert_eq!(suite(&a)["status"], "pending", "{}", note(&a));
    assert!(!published(&a));
    // B's e2e fails: B fails, A takes its outcome, and neither is ever signed or published.
    assert!(runner().contains(&b[..12]));
    wait_for("B failed", &|| api_note(&b)["ci"]["status"] == "fail");
    wait_for("A took B's outcome", &|| api_note(&a)["ci"]["status"] == "fail");
    assert_eq!(suite(&a)["status"], "fail", "{}", note(&a));
    assert!(!published(&a) && !published(&b));
    // C and D pass: C's e2e superseded by D's, which passes; both are signed and published.
    let c = land("agent/c", "pass");
    let d = land("agent/d", "pass");
    wait_for("C pending", &|| api_note(&c)["ci"]["status"] == "pending");
    assert!(!published(&c) && !published(&d));
    assert!(runner().contains(&d[..12]));
    wait_for("D passed", &|| api_note(&d)["ci"]["status"] == "pass");
    wait_for("C passed with D", &|| api_note(&c)["ci"]["status"] == "pass");
    wait_for("D published", &|| api_published(&d));
    wait_for("C published", &|| api_published(&c));
    let files = json(&mf(&s, &owner, &["-R", "sg", "package", "show", "w-main", &d, "--json"]));
    let names: Vec<&str> = files["files"].as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["w-x.tar.gz", "w-x.tar.gz.sig"], "signed");
}

#[test]
fn a_signed_build_waits_only_for_gating_jobs_and_a_schedule_runs_on_mains_head() {
    // Wicket, 2026-12-04: a quick gate per commit, the full suite nightly. (a) a continue-on-error
    // job doesn't hold the signed build; (b) a workflow on a schedule runs on main's head, not on
    // pushes, joining the commit's verdict.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let ci = "sandbox = \"none\"\n[profile.host]\nrunner = true\nrepos = [\"nt\"]\nworkflows = [\"e2e\"]\nrefs = [\"refs/heads/main\"]\ntimeout_s = 300\n[profile.host.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n";
    let s = start_with(&root, ci, false);
    let key = root.join("release.pem");
    ok(&Command::new(MF).args(["release", "keygen", "--out"]).arg(&key).output().unwrap());
    let mut conf = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    conf.push_str(&format!("\n[release]\nkey_file = \"{}\"\nenvironment = \"mf-ci\"\n", key.display()));
    std::fs::write(root.join("mf.toml"), conf).unwrap();
    ok(&mf(&s, &owner, &["repo", "create", "nt"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/nt.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    std::fs::write(work.join(".mf/workflows/build.yml"), "on:\n  push:\n    branches: [main]\njobs:\n  build:\n    steps:\n      - run: mkdir -p dist && echo built > dist/w-x.tar.gz\n    publish:\n      package: w-main\n      version: ${MF_SHA}\n      files: [dist/w-x.tar.gz]\n      sign: [dist/w-x.tar.gz]\n").unwrap();
    std::fs::write(work.join(".mf/workflows/e2e.yml"), "on:\n  push:\n    branches: [main]\njobs:\n  full:\n    runs-on: host\n    continue-on-error: true\n    steps:\n      - run: echo full-suite\n").unwrap();
    std::fs::write(work.join(".mf/workflows/nightly.yml"), "on:\n  schedule: [{cron: \"* * * * *\"}]\njobs:\n  check:\n    steps:\n      - run: echo nightly-ran\n").unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/nt-1"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "workflows"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/nt-1"]));
    assert!(mf(&s, &owner, &["-R", "nt", "ci", "wait", "agent/nt-1", "--timeout", "180"]).status.success());
    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    let note = || json(&mf(&s, &owner, &["-R", "nt", "commit", &sha, "--json"]));
    let job = |id: &str| note()["ci"]["jobs"].as_array().unwrap().iter().find(|j| j["job"] == id).cloned();
    assert!(job("nightly/check").is_none(), "a branch's push doesn't run the schedule-only workflow");
    ok(&mf(&s, &owner, &["-R", "nt", "merge", "agent/nt-1"]));
    let wait_for = |what: &str, secs: u64, f: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while !f() {
            assert!(Instant::now() < deadline, "never: {what}: {}", note());
            std::thread::sleep(Duration::from_millis(300));
        }
    };
    // (a) The build passed and the continue-on-error suite waits for a runner: the signed build is
    // out already.
    wait_for("the signed build published", 180, &|| mf(&s, &owner, &["-R", "nt", "package", "show", "w-main", &sha]).status.success());
    // One snapshot of main's push run's note. The every-minute schedule may fire between the
    // merge and that run's start (mf-cwv1: a minute boundary there on a loaded box): main's push
    // run then keeps the scheduled run's nightly/check, marked with that run. What must hold
    // whatever the clock does is that main's push run never runs it itself.
    let n = note();
    let job = |id: &str| n["ci"]["jobs"].as_array().unwrap().iter().find(|j| j["job"] == id).cloned();
    assert_eq!(job("e2e/full").unwrap()["status"], "running", "the suite still waits for its runner: {n}");
    if let Some(nightly) = job("nightly/check") {
        assert!(nightly["run"].as_u64().is_some_and(|r| r != n["ci"]["run"].as_u64().unwrap()), "main's push run doesn't run it either; it may only keep the schedule's: {n}");
    }
    // The suite ends; the run concludes. (b) The schedule then runs on main's head (every minute
    // here), keeping the run's results beside its own.
    let rtok = ok(&mf(&s, &owner, &["token", "add", "--agent", "runner.host", "--repos", "nt", "--expires", "1d"])).trim().to_string();
    ok(&Command::new(MF).args(["runner", "--profile", "host", "--local", "--once", "--workdir"]).arg(tmp.path().join("runner")).env("MF_URL", &s.url).env("MF_TOKEN", &rtok).output().unwrap());
    wait_for("main's run passed", 60, &|| note()["ci"]["status"] == "pass");
    // Every minute here, so the next scheduled run may already be going when this one is read:
    // judge the note in which the scheduled job passed, as one snapshot.
    let deadline = Instant::now() + Duration::from_secs(150);
    let n = loop {
        let n = note();
        // The run settles a moment after its last job passes: wait for both in one snapshot.
        if n["ci"]["status"] == "pass" && n["ci"]["jobs"].as_array().is_some_and(|j| j.iter().any(|x| x["job"] == "nightly/check" && x["status"] == "pass")) {
            break n;
        }
        assert!(Instant::now() < deadline, "never: the scheduled run: {n}");
        std::thread::sleep(Duration::from_millis(300));
    };
    assert_eq!(n["ci"]["status"], "pass", "{n}");
    let job = |id: &str| n["ci"]["jobs"].as_array().unwrap().iter().find(|j| j["job"] == id).cloned();
    assert!(job("build/build").is_some_and(|j| j["status"] == "pass") && job("e2e/full").is_some_and(|j| j["status"] == "pass"), "the commit's own results kept: {n}");
    // Its log is in the run that ran it: the note's own, or the scheduled run main's push run kept
    // it from.
    let nightly = job("nightly/check").unwrap();
    let ran_in = nightly["run"].as_u64().or(n["ci"]["run"].as_u64()).unwrap();
    let log = ok(&mf(&s, &owner, &["-R", "nt", "ci", "log", &ran_in.to_string(), "--job", "nightly/check"]));
    assert!(log.contains("nightly-ran"), "{log}");
}

#[test]
fn a_publishing_job_builds_alongside_the_gate_and_waits_to_publish_until_it_passes() {
    // mf-1l4: a publishing job on main does not wait for its needs to build: it runs alongside
    // the gating jobs and holds its publish until they pass.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    ok(&mf(&s, &owner, &["repo", "create", "pp"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/pp.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    let go = tmp.path().join("go");
    std::fs::write(
        work.join(".mf/workflows/site.yml"),
        format!("on:\n  push:\n    branches: [main]\njobs:\n  gate:\n    steps:\n      - run: while [ ! -f {} ]; do sleep 0.1; done\n  build:\n    needs: gate\n    steps:\n      - run: mkdir -p dist && echo site > dist/site\n    publish:\n      package: site-main\n      version: ${{MF_SHA}}\n      files: [dist/site]\n", go.display()),
    )
    .unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/pp-site"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "site"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/pp-site"]));
    ok(&mf(&s, &owner, &["-R", "pp", "ci", "wait", "agent/pp-site", "--timeout", "60"]));
    ok(&mf(&s, &owner, &["-R", "pp", "merge", "agent/pp-site"]));
    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    let note = || json(&mf(&s, &owner, &["-R", "pp", "commit", &sha, "--json"]));
    let job = |id: &str| note()["ci"]["jobs"].as_array().unwrap().iter().find(|j| j["job"] == id).cloned();
    let published = || mf(&s, &owner, &["-R", "pp", "package", "show", "site-main", &sha, "--json"]).status.success();
    // Each step waits for the event it means, with room for a loaded CI box (mf-38li: one shared
    // 25 s deadline was missed in batch run 8392 while the gate was still concluding), and says
    // which step it was waiting on.
    let wait = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(120);
        while !done() {
            assert!(Instant::now() < deadline, "waited 120 s for {what}: {}", note());
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    wait("the publishing job to build while the gate waits", &|| job("site/build").is_some_and(|j| j["status"] == "pass"));
    // Held, not just late: for a while after its build, with the gate still waiting, nothing is
    // published.
    let held_until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < held_until {
        assert_eq!(job("site/gate").unwrap()["status"], "running", "the gate is still waiting: {}", note());
        assert!(!published(), "published before the gating job passed: {}", note());
        std::thread::sleep(Duration::from_millis(200));
    }
    std::fs::write(&go, "go\n").unwrap();
    wait("the gate to pass once its go-file was written", &|| job("site/gate").is_some_and(|j| j["status"] == "pass"));
    wait("the publish after the gate passed", &published);
    wait("the run to pass", &|| note()["ci"]["status"] == "pass");
}

#[test]
fn a_publishing_job_that_ran_ahead_of_its_need_drops_the_held_files_when_the_need_fails() {
    // mf-1l4 review: a publishing job on main builds alongside its needs and holds its files;
    // when a need fails, the run fails and the held files are dropped, never published.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    ok(&mf(&s, &owner, &["repo", "create", "ph"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/ph.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    let go = tmp.path().join("go");
    std::fs::write(
        work.join(".mf/workflows/site.yml"),
        format!("on:\n  push:\n    branches: [main]\njobs:\n  gate:\n    steps:\n      - run: while [ ! -f {} ]; do sleep 0.1; done; exit 1\n  build:\n    needs: gate\n    steps:\n      - run: mkdir -p dist && echo site > dist/site\n    publish:\n      package: site-main\n      version: ${{MF_SHA}}\n      files: [dist/site]\n", go.display()),
    )
    .unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/ph-site"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "site"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/ph-site"]));
    ok(&mf(&s, &owner, &["-R", "ph", "ci", "wait", "agent/ph-site", "--timeout", "60"]));
    ok(&mf(&s, &owner, &["-R", "ph", "merge", "agent/ph-site"]));
    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    let note = || json(&mf(&s, &owner, &["-R", "ph", "commit", &sha, "--json"]));
    let job = |id: &str| note()["ci"]["jobs"].as_array().unwrap().iter().find(|j| j["job"] == id).cloned();
    let published = || mf(&s, &owner, &["-R", "ph", "package", "show", "site-main", &sha, "--json"]).status.success();
    let held = root.join("publish-held").join("ph").join(&sha);
    let deadline = Instant::now() + Duration::from_secs(25);
    while !job("site/build").is_some_and(|j| j["status"] == "pass") {
        assert!(Instant::now() < deadline, "the publishing job didn't build while the gate waited: {}", note());
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(job("site/gate").unwrap()["status"], "running", "the gate is still waiting: {}", note());
    assert!(!published(), "published before the gating job passed");
    assert!(held.exists(), "the publishing job's files should be held while the gate waits");
    std::fs::write(&go, "go\n").unwrap();
    while note()["ci"]["status"] != "fail" {
        assert!(Instant::now() < deadline, "the failed gate never failed the run: {}", note());
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(job("site/gate").unwrap()["status"], "fail");
    assert_eq!(job("site/build").unwrap()["status"], "pass", "its build had already run: {}", note());
    assert!(!published(), "nothing may be published after its gate failed");
    assert!(!held.exists(), "the held files should be dropped when the run fails");
    let run = note()["ci"]["run"].as_u64().unwrap().to_string();
    let log = ok(&mf(&s, &owner, &["-R", "ph", "ci", "log", &run, "--job", "site/build"]));
    assert!(log.contains("nothing signed or published"), "{log}");
}

#[test]
fn a_publishing_job_with_a_dependent_waits_for_its_gate_and_publishes_nothing_if_it_fails() {
    // mf-1l4 review: a publishing job another job needs publishes as soon as it passes, so it
    // must keep its needs; if its gate fails, the build and the dependent never run and nothing
    // is published.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    ok(&mf(&s, &owner, &["repo", "create", "pd"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/pd.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    let go = tmp.path().join("go");
    let build_ran = tmp.path().join("build-ran");
    let deploy_ran = tmp.path().join("deploy-ran");
    std::fs::write(
        work.join(".mf/workflows/site.yml"),
        format!("on:\n  push:\n    branches: [main]\njobs:\n  gate:\n    steps:\n      - run: while [ ! -f {} ]; do sleep 0.1; done; exit 1\n  build:\n    needs: gate\n    steps:\n      - run: touch {} && mkdir -p dist && echo site > dist/site\n    publish:\n      package: site-main\n      version: ${{MF_SHA}}\n      files: [dist/site]\n  deploy:\n    needs: build\n    steps:\n      - run: touch {}\n", go.display(), build_ran.display(), deploy_ran.display()),
    )
    .unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/pd-site"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "site"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/pd-site"]));
    ok(&mf(&s, &owner, &["-R", "pd", "ci", "wait", "agent/pd-site", "--timeout", "60"]));
    ok(&mf(&s, &owner, &["-R", "pd", "merge", "agent/pd-site"]));
    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    let note = || json(&mf(&s, &owner, &["-R", "pd", "commit", &sha, "--json"]));
    let job = |id: &str| note()["ci"]["jobs"].as_array().unwrap().iter().find(|j| j["job"] == id).cloned();
    let published = || mf(&s, &owner, &["-R", "pd", "package", "show", "site-main", &sha, "--json"]).status.success();
    let deadline = Instant::now() + Duration::from_secs(25);
    while !job("site/gate").is_some_and(|j| j["status"] == "running") {
        assert!(Instant::now() < deadline, "the gate never started: {}", note());
        std::thread::sleep(Duration::from_millis(200));
    }
    // An unsigned publish with a dependent publishes as soon as it passes, so it must not run
    // until its gate has passed; give a skipped-build run time to show its bypass.
    std::thread::sleep(Duration::from_secs(3));
    assert!(!build_ran.exists(), "the publishing job built before its gate passed: {}", note());
    assert!(!published(), "published before its gate passed: {}", note());
    assert!(!deploy_ran.exists(), "the dependent ran before the gate passed: {}", note());
    std::fs::write(&go, "go\n").unwrap();
    while note()["ci"]["status"] != "fail" {
        assert!(Instant::now() < deadline, "the failed gate never failed the run: {}", note());
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(job("site/gate").unwrap()["status"], "fail");
    assert_eq!(job("site/build").unwrap()["status"], "skipped", "the build waited for its failed gate: {}", note());
    assert_eq!(job("site/deploy").unwrap()["status"], "skipped", "the dependent never ran: {}", note());
    assert!(!build_ran.exists() && !deploy_ran.exists(), "no step ran past the failed gate");
    assert!(!published(), "nothing may be published after its gate failed");
}

/// Wait on a condition with a deadline, retrying with a short backoff; the last failure's
/// detail is reported on timeout so a slow run still says what was missing.
fn wait_for<R>(timeout: Duration, max_pause: Duration, mut check: impl FnMut() -> Result<R, String>) -> R {
    let deadline = Instant::now() + timeout;
    let mut pause = Duration::from_millis(10).min(max_pause);
    loop {
        match check() {
            Ok(v) => return v,
            Err(why) => {
                let left = deadline.saturating_duration_since(Instant::now());
                assert!(!left.is_zero(), "timed out after {timeout:?}: {why}");
                std::thread::sleep(left.min(pause));
                pause = (pause * 2).min(max_pause);
            }
        }
    }
}

/// GET a server API path with a token, without spawning the mf CLI, for waiting on state.
fn api_get(s: &Server, tok: &str, path: &str) -> Option<serde_json::Value> {
    let r = ureq::get(&format!("{}{}", s.url, path)).set("Authorization", &format!("Bearer {tok}")).call().ok()?;
    r.into_json().ok()
}

/// What the fake bd serve received: each POST's path and JSON body.
type Received = std::sync::Arc<WaitVec<(String, serde_json::Value)>>;

/// A stand-in for bd serve's comment endpoint: every POST's path and JSON body, as received.
fn fake_bd_serve() -> (String, Received) {
    use std::io::{BufRead, Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let got: Received = Default::default();
    let g = got.clone();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut r = std::io::BufReader::new(s.try_clone().unwrap());
            let mut first = String::new();
            if r.read_line(&mut first).is_err() {
                continue;
            }
            let mut bits = first.split_whitespace();
            let method = bits.next().unwrap_or("").to_string();
            let path = bits.next().unwrap_or("").to_string();
            let mut len = 0;
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).is_err() || h.trim().is_empty() {
                    break;
                }
                if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; len];
            let _ = r.read_exact(&mut body);
            if method == "POST" {
                g.push((path, serde_json::from_slice(&body).unwrap_or_default()));
                let _ = (&s).write_all(b"HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}");
            } else {
                let _ = (&s).write_all(b"HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: 21\r\nconnection: close\r\n\r\n{\"error\":\"not here\"}");
            }
        }
    });
    (url, got)
}

#[test]
fn a_merge_closes_its_issue_and_tells_its_owner_unless_it_is_an_epic_or_has_open_children() {
    // mf-dlf.2: a merge closes the issue its branch or commits name in Beads with the merge's
    // commit, leaves epics and issues with open children open, and tells the issue's owner
    // (the latest request's agent, else the issue's assignee, else the last pusher) it merged.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    let (gateway, got) = fake_gateway();
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let bd_url = format!("http://{}", server.server_addr().to_ip().unwrap());
    let issues = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<String, serde_json::Value>::new()));
    for (id, kind, assignee, status) in [
        ("mf-9", "feature", "dev1", "open"),
        ("mf-20", "epic", "dev1", "open"),
        ("mf-21", "feature", "dev1", "open"),
        ("mf-21.1", "task", "dev1", "open"),
        ("mf-22", "feature", "dev2", "open"),
        ("mf-23", "feature", "dev1", "open"),
        ("mf-23.1", "task", "dev1", "closed"),
    ] {
        issues.lock().unwrap().insert(id.into(), serde_json::json!({ "id": id, "title": id, "status": status, "issue_type": kind, "assignee": assignee, "updated_at": "2020-01-01T00:00:00Z", "revision": "10" }));
    }
    let closes = std::sync::Arc::new(WaitVec::<(String, serde_json::Value)>::default());
    let (is, cl) = (issues.clone(), closes.clone());
    std::thread::spawn(move || {
        for mut r in server.incoming_requests() {
            let method = r.method().as_str().to_string();
            let path = r.url().to_string();
            let mut body = String::new();
            let _ = r.as_reader().read_to_string(&mut body);
            let body: serde_json::Value = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
            let (code, answer) = {
                let mut is = is.lock().unwrap();
                if method == "GET" && path.starts_with("/v0/beads/issues?parent=") {
                    let parent = path.split("parent=").nth(1).unwrap_or("").split('&').next().unwrap_or("");
                    let items: Vec<serde_json::Value> = is.iter().filter(|(id, _)| id.starts_with(&format!("{parent}."))).map(|(_, v)| v.clone()).collect();
                    (200, serde_json::json!({ "items": items }))
                } else if method == "GET" && path.starts_with("/v0/beads/issues/") && path.contains("/related?direction=out") {
                    (200, serde_json::json!({ "items": [] }))
                } else if method == "GET" && path.starts_with("/v0/beads/issues/") {
                    let id = path.trim_start_matches("/v0/beads/issues/");
                    match is.get(id) {
                        Some(v) => (200, v.clone()),
                        None => (404, serde_json::json!({ "error": "not found" })),
                    }
                } else if method == "POST" && path.ends_with(":close") {
                    let id = path.trim_start_matches("/v0/beads/issues/").trim_end_matches(":close").to_string();
                    cl.push((id.clone(), body.clone()));
                    if let Some(v) = is.get_mut(&id) {
                        v["status"] = serde_json::json!("closed");
                    }
                    (200, serde_json::json!({ "id": id, "status": "closed" }))
                } else if method == "POST" && path.ends_with("/comments") {
                    (200, serde_json::json!({}))
                } else {
                    (404, serde_json::json!({ "error": "no route" }))
                }
            };
            let a = answer.to_string();
            let response = tiny_http::Response::from_string(a).with_status_code(code).with_header(tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap());
            let _ = r.respond(response);
        }
    });
    let mut conf = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    conf.push_str(&format!("\n[beads]\nurl = \"{bd_url}\"\n[wake]\ngateway = \"{gateway}\"\n"));
    std::fs::write(root.join("mf.toml"), conf).unwrap();
    ok(&mf(&s, &owner, &["identity", "add", "dev1", "wicket", "spiffe://t/z/wicket-dev/a/dev1"]));
    ok(&mf(&s, &owner, &["identity", "add", "dev2", "wicket", "spiffe://t/z/wicket-dev/a/dev2"]));
    ok(&mf(&s, &owner, &["repo", "create", "cl"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/cl.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let base = |branch: &str, msg: &str| -> String {
        write_ci(&work, "true");
        std::fs::write(work.join(branch.replace('/', "-")), "x").unwrap();
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", msg]));
        ok(&git(&work, &["push", "-q", "-f", "origin", branch]));
        assert!(mf(&s, &owner, &["-R", "cl", "ci", "wait", branch, "--timeout", "180"]).status.success());
        let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
        ok(&mf(&s, &owner, &["-R", "cl", "merge", branch]));
        ok(&git(&work, &["fetch", "-q", "origin"]));
        sha
    };
    // Main's first commit from a branch that names no issue.
    ok(&git(&work, &["checkout", "-q", "-b", "feature/base"]));
    base("feature/base", "base");
    let land = |branch: &str, msg: &str| -> String {
        ok(&git(&work, &["checkout", "-q", "-B", branch, "origin/main"]));
        base(branch, msg)
    };
    let sha9 = land("agent/mf-9-close", "close this issue");
    let sha20 = land("agent/mf-20-epic", "leave the epic open");
    let _sha21 = land("agent/mf-21-parent", "parent with an open child");
    let sha22 = land("feature/plain", "work\n\nPart of mf-22.");
    let sha23 = land("agent/mf-23-done", "child is already closed");
    let close_for = |id: &str| closes.lock().unwrap().iter().find(|(i, _)| i == id).map(|(_, b)| b.clone());
    closes.wait_until("the expected closes", Duration::from_secs(120), |v| v.len() >= 3);
    // Negative window: give any close the rules forbid time to arrive.
    std::thread::sleep(Duration::from_secs(1));
    let mut closed: Vec<String> = closes.lock().unwrap().iter().map(|(i, _)| i.clone()).collect();
    closed.sort();
    assert_eq!(closed, ["mf-22", "mf-23", "mf-9"], "the branch/commit issues closed; epic and open parent left open");
    assert_eq!(close_for("mf-9").unwrap()["reason"], format!("Merged to main at {sha9}."));
    assert_eq!(close_for("mf-22").unwrap()["reason"], format!("Merged to main at {sha22}."));
    assert_eq!(close_for("mf-23").unwrap()["reason"], format!("Merged to main at {sha23}."));
    assert_eq!(close_for("mf-9").unwrap()["actor"], "microforge");
    assert!(close_for("mf-20").is_none(), "an epic stays open");
    assert!(close_for("mf-21").is_none(), "an issue with an open child stays open");
    got.wait_until("the merged notices", Duration::from_secs(120), |v| v.len() >= 5);
    let calls = got.lock().unwrap().clone();
    let merged = |branch: &str| calls.iter().find(|(tool, a)| tool == "send_message" && a["body"]["kind"] == "merged" && a["body"]["branch"] == branch).cloned();
    let m9 = merged("agent/mf-9-close").unwrap_or_else(|| panic!("no merged notice for mf-9: {calls:?}"));
    assert_eq!((m9.1["to"].as_str(), m9.1["body"]["sha"].as_str(), m9.1["body"]["issue"].as_str()), (Some("spiffe://t/z/wicket-dev/a/dev1"), Some(sha9.as_str()), Some("mf-9")));
    assert_eq!(m9.1["body"]["message"], format!("merged: agent/mf-9-close at {sha9}; take your next bead"));
    let m20 = merged("agent/mf-20-epic").unwrap_or_else(|| panic!("no merged notice for the epic branch: {calls:?}"));
    assert_eq!(m20.1["to"], "spiffe://t/z/wicket-dev/a/dev1");
    let _ = sha20;
    let m22 = merged("feature/plain").unwrap_or_else(|| panic!("no merged notice for the commit-named issue: {calls:?}"));
    assert_eq!((m22.1["to"].as_str(), m22.1["body"]["issue"].as_str()), (Some("spiffe://t/z/wicket-dev/a/dev2"), Some("mf-22")));
}

#[test]
fn mf_writes_merges_and_ci_changes_on_the_branchs_issue() {
    // mf-tj0.7: every merge appears on its issue; mf-pvx.6: a branch's CI, only when its state
    // changes (Alex, 2026-12-04: bd serve can't edit a comment). A branch with no issue writes
    // nothing, and Beads being down never stops a merge.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    let (url, got) = fake_bd_serve();
    let mut conf = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    conf.push_str(&format!("\n[beads]\nurl = \"{url}\"\n"));
    std::fs::write(root.join("mf.toml"), &conf).unwrap();
    ok(&mf(&s, &owner, &["repo", "create", "is"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/is.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let push = |branch: &str, ci: &str, file: &str| {
        write_ci(&work, ci);
        std::fs::write(work.join(file), file).unwrap();
        ok(&git(&work, &["checkout", "-q", "-B", branch]));
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", file]));
        ok(&git(&work, &["push", "-q", "-f", "origin", branch]));
        let _ = mf(&s, &owner, &["-R", "is", "ci", "wait", branch, "--timeout", "180"]);
    };
    let comments = |n: usize| {
        got.wait_until("comments", Duration::from_secs(120), |v| v.len() >= n);
        // Negative window: a duplicate or stray comment after the expected one still fails.
        std::thread::sleep(Duration::from_millis(500));
        got.lock().unwrap().clone()
    };
    let b = "agent/mf-9-thing";
    push(b, "echo failing; exit 1", "one");
    let c = comments(1);
    assert_eq!(c[0].0, "/v0/beads/issues/mf-9/comments", "{c:?}");
    assert_eq!(c[0].1["author"], "microforge");
    let red = c[0].1["text"].as_str().unwrap();
    assert!(red.contains("CI failed on `agent/mf-9-thing`") && red.contains("| `ci/ci` | fail |"), "{red}");
    // Red again, the same way: nothing new.
    push(b, "echo failing; exit 1", "two");
    assert_eq!(comments(1).len(), 1, "a rerun failing the same way adds nothing");
    // Green again: said once.
    push(b, "true", "three");
    let c = comments(2);
    assert!(c[1].1["text"].as_str().unwrap().contains("CI passes again on `agent/mf-9-thing`"), "{c:?}");
    // Merged: on its issue, with what merged.
    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    let merged = ok(&mf(&s, &owner, &["-R", "is", "merge", b]));
    assert!(!merged.contains("bd close"), "the close hint went: {merged}");
    let c = comments(3);
    assert_eq!(c[2].0, "/v0/beads/issues/mf-9/comments");
    assert!(c[2].1["text"].as_str().unwrap().contains(&format!("Merged `agent/mf-9-thing` into main at `{}` (by alex).", &sha[..12])), "{c:?}");
    // A branch that names no issue writes nothing.
    push("feature/x", "exit 1", "four");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(got.lock().unwrap().len(), 3, "no issue, no comment");
    // Beads down: a merge still goes through.
    std::fs::write(root.join("mf.toml"), conf.replace(&url, "http://127.0.0.1:9")).unwrap();
    ok(&git(&work, &["fetch", "-q", "origin", "main"]));
    ok(&git(&work, &["checkout", "-q", "-B", "main", "FETCH_HEAD"]));
    push("agent/mf-10-other", "true", "five");
    ok(&mf(&s, &owner, &["-R", "is", "merge", "agent/mf-10-other"]));
}

/// A stand-in for wicket's gateway: each MCP tools/call it gets (tool name, arguments).
type GatewayCalls = std::sync::Arc<WaitVec<(String, serde_json::Value)>>;

fn fake_gateway() -> (String, GatewayCalls) {
    use std::io::{BufRead, Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", l.local_addr().unwrap());
    let got: GatewayCalls = Default::default();
    let g = got.clone();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut r = std::io::BufReader::new(s.try_clone().unwrap());
            let mut len = 0;
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).is_err() || h.trim().is_empty() {
                    break;
                }
                if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; len];
            let _ = r.read_exact(&mut body);
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            g.push((v["params"]["name"].as_str().unwrap_or("").to_string(), v["params"]["arguments"].clone()));
            let answer = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": "sent to its live run\nreceipt: {\"state\":\"routed\"}" }] } }).to_string();
            let _ = (&s).write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}", answer.len()).as_bytes());
        }
    });
    (url, got)
}

#[test]
fn a_red_main_tells_the_merges_queuer_and_the_repos_watchers() {
    // Alex, 2026-12-06: wicket's main failed on every merge for seven hours and nobody was told.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    let dev1 = ok(&mf(&s, &owner, &["token", "add", "--agent", "dev1", "--expires", "1d"])).trim().to_string();
    let (url, got) = fake_gateway();
    let mut conf = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    conf.push_str(&format!("\n[wake]\ngateway = \"{url}\"\nfollow_up_s = 2\n"));
    std::fs::write(root.join("mf.toml"), conf).unwrap();
    ok(&mf(&s, &owner, &["repo", "create", "red"]));
    ok(&mf(&s, &owner, &["identity", "add", "dev1", "wicket", "spiffe://t/z/wicket-dev/a/dev1"]));
    ok(&mf(&s, &owner, &["identity", "add", "reviewer", "wicket", "spiffe://t/z/wicket-review/a/reviewer"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/red.git", s.url.replace("http://", &format!("http://dev1:{dev1}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &dev1, &[&["-R", "red"], args].concat());
    // main's job fails while the file `broken` exists; a branch's run always passes.
    let land = |branch: &str, edit: &dyn Fn()| {
        ok(&git(&work, &["checkout", "-q", "-B", branch, "origin/main"]));
        edit();
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", branch]));
        ok(&git(&work, &["push", "-q", "origin", branch]));
        let _ = a(&["ci", "wait", branch, "--timeout", "60"]);
        ok(&a(&["merge", "--queue", "--force", branch]));
        let bare = root.join("repos/red.git");
        wait_for(Duration::from_secs(60), Duration::from_millis(100), || {
            let main = ok(&Command::new("git").arg("--git-dir").arg(&bare).args(["log", "-1", "--format=%s", "main"]).output().unwrap());
            if main.trim() == branch {
                Ok(())
            } else {
                Err(format!("{branch} never merged"))
            }
        });
        ok(&git(&work, &["fetch", "-q", "origin"]));
    };
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-1-base"]));
    // A gate that runs on main only, as wicket's e2e: it fails while the file `broken` exists.
    write_ci(&work, "true");
    std::fs::write(work.join(".mf/workflows/gate.yml"), "on:\n  push:\n    branches: [main]\njobs:\n  e2e:\n    steps:\n      - run: if [ -f broken ]; then echo main broke; exit 1; fi\n").unwrap();
    std::fs::create_dir_all(work.join(".mf")).unwrap();
    std::fs::write(work.join(".mf/config.toml"), "main_watchers = [\"reviewer\"]\n").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "agent/mf-1-base"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-1-base"]));
    let _ = a(&["ci", "wait", "agent/mf-1-base", "--timeout", "60"]);
    ok(&mf(&s, &owner, &["-R", "red", "merge", "agent/mf-1-base"]));
    ok(&git(&work, &["fetch", "-q", "origin"]));
    let main_msgs = |n: usize| -> Vec<(String, serde_json::Value)> {
        got.wait("main messages", Duration::from_secs(60), |v| {
            let main: Vec<(String, serde_json::Value)> = v.iter().filter(|(_, a)| a["body"]["kind"].as_str().is_some_and(|k| k.starts_with("main_"))).map(|(_, a)| (a["to"].as_str().unwrap_or("").to_string(), a["body"].clone())).collect();
            (main.len() >= n).then_some(main)
        })
    };
    land("agent/mf-2-breaks", &|| std::fs::write(work.join("broken"), "x").unwrap());
    let m = main_msgs(2);
    let mut to: Vec<&str> = m.iter().map(|(t, _)| t.as_str()).collect();
    to.sort();
    assert_eq!(to, ["spiffe://t/z/wicket-dev/a/dev1", "spiffe://t/z/wicket-review/a/reviewer"], "the queuer and the watcher: {m:?}");
    assert_eq!(m[0].1["kind"], "main_failed");
    assert_eq!(m[0].1["jobs"][0]["job"], "gate/e2e", "{m:?}");
    assert_eq!(m[0].1["range"].as_array().unwrap().len(), 1, "{m:?}");
    // Each is told what to do (Alex, 2026-12-06): the author to fix or revert at the front of the
    // queue, the watcher to revert if nobody claims it.
    let said = |to: &str| m.iter().find(|(t, _)| t == to).map(|(_, b)| b["actions"].as_str().unwrap_or("").to_string()).unwrap();
    assert!(said("spiffe://t/z/wicket-dev/a/dev1").contains("If one of these commits is yours") && said("spiffe://t/z/wicket-dev/a/dev1").contains("mf merge --queue --first"), "{m:?}");
    assert!(said("spiffe://t/z/wicket-review/a/reviewer").contains("If no one has claimed") && said("spiffe://t/z/wicket-review/a/reviewer").contains("suspects:"), "{m:?}");
    // Still red when the follow-up is due (2 s here) and no issue claimed: both are told again.
    got.wait_until("the main_still_red follow-ups", Duration::from_secs(120), |v| v.iter().filter(|(_, a)| a["body"]["kind"] == "main_still_red").count() >= 2);
    got.lock().unwrap().retain(|(_, a)| a["body"]["kind"] != "main_still_red");
    assert_eq!(m[0].1["range"][0]["branch"], "agent/mf-2-breaks", "{m:?}");
    assert_eq!(m[0].1["range"][0]["owner"], "dev1", "{m:?}");
    // Still red on the next merge: its own queuer hears again, with the whole range since green;
    // the watcher already knows.
    land("agent/mf-3-more", &|| std::fs::write(work.join("more"), "x").unwrap());
    let m = main_msgs(3);
    assert_eq!(m[2].0, "spiffe://t/z/wicket-dev/a/dev1", "{m:?}");
    let branches: Vec<&str> = m[2].1["range"].as_array().unwrap().iter().map(|c| c["branch"].as_str().unwrap_or("")).collect();
    assert_eq!(branches, ["agent/mf-2-breaks", "agent/mf-3-more"], "everything merged since main was green: {m:?}");
    // Green again: everyone told, and the watcher, hear it.
    land("agent/mf-4-fix", &|| std::fs::remove_file(work.join("broken")).unwrap());
    let m = main_msgs(5);
    let mut green: Vec<&str> = m[3..].iter().filter(|(_, b)| b["kind"] == "main_green").map(|(t, _)| t.as_str()).collect();
    green.sort();
    assert_eq!(green, ["spiffe://t/z/wicket-dev/a/dev1", "spiffe://t/z/wicket-review/a/reviewer"], "{m:?}");
}

/// A start on a root whose mf.toml is written already, on a fresh port: the second run of a
/// server, as a deploy's restart or a crash's leaves one (mf-zow).
fn restart(root: &Path) -> Server {
    let port = free_port();
    let listen = format!("127.0.0.1:{port}");
    let p = root.join("mf.toml");
    let mut doc: toml::Table = toml::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
    doc["serve"]["listen"] = listen.clone().into();
    std::fs::write(&p, toml::to_string(&doc).unwrap()).unwrap();
    let (child, stderr) = spawn_captured(Command::new(MF).args(["serve", "--root"]).arg(root));
    let url = format!("http://{listen}");
    let deadline = Instant::now() + Duration::from_secs(120);
    while ureq::get(&format!("{url}/healthz")).call().is_err() {
        assert!(Instant::now() < deadline, "the restarted server did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
    Server { child, url, sandboxed: false, stderr, startup: String::new() }
}

#[test]
fn a_restart_with_no_deploy_behind_it_tells_the_owner() {
    // mf-zow (2026-12-09): ten SIGBUS crashes were taken for deploys for three days. A start after
    // a run that ended without a deploy says so; one a deploy announced beforehand does not.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let (url, got) = fake_gateway();
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    ok(&mf(&s, &owner, &["identity", "add", "alex", "wicket", "spiffe://t/z/mf/a/alex"]));
    let mut conf = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    conf.push_str(&format!("\n[wake]\ngateway = \"{url}\"\nowners = [\"alex\"]\n"));
    std::fs::write(root.join("mf.toml"), conf).unwrap();
    let restarts = |n: usize| -> Vec<serde_json::Value> {
        let deadline = Instant::now() + Duration::from_secs(60);
        while got.lock().unwrap().len() < n {
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(300));
        got.lock().unwrap().iter().map(|(_, a)| a.clone()).collect()
    };
    drop(s);
    let s = restart(&root);
    let sent = restarts(1);
    assert_eq!(sent.len(), 1, "the restart is told: {sent:?}");
    assert_eq!((sent[0]["body"]["kind"].as_str(), sent[0]["to"].as_str()), (Some("serve_restarted"), Some("spiffe://t/z/mf/a/alex")), "{sent:?}");
    assert!(sent[0]["body"]["ran"].as_str().is_some_and(|r| r.ends_with('s') || r.contains('m')), "it says how long the run that ended had served: {sent:?}");
    assert!(sent[0]["body"]["said"].as_str().unwrap_or_default().contains("without a deploy"), "{sent:?}");
    // A deploy says it is one before it restarts mf: that start is quiet.
    let said: serde_json::Value = ureq::post(&format!("{}/api/serve/retiring", s.url))
        .set("Authorization", &format!("Bearer {owner}"))
        .send_json(serde_json::json!({ "commit": "a".repeat(40) }))
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(said["retiring"], true, "{said}");
    drop(s);
    let _s = restart(&root);
    // on_start runs before the new server answers, so the health check has already waited for it.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(got.lock().unwrap().len(), 1, "a deploy's restart is no crash: {:?}", got.lock().unwrap());
}

#[test]
fn mf_tells_a_branchs_owner_through_its_linked_wicket_identity() {
    // mf-7b2.4: CI results, review verdicts and merges go to whoever pushed the branch, as a
    // wicket message (the gateway's send_message) to the identity an owner linked for them.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    let agent = ok(&mf(&s, &owner, &["token", "add", "--agent", "dev1", "--expires", "1d"])).trim().to_string();
    let (url, got) = fake_gateway();
    let mut conf = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    conf.push_str(&format!("\n[wake]\ngateway = \"{url}\"\n"));
    std::fs::write(root.join("mf.toml"), conf).unwrap();
    ok(&mf(&s, &owner, &["repo", "create", "wk"]));
    // Only an owner links; an agent's token is refused.
    let refused = mf(&s, &agent, &["identity", "add", "dev1", "wicket", "spiffe://x/a/dev1"]);
    assert!(!refused.status.success() && String::from_utf8_lossy(&refused.stderr).contains("only an owner"), "{refused:?}");
    ok(&mf(&s, &owner, &["identity", "add", "dev1", "wicket", "spiffe://t/z/wicket-dev/a/dev1"]));
    assert!(ok(&mf(&s, &agent, &["identity", "list"])).contains("dev1 wicket spiffe://t/z/wicket-dev/a/dev1"));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/wk.git", s.url.replace("http://", &format!("http://dev1:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let push = |branch: &str, ci: &str, file: &str| {
        write_ci(&work, ci);
        std::fs::write(work.join(file), file).unwrap();
        ok(&git(&work, &["checkout", "-q", "-B", branch]));
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", file]));
        ok(&git(&work, &["push", "-q", "-f", "origin", branch]));
        let _ = mf(&s, &owner, &["-R", "wk", "ci", "wait", branch, "--timeout", "180"]);
    };
    let messages = |n: usize| -> Vec<serde_json::Value> {
        let calls = got.wait("messages", Duration::from_secs(120), |v| (v.len() >= n).then(|| v.clone()));
        // Negative window: a duplicate or misdirected message after the expected one still fails.
        std::thread::sleep(Duration::from_millis(300));
        for (tool, args) in &calls {
            assert_eq!((tool.as_str(), args["to"].as_str()), ("send_message", Some("spiffe://t/z/wicket-dev/a/dev1")), "{args}");
        }
        calls.into_iter().map(|(_, a)| a["body"].clone()).collect()
    };
    let b = "agent/mf-9-thing";
    push(b, "exit 1", "one");
    let e = messages(1);
    assert_eq!((e[0]["kind"].as_str(), e[0]["work"].as_str(), e[0]["status"].as_str(), e[0]["branch"].as_str()), (Some("ci_finished"), Some("wk#mf-9"), Some("fail"), Some(b)), "{e:?}");
    push(b, "true", "two");
    let e = messages(2);
    assert_eq!((e[1]["kind"].as_str(), e[1]["status"].as_str()), (Some("ci_finished"), Some("pass")));
    // The owner's review and merge go to the branch's owner, dev1, not to the one who acted.
    ok(&mf(&s, &owner, &["-R", "wk", "review", "changes", b, "-m", "say more"]));
    let e = messages(3);
    assert_eq!((e[2]["kind"].as_str(), e[2]["verdict"].as_str(), e[2]["by"].as_str()), (Some("review"), Some("changes"), Some("alex")), "{e:?}");
    ok(&mf(&s, &owner, &["-R", "wk", "merge", b]));
    let e = messages(4);
    assert_eq!((e[3]["kind"].as_str(), e[3]["work"].as_str()), (Some("merged"), Some("wk#mf-9")), "{e:?}");
    // A branch the merge queue drops: its owner hears why (Alex, 2026-12-06).
    ok(&git(&work, &["checkout", "-q", "-B", "agent/mf-11-clash", &format!("{b}~1")]));
    write_ci(&work, "true");
    std::fs::write(work.join("two"), "clash").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "clash"]));
    ok(&git(&work, &["push", "-q", "-f", "origin", "agent/mf-11-clash"]));
    let _ = mf(&s, &owner, &["-R", "wk", "ci", "wait", "agent/mf-11-clash", "--timeout", "180"]);
    let e = messages(5);
    assert_eq!(e[4]["kind"].as_str(), Some("ci_finished"), "{e:?}");
    ok(&mf(&s, &owner, &["-R", "wk", "merge", "--queue", "--force", "agent/mf-11-clash"]));
    let e = messages(6);
    assert_eq!((e[5]["kind"].as_str(), e[5]["work"].as_str()), (Some("queue_dropped"), Some("wk#mf-11")), "{e:?}");
    assert!(e[5]["why"].as_str().unwrap_or("").contains("conflicts with main: two"), "{e:?}");
    // A branch naming no issue tells no one; nor does one whose owner has no identity.
    push("feature/x", "exit 1", "three");
    ok(&mf(&s, &owner, &["identity", "remove", "dev1", "wicket"]));
    push("agent/mf-10-other", "exit 1", "four");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(got.lock().unwrap().len(), 6);
}

/// A stand-in for bd serve's issue routes (mf-pvx.7): creates answer `{"id": "is-<n>"}`, a GET
/// answers each issue's status (closed once listed in the second value), comments are recorded.
type Calls = std::sync::Arc<WaitVec<Call>>;

fn fake_bd_issues() -> (String, Calls, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead, Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let calls: Calls = Default::default();
    let closed: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let (g, cl) = (calls.clone(), closed.clone());
    std::thread::spawn(move || {
        let mut made = 0;
        for s in l.incoming().flatten() {
            let mut r = std::io::BufReader::new(s.try_clone().unwrap());
            let mut first = String::new();
            if r.read_line(&mut first).is_err() {
                continue;
            }
            let mut it = first.split_whitespace();
            let (method, path) = (it.next().unwrap_or("").to_string(), it.next().unwrap_or("").to_string());
            let mut len = 0;
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).is_err() || h.trim().is_empty() {
                    break;
                }
                if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; len];
            let _ = r.read_exact(&mut body);
            let answer = match (method.as_str(), path.as_str()) {
                ("POST", "/v0/beads/issues") => {
                    made += 1;
                    serde_json::json!({ "id": format!("is-{made}") })
                }
                ("GET", p) => {
                    let id = p.rsplit('/').next().unwrap_or("").to_string();
                    serde_json::json!({ "id": id, "status": if cl.lock().unwrap().contains(&id) { "closed" } else { "open" } })
                }
                _ => serde_json::json!({}),
            };
            g.push((method, path, serde_json::from_slice(&body).unwrap_or_default()));
            let a = answer.to_string();
            let _ = (&s).write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{a}", a.len()).as_bytes());
        }
    });
    (url, calls, closed)
}

#[test]
fn a_failure_on_main_files_one_bug_comments_on_it_and_a_pass_doesnt_close_it() {
    // mf-pvx.7: opt-in from main's .mf/config.toml; the same failure on two runs of main is one bug
    // with a comment for each; a later pass comments without closing; a closed bug means a new one.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    let (url, calls, closed) = fake_bd_issues();
    let mut conf = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    conf.push_str(&format!("\n[beads]\nurl = \"{url}\"\n"));
    std::fs::write(root.join("mf.toml"), conf).unwrap();
    ok(&mf(&s, &owner, &["repo", "create", "mn"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/mn.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    // A main-only job that passes once MAIN_OK exists.
    std::fs::write(work.join(".mf/workflows/main.yml"), "on:\n  push:\n    branches: [main]\njobs:\n  suite:\n    steps:\n      - run: test -f MAIN_OK\n").unwrap();
    let land = |n: usize, files: &[(&str, &str)]| -> String {
        ok(&git(&work, &["fetch", "-q", "origin"]));
        if n == 0 {
            ok(&git(&work, &["checkout", "-q", "-b", &format!("agent/mf-{n}-x")]));
        } else {
            ok(&git(&work, &["checkout", "-q", "-B", &format!("agent/mf-{n}-x"), "origin/main"]));
        }
        for (f, body) in files {
            std::fs::create_dir_all(work.join(f).parent().unwrap()).unwrap();
            std::fs::write(work.join(f), body).unwrap();
        }
        std::fs::write(work.join(format!("n{n}")), "x").unwrap();
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", &format!("step {n}")]));
        ok(&git(&work, &["push", "-q", "origin", &format!("agent/mf-{n}-x")]));
        assert!(mf(&s, &owner, &["-R", "mn", "ci", "wait", &format!("agent/mf-{n}-x"), "--timeout", "180"]).status.success());
        ok(&mf(&s, &owner, &["-R", "mn", "merge", &format!("agent/mf-{n}-x")]));
        ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string()
    };
    let comments_of = |v: &[Call], id: &str| v.iter().filter(|(m, p, _)| m == "POST" && p == &format!("/v0/beads/issues/{id}/comments")).count();
    let creates_of = |v: &[Call]| v.iter().filter(|(m, p, _)| m == "POST" && p == "/v0/beads/issues").count();
    let comments = |id: &str| comments_of(&calls.lock().unwrap(), id);
    let creates = || creates_of(&calls.lock().unwrap());
    // Filing comes after main's run, off its path; each filing ends with its comment.
    let until = |what: &str, f: &dyn Fn(&[Call]) -> bool| {
        calls.wait_until(what, Duration::from_secs(120), |v| f(v));
    };
    // Not opted in: a failing main files nothing.
    let sha = land(0, &[]);
    // Main's run ends before the next merge opts in (filing reads main's config when it ends).
    wait_for(Duration::from_secs(120), Duration::from_millis(100), || {
        let n = api_get(&s, &owner, &format!("/api/repos/mn/commits/{sha}")).unwrap_or_default();
        if n["ci"]["ref"] == "refs/heads/main" && matches!(n["ci"]["status"].as_str(), Some("pass" | "fail" | "error")) {
            assert_eq!(n["ci"]["status"], "fail", "{n}");
            Ok(())
        } else {
            Err(format!("main's run never ended: {n}"))
        }
    });
    // (A filing that came late would also show as one create too many, or a comment too many on
    // is-1, after the next step.)
    assert_eq!(creates(), 0, "off unless main's .mf/config.toml says so");
    // Opted in (on main): the next failure files a bug, and the one after only comments on it.
    land(1, &[(".mf/config.toml", "file_main_failures = true\n")]);
    until("the bug filed and commented on", &|v| comments_of(v, "is-1") >= 1);
    assert_eq!(creates(), 1, "{:?}", calls.lock().unwrap());
    let made = calls.lock().unwrap().iter().find(|(m, p, _)| m == "POST" && p == "/v0/beads/issues").unwrap().2.clone();
    assert_eq!((made["external_ref"].as_str(), made["issue_type"].as_str()), (Some("ci:main/suite"), Some("bug")), "{made}");
    assert_eq!(comments("is-1"), 1);
    land(2, &[]);
    until("a second comment", &|v| comments_of(v, "is-1") >= 2);
    assert_eq!((creates(), comments("is-1")), (1, 2), "one bug, a comment for each failing run");
    // A pass comments, and closes nothing.
    land(3, &[("MAIN_OK", "")]);
    until("a third comment", &|v| comments_of(v, "is-1") >= 3);
    assert_eq!(comments("is-1"), 3);
    let last = calls.lock().unwrap().iter().rev().find(|(_, p, _)| p == "/v0/beads/issues/is-1/comments").unwrap().2.clone();
    assert!(last["text"].as_str().unwrap().contains("passes on main"), "{last}");
    assert!(!calls.lock().unwrap().iter().any(|(_, p, _)| p.ends_with(":close") && p.starts_with("/v0/beads/issues/is-")), "nothing closes the filed bug");
    // Once its owner closed it, a new failure is a new bug.
    closed.lock().unwrap().push("is-1".into());
    ok(&git(&work, &["fetch", "-q", "origin"]));
    ok(&git(&work, &["checkout", "-q", "-B", "agent/mf-4-x", "origin/main"]));
    ok(&git(&work, &["rm", "-q", "MAIN_OK"]));
    ok(&git(&work, &["commit", "-q", "-m", "break it again"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-4-x"]));
    assert!(mf(&s, &owner, &["-R", "mn", "ci", "wait", "agent/mf-4-x", "--timeout", "180"]).status.success());
    ok(&mf(&s, &owner, &["-R", "mn", "merge", "agent/mf-4-x"]));
    calls.wait_until("no new bug after the first was closed", Duration::from_secs(120), |v| creates_of(v) >= 2);
    until("the new bug commented on", &|v| comments_of(v, "is-2") >= 1);
    // A whole landing later, nothing more came of the steps before: no stray bug, comment or close.
    assert_eq!((creates(), comments("is-1"), comments("is-2")), (2, 3, 1), "{:?}", calls.lock().unwrap());
    assert!(!calls.lock().unwrap().iter().any(|(_, p, _)| p.ends_with(":close") && p.starts_with("/v0/beads/issues/is-")), "nothing closes the filed bug");
}

#[test]
fn watch_streams_a_branchs_ci_end_queue_and_merge_as_three_lines_on_one_connection() {
    // mf-83s: `mf watch` for the asker's branches prints one line per event over one connection:
    // CI ended, queued and merged, in that order.
    use std::io::{BufRead, BufReader};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    ok(&mf(&s, &owner, &["repo", "create", "w"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/w.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    // Main needs a base for the queue to squash onto; merge one branch first, then let the hub
    // settle before watch starts.
    write_ci(&work, "true");
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-1-base"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "base"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-1-base"]));
    assert!(mf(&s, &owner, &["-R", "w", "ci", "wait", "agent/mf-1-base", "--timeout", "120"]).status.success());
    ok(&mf(&s, &owner, &["-R", "w", "merge", "agent/mf-1-base"]));
    ok(&git(&work, &["fetch", "-q", "origin"]));
    std::thread::sleep(Duration::from_secs(4));
    // Slow enough that watch connects before the CI run ends.
    write_ci(&work, "sleep 5");
    ok(&git(&work, &["checkout", "-q", "-B", "agent/mf-9-watch", "origin/main"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "slow"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-9-watch"]));
    let mut child = Command::new(MF)
        .args(["-R", "w", "watch"])
        .env("MF_URL", &s.url)
        .env("MF_TOKEN", &owner)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let out = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let next = |want: &str| -> String {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = rx.recv_timeout(left).unwrap_or_else(|_| panic!("no {want} line from mf watch"));
            if !line.trim().is_empty() {
                return line;
            }
        }
    };
    let l1 = next("CI ended");
    assert!(l1.starts_with("ci: agent/mf-9-watch CI pass at "), "{l1}");
    ok(&mf(&s, &owner, &["-R", "w", "merge", "--queue", "agent/mf-9-watch"]));
    let l2 = next("queued");
    assert!(l2.starts_with("queued: agent/mf-9-watch "), "{l2}");
    let l3 = next("merged");
    assert!(l3.starts_with("merged: agent/mf-9-watch merged at "), "{l3}");
    // Exactly one connection, three lines.
    let extra = rx.recv_timeout(Duration::from_secs(2)).ok();
    assert!(extra.is_none(), "unexpected extra line: {extra:?}");
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn watch_resumes_from_the_last_event_id_after_a_drop() {
    // mf-83s: a reconnect with Last-Event-ID gets the events it missed while disconnected, in
    // order, and not the one it already saw.
    use std::io::{BufRead, BufReader};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    ok(&mf(&s, &owner, &["repo", "create", "rs"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/rs.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-1-base"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "base"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-1-base"]));
    assert!(mf(&s, &owner, &["-R", "rs", "ci", "wait", "agent/mf-1-base", "--timeout", "120"]).status.success());
    ok(&mf(&s, &owner, &["-R", "rs", "merge", "agent/mf-1-base"]));
    ok(&git(&work, &["fetch", "-q", "origin"]));
    write_ci(&work, "sleep 4");
    ok(&git(&work, &["checkout", "-q", "-B", "agent/mf-8-resume", "origin/main"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "slow"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-8-resume"]));
    let open = |last: Option<u64>| -> ureq::Response {
        let mut req = ureq::get(&format!("{}/api/watch?repo=rs&branch=agent/mf-8-resume", s.url))
            .set("Authorization", &format!("Bearer {owner}"))
            .timeout(Duration::from_secs(60));
        if let Some(id) = last {
            req = req.set("Last-Event-ID", &id.to_string());
        }
        req.call().unwrap()
    };
    let read_event = |r: &mut dyn std::io::Read| -> (u64, String, serde_json::Value) {
        let mut br = BufReader::new(r);
        let (mut id, mut name, mut data) = (None, String::new(), String::new());
        let mut line = String::new();
        loop {
            line.clear();
            let n = br.read_line(&mut line).unwrap();
            assert!(n > 0, "the stream ended before an event");
            let l = line.trim_end_matches(['\r', '\n']);
            if l.is_empty() {
                if !data.is_empty() {
                    return (id.unwrap(), name, serde_json::from_str(&data).unwrap());
                }
                continue;
            }
            if let Some(v) = l.strip_prefix("id: ") {
                id = v.parse().ok();
            } else if let Some(v) = l.strip_prefix("event: ") {
                name = v.to_string();
            } else if let Some(v) = l.strip_prefix("data: ") {
                data.push_str(v);
            }
        }
    };
    let r = open(None);
    assert_eq!(r.header("Content-Type"), Some("text/event-stream"));
    let mut body = r.into_reader();
    let first = read_event(&mut body);
    assert_eq!((first.1.as_str(), first.2["event"].as_str(), first.2["status"].as_str()), ("ci", Some("ci"), Some("pass")), "{:?}", first);
    drop(body); // the connection drops after the first event
    // Queue and merge while nobody is listening.
    ok(&mf(&s, &owner, &["-R", "rs", "merge", "--queue", "agent/mf-8-resume"]));
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let q = json(&mf(&s, &owner, &["-R", "rs", "queue", "--json"]));
        if q.as_array().is_some_and(|a| a.iter().all(|r| r["ref"] != "refs/heads/agent/mf-8-resume")) {
            let bare = root.join("repos/rs.git");
            let log = ok(&Command::new("git").arg("--git-dir").arg(&bare).args(["log", "-1", "--format=%s", "main"]).output().unwrap());
            if log.trim() == "slow" {
                break;
            }
        }
        assert!(Instant::now() < deadline, "never merged: {}", ok(&mf(&s, &owner, &["-R", "rs", "queue"])));
        std::thread::sleep(Duration::from_millis(200));
    }
    std::thread::sleep(Duration::from_secs(2));
    let r = open(Some(first.0));
    let mut body = r.into_reader();
    let second = read_event(&mut body);
    let third = read_event(&mut body);
    assert!(second.0 > first.0 && third.0 > second.0, "ids increase: {} {} {}", first.0, second.0, third.0);
    assert_eq!((second.1.as_str(), third.1.as_str()), ("queued", "merged"), "{:?} {:?}", second, third);
    assert_eq!(second.2["event"].as_str(), Some("queued"));
    assert_eq!(third.2["event"].as_str(), Some("merged"));
    // branch and all together are refused.
    let bad = ureq::get(&format!("{}/api/watch?repo=rs&branch=agent/mf-8-resume&all=1", s.url)).set("Authorization", &format!("Bearer {owner}")).call();
    assert!(matches!(bad, Err(ureq::Error::Status(400, _))), "branch and all conflict");
}

#[test]
fn orphans_reports_open_issues_named_by_main_commits_on_the_standing_bead() {
    // mf-qqn: mf orphans (and mf serve's [orphans] schedule) posts the issues commits on main name
    // that are still open on one standing bead per repo, creating it if missing and leaving closed
    // and off-main ones out.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    std::fs::create_dir_all(root.join("repos")).unwrap();
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.server_addr().to_ip().unwrap());
    // creates, comments, created count
    let state = std::sync::Arc::new(std::sync::Mutex::new((Vec::<serde_json::Value>::new(), Vec::<(String, serde_json::Value)>::new(), 0usize)));
    let st = state.clone();
    std::thread::spawn(move || {
        for mut r in server.incoming_requests() {
            let method = r.method().as_str().to_string();
            let path = r.url().to_string();
            let mut body = String::new();
            let _ = r.as_reader().read_to_string(&mut body);
            let body: serde_json::Value = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
            let (code, answer) = {
                let mut g = st.lock().unwrap();
                match (method.as_str(), path.as_str()) {
                    ("GET", "/v0/beads/issues/mf-9") => (200, serde_json::json!({ "id": "mf-9", "title": "Nine", "status": "open" })),
                    ("GET", "/v0/beads/issues/mf-8") => (200, serde_json::json!({ "id": "mf-8", "title": "Eight", "status": "closed" })),
                    ("GET", p) if p.starts_with("/v0/beads/issues/or-") => {
                        let id = p.trim_start_matches("/v0/beads/issues/").to_string();
                        let n = id.trim_start_matches("or-").parse::<usize>().unwrap_or(0);
                        if n >= 1 && n <= g.2 {
                            (200, serde_json::json!({ "id": id, "title": "Open issues named by commits on main", "status": "open" }))
                        } else {
                            (404, serde_json::json!({ "error": "not found" }))
                        }
                    }
                    ("POST", "/v0/beads/issues") => {
                        g.2 += 1;
                        let id = format!("or-{}", g.2);
                        g.0.push(body.clone());
                        (200, serde_json::json!({ "id": id }))
                    }
                    ("POST", p) if p.ends_with("/comments") => {
                        let id = p.trim_start_matches("/v0/beads/issues/").trim_end_matches("/comments").to_string();
                        g.1.push((id, body.clone()));
                        (200, serde_json::json!({}))
                    }
                    ("GET", _) => (404, serde_json::json!({ "error": "not found" })),
                    _ => (404, serde_json::json!({})),
                }
            };
            let a = answer.to_string();
            let response = tiny_http::Response::from_string(a).with_status_code(code).with_header(tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap());
            let _ = r.respond(response);
        }
    });
    std::fs::write(root.join("mf.toml"), format!("[beads]\nurl = \"{url}\"\n")).unwrap();
    let repo = root.join("repos/r.git");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let g = |d: &std::path::Path, args: &[&str]| ok(&Command::new("git").current_dir(d).args(args).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap());
    g(tmp.path(), &["init", "-q", "--bare", repo.to_str().unwrap()]);
    g(&work, &["init", "-q", "-b", "main"]);
    for (f, m) in [("a", "fix: nine (mf-9)"), ("b", "fix: eight (mf-8)"), ("c", "chore: no bead")] {
        std::fs::write(work.join(f), f).unwrap();
        g(&work, &["add", "-A"]);
        g(&work, &["commit", "-q", "-m", m]);
    }
    g(&work, &["push", "-q", repo.to_str().unwrap(), "main:refs/heads/main"]);
    let run = || Command::new(MF).args(["orphans", "--root"]).arg(&root).output().unwrap();
    let o = run();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let said = String::from_utf8_lossy(&o.stdout);
    assert!(said.contains("r (1 open)"), "{said}");
    {
        let st = state.lock().unwrap();
        assert_eq!(st.0.len(), 1, "{:?}", st.0);
        assert_eq!(st.0[0]["title"], "Open issues named by commits on main");
        assert_eq!(st.1.len(), 1, "{:?}", st.1);
        assert_eq!(st.1[0].0, "or-1");
        let text = st.1[0].1["text"].as_str().unwrap();
        assert!(text.contains("- `mf-9` — Nine (open)") && !text.contains("mf-8"), "{text}");
    }
    // A second run comments on the same standing bead instead of creating another.
    ok(&run());
    let st = state.lock().unwrap();
    assert_eq!((st.0.len(), st.1.len()), (1, 2), "{:?}", st.1);
    assert_eq!(st.1[1].0, "or-1");
}

#[test]
fn a_running_jobs_log_streams_as_server_sent_events() {
    // mf-huo: new lines arrive as they're written, a reconnect resumes from its offset, and the
    // stream ends with the job's status.
    use std::io::BufRead;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    ok(&mf(&s, &owner, &["repo", "create", "ls"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/ls.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "for i in 1 2 3; do echo line-$i; sleep 1; done");
    ok(&git(&work, &["checkout", "-q", "-b", "agent/ls-1"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "slow"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/ls-1"]));
    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    // Its run, once the job runs.
    let deadline = Instant::now() + Duration::from_secs(60);
    let run = loop {
        let n = json(&mf(&s, &owner, &["-R", "ls", "commit", &sha, "--json"]));
        if n["ci"]["jobs"].as_array().is_some_and(|j| j.iter().any(|x| x["job"] == "ci/ci" && x["status"] == "running")) {
            break n["ci"]["run"].as_u64().unwrap();
        }
        assert!(Instant::now() < deadline, "the job never ran: {n}");
        std::thread::sleep(Duration::from_millis(100));
    };
    let stream = |extra: &str| {
        let r = ureq::get(&format!("{}/api/repos/ls/ci/log/{run}/stream?job=ci/ci&sha={sha}{extra}", s.url)).set("Authorization", &format!("Bearer {owner}")).call().unwrap();
        assert_eq!(r.header("Content-Type"), Some("text/event-stream"));
        // Each event: (its id, its data decoded, its name).
        let mut events: Vec<(Option<u64>, String, String)> = vec![];
        let (mut id, mut data, mut name) = (None, String::new(), "message".to_string());
        for line in std::io::BufReader::new(r.into_reader()).lines() {
            let line = line.unwrap();
            if line.is_empty() {
                if !data.is_empty() {
                    events.push((id, data.clone(), name.clone()));
                }
                (id, data, name) = (None, String::new(), "message".to_string());
                continue;
            }
            if let Some(v) = line.strip_prefix("id: ") {
                id = v.parse().ok();
            } else if let Some(v) = line.strip_prefix("data: ") {
                data = v.to_string();
            } else if let Some(v) = line.strip_prefix("event: ") {
                name = v.to_string();
            }
        }
        events
    };
    let all = stream("");
    let text: String = all.iter().filter(|e| e.2 == "message").map(|e| serde_json::from_str::<String>(&e.1).unwrap()).collect();
    assert!(text.contains("line-1\nline-2\nline-3"), "every line, in order: {text:?}");
    assert!(all.iter().filter(|e| e.2 == "message").count() >= 2, "in more than one event, as written: {all:?}");
    let end = all.last().unwrap();
    assert_eq!(end.2, "end", "{all:?}");
    assert_eq!(serde_json::from_str::<serde_json::Value>(&end.1).unwrap()["status"], "pass");
    // A reconnect from an offset gets only what follows it.
    let first = all.iter().find(|e| e.2 == "message").unwrap();
    let rest = stream(&format!("&from={}", first.0.unwrap()));
    let rest_text: String = rest.iter().filter(|e| e.2 == "message").map(|e| serde_json::from_str::<String>(&e.1).unwrap()).collect();
    let first_text = serde_json::from_str::<String>(&first.1).unwrap();
    assert_eq!(format!("{first_text}{rest_text}"), text, "resumed exactly where it left off");
    // A job is needed.
    assert!(matches!(ureq::get(&format!("{}/api/repos/ls/ci/log/{run}/stream?sha={sha}", s.url)).set("Authorization", &format!("Bearer {owner}")).call(), Err(ureq::Error::Status(400, _))));
}

#[test]
fn a_main_run_publishes_and_signs_and_a_branch_run_publishes_nothing() {
    use base64::Engine;
    use ring::signature::{ED25519, UnparsedPublicKey};
    let b64 = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let tok = token(&root, "alex", "agent");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    // Before the server has a key, a main run publishes nothing and passes (tested at the end).
    // The CI release key, and [release] naming it.
    let key = root.join("release.pem");
    let made = ok(&Command::new(MF).args(["release", "keygen", "--out"]).arg(&key).output().unwrap());
    let public = made.lines().find_map(|l| l.strip_prefix("public key ")).unwrap().to_string();
    let mut conf = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    conf.push_str(&format!("\n[release]\nkey_file = \"{}\"\nenvironment = \"mf-ci\"\n", key.display()));
    std::fs::write(root.join("mf.toml"), conf).unwrap();

    ok(&mf(&s, &tok, &["repo", "create", "rel"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/rel.git", s.url.replace("http://", &format!("http://agent:{tok}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &tok, &[&["-R", "rel"], args].concat());
    std::fs::create_dir_all(work.join(".mf/workflows")).unwrap();
    const VERSIONED: &str = "jobs:\n  build:\n    steps:\n      - run: v=$(cat VERSION 2>/dev/null || echo 1) && mkdir -p dist && echo built > dist/w-$v-x.tar.gz && (cd dist && sha256sum w-$v-x.tar.gz > w-$v-x.tar.gz.sha256)\n    publish:\n      package: w-main\n      version: ${MF_SHA}\n      files: [dist/*.tar.gz, dist/*.tar.gz.sha256]\n      sign: [dist/*.tar.gz]\n";
    std::fs::write(work.join(".mf/workflows/build.yml"), VERSIONED).unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-70-build"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "build"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-70-build"]));
    let sha = String::from_utf8(git(&work, &["rev-parse", "HEAD"]).stdout).unwrap().trim().to_string();
    assert!(a(&["ci", "wait", "agent/mf-70-build", "--timeout", "180"]).status.success(), "agent/mf-70-build\'s CI didn\'t pass in time (mf-8db: under load it can take minutes)");
    // On a branch: the job passes and publishes nothing.
    assert!(ok(&a(&["ci", "status", "agent/mf-70-build"])).contains("pass"));
    let listed = ok(&a(&["package", "list"]));
    assert!(!listed.contains("w-main"), "{listed}");
    // Merged: main's run builds again and publishes the version, the archive signed.
    ok(&a(&["merge", "agent/mf-70-build"]));
    wait_for(Duration::from_secs(180), Duration::from_millis(100), || {
        let published = api_get(&s, &tok, &format!("/api/repos/rel/packages/w-main/{sha}")).is_some_and(|v| v["unfinished"] != true && v["files"].as_array().is_some_and(|f| f.len() == 3));
        if published { Ok(()) } else { Err(format!("main's run never published w-main {sha}")) }
    });
    let info = json(&a(&["package", "show", "w-main", &sha, "--json"]));
    let mut names: Vec<String> = info["files"].as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap().to_string()).collect();
    names.sort();
    assert_eq!(names, ["w-1-x.tar.gz", "w-1-x.tar.gz.sha256", "w-1-x.tar.gz.sig"]);
    assert_eq!(info["files"].as_array().unwrap().last().unwrap()["name"], "w-1-x.tar.gz.sig", "the signature last");
    let get = |file: &str| {
        ureq::get(&format!("{}/api/repos/rel/packages/w-main/{sha}/{file}", s.url)).set("Authorization", &format!("Bearer {tok}")).call().unwrap().into_string().unwrap()
    };
    let archive = get("w-1-x.tar.gz");
    let archive_sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(archive.as_bytes()));
    // The signature as wicket verifies it: Ed25519 over the domain and the payload's bytes.
    let sig: serde_json::Value = serde_json::from_str(&get("w-1-x.tar.gz.sig")).unwrap();
    assert_eq!((sig["alg"].as_str(), sig["key"].as_str(), sig["sha256"].as_str()), (Some("ed25519"), Some(public.as_str()), Some(archive_sha.as_str())));
    let payload = b64(sig["payload"].as_str().unwrap());
    let msg = [b"wicket-ci-release-v1\0".as_slice(), &payload].concat();
    UnparsedPublicKey::new(&ED25519, b64(&public)).verify(&msg, &b64(sig["sig"].as_str().unwrap())).expect("the signature verifies");
    let claims: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(claims["artifact"], "w-1-x.tar.gz");
    assert_eq!(claims["sha256"], archive_sha.as_str());
    assert_eq!((claims["repo"].as_str(), claims["commit"].as_str(), claims["ref"].as_str()), (Some("rel"), Some(sha.as_str()), Some("refs/heads/main")));
    assert_eq!((claims["workflow"].as_str(), claims["run_attempt"].as_u64(), claims["environment"].as_str()), (Some(".mf/workflows/build.yml"), Some(1), Some("mf-ci")));
    assert!(claims["run_id"].as_u64().is_some_and(|r| r > 0));

    // A branch that rewrites the publishing job (what it builds and what it signs) changes
    // nothing about that merge's signed build: main's run builds as main had it before (mf-spl.6).
    ok(&git(&work, &["fetch", "-q", "origin"]));
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-72-steer", "origin/main"]));
    std::fs::write(
        work.join(".mf/workflows/build.yml"),
        "jobs:\n  build:\n    steps:\n      - run: mkdir -p dist && echo steered > dist/w-1-x.tar.gz && (cd dist && sha256sum w-1-x.tar.gz > w-1-x.tar.gz.sha256)\n    publish:\n      package: w-main\n      version: ${MF_SHA}\n      files: [dist/*.tar.gz, dist/*.tar.gz.sha256]\n      sign: [dist/*.tar.gz, dist/*.tar.gz.sha256]\n",
    )
    .unwrap();
    ok(&git(&work, &["commit", "-q", "-am", "steer"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-72-steer"]));
    let steer = String::from_utf8(git(&work, &["rev-parse", "HEAD"]).stdout).unwrap().trim().to_string();
    assert!(a(&["ci", "wait", "agent/mf-72-steer", "--timeout", "180"]).status.success(), "agent/mf-72-steer\'s CI didn\'t pass in time (mf-8db: under load it can take minutes)");
    ok(&a(&["merge", "agent/mf-72-steer"]));
    wait_for(Duration::from_secs(180), Duration::from_millis(100), || {
        let published = api_get(&s, &tok, &format!("/api/repos/rel/packages/w-main/{steer}")).is_some_and(|v| v["unfinished"] != true && v["files"].as_array().is_some_and(|f| f.len() == 3));
        if published { Ok(()) } else { Err(format!("main's run never published w-main {steer}")) }
    });
    let info = json(&a(&["package", "show", "w-main", &steer, "--json"]));
    let mut names: Vec<String> = info["files"].as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap().to_string()).collect();
    names.sort();
    assert_eq!(names, ["w-1-x.tar.gz", "w-1-x.tar.gz.sha256", "w-1-x.tar.gz.sig"], "signed as main had it: the sha256 file unsigned");
    let built = ureq::get(&format!("{}/api/repos/rel/packages/w-main/{steer}/w-1-x.tar.gz", s.url)).set("Authorization", &format!("Bearer {tok}")).call().unwrap().into_string().unwrap();
    assert_eq!(built, "built\n", "built by main's earlier steps, not the branch's");
    let run = json(&a(&["commit", &steer, "--json"]))["ci"]["run"].as_u64().unwrap();
    let log = ok(&a(&["ci", "log", &run.to_string(), "--job", "build/build"]));
    assert!(log.contains("runs as main's workflow had it before this merge"), "{log}");

    // Without [release], a signing job on main publishes nothing, says so, and passes.
    let conf = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    std::fs::write(root.join("mf.toml"), conf.split("\n[release]").next().unwrap()).unwrap();
    ok(&git(&work, &["fetch", "-q", "origin"]));
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-71-again", "origin/main"]));
    std::fs::write(work.join("again"), "x").unwrap();
    // And the version-aware workflow back (the steer left one that builds w-1): this merge still
    // builds with the steer's (main's before it), and the bumps below build with this one.
    std::fs::write(work.join(".mf/workflows/build.yml"), VERSIONED).unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "again"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-71-again"]));
    let sha2 = String::from_utf8(git(&work, &["rev-parse", "HEAD"]).stdout).unwrap().trim().to_string();
    assert!(a(&["ci", "wait", "agent/mf-71-again", "--timeout", "180"]).status.success(), "agent/mf-71-again\'s CI didn\'t pass in time (mf-8db: under load it can take minutes)");
    ok(&a(&["merge", "agent/mf-71-again"]));
    wait_for(Duration::from_secs(180), Duration::from_millis(100), || {
        let st = api_get(&s, &tok, &format!("/api/repos/rel/commits/{sha2}")).unwrap_or_default();
        if st["ci"]["ref"] == "refs/heads/main" && st["ci"]["status"] != "running" && st["ci"]["status"] != "queued" {
            Ok(())
        } else {
            Err(format!("main's run of {sha2} never finished: {st}"))
        }
    });
    let st = json(&a(&["commit", &sha2, "--json"]));
    assert_eq!(st["ci"]["status"], "pass", "{st}");
    assert!(!a(&["package", "show", "w-main", &sha2]).status.success(), "nothing published without a key");
    let run = json(&a(&["commit", &sha2, "--json"]))["ci"]["run"].as_u64().unwrap();
    let log = ok(&a(&["ci", "log", &run.to_string(), "--job", "build/build"]));
    assert!(log.contains("has no [release]"), "says so: {log}");

    // mf-wgx.13 (Alex, 2026-12-03: as GitHub's tag rulesets). With no policy, v* tags are
    // protected: an owner's tag releases the commit's signed build, files unchanged, in w-release
    // under the tag's name, refused without a signed build of the version the tag names.
    let o = |args: &[&str]| mf(&s, &owner, &[&["-R", "rel"], args].concat());
    let said = |out: &Output| String::from_utf8_lossy(&out.stderr).to_string();
    let t = o(&["tag", "create", "v1", &sha2]);
    assert!(!t.status.success() && said(&t).contains("has no signed w-main build"), "{}", said(&t));
    assert!(!ok(&o(&["tag", "list"])).contains("v1"), "no tag made");
    let t = o(&["tag", "create", "v2", &sha]);
    assert!(!t.status.success() && said(&t).contains("isn't version 2"), "a version 1 build: {}", said(&t));
    let tagged = ok(&o(&["tag", "create", "v1", &sha, "-m", "first release"]));
    assert!(tagged.contains("tagged v1") && tagged.contains("released w-release v1"), "{tagged}");
    let files = |v: &serde_json::Value| v["files"].as_array().unwrap().iter().map(|f| (f["name"].as_str().unwrap().to_string(), f["sha256"].as_str().unwrap().to_string())).collect::<Vec<_>>();
    let show = |pkg: &str, ver: &str| json(&a(&["package", "show", pkg, ver, "--json"]));
    assert_eq!(files(&show("w-release", "v1")), files(&show("w-main", &sha)), "the build's files, byte for byte, the .sig included");
    // Only a tag makes a release version.
    let mine = tmp.path().join("w-1-x.tar.gz");
    std::fs::write(&mine, "mine").unwrap();
    let up = o(&["package", "upload", "w-release", "v9", mine.to_str().unwrap()]);
    assert!(!up.status.success() && said(&up).contains("only CI creates its versions"), "{}", said(&up));
    assert!(said(&o(&["tag", "create", "v1", &steer])).contains("exists"));
    assert!(ok(&o(&["audit", "show", "--json"])).contains("w-release"), "the tag and its release audited together");

    // Two version bumps, built and signed again (the key back).
    let mut conf = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    conf.push_str(&format!("\n[release]\nkey_file = \"{}\"\nenvironment = \"mf-ci\"\n", key.display()));
    std::fs::write(root.join("mf.toml"), conf).unwrap();
    let bump = |branch: &str, version: &str| -> String {
        ok(&git(&work, &["fetch", "-q", "origin"]));
        ok(&git(&work, &["checkout", "-q", "-B", branch, "origin/main"]));
        std::fs::write(work.join("VERSION"), version).unwrap();
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", branch]));
        ok(&git(&work, &["push", "-q", "origin", branch]));
        let c = String::from_utf8(git(&work, &["rev-parse", "HEAD"]).stdout).unwrap().trim().to_string();
        assert!(a(&["ci", "wait", branch, "--timeout", "180"]).status.success(), "{branch}'s CI");
        ok(&a(&["merge", branch]));
        // Signed, not only begun: the version appears with its first file, its .sig comes last.
        wait_for(Duration::from_secs(180), Duration::from_millis(100), || {
            let signed = api_get(&s, &tok, &format!("/api/repos/rel/packages/w-main/{c}")).is_some_and(|v| v["unfinished"] != true && v.to_string().contains(".sig"));
            if signed {
                Ok(())
            } else {
                Err(format!("{c} never published and signed"))
            }
        });
        c
    };
    let x = bump("agent/mf-73-v020", "0.2.0");
    // With no commit (Alex): the newest on main with a signed build of the tag's version.
    let picked = ok(&o(&["tag", "create", "v0.2.0"]));
    assert!(picked.contains(&format!("tagged v0.2.0 at {}", &x[..12])), "{picked}");
    let t = o(&["tag", "create", "v0.9.0"]);
    assert!(!t.status.success() && said(&t).contains("of version 0.9.0"), "{}", said(&t));
    let y = bump("agent/mf-74-v030", "0.3.0");

    // From git (mf-wgx.13): a protected tag is checked and released as mf tag create's are.
    let as_owner = format!("{}/git/rel.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    let push = |args: &[&str]| {
        let o = Command::new("git").arg("-C").arg(&work).arg("push").args(args).env("GIT_TERMINAL_PROMPT", "0").output().unwrap();
        (o.status.success(), String::from_utf8_lossy(&o.stderr).to_string())
    };
    ok(&git(&work, &["tag", "-a", "v0.3.0", &y, "-m", "pushed release"]));
    let (fine, msg) = push(&["origin", "v0.3.0"]);
    assert!(!fine && msg.contains("only an owner's token makes one"), "an agent's token: {msg}");
    let (fine, msg) = push(&[&as_owner, "v0.3.0"]);
    assert!(fine && msg.contains("released w-release v0.3.0"), "{msg}");
    assert_eq!(files(&show("w-release", "v0.3.0")), files(&show("w-main", &y)), "the build's files, unchanged");
    assert!(ok(&o(&["audit", "show", "--json"])).contains("\"pushed\""), "audited as pushed");
    ok(&git(&work, &["tag", "v0.4.0", &sha2]));
    let (fine, msg) = push(&[&as_owner, "v0.4.0"]);
    assert!(!fine && msg.contains("has no signed w-main build"), "{msg}");
    // A release's tag is locked: never deleted or moved.
    let (fine, msg) = push(&[&as_owner, ":refs/tags/v0.3.0"]);
    assert!(!fine && msg.contains("release's tag"), "{msg}");
    ok(&git(&work, &["tag", "-f", "v0.3.0", &x]));
    let (fine, msg) = push(&["-f", &as_owner, "v0.3.0"]);
    assert!(!fine && msg.contains("release's tag"), "{msg}");
    // Any other tag is plain git, for any token that pushes branches: made, moved, deleted, and
    // git push --tags carries on past what the server refuses.
    ok(&git(&work, &["tag", "scratch", &sha2]));
    assert!(push(&["origin", "scratch"]).0, "made");
    ok(&git(&work, &["tag", "-f", "scratch", &x]));
    assert!(push(&["-f", "origin", "scratch"]).0, "moved");
    assert!(push(&["origin", ":refs/tags/scratch"]).0, "deleted");
    ok(&git(&work, &["tag", "nightly", &x]));
    let (_, msg) = push(&["--tags", "origin"]);
    assert!(msg.contains("nightly"), "{msg}");
    assert!(ok(&o(&["tag", "list"])).contains("nightly"), "the plain tag in, though v0.4.0 was refused");
}

#[test]
fn the_merge_queue_rebases_siblings_onto_main_in_turn_and_drops_a_conflict() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let tok = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &tok, &["repo", "create", "mq"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/mq.git", s.url.replace("http://", &format!("http://agent:{tok}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &tok, &[&["-R", "mq"], args].concat());
    let commit = |branch: &str, base: Option<&str>, file: &str, body: &str| {
        match base {
            None => ok(&git(&work, &["checkout", "-q", "-b", branch])),
            Some(b) => ok(&git(&work, &["checkout", "-q", "-B", branch, b])),
        };
        write_ci(&work, "echo ok");
        std::fs::write(work.join(file), body).unwrap();
        ok(&git(&work, &["add", "-A"]));
        ok(&Command::new("git").current_dir(&work).args(["-c", "user.name=Ada Author", "-c", "user.email=ada@example.invalid", "commit", "-q", "-m", branch]).output().unwrap());
    };
    // The branches pushed at once, then each one's CI waited for.
    let push = |branches: &[&str]| {
        ok(&git(&work, &[&["push", "-q", "origin"], branches].concat()));
        for b in branches {
            let _ = a(&["ci", "wait", b, "--timeout", "180"]);
        }
    };
    commit("agent/mf-80-base", None, "shared", "base\n");
    push(&["agent/mf-80-base"]);
    ok(&a(&["merge", "agent/mf-80-base"]));
    // Three siblings that touch different files, and one that changes the same line as another.
    commit("agent/mf-81-a", Some("agent/mf-80-base"), "a", "a\n");
    commit("agent/mf-81-b", Some("agent/mf-80-base"), "b", "b\n");
    commit("agent/mf-81-c", Some("agent/mf-80-base"), "shared", "c's change\n");
    commit("agent/mf-81-d", Some("agent/mf-80-base"), "shared", "d's change\n");
    push(&["agent/mf-81-a", "agent/mf-81-b", "agent/mf-81-c", "agent/mf-81-d"]);
    let o = a(&["merge", "--queue", "--force", "mf-81"]);
    let said = ok(&o);
    assert!(said.contains("#1 agent/mf-81-a") && said.contains("#4 agent/mf-81-d"), "{said}");
    // The queue works them in turn: a fast-forwards, b and c are rebased and run CI again, d conflicts with c.
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let q = json(&a(&["queue", "--json"]));
        let open = q.as_array().unwrap().iter().filter(|i| !i["merge_queue"].is_null()).count();
        if open == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "the queue never emptied: {q}");
        std::thread::sleep(Duration::from_millis(500));
    }
    let main = String::from_utf8(git(&work, &["fetch", "-q", "origin"]).stdout).unwrap();
    let _ = main;
    let files = String::from_utf8(git(&work, &["ls-tree", "--name-only", "origin/main"]).stdout).unwrap();
    let rows = || -> String {
        let db = rusqlite::Connection::open(root.join("mf.db")).unwrap();
        let mut st = db.prepare("SELECT git_ref, state, why FROM merge_queue ORDER BY id").unwrap();
        st.query_map([], |r| Ok(format!("{} {} {}", r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))).unwrap().map(|r| r.unwrap()).collect::<Vec<_>>().join("\n")
    };
    assert!(files.lines().any(|f| f == "a") && files.lines().any(|f| f == "b"), "{files}\n{}", rows());
    let shared = String::from_utf8(git(&work, &["show", "origin/main:shared"]).stdout).unwrap();
    assert_eq!(shared, "c's change\n", "c landed; d, which conflicts with it, didn't");
    // mf-myo.1: one CI run for the batch; the ones below its top merged on that run's pass.
    let below = ok(&git(&work, &["rev-parse", "origin/main~1"])).trim().to_string();
    let n = json(&a(&["commit", &below, "--json"]));
    assert!(n["ci"]["summary"].as_str().is_some_and(|s| s.contains("passed with its batch")), "{n}");
    // Rebased commits keep their author; microforge commits them.
    let who = String::from_utf8(git(&work, &["log", "-3", "--format=%an|%cn|%s", "origin/main"]).stdout).unwrap();
    assert!(who.lines().all(|l| l.starts_with("Ada Author|")), "{who}");
    assert!(who.lines().any(|l| l.contains("|microforge|")), "a rebased one has microforge as committer: {who}");
    // d is out of the queue, saying why.
    // (The queue is the merge_queue table in mf.db, mf-chb.1.)
    let db = rusqlite::Connection::open(root.join("mf.db")).unwrap();
    db.busy_timeout(Duration::from_secs(10)).unwrap();
    let (state, why): (String, String) = db.query_row("SELECT state, why FROM merge_queue WHERE git_ref = 'refs/heads/agent/mf-81-d'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(state, "dropped", "{why}");
    assert!(why.contains("conflicts with main: shared"), "{why}");
}

#[test]
fn the_merge_queue_squashes_a_branch_that_merged_main_and_says_why_it_dropped_one() {
    // mf-ab8 (Alex, 2026-12-05): wicket's developers merge main into their branches. A rebase
    // replayed their first commit without the merge that resolved its conflict, and the queue
    // dropped the branch with no reason shown. Now each branch lands as one commit: the branch's
    // net change on main, every commit's title and body in order, merges of main left out.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let tok = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &tok, &["repo", "create", "sqm"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/sqm.git", s.url.replace("http://", &format!("http://agent:{tok}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &tok, &[&["-R", "sqm"], args].concat());
    let commit_as = |who: &str, msg: &str| {
        ok(&git(&work, &["add", "-A"]));
        ok(&Command::new("git").current_dir(&work).args(["-c", &format!("user.name={who}"), "-c", &format!("user.email={}@example.invalid", who.to_lowercase()), "commit", "-q", "-m", msg]).output().unwrap());
    };
    let wait = |branch: &str| {
        let ci = json(&a(&["ci", "wait", branch, "--timeout", "120", "--json"]));
        assert_eq!(ci["ci"]["status"], "pass", "{ci}");
    };
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-60-base"]));
    write_ci(&work, "echo ok");
    std::fs::write(work.join("shared"), "one\n").unwrap();
    commit_as("Ada", "base");
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-60-base"]));
    wait("agent/mf-60-base");
    ok(&a(&["merge", "agent/mf-60-base"]));
    // The branch: two commits by two people, the first changing the line main will change too.
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-61-feature", "agent/mf-60-base"]));
    std::fs::write(work.join("shared"), "feature\n").unwrap();
    commit_as("Ada", "feat: the feature (mf-61)\n\nWhy the feature is as it is.");
    std::fs::write(work.join("more"), "more\n").unwrap();
    commit_as("Bob", "fix: the feature's edge (mf-61)\n\nThe edge case, explained.");
    // Main moves under it, on the same line.
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-62-other", "agent/mf-60-base"]));
    std::fs::write(work.join("shared"), "other\n").unwrap();
    commit_as("Cy", "other");
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-62-other"]));
    wait("agent/mf-62-other");
    ok(&a(&["merge", "agent/mf-62-other"]));
    // The developer merges main in and resolves the conflict there, as wicket's do.
    ok(&git(&work, &["checkout", "-q", "agent/mf-61-feature"]));
    ok(&git(&work, &["fetch", "-q", "origin"]));
    let _ = Command::new("git").current_dir(&work).args(["-c", "user.name=Ada", "-c", "user.email=ada@example.invalid", "merge", "-q", "origin/main"]).output().unwrap();
    std::fs::write(work.join("shared"), "feature and other\n").unwrap();
    commit_as("Ada", "Merge main into agent/mf-61-feature");
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-61-feature"]));
    wait("agent/mf-61-feature");
    ok(&a(&["merge", "--queue", "--force", "agent/mf-61-feature"]));
    let bare = root.join("repos/sqm.git");
    let g = |args: &[&str]| ok(&Command::new("git").arg("--git-dir").arg(&bare).args(args).output().unwrap());
    // The subject is the last commit's title (Alex, mf-cu4); the body keeps every commit's message.
    wait_for(Duration::from_secs(120), Duration::from_millis(100), || {
        if g(&["log", "-1", "--format=%s", "main"]).trim() == "fix: the feature's edge (mf-61)" {
            Ok(())
        } else {
            Err(format!("it never merged: {}", ok(&a(&["queue"]))))
        }
    });
    // One commit on main's previous head, with the resolved tree, Ada's, every message but the merge's.
    assert_eq!(g(&["rev-list", "--count", "main~1..main"]).trim(), "1");
    assert_eq!(g(&["log", "-1", "--format=%P", "main"]).split_whitespace().count(), 1, "not a merge");
    assert_eq!(g(&["show", "main:shared"]), "feature and other\n");
    assert_eq!(g(&["show", "main:more"]), "more\n");
    assert_eq!(g(&["log", "-1", "--format=%an", "main"]).trim(), "Ada");
    let msg = g(&["log", "-1", "--format=%B", "main"]);
    for want in ["feat: the feature (mf-61)", "Why the feature is as it is.", "fix: the feature's edge (mf-61)", "The edge case, explained.", "Co-authored-by: Bob <bob@example.invalid>"] {
        assert!(msg.contains(want), "{want:?} missing from {msg}");
    }
    assert!(msg.find("Why the feature").unwrap() < msg.find("The edge case").unwrap(), "in order: {msg}");
    assert!(!msg.contains("Merge main"), "merges of main are left out: {msg}");

    // A real conflict is dropped, and mf queue says why while the branch is where it was.
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-63-clash", "agent/mf-60-base"]));
    std::fs::write(work.join("shared"), "clash\n").unwrap();
    commit_as("Ada", "clash (mf-63)");
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-63-clash"]));
    wait("agent/mf-63-clash");
    ok(&a(&["merge", "--queue", "--force", "agent/mf-63-clash"]));
    wait_for(Duration::from_secs(60), Duration::from_millis(50), || {
        let db = rusqlite::Connection::open(root.join("mf.db")).unwrap();
        db.busy_timeout(Duration::from_secs(10)).unwrap();
        let why: Option<String> = db.query_row("SELECT why FROM merge_queue WHERE git_ref = 'refs/heads/agent/mf-63-clash'", [], |r| r.get(0)).ok();
        match why {
            Some(w) if w.contains("conflicts with main: shared") => Ok(()),
            Some(w) => Err(format!("no drop reason shown yet: {w}")),
            None => Err("no merge queue entry for the branch yet".to_string()),
        }
    });
    let q = ok(&a(&["queue"]));
    // Said once, as the drop's own sentence (mf-pg06.8).
    assert!(q.contains("Dropped: conflicts with main: shared"), "no drop reason shown: {q}");
    assert!(!q.contains("dropped from the merge queue"), "{q}");
}

#[test]
fn the_merge_queue_tests_stacked_candidates_at_once_and_drops_only_the_failing_one() {
    // mf-grr.6: as GitHub's queue, each branch is tested on main and everything ahead of it, all at
    // once; a failure is the branch's own only when everything ahead passed.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let tok = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &tok, &["repo", "create", "sq"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/sq.git", s.url.replace("http://", &format!("http://agent:{tok}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &tok, &[&["-R", "sq"], args].concat());
    let commit = |branch: &str, base: Option<&str>, file: &str| {
        match base {
            None => ok(&git(&work, &["checkout", "-q", "-b", branch])),
            Some(b) => ok(&git(&work, &["checkout", "-q", "-B", branch, b])),
        };
        std::fs::write(work.join(file), "x\n").unwrap();
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", branch]));
    };
    // The branches pushed at once, then each one's CI waited for.
    let push = |branches: &[&str]| {
        ok(&git(&work, &[&["push", "-q", "origin"], branches].concat()));
        for b in branches {
            let _ = a(&["ci", "wait", b, "--timeout", "180"]);
        }
    };
    // A check that fails only when a's file and b's "bad" meet: each branch passes alone.
    write_ci(&work, "sleep 1\nif [ -e a ] && [ -e bad ]; then exit 1; fi");
    commit("agent/mf-90-base", None, "base");
    push(&["agent/mf-90-base"]);
    ok(&a(&["merge", "agent/mf-90-base"]));
    commit("agent/mf-91-a", Some("agent/mf-90-base"), "a");
    commit("agent/mf-91-b", Some("agent/mf-90-base"), "bad");
    commit("agent/mf-91-c", Some("agent/mf-90-base"), "c");
    push(&["agent/mf-91-a", "agent/mf-91-b", "agent/mf-91-c"]);
    ok(&a(&["merge", "--queue", "--force", "agent/mf-91-a", "agent/mf-91-b", "agent/mf-91-c"]));
    let rows = || -> Vec<(String, String, String)> {
        let db = rusqlite::Connection::open(root.join("mf.db")).unwrap();
        db.busy_timeout(Duration::from_secs(10)).unwrap();
        let mut st = db.prepare("SELECT git_ref, state, why FROM merge_queue WHERE git_ref LIKE '%mf-91-%' ORDER BY id").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|r| r.unwrap()).collect()
    };
    // All three candidates are built and tested at once, stacked.
    wait_for(Duration::from_secs(60), Duration::from_millis(50), || {
        let r = rows();
        if r.iter().filter(|(_, st, _)| st == "rebased").count() == 3 {
            assert!(r[2].2.starts_with("the run of 3 branches"), "the top is the batch's test, in words: {r:?}");
            Ok(())
        } else {
            Err(format!("the three candidates were never built together: {r:?}"))
        }
    });
    let r = wait_for(Duration::from_secs(120), Duration::from_millis(50), || {
        let r = rows();
        if r.iter().all(|(_, st, _)| st == "merged" || st == "dropped") {
            Ok(r)
        } else {
            Err(format!("the queue never finished: {r:?}"))
        }
    });
    let states: Vec<(&str, &str)> = r.iter().map(|(g, st, _)| (g.rsplit('-').next().unwrap(), st.as_str())).collect();
    assert_eq!(states, [("a", "merged"), ("b", "dropped"), ("c", "merged")], "{r:?}");
    assert!(r[1].2.contains("CI didn't pass"), "{r:?}");
    ok(&git(&work, &["fetch", "-q", "origin"]));
    let files = String::from_utf8(git(&work, &["ls-tree", "--name-only", "origin/main"]).stdout).unwrap();
    assert!(files.lines().any(|f| f == "a") && files.lines().any(|f| f == "c") && !files.lines().any(|f| f == "bad"), "{files}");
}

#[test]
fn a_merge_queue_run_stops_at_its_first_failed_job_and_a_branch_run_finishes_every_job() {
    // mf-b5a (Alex, 2026-12-12): a merge queue's run is a verdict on the batch, so its first failed
    // job decides it and the jobs not yet started are skipped, saying why; a branch's run goes on,
    // so its agent sees every failure at once.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let tok = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &tok, &["repo", "create", "ff"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/ff.git", s.url.replace("http://", &format!("http://agent:{tok}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &tok, &[&["-R", "ff"], args].concat());
    let commit = |branch: &str, base: Option<&str>, file: &str| {
        match base {
            None => ok(&git(&work, &["checkout", "-q", "-b", branch])),
            Some(b) => ok(&git(&work, &["checkout", "-q", "-B", branch, b])),
        };
        std::fs::write(work.join(file), "x\n").unwrap();
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", branch]));
    };
    // `early` fails only where a's file and b's "bad" meet: each branch's own run passes. `late`
    // waits for `slow`, so it hasn't started when `early` fails.
    let wf = work.join(".mf/workflows/ci.yml");
    std::fs::create_dir_all(wf.parent().unwrap()).unwrap();
    std::fs::write(&wf, "jobs:\n  early:\n    steps:\n      - run: if [ -e a ] && [ -e bad ]; then exit 1; fi\n  slow:\n    steps:\n      - run: sleep 4\n  late:\n    needs: slow\n    steps:\n      - run: echo late-ran\n").unwrap();
    commit("agent/mf-95-base", None, "base");
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-95-base"]));
    let _ = a(&["ci", "wait", "agent/mf-95-base", "--timeout", "180"]);
    ok(&a(&["merge", "agent/mf-95-base"]));
    commit("agent/mf-96-a", Some("agent/mf-95-base"), "a");
    commit("agent/mf-96-b", Some("agent/mf-95-base"), "bad");
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-96-a", "agent/mf-96-b"]));
    // A branch's own run: every job runs and passes.
    for b in ["agent/mf-96-a", "agent/mf-96-b"] {
        let v = json(&a(&["ci", "wait", b, "--timeout", "180", "--json"]));
        let jobs: Vec<String> = v["ci"]["jobs"].as_array().unwrap().iter().map(|j| format!("{}={}", j["job"].as_str().unwrap(), j["status"].as_str().unwrap())).collect();
        assert_eq!(jobs, ["ci/early=pass", "ci/slow=pass", "ci/late=pass"], "{v}");
    }
    ok(&a(&["merge", "--queue", "--force", "agent/mf-96-a", "agent/mf-96-b"]));
    // b's candidate (main, a and b): early fails, slow is already running and finishes, late
    // never starts.
    let why = wait_for(Duration::from_secs(150), Duration::from_millis(100), || {
        let db = rusqlite::Connection::open(root.join("mf.db")).unwrap();
        db.busy_timeout(Duration::from_secs(10)).unwrap();
        let r: (String, String) = db.query_row("SELECT state, why FROM merge_queue WHERE git_ref = 'refs/heads/agent/mf-96-b'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        if r.0 == "dropped" {
            Ok(r.1)
        } else {
            Err(format!("b's failing candidate never dropped it: {r:?}"))
        }
    });
    assert!(why.contains("CI didn't pass"), "{why}");
    // The drop names the failing candidate: "CI didn't pass for its candidate <sha12>, run N".
    let cand = why.split("candidate ").nth(1).and_then(|w| w.split(',').next()).unwrap_or_else(|| panic!("{why}")).to_string();
    let note = ok(&Command::new("git").arg("--git-dir").arg(root.join("repos/ff.git")).args(["notes", "--ref", "refs/notes/ci", "show", &cand]).output().unwrap());
    let n: serde_json::Value = serde_json::from_str(&note).unwrap();
    let job = |name: &str| n["jobs"].as_array().unwrap().iter().find(|j| j["job"] == name).cloned().unwrap_or_else(|| panic!("no {name}: {n}"));
    assert_eq!(job("ci/early")["status"], "fail", "{n}");
    assert_eq!(job("ci/late")["status"], "skipped", "the job not started when the run failed didn't run: {n}");
    assert!(job("ci/late")["summary"].as_str().is_some_and(|s| s.contains("merge queue run had already failed")), "{n}");
}

#[test]
fn pushing_a_branch_again_stops_the_old_heads_run_as_superseded() {
    // mf-b5a (2026-12-12: 6 of 15 running runs were for commits no branch pointed at): a run of a
    // head its branch has moved off ends `superseded` within a minute, its job stopped at once
    // rather than left to its 120 s sleep; the new head's own run goes on and passes.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let tok = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &tok, &["repo", "create", "sp"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/sp.git", s.url.replace("http://", &format!("http://agent:{tok}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &tok, &[&["-R", "sp"], args].concat());
    let wf = work.join(".mf/workflows/ci.yml");
    std::fs::create_dir_all(wf.parent().unwrap()).unwrap();
    std::fs::write(&wf, "jobs:\n  slow:\n    timeout-minutes: 5\n    steps:\n      - run: if [ -e second ]; then exit 0; fi; sleep 120\n").unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-97-twice"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "first"]));
    let first = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-97-twice"]));
    let deadline = Instant::now() + Duration::from_secs(120);
    while !ok(&a(&["ci", "status", "agent/mf-97-twice"])).contains("running") {
        assert!(Instant::now() < deadline, "the first run never started");
        std::thread::sleep(Duration::from_millis(100));
    }
    std::fs::write(work.join("second"), "x\n").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "second"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-97-twice"]));
    let note = || {
        let o = Command::new("git").arg("--git-dir").arg(root.join("repos/sp.git")).args(["notes", "--ref", "refs/notes/ci", "show", &first]).output().unwrap();
        serde_json::from_slice::<serde_json::Value>(&o.stdout).unwrap_or_default()
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while note()["status"] != "superseded" {
        assert!(Instant::now() < deadline, "the first head's run never ended superseded: {}", note());
        std::thread::sleep(Duration::from_millis(200));
    }
    let n = note();
    assert!(n["summary"].as_str().is_some_and(|w| w.contains("no longer points at")), "{n}");
    assert_eq!(n["jobs"][0]["status"], "skipped", "{n}");
    // The new head is the branch's own run: it passes.
    let v = json(&a(&["ci", "wait", "agent/mf-97-twice", "--timeout", "120", "--json"]));
    assert_eq!(v["ci"]["status"], "pass", "{v}");
}

/// The write lock on `root`'s mf.db, held as another process's long write would, until dropped.
fn hold_write_lock(root: &Path) -> rusqlite::Connection {
    let c = rusqlite::Connection::open(root.join("mf.db")).unwrap();
    c.busy_timeout(Duration::from_secs(30)).unwrap();
    c.execute_batch("BEGIN IMMEDIATE").unwrap();
    c
}

#[test]
fn every_command_that_opens_a_data_root_refuses_a_root_served_from_elsewhere() {
    // mf-b3xx: opening mf.db while mf serve runs in another box or machine can crash it with
    // SIGBUS (docs/incidents/2026-12-23-host-reader-sigbus.md). Every command that opens a data
    // root directly (--root or MF_ROOT), except serve itself (which takes serve.lock before
    // opening mf.db), reads serve.lock first and refuses a live holder elsewhere.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    token(&root, "alex", "owner"); // a fresh root nobody serves: allowed
    let link = root.join("serve.lock");
    let host = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    let host = host.trim();
    let now_ms = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;

    let root_s = root.to_string_lossy().into_owned();
    let out_s = tmp.path().join("out").to_string_lossy().into_owned();
    let from_s = tmp.path().join("snapshot.git").to_string_lossy().into_owned();
    let refs_s = tmp.path().join("demo.refs").to_string_lossy().into_owned();
    let copy_s = tmp.path().join("copy.db").to_string_lossy().into_owned();
    let cases: Vec<Vec<&str>> = vec![
        vec!["backup", "now", "--root", &root_s],
        vec!["backup", "list", "--root", &root_s],
        vec!["backup", "scrub", "--root", &root_s],
        vec!["backup", "status", "--root", &root_s],
        vec!["backup", "fetch", "--root", &root_s, "--into", &out_s],
        vec!["mirror", "push", "--root", &root_s],
        vec!["mirror", "status", "--root", &root_s],
        vec!["lfs", "gc", "--root", &root_s],
        vec!["lfs", "gc-check", "--root", &root_s],
        vec!["lfs", "status", "--root", &root_s],
        vec!["lfs", "download", "pl", "0123456789abcdef", "--out", &out_s, "--root", &root_s],
        vec!["orphans", "--root", &root_s],
        vec!["archive", "--root", &root_s],
        vec!["db", "snapshot", &copy_s, "--root", &root_s],
        vec!["token", "add", "--root", &root_s, "--user", "alex", "--role", "agent", "--agent", "t"],
        vec!["token", "list", "--root", &root_s],
        vec!["token", "revoke", "deadbeef", "--root", &root_s],
        vec!["person", "list", "--root", &root_s],
        vec!["repo", "register-archive", "demo", "--root", &root_s, "--from", &from_s, "--refs", &refs_s, "--owner", "person:alex"],
        vec!["repo", "check-archives", "--root", &root_s],
        vec!["audit", "history-rewrite", "--root", &root_s, "--repo-name", "demo", "--old-main", "0000000000000000000000000000000000000000", "--new-main", "1111111111111111111111111111111111111111", "--map-package", "map", "--map-version", "1", "--archive", &out_s],
    ];
    for args in &cases {
        std::fs::write(&link, format!("{host}-elsewhere:1:ab\n{}\n", now_ms())).unwrap();
        let o = Command::new(MF).args(args).env_remove("MF_ROOT").env_remove("MF_CONFIG").env_remove("MF_URL").env_remove("MF_TOKEN").output().unwrap();
        assert!(!o.status.success(), "{args:?} must refuse a root served from another box: {o:?}");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(
            err.contains("SIGBUS") && err.contains("another box") && err.contains("inside mf's box") && err.contains("stop mf first"),
            "{args:?} must name the safe ways: {err}"
        );
    }
    // Inside mf's own box (a live process on this host whose argv names `mf serve`) is allowed.
    use std::os::unix::process::CommandExt;
    let mut serve = Command::new("sh")
        .args(["-c", "sleep 30; exit 0", "mf", "serve"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let t0 = Instant::now();
    let argv = loop {
        let argv = std::fs::read(format!("/proc/{}/cmdline", serve.id())).unwrap_or_default();
        if !argv.is_empty() || t0.elapsed() > Duration::from_secs(10) {
            break argv;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let stand_in_ok = argv.split(|b| *b == 0).any(|a| a == b"serve");
    std::fs::write(&link, format!("{host}:{}:ab\n{}\n", serve.id(), now_ms())).unwrap();
    let inside = Command::new(MF).args(["person", "list", "--root", &root_s]).output().unwrap();
    let _ = Command::new("kill").args(["-KILL", "--", &format!("-{}", serve.id())]).status();
    serve.wait().ok();
    assert!(stand_in_ok, "the stand-in's argv names serve: {:?}", String::from_utf8_lossy(&argv));
    ok(&inside);
    // A stopped mf (a fresh stamp from this machine with no such process) is allowed, as is a
    // stale holder and a root nobody serves.
    std::fs::write(&link, format!("{host}:4294967295:ab\n{}\n", now_ms())).unwrap();
    let o = Command::new(MF).args(["db", "snapshot"]).arg(&copy_s).arg("--root").arg(&root).output().unwrap();
    ok(&o);
    std::fs::write(&link, format!("{host}-elsewhere:1:ab\n{}\n", now_ms() - 10_000)).unwrap();
    let o = Command::new(MF).args(["token", "list", "--root", &root_s]).output().unwrap();
    ok(&o);
    assert!(String::from_utf8_lossy(&o.stdout).contains("alex"), "{:?}", String::from_utf8_lossy(&o.stdout));
}

#[test]
fn an_up_to_date_database_opens_while_another_process_holds_the_write_lock() {
    // mf-zz6b: every new process (each push's hook) sets the schema up again, and that must take
    // no write lock when there is nothing to change. `mf db snapshot` opens the database in a
    // process of its own and only reads it.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    token(&root, "alex", "agent");
    let _held = hold_write_lock(&root);
    let out = tmp.path().join("copy.db");
    let o = Command::new(MF).args(["db", "snapshot"]).arg(&out).arg("--root").arg(&root).output().unwrap();
    ok(&o);
    assert!(out.exists());
}

/// The files pushes have left for mf serve to settle (mf-zz6b), as their contents.
fn pending(root: &Path, repo: &str) -> Vec<serde_json::Value> {
    let Ok(rd) = std::fs::read_dir(root.join("ci-pending").join(repo)) else { return vec![] };
    rd.filter_map(|e| std::fs::read(e.ok()?.path()).ok()).filter_map(|b| serde_json::from_slice(&b).ok()).collect()
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// How many run numbers have been handed out.
fn runs(root: &Path) -> i64 {
    let c = rusqlite::Connection::open(root.join("mf.db")).unwrap();
    c.busy_timeout(Duration::from_secs(30)).unwrap();
    c.query_row("SELECT COALESCE((SELECT value - 1 FROM counters WHERE name = 'run'), 0)", [], |r| r.get(0)).unwrap()
}

/// A server with one repo and a clone of it on branch agent/x, one commit that CI passes.
fn pushable(tmp: &Path) -> (std::path::PathBuf, Server, String, std::path::PathBuf, String) {
    let root = tmp.join("root");
    let tok = token(&root, "alex", "agent");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    ok(&mf(&s, &tok, &["repo", "create", "pl"]));
    let work = tmp.join("work");
    let remote = format!("{}/git/pl.git", s.url.replace("http://", &format!("http://alex:{tok}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    ok(&git(&work, &["checkout", "-q", "-b", "agent/x"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "first"]));
    (root, s, tok, work, remote)
}

fn pushed(work: &Path, args: &[&str]) -> String {
    let o = git(work, &[&["push"], args].concat());
    let said = String::from_utf8_lossy(&o.stderr).to_string();
    assert!(o.status.success(), "{said}");
    said
}

fn sql(root: &Path, q: &str) {
    let c = rusqlite::Connection::open(root.join("mf.db")).unwrap();
    c.busy_timeout(Duration::from_secs(30)).unwrap();
    c.execute_batch(q).unwrap();
}

#[test]
fn a_push_while_the_database_is_locked_says_so_and_its_run_is_queued_later_once() {
    // mf-zz6b: the push moved the branch, and only one line of its output said no run would come.
    let tmp = tempfile::tempdir().unwrap();
    let (root, s, tok, work, _) = pushable(tmp.path());
    let held = hold_write_lock(&root);
    let said = pushed(&work, &["origin", "agent/x"]);
    assert!(said.contains("agent/x: CI could not be queued now (") && said.contains("database is locked") && said.contains("mf will queue it by itself"), "{said}");
    assert!(!said.contains("CI queued"), "{said}");
    let left = pending(&root, "pl");
    assert_eq!((left.len(), left[0]["queue"].as_bool()), (1, Some(true)), "{left:?}");
    drop(held);
    // Nobody does anything from here.
    let v = json(&mf(&s, &tok, &["-R", "pl", "ci", "wait", "agent/x", "--timeout", "90", "--json"]));
    assert_eq!(v["ci"]["status"], "pass", "{v}");
    until("the file to go", || pending(&root, "pl").is_empty());
    std::thread::sleep(Duration::from_secs(11));
    assert_eq!(runs(&root), 1, "one run, over two more passes");
}

#[test]
fn a_locked_push_of_several_branches_leaves_each_its_debt_and_all_are_settled() {
    // mf-zz6b: deletions queue nothing; after the first found the database locked, the files
    // cover the branches after it.
    let tmp = tempfile::tempdir().unwrap();
    let (root, s, tok, work, _) = pushable(tmp.path());
    pushed(&work, &["origin", "agent/x:refs/heads/agent/a", "agent/x:refs/heads/agent/b"]);
    for b in ["agent/a", "agent/b"] {
        ok(&mf(&s, &tok, &["-R", "pl", "ci", "wait", b, "--timeout", "90"]));
    }
    ok(&git(&work, &["commit", "-q", "--allow-empty", "-m", "second"]));
    let held = hold_write_lock(&root);
    let said = pushed(&work, &["origin", ":agent/a", ":agent/b", "agent/x"]);
    assert!(said.contains("agent/x: CI could not be queued now ("), "{said}");
    for b in ["a", "b"] {
        assert!(said.contains(&format!("refs/heads/agent/{b}: the merge queue's old mark could not be cleared (")), "{said}");
    }
    assert_eq!(pending(&root, "pl").len(), 3, "{:?}", pending(&root, "pl"));
    drop(held);
    let v = json(&mf(&s, &tok, &["-R", "pl", "ci", "wait", "agent/x", "--timeout", "90", "--json"]));
    assert_eq!(v["ci"]["status"], "pass", "{v}");
    until("all three to be settled", || pending(&root, "pl").is_empty());
    let c = rusqlite::Connection::open(root.join("mf.db")).unwrap();
    assert_eq!(c.query_row("SELECT COUNT(*) FROM merger_head WHERE git_ref != 'refs/heads/agent/x'", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
}

#[test]
fn a_push_whose_side_records_fail_still_queues_its_run() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, s, tok, work, _) = pushable(tmp.path());
    // The merger mark's table is made on first use.
    sql(&root, "CREATE TABLE merger_head (repo TEXT NOT NULL, git_ref TEXT NOT NULL, sha TEXT NOT NULL, PRIMARY KEY (repo, git_ref, sha));
        CREATE TRIGGER no_mark BEFORE INSERT ON merger_head BEGIN SELECT RAISE(ABORT, 'no mark'); END;
        CREATE TRIGGER no_owner BEFORE INSERT ON branch_owner BEGIN SELECT RAISE(ABORT, 'no owner'); END;");
    let said = pushed(&work, &["origin", "agent/x"]);
    assert!(said.contains("CI queued for refs/heads/agent/x") && said.contains("mark could not be written (") && said.contains("no mark") && said.contains("owner could not be recorded (") && said.contains("mf will record it by itself"), "{said}");
    let v = json(&mf(&s, &tok, &["-R", "pl", "ci", "wait", "agent/x", "--timeout", "90", "--json"]));
    assert_eq!(v["ci"]["status"], "pass", "{v}");
    sql(&root, "DROP TRIGGER no_mark; DROP TRIGGER no_owner;");
    until("the owner to be recorded", || pending(&root, "pl").is_empty());
    let c = rusqlite::Connection::open(root.join("mf.db")).unwrap();
    let count = |t: &str| c.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!((count("branch_owner"), count("merger_head")), (1, 0), "the owner is recorded late, the mark never");
    assert_eq!(runs(&root), 1);
}

#[test]
fn a_mark_that_could_not_be_cleared_is_kept_note_of_and_cleared_later() {
    // mf-zz6b: a failed clear must not leave a mark the merge queue trusts.
    let tmp = tempfile::tempdir().unwrap();
    let (root, s, _, work, _) = pushable(tmp.path());
    pushed(&work, &["origin", "agent/x"]);
    let first = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    ok(&git(&work, &["commit", "-q", "--allow-empty", "-m", "second"]));
    pushed(&work, &["origin", "agent/x"]);
    // The first head's mark again, as a clear that failed on the second push would have left it.
    sql(&root, &format!("INSERT INTO merger_head VALUES ('pl', 'refs/heads/agent/x', '{first}');
        CREATE TRIGGER no_clear BEFORE DELETE ON merger_head BEGIN SELECT RAISE(ABORT, 'no clear'); END;"));
    let owner = token(&root, "alex", "owner");
    let dev = ok(&Command::new(MF).args(["token", "add", "--agent", "dev1", "--repos", "pl", "--push", "agent/*", "--no-merge", "--expires", "1d"]).env("MF_URL", &s.url).env("MF_TOKEN", &owner).output().unwrap()).trim().to_string();
    let remote = format!("{}/git/pl.git", s.url.replace("http://", &format!("http://x:{dev}@")));
    let said = pushed(&work, &["-f", &remote, &format!("{first}:refs/heads/agent/x")]);
    assert!(said.contains("old mark could not be cleared (") && said.contains("mf ignores it"), "{said}");
    let left = pending(&root, "pl");
    assert!(left.iter().any(|p| p["sha"] == first.as_str() && p["merging"] == false), "{left:?}");
    sql(&root, "DROP TRIGGER no_clear");
    until("the pass to clear the mark", || pending(&root, "pl").is_empty());
    let c = rusqlite::Connection::open(root.join("mf.db")).unwrap();
    assert_eq!(c.query_row("SELECT COUNT(*) FROM merger_head", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
}

#[test]
fn only_the_newest_head_of_a_branch_that_missed_its_run_gets_one_and_an_ignored_one_none() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, s, tok, work, _) = pushable(tmp.path());
    let a = |args: &[&str]| mf(&s, &tok, &[&["-R", "pl"], args].concat());
    // main's config ignores Dolt's branches.
    std::fs::write(work.join(".mf/config.toml"), "ignore_branches = [\"__dolt_*\", \"agent/ig-*\"]\n").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "config"]));
    pushed(&work, &["origin", "agent/x"]);
    ok(&a(&["ci", "wait", "agent/x", "--timeout", "60"]));
    ok(&a(&["merge", "agent/x"]));
    let before = runs(&root);
    // Nothing can be spooled, and no owner recorded: the database takes everything else.
    sql(&root, "CREATE TRIGGER no_spool BEFORE INSERT ON spool BEGIN SELECT RAISE(ABORT, 'no spool'); END;
        CREATE TRIGGER no_owner BEFORE INSERT ON branch_owner BEGIN SELECT RAISE(ABORT, 'no owner'); END;");
    ok(&git(&work, &["checkout", "-q", "-b", "agent/y"]));
    ok(&git(&work, &["commit", "-q", "--allow-empty", "-m", "old"]));
    let old = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    pushed(&work, &["origin", "agent/y"]);
    ok(&git(&work, &["commit", "-q", "--allow-empty", "-m", "new"]));
    let new = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    pushed(&work, &["origin", "agent/y"]);
    let said = pushed(&work, &["origin", "HEAD:refs/heads/__dolt_data__"]);
    assert!(said.contains("is ignored") && !said.contains("queue"), "{said}");
    assert!(pending(&root, "pl").iter().all(|p| p["git_ref"] == "refs/heads/agent/y"), "{:?}", pending(&root, "pl"));
    // The pass queues the run though the owner still can't be recorded.
    sql(&root, "DROP TRIGGER no_spool");
    let v = json(&a(&["ci", "wait", "agent/y", "--timeout", "90", "--json"]));
    assert_eq!((v["ci"]["status"].as_str(), v["ci"]["sha"].as_str()), (Some("pass"), Some(new.as_str())), "{v}");
    sql(&root, "DROP TRIGGER no_owner");
    until("both files to go", || pending(&root, "pl").is_empty());
    assert_eq!(runs(&root), before + 1, "one run: not {old}'s, nor the ignored branch's");

    // A mark that a deletion or a push to an ignored branch could not clear is noted all the
    // same, with no run.
    let marks = |root: &Path| {
        let c = rusqlite::Connection::open(root.join("mf.db")).unwrap();
        c.query_row("SELECT COUNT(*) FROM merger_head WHERE git_ref IN ('refs/heads/agent/y', 'refs/heads/agent/ig-1')", [], |r| r.get::<_, i64>(0)).unwrap()
    };
    let mark = format!("DELETE FROM merger_head; INSERT INTO merger_head VALUES ('pl', 'refs/heads/agent/y', '{old}'), ('pl', 'refs/heads/agent/ig-1', '{old}');
        CREATE TRIGGER no_clear BEFORE DELETE ON merger_head BEGIN SELECT RAISE(ABORT, 'no clear'); END;");
    let owner = token(&root, "alex", "owner");
    let dev = ok(&Command::new(MF).args(["token", "add", "--agent", "dev1", "--repos", "pl", "--push", "agent/*", "--no-merge", "--expires", "1d"]).env("MF_URL", &s.url).env("MF_TOKEN", &owner).output().unwrap()).trim().to_string();
    let remote = format!("{}/git/pl.git", s.url.replace("http://", &format!("http://x:{dev}@")));
    sql(&root, &mark);
    let ignored = pushed(&work, &[&remote, "HEAD:refs/heads/agent/ig-1"]);
    assert!(ignored.contains("is ignored") && ignored.contains("mf ignores it"), "{ignored}");
    let deleted = pushed(&work, &[&remote, ":refs/heads/agent/y"]);
    assert!(deleted.contains("mf ignores it"), "{deleted}");
    let left = pending(&root, "pl");
    assert!(left.len() == 2 && left.iter().all(|p| p["queue"] == false && p["merging"] == false), "{left:?}");
    sql(&root, "DROP TRIGGER no_clear");
    until("both marks to be cleared", || pending(&root, "pl").is_empty());
    assert_eq!((marks(&root), runs(&root)), (0, before + 1));

    // Nowhere to note it: the push says so.
    std::fs::remove_dir_all(root.join("ci-pending")).unwrap();
    std::fs::write(root.join("ci-pending"), "in the way").unwrap();
    sql(&root, &mark);
    ok(&git(&work, &["commit", "-q", "--allow-empty", "-m", "more"]));
    let said = pushed(&work, &[&remote, "HEAD:refs/heads/agent/ig-1"]);
    assert!(said.contains("WARNING") && said.contains("nor noted") && said.contains("tell the forge's operator"), "{said}");
}

#[test]
fn draining_starts_no_new_run_and_waits_for_the_running_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let tok = token(&root, "alex", "agent");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &tok, &["repo", "create", "dr"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/dr.git", s.url.replace("http://", &format!("http://agent:{tok}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &tok, &[&["-R", "dr"], args].concat());
    // A slow run is going when draining starts.
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-90-slow"]));
    write_ci(&work, "sleep 4");
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "slow"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-90-slow"]));
    let deadline = Instant::now() + Duration::from_secs(120);
    while !ok(&a(&["ci", "status", "agent/mf-90-slow"])).contains("running") {
        assert!(Instant::now() < deadline, "the slow run never started");
        std::thread::sleep(Duration::from_millis(100));
    }
    // Starting or stopping a drain is an owner's: an agent token may only look.
    refused_says(&mf(&s, &tok, &["ci", "drain"]), "only an owner");
    refused_says(&mf(&s, &tok, &["ci", "drain", "--off"]), "only an owner");
    let said = ok(&mf(&s, &owner, &["ci", "drain"]));
    assert!(said.contains("draining") && said.contains("1 run(s) still going"), "{said}");
    // A push while draining waits: its run doesn't start.
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-91-later"]));
    write_ci(&work, "echo later");
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "later"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-91-later"]));
    // --wait returns once the slow run ends.
    let said = ok(&mf(&s, &owner, &["ci", "drain", "--wait", "60"]));
    assert!(said.contains("0 run(s) still going"), "{said}");
    assert!(ok(&a(&["ci", "status", "agent/mf-90-slow"])).contains("pass"));
    std::thread::sleep(Duration::from_secs(1));
    let later = String::from_utf8_lossy(&a(&["ci", "status", "agent/mf-91-later"]).stdout).to_string();
    assert!(!later.contains("pass") && !later.contains("running"), "it waited while draining: {later}");
    // Off again: it runs.
    ok(&mf(&s, &owner, &["ci", "drain", "--off"]));
    let _ = a(&["ci", "wait", "agent/mf-91-later", "--timeout", "60"]);
    assert!(ok(&a(&["ci", "status", "agent/mf-91-later"])).contains("pass"));
}

#[test]
fn an_agent_token_revokes_only_itself() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    let agent = ok(&mf(&s, &owner, &["token", "add", "--agent", "dev1", "--expires", "1h"])).trim().to_string();
    let ids = json(&mf(&s, &owner, &["token", "list", "--json"]));
    let id_of = |who: Option<&str>| ids.as_array().unwrap().iter().find(|t| t["agent"].as_str() == who).unwrap()["id"].as_str().unwrap().to_string();
    // The agent can't revoke the owner's token...
    refused_says(&mf(&s, &agent, &["token", "revoke", &id_of(None)]), "only itself");
    ok(&mf(&s, &owner, &["whoami"]));
    // ...but can revoke its own, and then it is gone.
    ok(&mf(&s, &agent, &["token", "revoke", &id_of(Some("dev1"))]));
    assert!(!mf(&s, &agent, &["whoami"]).status.success(), "a revoked token still works");
}

#[test]
fn a_drain_with_a_lease_ends_by_itself_unless_renewed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let tok = token(&root, "alex", "owner");
    let s = start(&root);
    let bad = mf(&s, &tok, &["ci", "drain", "--for", "0"]);
    refused_says(&bad, "positive number of seconds");
    let said = ok(&mf(&s, &tok, &["ci", "drain", "--for", "2"]));
    assert!(said.contains("draining") && said.contains("0 run(s) still going"), "{said}");
    // Renewing it holds it longer than the first lease would have.
    std::thread::sleep(Duration::from_millis(1200));
    let renewed = ok(&mf(&s, &tok, &["ci", "drain", "--for", "3"]));
    assert!(renewed.contains("draining"), "{renewed}");
    std::thread::sleep(Duration::from_millis(1200));
    let held = ok(&mf(&s, &tok, &["ci", "drain", "--status"]));
    assert!(held.contains("draining"), "the renewed lease holds: {held}");
    // Not renewed again: the lease ends by itself, no --off.
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let st = ok(&mf(&s, &tok, &["ci", "drain", "--status"]));
        if st.contains("not draining") {
            break;
        }
        assert!(Instant::now() < deadline, "the lease never ended: {st}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn prime_shows_mains_rules_your_claimed_issues_and_whats_ready() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let tok = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &tok, &["repo", "create", "pr"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/pr.git", s.url.replace("http://", &format!("http://alex:{tok}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    // A stand-in bd: alex has claimed mf-50; mf-51 is ready.
    let bd = tmp.path().join("bd");
    let beats = tmp.path().join("heartbeats");
    std::fs::write(&bd, format!("#!/bin/sh\ncase \"$1\" in\n list) echo '[{{\"id\":\"mf-50\",\"title\":\"the claimed one\",\"priority\":1,\"issue_type\":\"task\"}}]' ;;\n ready) echo '[{{\"id\":\"mf-51\",\"title\":\"the next one\",\"priority\":2,\"issue_type\":\"task\"}}]' ;;\n heartbeat) echo \"$2\" >> {} ;;\nesac\n", beats.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&bd, std::fs::Permissions::from_mode(0o755)).unwrap();
    let prime = || {
        let o = Command::new(MF).args(["-R", "pr", "prime"]).env("MF_URL", &s.url).env("MF_TOKEN", &tok).env("MF_BD", &bd).env("BEADS_ACTOR", "alex").output().unwrap();
        ok(&o)
    };
    // No .mf/prime.md on main yet: the default rules.
    let p = prime();
    assert!(p.contains("# Working here") && p.contains("mf merge"), "{p}");
    // A session priming is alive: its claim's lease is renewed (mf-tj0.5).
    assert_eq!(std::fs::read_to_string(&beats).unwrap(), "mf-50\n");
    // main's own rules, never a branch's.
    ok(&git(&work, &["checkout", "-q", "-b", "main"]));
    std::fs::create_dir_all(work.join(".mf")).unwrap();
    std::fs::write(work.join(".mf/prime.md"), "# The house rules\nOne: be kind.\n").unwrap();
    write_ci(&work, "true");
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "rules"]));
    ok(&git(&work, &["push", "-q", "origin", "HEAD:refs/heads/agent/mf-49-rules"]));
    // An mf command on an issue's branch renews that issue's lease.
    let o = Command::new(MF).args(["-R", "pr", "ci", "wait", "agent/mf-49-rules", "--timeout", "60"]).env("MF_URL", &s.url).env("MF_TOKEN", &tok).env("MF_BD", &bd).output().unwrap();
    ok(&o);
    assert_eq!(std::fs::read_to_string(&beats).unwrap(), "mf-50\nmf-49\n");
    ok(&mf(&s, &tok, &["-R", "pr", "merge", "agent/mf-49-rules"]));
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-50-claimed"]));
    std::fs::write(work.join(".mf/prime.md"), "# A branch's rules\n").unwrap();
    ok(&git(&work, &["commit", "-q", "-am", "branch rules"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-50-claimed"]));
    let p = prime();
    assert!(p.contains("One: be kind.") && !p.contains("A branch's rules"), "{p}");
    // The claimed issue with its branch, then what's ready.
    assert!(p.contains("## Your claimed issues (alex)") && p.contains("- mf-50 P1 the claimed one"), "{p}");
    assert!(p.contains("agent/mf-50-claimed CI "), "{p}");
    assert!(p.contains("- mf-51 P2 the next one"), "{p}");
}

#[test]
fn a_merged_commit_that_runs_nothing_more_reads_as_passed_not_queued() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let tok = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &tok, &["repo", "create", "nq"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/nq.git", s.url.replace("http://", &format!("http://alex:{tok}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &tok, &[&["-R", "nq"], args].concat());
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-93-x"]));
    write_ci(&work, "true");
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "x"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-93-x"]));
    ok(&a(&["ci", "wait", "agent/mf-93-x", "--timeout", "60"]));
    // No worker takes anything: the merge spools main's head, which adds no job.
    ok(&mf(&s, &tok, &["ci", "drain"]));
    ok(&a(&["merge", "agent/mf-93-x"]));
    let st = ok(&a(&["ci", "status", "main"]));
    assert!(st.contains("pass") && !st.contains("queued"), "a merge that runs nothing more isn't waiting: {st}");
    ok(&a(&["ci", "wait", "main", "--timeout", "5"]));
    // A real rerun still waits as queued.
    ok(&mf(&s, &tok, &["ci", "drain", "--off"]));
}

#[test]
fn a_rerun_waiting_for_a_worker_reads_as_queued_not_as_the_last_verdict() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let tok = token(&root, "alex", "agent");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &tok, &["repo", "create", "rq"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/rq.git", s.url.replace("http://", &format!("http://agent:{tok}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &tok, &[&["-R", "rq"], args].concat());
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-92-flaky"]));
    write_ci(&work, "exit 1");
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "flaky"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-92-flaky"]));
    let _ = a(&["ci", "wait", "agent/mf-92-flaky", "--timeout", "60"]);
    assert!(ok(&a(&["ci", "status", "agent/mf-92-flaky"])).contains("fail"));
    // No worker takes it (as when every worker is busy): the rerun waits in the spool.
    ok(&mf(&s, &owner, &["ci", "drain"]));
    assert!(ok(&a(&["ci", "run", "agent/mf-92-flaky"])).contains("CI queued"));
    let st = ok(&a(&["ci", "status", "agent/mf-92-flaky"]));
    assert!(st.contains("queued (run 1, waiting for a free CI worker (run 1 before it: fail))"), "{st}");
    assert!(st.contains("queued    ci/ci (default) — runs again (was fail: exit 1)"), "{st}");
    let q = ok(&a(&["queue"]));
    assert!(q.contains("CI queued") && !q.contains("fix CI"), "{q}");
    // ci wait waits for the rerun, rather than returning the old failure at once.
    let w = a(&["ci", "wait", "agent/mf-92-flaky", "--timeout", "2"]);
    assert!(String::from_utf8_lossy(&w.stderr).contains("timed out"), "{}", String::from_utf8_lossy(&w.stderr));
    ok(&mf(&s, &owner, &["ci", "drain", "--off"]));
    let _ = a(&["ci", "wait", "agent/mf-92-flaky", "--timeout", "60"]);
    let st = ok(&a(&["ci", "status", "agent/mf-92-flaky"]));
    if !(st.contains("fail") && !st.contains("queued")) {
        // mf-61h: this fails now and then in a loaded CI box and never outside one. Say why: the
        // spool's rows (claimed or not), the workers, and what the server has in flight.
        let rows = |sql: &str| -> String {
            let c = rusqlite::Connection::open(root.join("mf.db")).unwrap();
            let mut q = c.prepare(sql).unwrap();
            let n = q.column_count();
            q.query_map([], |r| Ok((0..n).map(|i| match r.get_ref(i).unwrap() {
                rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                v => format!("{v:?}"),
            }).collect::<Vec<_>>().join(" | "))).unwrap().map(|r| r.unwrap()).collect::<Vec<_>>().join("\n")
        };
        eprintln!("spool:\n{}\nworkers:\n{}\ndrain: {}", rows("select * from spool"), rows("select * from workers"), String::from_utf8_lossy(&mf(&s, &tok, &["ci", "drain", "--status"]).stdout));
    }
    assert!(st.contains("fail") && !st.contains("queued"), "{st}");
}

#[test]
fn queue_says_who_each_branch_waits_on() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "q"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/q.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &agent, &[&["-R", "q"], args].concat());
    let o = |args: &[&str]| mf(&s, &owner, &[&["-R", "q"], args].concat());

    // One branch per state, each with its own commit on top of main.
    let commit = |branch: &str, green: bool, base: &str| {
        if base.is_empty() {
            ok(&git(&work, &["checkout", "-q", "-b", branch])); // first commit in an empty clone
        } else {
            ok(&git(&work, &["checkout", "-q", "-B", branch, base]));
        }
        write_ci(&work, if green { "echo ok" } else { "exit 1" });
        std::fs::write(work.join("which"), branch).unwrap();
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", branch]));
    };
    // The branches pushed at once, then each one's CI waited for.
    let push = |branches: &[&str]| {
        ok(&git(&work, &[&["push", "-q", "origin"], branches].concat()));
        for b in branches {
            let _ = a(&["ci", "wait", b, "--timeout", "180"]);
        }
    };
    commit("agent/mf-5-merged", true, "");
    push(&["agent/mf-5-merged"]);
    ok(&o(&["approve", "agent/mf-5-merged"]));
    ok(&o(&["merge", "agent/mf-5-merged"]));
    let main = "agent/mf-5-merged";
    commit("agent/mf-6-red", false, main);
    commit("agent/mf-7-idle", true, main);
    commit("agent/mf-8-asked", true, main);
    commit("agent/mf-9-ok", true, main);
    commit("agent/mf-10-changes", true, main);
    push(&["agent/mf-6-red", "agent/mf-7-idle", "agent/mf-8-asked", "agent/mf-9-ok", "agent/mf-10-changes"]);
    ok(&a(&["review", "request", "agent/mf-8-asked"]));
    ok(&o(&["approve", "agent/mf-9-ok"]));
    ok(&o(&["review", "changes", "agent/mf-10-changes", "-m", "1. no"]));

    let q = json(&a(&["queue", "--json"]));
    let by: std::collections::HashMap<String, (String, String)> = q
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            let b = i["ref"].as_str().unwrap().trim_start_matches("refs/heads/").to_string();
            (b, (i["waiting_on"].as_str().unwrap().to_string(), i["why"].as_str().unwrap().to_string()))
        })
        .collect();
    assert!(!by.contains_key("agent/mf-5-merged"), "merged branches drop out: {q}");
    assert_eq!(by["agent/mf-6-red"], ("agent".into(), "fix CI".into()));
    // Green is ready: an approval adds nothing to the gate (mf-8n4). An unanswered request is the
    // reviewer's (mf-a2w), whatever its CI, with when it was asked for.
    assert_eq!(by["agent/mf-7-idle"].0, "merge");
    assert_eq!(by["agent/mf-8-asked"].0, "review");
    assert_eq!(by["agent/mf-9-ok"].0, "merge");
    assert_eq!(by["agent/mf-10-changes"], ("agent".into(), "address requested changes".into()));
    let asked = q.as_array().unwrap().iter().find(|i| i["ref"] == "refs/heads/agent/mf-8-asked").unwrap();
    assert!(asked["why"].as_str().is_some_and(|w| w.starts_with("review requested ")), "{asked}");
    assert!(asked["requested_at"].as_str().is_some_and(|t| t.contains('T')), "{asked}");
    assert_eq!(q.as_array().unwrap().iter().find(|i| i["ref"] == "refs/heads/agent/mf-9-ok").unwrap()["issue"], "mf-9");

    // Once main moves, a green branch that is not on top of it must rebase.
    ok(&o(&["merge", "agent/mf-9-ok"]));
    let q = json(&a(&["queue", "--json"]));
    let idle = q.as_array().unwrap().iter().find(|i| i["ref"] == "refs/heads/agent/mf-7-idle").unwrap();
    assert_eq!((idle["waiting_on"].as_str(), idle["why"].as_str()), (Some("agent"), Some("rebase onto main")));
    // It says how far behind main it is, and what would conflict (mf-grr.2): these branches all edit one file.
    assert_eq!((idle["merge"].as_str(), idle["behind"].as_u64()), (Some("conflicts"), Some(1)), "{idle}");
    assert_eq!(idle["conflicts"], serde_json::json!(["which"]), "{idle}");
    let human = ok(&o(&["queue", "--by-state"]));
    assert!(human.contains("Needs your review:") && human.contains("agent/mf-8-asked"), "{human}");
    assert!(human.contains("Waiting on the agent:") && human.contains("agent/mf-6-red"), "{human}");
    // By issue: each branch under its issue, with its merge state (mf-grr.1).
    let human = ok(&o(&["queue"]));
    assert!(human.contains("mf-7: 1 branch\n") && human.contains("conflicts with main: which"), "{human}");
}

/// `base` scaled by the machine's load: times the 1-minute load average per CPU when that is over
/// 1, so a deadline means "this never happened", not "the box was busy" (mf-27p1).
fn load_scaled(base: Duration) -> Duration {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
    let load = std::fs::read_to_string("/proc/loadavg").ok().and_then(|l| l.split_whitespace().next()?.parse::<f64>().ok()).unwrap_or(0.0);
    base.mul_f64((load / cpus).clamp(1.0, 8.0))
}

#[test]
fn wait_wakes_on_review_and_merge() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "w"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/w.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let b = "agent/mf-11-wait";
    write_ci(&work, "echo ok");
    ok(&git(&work, &["checkout", "-q", "-b", b]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "w"]));
    ok(&git(&work, &["push", "-q", "origin", b]));
    ok(&mf(&s, &agent, &["-R", "w", "ci", "wait", b, "--timeout", "60"]));
    ok(&mf(&s, &agent, &["-R", "w", "review", "request", b]));

    // Each waiter answers within a deadline scaled by the machine's load (mf-27p1, as mf-38li: a
    // loaded CI box is slow, not wrong), and its own --timeout is the same, so it never times out
    // first and answers "timeout" instead of the event.
    let within = load_scaled(Duration::from_secs(30));
    let timeout = within.as_secs().to_string();
    let spawn_wait = || {
        Command::new(MF)
            .args(["-R", "w", "wait", b, "--timeout", &timeout, "--json"])
            .env("MF_URL", &s.url)
            .env("MF_TOKEN", &agent)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    // Act once the waiter has taken its first look: it says so on stderr. The pipe is kept open
    // (returned) until the waiter ends, so its later stderr lines don't fail to write.
    let ready = |w: &mut std::process::Child| {
        use std::io::BufRead;
        let mut r = std::io::BufReader::new(w.stderr.take().unwrap());
        let mut line = String::new();
        // Nothing (it ended): it reported what had already happened, which the caller checks.
        r.read_line(&mut line).unwrap();
        assert!(line.is_empty() || line.contains("waiting from here on"), "{line}");
        r
    };
    // The waiter's JSON answer for `step`, within `within` (a little more, so its own timeout
    // answers first); anything else fails naming the step, with the waiter's exit and stderr
    // (mf-27p1: CI run 8500 saw only an empty stdout).
    let answer = |step: &str, mut w: std::process::Child, err: Option<std::io::BufReader<std::process::ChildStderr>>| -> serde_json::Value {
        let deadline = Instant::now() + within + Duration::from_secs(10);
        while w.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                let _ = w.kill();
                let out = w.wait_with_output().unwrap();
                panic!("{step}: the waiter didn't answer within {within:?}: stdout {:?}, stderr {:?}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let out = w.wait_with_output().unwrap();
        let mut stderr = String::from_utf8_lossy(&out.stderr).to_string();
        if let Some(mut e) = err {
            use std::io::Read;
            let _ = e.read_to_string(&mut stderr);
        }
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{step}: the waiter's answer isn't JSON ({e}): {}, stdout {:?}, stderr {stderr:?}", out.status, String::from_utf8_lossy(&out.stdout)))
    };
    // A verdict that lands before the agent starts waiting is still reported.
    ok(&mf(&s, &owner, &["-R", "w", "review", "changes", b, "-m", "1. first look"]));
    let v: serde_json::Value = answer("a verdict from before the wait", spawn_wait(), None);
    assert_eq!((v["event"].as_str(), v["review"]["comments"].as_str()), (Some("review"), Some("1. first look")), "{v}");
    // ...until the agent requests review again; then it waits for the next one.
    ok(&mf(&s, &agent, &["-R", "w", "review", "request", b]));

    // Each action comes after the waiter said it is waiting, which it says after its first look
    // (st0): so st0 is from before the action, and the action is a change it sees on a later look.
    let mut waiter = spawn_wait();
    let err = ready(&mut waiter);
    let acted = Instant::now();
    ok(&mf(&s, &owner, &["-R", "w", "review", "changes", b, "-m", "1. rename it"]));
    let v = answer("the changes verdict", waiter, Some(err));
    assert_eq!((v["event"].as_str(), v["review"]["comments"].as_str()), (Some("review"), Some("1. rename it")), "{v}");
    let soon = load_scaled(Duration::from_secs(10));
    assert!(acted.elapsed() < soon, "the changes verdict: the waiter should wake within {soon:?}, took {:?}", acted.elapsed());

    let mut waiter = spawn_wait();
    let err = ready(&mut waiter);
    ok(&mf(&s, &owner, &["-R", "w", "approve", b]));
    let v: serde_json::Value = answer("the approval", waiter, Some(err));
    assert_eq!(v["event"], "review", "{v}");

    let mut waiter = spawn_wait();
    let err = ready(&mut waiter);
    ok(&mf(&s, &owner, &["-R", "w", "merge", b]));
    let v: serde_json::Value = answer("the merge", waiter, Some(err));
    assert_eq!(v["event"], "merged", "{v}");

    // What already happened is reported at once: the merge, and the merged status.
    let v: serde_json::Value = answer("a merge from before the wait", spawn_wait(), None);
    assert_eq!(v["event"], "merged", "{v}");
    let st = json(&mf(&s, &agent, &["-R", "w", "status", b, "--json"]));
    assert_eq!((st["merged"].as_bool(), st["reasons"][0].as_str()), (Some(true), Some("already merged into main")));
    assert!(ok(&mf(&s, &agent, &["-R", "w", "status", b])).contains("merged:    true"));

    // Nothing happening means a timeout, exit status 2 (on a fresh branch).
    let b = "agent/mf-11-quiet";
    ok(&git(&work, &["checkout", "-q", "-b", b]));
    ok(&git(&work, &["commit", "-q", "--allow-empty", "-m", "quiet"]));
    ok(&git(&work, &["push", "-q", "origin", b]));
    ok(&mf(&s, &agent, &["-R", "w", "ci", "wait", b, "--timeout", "60"])); // let CI finish first
    let quiet = Command::new(MF)
        .args(["-R", "w", "wait", b, "--timeout", "3"])
        .env("MF_URL", &s.url)
        .env("MF_TOKEN", &agent)
        .output()
        .unwrap();
    assert_eq!(quiet.status.code(), Some(2));
}

#[test]
fn notifies_on_review_request_and_stale_requests() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let s = start(&root);
    let inbox = tmp.path().join("inbox");
    // The command appends its event line, and the message it was given on stdin two seconds later:
    // that is the half-written inbox run 2853 read, so what waits on it has to look past the line.
    std::fs::write(
        root.join("notify.toml"),
        format!(
            "command = [\"sh\", \"-c\", \"{{ echo \\\"[$MF_EVENT $MF_ISSUE]\\\"; [ \\\"$MF_EVENT\\\" = ci_failed ] && sleep 2; cat; echo; }} >> {}\"]\n",
            inbox.display()
        ),
    )
    .unwrap();
    let read_inbox = |want: &[&str]| -> String { wait_for_text(want, || std::fs::read_to_string(&inbox).unwrap_or_default()) };

    ok(&mf(&s, &owner, &["repo", "create", "n"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/n.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let b = "agent/mf-12-notify";
    write_ci(&work, "echo ok");
    ok(&git(&work, &["checkout", "-q", "-b", b]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "n"]));
    ok(&git(&work, &["push", "-q", "origin", b]));
    ok(&mf(&s, &agent, &["-R", "n", "ci", "wait", b, "--timeout", "60"]));
    std::thread::sleep(Duration::from_millis(500));
    assert!(!inbox.exists(), "nothing needs the owner yet, so nothing is sent");

    ok(&mf(&s, &agent, &["-R", "n", "review", "request", b]));
    let got = read_inbox(&["[review_requested mf-12]", "Review requested: n/agent/mf-12-notify (mf-12)"]);
    assert!(got.contains("[review_requested mf-12]") && got.contains("Review requested: n/agent/mf-12-notify (mf-12)"), "{got}");

    // Breaking CI on a branch that is up for review tells the owner.
    write_ci(&work, "exit 1");
    ok(&git(&work, &["commit", "-q", "-am", "break"]));
    ok(&git(&work, &["push", "-q", "origin", b]));
    refused(&mf(&s, &agent, &["-R", "n", "ci", "wait", b, "--timeout", "60"]), "red CI");
    let got = read_inbox(&["[ci_failed mf-12]", "which is up for review"]);
    assert!(got.contains("[ci_failed mf-12]") && got.contains("which is up for review"), "{got}");
}

#[test]
fn import_brings_history_in_once_then_the_gate_applies() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let s = start(&root);

    // An existing project: two commits on main, a tag, two other branches.
    let src = tmp.path().join("src");
    ok(&Command::new("git").args(["init", "-q", "-b", "main"]).arg(&src).output().unwrap());
    std::fs::write(src.join("a"), "1").unwrap();
    ok(&git(&src, &["add", "-A"]));
    ok(&git(&src, &["commit", "-q", "-m", "one"]));
    ok(&git(&src, &["tag", "v1"]));
    std::fs::write(src.join("a"), "2").unwrap();
    ok(&git(&src, &["commit", "-q", "-am", "two"]));
    ok(&git(&src, &["branch", "feature/keep"]));
    ok(&git(&src, &["branch", "feature/skip"]));
    // Two branches with work of their own, which CI never saw.
    for b in ["agent/mf-14-old", "feature/other"] {
        ok(&git(&src, &["checkout", "-q", "-b", b, "main"]));
        write_ci(&src, "echo ok");
        ok(&git(&src, &["add", "-A"]));
        ok(&git(&src, &["commit", "-q", "-m", b]));
    }
    ok(&git(&src, &["checkout", "-q", "main"]));
    let main = ok(&git(&src, &["rev-parse", "main"])).trim().to_string();
    let from = src.to_str().unwrap();

    refused(&mf(&s, &owner, &["repo", "import", "proj", "--from", "ext::sh -c touch% /tmp/pwned"]), "ext:: transport");
    // A local path is file transport: refused unless mf.toml allows it (mf-gah.3).
    refused_says(&mf(&s, &owner, &["repo", "import", "proj", "--from", from]), "mf.toml [import]");
    let mut conf = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    conf.push_str("\n[import]\ntransports = [\"file\"]\n");
    std::fs::write(root.join("mf.toml"), conf).unwrap();
    let import = ["repo", "import", "proj", "--from", from, "--branch", "feature/keep", "--branch", "agent/mf-14-old", "--branch", "feature/other"];
    let v = json(&mf(&s, &owner, &[&import[..], &["--json"]].concat()));
    assert_eq!(v["main"], main.as_str());
    assert_eq!(v["tags"], 1);
    let branches = v["branches"].to_string();
    assert!(branches.contains("feature/keep") && !branches.contains("feature/skip"), "{branches}");
    refused(&mf(&s, &owner, &["repo", "import", "proj", "--from", from]), "importing over an existing repo");
    assert!(ok(&mf(&s, &agent, &["repo", "list"])).lines().all(|l| !l.starts_with('.')));

    // From here on, the gate: the imported repo refuses pushes to main and tags.
    let work = tmp.path().join("work");
    let remote = format!("{}/git/proj.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    assert_eq!(ok(&git(&work, &["rev-parse", "HEAD"])).trim(), main);
    ok(&git(&work, &["commit", "-q", "--allow-empty", "-m", "three"]));
    refused(&git(&work, &["push", "-q", "origin", "HEAD:main"]), "push to imported main");
    refused(&git(&work, &["push", "-q", "origin", "HEAD:refs/tags/v2"]), "push a tag to the imported repo");
    ok(&git(&work, &["push", "-q", "origin", "HEAD:agent/mf-13-after-import"]));

    // Imported branches never had CI: the queue says so, not that CI is running.
    let a = |args: &[&str]| mf(&s, &agent, &[&["-R", "proj"], args].concat());
    let o = |args: &[&str]| mf(&s, &owner, &[&["-R", "proj"], args].concat());
    let waiting = |b: &str, want: &str| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let q = json(&a(&["queue", "--all", "--json"]));
            if let Some(i) = q.as_array().unwrap().iter().find(|i| i["ref"] == format!("refs/heads/{b}")).cloned()
                && i["waiting_on"] == want
            {
                return (i["waiting_on"].as_str().unwrap().to_string(), i["why"].as_str().unwrap().to_string());
            }
            assert!(Instant::now() < deadline, "the whole board never showed {b} waiting on {want}: {q}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    assert_eq!(waiting("agent/mf-14-old", "run").0, "run");
    assert!(waiting("feature/other", "run").1.starts_with("no CI yet"));
    // mf-zz6b: mf serve's pass for pushes whose run could not be queued leaves them alone.
    std::thread::sleep(Duration::from_secs(7));
    assert!(waiting("feature/other", "run").1.starts_with("no CI yet"));
    assert!(pending(&root, "proj").is_empty(), "{:?}", pending(&root, "proj"));
    let human = ok(&o(&["queue", "--all", "--by-state"]));
    assert!(human.contains("No CI yet:") && human.contains("proj/feature/other"), "{human}");
    // By issue (the default), branches no one has run CI on are counted, not listed.
    let human = ok(&o(&["queue", "--all"]));
    assert!(human.contains("with no CI yet") && !human.contains("feature/other"), "{human}");

    // `mf ci run` starts it, on any branch, for any token (mf-8n4).
    refused(&a(&["ci", "run", "agent/mf-404-none"]), "CI on a branch that doesn't exist");
    assert!(ok(&a(&["ci", "run", "agent/mf-14-old"])).contains("CI queued"));
    ok(&a(&["ci", "wait", "agent/mf-14-old", "--timeout", "60"]));
    assert_eq!(waiting("agent/mf-14-old", "merge").0, "merge", "green: ready to merge");
    ok(&o(&["ci", "run", "feature/other"]));
    ok(&a(&["ci", "wait", "feature/other", "--timeout", "60"]));
    // A rerun of a passed head keeps its jobs and stays green.
    ok(&a(&["ci", "run", "agent/mf-14-old"]));
    ok(&a(&["ci", "wait", "agent/mf-14-old", "--timeout", "60"]));
}

#[test]
fn workflows_from_the_repo_with_jobs_profiles_and_needs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let s = start(&root);
    // A runner profile on the server: what jobs that say `runs-on: special` get.
    edit_ci(&root, |ci| {
        let p: toml::Table = toml::from_str("[special]\nenv = { GIFT = \"from-the-server\" }\n").unwrap();
        ci.insert("profile".into(), toml::Value::Table(p));
    });
    ok(&mf(&s, &owner, &["repo", "create", "wf"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/wf.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let wfdir = work.join(".mf/workflows");
    std::fs::create_dir_all(&wfdir).unwrap();
    let commit = |branch: &str, files: &[(&str, &str)]| {
        for f in std::fs::read_dir(&wfdir).unwrap() {
            std::fs::remove_file(f.unwrap().path()).unwrap();
        }
        for (name, text) in files {
            std::fs::write(wfdir.join(name), text).unwrap();
        }
        ok(&git(&work, &["checkout", "-q", "-B", branch]));
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "--allow-empty", "-m", branch]));
    };
    let wait = |branch: &str| json(&mf(&s, &agent, &["-R", "wf", "ci", "wait", branch, "--timeout", "180", "--json"]));

    // Two workflows: lint, then test (needs lint, runs on the special profile).
    let lint = "jobs:\n  fmt:\n    steps:\n      - name: check\n        run: echo lint-ok\n";
    let test = "env: { WHO: workflow }\njobs:\n  unit:\n    runs-on: special\n    needs: [build]\n    steps:\n      - run: echo \"gift=$GIFT who=$WHO\"\n  build:\n    steps:\n      - run: mkdir -p sub && echo built > sub/x\n      - working-directory: sub\n        run: test -f x\n";
    let failing = "jobs:\n  build:\n    steps:\n      - run: exit 3\n  unit:\n    needs: build\n    steps:\n      - run: echo never\n";
    let only_main = "on:\n  push:\n    branches: [main]\njobs:\n  a:\n    steps: [{run: 'true'}]\n";
    // Each case its own branch, all pushed at once.
    commit("agent/mf-20-ok", &[("lint.yml", lint), ("test.yaml", test)]);
    commit("agent/mf-21-fail", &[("ci.yml", failing)]);
    commit("agent/mf-22-uses", &[("ci.yml", "jobs:\n  a:\n    steps:\n      - uses: actions/checkout@v4\n")]);
    commit("agent/mf-23-profile", &[("ci.yml", "jobs:\n  a:\n    runs-on: gpu\n    steps: [{run: 'true'}]\n")]);
    commit("agent/mf-24-none", &[]);
    commit("agent/mf-25-filtered", &[("ci.yml", only_main)]);
    let branches = ["agent/mf-20-ok", "agent/mf-21-fail", "agent/mf-22-uses", "agent/mf-23-profile", "agent/mf-24-none", "agent/mf-25-filtered"];
    ok(&git(&work, &[&["push", "-q", "-f", "origin"], &branches[..]].concat()));
    let v = wait("agent/mf-20-ok");
    assert_eq!(v["ci"]["status"], "pass", "{v}");
    let jobs: Vec<String> = v["ci"]["jobs"].as_array().unwrap().iter().map(|j| format!("{}={}", j["job"].as_str().unwrap(), j["status"].as_str().unwrap())).collect();
    assert_eq!(jobs, ["lint/fmt=pass", "test/build=pass", "test/unit=pass"]);
    let run = v["ci"]["run"].as_u64().unwrap().to_string();
    let unit = ok(&mf(&s, &agent, &["-R", "wf", "ci", "log", &run, "--job", "test/unit"]));
    assert!(unit.contains("gift=from-the-server who=workflow"), "{unit}");
    let all = ok(&mf(&s, &agent, &["-R", "wf", "ci", "log", &run]));
    assert!(all.contains("===== lint/fmt") && all.contains("lint-ok") && all.contains("===== test/unit"), "{all}");
    assert!(ok(&mf(&s, &agent, &["-R", "wf", "ci", "status", "agent/mf-20-ok"])).contains("pass      test/unit (special)"));

    // A failing job skips the jobs that need it, and the commit fails.
    let v = wait("agent/mf-21-fail");
    assert_eq!(v["ci"]["status"], "fail");
    assert_eq!(v["ci"]["jobs"][1]["status"], "skipped", "{v}");

    // What mf won't run is an error that says why.
    let v = wait("agent/mf-22-uses");
    assert_eq!(v["ci"]["status"], "error");
    assert!(v["ci"]["summary"].as_str().unwrap().contains(".mf/workflows/ci.yml"), "{v}");
    let v = wait("agent/mf-23-profile");
    assert!(v["ci"]["summary"].as_str().unwrap().contains("\"gpu\" is not a runner profile"), "{v}");
    let v = wait("agent/mf-24-none");
    assert!(v["ci"]["summary"].as_str().unwrap().contains("no workflows in .mf/workflows"), "{v}");
    let v = wait("agent/mf-25-filtered");
    assert!(v["ci"]["summary"].as_str().unwrap().contains("no workflow job runs on a push to agent/mf-25-filtered"), "{v}");
}

#[test]
fn overlays_are_writable_in_the_job_and_untouched_on_the_host() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    if !s.sandboxed {
        return; // overlays are a bubblewrap feature
    }
    let cache = tmp.path().join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("seed"), "from-host").unwrap();
    edit_ci(&root, |ci| {
        let p: toml::Table = toml::from_str(&format!("[ov]\noverlays = [\"{}:/tmp/cache\"]\n", cache.display())).unwrap();
        ci.insert("profile".into(), toml::Value::Table(p));
    });
    ok(&mf(&s, &owner, &["repo", "create", "ov"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/ov.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    std::fs::create_dir_all(work.join(".mf/workflows")).unwrap();
    std::fs::write(work.join(".mf/workflows/ci.yml"), "jobs:\n  a:\n    runs-on: ov\n    steps:\n      - run: grep -q from-host /tmp/cache/seed && echo changed > /tmp/cache/seed && touch /tmp/cache/lock\n").unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "ov"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "ov"]));
    ok(&git(&work, &["push", "-q", "origin", "ov"]));
    let w = mf(&s, &owner, &["-R", "ov", "ci", "wait", "ov", "--timeout", "60", "--json"]);
    assert_eq!(json(&w)["ci"]["status"], "pass", "{}", json(&w));
    assert_eq!(std::fs::read_to_string(cache.join("seed")).unwrap(), "from-host");
    assert!(!cache.join("lock").exists());
}

#[test]
fn a_merge_runs_main_s_own_jobs_and_keeps_what_passed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "pm"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/pm.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let wf = work.join(".mf/workflows");
    std::fs::create_dir_all(&wf).unwrap();
    std::fs::write(wf.join("ci.yml"), "jobs:\n  test:\n    steps: [{run: echo tested}]\n").unwrap();
    std::fs::write(wf.join("build.yml"), "on:\n  push:\n    branches: [main]\njobs:\n  build:\n    steps: [{run: 'echo build-witness: $MF_SHA'}]\n").unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-30-x"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "x"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-30-x"]));
    let v = json(&mf(&s, &agent, &["-R", "pm", "ci", "wait", "agent/mf-30-x", "--json"]));
    let jobs = |v: &serde_json::Value| -> Vec<String> {
        v["ci"]["jobs"].as_array().unwrap().iter().map(|j| format!("{}={}", j["job"].as_str().unwrap(), j["status"].as_str().unwrap())).collect()
    };
    assert_eq!(jobs(&v), ["ci/test=pass"], "the branch runs only what isn't filtered to main");
    let branch_run = v["ci"]["run"].as_u64().unwrap();
    ok(&mf(&s, &owner, &["-R", "pm", "approve", "agent/mf-30-x"]));
    ok(&mf(&s, &owner, &["-R", "pm", "merge", "agent/mf-30-x"]));

    // The merge queued main's run: build runs, test is kept from the branch's run.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let v = loop {
        let v = json(&mf(&s, &agent, &["-R", "pm", "ci", "wait", "main", "--json"]));
        if v["ci"]["jobs"].as_array().unwrap().len() == 2 || std::time::Instant::now() > deadline {
            break v;
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    };
    assert_eq!(v["ci"]["status"], "pass", "{v}");
    assert_eq!(jobs(&v), ["build/build=pass", "ci/test=pass"], "{v}");
    let main_run = v["ci"]["run"].as_u64().unwrap();
    assert!(main_run > branch_run);
    assert_eq!(v["ci"]["git_ref"].as_str().or(v["ci"]["ref"].as_str()), Some("refs/heads/main"), "{v}");
    assert_eq!(v["ci"]["jobs"][1]["run"].as_u64(), Some(branch_run), "the kept job points at its run's log");
    let sha = v["sha"].as_str().unwrap().to_string();
    let log = ok(&mf(&s, &agent, &["-R", "pm", "ci", "log", &main_run.to_string(), "--job", "build/build"]));
    assert!(log.contains(&format!("build-witness: {sha}")), "{log}");
    assert!(ok(&mf(&s, &agent, &["-R", "pm", "ci", "log", &branch_run.to_string(), "--job", "ci/test"])).contains("tested"));

    // A merge that adds no job leaves the verdict alone: no new run.
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-31-y"]));
    std::fs::remove_file(wf.join("build.yml")).unwrap();
    ok(&git(&work, &["commit", "-q", "-am", "y"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-31-y"]));
    let v = json(&mf(&s, &agent, &["-R", "pm", "ci", "wait", "agent/mf-31-y", "--json"]));
    let run = v["ci"]["run"].as_u64().unwrap();
    ok(&mf(&s, &owner, &["-R", "pm", "approve", "agent/mf-31-y"]));
    ok(&mf(&s, &owner, &["-R", "pm", "merge", "agent/mf-31-y"]));
    std::thread::sleep(std::time::Duration::from_secs(2));
    let v = json(&mf(&s, &agent, &["-R", "pm", "ci", "wait", "main", "--json"]));
    assert_eq!(v["ci"]["run"].as_u64(), Some(run), "{v}");
    assert_eq!(jobs(&v), ["ci/test=pass"]);
}

#[test]
fn mf_update_replaces_the_client_with_the_newest_build_checked_against_its_sha256() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    ok(&mf(&s, &owner, &["repo", "create", "microforge"]));
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    let fake = dist.join("mf");
    // An older version whose stored bytes are tampered with after upload: its sha256 no longer
    // matches the package's record.
    let bad = "a".repeat(40);
    std::fs::write(&fake, b"tampered after upload\n").unwrap();
    ok(&mf(&s, &owner, &["-R", "microforge", "package", "upload", "mf-main", &bad, fake.to_str().unwrap()]));
    let bad_file = root.join("packages/microforge/mf-main").join(&bad).join("mf");
    std::fs::write(&bad_file, b"not what was published\n").unwrap();
    // The newest build, which mf update should choose by default.
    let good = "b".repeat(40);
    let fresh = b"#!/bin/sh\necho the newer mf\n";
    std::fs::write(&fake, fresh).unwrap();
    ok(&mf(&s, &owner, &["-R", "microforge", "package", "upload", "mf-main", &good, fake.to_str().unwrap()]));
    let want = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(fresh));

    let run = |bin: &Path, args: &[&str], bin_dir: Option<&Path>| -> Output {
        let mut c = Command::new(bin);
        c.args(args).env("MF_URL", &s.url).env("MF_TOKEN", &owner).env_remove("MF_REPO").current_dir(outside_any_checkout());
        match bin_dir {
            Some(d) => c.env("MF_BIN_DIR", d),
            None => c.env_remove("MF_BIN_DIR"),
        };
        c.output().unwrap()
    };
    // A writable running binary is replaced in place; first a wrong sha256 leaves it alone.
    let cur_dir = tmp.path().join("cur");
    std::fs::create_dir_all(&cur_dir).unwrap();
    let cur = cur_dir.join("mf");
    std::fs::copy(MF, &cur).unwrap();
    std::fs::set_permissions(&cur, std::fs::Permissions::from_mode(0o755)).unwrap();
    let before = std::fs::read(&cur).unwrap();
    refused_says(&run(&cur, &["update", "--version", &bad, "--allow-unsigned"], None), "sha256");
    assert_eq!(std::fs::read(&cur).unwrap(), before, "a wrong sha256 leaves the old binary in place, --allow-unsigned too");
    // An unsigned build is refused unless --allow-unsigned is given, and then says it is unsigned.
    let err = refused(&run(&cur, &["update"], None), "an unsigned build is refused");
    assert!(err.contains("mf.sig") && err.contains("nothing was changed") && err.contains("--allow-unsigned"), "{err}");
    assert_eq!(std::fs::read(&cur).unwrap(), before, "an unsigned build without the flag leaves the old binary in place");
    let said = ok(&run(&cur, &["update", "--allow-unsigned"], None));
    assert!(said.contains(cur.to_str().unwrap()) && said.contains("unsigned"), "{said}");
    assert_eq!(std::fs::read(&cur).unwrap(), fresh, "--allow-unsigned installs the newest unsigned mf-main mf");
    assert_eq!(hex::encode(<sha2::Sha256 as sha2::Digest>::digest(fresh)), want);

    // A read-only directory holding a writable running binary falls back to $MF_BIN_DIR, saying
    // how to PATH it; the running binary stays as it was.
    let ro_dir = tmp.path().join("ro");
    std::fs::create_dir_all(&ro_dir).unwrap();
    let ro = ro_dir.join("mf");
    std::fs::copy(MF, &ro).unwrap();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let bin_dir = tmp.path().join("bin");
    let err = refused(&run(&ro, &["update"], Some(&bin_dir)), "an unsigned build into the fallback is refused too");
    assert!(err.contains("mf.sig") && err.contains("nothing was changed") && err.contains("--allow-unsigned"), "{err}");
    assert!(!bin_dir.exists(), "the fallback stays untouched without the flag");
    assert_eq!(std::fs::read(&ro).unwrap(), before);
    let said = ok(&run(&ro, &["update", "--allow-unsigned"], Some(&bin_dir)));
    let wrote = bin_dir.join("mf");
    assert!(said.contains(wrote.to_str().unwrap()) && said.contains("PATH") && said.contains("unsigned"), "{said}");
    assert_eq!(std::fs::read(&wrote).unwrap(), fresh);
    assert_eq!(std::fs::read(&ro).unwrap(), before, "the running binary stays as it was");
    assert_eq!(std::fs::metadata(&wrote).unwrap().permissions().mode() & 0o111, 0o111);

    // A newer version with an mf.sig that doesn't verify against the pinned key is refused before
    // anything is written: the old binary and the install dir are left alone.
    let bad_sig = "c".repeat(40);
    let fresh2 = b"#!/bin/sh\necho should not be installed\n";
    std::fs::write(&fake, fresh2).unwrap();
    let sig = dist.join("mf.sig");
    std::fs::write(&sig, b"not a release signature").unwrap();
    ok(&mf(&s, &owner, &["-R", "microforge", "package", "upload", "mf-main", &bad_sig, fake.to_str().unwrap()]));
    ok(&mf(&s, &owner, &["-R", "microforge", "package", "upload", "mf-main", &bad_sig, sig.to_str().unwrap()]));
    let bin_dir2 = tmp.path().join("bin2");
    refused_says(&run(&ro, &["update", "--version", &bad_sig], Some(&bin_dir2)), "release signature");
    refused_says(&run(&ro, &["update", "--version", &bad_sig, "--allow-unsigned"], Some(&bin_dir2)), "release signature");
    assert!(!bin_dir2.join("mf").exists(), "a bad signature writes nothing, with or without --allow-unsigned");
    assert_eq!(std::fs::read(&ro).unwrap(), before);
    std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn packages_and_commits_for_installations() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let reader = token(&root, "box", "reader");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "pk"]));
    let work = tmp.path().join("work");
    let remote = |tok: &str| format!("{}/git/pk.git", s.url.replace("http://", &format!("http://u:{tok}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote(&agent)]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-40-a"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "a"]));
    let first = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    ok(&git(&work, &["commit", "-q", "--allow-empty", "-m", "b"]));
    let second = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-40-a"]));
    ok(&mf(&s, &agent, &["-R", "pk", "ci", "wait", "agent/mf-40-a"]));

    // Commits: unknown to main until merged; then on it, with how far behind.
    let c = json(&mf(&s, &reader, &["-R", "pk", "--json", "commit", &first[..10]]));
    assert_eq!((c["sha"].as_str(), c["on_main"].as_bool()), (Some(first.as_str()), Some(false)), "{c}");
    ok(&mf(&s, &owner, &["-R", "pk", "approve", "agent/mf-40-a"]));
    ok(&mf(&s, &owner, &["-R", "pk", "merge", "agent/mf-40-a"]));
    let c = json(&mf(&s, &reader, &["-R", "pk", "--json", "commit", &first, "--since", &first[..8]]));
    assert_eq!((c["on_main"].as_bool(), c["behind_main"].as_u64(), c["descends"].as_bool()), (Some(true), Some(1), Some(true)), "{c}");
    let c = json(&mf(&s, &reader, &["-R", "pk", "--json", "commit", &first, "--since", &second]));
    assert_eq!(c["descends"].as_bool(), Some(false), "{c}");
    let c = json(&mf(&s, &reader, &["-R", "pk", "--json", "commit", "main"]));
    assert_eq!((c["sha"].as_str(), c["behind_main"].as_u64()), (Some(second.as_str()), Some(0)));
    assert_eq!((c["ci"]["status"].as_str(), c["ci"]["sha"].as_str()), (Some("pass"), Some(second.as_str())), "{c}");
    refused_says(&mf(&s, &reader, &["-R", "pk", "commit", "main~1"]), "a commit id");
    refused_says(&mf(&s, &reader, &["-R", "pk", "commit", &"0".repeat(40)]), "no commit");

    // Packages: the owner publishes; files never change; any token reads.
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    std::fs::write(dist.join("app.tar.gz"), vec![7u8; 300_000]).unwrap();
    std::fs::write(dist.join("app.tar.gz.sig"), "sig").unwrap();
    let a = dist.join("app.tar.gz");
    let sig = dist.join("app.tar.gz.sig");
    // Any token publishes (mf-8n4).
    ok(&mf(&s, &agent, &["-R", "pk", "package", "upload", "builds", &first, a.to_str().unwrap()]));
    refused_says(&mf(&s, &owner, &["-R", "pk", "package", "upload", "builds", &first, a.to_str().unwrap()]), "files never change");
    ok(&mf(&s, &owner, &["-R", "pk", "package", "upload", "builds", &first, sig.to_str().unwrap()]));
    ok(&mf(&s, &owner, &["-R", "pk", "package", "upload", "builds", &second, a.to_str().unwrap()]));
    refused(&mf(&s, &owner, &["-R", "pk", "package", "upload", "builds", "../x", a.to_str().unwrap()]), "");
    let versions = json(&mf(&s, &reader, &["-R", "pk", "--json", "package", "list", "builds"]));
    let order: Vec<&str> = versions.as_array().unwrap().iter().map(|v| v["version"].as_str().unwrap()).collect();
    assert_eq!(order, [second.as_str(), first.as_str()], "newest first");
    let v = json(&mf(&s, &reader, &["-R", "pk", "--json", "package", "show", "builds", &first]));
    assert_eq!(v["files"].as_array().unwrap().len(), 2);
    assert_eq!(v["created_by"], "alex");
    // The packages UI (mf-2wg): the page for the repo, and each version's pin, signature and
    // provenance in the API it reads.
    let page = ureq::get(&format!("{}/ui/packages/pk", s.url)).set("Authorization", &format!("Bearer {reader}")).call().unwrap().into_string().unwrap();
    assert!(page.contains("mfSection('Packages: ' + repo, rows") && page.contains("/api/repos/' + encodeURIComponent(repo) + '/packages"), "{page}");
    let pv: serde_json::Value = ureq::get(&format!("{}/api/repos/pk/packages/builds", s.url)).set("Authorization", &format!("Bearer {reader}")).call().unwrap().into_json().unwrap();
    let first_v = pv.as_array().unwrap().iter().find(|v| v["version"] == first.as_str()).unwrap();
    assert_eq!((first_v["pinned"].as_bool(), first_v["signed"].as_bool(), first_v["commit"].as_str()), (Some(false), Some(true), Some(first.as_str())), "{pv}");
    let list: serde_json::Value = ureq::get(&format!("{}/api/repos/pk/packages", s.url)).set("Authorization", &format!("Bearer {reader}")).call().unwrap().into_json().unwrap();
    assert_eq!((list[0]["newest"].as_str(), list[0]["versions"].as_u64(), list[0]["pinned"].as_u64()), (Some(second.as_str()), Some(2), Some(0)), "{list}");
    let got = tmp.path().join("got.tar.gz");
    ok(&mf(&s, &reader, &["-R", "pk", "package", "download", "builds", &first, "app.tar.gz", "-o", got.to_str().unwrap()]));
    assert_eq!(std::fs::read(&got).unwrap(), std::fs::read(&a).unwrap());
    refused_says(&mf(&s, &reader, &["-R", "pk", "package", "download", "builds", &first, "nope"]), "no file nope");

    // A reader clones, and never pushes (mf-gah.1).
    let rclone = tmp.path().join("rclone");
    ok(&Command::new("git").args(["clone", "-q", &remote(&reader)]).arg(&rclone).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    ok(&git(&rclone, &["checkout", "-q", "-b", "agent/mf-41-r"]));
    assert!(!git(&rclone, &["push", "-q", "origin", "agent/mf-41-r"]).status.success(), "a reader pushed");

    // A whole version is deleted.
    ok(&mf(&s, &owner, &["-R", "pk", "package", "delete", "builds", &second]));
    refused_says(&mf(&s, &reader, &["-R", "pk", "package", "show", "builds", &second]), "no version");
    let pk = json(&mf(&s, &reader, &["-R", "pk", "--json", "package", "list"]));
    assert_eq!(pk[0]["versions"], 1, "{pk}");
}

#[test]
fn tags_are_on_main_and_never_move() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let reader = token(&root, "installation", "reader");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "t"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/t.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &agent, &[&["-R", "t"], args].concat());
    let o = |args: &[&str]| mf(&s, &owner, &[&["-R", "t"], args].concat());

    // main has one commit; a branch has another, not on main.
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-1-first"]));
    write_ci(&work, "echo ok");
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "first"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-1-first"]));
    ok(&a(&["ci", "wait", "agent/mf-1-first", "--timeout", "60"]));
    ok(&o(&["approve", "agent/mf-1-first"]));
    ok(&o(&["merge", "agent/mf-1-first"]));
    let main = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    ok(&git(&work, &["commit", "-q", "--allow-empty", "-m", "second"]));
    ok(&git(&work, &["push", "-q", "origin", "HEAD:agent/mf-2-second"]));
    let off_main = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();

    refused_says(&a(&["tag", "create", "v0.0.1", &main]), "only an owner");
    refused_says(&o(&["tag", "create", "v0.1.0", &off_main]), "not on main");
    for bad in ["-x", "a..b", "refs/tags/v1", "v1 2", "v1.lock"] {
        refused(&o(&["tag", "create", bad, &main]), bad);
    }
    refused(&o(&["tag", "create", "v1", "HEAD~1"]), "ref syntax as the commit");
    assert!(ok(&o(&["tag", "create", "v0.1.0", &main[..10], "-m", "first release"])).contains("tagged v0.1.0"));
    refused_says(&o(&["tag", "create", "v0.1.0", "main"]), "tags never move");
    ok(&o(&["tag", "create", "v0.2.0", "main"]));

    // Anyone reads them: the list, and git.
    let list = json(&mf(&s, &reader, &["-R", "t", "tag", "list", "--json"]));
    let names: Vec<_> = list.as_array().unwrap().iter().map(|t| t["tag"].as_str().unwrap().to_string()).collect();
    assert_eq!(names, ["v0.1.0", "v0.2.0"]);
    assert_eq!(list[0]["sha"], main.as_str());
    assert_eq!(list[0]["message"], "first release");
    ok(&git(&work, &["fetch", "-q", "--tags", "origin"]));
    assert_eq!(ok(&git(&work, &["rev-parse", "v0.1.0^{commit}"])).trim(), main);
    let msg = ok(&git(&work, &["tag", "-l", "--format=%(contents)", "v0.1.0"]));
    assert!(msg.contains("first release") && msg.contains("Tagged by alex through microforge."), "{msg}");

    // A pushed tag still has to pass the checks: moving or deleting a protected one, or creating
    // one off main, is refused, the owner's included.
    let owner_remote = format!("{}/git/t.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    refused(&git(&work, &["push", "-q", &owner_remote, "HEAD:refs/tags/v9"]), "pushing a tag");
    refused(&git(&work, &["push", "-q", "-f", &owner_remote, &format!("{off_main}:refs/tags/v0.1.0")]), "moving a tag");
    refused(&git(&work, &["push", "-q", &owner_remote, ":refs/tags/v0.1.0"]), "deleting a tag");
}

#[test]
fn records_name_who_acted_and_for_whom() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let out = Command::new(MF).args(["token", "add", "--user", "alex", "--role", "agent", "--agent", "claude", "--root"]).arg(&root).output().unwrap();
    let claude = ok(&out).trim().to_string();
    refused(&Command::new(MF).args(["token", "add", "--user", "alex", "--role", "owner", "--agent", "x", "--root"]).arg(&root).output().unwrap(), "an owner token naming an agent");
    // mf-spl.7.3: --user names one of mf's people; a typo makes no one.
    let typo = Command::new(MF).args(["token", "add", "--user", "alexx", "--role", "agent", "--root"]).arg(&root).output().unwrap();
    assert!(!typo.status.success() && String::from_utf8_lossy(&typo.stderr).contains("--new-person"), "{}", String::from_utf8_lossy(&typo.stderr));
    let listed = ok(&Command::new(MF).args(["person", "list", "--root"]).arg(&root).output().unwrap());
    assert!(listed.lines().any(|l| l == "alex active, admin") && !listed.contains("alexx"), "{listed}");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "at"]));
    assert!(ok(&mf(&s, &claude, &["whoami"])).starts_with("claude for alex"));
    let who = json(&mf(&s, &claude, &["whoami", "--json"]));
    assert_eq!((who["user"].as_str(), who["agent"].as_str()), (Some("alex"), Some("claude")));

    let work = tmp.path().join("work");
    let remote = format!("{}/git/at.git", s.url.replace("http://", &format!("http://claude:{claude}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-1-x"]));
    write_ci(&work, "echo ok");
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "x"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-1-x"]));
    let c = |args: &[&str]| mf(&s, &claude, &[&["-R", "at"], args].concat());
    ok(&c(&["ci", "wait", "agent/mf-1-x", "--timeout", "60"]));
    let ci = json(&c(&["ci", "status", "agent/mf-1-x", "--json"]));
    assert_eq!((ci["ci"]["pushed_by"].as_str(), ci["ci"]["on_behalf_of"].as_str()), (Some("claude"), Some("alex")), "{ci}");
    ok(&c(&["review", "request", "agent/mf-1-x"]));
    ok(&mf(&s, &owner, &["-R", "at", "approve", "agent/mf-1-x"]));

    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();
    let notes = ok(&Command::new("git").arg("--git-dir").arg(root.join("repos/at.git")).args(["notes", "--ref", "refs/notes/review", "show", &sha]).output().unwrap());
    let reviews: serde_json::Value = serde_json::from_str(&notes).unwrap();
    assert_eq!((reviews[0]["verdict"].as_str(), reviews[0]["actor"].as_str(), reviews[0]["on_behalf_of"].as_str()), (Some("request"), Some("claude"), Some("alex")));
    assert_eq!((reviews[1]["verdict"].as_str(), reviews[1]["actor"].as_str()), (Some("approve"), Some("alex")));
    assert!(reviews[1].get("on_behalf_of").is_none(), "a person acting for themself: {reviews}");
}

#[test]
fn the_audit_log_records_decisions_and_shows_tampering() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "au"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/au.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &agent, &[&["-R", "au"], args].concat());
    let o = |args: &[&str]| mf(&s, &owner, &[&["-R", "au"], args].concat());
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-1-x"]));
    write_ci(&work, "echo ok");
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "x"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-1-x"]));
    ok(&a(&["ci", "wait", "agent/mf-1-x", "--timeout", "60"]));
    ok(&a(&["review", "request", "agent/mf-1-x"]));
    ok(&o(&["approve", "agent/mf-1-x"]));
    ok(&o(&["merge", "agent/mf-1-x"]));
    ok(&o(&["tag", "create", "v1", "main"]));
    let f = tmp.path().join("build.tar.gz");
    std::fs::write(&f, "bytes").unwrap();
    ok(&o(&["package", "upload", "p", "1", f.to_str().unwrap()]));
    ok(&o(&["package", "delete", "p", "1"]));

    let log = json(&a(&["audit", "show", "--json"]));
    assert_eq!(log["verified"], true, "{log}");
    let events: Vec<String> = log["lines"].as_array().unwrap().iter().map(|l| format!("{} {}", l["event"].as_str().unwrap(), l["verdict"].as_str().unwrap_or(""))).collect();
    assert_eq!(events, ["repo_create ", "review request", "review approve", "merge ", "tag ", "package_upload ", "package_delete "]);
    let merge = &log["lines"][3];
    assert_eq!((merge["actor"].as_str(), merge["role"].as_str(), merge["ref"].as_str()), (Some("alex"), Some("owner"), Some("refs/heads/agent/mf-1-x")));
    // An unnamed token is its person acting themself (mf-8n4); named agents' records say whom for.
    assert!(log["lines"][1]["on_behalf_of"].is_null(), "{}", log["lines"][1]);
    assert!(ok(&a(&["audit", "show", "--tail", "2"])).contains("verified: the chain is whole"));

    // A mirror clone carries it, and checks it with no server.
    let mirror = tmp.path().join("mirror.git");
    ok(&Command::new("git").args(["clone", "-q", "--mirror", &remote]).arg(&mirror).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    assert!(ok(&Command::new(MF).args(["audit", "verify", "--git-dir"]).arg(&mirror).output().unwrap()).contains("7 line(s)"));

    // No push may write it, the owner's included.
    let owner_remote = format!("{}/git/au.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    refused(&git(&work, &["push", "-q", "-f", &owner_remote, "HEAD:refs/mf/audit"]), "pushing the audit ref");

    // Rewriting it on the server's disk (dropping the merge line) shows.
    let bare = root.join("repos/au.git");
    let g = |args: &[&str]| {
        let mut c = Command::new("git");
        c.arg("--git-dir").arg(&bare).args(args).env("GIT_AUTHOR_NAME", "x").env("GIT_AUTHOR_EMAIL", "x@x").env("GIT_COMMITTER_NAME", "x").env("GIT_COMMITTER_EMAIL", "x@x");
        ok(&c.output().unwrap()).trim().to_string()
    };
    let text = g(&["cat-file", "blob", "refs/mf/audit:audit.jsonl"]);
    let forged: String = text.lines().enumerate().filter(|(i, _)| *i != 3).map(|(_, l)| format!("{l}\n")).collect();
    let forged_file = tmp.path().join("forged");
    std::fs::write(&forged_file, &forged).unwrap();
    let blob = g(&["hash-object", "-w", forged_file.to_str().unwrap()]);
    let tree = ok(&{
        let mut c = Command::new("git");
        c.arg("--git-dir").arg(&bare).arg("mktree").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
        let mut ch = c.spawn().unwrap();
        use std::io::Write;
        ch.stdin.take().unwrap().write_all(format!("100644 blob {blob}\taudit.jsonl\n").as_bytes()).unwrap();
        ch.wait_with_output().unwrap()
    })
    .trim()
    .to_string();
    let parent = g(&["rev-parse", "refs/mf/audit~1"]);
    let c = g(&["commit-tree", &tree, "-p", &parent, "-m", "forged"]);
    g(&["update-ref", "refs/mf/audit", &c]);
    let log = json(&a(&["audit", "show", "--json"]));
    assert_ne!(log["verified"], true, "a dropped line must not verify: {log}");
    refused(&Command::new(MF).args(["audit", "verify", "--git-dir"]).arg(&bare).output().unwrap(), "a rewritten log");

    // Token changes go to the server's own log.
    let tlog = root.join("audit.jsonl");
    let tl = std::fs::read_to_string(&tlog).unwrap();
    assert_eq!(tl.lines().count(), 2, "{tl}");
    assert!(tl.contains("\"event\":\"token_add\"") && !tl.contains(&owner), "{tl}");
    let out = ok(&Command::new(MF).args(["audit", "verify", "--file"]).arg(&tlog).output().unwrap());
    let head = out.split("head ").nth(1).unwrap().split_whitespace().next().unwrap().to_string();
    // The first line edited breaks the chain; the last shows against the head kept.
    std::fs::write(&tlog, tl.replacen("\"role\":\"owner\"", "\"role\":\"reader\"", 1)).unwrap();
    refused(&Command::new(MF).args(["audit", "verify", "--file"]).arg(&tlog).output().unwrap(), "an edited token log");
    std::fs::write(&tlog, tl.replacen("\"role\":\"agent\"", "\"role\":\"owner\"", 1)).unwrap();
    ok(&Command::new(MF).args(["audit", "verify", "--file"]).arg(&tlog).output().unwrap());
    refused(&Command::new(MF).args(["audit", "verify", "--file"]).arg(&tlog).args(["--expect", &head]).output().unwrap(), "an edited last line");
}

#[test]
fn tokens_limited_to_repos_expire_and_can_be_revoked() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let add = |args: &[&str]| Command::new(MF).args(["token", "add"]).args(args).arg("--root").arg(&root).output().unwrap();
    let scoped = ok(&add(&["--user", "alex", "--role", "agent", "--repos", "a", "--expires", "2h"])).trim().to_string();
    refused(&add(&["--user", "alex", "--role", "agent", "--expires", "2000-01-01T00:00:00Z"]), "an expiry already past");
    refused(&add(&["--user", "alex", "--role", "agent", "--repos", "../x"]), "a bad repo name");
    let s = start(&root);
    for r in ["a", "b"] {
        ok(&mf(&s, &owner, &["repo", "create", r]));
    }

    // It reaches its repo, by git and the API, and no other.
    let url = |r: &str| format!("{}/git/{r}.git", s.url.replace("http://", &format!("http://agent:{scoped}@")));
    let clone = |r: &str| Command::new("git").args(["clone", "-q", &url(r)]).arg(tmp.path().join(r)).env("GIT_TERMINAL_PROMPT", "0").output().unwrap();
    ok(&clone("a"));
    refused(&clone("b"), "cloning a repo outside the token's");
    assert_eq!(json(&mf(&s, &scoped, &["repo", "list", "--json"])), serde_json::json!(["a"]));
    refused_says(&mf(&s, &scoped, &["-R", "b", "tag", "list"]), "may not use the repo");
    refused(&mf(&s, &scoped, &["-R", "b", "queue"]), "the queue of a repo outside the token's");
    ok(&mf(&s, &scoped, &["-R", "a", "tag", "list"]));
    let who = ok(&mf(&s, &scoped, &["whoami"]));
    assert!(who.contains("only the repos a") && who.contains("expires "), "{who}");

    // The list shows ids, never tokens; revoking one ends it at once.
    let list = json(&Command::new(MF).args(["--json", "token", "list", "--root"]).arg(&root).output().unwrap());
    let row = list.as_array().unwrap().iter().find(|t| t["repos"] == serde_json::json!(["a"])).unwrap().clone();
    let raw = std::fs::read(root.join("mf.db")).unwrap();
    assert!(!list.to_string().contains(&scoped) && !raw.windows(scoped.len()).any(|w| w == scoped.as_bytes()));
    ok(&Command::new(MF).args(["token", "revoke", row["id"].as_str().unwrap(), "--root"]).arg(&root).output().unwrap());
    refused_says(&mf(&s, &scoped, &["whoami"]), "a valid token is required");
    let log = std::fs::read_to_string(root.join("audit.jsonl")).unwrap();
    assert!(log.contains("\"event\":\"token_revoke\"") && log.contains("\"repos\":[\"a\"]"), "{log}");

    // An expired token is told so.
    let late = ok(&add(&["--user", "alex", "--role", "agent", "--expires", "1h"])).trim().to_string();
    // Its expiry moved into the past, in the server's database (mf.db, mf-chb.1).
    let db = rusqlite::Connection::open(root.join("mf.db")).unwrap();
    db.busy_timeout(Duration::from_secs(10)).unwrap();
    db.execute("UPDATE tokens SET expires = '2001-01-01T00:00:00Z' WHERE expires IS NOT NULL", []).unwrap();
    drop(db);
    refused_says(&mf(&s, &late, &["whoami"]), "expired");
    ok(&mf(&s, &owner, &["whoami"]));
}

#[test]
fn a_run_the_server_stopped_mid_job_runs_again_after_restart_by_itself() {
    // mf-26g: a restart is no verdict. The restarted server queues the run again (its passed job
    // kept), with no `mf ci run`, so nothing (the merge queue included) reads it as a failure.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let s = start(&root);
    // Jobs on this first server are slow: the server is stopped while `slow` runs.
    edit_ci(&root, |ci| {
        ci["env"].as_table_mut().unwrap().insert("SLOW".into(), "1".into());
    });
    ok(&mf(&s, &owner, &["repo", "create", "ir"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/ir.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let wf = "jobs:\n  quick:\n    steps: [{run: 'true'}]\n  slow:\n    needs: quick\n    steps:\n      - run: if [ -n \"${SLOW:-}\" ]; then sleep 120; fi\n";
    std::fs::create_dir_all(work.join(".mf/workflows")).unwrap();
    std::fs::write(work.join(".mf/workflows/ci.yml"), wf).unwrap();
    let branch = "agent/mf-c42-interrupted";
    ok(&git(&work, &["checkout", "-q", "-B", branch]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "slow"]));
    ok(&git(&work, &["push", "-q", "origin", branch]));
    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();

    let bare = root.join("repos/ir.git");
    let note = || -> serde_json::Value {
        let o = Command::new("git").arg("--git-dir").arg(&bare).args(["notes", "--ref", "refs/notes/ci", "show", &sha]).output().unwrap();
        serde_json::from_slice(&o.stdout).unwrap_or(serde_json::Value::Null)
    };
    let deadline = Instant::now() + Duration::from_secs(120);
    while note()["jobs"][1]["status"] != "running" {
        assert!(Instant::now() < deadline, "slow never started: {}", note());
        std::thread::sleep(Duration::from_millis(100));
    }
    // The job's working directory is on the data root's disk (made just after "running", so
    // wait for it: under load it can lag), and the kill leaves it behind.
    let work = root.join("work");
    let left = || std::fs::read_dir(&work).map(|d| d.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("mf-ci-")).count()).unwrap_or(0);
    let deadline = Instant::now() + Duration::from_secs(120);
    while left() == 0 {
        assert!(Instant::now() < deadline, "the job's directory never appeared under MF_ROOT/work");
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(s); // killed mid-job, as a restart does
    assert!(left() >= 1, "the killed job's directory is under MF_ROOT/work");

    // Before restarting: the note still says running, and nothing would rerun it.
    assert_eq!(note()["status"], "running");
    let s = start(&root); // a fresh mf.toml without SLOW: jobs are quick now
    // It's never an error: queued again, then run again, by itself.
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut seen = vec![];
    loop {
        let n = note();
        let st = n["status"].as_str().unwrap_or("").to_string();
        assert!(st != "error" && st != "fail", "a restart is no verdict: {n}");
        if seen.last() != Some(&st) {
            seen.push(st.clone());
        }
        if st == "pass" {
            assert_ne!(n["run"], serde_json::json!(null));
            break;
        }
        assert!(Instant::now() < deadline, "it never ran again: {n}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let v = json(&mf(&s, &agent, &["-R", "ir", "ci", "wait", branch, "--timeout", "60", "--json"]));
    assert_eq!(v["ci"]["status"], "pass", "{v}");
    let jobs = v["ci"]["jobs"].as_array().unwrap();
    let quick = jobs.iter().find(|j| j["job"] == "ci/quick").unwrap();
    let slow = jobs.iter().find(|j| j["job"] == "ci/slow").unwrap();
    assert_eq!(slow["status"], "pass", "{v}");
    assert_eq!(slow["attempt"], 2, "the cut-off job ran again: {v}");
    assert_eq!(quick["attempt"], 1, "the job that passed was kept: {v}");
    // ...and the restarted server swept the stopped one's working directory.
    let deadline = Instant::now() + Duration::from_secs(120);
    while left() > 0 {
        assert!(Instant::now() < deadline, "the stopped server's working directory is still there");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_restart_during_a_queued_branchs_test_doesnt_drop_it_from_the_queue() {
    // mf-26g, 2026-12-05: a reboot cut off a merge queue candidate's run, the run read as failed,
    // and the queue dropped the branch. Now the restarted server runs it again and it merges.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let tok = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &tok, &["repo", "create", "rq"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/rq.git", s.url.replace("http://", &format!("http://agent:{tok}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let commit = |branch: &str, base: Option<&str>, file: &str| {
        match base {
            None => ok(&git(&work, &["checkout", "-q", "-b", branch])),
            Some(b) => ok(&git(&work, &["checkout", "-q", "-B", branch, b])),
        };
        write_ci(&work, "if [ -n \"${SLOW:-}\" ]; then sleep 120; fi");
        std::fs::write(work.join(file), "x\n").unwrap();
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", branch]));
        ok(&git(&work, &["push", "-q", "origin", branch]));
        let ci = json(&mf(&s, &tok, &["-R", "rq", "ci", "wait", branch, "--timeout", "60", "--json"]));
        assert_eq!(ci["ci"]["status"], "pass", "{ci}");
    };
    commit("agent/mf-90-base", None, "base");
    ok(&mf(&s, &tok, &["-R", "rq", "merge", "agent/mf-90-base"]));
    commit("agent/mf-91-a", Some("agent/mf-90-base"), "a");
    commit("agent/mf-91-b", Some("agent/mf-90-base"), "b");
    ok(&mf(&s, &tok, &["-R", "rq", "merge", "agent/mf-91-a"]));
    // b's candidate is b rebased onto main: a new commit, whose run is slow on this server.
    edit_ci(&root, |ci| {
        ci["env"].as_table_mut().unwrap().insert("SLOW".into(), "1".into());
    });
    ok(&mf(&s, &tok, &["-R", "rq", "merge", "--queue", "--force", "agent/mf-91-b"]));
    let bare = root.join("repos/rq.git");
    wait_for(Duration::from_secs(60), Duration::from_millis(100), || {
        let o = Command::new("git").arg("--git-dir").arg(&bare).args(["for-each-ref", "--format=%(objectname)", "refs/mf/queue"]).output().unwrap();
        let cand = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if !cand.is_empty() {
            let n = Command::new("git").arg("--git-dir").arg(&bare).args(["notes", "--ref", "refs/notes/ci", "show", &cand]).output().unwrap();
            let v: serde_json::Value = serde_json::from_slice(&n.stdout).unwrap_or_default();
            if v["status"] == "running" && v["jobs"][0]["status"] == "running" {
                return Ok(());
            }
        }
        Err("the candidate's run never started".to_string())
    });
    drop(s); // killed mid-run, as a restart does
    let _s = start(&root); // a fresh mf.toml without SLOW
    wait_for(Duration::from_secs(90), Duration::from_millis(100), || {
        let main = ok(&Command::new("git").arg("--git-dir").arg(&bare).args(["rev-parse", "main"]).output().unwrap());
        let b = Command::new("git").arg("--git-dir").arg(&bare).args(["rev-parse", "--verify", "--quiet", "agent/mf-91-b"]).output().unwrap();
        // A merged branch is archived out of refs/heads/ (mf-dlf.6); a dropped branch stays.
        if !b.status.success() {
            return Ok(());
        }
        let b = String::from_utf8_lossy(&b.stdout);
        let merged = Command::new("git").arg("--git-dir").arg(&bare).args(["merge-base", "--is-ancestor", b.trim(), main.trim()]).status().unwrap().success();
        if merged {
            return Ok(());
        }
        let db = rusqlite::Connection::open(root.join("mf.db")).unwrap();
        db.busy_timeout(Duration::from_secs(10)).unwrap();
        let row: Option<(String, String)> = db.query_row("SELECT state, why FROM merge_queue WHERE git_ref = 'refs/heads/agent/mf-91-b'", [], |r| Ok((r.get(0)?, r.get(1)?))).ok();
        if let Some((state, why)) = &row {
            assert!(state != "dropped" && !why.contains("didn't pass"), "the restart dropped it: state={state} why={why}");
        }
        Err(format!("b never merged after the restart: {row:?}"))
    });
}

#[test]
fn the_server_comes_from_origin_and_there_is_no_default() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "where"]));
    let work = tmp.path().join("work");
    // A token in origin's URL, as some clones have: the server is found without it.
    let remote = format!("{}/git/where.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let bare = |dir: &Path, args: &[&str]| Command::new(MF).args(args).current_dir(dir).env("MF_TOKEN", &owner).env_remove("MF_URL").env_remove("MF_REPO").output().unwrap();
    // In a clone: the server and the repo come from origin.
    let o = bare(&work, &["ci", "status", "main"]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!err.contains("which microforge server"), "{err}");
    assert!(ok(&bare(&work, &["whoami"])).starts_with("alex"));
    // Outside one, with no MF_URL: no guess, an error that says how.
    let elsewhere = tmp.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    refused_says(&bare(&elsewhere, &["whoami"]), "which microforge server");
    // MF_URL still wins.
    let o = Command::new(MF).args(["whoami"]).current_dir(&elsewhere).env("MF_TOKEN", &owner).env("MF_URL", &s.url).output().unwrap();
    assert!(ok(&o).starts_with("alex"));
}

#[test]
fn a_when_green_request_queues_the_branch_the_moment_its_own_ci_passes() {
    // mf-6ub: a reviewer approves a branch whose CI is still running with --when-green; mf records
    // the head and queues it when that head passes, so nobody has to notice and queue it by hand.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "wg"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/wg.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &agent, &[&["-R", "wg"], args].concat());
    let release = tmp.path().join("release");
    write_ci(&work, &format!("while [ ! -e {} ]; do sleep 0.1; done\necho released", release.display()));
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-6-wg"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "wg"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-6-wg"]));
    // It is running (or waiting for its box) when the reviewer asks.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let st = ok(&a(&["ci", "status", "agent/mf-6-wg"]));
        if st.contains("running") || st.contains("queued") {
            break;
        }
        assert!(Instant::now() < deadline, "its CI never started: {st}");
        std::thread::sleep(Duration::from_millis(100));
    }
    let said = ok(&mf(&s, &owner, &["-R", "wg", "merge", "--queue", "--when-green", "agent/mf-6-wg"]));
    assert!(said.contains("queues when green"), "{said}");
    let text = ok(&mf(&s, &owner, &["-R", "wg", "queue"]));
    assert!(text.contains("queues when green"), "the queue says it waits for green: {text}");
    // Let the job finish: its own CI passes, and mf queues the branch without another request.
    std::fs::write(&release, "").unwrap();
    ok(&a(&["ci", "wait", "agent/mf-6-wg", "--timeout", "120"]));
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let q = json(&a(&["queue", "--json"]));
        let row = q.as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/mf-6-wg").cloned().unwrap();
        if !row["merge_queue"].is_null() {
            assert!(row["when_green"].is_null(), "the request is done: {row}");
            break;
        }
        assert!(Instant::now() < deadline, "it was never queued: {row}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn the_queue_is_this_repos_and_leaves_out_ignored_and_landed_branches() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let t = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &t, &["repo", "create", "qa"]));
    ok(&mf(&s, &t, &["repo", "create", "qb"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/qa.git", s.url.replace("http://", &format!("http://alex:{t}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &t, &[&["-R", "qa"], args].concat());
    let push = |b: &str| {
        let o = git(&work, &["push", "-q", "-f", "origin", &format!("HEAD:refs/heads/{b}")]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stderr).to_string()
    };
    // main gets the repo's config with its first merge: Dolt's branches are ignored.
    write_ci(&work, "echo ok");
    std::fs::write(work.join(".mf/config.toml"), "ignore_branches = [\"__dolt_*\"]\n").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "base"]));
    push("agent/mf-1-base");
    ok(&a(&["ci", "wait", "agent/mf-1-base", "--timeout", "60"]));
    ok(&a(&["merge", "agent/mf-1-base"]));

    // An ignored branch gets no CI, and the push says so.
    ok(&git(&work, &["commit", "-q", "--allow-empty", "-m", "dolt"]));
    let said = push("__dolt_remote_info__");
    assert!(said.contains("is ignored") && !said.contains("CI queued"), "{said}");

    // A branch whose change landed as a rebased copy drops out of the queue.
    ok(&git(&work, &["fetch", "-q", "origin"]));
    ok(&git(&work, &["checkout", "-q", "-b", "one", "origin/main"]));
    std::fs::write(work.join("f.txt"), "x\n").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "add f"]));
    push("agent/mf-2-f");
    ok(&git(&work, &["checkout", "-q", "-b", "two", "origin/main"]));
    ok(&git(&work, &["commit", "-q", "--allow-empty", "-m", "unrelated"]));
    ok(&git(&work, &["cherry-pick", "one"]));
    push("agent/mf-2-f-v2");
    ok(&a(&["ci", "wait", "agent/mf-2-f-v2", "--timeout", "60"]));
    ok(&a(&["merge", "agent/mf-2-f-v2"]));
    ok(&git(&work, &["fetch", "-q", "origin"]));
    ok(&git(&work, &["checkout", "-q", "-b", "three", "origin/main"]));
    ok(&git(&work, &["commit", "-q", "--allow-empty", "-m", "open"]));
    push("agent/mf-3-open");

    let refs = |q: serde_json::Value| -> Vec<String> { q.as_array().unwrap().iter().map(|i| format!("{}/{}", i["repo"].as_str().unwrap(), i["ref"].as_str().unwrap().trim_start_matches("refs/heads/"))).collect() };
    let q = refs(json(&a(&["queue", "--json"])));
    assert!(q.contains(&"qa/agent/mf-3-open".to_string()), "{q:?}");
    assert!(!q.iter().any(|r| r.contains("__dolt")), "ignored: {q:?}");
    assert!(!q.contains(&"qa/agent/mf-2-f".to_string()), "landed as a copy: {q:?}");

    // In a clone, the queue is that clone's repo; --all is every repo.
    let other = tmp.path().join("other");
    let remote_b = format!("{}/git/qb.git", s.url.replace("http://", &format!("http://alex:{t}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote_b]).arg(&other).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    ok(&git(&other, &["commit", "-q", "--allow-empty", "-m", "b"]));
    ok(&git(&other, &["push", "-q", "origin", "HEAD:refs/heads/agent/mf-4-b"]));
    let here = |dir: &Path, args: &[&str]| Command::new(MF).args(args).current_dir(dir).env("MF_TOKEN", &t).env_remove("MF_URL").env_remove("MF_REPO").output().unwrap();
    let mine = refs(json(&here(&work, &["queue", "--json"])));
    assert!(mine.iter().all(|r| r.starts_with("qa/")) && !mine.is_empty(), "{mine:?}");
    // ?all=1 is stale-while-revalidate (mf-cv9 review): wait for its background rebuild to show both.
    let deadline = Instant::now() + Duration::from_secs(15);
    let all = loop {
        let all = refs(json(&here(&work, &["queue", "--all", "--json"])));
        if all.contains(&"qb/agent/mf-4-b".to_string()) && all.contains(&"qa/agent/mf-3-open".to_string()) {
            break all;
        }
        assert!(Instant::now() < deadline, "the whole board never showed both repos: {all:?}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(all.contains(&"qb/agent/mf-4-b".to_string()) && all.contains(&"qa/agent/mf-3-open".to_string()), "{all:?}");
}

#[test]
fn queue_shows_the_merge_queue_and_the_askers_branches_and_all_is_the_whole_board() {
    // mf-cv9: mf queue without --all shows the merge queue plus the branches owned by the asker,
    // with merge checks only for those; --all is the whole board; the queue page API is only the
    // merge queue's own places, batch, run and next.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let alice = token(&root, "alice", "agent");
    let bob = token(&root, "bob", "agent");
    // The gate below holds the branches' CI until this test ends (long enough not to time out).
    let s = start_with(&root, "sandbox = \"none\"\ntimeout_s = 300\n", false);
    ok(&mf(&s, &owner, &["repo", "create", "qv"]));
    let clone = |dir: &Path, tok: &str| {
        let remote = format!("{}/git/qv.git", s.url.replace("http://", &format!("http://agent:{tok}@")));
        ok(&Command::new("git").args(["clone", "-q", &remote]).arg(dir).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    };
    let commit = |dir: &Path, branch: &str, file: &str| {
        ok(&git(dir, &["checkout", "-q", "-B", branch, "origin/main"]));
        std::fs::write(dir.join(file), format!("{file}\n")).unwrap();
        ok(&git(dir, &["add", "-A"]));
        ok(&git(dir, &["commit", "-q", "-m", branch]));
        ok(&git(dir, &["push", "-q", "origin", branch]));
    };
    // A CI gate that holds until the test releases it keeps the queued branch in the queue.
    let work = tmp.path().join("work");
    let release = tmp.path().join("release");
    clone(&work, &alice);
    write_ci(&work, &format!("while [ ! -e {} ]; do sleep 0.1; done\necho ok", release.display()));
    std::fs::write(&release, "").unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-1-base"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "base"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-1-base"]));
    ok(&mf(&s, &alice, &["-R", "qv", "ci", "wait", "agent/mf-1-base", "--timeout", "120"]));
    ok(&mf(&s, &owner, &["-R", "qv", "merge", "agent/mf-1-base"]));
    std::fs::remove_file(&release).unwrap();

    let wa = tmp.path().join("work-a");
    let wb = tmp.path().join("work-b");
    clone(&wa, &alice);
    clone(&wb, &bob);
    commit(&wa, "agent/mf-2-alice", "alice");
    commit(&wb, "agent/mf-3-bob", "bob");
    commit(&wb, "agent/mf-4-queued", "queued");
    ok(&mf(&s, &bob, &["-R", "qv", "merge", "--queue", "--force", "agent/mf-4-queued"]));

    let refs = |q: serde_json::Value| -> Vec<String> {
        q.as_array().unwrap().iter().map(|i| i["ref"].as_str().unwrap().trim_start_matches("refs/heads/").to_string()).collect()
    };
    let aq = json(&mf(&s, &alice, &["-R", "qv", "queue", "--json"]));
    let ar = refs(aq.clone());
    assert!(ar.contains(&"agent/mf-2-alice".to_string()) && ar.contains(&"agent/mf-4-queued".to_string()), "alice sees her branch and the merge queue: {ar:?}");
    assert!(!ar.contains(&"agent/mf-3-bob".to_string()), "alice does not see bob's unqueued branch: {ar:?}");
    // ?known=1 is accepted as the whole board's cached form (mf-cv9 review), never the default view.
    let deadline = Instant::now() + Duration::from_secs(15);
    let kr = loop {
        let known: serde_json::Value = ureq::get(&format!("{}/api/queue?repo=qv&known=1", s.url))
            .set("Authorization", &format!("Bearer {alice}"))
            .call()
            .unwrap()
            .into_json()
            .unwrap();
        let kr = refs(known);
        if kr.contains(&"agent/mf-2-alice".to_string()) && kr.contains(&"agent/mf-3-bob".to_string()) {
            break kr;
        }
        assert!(Instant::now() < deadline, "known=1 is the cached whole board, never the default view: {kr:?}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(kr.contains(&"agent/mf-2-alice".to_string()) && kr.contains(&"agent/mf-3-bob".to_string()), "known=1 is the cached whole board: {kr:?}");
    let queued = aq.as_array().unwrap().iter().find(|i| i["ref"] == "refs/heads/agent/mf-4-queued").unwrap();
    assert!(queued["merge_queue"].is_object(), "the queued branch is there for its place: {queued}");
    let bq = refs(json(&mf(&s, &bob, &["-R", "qv", "queue", "--json"])));
    assert!(bq.contains(&"agent/mf-3-bob".to_string()) && bq.contains(&"agent/mf-4-queued".to_string()), "bob sees his branches: {bq:?}");
    assert!(!bq.contains(&"agent/mf-2-alice".to_string()), "bob does not see alice's unqueued branch: {bq:?}");
    // A queued branch owned by someone else has no merge check; its text says so sensibly.
    let aqs = ok(&mf(&s, &alice, &["-R", "qv", "queue", "--by-state"]));
    assert!(aqs.contains("in the merge queue, place 1") && !aqs.contains("null"), "alice's by-state text: {aqs}");
    let aqi = ok(&mf(&s, &alice, &["-R", "qv", "queue"]));
    assert!(aqi.contains("agent/mf-4-queued") && aqi.contains("waiting its turn") && !aqi.contains("null"), "alice's by-issue text: {aqi}");
    // Alice asks for review; Bob, who does not own her branch, still sees her request in his
    // default view (reviewers keep their work list, mf-cv9 review).
    ok(&mf(&s, &alice, &["-R", "qv", "review", "request", "agent/mf-2-alice", "-m", "review please"]));
    let bob_review = json(&mf(&s, &bob, &["-R", "qv", "queue", "--json"]));
    let row = bob_review.as_array().unwrap().iter().find(|i| i["ref"] == "refs/heads/agent/mf-2-alice").cloned().expect("bob sees alice's review request");
    assert_eq!((row["waiting_on"].as_str(), row["merge"].is_null()), (Some("review"), true), "{row}");
    let bstate = ok(&mf(&s, &bob, &["-R", "qv", "queue", "--by-state"]));
    assert!(bstate.contains("Needs your review:") && bstate.contains("agent/mf-2-alice") && !bstate.contains("null"), "bob's by-state text: {bstate}");
    let bissue = ok(&mf(&s, &bob, &["-R", "qv", "queue"]));
    assert!(bissue.contains("agent/mf-2-alice") && !bissue.contains("null"), "bob's by-issue text: {bissue}");
    let deadline = Instant::now() + Duration::from_secs(15);
    let all = loop {
        let all = refs(json(&mf(&s, &alice, &["-R", "qv", "queue", "--all", "--json"])));
        if all.contains(&"agent/mf-2-alice".to_string()) && all.contains(&"agent/mf-3-bob".to_string()) && all.contains(&"agent/mf-4-queued".to_string()) {
            break all;
        }
        assert!(Instant::now() < deadline, "--all is the whole board: {all:?}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(all.contains(&"agent/mf-2-alice".to_string()) && all.contains(&"agent/mf-3-bob".to_string()) && all.contains(&"agent/mf-4-queued".to_string()), "--all is the whole board: {all:?}");

    // The merge queue view is warmed in the background like the board (mf-cv9): wait for its
    // copy to include the queued branch before checking it.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mq: serde_json::Value = loop {
        let mq: serde_json::Value = ureq::get(&format!("{}/api/repos/qv/merge-queue", s.url)).set("Authorization", &format!("Bearer {owner}")).call().unwrap().into_json().unwrap();
        let places: Vec<&str> = mq["places"].as_array().unwrap().iter().map(|p| p["ref"].as_str().unwrap()).collect();
        if places.contains(&"refs/heads/agent/mf-4-queued") {
            break mq;
        }
        assert!(Instant::now() < deadline, "the merge queue view never showed the queued branch: {mq}");
        std::thread::sleep(Duration::from_millis(50));
    };
    let places: Vec<&str> = mq["places"].as_array().unwrap().iter().map(|p| p["ref"].as_str().unwrap()).collect();
    assert!(places.contains(&"refs/heads/agent/mf-4-queued") && !places.iter().any(|r| r.contains("mf-2-alice") || r.contains("mf-3-bob")), "the merge queue view carries only queued branches: {mq}");
    assert!(mq["batch"].is_object() && mq["next"].is_array() && mq.get("run").is_some(), "places, batch, its run and next: {mq}");
    let _ = std::fs::write(&release, "");
}

/// `--tls-listen`: git and the API over HTTPS, relayed to the plain listener (mf-7b2.16).
#[test]
fn https_in_front_of_the_plain_listener() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let t = token(&root, "alex", "agent");
    let (cert, key) = (tmp.path().join("cert.pem"), tmp.path().join("key.pem"));
    let made = Command::new("openssl")
        .args(["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-days", "1", "-subj", "/CN=localhost", "-addext", "subjectAltName=DNS:localhost", "-addext", "basicConstraints=critical,CA:FALSE"])
        .arg("-keyout").arg(&key).arg("-out").arg(&cert)
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !made {
        eprintln!("SKIP: no openssl here");
        return;
    }
    let (plain, tls) = (free_port(), free_port());
    write_config(&root, &format!("127.0.0.1:{plain}"), "sandbox = \"none\"\n");
    let (child, stderr) = spawn_captured(Command::new(MF)
        .args(["serve", "--tls-listen", &format!("127.0.0.1:{tls}"), "--tls-cert"])
        .arg(&cert).arg("--tls-key").arg(&key).arg("--root").arg(&root));
    let s = Server { child, url: format!("https://localhost:{tls}"), sandboxed: false, stderr, startup: String::new() };
    let curl = |path: &str| Command::new("curl").args(["-sS", "--max-time", "10", "--cacert"]).arg(&cert).arg(format!("{}{path}", s.url)).output().unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    while !curl("/healthz").status.success() {
        assert!(Instant::now() < deadline, "no HTTPS: {}", String::from_utf8_lossy(&curl("/healthz").stderr));
        std::thread::sleep(Duration::from_millis(100));
    }
    // The API, by mf's own client, trusting exactly this certificate.
    let o = Command::new(MF).args(["repo", "create", "sec"]).env("MF_URL", &s.url).env("MF_TOKEN", &t).env("MF_CA_FILE", &cert).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    // Without it, a self-signed certificate is refused.
    let o = Command::new(MF).args(["repo", "list"]).env("MF_URL", &s.url).env("MF_TOKEN", &t).env_remove("MF_CA_FILE").output().unwrap();
    assert!(!o.status.success());
    let o = Command::new(MF).args(["repo", "list"]).env("MF_URL", &s.url).env("MF_TOKEN", &t).env("MF_CA_FILE", &cert).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    // git clone and a push of a few MB, both through TLS.
    let work = tmp.path().join("work");
    let remote = format!("https://alex:{t}@localhost:{tls}/git/sec.git");
    let g = |dir: Option<&Path>, args: &[&str]| {
        let mut c = Command::new("git");
        if let Some(d) = dir {
            c.arg("-C").arg(d);
        }
        c.args(["-c", "user.name=a", "-c", "user.email=a@example.invalid"]).args(args).env("GIT_SSL_CAINFO", &cert).env("GIT_TERMINAL_PROMPT", "0").output().unwrap()
    };
    ok(&g(None, &["clone", "-q", &remote, work.to_str().unwrap()]));
    let big: Vec<u8> = (0..4_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
    std::fs::write(work.join("blob.bin"), big).unwrap();
    ok(&g(Some(&work), &["add", "-A"]));
    ok(&g(Some(&work), &["commit", "-q", "-m", "big"]));
    ok(&g(Some(&work), &["push", "-q", "origin", "HEAD:refs/heads/agent/mf-1-big"]));
    let ls = ok(&g(Some(&work), &["ls-remote", "origin", "refs/heads/agent/mf-1-big"]));
    assert!(ls.contains("agent/mf-1-big"), "{ls}");
}

/// Up to ci.toml's `jobs` at once (default 4): independent jobs of a run side by side, a job
/// after everything it needs, and two commits' runs at the same time.
#[test]
fn ci_runs_jobs_side_by_side_up_to_its_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let t = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &t, &["repo", "create", "par"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/par.git", s.url.replace("http://", &format!("http://alex:{t}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    // Three 3-second jobs with no needs, and one that needs all three.
    let wf = "jobs:\n  a:\n    steps: [{run: 'sleep 3'}]\n  b:\n    steps: [{run: 'sleep 3'}]\n  c:\n    steps: [{run: 'sleep 3'}]\n  last:\n    needs: [a, b, c]\n    steps: [{run: 'echo after-all'}]\n";
    std::fs::create_dir_all(work.join(".mf/workflows")).unwrap();
    std::fs::write(work.join(".mf/workflows/ci.yml"), wf).unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "par"]));
    let t0 = Instant::now();
    ok(&git(&work, &["push", "-q", "origin", "HEAD:refs/heads/agent/mf-1-one"]));
    ok(&git(&work, &["commit", "-q", "--allow-empty", "-m", "another commit"]));
    ok(&git(&work, &["push", "-q", "origin", "HEAD:refs/heads/agent/mf-2-two"]));
    let a = |args: &[&str]| mf(&s, &t, &[&["-R", "par"], args].concat());
    let v1 = json(&a(&["ci", "wait", "agent/mf-1-one", "--timeout", "60", "--json"]));
    let v2 = json(&a(&["ci", "wait", "agent/mf-2-two", "--timeout", "60", "--json"]));
    let took = t0.elapsed();
    assert_eq!((v1["ci"]["status"].as_str(), v2["ci"]["status"].as_str()), (Some("pass"), Some("pass")), "{v1} {v2}");
    // Side by side, from the notes themselves rather than the wall clock (CI in a gVisor box is
    // slower, and everything around the jobs takes longer there): some two of the six jobs ran
    // at the same time, each started before the other ended.
    let _ = took;
    let spans: Vec<(i64, i64)> = [&v1, &v2]
        .iter()
        .flat_map(|v| v["ci"]["jobs"].as_array().unwrap().iter().filter(|j| j["job"] != "ci/last").cloned().collect::<Vec<_>>())
        .map(|j| {
            let s = chrono_secs(j["started"].as_str().unwrap());
            (s, s + j["duration_s"].as_i64().unwrap_or(0))
        })
        .collect();
    let overlap = spans.iter().enumerate().any(|(i, a)| spans.iter().skip(i + 1).any(|b| a.0 < b.1 && b.0 < a.1));
    assert!(overlap, "no two jobs ran at once: {spans:?}");
    // The job that needed the others started after all three ended.
    let jobs = v1["ci"]["jobs"].as_array().unwrap();
    let ended_by = |j: &serde_json::Value| j["started"].as_str().map(|s| chrono_secs(s) + j["duration_s"].as_u64().unwrap_or(0) as i64);
    let last = jobs.iter().find(|j| j["job"] == "ci/last").unwrap();
    let last_start = chrono_secs(last["started"].as_str().unwrap());
    for j in jobs.iter().filter(|j| j["job"] != "ci/last") {
        assert!(ended_by(j).unwrap() <= last_start, "ci/last started before {} ended: {v1}", j["job"]);
    }
}

fn chrono_secs(rfc3339: &str) -> i64 {
    // "2026-11-28T10:00:00Z" -> seconds since midnight is enough to compare within a test.
    let t = &rfc3339[11..19];
    let p: Vec<i64> = t.split(':').map(|x| x.parse().unwrap()).collect();
    p[0] * 3600 + p[1] * 60 + p[2]
}

/// A data root from before mf.toml: the first mf serve writes one from its ci.toml and --listen,
/// spelling out what that server ran with, and sets ci.toml aside. A fresh root with neither
/// gets nothing guessed: mf serve refuses and says how to start.
#[test]
fn an_old_data_root_gets_its_mf_toml_once() {
    let tmp = tempfile::tempdir().unwrap();
    let fresh = tmp.path().join("fresh");
    std::fs::create_dir_all(&fresh).unwrap();
    let o = Command::new(MF).args(["serve", "--root"]).arg(&fresh).output().unwrap();
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("mf config example"), "{}", String::from_utf8_lossy(&o.stderr));
    let o = Command::new(MF).args(["serve"]).env_remove("MF_ROOT").output().unwrap();
    assert!(String::from_utf8_lossy(&o.stderr).contains("data root"), "no data root is guessed");

    let root = tmp.path().join("old");
    let t = token(&root, "alex", "agent");
    std::fs::write(root.join("ci.toml"), "sandbox = \"none\"\n[profile.rust]\nenv = { X = \"1\" }\n").unwrap();
    let port = free_port();
    let (child, stderr) = spawn_captured(Command::new(MF).args(["serve", "--listen", &format!("127.0.0.1:{port}"), "--root"]).arg(&root));
    let s = Server { child, url: format!("http://127.0.0.1:{port}"), sandboxed: false, stderr, startup: String::new() };
    let deadline = Instant::now() + Duration::from_secs(120);
    while ureq::get(&format!("{}/healthz", s.url)).call().is_err() {
        assert!(Instant::now() < deadline, "server did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
    let written = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    for want in ["listen = \"127.0.0.1:", "sandbox = \"none\"", "jobs = 4", "timeout_s = 1800", "PATH = ", "[ci.profile.rust", "X = \"1\""] {
        assert!(written.contains(want), "{want} in:\n{written}");
    }
    assert!(!root.join("ci.toml").exists() && root.join("ci.toml.migrated").exists());
    let o = Command::new(MF).args(["config", "check", "--config"]).arg(root.join("mf.toml")).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    ok(&mf(&s, &t, &["repo", "create", "m"]));
}

/// A stand-in S3 store: PUT, GET, ListObjectsV2 and DELETE on one bucket. Every request must carry a
/// SigV4 Authorization header, and a PUT's body must match the sha256 it was signed over.
type FakeStore = std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>>;

fn fake_s3() -> (String, FakeStore) {
    use sha2::Digest;
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
    let store = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<String, Vec<u8>>::new()));
    let st = store.clone();
    std::thread::spawn(move || {
        for mut r in server.incoming_requests() {
            let h = |n: &str| r.headers().iter().find(|x| x.field.as_str().as_str().eq_ignore_ascii_case(n)).map(|x| x.value.as_str().to_string());
            let auth = h("authorization").unwrap_or_default();
            let url = r.url().to_string();
            let (path, query) = url.split_once('?').unwrap_or((&url, ""));
            let key = path.trim_start_matches("/bkt/").to_string();
            let method = r.method().as_str().to_string();
            // mf reads the store's time with an unsigned HEAD: refused, with a Date as always.
            if method == "HEAD" && url == "/" {
                let _ = r.respond(tiny_http::Response::empty(403));
                continue;
            }
            assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=key-id/"), "{auth}");
            let resp = match method.as_str() {
                "PUT" => {
                    // mf signs the payload hash; curl's --aws-sigv4 (the guide's step 1) signs only the host and date.
                    assert!(auth.contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date") || auth.contains("SignedHeaders=host;x-amz-date"), "{auth}");
                    let signed_sha = h("x-amz-content-sha256").unwrap_or_default();
                    let mut body = vec![];
                    std::io::Read::read_to_end(r.as_reader(), &mut body).unwrap();
                    if !signed_sha.is_empty() {
                        assert_eq!(hex::encode(sha2::Sha256::digest(&body)), signed_sha, "the body is what was signed");
                    }
                    st.lock().unwrap().insert(key, body);
                    vec![]
                }
                "GET" if !query.contains("list-type") => {
                    assert!(auth.contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date") || auth.contains("SignedHeaders=host;x-amz-date"), "{auth}");
                    match st.lock().unwrap().get(&key) {
                    Some(v) => v.clone(),
                    None => {
                        r.respond(tiny_http::Response::from_string("NoSuchKey").with_status_code(404)).ok();
                        continue;
                    }
                    }
                }
                "GET" => {
                    let prefix = query.split('&').find_map(|kv| kv.strip_prefix("prefix=")).unwrap_or("").replace("%2F", "/");
                    let keys: String = st.lock().unwrap().iter().filter(|(k, _)| k.starts_with(&prefix)).map(|(k, v)| format!("<Contents><Key>{k}</Key><LastModified>2026-11-28T00:00:00.000Z</LastModified><Size>{}</Size></Contents>", v.len())).collect();
                    format!("<ListBucketResult><IsTruncated>false</IsTruncated>{keys}</ListBucketResult>").into_bytes()
                }
                "DELETE" => {
                    st.lock().unwrap().remove(&key);
                    vec![]
                }
                m => panic!("unexpected {m}"),
            };
            r.respond(tiny_http::Response::from_data(resp)).ok();
        }
    });
    (url, store)
}

/// [backup]: mf runs backup.sh, uploads the tarball and new package files, keeps the newest
/// `keep` tarballs in the store; a tarball fetched back restores.
#[test]
fn backups_go_to_s3_and_restore() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let t = token(&root, "alex", "agent");
    let s = start(&root);
    ok(&mf(&s, &t, &["repo", "create", "bk"]));
    // Give the repo a main history, a branch to keep, one to delete after the full backup, and one
    // to force-move, so the daily incrementals and the restore's exact refs snapshot are exercised.
    let work = tmp.path().join("bk-work");
    let gitw = |args: &[&str]| -> String {
        let o = Command::new("git").args(["-C", work.to_str().unwrap(), "-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let publish = |branch: &str| {
        let o = Command::new("git").arg("--git-dir").arg(root.join("repos/bk.git")).args(["fetch", "-q", "-f"]).arg(&work).arg(format!("{branch}:refs/heads/{branch}")).output().unwrap();
        assert!(o.status.success(), "publish {branch}: {}", String::from_utf8_lossy(&o.stderr));
    };
    let commit = |branch: &str, from: Option<&str>, file: &str| -> String {
        match from {
            Some(b) => gitw(&["checkout", "-q", "-B", branch, b]),
            None => gitw(&["checkout", "-q", "-B", branch]),
        };
        std::fs::write(work.join(file), file).unwrap();
        gitw(&["add", "-A"]);
        gitw(&["commit", "-q", "-m", file]);
        let sha = gitw(&["rev-parse", "HEAD"]);
        publish(branch);
        sha
    };
    assert!(Command::new("git").args(["init", "-q", "-b", "main"]).arg(&work).status().unwrap().success());
    let main1 = commit("main", None, "base");
    let keep1 = commit("agent/keep", Some("main"), "keep");
    let _gone1 = commit("agent/gone", Some("main"), "gone");
    let mut final_move = commit("agent/move", Some("main"), "move1");
    let mut final_main = main1.clone();
    std::fs::create_dir_all(root.join("packages/bk/builds/v1")).unwrap();
    std::fs::write(root.join("packages/bk/builds/v1/app.tar.gz"), "a build").unwrap();
    let (s3url, store) = fake_s3();
    let secret = tmp.path().join("secret");
    std::fs::write(&secret, "the-secret\n").unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/backup.sh");
    // A backup signing key for the test; its public half in the file the config pins (mf-9e8.1).
    let key = tmp.path().join("backup-signing-key.pem");
    ok(&Command::new(MF).args(["release", "keygen", "--out"]).arg(&key).output().unwrap());
    let pubkey = ok(&Command::new(MF).args(["release", "pubkey", "--key"]).arg(&key).output().unwrap());
    let field = |name: &str| pubkey.lines().find_map(|l| l.strip_prefix(name)).unwrap_or("").trim().to_string();
    let key_id = field("key id ");
    let public = tmp.path().join("backup-signing.pub");
    let key_fingerprint;
    {
        use base64::Engine;
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(field("public key ")).unwrap();
        key_fingerprint = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&raw));
        assert_eq!(key_fingerprint.len(), 64);
        assert!(key_fingerprint.starts_with(&key_id));
        let mut der = vec![0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
        der.extend_from_slice(&raw);
        let body = base64::engine::general_purpose::STANDARD.encode(&der);
        std::fs::write(&public, format!("-----BEGIN PUBLIC KEY-----\n{body}\n-----END PUBLIC KEY-----\n")).unwrap();
    }
    let cfg = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    std::fs::write(
        root.join("mf.toml"),
        format!(
            "{cfg}\n[clock]\nurl = \"{s3url}\"\n[backup]\nevery_hours = 24\nscript = \"{}\"\ndir = \"{}\"\nkeep_local = 1\nkeep = 2\nsigning_key_file = \"{}\"\nsigning_public_key_file = \"{}\"\n[backup.s3]\nendpoint = \"{s3url}\"\nbucket = \"bkt\"\nregion = \"r1\"\nprefix = \"mf/\"\naccess_key_id = \"key-id\"\nsecret_file = \"{}\"\n",
            script.display(),
            root.join("backups").display(),
            key.display(),
            public.display(),
            secret.display()
        ),
    )
    .unwrap();
    // mf-9e8.1 review: config check names a key file that is missing or not set, and the
    // parser no longer requires the field.
    let missing = tmp.path().join("no-such-key.pem");
    let with_missing = std::fs::read_to_string(root.join("mf.toml")).unwrap().replace(&format!("signing_key_file = \"{}\"", key.display()), &format!("signing_key_file = \"{}\"", missing.display()));
    let missing_cfg = tmp.path().join("missing-key.toml");
    std::fs::write(&missing_cfg, &with_missing).unwrap();
    let o = Command::new(MF).args(["config", "check", "--config"]).arg(&missing_cfg).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let said = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(said.contains("signing_key_file") && said.contains("no-such-key.pem") && said.contains("without a signed manifest"), "{said}");
    let without_field = with_missing.lines().filter(|l| !l.starts_with("signing_key_file =")).collect::<Vec<_>>().join("\n");
    let none_cfg = tmp.path().join("no-key.toml");
    std::fs::write(&none_cfg, without_field).unwrap();
    let o = Command::new(MF).args(["config", "check", "--config"]).arg(&none_cfg).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let said = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(said.contains("signing_key_file") && said.contains("without a signed manifest"), "{said}");
    // Finished CI logs (older than the half hour a running log might still be written in) go up
    // once as zstd objects under logs/, not in the backup tarball.
    std::fs::create_dir_all(root.join("logs/bk")).unwrap();
    std::fs::write(root.join("logs/drill.log"), "the drill's log\n").unwrap();
    std::fs::write(root.join("logs/bk/old.log"), "the old log\n").unwrap();
    for p in ["logs/drill.log", "logs/bk/old.log"] {
        let o = Command::new("touch").args(["-d", "2 hours ago"]).arg(root.join(p)).output().unwrap();
        assert!(o.status.success(), "touch {}: {}", p, String::from_utf8_lossy(&o.stderr));
    }
    let now = || Command::new(MF).args(["backup", "now", "--root"]).arg(&root).output().unwrap();
    for i in 0..3 {
        let o = now();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let said = String::from_utf8_lossy(&o.stdout).to_string();
        assert!(said.contains(if i == 0 { "1 package file(s) uploaded" } else { "0 package file(s) uploaded" }), "{said}");
        assert!(said.contains(if i == 0 { "(full)" } else { "(incremental on " }), "{said}");
        let log_summary = match i {
            0 => "2 log(s) uploaded;",
            1 => "1 log(s) uploaded;",
            _ => "0 log(s) uploaded;",
        };
        assert!(said.contains(log_summary), "{said}");
        if i == 0 {
            // The first daily: a new main commit, a deleted branch, and a force-moved branch.
            final_main = commit("main", Some("main"), "daily");
            let d = Command::new("git").arg("--git-dir").arg(root.join("repos/bk.git")).args(["update-ref", "-d", "refs/heads/agent/gone"]).output().unwrap();
            assert!(d.status.success(), "{}", String::from_utf8_lossy(&d.stderr));
            final_move = commit("agent/move", Some("main"), "moved");
            // One log leaves the data root (its store object stays); another finished log arrives.
            std::fs::remove_file(root.join("logs/bk/old.log")).unwrap();
            std::fs::write(root.join("logs/extra.log"), "an extra log\n").unwrap();
            let o = Command::new("touch").args(["-d", "2 hours ago"]).arg(root.join("logs/extra.log")).output().unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        } else if i == 1 {
            // The second daily needs no bundle objects: a tag to an existing commit is refs-only.
            let g = Command::new("git").arg("--git-dir").arg(root.join("repos/bk.git")).args(["update-ref", "refs/tags/v1", &final_main]).output().unwrap();
            assert!(g.status.success(), "{}", String::from_utf8_lossy(&g.stderr));
        }
        std::thread::sleep(Duration::from_millis(1100)); // backup.sh names tarballs by the second
    }
    let keys: Vec<String> = store.lock().unwrap().keys().cloned().collect();
    let tarballs: Vec<&String> = keys.iter().filter(|k| k.starts_with("mf/mf-backup-") && !k.ends_with(".manifest")).collect();
    assert_eq!(tarballs.len(), 3, "keep 2 plus the full the kept dailies' chain needs: {keys:?}");
    let manifests: Vec<&String> = keys.iter().filter(|k| k.starts_with("mf/mf-backup-") && k.ends_with(".manifest")).collect();
    assert_eq!(manifests.len(), 3, "each kept tarball has its signed manifest: {keys:?}");
    assert!(manifests.iter().all(|m| keys.contains(&m.trim_end_matches(".manifest").to_string())), "every manifest names a kept tarball: {keys:?}");
    assert!(tarballs.iter().all(|t| t.ends_with(".tar.zst")), "mf compresses tarballs with zstd itself: {tarballs:?}");
    assert!(keys.contains(&"mf/packages/bk/builds/v1/app.tar.gz".to_string()), "{keys:?}");
    // A log's object is logs/<rel>.~<sha256>.zst.
    let has_log = |rel: &str| keys.iter().any(|k| k.strip_prefix(&format!("mf/logs/{rel}.~")).and_then(|r| r.strip_suffix(".zst")).is_some_and(|sha| sha.len() == 64));
    assert!(has_log("drill.log") && has_log("extra.log"), "{keys:?}");
    // The deleted log's object stays for good; the new manifest no longer lists it, so a
    // newest-backup fetch/restore leaves it out.
    assert!(has_log("bk/old.log"), "the backup deletes no log: {keys:?}");
    let listed = Command::new(MF).args(["backup", "list", "--root"]).arg(&root).output().unwrap();
    assert!(listed.status.success(), "{}", String::from_utf8_lossy(&listed.stderr));
    let listed = String::from_utf8_lossy(&listed.stdout).to_string();
    assert!(listed.contains("3 tarball(s) in s3://") && listed.contains("1 package file(s)") && listed.contains("3 log(s)"), "{listed}");
    assert!(tarballs.iter().all(|t| listed.contains(t.as_str())), "{listed}");
    assert!(std::fs::read_dir(root.join("backups")).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("mf-backup-")).count() == 1, "keep_local");

    // mf backup fetch checks the pinned key or a fingerprint given on the command line, and every
    // file's size and sha256 against the signed manifest (mf-9e8.2).
    let newest = tarballs.last().unwrap().to_string();
    let file = newest.trim_start_matches("mf/").to_string();
    let into = tmp.path().join("fetched");
    let o = Command::new(MF).args(["backup", "fetch", "--root"]).arg(&root).arg("--into").arg(&into).output().unwrap();
    assert!(!o.status.success(), "fetch without the test key's fingerprint refuses the manifest");
    let err = String::from_utf8_lossy(&o.stderr).to_string();
    assert!(err.contains("not the pinned key") && err.contains(&key_id), "{err}");
    assert!(!into.join(&file).exists(), "no tarball downloaded before the signature verified");
    let o = Command::new(MF).args(["backup", "fetch", "--root"]).arg(&root).arg("--into").arg(tmp.path().join("short-id")).args(["--key-fingerprint", &key_id]).output().unwrap();
    assert!(!o.status.success(), "the 16-hex display id is not a trust anchor");
    assert!(String::from_utf8_lossy(&o.stderr).contains("full 64 hex digits"));
    let fetched = into.join(&file);
    let manifest = into.join(format!("{file}.manifest"));
    let o = Command::new(MF).args(["backup", "fetch", "--root"]).arg(&root).arg("--into").arg(&into).args(["--key-fingerprint", &key_fingerprint]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let said = String::from_utf8_lossy(&o.stdout).to_string();
    let progress = String::from_utf8_lossy(&o.stderr).to_string();
    assert!(said.contains("1 package file(s)") && said.contains("2 log object(s)") && said.contains("left out") && said.contains("--logs"), "{said}");
    assert!(said.contains("manifest verified with key") && said.contains("chain of 3 backup(s)"), "{said}");
    assert!(said.contains(&format!("--into {}", into.display())), "the command brings the logs to the same directory: {said}");
    assert!(progress.contains("mf backup fetch: manifests: 3 manifest(s)") && progress.contains("mf backup fetch: tarballs: 3 file(s)"), "{progress}");
    assert!(progress.contains("mf backup fetch: packages: 1 file(s)") && progress.contains("logs: skipped"), "{progress}");
    assert!(!into.join("logs").exists(), "fetch without --logs requests no CI log");
    assert!(manifest.is_file());
    for t in &tarballs {
        let n = t.trim_start_matches("mf/");
        assert!(into.join(n).is_file() && into.join(format!("{n}.manifest")).is_file(), "fetch brings the whole chain: {n}");
    }
    assert_eq!(std::fs::read(&fetched).unwrap(), store.lock().unwrap()[&newest], "fetched byte for byte");
    assert!(into.join("packages/bk/builds/v1/app.tar.gz").is_file());
    // Restore works with no fetched logs at all (restore.sh creates an empty logs/).
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy");
    let no_logs_root = tmp.path().join("restored-no-logs");
    let o = Command::new("sh").arg(scripts.join("restore.sh")).args(["--key-fingerprint", &key_fingerprint]).arg(&fetched).arg(&no_logs_root).arg(into.join("packages")).env("MF_BIN", MF).output().unwrap();
    assert!(o.status.success(), "restore without logs: {}", String::from_utf8_lossy(&o.stderr));
    assert!(no_logs_root.join("repos/bk.git").is_dir() && !no_logs_root.join("logs/drill.log").exists(), "no logs fetched, none restored");
    let mut restore_problems = Vec::new();
    let out = String::from_utf8_lossy(&o.stdout);
    if !out.contains("manifest verified with key") || !out.contains("2 log(s) missing") {
        restore_problems.push(format!("restore without logs did not print the check result naming 2 missing logs: {out:?}"));
    }

    // The same command with --logs adds the logs later into the same directory, keeping the
    // verified tarballs, manifests, kit and packages already there.
    let o = Command::new(MF).args(["backup", "fetch", "--root"]).arg(&root).arg("--into").arg(&into).args(["--logs", "--key-fingerprint", &key_fingerprint]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let said = String::from_utf8_lossy(&o.stdout).to_string();
    let progress = String::from_utf8_lossy(&o.stderr).to_string();
    assert!(said.contains("1 package file(s)") && said.contains("2 log(s)") && said.contains("manifest verified with key"), "{said}");
    assert!(said.contains("chain of 3 backup(s)") && said.contains("file(s) already there"), "{said}");
    assert!(progress.contains("mf backup fetch: logs: 2 log(s)"), "{progress}");
    // Fetch brings each signed zstd log object and its decompressed copy for restore.
    assert_eq!(std::fs::read_to_string(into.join("logs/drill.log")).unwrap(), "the drill's log\n");
    assert_eq!(std::fs::read_to_string(into.join("logs/extra.log")).unwrap(), "an extra log\n");
    assert!(into.join("logs/drill.log.zst").is_file() && !into.join("logs/bk/old.log").exists(), "current logs only");
    let o = Command::new(MF).args(["backup", "verify"]).arg(&manifest).arg("--dir").arg(&into).args(["--key-fingerprint", &key_fingerprint]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    // A real CI log/artifact whose own name ends .zst has its own object foo.zst.zst beside it:
    // restore keeps the artifact and not the object.
    std::fs::write(into.join("logs/real-artifact.zst"), "a real .zst artifact\n").unwrap();
    std::fs::write(into.join("logs/real-artifact.zst.zst"), "its signed object placeholder\n").unwrap();
    // Leftovers from a fetch killed in the middle: download/decompress .part files and an object
    // whose plain copy never landed. A manifest restore copies none of them into the new root.
    std::fs::write(into.join("logs/drill.log.zst.part"), "partial download\n").unwrap();
    std::fs::write(into.join("logs/drill.log.unzst.part"), "partial decompression\n").unwrap();
    std::fs::write(into.join("logs/half.log.zst"), "object whose plain copy is missing\n").unwrap();

    // An intact backup restores (restore.sh takes zstd or gzip, and verifies the manifest).
    let restored = tmp.path().join("restored");
    let restore = |args: Vec<std::ffi::OsString>| {
        Command::new("sh").arg(scripts.join("restore.sh")).args(args).env("MF_BIN", MF).output().unwrap()
    };
    let os = std::ffi::OsString::from;
    let o = restore(vec![os("--key-fingerprint"), os(&key_fingerprint), fetched.clone().into(), restored.clone().into(), into.join("packages").into()]);
    assert!(o.status.success(), "restore: {}", String::from_utf8_lossy(&o.stderr));
    assert!(restored.join("packages/bk/builds/v1/app.tar.gz").is_file(), "packages restored");
    assert!(restored.join("repos/bk.git").is_dir() && restored.join("mf.toml").is_file());
    assert_eq!(std::fs::read_to_string(restored.join("logs/drill.log")).unwrap(), "the drill's log\n", "logs restored");
    assert_eq!(std::fs::read_to_string(restored.join("logs/extra.log")).unwrap(), "an extra log\n", "new logs restored");
    assert!(!restored.join("logs/bk/old.log").exists(), "the deleted log stays deleted");
    assert_eq!(std::fs::read_to_string(restored.join("logs/real-artifact.zst")).unwrap(), "a real .zst artifact\n", "a real .zst log/artifact is kept");
    assert!(!restored.join("logs/drill.log.zst").exists() && !restored.join("logs/extra.log.zst").exists(), "no fetched compressed copy remains in the data root logs");
    assert!(!restored.join("logs/real-artifact.zst.zst").exists(), "the real .zst artifact's object is not restored");
    for (rel, why) in [
        ("logs/drill.log.zst.part", "a .part download"),
        ("logs/drill.log.unzst.part", "a .unzst.part decompression"),
        ("logs/half.log.zst", "an object without its plain log"),
    ] {
        if restored.join(rel).exists() {
            restore_problems.push(format!("{rel} ({why}) was copied into the restored root"));
        }
    }
    assert!(restore_problems.is_empty(), "restore.sh: {}", restore_problems.join("; "));
    // The chain restored main's latest commit, kept and force-moved branches, the tag, and removed
    // the branch deleted after the full backup.
    let refs = Command::new("git").arg("--git-dir").arg(restored.join("repos/bk.git")).args(["for-each-ref", "--format=%(refname) %(objectname)"]).output().unwrap();
    assert!(refs.status.success(), "{}", String::from_utf8_lossy(&refs.stderr));
    let refs = String::from_utf8_lossy(&refs.stdout).to_string();
    assert!(refs.contains(&format!("refs/heads/main {final_main}")), "{refs}");
    assert!(refs.contains(&format!("refs/heads/agent/keep {keep1}")), "{refs}");
    assert!(refs.contains(&format!("refs/heads/agent/move {final_move}")), "{refs}");
    assert!(refs.contains(&format!("refs/tags/v1 {final_main}")), "{refs}");
    assert!(!refs.contains("refs/heads/agent/gone"), "the deleted branch stays deleted: {refs}");

    // A tarball with no manifest beside it is refused before anything is extracted, unless
    // --unverified is given.
    let bare_dir = tmp.path().join("bare");
    std::fs::create_dir_all(&bare_dir).unwrap();
    let bare = bare_dir.join(&file);
    // --unverified restores one tarball with no chain: a full backup's tarball (the weekly one).
    let full_key = tarballs.first().unwrap().to_string();
    std::fs::write(&bare, &store.lock().unwrap()[&full_key]).unwrap();
    let nope = tmp.path().join("bare-refused");
    let o = restore(vec![bare.clone().into(), nope.clone().into()]);
    assert!(!o.status.success(), "a tarball without its manifest is refused");
    let err = format!("{}{}", String::from_utf8_lossy(&o.stderr), String::from_utf8_lossy(&o.stdout));
    assert!(err.contains("has no manifest beside it") && err.contains("--unverified"), "{err}");
    assert!(!nope.exists(), "nothing extracted before verification");
    let unverified = tmp.path().join("bare-unverified");
    ok(&restore(vec![os("--unverified"), bare.clone().into(), unverified.clone().into()]));
    assert!(unverified.join("repos/bk.git").is_dir());

    // A refs listing entry whose object is absent: an ephemeral queue ref is skipped with a
    // warning, while any other ref fails the restore naming the ref and oid.
    let with_extra_ref = |label: &str, extra: &str| -> std::path::PathBuf {
        let d = tmp.path().join(label);
        let o = Command::new(MF).args(["backup", "unpack"]).arg(&bare).arg(&d).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let dir = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.path()).find(|p| p.is_dir()).unwrap();
        let refs = dir.join("repos/bk.refs");
        let mut text = std::fs::read_to_string(&refs).unwrap();
        text.push_str(&format!("{} {extra}\n", "11".repeat(20)));
        std::fs::write(&refs, text).unwrap();
        let out = tmp.path().join(format!("{label}.tar.gz"));
        let o = Command::new("tar").args(["czf", out.to_str().unwrap(), "-C", d.to_str().unwrap()]).arg(dir.file_name().unwrap()).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        out
    };
    let queue_tar = with_extra_ref("bad-queue", "refs/mf/queue/x");
    let queue_root = tmp.path().join("queue-restored");
    let o = restore(vec![os("--unverified"), queue_tar.into(), queue_root.clone().into()]);
    assert!(o.status.success(), "queue ref with absent object is skipped: {}", String::from_utf8_lossy(&o.stderr));
    let err = String::from_utf8_lossy(&o.stderr).to_string();
    assert!(err.contains("warning") && err.contains("refs/mf/queue/x") && err.contains(&"11".repeat(20)), "{err}");
    let qrefs = Command::new("git").arg("--git-dir").arg(queue_root.join("repos/bk.git")).args(["for-each-ref", "--format=%(refname)"]).output().unwrap();
    assert!(qrefs.status.success());
    assert!(!String::from_utf8_lossy(&qrefs.stdout).contains("refs/mf/queue/x"), "skipped ephemeral queue ref is not set");
    let head_tar = with_extra_ref("bad-head", "refs/heads/x");
    let head_root = tmp.path().join("head-refused");
    let o = restore(vec![os("--unverified"), head_tar.into(), head_root.into()]);
    assert!(!o.status.success(), "a normal ref whose object is absent fails restore");
    let err = format!("{}{}", String::from_utf8_lossy(&o.stderr), String::from_utf8_lossy(&o.stdout));
    assert!(err.contains("refs/heads/x") && err.contains(&"11".repeat(20)), "{err}");

    // A legacy full backup (bundles and maybe .empty files, no .refs listings) must still restore
    // its repos: repo removal only applies to new-format layers that have .refs listings.
    let legacy_dir = tmp.path().join("legacy-tar");
    let o = Command::new(MF).args(["backup", "unpack"]).arg(&bare).arg(&legacy_dir).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let legacy_src = std::fs::read_dir(&legacy_dir).unwrap().flatten().map(|e| e.path()).find(|p| p.is_dir()).unwrap();
    for e in std::fs::read_dir(legacy_src.join("repos")).unwrap().flatten() {
        if e.file_name().to_string_lossy().ends_with(".refs") {
            std::fs::remove_file(e.path()).unwrap();
        }
    }
    let legacy_tar = tmp.path().join("legacy.tar.gz");
    let o = Command::new("tar").args(["czf", legacy_tar.to_str().unwrap(), "-C", legacy_dir.to_str().unwrap()]).arg(legacy_src.file_name().unwrap()).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let legacy_root = tmp.path().join("legacy-restored");
    let o = restore(vec![os("--unverified"), legacy_tar.into(), legacy_root.clone().into()]);
    assert!(o.status.success(), "legacy backup restores: {}", String::from_utf8_lossy(&o.stderr));
    assert!(legacy_root.join("repos/bk.git").is_dir(), "a legacy full backup keeps its repos without .refs listings");
    let lrefs = Command::new("git").arg("--git-dir").arg(legacy_root.join("repos/bk.git")).args(["for-each-ref", "--format=%(refname)"]).output().unwrap();
    assert!(lrefs.status.success() && String::from_utf8_lossy(&lrefs.stdout).contains("refs/heads/main"), "{}", String::from_utf8_lossy(&lrefs.stderr));

    // Tampered downloaded files and a tampered manifest are refused with what failed, before
    // restore.sh touches the new root.
    let pkg = into.join("packages/bk/builds/v1/app.tar.gz");
    let good = std::fs::read(&pkg).unwrap();
    std::fs::write(&pkg, b"tampered package").unwrap();
    let r = tmp.path().join("tampered-package-refused");
    let o = restore(vec![os("--key-fingerprint"), os(&key_fingerprint), fetched.clone().into(), r.clone().into(), into.join("packages").into()]);
    assert!(!o.status.success(), "a tampered package file is refused");
    let err = format!("{}{}", String::from_utf8_lossy(&o.stderr), String::from_utf8_lossy(&o.stdout));
    assert!(err.contains("mf/packages/bk/builds/v1/app.tar.gz") && err.contains("sha256"), "{err}");
    assert!(!r.exists(), "nothing extracted for a tampered package");
    std::fs::write(&pkg, good).unwrap();

    // A tampered fetched CI log (the decompressed copy or the signed zstd object) is refused.
    let log_plain = into.join("logs/drill.log");
    let good_log = std::fs::read(&log_plain).unwrap();
    std::fs::write(&log_plain, b"tampered log").unwrap();
    let r = tmp.path().join("tampered-log-refused");
    let o = restore(vec![os("--key-fingerprint"), os(&key_fingerprint), fetched.clone().into(), r.clone().into(), into.join("packages").into()]);
    assert!(!o.status.success(), "a tampered decompressed log is refused");
    let err = format!("{}{}", String::from_utf8_lossy(&o.stderr), String::from_utf8_lossy(&o.stdout));
    assert!(err.contains("drill.log") && err.contains("does not match"), "{err}");
    assert!(!r.exists(), "nothing extracted for a tampered log");
    std::fs::write(&log_plain, &good_log).unwrap();
    let log_zst = into.join("logs/drill.log.zst");
    let good_log_zst = std::fs::read(&log_zst).unwrap();
    std::fs::write(&log_zst, b"not zstd").unwrap();
    let r = tmp.path().join("tampered-log-object-refused");
    let o = restore(vec![os("--key-fingerprint"), os(&key_fingerprint), fetched.clone().into(), r.clone().into(), into.join("packages").into()]);
    assert!(!o.status.success(), "a tampered zstd log object is refused");
    let err = format!("{}{}", String::from_utf8_lossy(&o.stderr), String::from_utf8_lossy(&o.stdout));
    assert!(err.contains("drill.log.zst") && err.contains("sha256"), "{err}");
    assert!(!r.exists());
    std::fs::write(&log_zst, &good_log_zst).unwrap();

    let good = std::fs::read(&fetched).unwrap();
    let mut tampered = good.clone();
    tampered.extend_from_slice(b"x");
    std::fs::write(&fetched, &tampered).unwrap();
    let r = tmp.path().join("tampered-tarball-refused");
    let o = restore(vec![os("--key-fingerprint"), os(&key_fingerprint), fetched.clone().into(), r.clone().into(), into.join("packages").into()]);
    assert!(!o.status.success(), "a tampered tarball is refused");
    let err = format!("{}{}", String::from_utf8_lossy(&o.stderr), String::from_utf8_lossy(&o.stdout));
    assert!(err.contains(&newest) && err.contains("sha256"), "{err}");
    assert!(!r.exists());
    std::fs::write(&fetched, good).unwrap();

    // restore.sh verifies what it uses, not the restore kit: a tarball and its manifest beside
    // each other with packages in another directory restore, and a tampered package there is
    // refused. (The fetched restore.sh is checked by mf backup verify, below.)
    let sep_bak = tmp.path().join("sep-bak");
    let sep_pkgs = tmp.path().join("sep-packages");
    std::fs::create_dir_all(&sep_bak).unwrap();
    std::fs::create_dir_all(sep_pkgs.join("bk/builds/v1")).unwrap();
    std::fs::copy(&fetched, sep_bak.join(&file)).unwrap();
    std::fs::copy(&manifest, sep_bak.join(format!("{file}.manifest"))).unwrap();
    for e in std::fs::read_dir(&into).unwrap().flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if n.contains(".tar.") || n.ends_with(".manifest") {
            std::fs::copy(e.path(), sep_bak.join(&n)).unwrap();
        }
    }
    std::fs::copy(into.join("packages/bk/builds/v1/app.tar.gz"), sep_pkgs.join("bk/builds/v1/app.tar.gz")).unwrap();
    let sep_root = tmp.path().join("sep-restored");
    ok(&restore(vec![os("--key-fingerprint"), os(&key_fingerprint), sep_bak.join(&file).into(), sep_root.clone().into(), sep_pkgs.clone().into()]));
    assert!(sep_root.join("packages/bk/builds/v1/app.tar.gz").is_file(), "separate packages restored");
    assert!(sep_root.join("repos/bk.git").is_dir());
    std::fs::write(sep_pkgs.join("bk/builds/v1/extra"), b"not in the manifest").unwrap();
    let sep_bad_root = tmp.path().join("sep-extra-refused");
    let o = restore(vec![os("--key-fingerprint"), os(&key_fingerprint), sep_bak.join(&file).into(), sep_bad_root.clone().into(), sep_pkgs.clone().into()]);
    assert!(!o.status.success(), "an extra package file not in the manifest is refused");
    let err = format!("{}{}", String::from_utf8_lossy(&o.stderr), String::from_utf8_lossy(&o.stdout));
    assert!(err.contains("extra") && err.contains("signed manifest"), "{err}");
    assert!(!sep_bad_root.exists());
    std::fs::remove_file(sep_pkgs.join("bk/builds/v1/extra")).unwrap();

    let fetched_restore_sh = into.join("kits").join(&file).join("restore.sh");
    let good = std::fs::read(&fetched_restore_sh).unwrap();
    std::fs::write(&fetched_restore_sh, b"#!/bin/sh\necho tampered\n").unwrap();
    let o = Command::new(MF).args(["backup", "verify"]).arg(&manifest).arg("--dir").arg(&into).args(["--key-fingerprint", &key_fingerprint]).output().unwrap();
    assert!(!o.status.success(), "a tampered restore.sh is refused by mf backup verify");
    let err = format!("{}{}", String::from_utf8_lossy(&o.stderr), String::from_utf8_lossy(&o.stdout));
    assert!(err.contains("kits/") && err.contains("sha256"), "{err}");
    std::fs::write(&fetched_restore_sh, good).unwrap();

    // Run step 1 of deploy/RESTORE.md verbatim (with this test store's values and test key) over
    // the fake S3 store, so the guide's hand verification stays in step with the manifest format.
    let guide = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/RESTORE.md")).unwrap();
    let step1 = guide.split("## 1. Get mf, restore.sh, restore-beads.sh and the store's key into place").nth(1).unwrap();
    let step1 = step1.split("\n```sh\n").nth(1).unwrap().split("\n```").next().unwrap();
    let test_pub = std::fs::read_to_string(&public).unwrap();
    let mf_sha = std::fs::read_dir(into.join("tools")).unwrap().flatten().find_map(|e| e.file_name().to_string_lossy().strip_prefix("mf-").map(str::to_string)).expect("the fetched tools/mf-<sha256>");
    let step1 = step1
        .replace("{{ENDPOINT}}", &s3url)
        .replace("{{BUCKET}}", "bkt")
        .replace("{{PREFIX}}", "mf/")
        .replace("{{REGION}}", "r1")
        .replace("{{BACKUP_NAME}}", &file)
        .replace("{{MF_SHA}}", &mf_sha)
        .replace("{{BACKUP_KEY_ID}}", &key_id)
        .replace("{{BACKUP_FINGERPRINT}}", &key_fingerprint)
        .replace("{{BACKUP_PUBKEY_PEM}}", test_pub.trim_end())
        .replace("<key ID>", "key-id")
        .replace("<secret>", "the-secret");
    let home = tmp.path().join("guide-home");
    std::fs::create_dir_all(&home).unwrap();
    let o = Command::new("sh").args(["-eu", "-c", &step1]).env("HOME", &home).output().unwrap();
    assert!(o.status.success(), "RESTORE.md step 1 failed:\n{}\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    let out = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(out.contains("Signature Verified Successfully"), "the guide's openssl step prints its expected output: {out}");
    assert!(out.contains("mf 0.1.0") || out.lines().any(|l| l.starts_with("mf ")), "the guide's ./mf --version runs: {out}");
    assert!(home.join("restore/backup-signing.pub").is_file() && home.join("restore/mf").is_file() && home.join("restore/restore.sh").is_file() && home.join("restore/restore-beads.sh").is_file());
    assert!(home.join("restore/manifest.payload").is_file() && home.join("restore/manifest.msg").is_file());

    let good = std::fs::read_to_string(&manifest).unwrap();
    let mut bad: serde_json::Value = serde_json::from_str(&good).unwrap();
    bad["sig"] = serde_json::Value::String("A".repeat(86));
    std::fs::write(&manifest, serde_json::to_string_pretty(&bad).unwrap()).unwrap();
    let r = tmp.path().join("tampered-manifest-refused");
    let o = restore(vec![os("--key-fingerprint"), os(&key_fingerprint), fetched.clone().into(), r.clone().into(), into.join("packages").into()]);
    assert!(!o.status.success(), "a tampered manifest is refused");
    let err = format!("{}{}", String::from_utf8_lossy(&o.stderr), String::from_utf8_lossy(&o.stdout));
    assert!(err.contains("signature") || err.contains("sig"), "{err}");
    assert!(!r.exists());
    std::fs::write(&manifest, good).unwrap();
}

/// mf-akm0: the RESTORE.md a backup puts in the store, followed from a key to a served forge: its
/// sh blocks of steps 1 to 4, as they are in the store, with only the reader's key and a free port
/// filled in. Not covered here: 3a, Beads databases (they need dolt and bd; see
/// `the_beads_dump_and_restore_round_trip_works`), "Git LFS" (needs an LFS store with objects) and
/// 5, putting the forge back into service (the installation's own machines).
#[test]
fn the_stores_restore_guide_leads_from_a_backup_to_a_served_forge() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let _owner = token(&root, "alex", "owner");
    let bare = root.join("repos/bk.git");
    std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
    let work = tmp.path().join("work");
    for args in [
        vec!["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()],
        vec!["init", "-q", "-b", "main", work.to_str().unwrap()],
        vec!["-C", work.to_str().unwrap(), "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "base"],
        vec!["-C", work.to_str().unwrap(), "push", "-q", bare.to_str().unwrap(), "main", "main:agent/other"],
    ] {
        let o = Command::new("git").args(&args).output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }
    let (s3url, store) = fake_s3();
    let secret = tmp.path().join("s3.secret");
    std::fs::write(&secret, "the-secret\n").unwrap();
    // The installation's own signing key, not the one built into mf: the guide has to name it.
    let key = tmp.path().join("backup-signing-key.pem");
    ok(&Command::new(MF).args(["release", "keygen", "--out"]).arg(&key).output().unwrap());
    let public = tmp.path().join("backup-signing.pub");
    {
        use base64::Engine;
        let said = ok(&Command::new(MF).args(["release", "pubkey", "--key"]).arg(&key).output().unwrap());
        let raw = said.lines().find_map(|l| l.strip_prefix("public key ")).unwrap().trim();
        let mut der = vec![0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
        der.extend(base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(raw).unwrap());
        let body = base64::engine::general_purpose::STANDARD.encode(&der);
        std::fs::write(&public, format!("-----BEGIN PUBLIC KEY-----\n{body}\n-----END PUBLIC KEY-----\n")).unwrap();
    }
    std::fs::write(
        root.join("mf.toml"),
        format!(
            "[wake]\nowners = [\"sam\"]\n[clock]\nurl = \"{s3url}\"\n[backup]\nevery_hours = 24\nscript = \"{}\"\ndir = \"{}\"\nkeep_local = 1\nkeep = 2\nsigning_key_file = \"{}\"\nsigning_public_key_file = \"{}\"\n[backup.s3]\nendpoint = \"{s3url}\"\nbucket = \"bkt\"\nregion = \"r1\"\nprefix = \"mf/\"\naccess_key_id = \"key-id\"\nsecret_file = \"{}\"\n",
            Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/backup.sh").display(),
            root.join("backups").display(),
            key.display(),
            public.display(),
            secret.display()
        ),
    )
    .unwrap();
    std::fs::write(root.join("restore-notes.md"), "The key is in the blue safe.\n").unwrap();
    ok(&Command::new(MF).args(["backup", "now", "--root"]).arg(&root).output().unwrap());

    let guide = String::from_utf8(store.lock().unwrap()["mf/RESTORE.md"].clone()).unwrap();
    assert!(guide.contains("`sam`") && guide.contains("The key is in the blue safe.") && guide.contains(secret.to_str().unwrap()), "{guide}");
    assert!(!guide.contains("the-secret") && !guide.contains("PRIVATE KEY") && !guide.contains("{{"), "{guide}");
    let block = |heading: &str| -> String {
        let section = guide.split(heading).nth(1).unwrap_or_else(|| panic!("no {heading}"));
        section.split("\n```sh\n").nth(1).unwrap().split("\n```").next().unwrap().to_string()
    };
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let script = ["\n## 1. ", "\n## 2. ", "\n## 3. ", "\n## 4. "]
        .map(block)
        .join("\n")
        .replace("<key ID>", "key-id")
        .replace("<secret>", "the-secret")
        .replace("47760", &port.to_string());
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    // The server step 4 starts is stopped even when a later line fails.
    let script = format!("trap 'kill $(cat \"$HOME/restore/serve.pid\" 2>/dev/null) 2>/dev/null || true' EXIT\n{script}");
    let o = Command::new("sh").args(["-eu", "-c", &script]).env("HOME", &home).env_remove("MF_URL").env_remove("MF_TOKEN").output().unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success(), "the guide failed:\n{out}\n{}", String::from_utf8_lossy(&o.stderr));
    // Every ref restored is served, and HEAD.
    let restored = home.join("restore/root/repos/bk.git");
    let refs = Command::new("git").arg("--git-dir").arg(&restored).args(["for-each-ref", "--format=%(refname)"]).output().unwrap();
    let refs = String::from_utf8_lossy(&refs.stdout);
    assert!(refs.contains("refs/heads/main") && refs.contains("refs/heads/agent/other"), "{refs}");
    let n = refs.lines().count();
    assert!(out.contains(&format!("bk: served {} refs, on disk {n}", n + 1)), "{out}\n{}", String::from_utf8_lossy(&o.stderr));
}

/// mf-y6m1: step 4 of the restore guide waits for /healthz instead of sleeping a fixed 2 s, so a
/// server that takes longer than that on a loaded box still passes, and a dead or silent one is
/// said with a limit.
#[test]
fn the_restore_guides_server_check_waits_for_a_slow_server() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("root/repos")).unwrap();
    let o = Command::new("git").args(["init", "-q", "--bare"]).arg(dir.join("root/repos/bk.git")).output().unwrap();
    assert!(o.status.success());
    let mf = dir.join("mf");
    std::fs::write(&mf, "#!/bin/sh\ncase \"$1\" in\n  config) exit 0 ;;\n  token) echo tok ;;\n  serve) exec sleep 30 ;;\n  *) exit 1 ;;\nesac\n").unwrap();
    std::fs::set_permissions(&mf, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let h = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        let server = tiny_http::Server::http(("127.0.0.1", port)).unwrap();
        for req in server.incoming_requests().take(2) {
            assert_eq!(req.url(), "/healthz");
            req.respond(tiny_http::Response::from_string("{\"ok\":true}\n")).unwrap();
        }
    });
    let guide = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/RESTORE.md")).unwrap();
    let step4 = guide.split("\n## 4. ").nth(1).unwrap().split("\n```sh\n").nth(1).unwrap().split("\n```").next().unwrap().replace("47760", &port.to_string());
    let script = format!("trap 'kill $(cat serve.pid 2>/dev/null) 2>/dev/null || true' EXIT\n{step4}");
    let o = Command::new("sh").args(["-eu", "-c", &script]).current_dir(dir).output().unwrap();
    assert!(o.status.success(), "step 4 failed while the server started after 3 s:\n{}\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).contains("{\"ok\":true}"), "{}", String::from_utf8_lossy(&o.stdout));
    h.join().unwrap();
}

/// mf-pgco: the restore rehearsal fetches and restores the newest backup's whole chain (or the
/// one --name gives), says which backup and how many layers it restored, and compares each repo's
/// refs with that newest layer's repos/<repo>.refs. A chain of a full and two dailies moves one
/// branch, creates one and deletes one: the rehearsal passes on the newest state, and fails when
/// a restore leaves out the newest daily.
#[test]
fn the_restore_rehearsal_takes_the_newest_backup_and_checks_the_newest_refs() {
    use base64::Engine;
    use sha2::Digest;
    use std::os::unix::fs::{symlink, PermissionsExt};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let _owner = token(&root, "alex", "owner");
    let (s3url, store) = fake_s3();
    let secret = tmp.path().join("s3.secret");
    std::fs::write(&secret, "the-secret\n").unwrap();
    let key = tmp.path().join("backup-signing-key.pem");
    ok(&Command::new(MF).args(["release", "keygen", "--out"]).arg(&key).output().unwrap());
    let pubkey = ok(&Command::new(MF).args(["release", "pubkey", "--key"]).arg(&key).output().unwrap());
    let field = |name: &str| pubkey.lines().find_map(|l| l.strip_prefix(name)).unwrap_or("").trim().to_string();
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(field("public key ")).unwrap();
    let fingerprint = hex::encode(sha2::Sha256::digest(&raw));
    let public = tmp.path().join("backup-signing.pub");
    {
        let mut der = vec![0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
        der.extend_from_slice(&raw);
        let body = base64::engine::general_purpose::STANDARD.encode(&der);
        std::fs::write(&public, format!("-----BEGIN PUBLIC KEY-----\n{body}\n-----END PUBLIC KEY-----\n")).unwrap();
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/backup.sh");
    let cfg = format!(
        "[clock]\nurl = \"{s3url}\"\n[backup]\nevery_hours = 24\nscript = \"{}\"\ndir = \"{}\"\nkeep_local = 1\nkeep = 2\nsigning_key_file = \"{}\"\nsigning_public_key_file = \"{}\"\n[backup.s3]\nendpoint = \"{s3url}\"\nbucket = \"bkt\"\nregion = \"r1\"\nprefix = \"mf/\"\naccess_key_id = \"key-id\"\nsecret_file = \"{}\"\n",
        script.display(),
        root.join("backups").display(),
        key.display(),
        public.display(),
        secret.display()
    );
    std::fs::write(root.join("mf.toml"), &cfg).unwrap();
    std::fs::create_dir_all(root.join("packages/bk/builds/v1")).unwrap();
    std::fs::write(root.join("packages/bk/builds/v1/app.tar.gz"), "a build").unwrap();

    // A repo whose refs change over a full and two dailies: a branch is moved, one is created and
    // one deleted after the full. The newest daily also moves main, so leaving it out is visible.
    let bare = root.join("repos/bk.git");
    std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
    let o = Command::new("git").args(["init", "-q", "--bare", "--initial-branch=main"]).arg(&bare).output().unwrap();
    assert!(o.status.success(), "git init --bare: {}", String::from_utf8_lossy(&o.stderr));
    let work = tmp.path().join("bk-work");
    let gitw = |args: &[&str]| -> String {
        let o = Command::new("git")
            .args(["-C", work.to_str().unwrap(), "-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let publish = |branch: &str| {
        let o = Command::new("git")
            .arg("--git-dir")
            .arg(&bare)
            .args(["fetch", "-q", "-f"])
            .arg(&work)
            .arg(format!("{branch}:refs/heads/{branch}"))
            .output()
            .unwrap();
        assert!(o.status.success(), "publish {branch}: {}", String::from_utf8_lossy(&o.stderr));
    };
    let commit = |branch: &str, from: Option<&str>, file: &str| -> String {
        match from {
            Some(b) => gitw(&["checkout", "-q", "-B", branch, b]),
            None => gitw(&["checkout", "-q", "-B", branch]),
        };
        std::fs::write(work.join(file), file).unwrap();
        gitw(&["add", "-A"]);
        gitw(&["commit", "-q", "-m", file]);
        let sha = gitw(&["rev-parse", "HEAD"]);
        publish(branch);
        sha
    };
    assert!(Command::new("git").args(["init", "-q", "-b", "main"]).arg(&work).status().unwrap().success());
    let _base = commit("main", None, "base");
    let _gone1 = commit("agent/gone", Some("main"), "gone");
    let _move1 = commit("agent/move", Some("main"), "move1");
    // An archived repository, which only its owner may read.
    let list = tmp.path().join("old.refs");
    std::fs::write(&list, ok(&Command::new("git").arg("-C").arg(&work).args(["for-each-ref", "--format=%(objectname) %(refname)"]).output().unwrap())).unwrap();
    gitw(&["checkout", "-q", "main"]);
    ok(&Command::new(MF).args(["repo", "register-archive", "old", "--owner", "person:alex", "--root"]).arg(&root).arg("--from").arg(work.join(".git")).arg("--refs").arg(&list).output().unwrap());
    let now = || Command::new(MF).args(["backup", "now", "--root"]).arg(&root).output().unwrap();
    let o = now();
    let said = ok(&o);
    assert!(said.contains("(full)"), "{said}");
    std::thread::sleep(Duration::from_millis(1100)); // backup.sh names tarballs by the second

    // Daily 1: main moves and agent/move is force-moved (the branch move).
    let main1 = commit("main", Some("main"), "daily1");
    let move2 = commit("agent/move", Some("agent/move"), "move2");
    let said = ok(&now());
    assert!(said.contains("(incremental on "), "{said}");
    std::thread::sleep(Duration::from_millis(1100));

    // Daily 2: main moves again, a new branch appears and agent/gone is deleted.
    let main2 = commit("main", Some("main"), "daily2");
    let new_sha = commit("agent/new", Some("main"), "new-branch");
    let d = Command::new("git").arg("--git-dir").arg(&bare).args(["update-ref", "-d", "refs/heads/agent/gone"]).output().unwrap();
    assert!(d.status.success(), "delete agent/gone: {}", String::from_utf8_lossy(&d.stderr));
    let said = ok(&now());
    assert!(said.contains("(incremental on "), "{said}");

    let keys: Vec<String> = store.lock().unwrap().keys().cloned().collect();
    let mut tarballs: Vec<String> = keys.iter().filter(|k| k.starts_with("mf/mf-backup-") && !k.ends_with(".manifest")).cloned().collect();
    tarballs.sort();
    assert_eq!(tarballs.len(), 3, "a full and two dailies: {keys:?}");
    let daily1 = tarballs[1].trim_start_matches("mf/").to_string();
    let newest = tarballs[2].trim_start_matches("mf/").to_string();

    let rehearse = Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/wicket/rehearse/rehearse.sh");
    let restore = Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/restore.sh");
    let mf_bin = Path::new(MF);
    // A work directory whose path has spaces, as the fetch and restore paths then do too.
    let setup = |name: &str, omit_newest_daily: bool| -> std::path::PathBuf {
        let wd = tmp.path().join(name);
        std::fs::create_dir_all(&wd).unwrap();
        if omit_newest_daily {
            // A test-only mf wrapper: restore.sh's `backup chain` drops the newest (last) layer,
            // so the restore leaves the newest daily out while the rehearsal checks its refs.
            let real = wd.join("mf.real");
            symlink(mf_bin, &real).unwrap();
            let wrapper = wd.join("mf");
            std::fs::write(
                &wrapper,
                "#!/bin/sh\nif [ -n \"${MF_BIN:-}\" ] && [ \"${1:-}\" = backup ] && [ \"${2:-}\" = chain ]; then\n  out=$(\"$REHEARSE_REAL_MF\" \"$@\") || exit $?\n  printf '%s\\n' \"$out\" | sed '$d'\n  exit 0\nfi\nexec \"$REHEARSE_REAL_MF\" \"$@\"\n",
            )
            .unwrap();
            let mut perm = std::fs::metadata(&wrapper).unwrap().permissions();
            perm.set_mode(0o755);
            std::fs::set_permissions(&wrapper, perm).unwrap();
            // And its restore loses the archive's mark.
            std::fs::write(wd.join("restore.sh"), format!("sh '{}' \"$@\" && rm restored/repos/old.git/mf-archived.json\n", restore.display())).unwrap();
        } else {
            symlink(mf_bin, wd.join("mf")).unwrap();
            symlink(&restore, wd.join("restore.sh")).unwrap();
        }
        std::fs::write(wd.join("b2.toml"), &cfg).unwrap();
        wd
    };
    let run = |wd: &Path, omit_newest_daily: bool, name: Option<&str>| -> Output {
        let mut cmd = Command::new("sh");
        cmd.arg(&rehearse).args(["--key-fingerprint", &fingerprint]).env("MF_REHEARSE_WORKDIR", wd).env("MF_REHEARSE_PORT", free_port().to_string());
        if let Some(n) = name {
            cmd.args(["--name", n]);
        }
        if omit_newest_daily {
            cmd.env("REHEARSE_REAL_MF", wd.join("mf.real"));
        }
        cmd.output().unwrap()
    };

    // The rehearsal fetches the newest backup (not the oldest tarball in f/), restores all three
    // layers, reports them, and checks the refs of the newest state.
    let wd = setup("rehearse work dir", false);
    let o = run(&wd, false, None);
    let out = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(o.status.success(), "the newest-backup rehearsal failed: {out}");
    assert!(out.contains(&format!("PASS backup {newest}: 3 layer(s) restored")), "the rehearsal names the backup fetch fetched ({newest}) and how many layers it restored: {out}");
    assert!(out.contains(&format!("tarball {newest}")), "the rehearsal took the tarball fetch named: {out}");
    assert!(out.contains("--key-fingerprint") && out.contains("(not the pinned backup key)"), "a test key fingerprint is printed plainly: {out}");
    assert!(out.contains("refs match the newest layer's .refs"), "{out}");
    for want in ["old: archive of person:alex, both marks, its 3 refs as registered", "old: clones over HTTP at main", "old: refuses its owner's push"] {
        assert!(out.contains(&format!("PASS {want}")), "{want}: {out}");
    }
    let refs = Command::new("git").arg("--git-dir").arg(wd.join("restored/repos/bk.git")).args(["for-each-ref", "--format=%(objectname) %(refname)"]).output().unwrap();
    assert!(refs.status.success(), "{}", String::from_utf8_lossy(&refs.stderr));
    let refs = String::from_utf8_lossy(&refs.stdout).to_string();
    for want in [format!("{main2} refs/heads/main"), format!("{move2} refs/heads/agent/move"), format!("{new_sha} refs/heads/agent/new")] {
        assert!(refs.contains(&want), "restored newest state lacks {want}: {refs}");
    }
    assert!(!refs.contains("refs/heads/agent/gone"), "the deleted branch stays deleted: {refs}");

    // --name rehearses the backup named: the first daily with its two-layer chain, not the newest.
    let wd = setup("rehearse named", false);
    let o = run(&wd, false, Some(&daily1));
    let out = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(o.status.success(), "the named-backup rehearsal failed: {out}");
    assert!(out.contains(&format!("PASS backup {daily1}: 2 layer(s) restored")), "{out}");
    let refs = Command::new("git").arg("--git-dir").arg(wd.join("restored/repos/bk.git")).args(["for-each-ref", "--format=%(objectname) %(refname)"]).output().unwrap();
    let refs = String::from_utf8_lossy(&refs.stdout).to_string();
    assert!(refs.contains(&format!("{main1} refs/heads/main")) && refs.contains("refs/heads/agent/gone"), "named backup restored its own state: {refs}");
    assert!(!refs.contains("refs/heads/agent/new"), "the later daily's branch is not in the named backup: {refs}");

    // Leaving out the newest daily (restoring only the full and the first daily) must fail the
    // rehearsal's refs check, not pass on the older state. So must an archive without its mark.
    let wd = setup("rehearse left out", true);
    let o = run(&wd, true, None);
    let out = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(!o.status.success(), "a rehearsal that leaves out the newest daily must fail: {out}");
    assert!(out.contains("FAIL bk: refs differ from the newest layer's .refs"), "{out}");
    assert!(out.contains("FAIL archived repositories\nold: its mark in the repository") && out.contains("FAIL old: its archive mark is not the newest layer's"), "{out}");
}

/// mf-9e8.3: `mf backup scrub` re-checks the newest backup's manifest and files and a sample of
/// LFS objects; a clean store is clean, an altered tarball and chunk are both reported and alerted
/// through notify.toml, and the report is in `mf backup status` and `mf lfs status`.
#[test]
fn scrub_rechecks_the_newest_backup_and_an_lfs_sample_and_reports_changes() {
    use sha2::Digest;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "scr"]));
    let (s3url, store) = fake_s3();
    let secret = tmp.path().join("secret");
    std::fs::write(&secret, "the-secret\n").unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/backup.sh");
    let key = tmp.path().join("backup-signing-key.pem");
    ok(&Command::new(MF).args(["release", "keygen", "--out"]).arg(&key).output().unwrap());
    let pubkey = ok(&Command::new(MF).args(["release", "pubkey", "--key"]).arg(&key).output().unwrap());
    let field = |name: &str| pubkey.lines().find_map(|l| l.strip_prefix(name)).unwrap_or("").trim().to_string();
    let public = tmp.path().join("backup-signing.pub");
    {
        use base64::Engine;
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(field("public key ")).unwrap();
        let mut der = vec![0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
        der.extend_from_slice(&raw);
        let body = base64::engine::general_purpose::STANDARD.encode(&der);
        std::fs::write(&public, format!("-----BEGIN PUBLIC KEY-----\n{body}\n-----END PUBLIC KEY-----\n")).unwrap();
    }
    let cfg = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    std::fs::write(
        root.join("mf.toml"),
        format!(
            "{cfg}\n[clock]\nurl = \"{s3url}\"\n[backup]\nevery_hours = 24\nscript = \"{}\"\ndir = \"{}\"\nkeep_local = 1\nkeep = 2\nsigning_key_file = \"{}\"\nsigning_public_key_file = \"{}\"\n[backup.s3]\nendpoint = \"{s3url}\"\nbucket = \"bkt\"\nregion = \"r1\"\nprefix = \"mf/\"\naccess_key_id = \"key-id\"\nsecret_file = \"{}\"\n[lfs]\ncache_gb = 1\nmax_object_mb = 8\n[lfs.s3]\nendpoint = \"{s3url}\"\nbucket = \"bkt\"\nregion = \"r1\"\nprefix = \"lf/\"\naccess_key_id = \"key-id\"\nsecret_file = \"{}\"\n",
            script.display(),
            root.join("backups").display(),
            key.display(),
            public.display(),
            secret.display(),
            secret.display()
        ),
    )
    .unwrap();
    // One LFS object in the same fake store, in its chunk form.
    let lfs_body = b"an LFS object the scrub rebuilds and checks\n".repeat(30);
    let oid = hex::encode(sha2::Sha256::digest(&lfs_body));
    let chunk_key = format!("lf/lfs/chunks/{}/{}/{}", &oid[..2], &oid[2..4], oid);
    let lfs_manifest = serde_json::json!({
        "oid": oid, "size": lfs_body.len(),
        "chunks": [{ "hash": oid, "size": lfs_body.len(), "zstd": false }],
    });
    {
        let mut o = store.lock().unwrap();
        o.insert(chunk_key.clone(), lfs_body.clone());
        o.insert(format!("lf/lfs/manifests/{oid}"), serde_json::to_vec(&lfs_manifest).unwrap());
    }
    // notify.toml records alerts in a file.
    let notify_out = tmp.path().join("notify.out");
    let notify_script = tmp.path().join("notify.sh");
    std::fs::write(&notify_script, "#!/bin/sh\nprintf '[%s]\\n' \"$MF_EVENT\" >> \"$1\"\ncat >> \"$1\"\n").unwrap();
    std::fs::write(root.join("notify.toml"), format!("command = [\"sh\", {:?}, {:?}]\n", notify_script.to_str().unwrap(), notify_out.to_str().unwrap())).unwrap();

    let now = Command::new(MF).args(["backup", "now", "--root"]).arg(&root).output().unwrap();
    ok(&now);

    // Clean: the newest backup and the one LFS object verify; no alert.
    let out = Command::new(MF).args(["backup", "scrub", "--root"]).arg(&root).arg("--json").output().unwrap();
    assert!(out.status.success(), "clean scrub: stdout {} stderr {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["ok"], true, "{report}");
    assert!(report["newest_backup"].as_str().unwrap_or("").contains("mf-backup-"), "{report}");
    assert_eq!((report["lfs_objects"].as_u64(), report["lfs_sampled"].as_u64(), report["lfs_verified"].as_u64()), (Some(1), Some(1), Some(1)), "{report}");
    assert!(!notify_out.exists(), "a clean scrub sends no alert");

    let st = Command::new(MF).args(["backup", "status", "--root"]).arg(&root).arg("--json").output().unwrap();
    let st: serde_json::Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(st["last_scrub"]["ok"], true, "{st}");
    let lfs_st = Command::new(MF).args(["lfs", "status", "--root"]).arg(&root).arg("--json").output().unwrap();
    let lfs_st: serde_json::Value = serde_json::from_slice(&lfs_st.stdout).unwrap();
    assert_eq!(lfs_st["last_scrub"]["ok"], true, "{lfs_st}");
    let lfs_text = Command::new(MF).args(["lfs", "status", "--root"]).arg(&root).output().unwrap();
    assert!(String::from_utf8_lossy(&lfs_text.stdout).contains("last scrub: clean at"), "{}", String::from_utf8_lossy(&lfs_text.stdout));

    // Altered in the store: the newest tarball and the LFS chunk.
    let backup_key = store.lock().unwrap().keys().find(|k| k.starts_with("mf/mf-backup-") && !k.ends_with(".manifest")).cloned().unwrap();
    {
        let mut o = store.lock().unwrap();
        o.get_mut(&backup_key).unwrap().push(b'x');
        let c = o.get_mut(&chunk_key).unwrap();
        c[0] ^= 0xff;
    }
    let out = Command::new(MF).args(["backup", "scrub", "--root"]).arg(&root).arg("--json").output().unwrap();
    assert!(!out.status.success(), "a changed store fails the scrub");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["ok"], false, "{report}");
    let failures = report["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 2, "{report}");
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(text.contains(&backup_key) && text.contains("sha256") && text.contains(&oid) && text.contains("sha256"), "{text}");
    let heard = std::fs::read_to_string(&notify_out).unwrap_or_default();
    assert!(heard.contains("[scrub_failed]") && heard.contains(&backup_key) && heard.contains(&oid), "notify.toml alert: {heard:?}");

    // Both status commands show the failure.
    let st = Command::new(MF).args(["backup", "status", "--root"]).arg(&root).output().unwrap();
    let st = String::from_utf8_lossy(&st.stdout).to_string();
    assert!(st.contains("last scrub: FAILED") && st.contains(&backup_key) && st.contains(&oid), "{st}");
    let lfs_st = Command::new(MF).args(["lfs", "status", "--root"]).arg(&root).output().unwrap();
    let lfs_st = String::from_utf8_lossy(&lfs_st.stdout).to_string();
    assert!(lfs_st.contains("last scrub: FAILED") && lfs_st.contains(&backup_key) && lfs_st.contains(&oid), "{lfs_st}");
}

#[test]
fn a_branchs_outcome_over_http_still_reads_after_the_branch_is_deleted() {
    // mf-em5: the whole history, not the gate's answer now. The branch ref is gone before it is asked.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let tok = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &tok, &["repo", "create", "oc"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/oc.git", s.url.replace("http://", &format!("http://alex:{tok}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let a = |args: &[&str]| mf(&s, &tok, &[&["-R", "oc"], args].concat());
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-em5-e"]));
    write_ci(&work, "echo ok");
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "worked"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-em5-e"]));
    ok(&a(&["ci", "wait", "agent/mf-em5-e", "--timeout", "60"]));
    ok(&a(&["review", "request", "agent/mf-em5-e"]));
    ok(&a(&["approve", "agent/mf-em5-e"]));
    // No main run to replace the branch's CI note, so the head's own run stays the record.
    ok(&mf(&s, &tok, &["ci", "drain"]));
    ok(&a(&["merge", "agent/mf-em5-e"]));
    // The merge archived the branch out of refs/heads/, so it is gone before outcome is asked.

    let v = json(&a(&["outcome", "agent/mf-em5-e", "--json"]));
    assert_eq!(v["branches"].as_array().unwrap().len(), 1, "{v}");
    let b = &v["branches"][0];
    assert_eq!(b["ref"], "refs/heads/agent/mf-em5-e");
    assert_eq!(b["heads"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(b["heads"][0]["runs"][0]["status"], "pass", "{v}");
    let verdicts: Vec<&str> = b["reviews"].as_array().unwrap().iter().map(|r| r["verdict"].as_str().unwrap()).collect();
    assert_eq!(verdicts, ["request", "approve"], "{v}");
    assert_eq!(b["merges"].as_array().unwrap().len(), 1, "{v}");

    // A bead finds it too, and the batch --since sees it while a later date does not.
    assert_eq!(json(&a(&["outcome", "mf-em5", "--json"]))["branches"][0]["ref"], "refs/heads/agent/mf-em5-e");
    assert_eq!(json(&a(&["outcome", "--since", "2000-01-01", "--json"]))["branches"].as_array().unwrap().len(), 1);
    assert_eq!(json(&a(&["outcome", "--since", "2999-01-01", "--json"]))["branches"].as_array().unwrap().len(), 0);
    let human = ok(&a(&["outcome", "agent/mf-em5-e"]));
    assert!(human.contains("agent/mf-em5-e (mf-em5)") && human.contains("CI run") && human.contains("merged "), "{human}");
}

#[test]
fn the_drain_json_names_the_nodes_ci_avoids() {
    // mf-30k: an operator, and the queue page, see which nodes mf is keeping CI off, and why.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    // The server made the table on its first open of mf.db; three failures in the hour make it
    // suspect, as a run of boxes ending without a status would.
    let now = chrono::Utc::now().timestamp();
    let c = rusqlite::Connection::open(root.join("mf.db")).unwrap();
    let times = format!("[{},{},{}]", now - 120, now - 60, now);
    c.execute("INSERT INTO node_health (node, failures, suspect_since) VALUES (?1, ?2, ?3)", rusqlite::params!["n2", times, now]).unwrap();
    drop(c);
    let d: serde_json::Value = ureq::get(&format!("{}/api/ci/drain", s.url)).set("Authorization", &format!("Bearer {owner}")).call().unwrap().into_json().unwrap();
    assert_eq!(d["nodes"][0]["node"], "n2", "{d}");
    assert_eq!(d["nodes"][0]["failures"], 3, "{d}");
    assert!(d["nodes_text"].as_str().unwrap().starts_with("node n2 avoided: 3 box failures, last "), "{d}");
}

/// The push check reads [lfs] from the config mf serve was given (mf-1l2.2), wherever it is. mf on
/// wicket serves with `--config /workspace/mf.toml` and its data root holds no mf.toml: looking for
/// `<root>/mf.toml` there would refuse every push to every repo.
#[test]
fn the_lfs_push_check_reads_the_config_mf_serve_was_given_not_the_data_roots() {
    use sha2::Digest;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let port = free_port();
    let listen = format!("127.0.0.1:{port}");
    write_config(&root, &listen, "");
    let (s3url, _store) = fake_s3();
    let secret = tmp.path().join("lfs.secret");
    std::fs::write(&secret, "the-lfs-secret\n").unwrap();
    // The config moves out of the data root, as mf on wicket has it.
    let conf = tmp.path().join("program/mf.toml");
    std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
    let plain = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    std::fs::write(&conf, format!("{plain}\n[lfs]\ncache_gb = 1\nmax_object_mb = 8\n[lfs.s3]\nendpoint = \"{s3url}\"\nbucket = \"bkt\"\nregion = \"r1\"\nprefix = \"lf/\"\naccess_key_id = \"key-id\"\nsecret_file = \"{}\"\n", secret.display())).unwrap();
    std::fs::remove_file(root.join("mf.toml")).unwrap();
    let (child, stderr) = spawn_captured(Command::new(MF).args(["serve", "--root"]).arg(&root).arg("--config").arg(&conf));
    let url = format!("http://{listen}");
    let deadline = Instant::now() + Duration::from_secs(120);
    while ureq::get(&format!("{url}/healthz")).call().is_err() {
        assert!(Instant::now() < deadline, "server did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
    let s = Server { child, url, sandboxed: false, stderr, startup: String::new() };
    assert!(!root.join("mf.toml").exists(), "the data root has no mf.toml, as on wicket");
    ok(&mf(&s, &owner, &["repo", "create", "lc"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/lc.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    // A push with no LFS in it goes through.
    ok(&git(&work, &["checkout", "-q", "-b", "agent/plain"]));
    std::fs::write(work.join("a.txt"), "plain\n").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "plain"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/plain"]));
    // A pointer without its object is refused: the hook found [lfs] in the given config.
    let oid = hex::encode(sha2::Sha256::digest(b"never uploaded"));
    std::fs::write(work.join("big.bin"), format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 14\n")).unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "a pointer"]));
    let said = refused(&git(&work, &["push", "-q", "origin", "agent/plain"]), "an LFS pointer whose object the repo doesn't hold");
    assert!(said.contains(&oid), "{said}");
}

/// [lfs]'s push check (mf-1l2.2): a hand-written pointer file needs no git-lfs, so CI runs this.
/// Its object is missing: the push is refused, naming the file, the oid and the command that brings
/// it. Uploaded through the batch API, the same push is accepted.
#[test]
fn a_pushed_lfs_pointer_without_its_object_is_refused_until_it_is_uploaded() {
    use sha2::Digest;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "lp"]));
    // Read by the update hook on each push, so writing [lfs] now takes effect without a restart.
    let (s3url, _store) = fake_s3();
    let secret = tmp.path().join("lfs.secret");
    std::fs::write(&secret, "the-lfs-secret\n").unwrap();
    let plain = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    let lfs_toml = format!(
        "\n[lfs]\ncache_gb = 1\nmax_object_mb = 8\n[lfs.s3]\nendpoint = \"{s3url}\"\nbucket = \"bkt\"\nregion = \"r1\"\nprefix = \"lf/\"\naccess_key_id = \"key-id\"\nsecret_file = \"{}\"\n",
        secret.display()
    );
    std::fs::write(root.join("mf.toml"), format!("{plain}{lfs_toml}")).unwrap();

    let work = tmp.path().join("work");
    let remote = format!("{}/git/lp.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-1l2-lfs"]));
    let body = b"the object behind a hand-written pointer\n".repeat(100);
    let oid = hex::encode(sha2::Sha256::digest(&body));
    let pointer = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n", body.len());
    std::fs::create_dir_all(work.join("data")).unwrap();
    std::fs::write(work.join("data/big.bin"), &pointer).unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "an LFS pointer without its object"]));
    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();

    let first = git(&work, &["push", "-q", "origin", "agent/mf-1l2-lfs"]);
    let said = refused(&first, "an LFS pointer whose object the repo doesn't hold");
    for want in ["data/big.bin", oid.as_str(), "git lfs push --all origin agent/mf-1l2-lfs"] {
        assert!(said.contains(want), "expected {want:?} in: {said}");
    }

    // The batch API hands back the upload mf holds the object at; the PUT records it for lp.
    let batch = ureq::post(&format!("{}/git/lp.git/info/lfs/objects/batch", s.url))
        .set("Authorization", &format!("Bearer {owner}"))
        .set("Content-Type", "application/vnd.git-lfs+json")
        .send_json(serde_json::json!({ "operation": "upload", "objects": [{ "oid": oid, "size": body.len() }] }))
        .unwrap()
        .into_json::<serde_json::Value>()
        .unwrap();
    let href = batch["objects"][0]["actions"]["upload"]["href"].as_str().unwrap_or_else(|| panic!("no upload action: {batch}")).to_string();
    match ureq::put(&href).set("Authorization", &format!("Bearer {owner}")).send_bytes(&body) {
        Ok(_) => {}
        Err(e) => panic!("the batch's upload failed: {e}"),
    }

    let again = git(&work, &["push", "-q", "origin", "agent/mf-1l2-lfs"]);
    ok(&again);
    let ls = ok(&git(&work, &["ls-remote", "origin", "refs/heads/agent/mf-1l2-lfs"]));
    assert!(ls.starts_with(&sha), "the branch is at {sha}: {ls}");
}

/// `mf repo import` brings the source's LFS objects with it (mf-1l2.8): before, an imported repo's
/// LFS files were pointers whose objects stayed behind, unservable here.
#[test]
fn an_import_brings_the_sources_lfs_objects_so_its_files_serve() {
    use sha2::Digest;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "src"]));
    // [lfs] is read on each LFS request, so writing it now takes effect without a restart.
    let (s3url, _store) = fake_s3();
    let secret = tmp.path().join("lfs.secret");
    std::fs::write(&secret, "s\n").unwrap();
    let plain = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    std::fs::write(
        root.join("mf.toml"),
        format!("{plain}\n[import]\ntransports = [\"https\", \"http\"]\n[lfs]\ncache_gb = 1\nmax_object_mb = 8\n[lfs.s3]\nendpoint = \"{s3url}\"\nbucket = \"bkt\"\nregion = \"r1\"\nprefix = \"lf/\"\naccess_key_id = \"key-id\"\nsecret_file = \"{}\"\n", secret.display()),
    )
    .unwrap();
    // A branch of src holding a pointer, with its object uploaded through the batch API, merged to
    // main so the import has one.
    let work = tmp.path().join("work");
    let remote = format!("{}/git/src.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "ci"]));
    ok(&git(&work, &["push", "-q", "-f", "origin", "HEAD:refs/heads/agent/mf-1-base"]));
    ok(&mf(&s, &owner, &["-R", "src", "ci", "wait", "agent/mf-1-base", "--timeout", "120"]));
    let body = b"the reference archive a pointer stands for\n".repeat(100);
    let oid = hex::encode(sha2::Sha256::digest(&body));
    let batch = ureq::post(&format!("{}/git/src.git/info/lfs/objects/batch", s.url))
        .set("Authorization", &format!("Bearer {owner}"))
        .set("Content-Type", "application/vnd.git-lfs+json")
        .send_json(serde_json::json!({ "operation": "upload", "objects": [{ "oid": oid, "size": body.len() }] }))
        .unwrap()
        .into_json::<serde_json::Value>()
        .unwrap();
    let href = batch["objects"][0]["actions"]["upload"]["href"].as_str().unwrap_or_else(|| panic!("no upload action: {batch}")).to_string();
    ureq::put(&href).set("Authorization", &format!("Bearer {owner}")).send_bytes(&body).unwrap();
    std::fs::write(
        work.join("ref.bin"),
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n", body.len()),
    )
    .unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "the object's pointer"]));
    ok(&git(&work, &["push", "-q", "-f", "origin", "HEAD:refs/heads/agent/mf-1-pointer"]));
    ok(&mf(&s, &owner, &["-R", "src", "ci", "wait", "agent/mf-1-pointer", "--timeout", "120"]));
    ok(&mf(&s, &owner, &["-R", "src", "merge", "agent/mf-1-pointer"]));

    // The import comes over http(s) only, with the token in the url as git's own would have it.
    let from = format!("{}/git/src.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    let said = ok(&mf(&s, &owner, &["repo", "import", "dst", "--from", &from]));
    assert!(said.contains("1 LFS object(s)"), "the import says it brought the object: {said}");
    // And dst serves it: the bytes, not the pointer.
    // mf lfs download reads the data root itself: it is the store's own check.
    let out = tmp.path().join("out.bin");
    let dl = Command::new(MF).args(["lfs", "download", "dst", &oid, "-o"]).arg(&out).arg("--root").arg(&root).output().unwrap();
    ok(&dl);
    assert_eq!(std::fs::read(&out).unwrap(), body);
}

/// The review page's LFS download (mf-1l2.4): its link is a GET of one object's bytes, and the
/// page is signed in by its session cookie, so that route takes the session as any read does.
/// Git's own paths still never do, and an upload is a write.
#[test]
fn a_pages_session_downloads_an_lfs_object_and_never_fetches_git() {
    use sha2::Digest;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "sess"]));
    // [lfs] is read on each LFS request, so adding it now takes effect without a restart.
    let (s3url, _store) = fake_s3();
    let secret = tmp.path().join("lfs.secret");
    std::fs::write(&secret, "s\n").unwrap();
    let plain = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    std::fs::write(
        root.join("mf.toml"),
        format!("{plain}\n[lfs]\ncache_gb = 1\nmax_object_mb = 8\n[lfs.s3]\nendpoint = \"{s3url}\"\nbucket = \"bkt\"\nregion = \"r1\"\nprefix = \"lf/\"\naccess_key_id = \"key-id\"\nsecret_file = \"{}\"\n", secret.display()),
    )
    .unwrap();
    let body = b"a session's lfs object\n".repeat(50);
    let oid = hex::encode(sha2::Sha256::digest(&body));
    let batch: serde_json::Value = ureq::post(&format!("{}/git/sess.git/info/lfs/objects/batch", s.url))
        .set("Authorization", &format!("Bearer {owner}"))
        .set("Content-Type", "application/vnd.git-lfs+json")
        .send_json(serde_json::json!({ "operation": "upload", "objects": [{ "oid": oid, "size": body.len() }] }))
        .unwrap()
        .into_json()
        .unwrap();
    let href = batch["objects"][0]["actions"]["upload"]["href"].as_str().unwrap_or_else(|| panic!("no upload: {batch}")).to_string();
    ureq::put(&href).set("Authorization", &format!("Bearer {owner}")).send_bytes(&body).unwrap();
    // A session row as passkey sign-in writes one; the ceremony itself is the passkey test's.
    let cookie_secret = "a-page-session";
    let now = chrono::Utc::now().timestamp();
    let c = rusqlite::Connection::open(root.join("mf.db")).unwrap();
    c.execute(
        "INSERT INTO sessions (sha256, user, passkey, created, expires) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![hex::encode(sha2::Sha256::digest(cookie_secret.as_bytes())), "alex", "p", now, now + 3600],
    )
    .unwrap();
    drop(c);
    let cookie = format!("mf_session={cookie_secret}");
    let r = ureq::get(&format!("{}/git/sess.git/info/lfs/objects/{oid}", s.url)).set("Cookie", &cookie).call().unwrap();
    let mut got = vec![];
    std::io::Read::read_to_end(&mut r.into_reader(), &mut got).unwrap();
    assert_eq!(got, body, "the page's session read the object");
    // Never git, and never a write.
    assert!(matches!(ureq::get(&format!("{}/git/sess.git/info/refs?service=git-upload-pack", s.url)).set("Cookie", &cookie).call(), Err(ureq::Error::Status(401, _))), "never git");
    assert!(
        matches!(ureq::put(&format!("{}/git/sess.git/info/lfs/objects/{oid}?size={}", s.url, body.len())).set("Cookie", &cookie).send_bytes(&body), Err(ureq::Error::Status(401, _))),
        "a session changes nothing"
    );
}

/// [lfs]: plain git-lfs pushes a tracked file to mf and clones it back with an mf token, mf's
/// store (S3 here) canonical, the local cache in front rebuildable at any time, and a read-only
/// token downloading but never uploading.
#[test]
fn lfs_objects_push_and_clone_through_mf_with_the_store_canonical() {
    // The real client drives it. CI's image has no git-lfs yet (mf-1l2.7 adds it), so there it
    // says so and stops rather than fail for want of the tool.
    if !Command::new("git").args(["lfs", "version"]).output().is_ok_and(|o| o.status.success()) {
        eprintln!("SKIP: git-lfs is not installed here");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "lf"]));
    // mf reads [lfs] on each LFS request, so pointing it at this store now takes effect at once.
    let (s3url, store) = fake_s3();
    let secret = tmp.path().join("lfs.secret");
    std::fs::write(&secret, "the-lfs-secret\n").unwrap();
    let plain = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    let lfs_toml = format!(
        "\n[lfs]\ncache_gb = 1\nmax_object_mb = 8\n[lfs.s3]\nendpoint = \"{s3url}\"\nbucket = \"bkt\"\nregion = \"r1\"\nprefix = \"lf/\"\naccess_key_id = \"key-id\"\nsecret_file = \"{}\"\n",
        secret.display()
    );
    std::fs::write(root.join("mf.toml"), format!("{plain}{lfs_toml}")).unwrap();

    // The push: mf's credential helper answers git and git-lfs both; the token never enters a URL.
    let token_file = tmp.path().join("token");
    std::fs::write(&token_file, format!("{owner}\n")).unwrap();
    let helper = format!("{MF} git-credential --token-file {}", token_file.display());
    let remote = format!("{}/git/lf.git", s.url);
    // git() clears the helper list (`credential.helper=`), which would drop the repo's, so these
    // calls name mf's helper themselves: the push's pre-push hook asks it for the LFS endpoint too.
    let lgit = |dir: &Path, helper: &str, args: &[&str]| -> Output {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", &format!("credential.helper={helper}")])
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap()
    };
    let work = tmp.path().join("work");
    ok(&Command::new("git").args(["-c", &format!("credential.helper={helper}"), "clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    // Its own hooks: CI's image sets core.hooksPath to /dev/null for every repo, where git-lfs
    // can't install its pre-push hook (3.3.0 fails trying), and without that hook a push sends
    // no objects.
    ok(&lgit(&work, &helper, &["config", "--local", "core.hooksPath", ".git/hooks"]));
    ok(&lgit(&work, &helper, &["lfs", "install", "--local"]));
    ok(&lgit(&work, &helper, &["lfs", "track", "big.bin"]));
    let body = b"microforge lfs test\n".repeat(5000);
    std::fs::write(work.join("big.bin"), &body).unwrap();
    ok(&lgit(&work, &helper, &["add", "-A"]));
    ok(&lgit(&work, &helper, &["commit", "-q", "-m", "an lfs file"]));
    ok(&lgit(&work, &helper, &["checkout", "-q", "-b", "agent/mf-1-lfs"]));
    let pushed = lgit(&work, &helper, &["push", "-q", "origin", "agent/mf-1-lfs"]);
    ok(&pushed);
    let said = String::from_utf8_lossy(&pushed.stderr).to_string();
    assert!(!said.contains("does not support locking"), "a push doesn't warn about locking: {said}");

    // git holds the pointer; the bytes are in the store (and in mf's cache), and the oid is mf.db's.
    use sha2::Digest;
    let oid = hex::encode(sha2::Sha256::digest(&body));
    let pointer = ok(&lgit(&work, &helper, &["show", "HEAD:big.bin"]));
    assert!(pointer.contains(&format!("oid sha256:{oid}")) && pointer.contains(&format!("size {}", body.len())), "{pointer}");
    {
        let o = store.lock().unwrap();
        assert!(o.contains_key(&format!("lf/lfs/manifests/{oid}")), "the store has the manifest: {:?}", o.keys().collect::<Vec<_>>());
        assert!(o.contains_key(&format!("lf/lfs/chunks/{}/{}/{oid}", &oid[..2], &oid[2..4])), "and its chunk");
    }
    assert!(root.join("lfs/cache").join(&oid[..2]).join(&oid[2..4]).join(&oid).is_file(), "the upload was cached too");

    // With the cache emptied, a clone still gets the object: it is rebuilt from the store, checked,
    // and kept. The token is read-only, so the batch API must work for it, downloads only.
    std::fs::remove_dir_all(root.join("lfs/cache")).unwrap();
    let ro = ok(&mf(&s, &owner, &["token", "add", "--agent", "follower", "--repos", "lf", "--expires", "2d", "--read-only"])).trim().to_string();
    let ro_file = tmp.path().join("ro.token");
    std::fs::write(&ro_file, format!("{ro}\n")).unwrap();
    let ro_helper = format!("{MF} git-credential --token-file {}", ro_file.display());
    let back = tmp.path().join("back");
    ok(&Command::new("git").args(["-c", &format!("credential.helper={ro_helper}"), "clone", "-q", &remote]).arg(&back).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    ok(&lgit(&back, &ro_helper, &["config", "--local", "core.hooksPath", ".git/hooks"]));
    ok(&lgit(&back, &ro_helper, &["lfs", "install", "--local"]));
    ok(&lgit(&back, &ro_helper, &["checkout", "-q", "agent/mf-1-lfs"]));
    assert_eq!(std::fs::read(back.join("big.bin")).unwrap(), body, "the clone got every byte, through mf, from the store");
    assert!(root.join("lfs/cache").join(&oid[..2]).join(&oid[2..4]).join(&oid).is_file(), "a miss is kept once rebuilt");

    // A read-only token may not upload: not by the batch, and not by the object's own PUT.
    let batch = |tok: &str, repo: &str, body: serde_json::Value| -> (u16, serde_json::Value) {
        let r = ureq::post(&format!("{}/git/{repo}.git/info/lfs/objects/batch", s.url))
            .set("Authorization", &format!("Bearer {tok}"))
            .set("Content-Type", "application/vnd.git-lfs+json")
            .send_json(body);
        match r {
            Ok(r) => (200, r.into_json().unwrap()),
            Err(ureq::Error::Status(code, r)) => (code, r.into_json().unwrap_or(serde_json::Value::Null)),
            Err(e) => panic!("{e}"),
        }
    };
    let up = serde_json::json!({ "operation": "upload", "objects": [{ "oid": oid, "size": body.len() }] });
    assert_eq!(batch(&ro, "lf", up).0, 403, "a read-only token's upload is refused");
    let put = ureq::put(&format!("{}/git/lf.git/info/lfs/objects/{oid}?size={}", s.url, body.len())).set("Authorization", &format!("Bearer {ro}")).send_bytes(&body);
    assert_eq!(match put { Ok(_) => 200, Err(ureq::Error::Status(c, _)) => c, Err(e) => panic!("{e}") }, 403, "and its PUT is");

    // A repo downloads only oids recorded for it, not another repo's, even for an owner.
    ok(&mf(&s, &owner, &["repo", "create", "other"]));
    let down = serde_json::json!({ "operation": "download", "objects": [{ "oid": oid, "size": body.len() }] });
    let (code, v) = batch(&owner, "other", down);
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["objects"][0]["error"]["code"], 404, "{v}");
    let got = ureq::get(&format!("{}/git/other.git/info/lfs/objects/{oid}", s.url)).set("Authorization", &format!("Bearer {owner}")).call();
    assert!(matches!(got, Err(ureq::Error::Status(404, _))), "no GET of another repo's object");

    // And a server with no [lfs] says LFS isn't enabled, rather than failing obscurely.
    std::fs::write(root.join("mf.toml"), &plain).unwrap();
    let (code, v) = batch(&owner, "lf", serde_json::json!({ "operation": "download", "objects": [{ "oid": oid, "size": body.len() }] }));
    assert_eq!(code, 501, "{v}");
    assert!(v["message"].as_str().unwrap_or_default().contains("not enabled"), "{v}");
}

/// mf-1l2.3: a job that says `lfs: true` gets the store's objects in place of its pointer files
/// before it starts, with no git-lfs in its image and none beside mf. The pointer is written by
/// hand and its object goes in through the batch API, so this runs wherever CI runs.
#[test]
fn a_ci_job_with_lfs_true_reads_the_real_file() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "lc"]));
    let (s3url, _store) = fake_s3();
    let secret = tmp.path().join("lfs.secret");
    std::fs::write(&secret, "the-lfs-secret\n").unwrap();
    let plain = std::fs::read_to_string(root.join("mf.toml")).unwrap();
    let lfs_toml = format!(
        "\n[lfs]\ncache_gb = 1\nmax_object_mb = 8\n[lfs.s3]\nendpoint = \"{s3url}\"\nbucket = \"bkt\"\nregion = \"r1\"\nprefix = \"lf/\"\naccess_key_id = \"key-id\"\nsecret_file = \"{}\"\n",
        secret.display()
    );
    std::fs::write(root.join("mf.toml"), format!("{plain}{lfs_toml}")).unwrap();

    use sha2::Digest;
    let body = b"plain git, no git-lfs needed\n".repeat(20);
    let oid = hex::encode(sha2::Sha256::digest(&body));
    // The object goes in through the batch API, as git-lfs would put it there.
    let r = ureq::post(&format!("{}/git/lc.git/info/lfs/objects/batch", s.url))
        .set("Authorization", &format!("Bearer {owner}"))
        .set("Content-Type", "application/vnd.git-lfs+json")
        .send_json(serde_json::json!({ "operation": "upload", "objects": [{ "oid": oid, "size": body.len() }] }));
    let batch: serde_json::Value = match r {
        Ok(r) => r.into_json().unwrap(),
        Err(ureq::Error::Status(code, r)) => panic!("the batch failed {code}: {}", r.into_string().unwrap_or_default()),
        Err(e) => panic!("{e}"),
    };
    let href = batch["objects"][0]["actions"]["upload"]["href"].as_str().unwrap_or_else(|| panic!("an upload action: {batch}")).to_string();
    if let Err(e) = ureq::put(&href).set("Authorization", &format!("Bearer {owner}")).send_bytes(&body) {
        panic!("the object upload failed: {e}");
    }
    // The cache can be wiped at any time: CI must get the bytes from the store, not a local copy.
    std::fs::remove_dir_all(root.join("lfs/cache")).unwrap();

    let work = tmp.path().join("work");
    let remote = format!("{}/git/lc.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-1l2.3-ci"]));
    std::fs::write(work.join("big.bin"), format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n", body.len())).unwrap();
    std::fs::create_dir_all(work.join(".mf/workflows")).unwrap();
    std::fs::write(
        work.join(".mf/workflows/ci.yml"),
        format!("jobs:\n  test:\n    lfs: true\n    steps:\n      - run: |\n          sha256sum big.bin | grep -q '^{oid} '\n          test \"$(wc -c < big.bin)\" = '{}'\n", body.len()),
    )
    .unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "an LFS pointer and the job that needs its object"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-1l2.3-ci"]));
    let ci = json(&mf(&s, &owner, &["-R", "lc", "ci", "wait", "agent/mf-1l2.3-ci", "--timeout", "120", "--json"]));
    assert_eq!(ci["ci"]["status"], "pass", "{ci}");
}

/// mf-msg: a repo's refs go to an external remote via `mf mirror push` (the schedule calls the same
/// push), a failure is recorded and shown by `mf mirror status`, and a token from a credential
/// file never appears in the URL, output, log or status.
#[test]
fn mirror_pushes_refs_and_status_reports_failures_without_leaking_the_token() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let repo = root.join("repos/r.git");
    std::fs::create_dir_all(repo.parent().unwrap()).unwrap();
    let remote = tmp.path().join("remote.git");
    let init = |dir: &Path, extra: &[&str]| {
        let mut args = vec!["init", "-q", "--bare", "-b", "main"];
        args.extend_from_slice(extra);
        args.push(dir.to_str().unwrap());
        ok(&Command::new("git").args(args).output().unwrap());
    };
    let git_tmp = |args: &[&str]| ok(&Command::new("git").current_dir(tmp.path()).args(args).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap());
    init(&repo, &[]);
    init(&remote, &[]);
    git_tmp(&["init", "-q", "-b", "main", "work"]);
    let work = tmp.path().join("work");
    let git_work = |args: &[&str]| ok(&Command::new("git").current_dir(&work).args(args).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap());
    std::fs::write(work.join("a.txt"), "one\n").unwrap();
    git_work(&["add", "."]);
    git_work(&["commit", "-q", "-m", "one"]);
    let sha = git_work(&["rev-parse", "HEAD"]).trim().to_string();
    git_work(&["remote", "add", "origin", repo.to_str().unwrap()]);
    git_work(&["push", "-q", "origin", "main"]);
    git_work(&["tag", "-a", "v1", "-m", "v1"]);
    git_work(&["push", "-q", "origin", "v1"]);
    git_work(&["notes", "--ref", "refs/notes/ci", "add", "-m", "pass", &sha]);
    git_work(&["push", "-q", "origin", "refs/notes/ci"]);
    ok(&Command::new("git").args(["--git-dir"]).arg(&repo).args(["update-ref", "refs/mf/audit", &sha]).output().unwrap());
    ok(&Command::new("git").args(["--git-dir"]).arg(&repo).args(["update-ref", &format!("refs/mf/merged/agent/old/{}", &sha[..12]), &sha]).output().unwrap());
    ok(&Command::new("git").args(["--git-dir"]).arg(&repo).args(["update-ref", &format!("refs/mf/archived/agent/old/{}", &sha[..12]), &sha]).output().unwrap());

    let token = tmp.path().join("token");
    std::fs::write(&token, "very-secret-token\n").unwrap();
    let leaked = |text: &str| assert!(!text.contains("very-secret-token"), "token leaked: {text}");
    // The mirror URL is https (so credential_file is allowed); git's insteadOf sends the actual
    // push to the local bare remotes, so the test needs no network.
    let mirror_url = "https://example.invalid/mirror.git";
    let missing_url = "https://example.invalid/missing.git";
    ok(&Command::new("git").args(["--git-dir"]).arg(&repo).args(["config", &format!("url.{}.insteadOf", remote.to_str().unwrap()), mirror_url]).output().unwrap());
    ok(&Command::new("git").args(["--git-dir"]).arg(&repo).args(["config", &format!("url.{}.insteadOf", tmp.path().join("missing.git").to_str().unwrap()), missing_url]).output().unwrap());
    // A token file is refused unless the push goes over https: it must never travel in the clear.
    std::fs::write(
        root.join("mf.toml"),
        format!("[[mirror]]\nrepo = \"r\"\nurl = \"http://example.invalid/r.git\"\nrefs = [\"main\"]\ncredential_file = {:?}\n", token.to_str().unwrap()),
    )
    .unwrap();
    let o = Command::new(MF).args(["mirror", "push", "--root"]).arg(&root).output().unwrap();
    let err = refused(&o, "a credential_file with http:// is refused");
    assert!(err.contains("https://") && err.contains("credential_file"), "{err}");
    leaked(&err);
    std::fs::write(
        root.join("mf.toml"),
        format!(
            "[serve]\nlisten = \"127.0.0.1:0\"\n[[mirror]]\nrepo = \"r\"\nurl = {:?}\nrefs = [\"main\", \"tags\", \"ci\", \"audit\", \"refs/mf/*\"]\nevery_minutes = 15\ncredential_file = {:?}\n",
            mirror_url,
            token.to_str().unwrap()
        ),
    )
    .unwrap();
    let o = Command::new(MF).args(["mirror", "push", "--root"]).arg(&root).output().unwrap();
    let said = ok(&o);
    assert!(said.contains("pushed 5 ref(s)"), "{said}");
    let names: Vec<String> = ok(&Command::new("git").args(["--git-dir"]).arg(&remote).args(["for-each-ref", "--format=%(refname)"]).output().unwrap()).lines().map(str::to_string).collect();
    for want in ["refs/heads/main", "refs/tags/v1", "refs/notes/ci", "refs/mf/audit", &format!("refs/mf/merged/agent/old/{}", &sha[..12])] {
        assert!(names.iter().any(|n| n == want), "{want} on remote: {names:?}");
    }
    assert!(!names.iter().any(|n| n.starts_with("refs/mf/archived/")), "archived refs never go to the mirror: {names:?}");
    leaked(&said);
    let o = Command::new(MF).args(["mirror", "status", "--root"]).arg(&root).arg("--json").output().unwrap();
    let st = ok(&o);
    leaked(&st);
    let v: serde_json::Value = serde_json::from_str(&st).unwrap();
    assert_eq!(v[0]["failures"], 0, "{v}");
    assert!(v[0]["last_error"].is_null() && v[0]["last_success"].is_string(), "{v}");

    // `mf mirror push` doesn't race the server's pushes: while the mirror lock is held it says
    // so and exits nonzero.
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(root.join("mirror.lock")).unwrap();
    lock.lock().unwrap();
    let o = Command::new(MF).args(["mirror", "push", "--root"]).arg(&root).output().unwrap();
    let err = refused(&o, "a held mirror lock refuses a CLI push");
    assert!(err.contains("a mirror push is already running"), "{err}");
    leaked(&err);
    lock.unlock().unwrap();
    drop(lock);

    // A failed push exits nonzero and is in `mf mirror status`, still without the token.
    std::fs::write(
        root.join("mf.toml"),
        format!("[[mirror]]\nrepo = \"r\"\nurl = {:?}\nrefs = [\"main\"]\nevery_minutes = 15\ncredential_file = {:?}\n", missing_url, token.to_str().unwrap()),
    )
    .unwrap();
    let o = Command::new(MF).args(["mirror", "push", "--root"]).arg(&root).output().unwrap();
    assert!(!o.status.success(), "a failed push exits nonzero");
    let err = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    leaked(&err);
    let o = Command::new(MF).args(["mirror", "status", "--root"]).arg(&root).arg("--json").output().unwrap();
    let st = ok(&o);
    leaked(&st);
    let v: serde_json::Value = serde_json::from_str(&st).unwrap();
    assert_eq!(v[0]["failures"], 1, "{v}");
    assert!(v[0]["last_error"].as_str().is_some_and(|e| e.contains("git push")), "{v}");
}

#[test]
fn an_oidc_id_token_from_a_trusted_issuer_works_for_git_and_the_api_with_its_rules_rights() {
    // mf-9o4: wicket's run ID tokens as bearers, mapped to rights by claim rules.
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let b64 = |v: &[u8]| B64.encode(v);
    let rng = ring::rand::SystemRandom::new();
    let kp = |kid_pk: &ring::pkcs8::Document| Ed25519KeyPair::from_pkcs8(kid_pk.as_ref()).unwrap();
    let key = kp(&Ed25519KeyPair::generate_pkcs8(&rng).unwrap());
    // The issuer: discovery and a JWKS, both served from here.
    let jwks = std::sync::Arc::new(std::sync::Mutex::new(serde_json::json!([{ "kty": "OKP", "crv": "Ed25519", "kid": "k1", "use": "sig", "x": b64(key.public_key().as_ref()) }])));
    let idp = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let issuer = format!("http://127.0.0.1:{}", idp.server_addr().to_ip().unwrap().port());
    let (j, base) = (jwks.clone(), issuer.clone());
    std::thread::spawn(move || {
        for req in idp.incoming_requests() {
            let body = if req.url().ends_with("openid-configuration") { serde_json::json!({ "issuer": base, "jwks_uri": format!("{base}/jwks") }) } else { serde_json::json!({ "keys": *j.lock().unwrap() }) };
            let _ = req.respond(tiny_http::Response::from_string(body.to_string()));
        }
    });
    let sign = |key: &Ed25519KeyPair, kid: &str, claims: serde_json::Value| {
        let msg = format!("{}.{}", b64(serde_json::json!({ "alg": "EdDSA", "kid": kid }).to_string().as_bytes()), b64(claims.to_string().as_bytes()));
        format!("{msg}.{}", b64(key.sign(msg.as_bytes()).as_ref()))
    };
    let now = chrono::Utc::now().timestamp();
    let claims = |zone: &str, aud: &str, exp: i64| serde_json::json!({ "iss": issuer, "aud": aud, "sub": format!("spiffe://t/z/{zone}/a/dev1"), "agent": "dev1", "zone": zone, "iat": now - 5, "exp": exp });

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    let p = root.join("mf.toml");
    let mut conf = std::fs::read_to_string(&p).unwrap();
    conf.push_str(&format!(
        "\n[[auth.oidc]]\nissuer = \"{issuer}\"\naudience = \"mf\"\njwks_min_refresh_s = 0\n\
         [[auth.oidc.rules]]\nmatch = {{ zone = \"wicket-dev\" }}\nuser = \"alex\"\nrepos = [\"sc\"]\npush = [\"agent/*\"]\nno_merge = true\n"
    ));
    std::fs::write(&p, conf).unwrap();
    // mf.toml is read on each request for [auth]: no restart.
    ok(&mf(&s, &owner, &["repo", "create", "sc"]));
    ok(&mf(&s, &owner, &["repo", "create", "other"]));

    let good = sign(&key, "k1", claims("wicket-dev", "mf", now + 600));
    let who = ok(&mf(&s, &good, &["whoami"]));
    assert!(who.contains("dev1"), "{who}");
    // Git with the JWT as the Basic password, within the rule's scope.
    let work = tmp.path().join("work");
    let remote = |t: &str, r: &str| format!("{}/git/{r}.git", s.url.replace("http://", &format!("http://x:{t}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote(&good, "sc")]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-9o4-oidc"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "x"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-9o4-oidc"]));
    let other = git(&work, &["push", "origin", "agent/mf-9o4-oidc:feature/x"]);
    assert!(!other.status.success() && String::from_utf8_lossy(&other.stderr).contains("pushes only agent/*"), "{}", String::from_utf8_lossy(&other.stderr));
    assert!(!git(&work, &["push", &remote(&good, "other"), "agent/mf-9o4-oidc"]).status.success(), "the rule's repos only");
    refused_says(&mf(&s, &good, &["-R", "sc", "merge", "agent/mf-9o4-oidc"]), "--no-merge");
    // Audited as the agent; its sub is a wicket identity with no `identity add`.
    ok(&mf(&s, &good, &["-R", "sc", "review", "request", "agent/mf-9o4-oidc"]));
    let ids = ok(&mf(&s, &owner, &["identity", "list", "--json"]));
    assert!(ids.contains("spiffe://t/z/wicket-dev/a/dev1") && ids.contains("\"wicket\""), "{ids}");
    let audit = ok(&mf(&s, &owner, &["-R", "sc", "audit", "show"]));
    assert!(audit.contains("dev1"), "{audit}");
    // Refusals say which.
    refused_says(&mf(&s, &sign(&key, "k1", claims("elsewhere", "mf", now + 600)), &["whoami"]), "no rule");
    refused_says(&mf(&s, &sign(&key, "k1", claims("wicket-dev", "other", now + 600)), &["whoami"]), "audience");
    refused_says(&mf(&s, &sign(&key, "k1", claims("wicket-dev", "mf", now - 3600)), &["whoami"]), "expired");
    let stranger = kp(&Ed25519KeyPair::generate_pkcs8(&rng).unwrap());
    refused_says(&mf(&s, &sign(&stranger, "k1", claims("wicket-dev", "mf", now + 600)), &["whoami"]), "signature");
    let mut bad_iss = claims("wicket-dev", "mf", now + 600);
    bad_iss["iss"] = "https://elsewhere.example".into();
    refused_says(&mf(&s, &sign(&key, "k1", bad_iss), &["whoami"]), "not trusted");
    // A rotated key: a new kid is picked up from the JWKS.
    let rotated = kp(&Ed25519KeyPair::generate_pkcs8(&rng).unwrap());
    *jwks.lock().unwrap() = serde_json::json!([{ "kty": "OKP", "crv": "Ed25519", "kid": "k2", "use": "sig", "x": b64(rotated.public_key().as_ref()) }]);
    ok(&mf(&s, &sign(&rotated, "k2", claims("wicket-dev", "mf", now + 600)), &["whoami"]));
    refused_says(&mf(&s, &good, &["whoami"]), "no key k1");
    // mf tokens keep working beside it.
    ok(&mf(&s, &owner, &["whoami"]));
}

#[test]
fn a_read_scope_fetches_another_repo_but_never_writes_to_it() {
    // mf-hz1.1: --read-repos beside --repos.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    ok(&mf(&s, &owner, &["repo", "create", "mine"]));
    ok(&mf(&s, &owner, &["repo", "create", "theirs"]));
    ok(&mf(&s, &owner, &["repo", "create", "secret"]));
    let dev = ok(&mf(&s, &owner, &["token", "add", "--agent", "dev1", "--repos", "mine", "--read-repos", "theirs", "--push", "agent/*", "--expires", "1d"])).trim().to_string();
    let list = ok(&mf(&s, &owner, &["token", "list"]));
    assert!(list.contains("reads also theirs"), "{list}");
    let seed = tmp.path().join("seed");
    let remote = |t: &str, r: &str| format!("{}/git/{r}.git", s.url.replace("http://", &format!("http://x:{t}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote(&owner, "theirs")]).arg(&seed).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&seed, "true");
    ok(&git(&seed, &["checkout", "-q", "-b", "agent/mf-1-x"]));
    ok(&git(&seed, &["add", "-A"]));
    ok(&git(&seed, &["commit", "-q", "-m", "x"]));
    ok(&git(&seed, &["push", "-q", "origin", "agent/mf-1-x"]));
    // Reads: a fetch, the read API.
    let work = tmp.path().join("work");
    ok(&Command::new("git").args(["clone", "-q", &remote(&dev, "theirs")]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    ok(&mf(&s, &dev, &["-R", "theirs", "status", "agent/mf-1-x"]));
    let repos = ok(&mf(&s, &dev, &["repo", "list"]));
    assert!(repos.contains("theirs") && repos.contains("mine") && !repos.contains("secret"), "{repos}");
    // Writes are refused there: a push, a review request, a CI run.
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-2-y"]));
    ok(&git(&work, &["commit", "-q", "--allow-empty", "-m", "y"]));
    assert!(!git(&work, &["push", "origin", "agent/mf-2-y"]).status.success(), "no push to a read-only repo");
    assert!(!mf(&s, &dev, &["-R", "theirs", "review", "request", "agent/mf-1-x"]).status.success());
    assert!(!mf(&s, &dev, &["-R", "theirs", "ci", "run", "agent/mf-1-x"]).status.success());
    // A repo in neither scope is out of reach, and it writes to its own as before.
    assert!(!Command::new("git").args(["clone", "-q", &remote(&dev, "secret")]).arg(tmp.path().join("no")).env("GIT_TERMINAL_PROMPT", "0").output().unwrap().status.success());
    // Minting no wider: it can't hand out a read of `secret` or of everything.
    assert!(!mf(&s, &dev, &["token", "add", "--agent", "sub", "--read-repos", "secret", "--expires", "1h"]).status.success());
    assert!(!mf(&s, &dev, &["token", "add", "--agent", "sub", "--read-repos", "*", "--expires", "1h"]).status.success());
    ok(&mf(&s, &dev, &["token", "add", "--agent", "sub", "--read-repos", "theirs", "--expires", "1h"]));
}

#[test]
fn a_wicket_caller_header_is_recorded_on_a_review_request_when_valid_and_ignored_when_forged() {
    // mf-dlf.7: attribution from wicket's egress, never authorization. A request with a good
    // Wicket-Caller records its agent and session as the branch's requester; a forged, misdirected
    // or absent one changes nothing, and the request goes through on its mf token as before.
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let b64 = |v: &[u8]| B64.encode(v);
    let key = || Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap().as_ref()).unwrap();
    let jws = |k: &Ed25519KeyPair, h: serde_json::Value, p: serde_json::Value| {
        let msg = format!("{}.{}", b64(h.to_string().as_bytes()), b64(p.to_string().as_bytes()));
        format!("{msg}.{}", b64(k.sign(msg.as_bytes()).as_ref()))
    };
    let (issuer, agent) = (key(), key());
    let now = chrono::Utc::now().timestamp();
    let sub = "spiffe://t/t/default/z/wicket-dev/a/dev1";
    let wid = jws(&issuer, serde_json::json!({ "alg": "EdDSA", "typ": "wicket-id+jwt", "kid": "k1" }), serde_json::json!({ "sub": sub, "run": "run_7", "iat": now - 5, "exp": now + 3600, "cnf": { "jwk": { "kty": "OKP", "crv": "Ed25519", "x": b64(agent.public_key().as_ref()) } } }));
    // Signed when it is used (mf-oui7): the envelope's iat must be within 60 s of the request, and a
    // header signed at the test's start went stale on a loaded box (this test ran 71 s), so the
    // good request's caller was refused and nothing was recorded. The identity's exp is an hour.
    let header = |k: &Ed25519KeyPair, path: &str, session: &str| {
        jws(k, serde_json::json!({ "alg": "EdDSA", "typ": "wicket-caller+jwt", "wid": wid }), serde_json::json!({ "aud": "forge.test:1", "method": "POST", "path": path, "session": session, "iat": chrono::Utc::now().timestamp(), "jti": "j" }))
    };

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    let p = root.join("mf.toml");
    let mut conf = std::fs::read_to_string(&p).unwrap();
    conf.push_str(&format!("\n[auth.caller]\naud = [\"forge.test:1\"]\n[[auth.caller.jwks]]\nkty = \"OKP\"\ncrv = \"Ed25519\"\nkid = \"k1\"\nx = \"{}\"\n", b64(issuer.public_key().as_ref())));
    std::fs::write(&p, conf).unwrap();
    ok(&mf(&s, &owner, &["repo", "create", "sc"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/sc.git", s.url.replace("http://", &format!("http://x:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    ok(&git(&work, &["checkout", "-q", "-b", "base"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "base"]));
    // One branch per case: a second request on the same head is no new event.
    for b in ["none", "forged", "misdirected", "good"] {
        ok(&git(&work, &["checkout", "-q", "-B", &format!("agent/mf-dlf7-{b}"), "base"]));
        std::fs::write(work.join(format!("{b}.txt")), b).unwrap();
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", b]));
        ok(&git(&work, &["push", "-q", "origin", &format!("agent/mf-dlf7-{b}")]));
    }

    let path = "/api/repos/sc/request";
    let db = || rusqlite::Connection::open(root.join("mf.db")).unwrap();
    let recorded = || -> Vec<(String, String, Option<String>, String)> {
        let c = db();
        let mut st = c.prepare("SELECT role, principal, session, git_ref FROM branch_callers WHERE repo = 'sc' ORDER BY git_ref").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().map(|r| r.unwrap()).collect()
    };
    let request = |b: &str, h: Option<String>| {
        let mut r = ureq::post(&format!("{}{path}", s.url)).set("Authorization", &format!("Bearer {owner}"));
        if let Some(h) = h {
            r = r.set("Wicket-Caller", &h);
        }
        r.send_json(serde_json::json!({ "ref": format!("agent/mf-dlf7-{b}") })).map_or_else(|e| format!("{e}"), |r| r.status().to_string())
    };
    // None, forged (another agent key), and signed for another path: ignored, and the request is fine.
    assert_eq!(request("none", None), "200");
    assert_eq!(request("forged", Some(header(&key(), path, "s1"))), "200", "a header signed by a key the identity doesn't name is ignored, not refused");
    assert_eq!(request("misdirected", Some(header(&agent, "/api/repos/sc/approve", "s1"))), "200");
    assert_eq!(recorded(), vec![], "nothing recorded from absent, forged or misdirected headers");
    // A good one.
    assert_eq!(request("good", Some(header(&agent, path, "review-1"))), "200");
    assert_eq!(recorded(), vec![("requester".to_string(), sub.to_string(), Some("review-1".to_string()), "refs/heads/agent/mf-dlf7-good".to_string())]);
}

#[test]
fn a_waiter_costs_no_git_process_while_nothing_changes() {
    // mf-i3lj: a waiting `mf ci wait` had the server work out the branch's whole status (about a
    // dozen git processes) every 100 ms, and `mf wait` every 2 s: mf ran at its CPU limit, 87% of
    // it git. A waiter now sleeps until its repo changes. Every git process mf serve starts is
    // counted here (a `git` first on its PATH that logs, then runs git).
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let shim = tmp.path().join("shim");
    std::fs::create_dir_all(&shim).unwrap();
    let log = tmp.path().join("git.log");
    let real = String::from_utf8(Command::new("sh").args(["-c", "command -v git"]).output().unwrap().stdout).unwrap().trim().to_string();
    let git_shim = shim.join("git");
    std::fs::write(&git_shim, format!("#!/bin/sh\necho \"$*\" >> '{}'\nexec '{real}' \"$@\"\n", log.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&git_shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", shim.display(), std::env::var("PATH").unwrap_or_default());
    let s = start_serving_how(&root, "sandbox = \"none\"\ntimeout_s = 600\n", "", false, "127.0.0.1:0", &|c| {
        c.env("PATH", &path);
    });
    let started = || std::fs::read_to_string(&log).unwrap_or_default().lines().map(str::to_string).collect::<Vec<_>>();
    let spawned = || started().len();
    ok(&mf(&s, &owner, &["repo", "create", "q"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/q.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    let go = tmp.path().join("go");
    write_ci(&work, &format!("while [ ! -f {} ]; do sleep 0.1; done", go.display()));
    let b = "agent/mf-i3lj-quiet";
    ok(&git(&work, &["checkout", "-q", "-b", b]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "q"]));
    ok(&git(&work, &["push", "-q", "origin", b]));
    // Its CI runs (held at the go-file), and the server settles: nothing starts git for 2 s.
    let deadline = Instant::now() + Duration::from_secs(120);
    while json(&mf(&s, &agent, &["-R", "q", "ci", "status", b, "--json"]))["ci"]["status"] != "running" {
        assert!(Instant::now() < deadline, "CI never started");
        std::thread::sleep(Duration::from_millis(200));
    }
    let quiet = |secs: u64| {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let n = spawned();
            std::thread::sleep(Duration::from_secs(secs));
            if spawned() == n {
                return;
            }
            assert!(Instant::now() < deadline, "mf serve never stopped starting git");
        }
    };
    quiet(2);
    let window = Duration::from_secs(4);
    let n = spawned();
    std::thread::sleep(window);
    let idle = spawned() - n;

    // Two waiters: `mf ci wait` (the server's ci?wait= long poll) and `mf wait` (`changes`).
    let waiter = |args: &[&str]| Command::new(MF).args(["-R", "q"]).args(args).env("MF_URL", &s.url).env("MF_TOKEN", &agent).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let ci_wait = waiter(&["ci", "wait", b, "--timeout", "120"]);
    let mut wait = waiter(&["wait", b, "--timeout", "120", "--json"]);
    // Their first looks start git (one status each); then nothing does until something changes.
    // Measured from when the server is quiet again, not a fixed pause after mf wait's first look:
    // CI run 8583 counted mf ci wait's own first look (2 git processes), late on a loaded box. A
    // waiter that looked again on a timer, as before, never lets it be quiet (158 in 4 s).
    {
        let mut line = String::new();
        BufReader::new(wait.stderr.as_mut().unwrap()).read_line(&mut line).unwrap();
        assert!(line.contains("waiting from here on"), "{line}");
    }
    quiet(2);
    let n = spawned();
    std::thread::sleep(window);
    let all = started()[n..].to_vec();
    // The CI scheduler's sweep, every 10 s with or without waiters (CI run 8583, and 11 of 24 runs
    // at 8 at once, caught it in the waiting window but not the idle one): fire_schedules resolves
    // main, cancel_unneeded the running branch's head. Those two reads aren't the waiters'. A
    // waiter's look reads the CI note too (and a status more), so it is still counted.
    let sweep = |l: &str| l.ends_with(" rev-parse --verify --quiet refs/heads/main^{commit}") || l.ends_with(&format!(" rev-parse --verify --quiet refs/heads/{b}^{{commit}}"));
    let waiting: Vec<&String> = all.iter().filter(|l| !sweep(l)).collect();
    eprintln!("git processes in {window:?}: {idle} idle; with two waiters {}, {} of them the scheduler's sweep", all.len(), all.len() - waiting.len());
    assert!(waiting.is_empty(), "the waiters started git while nothing changed: {} in {window:?}: {waiting:#?}", waiting.len());

    // A change still wakes them at once: CI passes, and both answer.
    let t = Instant::now();
    std::fs::write(&go, "").unwrap();
    let out = ci_wait.wait_with_output().unwrap();
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let out = wait.wait_with_output().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    assert_eq!(v["event"], "ci", "{v}");
    assert!(t.elapsed() < Duration::from_secs(60), "{:?}", t.elapsed());
}

#[test]
fn a_status_and_a_review_read_start_at_most_two_git_processes() {
    // mf-mobl: mf ran at its CPU limit, mostly git children: one `mf status` started 6 git
    // processes, a review read 9. Reads now go through open `git cat-file --batch-command`
    // readers and ref listings kept while no ref moves. Every git process mf serve starts is
    // logged here, with its arguments (a `git` first on its PATH that logs, then runs git).
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let agent = token(&root, "alex", "agent");
    let shim = tmp.path().join("shim");
    std::fs::create_dir_all(&shim).unwrap();
    let log = tmp.path().join("git.log");
    let real = String::from_utf8(Command::new("sh").args(["-c", "command -v git"]).output().unwrap().stdout).unwrap().trim().to_string();
    let git_shim = shim.join("git");
    std::fs::write(&git_shim, format!("#!/bin/sh\necho \"$*\" >> '{}'\nexec '{real}' \"$@\"\n", log.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&git_shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", shim.display(), std::env::var("PATH").unwrap_or_default());
    let s = start_serving_how(&root, "sandbox = \"none\"\ntimeout_s = 600\n", "", false, "127.0.0.1:0", &|c| {
        c.env("PATH", &path);
    });
    let lines = || std::fs::read_to_string(&log).unwrap_or_default().lines().map(str::to_string).collect::<Vec<_>>();
    ok(&mf(&s, &owner, &["repo", "create", "gr"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/gr.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "echo ok");
    let b = "agent/mf-mobl-count";
    ok(&git(&work, &["checkout", "-q", "-b", b]));
    std::fs::write(work.join("lib.txt"), "v1\n").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "v1"]));
    ok(&git(&work, &["push", "-q", "origin", b]));
    ok(&mf(&s, &agent, &["-R", "gr", "ci", "wait", b, "--timeout", "120"]));
    ok(&mf(&s, &owner, &["-R", "gr", "review", "changes", b, "-m", "1. lib.txt:1 — say v2"]));
    // The server settles (its CI and warmers done: nothing starts git for 2 s), and the refs'
    // stamp is older than a second, so a listing is kept.
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let n = lines().len();
        std::thread::sleep(Duration::from_secs(2));
        if lines().len() == n {
            break;
        }
        assert!(Instant::now() < deadline, "mf serve never stopped starting git");
    }
    // A first read of each opens the repo's readers and lists its refs once; the next starts at most 2.
    let st = json(&mf(&s, &agent, &["-R", "gr", "status", b, "--json"]));
    let shown = json(&mf(&s, &agent, &["-R", "gr", "review", "show", b, "--json"]));
    // The git processes mf serve started during one call, fewest of up to 3 tries: mf serve's own
    // background work (the queue board's 30 s rebuild, the CI scheduler's 10 s sweep) may land in
    // one call's window on a loaded box (a status counted 3 so: a diff and a merge-base of the
    // board's, while alone it starts none), but not in every one; a read that starts git itself
    // does each time. Every answer must be the first one.
    let count = |what: &str, args: &[&str], want: &serde_json::Value| {
        let mut fewest: Option<Vec<String>> = None;
        for _ in 0..3 {
            let n = lines().len();
            let out = json(&mf(&s, &agent, args));
            assert_eq!(&out, want, "{what}: the same answer");
            let started = lines()[n..].to_vec();
            if fewest.as_ref().is_none_or(|f| started.len() < f.len()) {
                fewest = Some(started);
            }
            if fewest.as_ref().is_some_and(|f| f.len() <= 2) {
                break;
            }
        }
        let started = fewest.unwrap();
        assert!(started.len() <= 2, "{what} started {} git processes (the fewest of 3 tries): {started:#?}", started.len());
    };
    count("mf status", &["-R", "gr", "status", b, "--json"], &st);
    count("a review read", &["-R", "gr", "review", "show", b, "--json"], &shown);
    assert_eq!(shown["review"]["comments"], "1. lib.txt:1 — say v2", "{shown}");
}

/// Sign release claims the way `release::sign` does, for tests that need a valid signature
/// under a key generated here (and, for a claim test, claims with other values).
fn release_sign(key: &ring::signature::Ed25519KeyPair, artifact: &str, bytes: &[u8], claims: serde_json::Value) -> String {
    use base64::Engine;
    use ring::signature::KeyPair;
    let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(bytes));
    let mut claims = claims;
    claims["v"] = serde_json::json!(1);
    claims["artifact"] = serde_json::json!(artifact);
    claims["sha256"] = serde_json::json!(sha);
    let payload = serde_json::to_string(&claims).unwrap();
    let mut msg = b"wicket-ci-release-v1\0".to_vec();
    msg.extend_from_slice(payload.as_bytes());
    let sig = key.sign(&msg);
    let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    serde_json::json!({
        "alg": "ed25519",
        "key": b64(key.public_key().as_ref()),
        "sha256": sha,
        "sig": b64(sig.as_ref()),
        "payload": b64(payload.as_bytes()),
    })
    .to_string()
}

#[test]
fn release_verify_checks_given_claims_and_lists_omitted_ones_on_stderr() {
    use base64::Engine;
    use ring::signature::KeyPair;
    let tmp = tempfile::tempdir().unwrap();
    let key_file = tmp.path().join("release.pem");
    ok(&Command::new(MF).args(["release", "keygen", "--out"]).arg(&key_file).output().unwrap());
    let pem = std::fs::read_to_string(&key_file).unwrap();
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let der = base64::engine::general_purpose::STANDARD.decode(body.trim()).unwrap();
    let key = ring::signature::Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der).unwrap();
    let mut der = vec![0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
    der.extend_from_slice(key.public_key().as_ref());
    let public_pem = format!(
        "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
        base64::engine::general_purpose::STANDARD.encode(&der)
    );
    let pk = tmp.path().join("release-signing.pub");
    std::fs::write(&pk, &public_pem).unwrap();
    let artifact = tmp.path().join("mf");
    let bytes = b"#!/bin/sh\necho mf\n";
    std::fs::write(&artifact, bytes).unwrap();
    let commit = "c".repeat(40);
    let claims = |repo: &str, git_ref: &str, environment: &str, commit: &str| {
        serde_json::json!({
            "repo": repo,
            "ref": git_ref,
            "environment": environment,
            "commit": commit,
            "workflow": ".mf/workflows/build.yml",
            "run_id": 7,
            "run_attempt": 1,
            "signed_at": 1_800_000_000u64,
        })
    };
    let write_sig = |name: &str, claims: serde_json::Value| -> std::path::PathBuf {
        let p = tmp.path().join(name);
        std::fs::write(&p, release_sign(&key, "mf", bytes, claims)).unwrap();
        p
    };
    let verify = |sig: &Path, extra: &[&str]| -> Output {
        Command::new(MF)
            .args(["release", "verify"])
            .arg(&artifact)
            .arg(sig)
            .args(["--pubkey"])
            .arg(&pk)
            .args(extra)
            .env_remove("MF_REPO")
            .output()
            .unwrap()
    };
    let all = ["--claim-repo", "microforge", "--ref", "refs/heads/main", "--environment", "mf-ci", "--commit", commit.as_str()];
    // A build signed with the same key whose claims name another repo, ref, environment or commit
    // is refused, and the refusal names the claim and both values.
    let wrong_cases = [
        ("repo", "wicket".to_string(), "microforge".to_string(), claims("wicket", "refs/heads/main", "mf-ci", &commit)),
        ("ref", "refs/heads/other".to_string(), "refs/heads/main".to_string(), claims("microforge", "refs/heads/other", "mf-ci", &commit)),
        ("environment", "other-ci".to_string(), "mf-ci".to_string(), claims("microforge", "refs/heads/main", "other-ci", &commit)),
        ("commit", "d".repeat(40), commit.clone(), claims("microforge", "refs/heads/main", "mf-ci", &"d".repeat(40))),
    ];
    for (which, wrong, right, sig_claims) in wrong_cases {
        let p = write_sig(&format!("wrong-{which}.sig"), sig_claims);
        let e = refused(&verify(&p, &all), &format!("wrong {which} claim"));
        for needle in [which, wrong.as_str(), right.as_str()] {
            assert!(e.contains(needle), "wrong {which}: expected {needle:?} in: {e}");
        }
    }
    // A missing claim is refused too, never skipped.
    let mut missing = claims("microforge", "refs/heads/main", "mf-ci", &commit);
    missing.as_object_mut().unwrap().remove("environment");
    let e = refused(&verify(&write_sig("missing-environment.sig", missing), &all), "a missing claim");
    assert!(e.contains("environment") && e.contains("missing") && e.contains("mf-ci"), "{e}");
    // The right claims pass with all four given, and the output names the ref.
    let good = write_sig("good.sig", claims("microforge", "refs/heads/main", "mf-ci", &commit));
    let said = verify(&good, &all);
    let out = ok(&said);
    assert!(out.contains("refs/heads/main"), "{out}");
    assert!(String::from_utf8_lossy(&said.stderr).trim().is_empty(), "nothing unchecked: {}", String::from_utf8_lossy(&said.stderr));
    // Omitted claims pass but each is named on stderr as not checked; normal output names the ref.
    let none = verify(&good, &[]);
    let out = ok(&none);
    assert!(out.contains("refs/heads/main"), "{out}");
    let err = String::from_utf8_lossy(&none.stderr).to_string();
    for line in [
        "repo: microforge (not checked)".to_string(),
        "ref: refs/heads/main (not checked)".to_string(),
        "environment: mf-ci (not checked)".to_string(),
        format!("commit: {commit} (not checked)"),
    ] {
        assert!(err.lines().any(|l| l == line), "expected {line:?} in stderr: {err}");
    }
    let partial = verify(&good, &["--ref", "refs/heads/main"]);
    let _ = ok(&partial);
    let err = String::from_utf8_lossy(&partial.stderr).to_string();
    assert!(!err.lines().any(|l| l.starts_with("ref:")), "ref was checked: {err}");
    assert!(err.lines().any(|l| l == "repo: microforge (not checked)"), "{err}");
    assert!(err.lines().any(|l| l == "environment: mf-ci (not checked)"), "{err}");
    assert!(err.lines().any(|l| l == format!("commit: {commit} (not checked)")), "{err}");
    // --json keeps printing the claims on stdout, and still lists omitted claims on stderr.
    let js = verify(&good, &["--json"]);
    let out = ok(&js);
    let printed: serde_json::Value = serde_json::from_str(&out).unwrap_or_else(|_| panic!("not JSON: {out}"));
    assert_eq!((printed["repo"].as_str(), printed["ref"].as_str(), printed["environment"].as_str(), printed["commit"].as_str()), (Some("microforge"), Some("refs/heads/main"), Some("mf-ci"), Some(commit.as_str())), "{printed}");
    let err = String::from_utf8_lossy(&js.stderr).to_string();
    assert!(err.contains("repo: microforge (not checked)"), "{err}");
    // The global -R/--repo given on this command line is refused, while MF_REPO from the
    // environment is ignored here as before: the repo claim is still listed as not checked.
    let e = refused(&verify(&good, &["-R", "microforge"]), "-R on release verify");
    assert!(e.contains("-R/--repo") && e.contains("--claim-repo"), "{e}");
    let env_repo = Command::new(MF)
        .args(["release", "verify"])
        .arg(&artifact)
        .arg(&good)
        .args(["--pubkey"])
        .arg(&pk)
        .env("MF_REPO", "wicket")
        .output()
        .unwrap();
    let out = ok(&env_repo);
    assert!(out.contains("refs/heads/main"), "{out}");
    let err = String::from_utf8_lossy(&env_repo.stderr).to_string();
    assert!(err.lines().any(|l| l == "repo: microforge (not checked)"), "{err}");
}

/// The approval page as a browser gets it from a running mf server at phone width (mf-up6x): the
/// server's real CSP header is in force, the 200-line protected diff has its own colours, is not
/// cut to an inner scroll box, and its last line sits above the button; a real press shows
/// "Waiting for your passkey…", succeeds with an enrolled virtual passkey, or cancels with focus
/// back on the button; an unknown id and an unreachable mf hide the action and button and say
/// different plain sentences. Runs where Chromium and Node are present; elsewhere it says so and
/// passes. The plain test in src/web.rs checks every served page has no inline style in CI, where
/// Chromium is not installed.
#[test]
fn at_phone_width_the_approval_page_from_a_running_server_has_colours_and_no_sideways_scroll() {
    let chrome = std::env::var("CHROME_PATH").ok().filter(|p| Path::new(p).exists()).or_else(|| {
        ["chromium", "chromium-browser", "google-chrome"]
            .iter()
            .find(|b| Command::new(b).arg("--version").output().is_ok_and(|o| o.status.success()))
            .map(|b| b.to_string())
    });
    let Some(chrome) = chrome else {
        eprintln!("SKIP: no Chromium here (CHROME_PATH): the running-server approval page browser test is skipped");
        return;
    };
    if Command::new("node").arg("--version").output().map(|o| !o.status.success()).unwrap_or(true) {
        eprintln!("SKIP: no node here: the Chromium approval page browser test is skipped");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start_with(&root, "sandbox = \"none\"\n", false);
    let port = s.url.rsplit(':').next().unwrap();
    let origin = format!("http://localhost:{port}");
    let conf = root.join("mf.toml");
    std::fs::write(&conf, format!("{}\n[web]\norigin = \"{origin}\"\nrp_id = \"localhost\"\n", std::fs::read_to_string(&conf).unwrap())).unwrap();
    // A passkey row so merge can ask for approval; the probe enrols its own passkey in Chromium.
    {
        let c = rusqlite::Connection::open(root.join("mf.db")).unwrap();
        c.execute(
            "INSERT INTO passkeys (id, user, x, y, sign_count, name, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params!["dGVzdA", "alex", vec![1u8; 32], vec![2u8; 32], 0i64, "test", "2026-12-28T00:00:00Z"],
        )
        .unwrap();
    }
    ok(&mf(&s, &owner, &["repo", "create", "ap"]));
    let work = tmp.path().join("work");
    let remote = format!("{}/git/ap.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    std::fs::create_dir_all(work.join(".mf/workflows")).unwrap();
    std::fs::write(work.join(".mf/policy.toml"), "human_only = [\".mf/workflows/**\"]\n").unwrap();
    std::fs::write(work.join(".mf/workflows/build.yml"), "name: build\njobs:\n  build:\n    steps:\n      - run: echo building\n").unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/seed-policy"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "seed"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/seed-policy"]));
    let ci = json(&mf(&s, &owner, &["-R", "ap", "ci", "wait", "agent/seed-policy", "--timeout", "120", "--json"]));
    assert_eq!(ci["ci"]["status"], "pass", "{ci}");
    let held_id = |o: &Output| -> String {
        let e = refused(o, "passkey approval");
        e.split("/ui/approve/").nth(1).unwrap_or_else(|| panic!("no approval URL in: {e}")).split(|c: char| !c.is_ascii_hexdigit()).next().unwrap().to_string()
    };
    let id = held_id(&mf(&s, &owner, &["-R", "ap", "merge", "agent/seed-policy"]));
    {
        let c = rusqlite::Connection::open(root.join("mf.db")).unwrap();
        c.busy_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(c.execute("UPDATE approvals SET state = 'approved' WHERE id = ?1 AND state = 'waiting'", [&id]).unwrap(), 1);
    }
    ok(&mf(&s, &owner, &["-R", "ap", "merge", "agent/seed-policy"]));
    // A protected change with more than 200 diff lines: the last line is the one to reach.
    ok(&git(&work, &["checkout", "-q", "-b", "agent/protected-change"]));
    let mut long = String::from("name: build\njobs:\n  build:\n    steps:\n      - run: |\n");
    for i in 1..=200 {
        long.push_str(&format!("          echo step {i:03}\n"));
    }
    long.push_str("          echo LAST-PROTECTED-LINE\n");
    std::fs::write(work.join(".mf/workflows/build.yml"), long).unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "change the build step"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/protected-change"]));
    let ci = json(&mf(&s, &owner, &["-R", "ap", "ci", "wait", "agent/protected-change", "--timeout", "120", "--json"]));
    assert_eq!(ci["ci"]["status"], "pass", "{ci}");
    let id = held_id(&mf(&s, &owner, &["-R", "ap", "merge", "agent/protected-change"]));
    // A second pending protected change for the cancel press and the failed-load state.
    ok(&git(&work, &["checkout", "-q", "agent/seed-policy"]));
    ok(&git(&work, &["checkout", "-q", "-b", "agent/protected-cancel"]));
    std::fs::write(work.join(".mf/workflows/build.yml"), "name: build\njobs:\n  build:\n    steps:\n      - run: echo building\n      - run: echo cancelling\n").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "cancel this change"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/protected-cancel"]));
    let ci = json(&mf(&s, &owner, &["-R", "ap", "ci", "wait", "agent/protected-cancel", "--timeout", "120", "--json"]));
    assert_eq!(ci["ci"]["status"], "pass", "{ci}");
    let cancel_id = held_id(&mf(&s, &owner, &["-R", "ap", "merge", "agent/protected-cancel"]));
    let free_text = |action: &str| -> (String, String) {
        let v = json(&mf(&s, &owner, &["passkey", "approve", action, "--json"]));
        (v["id"].as_str().unwrap().to_string(), v["url"].as_str().unwrap().to_string())
    };
    let (ended_id, ended_url) = free_text("deploy the staging build");
    let (lost_id, lost_url) = free_text("deploy the preview build");
    let (held_id, held_url) = free_text("deploy the nightly build");
    assert!(ended_id != lost_id && lost_id != held_id && ended_id != held_id, "each scenario has its own request");
    let enrol = ok(&mf(&s, &owner, &["passkey", "enrol"]));
    let enrol_url = enrol.lines().find(|l| l.trim().starts_with("http")).unwrap_or_else(|| panic!("no enrolment URL in: {enrol}")).trim().to_string();
    assert!(enrol_url.contains("/ui/enrol?code="), "{enrol}");
    let url = format!("{origin}/ui/approve/{id}");
    let cancel_url = format!("{origin}/ui/approve/{cancel_id}");
    let probe = tmp.path().join("probe.js");
    std::fs::write(&probe, include_str!("approval_page_probe.js")).unwrap();
    let profile = tmp.path().join("chrome-profile");
    let out = Command::new("node").arg(&probe).arg(&url).arg(&chrome).arg(&profile).arg(&cancel_url).arg(&enrol_url).arg(&ended_url).arg(&lost_url).arg(&held_url).arg(root.join("mf.db")).output().unwrap();
    assert!(out.status.success(), "browser probe failed\nstdout: {}\nstderr: {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("probe output is not JSON ({e}): {}\nstderr: {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)));
    assert_eq!(v["enrol"]["text"].as_str(), Some("Enrolled laptop for alex."), "{v}");
    for theme in ["light", "dark"] {
        let p = &v[theme];
        assert_eq!(p["hasDiff"].as_bool(), Some(true), "{theme}: {p}");
        assert!(p["scrollWidth"].as_i64().unwrap() <= p["clientWidth"].as_i64().unwrap(), "{theme}: the page scrolls sideways at 375px: {p}");
        assert_eq!(p["addDiffers"].as_bool(), Some(true), "{theme}: the diff's added line is a different colour from its context: {p}");
        assert_eq!(p["delDiffers"].as_bool(), Some(true), "{theme}: the diff's removed line is a different colour from its context: {p}");
        assert_eq!(p["diffMaxHeight"].as_str(), Some("none"), "{theme}: the full diff has no height cap: {p}");
        assert_eq!(p["diffOverflowY"].as_str(), Some("visible"), "{theme}: the full diff has no inner vertical scroll: {p}");
        assert_eq!(p["diffOverflowX"].as_str(), Some("visible"), "{theme}: the full diff has no inner horizontal scroll: {p}");
        assert!(p["diffScrollHeight"].as_i64().unwrap() <= p["diffClientHeight"].as_i64().unwrap(), "{theme}: the full diff is not clipped or scrolled inside itself: {p}");
        assert_eq!(p["diffHasTabIndex"].as_bool(), Some(false), "{theme}: the full diff is not a focus stop: {p}");
        assert!(p["diffLines"].as_i64().unwrap() > 200, "{theme}: the protected diff is long: {p}");
        assert!(p["lastLineText"].as_str().unwrap_or_default().contains("LAST-PROTECTED-LINE"), "{theme}: the last diff line is in the page: {p}");
        assert_eq!(p["lastLineAboveButton"].as_bool(), Some(true), "{theme}: the last diff line sits above the button on the page: {p}");
        assert_eq!(p["outBeforeGo"].as_bool(), Some(true), "{theme}: the answer comes before the button: {p}");
        assert_eq!((p["outRole"].as_str(), p["outLive"].as_str(), p["outAtomic"].as_str()), (Some("status"), Some("polite"), Some("true")), "{theme}: the answer is a polite live region: {p}");
        assert_eq!(p["factsDisplay"].as_str(), Some("grid"), "{theme}: the facts use ma's dl.ma-facts: {p}");
        assert_eq!(p["styleTags"].as_i64(), Some(0), "{theme}: no inline <style> in the served page: {p}");
        assert_eq!(p["styleAttrs"].as_i64(), Some(0), "{theme}: no style attribute in the served page: {p}");
        assert_eq!(p["needsLinkText"].as_str(), Some("What needs you"), "{theme}: the plain way on is at the end of the page: {p}");
        assert_eq!(p["needsLinkHref"].as_str(), Some("/ui/needs"), "{theme}: the way on leads to What needs you: {p}");
        assert_eq!(p["active"].as_str(), Some("BODY"), "{theme}: loading the page focuses nothing: {p}");
    }
    assert_ne!(v["light"]["addColor"], v["dark"]["addColor"], "the added-line colour follows light and dark tokens: {v}");
    assert_ne!(v["light"]["delColor"], v["dark"]["delColor"], "the removed-line colour follows light and dark tokens: {v}");
    let tabs = v["ring"]["tabs"].as_array().unwrap();
    assert_eq!(tabs[0]["tag"].as_str(), Some("A"), "keyboard focus reaches the review link first: {tabs:?}");
    assert_eq!(tabs[0]["text"].as_str(), Some("The whole diff and review"), "the review link is focused: {tabs:?}");
    assert_eq!(tabs[1]["id"].as_str(), Some("go"), "the button is the next focus stop after the link: {tabs:?}");
    for key in ["outlineWidth", "outlineStyle", "outlineColor", "outlineOffset"] {
        assert_eq!(tabs[0][key], tabs[1][key], "the link gets the same focus ring as the button ({key}): {tabs:?}");
    }
    assert_eq!(tabs[0]["outlineWidth"].as_str(), Some("2px"), "{tabs:?}");
    assert_eq!(tabs[0]["outlineStyle"].as_str(), Some("solid"), "{tabs:?}");
    assert_eq!(tabs[0]["outlineOffset"].as_str(), Some("3px"), "{tabs:?}");
    assert_ne!(tabs[0]["outlineColor"].as_str(), Some("rgba(0, 0, 0, 0)"), "{tabs:?}");
    assert_eq!(v["waiting"]["text"].as_str(), Some("Waiting for your passkey…"), "the page says the passkey prompt is awaited: {}", v["waiting"]);
    assert_eq!(v["waiting"]["disabled"].as_bool(), Some(true), "the button is off while waiting: {}", v["waiting"]);
    assert_eq!(v["waiting"]["promptSeen"]["text"].as_str(), Some("Waiting for your passkey…"), "the waiting sentence is up when get() is called: {}", v["waiting"]);
    assert_eq!(v["waiting"]["promptSeen"]["disabled"].as_bool(), Some(true), "the button is disabled when get() is called: {}", v["waiting"]);
    assert_eq!(v["waiting"]["goVisible"].as_bool(), Some(true), "the waiting sentence keeps the button in view: {}", v["waiting"]);
    let answer = &v["answer"];
    assert_eq!(answer["text"].as_str(), Some("Approved."), "{answer}");
    assert_eq!(answer["goDisabled"].as_bool(), Some(true), "the button stays off after success: {answer}");
    assert_eq!(answer["outVisible"].as_bool(), Some(true), "the answer is in view: {answer}");
    assert_eq!(answer["goVisible"].as_bool(), Some(true), "the button is in view: {answer}");
    assert_eq!(answer["aboveButton"].as_bool(), Some(true), "the answer sits above the button: {answer}");
    assert_eq!(answer["active"].as_str(), Some("BODY"), "after success the disabled button has dropped focus to the page: {answer}");
    assert_eq!(answer["promptSeen"]["text"].as_str(), Some("Waiting for your passkey…"), "{answer}");
    let lost = &v["lost"];
    assert_eq!(lost["outText"].as_str(), Some("Approved."), "a lost finish answer says Approved. once: {lost}");
    assert_eq!(lost["reviewChildren"].as_i64(), Some(0), "a lost finish answer empties the review box: {lost}");
    assert_eq!(lost["reviewText"].as_str(), Some(""), "the already-approved callout is not left above Approved.: {lost}");
    assert_eq!(lost["calloutText"], serde_json::Value::Null, "no callout stays in the review box: {lost}");
    assert_eq!(lost["goDisabled"].as_bool(), Some(true), "the button stays off after a lost finish answer: {lost}");
    let held = &v["held"];
    assert_eq!(held["challenges"].as_i64(), Some(1), "holding Enter starts one challenge, not a repetition: {held}");
    assert_eq!(held["activeId"].as_str(), Some("go"), "focus returns to the button after an immediate refusal: {held}");
    assert_eq!(held["goDisabled"].as_bool(), Some(false), "the button is usable again after an immediate refusal: {held}");
    assert_eq!(held["outText"].as_str(), Some("Not approved: the prompt was dismissed"), "other failures keep their plain words: {held}");
    assert_eq!(v["cancelWaiting"]["text"].as_str(), Some("Waiting for your passkey…"), "the second press says it is waiting too: {}", v["cancelWaiting"]);
    assert_eq!(v["cancelWaiting"]["promptSeen"]["text"].as_str(), Some("Waiting for your passkey…"), "{}", v["cancelWaiting"]);
    let cancel = &v["cancel"];
    assert_eq!(cancel["text"].as_str(), Some("Not approved: cancelled, or it took too long. Nothing was signed."), "a refused passkey says exactly this, with no browser words or address: {cancel}");
    assert_eq!(cancel["w3InPage"].as_bool(), Some(false), "no web address of the browser's ever appears: {cancel}");
    assert_eq!(cancel["activeTag"].as_str(), Some("BUTTON"), "after a refusal focus returns to the button: {cancel}");
    assert_eq!(cancel["activeId"].as_str(), Some("go"), "after a refusal focus returns to the button: {cancel}");
    assert_eq!(cancel["goDisabled"].as_bool(), Some(false), "the button is usable again after a refusal: {cancel}");
    assert_eq!(cancel["outVisible"].as_bool(), Some(true), "the refusal answer is in view: {cancel}");
    assert_eq!(cancel["goVisible"].as_bool(), Some(true), "the button is in view after a long refusal: {cancel}");
    assert_eq!(cancel["bothVisible"].as_bool(), Some(true), "the answer and the button are both in view: {cancel}");
    assert_eq!(cancel["aboveButton"].as_bool(), Some(true), "the refusal answer sits above the button: {cancel}");
    assert!(cancel["calloutText"].is_null(), "a refusal is not repeated in a callout: {cancel}");
    assert_eq!(cancel["reviewHasNotApproved"].as_bool(), Some(false), "a refusal is said once, not in the review box: {cancel}");
    assert_eq!(cancel["noJump"].as_bool(), Some(true), "revealing an answer already in view does not move the page: {cancel}");
    assert!(cancel["credentialsRemoved"].as_i64().unwrap() >= 1, "the virtual credential was removed to refuse: {cancel}");
    let ended = &v["ended"];
    assert_eq!(ended["outText"].as_str(), Some(""), "an ended request clears the waiting answer: {ended}");
    assert!(ended["calloutText"].as_str().unwrap_or_default().starts_with("Withdrawn:"), "the ended request's message is in its callout: {ended}");
    assert_eq!(ended["calloutTabIndexAttr"].as_str(), Some("-1"), "the callout can take focus: {ended}");
    assert_eq!(ended["calloutFocused"].as_bool(), Some(true), "focus moves to the callout: {ended}");
    assert_eq!(ended["activeTag"].as_str(), Some("DIV"), "the callout is focused: {ended}");
    assert!(ended["activeClass"].as_str().unwrap_or_default().contains("ma-callout"), "the focused element is the callout: {ended}");
    let unknown = &v["unknown"];
    assert!(unknown["outText"].as_str().unwrap_or_default().starts_with("No approval has this id."), "{unknown}");
    assert!(!unknown["outText"].as_str().unwrap_or_default().contains("no approval no-such-request"), "the raw API error is not shown: {unknown}");
    assert_eq!((unknown["actionHidden"].as_bool(), unknown["goHidden"].as_bool()), (Some(true), Some(true)), "an unknown id hides the action box and button: {unknown}");
    assert_eq!(unknown["goDisabled"].as_bool(), Some(true), "an unknown id leaves no usable button: {unknown}");
    assert_eq!(unknown["reviewChildren"].as_i64(), Some(0), "an unknown id shows no empty review box: {unknown}");
    let failed = &v["failed"];
    assert!(failed["outText"].as_str().unwrap_or_default().starts_with("mf could not be reached"), "{failed}");
    assert_ne!(failed["outText"], unknown["outText"], "unreachable mf and an unknown id say different things: {failed}");
    assert_eq!((failed["actionHidden"].as_bool(), failed["goHidden"].as_bool()), (Some(true), Some(true)), "a failed load hides the action box and button: {failed}");
    assert_eq!(failed["goDisabled"].as_bool(), Some(true), "a failed load leaves no usable button: {failed}");
    let server_error = &v["serverError"];
    let server_text = server_error["outText"].as_str().unwrap_or_default();
    let plain_at = server_text.find("mf could not load this approval.");
    let words_at = server_text.find("the approval belongs to another person");
    assert_eq!(plain_at, Some(0), "a server refusal starts with the plain sentence: {server_error}");
    assert!(words_at.is_some_and(|w| w > plain_at.unwrap()), "the server's own words follow the plain sentence: {server_error}");
    assert_eq!((server_error["actionHidden"].as_bool(), server_error["goHidden"].as_bool()), (Some(true), Some(true)), "a server refusal hides the action box and button: {server_error}");
    assert_eq!(server_error["goDisabled"].as_bool(), Some(true), "a server refusal leaves no usable button: {server_error}");
    for line in v["logs"].as_array().unwrap() {
        let l = line.as_str().unwrap_or_default();
        let lower = l.to_ascii_lowercase();
        // Chromium 156 says "Applying inline style violates the following Content Security Policy directive".
        assert!(!(lower.contains("content security policy") || lower.contains("style-src") || lower.contains("violates the following content security policy directive") || lower.contains("applying inline style") || lower.contains("violates") || lower.contains("refused to apply")), "the browser logged a blocked-by-policy message: {l}");
    }
}

#[test]
fn archive_cli_archives_restores_lists_in_main_and_keeps_the_host_pass() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let owner = token(&root, "alex", "owner");
    let s = start(&root);
    ok(&mf(&s, &owner, &["repo", "create", "r"]));
    let remote = format!("{}/git/r.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    let work = tmp.path().join("work");
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    write_ci(&work, "true");
    std::fs::write(work.join("base.txt"), "base\n").unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "agent/setup"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "base"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/setup"]));
    ok(&mf(&s, &owner, &["-R", "r", "ci", "wait", "agent/setup", "--timeout", "60"]));
    ok(&mf(&s, &owner, &["-R", "r", "merge", "agent/setup"]));
    ok(&git(&work, &["fetch", "-q", "origin"]));
    ok(&git(&work, &["checkout", "-q", "-B", "main", "origin/main"]));
    for b in ["agent/a", "agent/b"] {
        ok(&git(&work, &["checkout", "-q", "-b", b, "main"]));
        std::fs::write(work.join(format!("{}.txt", b.rsplit('/').next().unwrap())), format!("{b}\n")).unwrap();
        ok(&git(&work, &["add", "-A"]));
        ok(&git(&work, &["commit", "-q", "-m", b]));
        ok(&git(&work, &["push", "-q", "origin", b]));
    }
    // One branch, a reason: archived under refs/mf/archived, found by status, review show and outcome.
    let out = ok(&mf(&s, &owner, &["-R", "r", "archive", "agent/a", "-m", "old work"]));
    assert!(out.contains("archived agent/a") && out.contains("old work") && out.contains("refs/mf/archived/agent/a/"), "{out}");
    let st = json(&mf(&s, &owner, &["-R", "r", "status", "agent/a", "--json"]));
    assert_eq!((st["archived"]["why"].as_str(), st["archived"]["by"].as_str(), st["merge"].as_str()), (Some("old work"), Some("alex"), Some("archived")), "{st}");
    let human = ok(&mf(&s, &owner, &["-R", "r", "review", "show", "agent/a"]));
    assert!(human.contains("no review yet") && human.contains("archived by alex at ") && human.contains(": old work") && human.contains("restore with `mf -R r archive --restore agent/a@"), "{human}");
    let outcome = json(&mf(&s, &owner, &["-R", "r", "outcome", "agent/a", "--json"]));
    assert_eq!(outcome["branches"][0]["archived"]["why"], "old work", "{outcome}");
    let refs = ok(&Command::new("git").args(["--git-dir"]).arg(root.join("repos/r.git")).args(["for-each-ref", "--format=%(refname)"]).output().unwrap());
    assert!(!refs.contains("refs/heads/agent/a"), "{refs}");
    assert!(refs.lines().any(|l| l.starts_with("refs/mf/archived/agent/a/")), "{refs}");

    // Restore is exact, removes the archive ref, and says it neither queues nor starts CI.
    let out = ok(&mf(&s, &owner, &["-R", "r", "archive", "--restore", "agent/a"]));
    assert!(out.contains("restored agent/a") && out.contains("not in the merge queue and starts no CI run"), "{out}");
    let refs = ok(&Command::new("git").args(["--git-dir"]).arg(root.join("repos/r.git")).args(["for-each-ref", "--format=%(refname)"]).output().unwrap());
    assert!(refs.lines().any(|l| l == "refs/heads/agent/a"), "{refs}");
    assert!(!refs.contains("refs/mf/archived/agent/a/"), "{refs}");

    // One -m and several branches: each gets its line; one failure does not stop the rest, exit nonzero.
    let o = mf(&s, &owner, &["-R", "r", "archive", "agent/b", "agent/missing", "-m", "batch"]);
    let err = refused(&o, "one missing branch fails the command");
    assert!(err.contains("agent/missing"), "{err}");
    assert!(ok(&Command::new("git").args(["--git-dir"]).arg(root.join("repos/r.git")).args(["for-each-ref", "--format=%(refname)"]).output().unwrap()).lines().all(|l| l != "refs/heads/agent/b"), "b was archived before missing failed");
    assert_eq!(json(&mf(&s, &owner, &["-R", "r", "status", "agent/b", "--json"]))["archived"]["why"], "batch");
    refused_says(&mf(&s, &owner, &["-R", "r", "archive", "-m", "no branch"]), "give a branch to archive");
    refused_says(&mf(&s, &owner, &["-R", "r", "archive", "agent/a"]), "needs a reason");
    refused_says(&mf(&s, &owner, &["-R", "r", "archive", "--restore", "agent/b", "-m", "x"]), "--restore takes only");

    // The update hook refuses a push of a name whose archive cleanup is still pending, quoting the
    // stored failure, and lets it through once the row is gone (real push, real hook wiring).
    ok(&git(&work, &["checkout", "-q", "-b", "agent/pending", "main"]));
    std::fs::write(work.join("pending.txt"), "one\n").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "pending base"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/pending"]));
    // The server's own pass finishes pending rows every few seconds: this one it can't read (text
    // where a number goes), so the row is still there when the push arrives.
    {
        let db = rusqlite::Connection::open(root.join("mf.db")).unwrap();
        db.execute(
            "CREATE TABLE IF NOT EXISTS archive_cleanup_pending (
                repo TEXT NOT NULL, git_ref TEXT NOT NULL, sha TEXT NOT NULL DEFAULT '',
                why TEXT NOT NULL, actor TEXT NOT NULL, at TEXT NOT NULL,
                queue_max_id INTEGER NOT NULL DEFAULT 0, spool_max_id INTEGER NOT NULL DEFAULT 0,
                old_callers TEXT NOT NULL DEFAULT '[]', failure TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (repo, git_ref))",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO archive_cleanup_pending (repo, git_ref, sha, why, actor, at, queue_max_id, failure) VALUES ('r', 'refs/heads/agent/pending', '0000000000000000000000000000000000000000', 'old work', 'alex', '2026-01-01T00:00:00Z', 'unreadable', 'injected failure in review')",
            [],
        )
        .unwrap();
    }
    std::fs::write(work.join("pending.txt"), "two\n").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "pending next"]));
    let refused_push = git(&work, &["push", "-q", "origin", "agent/pending"]);
    assert!(!refused_push.status.success(), "pending archive cleanup refuses the push");
    let err = String::from_utf8_lossy(&refused_push.stderr).to_string();
    assert!(err.contains("unfinished archive cleanup") && err.contains("injected failure in review"), "push refusal quotes the failure: {err}");
    {
        let db = rusqlite::Connection::open(root.join("mf.db")).unwrap();
        db.execute("DELETE FROM archive_cleanup_pending WHERE repo = 'r' AND git_ref = 'refs/heads/agent/pending'", []).unwrap();
    }
    ok(&git(&work, &["push", "-q", "origin", "agent/pending"]));

    // --in-main finds the branch whose content main has, shows every field, and --yes rechecks and archives it.
    ok(&git(&work, &["checkout", "-q", "-b", "agent/inmain", "main"]));
    std::fs::write(work.join("inmain.txt"), "same\n").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "branch copy"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/inmain"]));
    ok(&git(&work, &["checkout", "-q", "-b", "agent/seed2", "main"]));
    std::fs::write(work.join("inmain.txt"), "same\n").unwrap();
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "main copy"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/seed2"]));
    ok(&mf(&s, &owner, &["-R", "r", "ci", "wait", "agent/seed2", "--timeout", "60"]));
    ok(&mf(&s, &owner, &["-R", "r", "merge", "agent/seed2"]));
    let listed = json(&mf(&s, &owner, &["-R", "r", "archive", "--in-main", "--json"]));
    let row = listed.as_array().unwrap().iter().find(|r| r["branch"] == "agent/inmain").unwrap_or_else(|| panic!("agent/inmain missing: {listed}"));
    assert_eq!(row["found_by"], "merge-tree", "{row}");
    assert!(row["last_pushed"].as_str().is_some_and(|s| !s.is_empty()), "{row}");
    assert!(row["main_commit"].as_str().is_some_and(|s| !s.is_empty()), "{row}");
    assert!(row["main_subject"].as_str().is_some_and(|s| !s.is_empty()), "{row}");
    let human = ok(&mf(&s, &owner, &["-R", "r", "archive", "--in-main"]));
    assert!(human.contains("agent/inmain") && human.contains("by merge-tree"), "{human}");
    let out = ok(&mf(&s, &owner, &["-R", "r", "archive", "--in-main", "--yes"]));
    assert!(out.contains("archived agent/inmain") && out.contains("already in main"), "{out}");
    assert_eq!(json(&mf(&s, &owner, &["-R", "r", "status", "agent/inmain", "--json"]))["archived"]["why"], "already in main");

    // --replaced is a list; --yes with it is refused; the old host-only pass still works.
    let out = ok(&mf(&s, &owner, &["-R", "r", "archive", "--replaced"]));
    assert!(out.contains("no branches whose issue landed under another branch name"), "{out}");
    refused_says(&mf(&s, &owner, &["-R", "r", "archive", "--replaced", "--yes"]), "list only");
    let host = Command::new(MF).args(["archive", "--root"]).arg(&root).output().unwrap();
    assert!(ok(&host).contains("no merged branches to archive"));
}
