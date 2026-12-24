//! A forge on a temporary directory for unit tests that drive its parts as calls (mf-d74).

use crate::config::Principal;
use crate::forge::Forge;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
    let d = tempfile::tempdir().unwrap();
    let root = crate::config::Root::new(d.path().join("root"));
    root.ensure().unwrap();
    // alex is one of mf's people (an ID token's rule names them; tokens minted for them need one).
    crate::people::add(&crate::store::open(&root.dir).unwrap(), "alex", "test").unwrap();
    let forge = Arc::new(Forge::new(root));
    let owner = Principal { user: "alex".into(), role: crate::config::Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
    forge.repo_create(&owner, "r").unwrap();
    let bare = forge.repo("r").unwrap();
    let f = Fx { d, forge, owner, bare };
    f.git(&["init", "-q", "-b", "main"]);
    f.commit("main", None, "base");
    f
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
/// (mf-1l2.11). Other requests are answered at once: an upload reads its manifest back under the
/// GC lock, one upload at a time, so held GETs never made a batch and each waited out HOLD_IDLE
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
    let url = if fronted { relay(addr, connections.clone()) } else { format!("http://127.0.0.1:{}", addr.port()) };
    let objects: Arc<Mutex<std::collections::BTreeMap<String, Vec<u8>>>> = Arc::default();
    let puts = Arc::new(AtomicUsize::new(0));
    let fail_puts = Arc::new(AtomicBool::new(false));
    let fail_delete: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let (o, n, fail, fail_del) = (objects.clone(), puts.clone(), fail_puts.clone(), fail_delete.clone());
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
                    for (req, resp) in held.drain(..) {
                        let _ = req.respond(resp);
                    }
                    continue;
                }
                Err(_) => break,
            };
            let resp = answer(&mut req, &o, &n, &fail, &fail_del);
            if hold == 0 || *req.method() != tiny_http::Method::Put {
                let _ = req.respond(resp);
                continue;
            }
            held.push((req, resp));
            if held.len() >= hold {
                for (req, resp) in held.drain(..) {
                    let _ = req.respond(resp);
                }
            }
        }
    });
    FakeS3 { url, objects, puts, fail_puts, fail_delete, connections }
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

/// A stand-in wicket gateway: records each `send_message`'s arguments and answers as wicket does.
pub fn fake_gateway() -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let got = Arc::new(Mutex::new(vec![]));
    let g = got.clone();
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let mut body = String::new();
            std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v["params"]["name"], "send_message", "{v}");
            g.lock().unwrap().push(v["params"]["arguments"].clone());
            let answer = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": "routed" }] } }).to_string();
            req.respond(tiny_http::Response::from_string(answer)).unwrap();
        }
    });
    (format!("http://127.0.0.1:{port}/mcp"), got)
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
fn relay(backend: std::net::SocketAddr, connections: Arc<AtomicUsize>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let local = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            connections.fetch_add(1, Ordering::SeqCst);
            let Ok(up) = std::net::TcpStream::connect(backend) else { continue };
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
        let o = std::process::Command::new("git").arg("-C").arg(&w).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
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
            let o = std::process::Command::new("git").arg("--git-dir").arg(&self.bare).args(["fetch", "-q", "-f"]).arg(self.d.path().join("w")).arg(format!("{branch}:refs/heads/{branch}")).output().unwrap();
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
