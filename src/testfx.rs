//! A forge on a temporary directory for unit tests that drive its parts as calls (mf-d74).

use crate::config::Principal;
use crate::forge::Forge;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// A forge on a temporary directory with repo "r", and a work tree whose branches are fetched
/// into it directly (no server, no hooks).
pub struct Fx {
    pub d: tempfile::TempDir,
    pub forge: Arc<Forge>,
    pub owner: Principal,
    pub bare: std::path::PathBuf,
}

pub fn fx() -> Fx {
    fx_of("sha1")
}

/// `fx` with repo "r" and its work tree in git's object format `format`: "sha1" or "sha256".
pub fn fx_of(format: &str) -> Fx {
    let d = tempfile::tempdir().unwrap();
    watch_git(d.path());
    let root = crate::config::Root::new(d.path().join("root"));
    root.ensure().unwrap();
    // alex is one of mf's people (an ID token's rule names them; tokens minted for them need one).
    crate::people::add(&crate::store::open(&root.dir).unwrap(), "alex", "test").unwrap();
    let forge = Arc::new(Forge::new(root));
    let owner = Principal { user: "alex".into(), role: crate::config::Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
    forge.repo_create(&owner, "r").unwrap();
    let bare = forge.repo("r").unwrap();
    let f = Fx { d, forge, owner, bare };
    if format != "sha1" {
        // mf makes sha1 repos: an empty one takes the other format by its config, without what
        // repo_create wrote in sha1 (its audit log, which starts again).
        std::fs::remove_dir_all(f.bare.join("refs/mf")).unwrap();
        for e in std::fs::read_dir(f.bare.join("objects")).unwrap().flatten().filter(|e| e.file_name().len() == 2) {
            std::fs::remove_dir_all(e.path()).unwrap();
        }
        for (k, v) in [("core.repositoryformatversion", "1"), ("extensions.objectformat", format)] {
            let o = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["config", k, v]).output().unwrap();
            assert!(o.status.success());
        }
        // A `git cat-file` mf holds open there read it as sha1.
        crate::git_reads::forget(&f.bare);
    }
    f.git(&["init", "-q", "-b", "main", &format!("--object-format={format}")]);
    f.commit("main", None, "base");
    f
}

