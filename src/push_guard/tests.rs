use super::*;

pub(crate) struct Hist {
    pub dir: tempfile::TempDir,
    pub repo: PathBuf,
    /// Old main: a - b - c_old - d_old; new main: a - b - c_new - d_new (c rewritten).
    pub b: String,
    pub c_old: String,
    pub d_old: String,
    pub d_new: String,
}

pub(crate) fn git_in(repo: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit(repo: &Path, msg: &str, parents: &[&str]) -> String {
    let blob = crate::git::write_blob(repo, msg.as_bytes()).unwrap();
    let tree = crate::git::mktree_one(repo, "f", &blob).unwrap();
    let mut args = vec!["commit-tree", &tree, "-m", msg];
    for p in parents {
        args.extend(["-p", p]);
    }
    git_in(repo, &args)
}

pub(crate) fn hist() -> Hist {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("r.git");
    assert!(std::process::Command::new("git").args(["init", "-q", "--bare"]).arg(&repo).status().unwrap().success());
    let a = commit(&repo, "a", &[]);
    let b = commit(&repo, "b", &[&a]);
    let c_old = commit(&repo, "c with target-b5a", &[&b]);
    let d_old = commit(&repo, "d", &[&c_old]);
    let c_new = commit(&repo, "c", &[&b]);
    let d_new = commit(&repo, "d", &[&c_new]);
    Hist { dir, repo, b, c_old, d_old, d_new }
}

fn root_with(h: &Hist, toml: &str, frontier: Option<&str>) -> Root {
    let mut r = Root::new(h.dir.path().join("root"));
    std::fs::create_dir_all(&r.dir).unwrap();
    r.config = r.dir.join("mf.toml");
    std::fs::write(&r.config, toml).unwrap();
    if let Some(f) = frontier {
        std::fs::write(r.dir.join("r.frontier"), f).unwrap();
    }
    r
}

#[test]
fn a_tip_descends_from_old_history_exactly_when_it_reaches_a_frontier_commit() {
    let h = hist();
    let fr = vec![h.c_old.clone()];
    let e_old = commit(&h.repo, "e on an old clone", &[&h.d_old]);
    let e_new = commit(&h.repo, "e rebased", &[&h.d_new]);
    let merged = commit(&h.repo, "new main merged into old", &[&e_old, &h.d_new]);
    let unrelated = commit(&h.repo, "dolt data", &[]);
    for (what, tip) in [("old main", &h.d_old), ("old branch", &e_old), ("new main merged into old", &merged), ("the frontier itself", &h.c_old)] {
        let got = old_history(&h.repo, &fr, std::slice::from_ref(tip)).unwrap();
        assert_eq!(got.map(|(_, f)| f), Some(h.c_old.clone()), "{what}");
    }
    for (what, tip) in [("new main", &h.d_new), ("rebased branch", &e_new), ("unchanged commit before the rewrite", &h.b), ("unrelated root", &unrelated)] {
        assert_eq!(old_history(&h.repo, &fr, std::slice::from_ref(tip)).unwrap(), None, "{what}");
    }
    // A tag of an old commit is the old commit; a tag of a tree carries no history.
    let tagged = {
        let body = format!("object {}\ntype commit\ntag v0\ntagger t <t@t> 0 +0000\n\nold\n", e_old);
        let out = std::process::Command::new("git").arg("--git-dir").arg(&h.repo).args(["hash-object", "-t", "tag", "-w", "--stdin"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
        use std::io::Write;
        let mut out = out;
        out.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
        String::from_utf8(out.wait_with_output().unwrap().stdout).unwrap().trim().to_string()
    };
    assert_eq!(old_history(&h.repo, &fr, std::slice::from_ref(&tagged)).unwrap().map(|(t, _)| t), Some(tagged.clone()));
    let tree = git_in(&h.repo, &["rev-parse", &format!("{}^{{tree}}", h.d_old)]);
    assert_eq!(old_history(&h.repo, &fr, &[tree]).unwrap(), None);
    // The old root is no frontier commit: everything descends from it.
    assert_eq!(old_history(&h.repo, &[], std::slice::from_ref(&h.d_old)).unwrap(), None, "an empty frontier is no check");
    // A frontier commit this repo doesn't hold can't be under any tip.
    assert_eq!(old_history(&h.repo, &["1".repeat(40)], std::slice::from_ref(&h.d_old)).unwrap(), None);
    // Of several tips, the one that carries it is named.
    let got = old_history(&h.repo, &fr, &[e_new.clone(), e_old.clone()]).unwrap().unwrap();
    assert_eq!(got.0, e_old);
}

#[test]
fn a_git_error_refuses_and_never_lets_through() {
    let h = hist();
    let gone = h.dir.path().join("nothing.git");
    assert!(old_history(&gone, std::slice::from_ref(&h.c_old), std::slice::from_ref(&h.d_old)).is_err());
    assert!(big_blob(&gone, std::slice::from_ref(&h.d_old), 1).is_err());
    let r = root_with(&h, "[history.r]\nfrontier_file = \"r.frontier\"\n", Some(&h.c_old));
    let ups = vec![Update { new: h.d_old.clone(), refname: "refs/heads/x".into() }];
    assert!(check(&r, &gone, "r", &ups).is_err());
}

#[test]
fn a_private_notes_ref_pointing_at_a_missing_object_does_not_break_the_big_blob_walk() {
    let h = hist();
    let bad = h.repo.join("refs/notes/mf-tmp/1-x");
    std::fs::create_dir_all(bad.parent().unwrap()).unwrap();
    std::fs::write(&bad, format!("{}\n", "1".repeat(40))).unwrap();
    let tip = commit(&h.repo, "tip", &[&h.d_new]);
    let seen = big_blob(&h.repo, std::slice::from_ref(&tip), 0).unwrap();
    assert!(seen.is_some(), "the walk still sees the new tip's blobs beside the private ref");
    // A tip that really is missing is still an error, so the push is refused.
    assert!(big_blob(&h.repo, &["2".repeat(40)], 0).is_err());
}

#[test]
fn the_frontier_is_per_repo_and_one_that_doesnt_read_refuses_only_its_repo() {
    let h = hist();
    let ups = |sha: &str| vec![Update { new: sha.into(), refname: "refs/heads/agent/x".into() }];
    // No [history] at all, or none for this repo, or an empty file: no history check.
    let r = root_with(&h, "", None);
    assert!(check(&r, &h.repo, "r", &ups(&h.d_old)).is_ok());
    let r = root_with(&h, "[history.other]\nfrontier_file = \"missing\"\n", None);
    assert!(check(&r, &h.repo, "r", &ups(&h.d_old)).is_ok(), "another repo's broken table is not this repo's");
    let r = root_with(&h, "[history.r]\nfrontier_file = \"r.frontier\"\n", Some("# written by the rewrite\n\n"));
    assert!(check(&r, &h.repo, "r", &ups(&h.d_old)).is_ok(), "an empty frontier is no check");

    let r = root_with(&h, "[history.r]\nfrontier_file = \"r.frontier\"\nmap = \"deploy/history/commit-map.txt on main\"\n", Some(&format!("{}  # c\n", h.c_old)));
    let e = check(&r, &h.repo, "r", &ups(&h.d_old)).unwrap_err();
    assert!(e.contains("before its rewrite") && e.contains(&h.c_old[..12]) && e.contains("fresh clone") && e.contains("rebase --onto") && e.contains("(deploy/history/commit-map.txt on main: old id -> new id") && !e.contains("mf package"), "{e}");
    assert!(check(&r, &h.repo, "r", &ups(&h.d_new)).is_ok());
    let del = vec![Update { new: crate::git::ZERO.into(), refname: "refs/heads/agent/x".into() }];
    assert!(check(&r, &h.repo, "r", &del).is_ok(), "deleting an old branch carries nothing");
    assert!(check_merge(&r, &h.repo, "r", "refs/heads/agent/x", &h.d_old).is_err());
    assert!(check_merge(&r, &h.repo, "r", "refs/heads/agent/x", &h.d_new).is_ok());

    for (toml, file) in [
        ("[history.r]\nfrontier_file = \"r.frontier\"\n", None),                    // missing file
        ("[history.r]\nfrontier_file = \"r.frontier\"\n", Some("not-a-sha\n")),     // garbled file
        ("[history.r]\nfrontier = \"r.frontier\"\n", Some("")),                     // unknown key
        ("[history]\nr = 1\n", None),                                               // not a table
    ] {
        let _ = std::fs::remove_file(h.dir.path().join("root/r.frontier"));
        let r = root_with(&h, toml, file);
        let e = check(&r, &h.repo, "r", &ups(&h.d_new)).unwrap_err();
        assert!(e.contains("refused until an operator fixes it"), "{toml}: {e}");
        assert!(check(&r, &h.repo, "other", &ups(&h.d_new)).is_ok(), "{toml}: other repos push on");
        assert!(check_merge(&r, &h.repo, "r", "refs/heads/agent/x", &h.d_new).is_err(), "{toml}: nor merges");
    }
}

#[test]
fn only_blobs_a_push_adds_count_against_the_limit() {
    let h = hist();
    let big = crate::git::write_blob(&h.repo, &vec![b'x'; 5000]).unwrap();
    let tree = crate::git::mktree_one(&h.repo, "huge.bin", &big).unwrap();
    let with_big = git_in(&h.repo, &["commit-tree", &tree, "-p", &h.d_new, "-m", "adds a big file"]);
    let r = root_with(&h, "[push]\nmax_blob_mb = 0.004\n", None);
    assert_eq!(max_blob_bytes(&r).unwrap(), Some(4000));
    let ups = |sha: &str, r: &str| vec![Update { new: sha.into(), refname: r.into() }];
    let e = check(&r, &h.repo, "r", &ups(&with_big, "refs/heads/agent/big")).unwrap_err();
    assert!(e.contains("huge.bin") && e.contains("0.005 MB") && e.contains("0.004 MB") && e.contains("Git LFS"), "{e}");
    assert!(check(&r, &h.repo, "r", &ups(&with_big, "refs/tags/big")).is_err(), "tags too");
    assert!(check(&r, &h.repo, "r", &ups(&with_big, "refs/dolt/data")).is_ok(), "Beads' dolt data is exempt");
    // Once a ref here holds it (main, as with dolt before mf-j9wr), a branch carrying it adds nothing.
    crate::git::update_ref(&h.repo, "refs/heads/main", &with_big, crate::git::ZERO, "t").unwrap();
    let child = commit(&h.repo, "on top", &[&with_big]);
    assert!(check(&r, &h.repo, "r", &ups(&child, "refs/heads/agent/carries")).is_ok());
    // The default is 50 MB, 0 is no limit, and a bad value is an error, not a guess.
    assert_eq!(max_blob_bytes(&root_with(&h, "", None)).unwrap(), Some(50_000_000));
    assert_eq!(max_blob_bytes(&root_with(&h, "[push]\nmax_blob_mb = 0\n", None)).unwrap(), None);
    assert!(max_blob_bytes(&root_with(&h, "[push]\nmax_blob_mb = \"big\"\n", None)).is_err());
    assert!(max_blob_bytes(&root_with(&h, "[push]\nmax_blob = 3\n", None)).is_err());
}

#[test]
fn frontier_lines_are_full_ids_or_comments() {
    let a = "a".repeat(40);
    assert_eq!(parse_frontier(&format!("# x\n{a}\n\n  {}  # sha256\n", "B".repeat(64))).unwrap(), vec![a.clone(), "b".repeat(64)]);
    assert!(parse_frontier(&a[..12]).is_err(), "a short id is never guessed at");
    assert!(parse_frontier("zz").is_err());
}

#[test]
fn main_never_merges_onto_old_history_from_a_branch_pushed_before_the_guard() {
    let f = crate::testfx::fx();
    let main = f.git(&["rev-parse", "main"]);
    // A branch already on mf whose commit the rewrite then replaced: its own commit is the frontier.
    let old = f.commit("agent/mf-1-old", Some("main"), "old");
    f.note_on(&old, "refs/heads/agent/mf-1-old", "pass", 1, "2026-12-24T10:00:00Z");
    let new = f.commit("agent/mf-1-new", Some("main"), "new");
    f.note_on(&new, "refs/heads/agent/mf-1-new", "pass", 2, "2026-12-24T10:01:00Z");
    let root = &f.forge.root;
    std::fs::write(&root.config, "[history.r]\nfrontier_file = \"r.frontier\"\n").unwrap();
    std::fs::write(root.config.parent().unwrap().join("r.frontier"), format!("{old}\n")).unwrap();
    let e = format!("{:?}", f.forge.merge(&f.owner, "r", "agent/mf-1-old").unwrap_err());
    assert!(e.contains("before its rewrite") && e.contains(&old[..12]), "{e}");
    assert_eq!(crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().as_deref(), Some(main.as_str()), "main didn't move");
    f.forge.merge(&f.owner, "r", "agent/mf-1-new").unwrap();
    // A frontier file that doesn't read holds every merge of that repo.
    std::fs::write(root.config.parent().unwrap().join("r.frontier"), "garbled\n").unwrap();
    let next = f.commit("agent/mf-1-next", Some("agent/mf-1-new"), "next");
    f.note_on(&next, "refs/heads/agent/mf-1-next", "pass", 3, "2026-12-24T10:02:00Z");
    let e = format!("{:?}", f.forge.merge(&f.owner, "r", "agent/mf-1-next").unwrap_err());
    assert!(e.contains("nothing merges until an operator fixes it"), "{e}");
}

#[test]
fn serve_installs_hooks_in_every_repo_and_one_it_cant_write_is_named_not_fatal() {
    let d = tempfile::tempdir().unwrap();
    let repos = d.path().join("repos");
    for n in ["a", "b", "c"] {
        assert!(std::process::Command::new("git").args(["init", "-q", "--bare"]).arg(repos.join(format!("{n}.git"))).status().unwrap().success());
    }
    // a: made before pre-receive (only the old hooks); b: hooks can't be written.
    crate::hooks::install(&repos.join("a.git")).unwrap();
    std::fs::remove_file(repos.join("a.git/hooks/pre-receive")).unwrap();
    std::fs::remove_dir_all(repos.join("b.git/hooks")).unwrap();
    std::fs::write(repos.join("b.git/hooks"), "not a directory").unwrap();
    let failed = crate::hooks::install_all(&repos);
    assert_eq!(failed.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["b"]);
    for n in ["a", "c"] {
        for h in ["pre-receive", "update", "post-receive"] {
            assert!(repos.join(format!("{n}.git/hooks/{h}")).exists(), "{n}: {h}");
        }
    }
}
