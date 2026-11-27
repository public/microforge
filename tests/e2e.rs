//! The whole micro loop, through the real binary over real HTTP:
//! an agent pushes work, cannot land it, CI grades it from outside,
//! the owner approves and merges.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::time::{Duration, Instant};

const MF: &str = env!("CARGO_BIN_EXE_mf");

struct Server {
    child: Child,
    url: String,
    /// False where bwrap cannot run (inside microforge's own CI sandbox):
    /// jobs then run unsandboxed and the sandbox checks are skipped.
    sandboxed: bool,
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
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn start(root: &Path) -> Server {
    let sandboxed = bwrap_works();
    if !sandboxed {
        eprintln!("SKIP: bwrap cannot create a sandbox here; jobs run unsandboxed and sandbox checks are skipped");
    }
    std::fs::create_dir_all(root).unwrap();
    let sandbox = if sandboxed { "bwrap" } else { "none" };
    std::fs::write(root.join("ci.toml"), format!("timeout_s = 20\nsandbox = \"{sandbox}\"\n")).unwrap();
    let port = free_port();
    let listen = format!("127.0.0.1:{port}");
    let child = Command::new(MF)
        .args(["serve", "--listen", &listen, "--root"])
        .arg(root)
        .spawn()
        .unwrap();
    let url = format!("http://{listen}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while ureq::get(&format!("{url}/healthz")).call().is_err() {
        assert!(Instant::now() < deadline, "server did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
    Server { child, url, sandboxed }
}

fn token(root: &Path, user: &str, role: &str) -> String {
    let out = Command::new(MF).args(["token", "add", "--user", user, "--role", role, "--root"]).arg(root).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn mf(s: &Server, tok: &str, args: &[&str]) -> Output {
    Command::new(MF).args(args).env("MF_URL", &s.url).env("MF_TOKEN", tok).env_remove("MF_REPO").output().unwrap()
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

fn write_ci(dir: &Path, body: &str) {
    let p = dir.join(".ci/run");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, format!("#!/bin/sh\nset -e\n{body}\n")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn json(o: &Output) -> serde_json::Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|_| panic!("not JSON: {}", String::from_utf8_lossy(&o.stdout)))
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

    // Only owners create repos.
    refused(&mf(&s, &agent, &["repo", "create", "demo"]), "agent creating a repo");
    ok(&mf(&s, &owner, &["repo", "create", "demo"]));
    assert!(ok(&mf(&s, &agent, &["repo", "list"])).contains("demo"));

    // The agent clones and pushes an agent/* branch whose CI passes.
    // The CI script also checks it cannot see the data root.
    let work = tmp.path().join("work");
    let remote = format!("{}/git/demo.git", s.url.replace("http://", &format!("http://agent:{agent}@")));
    ok(&Command::new("git").args(["clone", "-q", &remote]).arg(&work).env("GIT_TERMINAL_PROMPT", "0").output().unwrap());
    std::fs::write(work.join("README"), "hello\n").unwrap();
    let hidden = if s.sandboxed { format!("test ! -e {}\n", root.join("users.toml").display()) } else { String::new() };
    write_ci(&work, &format!("test -f README\n{hidden}echo ci-ran-ok"));
    ok(&git(&work, &["checkout", "-q", "-b", "agent/mf-1-demo"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "first"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-1-demo"]));
    let sha = ok(&git(&work, &["rev-parse", "HEAD"])).trim().to_string();

    // The gate refuses everything else the agent might push.
    refused(&git(&work, &["push", "-q", "origin", "HEAD:main"]), "agent push to main");
    refused(&git(&work, &["push", "-q", "origin", "HEAD:feature/x"]), "agent push outside agent/*");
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

    // Agents can neither approve nor merge; unapproved work cannot land.
    refused(&mf(&s, &agent, &["-R", "demo", "approve", "agent/mf-1-demo"]), "agent approving");
    refused(&mf(&s, &agent, &["-R", "demo", "merge", "agent/mf-1-demo"]), "agent merging");
    let st = json(&mf(&s, &owner, &["-R", "demo", "status", "agent/mf-1-demo", "--json"]));
    assert_eq!(st["mergeable"], false);
    assert!(st["reasons"].to_string().contains("approval"), "{st}");
    refused(&mf(&s, &owner, &["-R", "demo", "merge", "agent/mf-1-demo"]), "merging unapproved work");

    // The owner cannot push main directly either.
    let owner_remote = format!("{}/git/demo.git", s.url.replace("http://", &format!("http://alex:{owner}@")));
    refused(&git(&work, &["push", "-q", &owner_remote, "HEAD:main"]), "owner push to main");

    // Approve, then merge: main moves to exactly the approved commit.
    ok(&mf(&s, &owner, &["-R", "demo", "approve", "agent/mf-1-demo"]));
    ok(&mf(&s, &owner, &["-R", "demo", "merge", "agent/mf-1-demo"]));
    let ls = ok(&git(&work, &["ls-remote", "origin", "refs/heads/main"]));
    assert!(ls.starts_with(&sha), "main should be {sha}, got {ls}");

    // A new push is a new commit: unapproved, and here its CI fails.
    write_ci(&work, "echo failing on purpose\nexit 3");
    ok(&git(&work, &["commit", "-q", "-am", "break ci"]));
    ok(&git(&work, &["push", "-q", "origin", "agent/mf-1-demo"]));
    let w = mf(&s, &agent, &["-R", "demo", "ci", "wait", "agent/mf-1-demo", "--timeout", "60", "--json"]);
    assert!(!w.status.success());
    assert_eq!(json(&w)["ci"]["status"], "fail");
    let err = refused(&mf(&s, &owner, &["-R", "demo", "merge", "agent/mf-1-demo"]), "merging red, unapproved work");
    assert!(err.contains("CI is fail") && err.contains("no owner approval"), "{err}");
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
    // /dev/tcp is a bash feature; make the script use bash.
    let p = work.join(".ci/run");
    let body = std::fs::read_to_string(&p).unwrap().replacen("#!/bin/sh", "#!/bin/bash", 1);
    std::fs::write(&p, body).unwrap();
    ok(&git(&work, &["checkout", "-q", "-b", "probe"]));
    ok(&git(&work, &["add", "-A"]));
    ok(&git(&work, &["commit", "-q", "-m", "probe"]));
    ok(&git(&work, &["push", "-q", "origin", "probe"]));
    let w = mf(&s, &owner, &["-R", "net", "ci", "wait", "probe", "--timeout", "60", "--json"]);
    assert_eq!(json(&w)["ci"]["status"], "pass", "job could reach the network");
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