/// A commit of `files` made by one `git fast-import` process (not one git process per file), on
/// `branch`, from `parent` if given; its sha. For tests that need thousands of files quickly.
pub fn fast_import_commit(repo: &Path, branch: &str, parent: Option<&str>, files: &[(String, Vec<u8>)]) -> String {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("starting git fast-import");
    {
        let mut stdin = child.stdin.take().expect("fast-import's stdin");
        write!(stdin, "commit {branch}\ncommitter microforge <mf@localhost> 1700000000 +0000\ndata 4\nbulk\n").unwrap();
        if let Some(parent) = parent {
            writeln!(stdin, "from {parent}").unwrap();
        }
        for (path, body) in files {
            write!(stdin, "M 100644 inline {path}\ndata {}\n", body.len()).unwrap();
            stdin.write_all(body).unwrap();
            stdin.write_all(b"\n").unwrap();
        }
    }
    let out = child.wait_with_output().expect("waiting for git fast-import");
    assert!(out.status.success(), "git fast-import {branch}: {}", String::from_utf8_lossy(&out.stderr));
    let out = Command::new("git").arg("--git-dir").arg(repo).args(["rev-parse", "--verify", branch]).output().expect("rev-parse after fast-import");
    assert!(out.status.success(), "git rev-parse {branch}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A fake S3 store (path style) for tests of what mf puts in one: list, get, put and delete,
/// signatures unchecked. `puts` counts what was sent there, and with `fail_puts` a PUT fails as
/// a store that is down or refuses would. `fail_delete` is a key prefix whose DELETEs fail, for
/// a pass that crashes between its steps (mf-1l2.6).
pub struct FakeS3 {
    pub url: String,
    pub objects: Arc<Mutex<std::collections::BTreeMap<String, Vec<u8>>>>,
    pub puts: Arc<AtomicUsize>,
    pub fail_puts: Arc<AtomicBool>,
    pub fail_delete: Arc<Mutex<Option<String>>>,
    /// TCP connections opened to it, counted by the relay in front when there is one
    /// (`counting_fake_s3`); otherwise 0 (mf-1l2.11).
    pub connections: Arc<AtomicUsize>,
    /// What the store and its relay saw, in order, each line with its time since the store
    /// started (mf-200p): connections accepted, requests, and when held PUTs were let go. A test
    /// that fails or gives up prints it.
    pub seen: Seen,
}

/// The lines a fake store logs, each stamped with its time since the store started.
#[derive(Clone)]
pub struct Seen(Arc<(std::time::Instant, Mutex<Vec<String>>)>);

impl Seen {
    fn new() -> Seen {
        Seen(Arc::new((std::time::Instant::now(), Mutex::new(vec![]))))
    }

    fn say(&self, what: String) {
        let t = self.0.0.elapsed();
        self.0.1.lock().unwrap_or_else(|e| e.into_inner()).push(format!("{:>7.3}s {what}", t.as_secs_f64()));
    }

    /// Everything seen so far, one line each.
    pub fn lines(&self) -> String {
        self.0.1.lock().unwrap_or_else(|e| e.into_inner()).join("\n")
    }
}

/// One answer the fake store writes back. Every arm builds this type.
type FakeResp = tiny_http::Response<std::io::Cursor<Vec<u8>>>;

pub fn fake_s3() -> FakeS3 {
    fake_s3_with(false, 0)
}

/// The same store behind a TCP relay that counts the connections opened to it (mf-1l2.11): an
/// HTTP keep-alive connection carries many requests, so each accepted connection is one handshake
/// a client paid for.
pub fn counting_fake_s3() -> FakeS3 {
    fake_s3_with(true, 0)
}

/// The counting store, and it answers PUTs only once `hold` of them are waiting: every client of
/// the batch has its connection checked out at once, so the pool's per-host cap shows in the count
/// (mf-1l2.11). Other requests are answered at once: an upload read its manifest back under the
/// GC lock then, one upload at a time, so held GETs never made a batch and each waited out HOLD_IDLE
/// (twelve times 20 s a batch, mf-q8p8).
pub fn holding_fake_s3(hold: usize) -> FakeS3 {
    fake_s3_with(true, hold)
}

/// How long a holding fake store waits for the rest of a batch before it answers what it has.
const HOLD_IDLE: std::time::Duration = std::time::Duration::from_secs(20);

fn fake_s3_with(fronted: bool, hold: usize) -> FakeS3 {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let seen = Seen::new();
    let url = if fronted { relay(addr, connections.clone(), seen.clone()) } else { format!("http://127.0.0.1:{}", addr.port()) };
    let objects: Arc<Mutex<std::collections::BTreeMap<String, Vec<u8>>>> = Arc::default();
    let puts = Arc::new(AtomicUsize::new(0));
    let fail_puts = Arc::new(AtomicBool::new(false));
    let fail_delete: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let (o, n, fail, fail_del, log) = (objects.clone(), puts.clone(), fail_puts.clone(), fail_delete.clone(), seen.clone());
    std::thread::spawn(move || {
        // With a hold, requests wait here for the rest of their batch; their bodies are read
        // already (a PUT's whole object is small in tests).
        let mut held: Vec<(tiny_http::Request, FakeResp)> = vec![];
        loop {
            // A request beyond a full batch (a client's retry of one whose connection broke under
            // load) would wait here for twelve more that never come, and its client for 600 s
            // (mf-vytj). So what is held is let go once nothing new has come for HOLD_IDLE: far
            // longer than a loaded machine takes to start a batch's threads, short next to the
            // client's timeout.
            let got = if held.is_empty() { server.recv().map(Some) } else { server.recv_timeout(HOLD_IDLE) };
            let mut req = match got {
                Ok(Some(req)) => req,
                Ok(None) => {
                    if hold > 0 {
                        log.say(format!("nothing new for {}s: letting go of {} held PUT(s), short of a batch of {hold}", HOLD_IDLE.as_secs(), held.len()));
                    }
                    for (req, resp) in held.drain(..) {
                        let _ = req.respond(resp);
                    }
                    continue;
                }
                Err(_) => break,
            };
            if hold > 0 {
                log.say(format!("{} {}", req.method(), req.url()));
            }
            let resp = answer(&mut req, &o, &n, &fail, &fail_del);
            if hold == 0 || *req.method() != tiny_http::Method::Put {
                let _ = req.respond(resp);
                continue;
            }
            held.push((req, resp));
            if held.len() >= hold {
                log.say(format!("a batch of {hold} PUTs: answering them"));
                for (req, resp) in held.drain(..) {
                    let _ = req.respond(resp);
                }
            }
        }
    });
    if hold > 0 {
        occupy_idle_threads(addr);
    }
    FakeS3 { url, objects, puts, fail_puts, fail_delete, connections, seen }
}

/// How many connections `occupy_idle_threads` holds open: more than tiny_http's pool keeps idle
/// (its MIN_THREADS, 4).
const IDLE_THREADS_HELD: usize = 6;

/// Gives each idle thread of tiny_http's connection pool a connection that never ends (mf-200p),
/// so that every later connection gets a thread of its own at once. tiny_http serves each
/// connection on one pool thread for as long as it lasts (keep-alive), and its pool hands a new
/// connection to an idle thread when it counts one waiting, else starts a thread. A thread woken
/// for an earlier connection still counts as waiting until it runs, so when connections come
/// faster than woken threads run (twelve in 5 ms on GitHub's 4 vCPU), a connection is queued
/// behind threads that are all busy with held, kept-alive connections, and is never read: the
/// twelve-upload test then saw eleven PUTs, released them after HOLD_IDLE, and its twelfth upload
/// waited for an answer for ever (GitHub run 51569813218). The holding store's batch needs every
/// connection read at once. Each connection here is opened, answered and kept one after another,
/// so each one takes an idle thread (or a new one) before the next comes; they go straight to the
/// store, never through the counting relay.
fn occupy_idle_threads(addr: std::net::SocketAddr) {
    use std::io::{Read, Write};
    let mut held = vec![];
    for _ in 0..IDLE_THREADS_HELD {
        let mut c = std::net::TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(std::time::Duration::from_secs(30))).unwrap();
        c.write_all(b"GET /idle-thread-held HTTP/1.1\r\nHost: fake-s3\r\n\r\n").unwrap();
        // Its answer (a 404 with no body) means a thread of the pool reads this connection now.
        let mut got = vec![];
        let mut b = [0u8; 1024];
        while !got.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = c.read(&mut b).expect("the fake store answers a connection that holds one of its idle threads");
            assert!(n > 0, "the fake store closed a connection that was to hold one of its idle threads");
            got.extend_from_slice(&b[..n]);
        }
        held.push(c);
    }
    // Held as long as the test process runs: a closed one would give its thread back idle.
    std::mem::forget(held);
}

