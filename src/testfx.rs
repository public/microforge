//! A forge on a temporary directory for unit tests that drive its parts as calls (mf-d74).

use crate::config::Principal;
use crate::forge::Forge;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// A forge on a temporary directory with repo "r", and a work tree whose branches are fetched
/// into it directly (no server, no hooks).
pub struct Fx {
    pub d: tempfile::TempDir,
    pub forge: Forge,
    pub owner: Principal,
    pub bare: std::path::PathBuf,
}

pub fn fx() -> Fx {
    let d = tempfile::tempdir().unwrap();
    let root = crate::config::Root::new(d.path().join("root"));
    root.ensure().unwrap();
    let forge = Forge::new(root);
    let owner = Principal { user: "alex".into(), role: crate::config::Role::Owner, agent: None, repos: None, expires: None, read_only: false, push: None, no_merge: false };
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
}

pub fn fake_s3() -> FakeS3 {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
    let objects: Arc<Mutex<std::collections::BTreeMap<String, Vec<u8>>>> = Arc::default();
    let puts = Arc::new(AtomicUsize::new(0));
    let fail_puts = Arc::new(AtomicBool::new(false));
    let fail_delete: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let (o, n, fail, fail_del) = (objects.clone(), puts.clone(), fail_puts.clone(), fail_delete.clone());
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let url = req.url().to_string();
            let (path, query) = url.split_once('?').unwrap_or((&url, ""));
            let key = path.trim_start_matches('/').split_once('/').map(|(_, k)| crate::server::percent_decode(k)).unwrap_or_default();
            let mut m = o.lock().unwrap();
            let resp = match req.method() {
                tiny_http::Method::Get if query.contains("list-type=2") => {
                    let prefix = query.split('&').find_map(|kv| kv.strip_prefix("prefix=")).map(crate::server::percent_decode).unwrap_or_default();
                    let items: String = m.iter().filter(|(k, _)| k.starts_with(&prefix)).map(|(k, v)| format!("<Contents><Key>{k}</Key><Size>{}</Size><LastModified>{}</LastModified></Contents>", v.len(), chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true))).collect();
                    tiny_http::Response::from_string(format!("<ListBucketResult><IsTruncated>false</IsTruncated>{items}</ListBucketResult>"))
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
            };
            drop(m);
            let _ = req.respond(resp);
        }
    });
    FakeS3 { url, objects, puts, fail_puts, fail_delete }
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
    pub fn publish(&self, branch: &str) -> String {
        let o = std::process::Command::new("git").arg("--git-dir").arg(&self.bare).args(["fetch", "-q", "-f"]).arg(self.d.path().join("w")).arg(format!("{branch}:refs/heads/{branch}")).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        self.git(&["rev-parse", "HEAD"])
    }
    pub fn note(&self, sha: &str, status: &str, run: u64, started: &str) {
        self.note_on(sha, "refs/heads/agent/x", status, run, started)
    }
    /// A CI note for `sha`, run for `git_ref`.
    pub fn note_on(&self, sha: &str, git_ref: &str, status: &str, run: u64, started: &str) {
        let n: crate::forge::CiNote = serde_json::from_value(serde_json::json!({
            "status": status, "run": run, "sha": sha, "ref": git_ref, "started": started, "log": format!("mf ci log {run}"),
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": status, "summary": if status == "fail" { "step 3 (tests) failed: exit 101" } else { "" } }],
        }))
        .unwrap();
        self.forge.write_ci_note(&self.bare, &n).unwrap();
    }
}
