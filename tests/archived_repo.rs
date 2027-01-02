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

    let refused = |r: &Path, when: &str| {
        let o = push(&work, r);
        let said = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success() && said.contains("is an archived repository"), "{} {when}: {said}", r.display());
        assert_eq!(refs(&r.join("repos/old.git")), want);
    };
    refused(&root, "as registered");
    refused(&restored, "as restored");
    // Both marks came back, and each alone refuses.
    let (mark, db) = (back.join("mf-archived.json"), restored.join("mf.db"));
    let text = std::fs::read(&mark).unwrap();
    assert_eq!(text, std::fs::read(root.join("repos/old.git/mf-archived.json")).unwrap());
    std::fs::remove_file(&mark).unwrap();
    refused(&restored, "without its file");
    // The guide's step for a backup without the file: the row's marker, as sqlite3 prints it.
    let row: String = rusqlite::Connection::open(&db).unwrap().query_row("select marker from archived_repos where repo = 'old'", [], |r| r.get(0)).unwrap();
    assert_eq!(row.as_bytes(), text);
    std::fs::write(&mark, format!("{row}\n")).unwrap();
    for f in ["mf.db", "mf.db-wal", "mf.db-shm"] {
        let _ = std::fs::remove_file(restored.join(f));
    }
    assert!(!db.exists());
    refused(&restored, "with mf.db lost");

    // A mark that can't be put back stops the restore, and leaves no repository to serve.
    let bin = d.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("cp"), "#!/bin/sh\ncase \"$*\" in *archived.json*) exit 1 ;; esac\nexec /bin/cp \"$@\"\n").unwrap();
    std::fs::set_permissions(bin.join("cp"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let broken = d.path().join("broken");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let o = Command::new("sh").arg(scripts.join("restore.sh")).arg("--unverified").arg(&tarball).arg(&broken).env("MF_BIN", MF).env("PATH", path).output().unwrap();
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("could not mark old"), "{o:?}");
    assert!(!broken.join("repos").exists() && !broken.join("mf.db").exists());
}

/// `log` with one more line, chained as mf chains them.
fn logged(log: &str, event: &str) -> String {
    use sha2::Digest;
    let prev = log.lines().last().map_or("0".repeat(64), |l| hex::encode(sha2::Sha256::digest(l.as_bytes())));
    format!("{log}{{\"seq\":{},\"event\":\"{event}\",\"prev\":\"{prev}\"}}\n", log.lines().count() + 1)
}

/// Commits `log` as `repo`'s audit log on `parent`, and points `refs/mf/audit` there.
fn commit_log(repo: &Path, parent: Option<&str>, log: &str) -> String {
    let file = repo.join("log.tmp");
    std::fs::write(&file, log).unwrap();
    let blob = ok(git(repo).args(["hash-object", "-w"]).arg(&file));
    let mut mktree = git(repo).arg("mktree").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
    std::io::Write::write_all(&mut mktree.stdin.take().unwrap(), format!("100644 blob {}\taudit.jsonl\n", blob.trim()).as_bytes()).unwrap();
    let tree = String::from_utf8(mktree.wait_with_output().unwrap().stdout).unwrap();
    let mut c = git(repo);
    c.args(["commit-tree", tree.trim(), "-m", "line"]);
    if let Some(p) = parent {
        c.args(["-p", p]);
    }
    let commit = ok(&mut c).trim().to_string();
    ok(git(repo).args(["update-ref", "refs/mf/audit", &commit]));
    commit
}

/// A data root as the switch file of `mf repo register-once` finds it: a source repository, the one
/// whose audit log gets the result, and alex.
struct Once {
    d: tempfile::TempDir,
    list: String,
    /// The source's audit log and its commit, as the list has them.
    log: String,
    audit: String,
}