/// The fake store's answer to one request.
fn answer(req: &mut tiny_http::Request, o: &Arc<Mutex<std::collections::BTreeMap<String, Vec<u8>>>>, n: &Arc<AtomicUsize>, fail: &Arc<AtomicBool>, fail_del: &Arc<Mutex<Option<String>>>) -> FakeResp {
    let url = req.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let key = path.trim_start_matches('/').split_once('/').map(|(_, k)| crate::server::percent_decode(k)).unwrap_or_default();
    let mut m = o.lock().unwrap();
    match req.method() {
        tiny_http::Method::Get if query.contains("list-type=2") => {
            let q = |name: &str| query.split('&').find_map(|kv| kv.strip_prefix(name)).map(crate::server::percent_decode);
            let prefix = q("prefix=").unwrap_or_default();
            let token = q("continuation-token=").unwrap_or_default();
            let max_keys: usize = q("max-keys=").and_then(|v| v.parse().ok()).unwrap_or(1000);
            let all: Vec<(&String, &Vec<u8>)> = m
                .iter()
                .filter(|(k, _)| k.starts_with(&prefix) && (token.is_empty() || k.as_str() > token.as_str()))
                .collect();
            let truncated = all.len() > max_keys;
            let page = &all[..all.len().min(max_keys)];
            let items: String = page.iter().map(|(k, v)| format!("<Contents><Key>{k}</Key><Size>{}</Size><LastModified>{}</LastModified></Contents>", v.len(), chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true))).collect();
            let next = if truncated { format!("<NextContinuationToken>{}</NextContinuationToken>", page.last().unwrap().0) } else { String::new() };
            tiny_http::Response::from_string(format!("<ListBucketResult><IsTruncated>{truncated}</IsTruncated>{next}{items}</ListBucketResult>"))
        }
        tiny_http::Method::Get => match m.get(&key) {
            Some(v) => tiny_http::Response::from_data(v.clone()).with_status_code(200),
            None => tiny_http::Response::from_string("").with_status_code(404),
        },
        tiny_http::Method::Put => {
            let mut b = vec![];
            req.as_reader().read_to_end(&mut b).unwrap();
            if fail.load(Ordering::SeqCst) {
                tiny_http::Response::from_string("the store refused it").with_status_code(500)
            } else {
                n.fetch_add(1, Ordering::SeqCst);
                m.insert(key, b);
                tiny_http::Response::from_string("")
            }
        }
        tiny_http::Method::Delete => {
            let blocked = fail_del.lock().unwrap().clone().is_some_and(|p| key.starts_with(&p));
            if blocked {
                tiny_http::Response::from_string("the store refused the delete").with_status_code(500)
            } else {
                m.remove(&key);
                tiny_http::Response::from_string("").with_status_code(204)
            }
        }
        _ => tiny_http::Response::from_string("").with_status_code(400),
    }
}

