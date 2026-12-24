//! The pre-receive push guard (mf-eh3u.2) through real `git push`es: the hooks `mf hook install`
//! writes, run by git's receive-pack as mf serve runs it (MF_EXE, MF_ROOT, MF_CONFIG, MF_ROLE).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const MF: &str = env!("CARGO_BIN_EXE_mf");

struct Forge {
    _dir: tempfile::TempDir,
    root: PathBuf,
    bare: PathBuf,
    /// A clone from before the rewrite: its main is old main.
    old: PathBuf,
    old_main: String,
    new_main: String,
    frontier: String,
    /// The old root: unchanged, shared by both histories.
    root_commit: String,
    mf_exe: PathBuf,
}

fn git(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap()
}

fn ok(o: Output) -> String {
    assert!(o.status.success(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn commit(dir: &Path, file: &str, body: &[u8], msg: &str) -> String {
    std::fs::write(dir.join(file), body).unwrap();
    ok(git(dir, &["add", file]));
    ok(git(dir, &["commit", "-q", "-m", msg]));
    ok(git(dir, &["rev-parse", "HEAD"]))
}

/// A forge whose repo `r` was rewritten: old main a-b-c(adds target/)-d, new main a-b-c'-d'.
fn forge(config: &str) -> Forge {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let bare = root.join("repos/r.git");
    std::fs::create_dir_all(&bare).unwrap();
    ok(git(&bare, &["init", "-q", "--bare", "-b", "main"]));
    let old = dir.path().join("old");
    ok(git(dir.path(), &["init", "-q", "-b", "main", old.to_str().unwrap()]));
    let root_commit = commit(&old, "a", b"a", "a");
    let b = commit(&old, "b", b"b", "b");
    std::fs::create_dir_all(old.join("target")).unwrap();
    commit(&old, "target/junk", b"build output", "c, with target/");
    let frontier = ok(git(&old, &["rev-parse", "HEAD"]));
    let old_main = commit(&old, "d", b"d", "d");
    // The rewrite: c and d again without target/.
    let new = dir.path().join("new");
    ok(git(dir.path(), &["clone", "-q", old.to_str().unwrap(), new.to_str().unwrap()]));
    ok(git(&new, &["reset", "-q", "--hard", &b]));
    commit(&new, "d", b"d", "c");
    let new_main = ok(git(&new, &["rev-parse", "HEAD"]));
    ok(git(&new, &["push", "-q", bare.to_str().unwrap(), "main:main"]));
    // The server keeps old history only in an archive ref, as the switch does.
    ok(git(&old, &["push", "-q", bare.to_str().unwrap(), &format!("{old_main}:refs/heads/archive/pre-rewrite")]));
    // The old clone has seen new main too (a fetch after the switch), so it can push either.
    ok(git(&old, &["fetch", "-q", bare.to_str().unwrap(), "main:refs/remotes/new/main"]));
    let status = Command::new(MF).args(["hook", "install"]).arg(&bare).status().unwrap();
    assert!(status.success());
    // The hooks directory is named in the repo's own config, as a system config that turns hooks off
    // (CI's image sets core.hooksPath=/dev/null) must not win: GIT_CONFIG_COUNT in the pusher's
    // environment doesn't reach receive-pack of a local push, this does.
    ok(Command::new("git").arg("--git-dir").arg(&bare).args(["config", "core.hooksPath"]).arg(bare.join("hooks")).output().unwrap());
    std::fs::write(root.join("r.frontier"), format!("# old commits whose id changed while their parents kept theirs\n{frontier}\n")).unwrap();
    std::fs::write(root.join("mf.toml"), config).unwrap();
    Forge { _dir: dir, root, bare, old, old_main, new_main, frontier, root_commit, mf_exe: PathBuf::from(MF) }
}

const GUARDED: &str = "[history.r]\nfrontier_file = \"r.frontier\"\nmap = \"r/history-map 1\"\n";

impl Forge {
    /// `git push` from `from`, as through mf serve: hooks from the repo's own hooks directory (its core.hooksPath, see `forge`).
    fn push(&self, from: &Path, args: &[&str]) -> Output {
        let mut c = Command::new("git");
        c.arg("-C").arg(from).arg("push").arg(&self.bare).args(args);
        c.env("MF_EXE", &self.mf_exe).env("MF_ROOT", &self.root).env("MF_CONFIG", self.root.join("mf.toml")).env("MF_ROLE", "owner").env("MF_USER", "alex");
        c.env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t");
        c.output().unwrap()
    }
    fn has(&self, sha: &str) -> bool {
        Command::new("git").arg("--git-dir").arg(&self.bare).args(["cat-file", "-e", sha]).status().unwrap().success()
    }
    fn refs(&self) -> String {
        ok(Command::new("git").arg("--git-dir").arg(&self.bare).args(["for-each-ref", "--format=%(refname) %(objectname)"]).output().unwrap())
    }
}

fn refused(o: &Output, why: &str) -> String {
    let err = String::from_utf8_lossy(&o.stderr).to_string();
    assert!(!o.status.success() && err.contains(why), "wanted a refusal saying {why:?}:\n{err}");
    err
}

fn passed(o: &Output) {
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

#[test]
fn old_history_is_refused_on_every_ref_and_new_history_passes() {
    let f = forge(GUARDED);
    let before = f.refs();
    // An old clone's work: a branch, a tag, Beads' refs, and a merge of new main into old.
    ok(git(&f.old, &["checkout", "-q", "-b", "agent/old-work"]));
    let work = commit(&f.old, "w", b"work", "work on old main");
    for (what, spec) in [("a branch", "agent/old-work:refs/heads/agent/old-work".to_string()), ("a tag", format!("{work}:refs/tags/old-tag")), ("refs/dolt", format!("{work}:refs/dolt/data"))] {
        let o = f.push(&f.old, &[&spec]);
        let e = refused(&o, "before its rewrite");
        assert!(e.contains(&f.frontier[..12]) && e.contains("fresh clone") && e.contains("rebase --onto") && e.contains("r/history-map 1"), "{what}: {e}");
        assert!(!f.has(&work), "{what}: a refused push leaves nothing behind (quarantine)");
    }
    ok(git(&f.old, &["merge", "-q", "--no-edit", "--allow-unrelated-histories", "-s", "ours", "new/main"]));
    refused(&f.push(&f.old, &["agent/old-work:refs/heads/agent/merged"]), "before its rewrite");
    // The same with new main as the first parent (test-guard.sh's "old main merged into new main").
    let tree = ok(git(&f.old, &["rev-parse", "new/main^{tree}"]));
    let into_new = ok(git(&f.old, &["commit-tree", &tree, "-p", &f.new_main, "-p", &f.old_main, "-m", "old main merged into new"]));
    refused(&f.push(&f.old, &[&format!("{into_new}:refs/heads/agent/merged2")]), "before its rewrite");
    // One old ref in a push refuses all of it.
    ok(git(&f.old, &["branch", "-q", "agent/new-too", "new/main"]));
    refused(&f.push(&f.old, &["agent/new-too:refs/heads/agent/new-too", "agent/old-work:refs/heads/agent/old-too"]), "before its rewrite");
    assert_eq!(f.refs(), before, "nothing landed");

    // A fresh clone's branch, a branch rebased onto new main, a deletion: pass.
    ok(git(&f.old, &["checkout", "-q", "agent/new-too"]));
    let fresh = commit(&f.old, "n", b"new work", "new work");
    passed(&f.push(&f.old, &["agent/new-too:refs/heads/agent/new"]));
    assert!(f.has(&fresh));
    ok(git(&f.old, &["checkout", "-q", "-b", "agent/rebased", &work]));
    ok(git(&f.old, &["rebase", "-q", "--onto", &f.new_main, &f.old_main]));
    passed(&f.push(&f.old, &["agent/rebased:refs/heads/agent/rebased"]));
    passed(&f.push(&f.old, &[&format!("{}:refs/tags/new-tag", f.new_main)]));
    // A commit on the old root, which the rewrite kept: never refused (we never test for the root).
    let tree = ok(git(&f.old, &["rev-parse", &format!("{}^{{tree}}", f.root_commit)]));
    let on_root = ok(git(&f.old, &["commit-tree", &tree, "-p", &f.root_commit, "-m", "on the old root"]));
    passed(&f.push(&f.old, &[&format!("{on_root}:refs/heads/agent/on-root")]));
    passed(&f.push(&f.old, &[":refs/heads/agent/new"]));
    // mf's own refs never come by push, and the update hook still refuses them.
    refused(&f.push(&f.old, &[&format!("{}:refs/mf/audit", f.new_main)]), "microforge's own refs");
    // The archive of old history the switch keeps is deleted like any branch.
    passed(&f.push(&f.old, &[":refs/heads/archive/pre-rewrite"]));
}

#[test]
fn a_guard_that_doesnt_read_refuses_that_repo_and_says_so() {
    let f = forge(GUARDED);
    std::fs::write(f.root.join("r.frontier"), "not a commit\n").unwrap();
    let o = f.push(&f.old, &[&format!("{}:refs/heads/agent/x", f.new_main)]);
    let e = refused(&o, "refused until an operator fixes it");
    assert!(e.contains("line 1"), "{e}");
    std::fs::remove_file(f.root.join("r.frontier")).unwrap();
    refused(&f.push(&f.old, &[&format!("{}:refs/heads/agent/x", f.new_main)]), "r.frontier");
    // An empty one is no history guard: what goes live first.
    std::fs::write(f.root.join("r.frontier"), "").unwrap();
    passed(&f.push(&f.old, &[&format!("{}:refs/heads/agent/old", f.old_main)]));
}

#[test]
fn a_push_may_not_add_a_blob_over_the_limit_but_may_carry_one_already_here() {
    let f = forge("[push]\nmax_blob_mb = 0.01\n");
    ok(git(&f.old, &["checkout", "-q", "-b", "agent/big", &f.new_main]));
    let big = commit(&f.old, "big.bin", &vec![7u8; 20_000], "a 20 kB file");
    let e = refused(&f.push(&f.old, &["agent/big:refs/heads/agent/big"]), "over this forge's 0.01 MB limit");
    assert!(e.contains("big.bin") && e.contains("Git LFS"), "{e}");
    assert!(!f.has(&big));
    // Once main holds it (as main held dolt until mf-j9wr), a branch that carries it pushes:
    // landed with the limit off, then main moved there as `mf merge` would.
    std::fs::write(f.root.join("mf.toml"), "[push]\nmax_blob_mb = 0\n").unwrap();
    passed(&f.push(&f.old, &["agent/big:refs/heads/agent/big"]));
    ok(Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", "refs/heads/main", &big, &f.new_main]).output().unwrap());
    std::fs::write(f.root.join("mf.toml"), "[push]\nmax_blob_mb = 0.01\n").unwrap();
    let on_top = commit(&f.old, "small", b"small", "small change on a branch that carries big.bin");
    passed(&f.push(&f.old, &[&format!("{on_top}:refs/heads/agent/carries")]));
    ok(git(&f.old, &["checkout", "-q", "-b", "agent/fresh", &big]));
    passed(&f.push(&f.old, &["agent/fresh:refs/heads/agent/fresh"]));
}

#[test]
fn an_older_mf_without_pre_receive_lets_the_push_on_to_its_update_hook() {
    // A deploy rolled back: the new stub is in place, MF_EXE is an mf that has no `hook
    // pre-receive`. That mf answers clap's usage error, as this one does for a hook it lacks.
    let unknown = Command::new(MF).args(["hook", "no-such-hook"]).output().unwrap();
    assert_eq!(unknown.status.code(), Some(2), "clap's usage error is 2: {}", String::from_utf8_lossy(&unknown.stderr));
    let mut f = forge(GUARDED);
    let old_mf = f.root.join("old-mf");
    std::fs::write(&old_mf, format!("#!/bin/sh\n# an mf from before pre-receive\nif [ \"$1 $2\" = \"hook pre-receive\" ]; then exec '{MF}' hook no-such-hook; fi\nexec '{MF}' \"$@\"\n")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&old_mf, std::fs::Permissions::from_mode(0o755)).unwrap();
    f.mf_exe = old_mf;
    let o = f.push(&f.old, &[&format!("{}:refs/heads/agent/x", f.new_main)]);
    passed(&o);
    assert!(String::from_utf8_lossy(&o.stderr).contains("no pre-receive check"), "and says so");
    // Its update hook still refuses what it always did.
    let tree = ok(git(&f.old, &["rev-parse", "new/main^{tree}"]));
    let next = ok(git(&f.old, &["commit-tree", &tree, "-p", &f.new_main, "-m", "next"]));
    refused(&f.push(&f.old, &[&format!("{next}:refs/heads/main")]), "main moves only through `mf merge`");
    // A missing or crashing mf is no older mf: refused.
    f.mf_exe = f.root.join("not-there");
    assert!(!f.push(&f.old, &[&format!("{}:refs/heads/agent/y", f.new_main)]).status.success());
}

#[test]
fn hook_install_is_idempotent_and_writes_pre_receive() {
    let f = forge("");
    let hooks = f.bare.join("hooks");
    let pre = std::fs::read_to_string(hooks.join("pre-receive")).unwrap();
    assert!(pre.contains("hook pre-receive"));
    assert!(Command::new(MF).args(["hook", "install"]).arg(&f.bare).status().unwrap().success());
    assert_eq!(std::fs::read_to_string(hooks.join("pre-receive")).unwrap(), pre);
    let leftovers: Vec<_> = std::fs::read_dir(&hooks).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with('.')).collect();
    assert!(leftovers.is_empty());
}