impl Once {
    fn new() -> Once {
        let d = tempfile::tempdir().unwrap();
        let (work, root) = (d.path().join("work"), d.path().join("root"));
        std::fs::create_dir_all(root.join("repos")).unwrap();
        ok(Command::new("git").args(["init", "-q", "-b", "main"]).arg(&work));
        ok(git(&work).args(["commit", "-q", "--allow-empty", "-m", "one"]));
        ok(git(&work).args(["update-ref", "refs/heads/agent/secret-name", "HEAD"]));
        let src = root.join("repos/src.git");
        ok(Command::new("git").args(["clone", "-q", "--mirror"]).arg(&work).arg(&src));
        let log = logged("", "merge");
        let audit = commit_log(&src, None, &log);
        let list = refs(&src);
        // mf's scratch refs are in the source and in no agreed list.
        ok(git(&src).args(["update-ref", "refs/notes/mf-tmp/x", "refs/heads/main"]));
        ok(Command::new("git").args(["init", "-q", "--bare", "-b", "main"]).arg(root.join("repos/report.git")));
        ok(Command::new(MF).args(["token", "add", "--user", "alex", "--new-person", "--role", "owner", "--root"]).arg(&root));
        Once { d, list, log, audit }
    }

    fn root(&self) -> std::path::PathBuf {
        self.d.path().join("root")
    }

    fn switch(&self, owner: &str, sha256: &str, note: &str) {
        let n = self.list.lines().count();
        let text = format!("# {note}\nname = \"old\"\nsource = \"src\"\nowner = \"{owner}\"\nreaders = [\"agent:reader\"]\nrefs_sha256 = \"{sha256}\"\nrefs = {n}\naudit = \"{}\"\nreport = \"report\"\n", self.audit);
        std::fs::write(self.d.path().join("switch.toml"), text).unwrap();
    }

    fn sha(&self) -> String {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(self.list.as_bytes()))
    }

    /// One start of mf's box. `on_git` runs in a git of the run's own, before the real one.
    fn start(&self, on_git: Option<&str>) -> Output {
        let mut c = Command::new(MF);
        c.args(["repo", "register-once", "--root"]).arg(self.root()).arg("--file").arg(self.d.path().join("switch.toml"));
        c.env("MF_TEST_REGISTER_KEEP_MIB", "0");
        if let Some(script) = on_git {
            let real = ok(Command::new("sh").args(["-c", "command -v git"]));
            let bin = self.d.path().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::write(bin.join("git"), format!("#!/bin/sh\nreal={}\n{script}\nexec \"$real\" \"$@\"\n", real.trim())).unwrap();
            std::fs::set_permissions(bin.join("git"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            c.env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()));
        }
        let out = c.output().unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(!said.contains("secret-name"), "a ref name was said: {said}");
        out
    }

    /// `<result> <step>` of each line in the report repository's audit log.
    fn lines(&self) -> Vec<String> {
        let log = ok(git(&self.root().join("repos/report.git")).args(["show", "refs/mf/audit:audit.jsonl"]));
        assert!(!log.contains("secret-name"));
        log.lines()
            .map(|l| {
                let v: serde_json::Value = serde_json::from_str(l).unwrap();
                format!("{} {}", v["result"].as_str().unwrap(), v["step"].as_str().unwrap())
            })
            .collect()
    }

    /// Nothing of a run is left over.
    fn clean(&self) -> bool {
        let hidden = std::fs::read_dir(self.root().join("repos")).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with('.'));
        !hidden && !self.root().join("register-once").exists()
    }

    fn registered(&self) -> bool {
        self.root().join("repos/old.git").exists()
    }
}