/// Arguments a fake gateway recorded (each `send_message` or `principals` call).
type GatewayArgs = Arc<Mutex<Vec<serde_json::Value>>>;

/// What a fake wicket gateway answers a `principals` call with.
#[derive(Clone)]
pub enum PrincipalsReply {
    /// The tool's text answer (a JSON object with `principals`).
    Answer(serde_json::Value),
    /// The call fails at the JSON-RPC level.
    Fail,
    /// The first call fails at the JSON-RPC level; later calls answer this.
    FailOnce(serde_json::Value),
}

/// A stand-in wicket gateway: records each `send_message`'s arguments and answers as wicket does.
/// `principals` answers an empty list (the agent isn't listed, so a notice is sent as before).
pub fn fake_gateway() -> (String, GatewayArgs) {
    let (url, got, _) = fake_gateway_principals(PrincipalsReply::Answer(serde_json::json!({ "principals": [] })));
    (url, got)
}

/// A stand-in wicket gateway whose `principals` answers `reply`; records each `send_message`'s
/// arguments (the second item) and each `principals` call's arguments (the third).
pub fn fake_gateway_principals(reply: PrincipalsReply) -> (String, GatewayArgs, GatewayArgs) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let got = Arc::new(Mutex::new(vec![]));
    let asked = Arc::new(Mutex::new(vec![]));
    let (g, a) = (got.clone(), asked.clone());
    std::thread::spawn(move || {
        let mut failed_once = false;
        for mut req in server.incoming_requests() {
            let mut body = String::new();
            std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            let id = v.get("id").cloned().unwrap_or(serde_json::json!(1));
            let answer = match v["params"]["name"].as_str() {
                Some("send_message") => {
                    g.lock().unwrap().push(v["params"]["arguments"].clone());
                    serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": "routed" }] } })
                }
                Some("principals") => {
                    a.lock().unwrap().push(v["params"]["arguments"].clone());
                    match &reply {
                        PrincipalsReply::Answer(v) => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": v.to_string() }] } }),
                        PrincipalsReply::Fail => serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": "principals refused" } }),
                        PrincipalsReply::FailOnce(v) if !failed_once => {
                            failed_once = true;
                            serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": "principals refused" } })
                        }
                        PrincipalsReply::FailOnce(v) => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": v.to_string() }] } }),
                    }
                }
                other => panic!("unexpected gateway tool {other:?}: {v}"),
            };
            req.respond(tiny_http::Response::from_string(answer.to_string())).unwrap();
        }
    });
    (format!("http://127.0.0.1:{port}/mcp"), got, asked)
}

