//! An archived repository (mf-lmtk) with the real mf: registered from a snapshot, backed up and
//! restored whole, and refused every push by the hooks, before and after.

use std::path::Path;
use std::process::{Command, Output};

const MF: &str = env!("CARGO_BIN_EXE_mf");

fn ok(c: &mut Command) -> String {
    let o = c.output().unwrap();
    assert!(o.status.success(), "{c:?}: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

fn git(repo: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(repo).args(["-c", "user.name=t", "-c", "user.email=t@example.com"]).env("GIT_CONFIG_NOSYSTEM", "1");
    c
}

fn refs(repo: &Path) -> String {
    ok(git(repo).args(["for-each-ref", "--format=%(objectname) %(refname)"]))
}

/// A push of a new branch as mf serve runs one: the repository's hooks, with the server's environment.
fn push(from: &Path, root: &Path) -> Output {
    let to = root.join("repos/old.git");
    ok(git(&to).args(["config", "core.hooksPath"]).arg(to.join("hooks")));
    let mut c = git(from);
    c.arg("push").arg(&to).arg("main:refs/heads/agent/new");
    c.env("MF_EXE", MF).env("MF_ROOT", root).env("MF_CONFIG", root.join("mf.toml")).env("MF_ROLE", "owner").env("MF_USER", "alex").output().unwrap()
}

#[test]
fn an_archive_is_backed_up_and_restored_whole_and_stays_read_only() {
    let d = tempfile::tempdir().unwrap();
    let (work, snapshot, root) = (d.path().join("work"), d.path().join("snapshot.git"), d.path().join("root"));
    std::fs::create_dir_all(&root).unwrap();
    ok(Command::new("git").args(["init", "-q", "-b", "main"]).arg(&work));
    ok(git(&work).args(["commit", "-q", "--allow-empty", "-m", "one"]));
    for (i, r) in ["refs/heads/agent/a", "refs/mf/merged/agent/b/1", "refs/mf/archived/agent/c/2", "refs/forgejo/pull/1/head", "refs/notes/review"].iter().enumerate() {
        ok(git(&work).args(["checkout", "-q", "--detach", "main"]));
        std::fs::write(work.join("f"), format!("{i}")).unwrap();
        ok(git(&work).args(["add", "f"]));
        ok(git(&work).args(["commit", "-q", "-m", r]));
        ok(git(&work).args(["update-ref", r, "HEAD"]));
    }
    ok(git(&work).args(["tag", "-a", "v1", "-m", "one"]));
    ok(git(&work).args(["checkout", "-q", "main"]));
    ok(Command::new("git").args(["clone", "-q", "--mirror"]).arg(&work).arg(&snapshot));
    let want = refs(&snapshot);
    assert_eq!(want.lines().count(), 7);
    let list = d.path().join("refs");
    std::fs::write(&list, &want).unwrap();

    ok(Command::new(MF).args(["token", "add", "--user", "alex", "--new-person", "--role", "owner", "--root"]).arg(&root));
    ok(Command::new(MF).args(["repo", "register-archive", "old", "--owner", "person:alex", "--root"]).arg(&root).arg("--from").arg(&snapshot).arg("--refs").arg(&list));
    assert_eq!(refs(&root.join("repos/old.git")), want);

    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy");
    let (backups, restored) = (d.path().join("backups"), d.path().join("restored"));
    ok(Command::new("sh").arg(scripts.join("backup.sh")).env("MF_ROOT", &root).env("MF_BACKUP_DIR", &backups).env("MF_BACKUP_FORMAT", "gzip").env("MF", MF).env_remove("MF_BACKUP_DEST"));
    let tarball = std::fs::read_dir(&backups).unwrap().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "gz")).unwrap();
    ok(Command::new("sh").arg(scripts.join("restore.sh")).arg("--unverified").arg(&tarball).arg(&restored).env("MF_BIN", MF));
    let back = restored.join("repos/old.git");
    assert_eq!(refs(&back), want);
    assert_eq!(ok(git(&back).args(["symbolic-ref", "HEAD"])).trim(), "refs/heads/main");
    ok(git(&back).args(["fsck", "--full", "--no-dangling"]));

    for r in [&root, &restored] {
        let o = push(&work, r);
        let said = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success() && said.contains("is an archived repository"), "{}: {said}", r.display());
        assert_eq!(refs(&r.join("repos/old.git")), want);
    }
}