#[test]
fn a_switch_file_registers_once_and_later_starts_only_check() {
    let o = Once::new();
    assert!(o.start(None).status.success(), "no file: nothing happens");
    assert!(!o.root().join("register-once.json").exists());
    o.switch("person:alex", &o.sha(), "first");
    // The source gets a ref once it is copied: the copy is what is compared.
    let source = o.root().join("repos/src.git");
    let late = format!("case \" $* \" in *\" fsck \"*) \"$real\" --git-dir={} update-ref refs/heads/late refs/heads/main;; esac", source.display());
    // mf's audit log has moved on by a line since the list was made.
    let moved = commit_log(&source, Some(&o.audit), &logged(&o.log, "maintenance"));
    let out = o.start(Some(&late));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(o.registered() && o.clean());
    let archived = refs(&o.root().join("repos/old.git"));
    assert_eq!(archived, o.list.replace(&o.audit, &moved));
    assert_eq!(o.lines(), ["started start", "done check"]);
    // The line says what was registered.
    let log = ok(git(&o.root().join("repos/report.git")).args(["show", "refs/mf/audit:audit.jsonl"]));
    let done: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    use sha2::Digest;
    assert_eq!(done["refs_sha256"], hex::encode(sha2::Sha256::digest(archived.as_bytes())));
    assert_eq!((&done["refs"], &done["audit_commit"]), (&serde_json::json!(archived.lines().count()), &serde_json::json!(moved)));
    assert!(o.start(None).status.success());
    assert_eq!(o.lines().len(), 2, "a start that only checks adds no line");
    // A file that names another owner than the archive has is not done.
    o.switch("agent:reader", &o.sha(), "other owner");
    assert!(!o.start(None).status.success());
    assert_eq!(o.lines().last().unwrap(), "failed check");
    o.switch("person:alex", &o.sha(), "first");
    assert!(o.start(None).status.success());
    // It stops being as registered: the next start says so.
    let archive = o.root().join("repos/old.git");
    ok(git(&archive).args(["update-ref", "refs/heads/agent/more", "refs/heads/main"]));
    assert!(!o.start(None).status.success());
    assert_eq!(o.lines().last().unwrap(), "failed check");
}

#[test]
fn a_switch_file_registers_nothing_when_refs_or_owner_are_wrong_and_tries_again_only_when_changed() {
    let o = Once::new();
    o.switch("person:alex", &"0".repeat(64), "wrong digest");
    assert!(!o.start(None).status.success());
    assert!(!o.start(None).status.success(), "the second start doesn't try again");
    assert_eq!(o.lines(), ["started start", "failed refs"]);
    assert!(!o.registered() && o.clean());
    o.switch("person:nobody", &o.sha(), "missing owner");
    assert!(!o.start(None).status.success());
    assert_eq!(o.lines().last().unwrap(), "failed owner");
    assert!(!o.registered() && o.clean());
    // A change in the source before it is copied.
    o.switch("person:alex", &o.sha(), "changed source");
    let change = format!("case \" $* \" in *\" clone \"*) \"$real\" --git-dir={} update-ref refs/heads/early refs/heads/main;; esac", o.root().join("repos/src.git").display());
    assert!(!o.start(Some(&change)).status.success());
    assert_eq!(o.lines().last().unwrap(), "failed refs");
    assert!(!o.registered() && o.clean());
    let source = o.root().join("repos/src.git");
    ok(git(&source).args(["update-ref", "-d", "refs/heads/early"]));
    // An audit log that follows the agreed commit with its old line changed, and one that has the
    // old line and doesn't follow it. Each chain holds.
    let rewritten = logged(&logged("", "push"), "maintenance");
    let grown = logged(&o.log, "maintenance");
    for (parent, log, note) in [(Some(o.audit.as_str()), &rewritten, "rewritten"), (None, &grown, "replaced")] {
        commit_log(&source, parent, log);
        o.switch("person:alex", &o.sha(), note);
        assert!(!o.start(None).status.success(), "{note}");
        assert_eq!(o.lines().last().unwrap(), "failed refs", "{note}");
        assert!(!o.registered() && o.clean());
    }
}

#[test]
fn a_run_killed_while_registering_is_cleaned_up_said_and_not_tried_again_until_the_file_changes() {
    let o = Once::new();
    o.switch("person:alex", &o.sha(), "first");
    // The box dies in register-archive's fsck: its half-made copy and the scratch copy stay.
    let out = o.start(Some("case \" $* \" in *\" fsck \"*) kill -9 $PPID;; esac"));
    assert!(out.status.code().is_none(), "killed");
    assert!(!o.registered() && !o.clean());
    assert_eq!(o.lines(), ["started start"]);
    assert!(!o.start(None).status.success());
    assert_eq!(o.lines(), ["started start", "failed register"]);
    assert!(!o.registered() && o.clean());
    o.switch("person:alex", &o.sha(), "again");
    assert!(o.start(None).status.success());
    assert!(o.registered() && o.clean());
}