/// Waits (up to 30 s) for `n` `send_message` calls at the fake gateway, then gives what it has.
pub fn messages(got: &Arc<Mutex<Vec<serde_json::Value>>>, n: usize) -> Vec<serde_json::Value> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let sent = got.lock().unwrap().clone();
        if sent.len() >= n || std::time::Instant::now() >= deadline {
            return sent;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// A relay in front of the fake store, counting each connection accepted. It copies both ways, so
/// the client's keep-alive connection stays open, and closing one side ends the other too.
fn relay(backend: std::net::SocketAddr, connections: Arc<AtomicUsize>, seen: Seen) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let local = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let n = connections.fetch_add(1, Ordering::SeqCst) + 1;
            seen.say(format!("connection {n} from {:?}", client.peer_addr().ok()));
            let Ok(up) = std::net::TcpStream::connect(backend) else {
                seen.say(format!("connection {n}: the store refused the relay"));
                continue;
            };
            // As ureq sets its own: the relay's two sockets are in the path, and Nagle on them
            // would add tens of milliseconds per small request to what a test times.
            let _ = client.set_nodelay(true);
            let _ = up.set_nodelay(true);
            let (mut from_client, mut to_client) = (client.try_clone().unwrap(), client);
            let (mut from_store, mut to_store) = (up.try_clone().unwrap(), up);
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut from_client, &mut to_store);
                let _ = to_store.shutdown(std::net::Shutdown::Write);
            });
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut from_store, &mut to_client);
                let _ = to_client.shutdown(std::net::Shutdown::Write);
            });
        }
    });
    format!("http://{local}")
}

/// Whether git's error is a walk that met a notes writer's private ref mid-write (mf-mmt0).
fn private_ref_race(err: &str) -> bool {
    err.lines().any(|l| l.starts_with("fatal: bad object refs/notes/mf-tmp/"))
}

