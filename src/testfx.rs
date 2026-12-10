//! A forge on a temporary directory for unit tests that drive its parts as calls (mf-d74).

use crate::config::Principal;
use crate::forge::Forge;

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