impl Fx {
    pub fn git(&self, args: &[&str]) -> String {
        let w = self.d.path().join("w");
        std::fs::create_dir_all(&w).unwrap();
        let o = git_bounded(std::process::Command::new("git").arg("-C").arg(&w).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args));
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }
    /// A commit adding `file` on `branch` (from `from`, or where it is), put in the repo; its sha.
    pub fn commit(&self, branch: &str, from: Option<&str>, file: &str) -> String {
        self.commit_file(branch, from, file, file)
    }
    /// A commit writing `body` to `file` on `branch` (from `from`, or where it is), put in the
    /// repo; its sha. Directories in `file`'s path are made.
    pub fn commit_file(&self, branch: &str, from: Option<&str>, file: &str, body: &str) -> String {
        if let Some(b) = from {
            self.git(&["checkout", "-q", "-B", branch, b]);
        }
        let path = self.d.path().join("w").join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", file]);
        self.publish(branch)
    }
    /// A commit setting `file` on `branch` (from `from`, or where it is) to the tree entry `mode`
    /// `oid` (a symlink, an executable bit, a submodule: what `commit_file` can't write), put in the
    /// repo; its sha. The work tree is reset to it.
    pub fn commit_entry(&self, branch: &str, from: Option<&str>, mode: &str, file: &str, oid: &str) -> String {
        if let Some(b) = from {
            self.git(&["checkout", "-q", "-B", branch, b]);
        }
        self.git(&["update-index", "--add", "--cacheinfo", &format!("{mode},{oid},{file}")]);
        self.git(&["commit", "-q", "-m", &format!("{file} as {mode}")]);
        self.git(&["reset", "-q", "--hard"]);
        self.publish(branch)
    }
    /// A merge of main into `branch` (from where it is), put in the repo; its sha.
    pub fn merge_main(&self, branch: &str) -> String {
        self.git(&["checkout", "-q", branch]);
        let msg = format!("merge main into {branch}");
        self.git(&["merge", "-q", "--no-ff", "-m", &msg, "main"]);
        self.publish(branch)
    }
    /// Puts the work tree's HEAD at `branch` in the repo, with no commit of its own; its sha.
    ///
    /// The fetch's connectivity check walks every ref of the bare (`--not --all`), and a test's
    /// dispatcher may be writing a note there meanwhile: its private ref
    /// (`refs/notes/mf-tmp/<pid>-<rand>`, git.rs note_update) can read as "bad object" at that
    /// moment (mf-mmt0, CI run 10255: "fatal: bad object refs/notes/mf-tmp/54507-fb502fbe5dc7").
    /// That ref is mf's, not the fixture's, and lives for one write: such a failure is tried again.
    pub fn publish(&self, branch: &str) -> String {
        for attempt in 1.. {
            let o = git_bounded(std::process::Command::new("git").arg("--git-dir").arg(&self.bare).args(["fetch", "-q", "-f"]).arg(self.d.path().join("w")).arg(format!("{branch}:refs/heads/{branch}")));
            if o.status.success() {
                break;
            }
            let err = String::from_utf8_lossy(&o.stderr);
            assert!(attempt < 20 && private_ref_race(&err), "{err}");
            std::thread::sleep(std::time::Duration::from_millis(20 * attempt));
        }
        self.git(&["rev-parse", "HEAD"])
    }
    pub fn note(&self, sha: &str, status: &str, run: u64, started: &str) {
        self.note_on(sha, "refs/heads/agent/x", status, run, started)
    }
    /// A CI note for `sha`, run for `git_ref`.
    pub fn note_on(&self, sha: &str, git_ref: &str, status: &str, run: u64, started: &str) {
        let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": status, "run": run, "sha": sha, "ref": git_ref, "started": started, "log": format!("mf ci log {run}"),
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": status, "summary": if status == "fail" { "step 3 (tests) failed: exit 101" } else { "" } }],
        }))
        .unwrap();
        self.forge.write_ci_note(&self.bare, &n).unwrap();
    }
}

/// How long one git command of a test may run (mf-200p): they take milliseconds, and a hung one on
/// GitHub's runners held its test to the suite's 12-minute kill, saying nothing.
pub const GIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// What a process is doing, from /proc, for a report on a git that hangs (mf-200p): its command
/// line, folder, state, what it waits in (wchan), its open files (pipes and sockets by inode), and
/// the same for each of its children.
pub fn describe_process(pid: u32) -> String {
    let read = |f: &str| std::fs::read(format!("/proc/{pid}/{f}")).map(|b| String::from_utf8_lossy(&b).replace('\0', " ").trim().to_string()).unwrap_or_else(|e| format!("({e})"));
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).map(|p| p.display().to_string()).unwrap_or_else(|e| format!("({e})"));
    let state = read("status").lines().find(|l| l.starts_with("State:")).unwrap_or("").to_string();
    let mut fds: Vec<String> = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| format!("{}->{}", e.file_name().to_string_lossy(), std::fs::read_link(e.path()).map(|p| p.display().to_string()).unwrap_or_default()))
        .collect();
    fds.sort();
    let mut out = format!("pid {pid}: {}\n  cwd {cwd}; {state}; wchan {}\n  fds {}", read("cmdline"), read("wchan"), fds.join(" "));
    for child in children_of(pid) {
        out.push_str(&format!("\n  child {}", describe_process(child).replace('\n', "\n  ")));
    }
    out
}

/// The pids whose parent is `pid`.
fn children_of(pid: u32) -> Vec<u32> {
    let mut kids = vec![];
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(p) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{p}/stat")) else { continue };
        // pid (comm) state ppid ...: comm may hold spaces, so read after its closing parenthesis.
        let ppid = stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(1)).and_then(|s| s.parse::<u32>().ok());
        if ppid == Some(pid) {
            kids.push(p);
        }
    }
    kids
}

/// Every process (on this machine) with one of `inodes` open: who else holds a git's output pipe.
fn holders_of(inodes: &[String]) -> Vec<String> {
    let mut out = vec![];
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(p) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        let held = std::fs::read_dir(format!("/proc/{p}/fd")).into_iter().flatten().flatten().any(|f| std::fs::read_link(f.path()).is_ok_and(|l| inodes.iter().any(|i| l.to_string_lossy() == *i)));
        if held {
            out.push(describe_process(p));
        }
    }
    out
}

/// Runs a test's git command with no stdin, its output captured, and a limit (GIT_LIMIT,
/// mf-200p). A git that outlives it is described (describe_process) and killed, and the test fails
/// naming the command, its folder, how long it ran and what it wrote; so does a git that has exited
/// while something else still holds its output open (a process it left behind), naming the holders.
pub fn git_bounded(cmd: &mut std::process::Command) -> std::process::Output {
    use std::io::Read;
    use std::process::Stdio;
    let what = format!("{:?} in {:?}", cmd, cmd.get_current_dir().map(|d| d.display().to_string()).unwrap_or_else(|| std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default()));
    let t0 = std::time::Instant::now();
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap_or_else(|e| panic!("starting {what}: {e}"));
    let pid = child.id();
    let pipe = |f: &str| std::fs::read_link(format!("/proc/self/fd/{f}")).map(|p| p.display().to_string()).unwrap_or_default();
    let (so, se) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let inodes: Vec<String> = {
        use std::os::fd::AsRawFd;
        [so.as_raw_fd().to_string(), se.as_raw_fd().to_string()].iter().map(|f| pipe(f)).collect()
    };
    let (out_buf, err_buf) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
    let reader = |mut r: Box<dyn Read + Send>, buf: Arc<Mutex<Vec<u8>>>| {
        std::thread::spawn(move || {
            let mut b = [0u8; 8192];
            while let Ok(n) = r.read(&mut b) {
                if n == 0 {
                    break;
                }
                buf.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&b[..n]);
            }
        })
    };
    let ro = reader(Box::new(so), out_buf.clone());
    let re = reader(Box::new(se), err_buf.clone());
    let text = |b: &Arc<Mutex<Vec<u8>>>| String::from_utf8_lossy(&b.lock().unwrap_or_else(|e| e.into_inner())).to_string();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if t0.elapsed() > GIT_LIMIT {
            let state = describe_process(pid);
            let _ = child.kill();
            let _ = child.wait();
            panic!("git ran {:.1}s, over its {}s limit, and was killed: {what}\n{state}\n--- its stdout ---\n{}\n--- its stderr ---\n{}", t0.elapsed().as_secs_f64(), GIT_LIMIT.as_secs(), text(&out_buf), text(&err_buf));
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    // git has exited: its output ends when every holder of the pipes has closed them.
    while !(ro.is_finished() && re.is_finished()) {
        if t0.elapsed() > GIT_LIMIT {
            panic!(
                "git exited ({status}) but its output was still held open {:.1}s after it started: {what}\nholders of {inodes:?}:\n{}\n--- its stdout ---\n{}\n--- its stderr ---\n{}",
                t0.elapsed().as_secs_f64(),
                holders_of(&inodes).join("\n"),
                text(&out_buf),
                text(&err_buf)
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let _ = (ro.join(), re.join());
    let stdout = std::mem::take(&mut *out_buf.lock().unwrap());
    let stderr = std::mem::take(&mut *err_buf.lock().unwrap());
    std::process::Output { status, stdout, stderr }
}

/// The test folders whose git processes the watchdog looks after, wherever they run.
static WATCHED: Mutex<Vec<std::path::PathBuf>> = Mutex::new(Vec::new());

/// Looks after every git this test process starts, mf's own included (git::run, init_bare), and
/// any git working in a watched test folder even once it has left this process (a detached
/// maintenance or gc, which may hold a pipe its starter reads): one that has run longer than
/// GIT_LIMIT is described (describe_process) on stderr and killed, so the call waiting on it ends
/// and the test fails with what it was doing (mf-200p). It checks once a second.
pub fn watch_git(folder: &Path) {
    WATCHED.lock().unwrap_or_else(|e| e.into_inner()).push(folder.to_path_buf());
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        std::thread::spawn(|| {
            let me = std::process::id();
            let mut seen: std::collections::HashMap<u32, std::time::Instant> = Default::default();
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                let folders = WATCHED.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let mut now_git = vec![];
                // This process's descendants, and git anywhere working in a watched folder.
                let mut mine = vec![me];
                let mut i = 0;
                while i < mine.len() {
                    let kids = children_of(mine[i]);
                    mine.extend(kids);
                    i += 1;
                }
                for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
                    let Ok(p) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
                    if p == me {
                        continue;
                    }
                    let Ok(comm) = std::fs::read_to_string(format!("/proc/{p}/comm")) else { continue };
                    if !comm.trim().starts_with("git") {
                        continue;
                    }
                    let cwd = std::fs::read_link(format!("/proc/{p}/cwd")).unwrap_or_default();
                    let cmdline = std::fs::read(format!("/proc/{p}/cmdline")).map(|b| String::from_utf8_lossy(&b).to_string()).unwrap_or_default();
                    // git_reads' pooled `cat-file --batch-command` readers live as long as their
                    // repo is read, by design, and have their own deadline (ANSWER_WITHIN).
                    if cmdline.contains("--batch-command") {
                        continue;
                    }
                    // git_reads' pooled `cat-file --batch-command` readers live as long as their
                    // repo is read, by design, and have their own deadline (ANSWER_WITHIN).
                    if cmdline.contains("--batch-command") {
                        continue;
                    }
                    if mine.contains(&p) || folders.iter().any(|f| cwd.starts_with(f) || cmdline.contains(&*f.to_string_lossy())) {
                        now_git.push(p);
                    }
                }
                seen.retain(|p, _| now_git.contains(p));
                for p in now_git {
                    let first = *seen.entry(p).or_insert_with(std::time::Instant::now);
                    if first.elapsed() > GIT_LIMIT {
                        eprintln!("testfx: a git ran over {}s (mf-200p), killing it:\n{}", GIT_LIMIT.as_secs(), describe_process(p));
                        let _ = std::process::Command::new("kill").args(["-9", &p.to_string()]).status();
                        seen.remove(&p);
                    }
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_walk_that_met_a_private_notes_ref_is_tried_again() {
        // The words of CI run 10255's failure, and others that must still fail the test at once.
        assert!(super::private_ref_race("fatal: bad object refs/notes/mf-tmp/54507-fb502fbe5dc7\nerror: /workspace/.tmp/.tmpHfsB4b/w did not send all necessary objects\n"));
        assert!(!super::private_ref_race("fatal: bad object refs/heads/agent/x\n"));
        assert!(!super::private_ref_race("fatal: couldn't find remote ref agent/x\n"));
    }

    #[test]
    fn publishing_while_mf_writes_a_note_never_fails_on_its_private_ref() {
        // mf-mmt0 (run 10255): publish's fetch into the bare walked every ref (`--not --all`) and
        // died on "bad object refs/notes/mf-tmp/<pid>-<rand>", the private ref of a note being
        // written by the dispatcher at that moment.
        let f = super::fx();
        let main = f.git(&["rev-parse", "HEAD"]);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writers: usize = std::env::var("MF_MMT0_WRITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
        let writers: Vec<_> = (0..writers)
            .map(|_| {
                let (bare, s, main) = (f.bare.clone(), stop.clone(), main.clone());
                std::thread::spawn(move || {
                    let mut n = 0u64;
                    while !s.load(std::sync::atomic::Ordering::SeqCst) {
                        n += 1;
                        crate::git::note_write(&bare, crate::base::CI_NOTES, &main, &format!("{{\"n\":{n}}}")).unwrap();
                    }
                    n
                })
            })
            .collect();
        let rounds: usize = std::env::var("MF_MMT0_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(40);
        for i in 0..rounds {
            f.commit_file("agent/stress", Some("main"), "stress.txt", &format!("{i}\n"));
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let written: u64 = writers.into_iter().map(|w| w.join().unwrap()).sum();
        assert!(written > 0, "notes were written meanwhile");
    }
}
