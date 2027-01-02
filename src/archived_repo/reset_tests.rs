use super::*;
use crate::archived_repo::{Register, register};
use crate::testfx::{Fx, fx};
use std::process::Command;

fn git(repo: &Path, args: &[&str]) -> String {
    let o = Command::new("git").arg("--git-dir").arg(repo).args(["-c", "user.name=a", "-c", "user.email=a@example.com"]).args(args).output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap().trim().to_string()
}

/// Repo "r" with old history and another root beside it, a prepared branch with a new root, main's
/// files and CI passed, an archive of it all, a report repository and the history guard.
struct Case {
    f: Fx,
    root: Root,
    old: String,
    tip: String,
    new_root: String,
    old_roots: Vec<String>,
}

impl Drop for Case {
    /// The kept repository is read only, which would leave the temporary directory behind.
    fn drop(&mut self) {
        if self.kept().is_dir() {
            let _ = set_writable(&self.kept(), true);
        }
    }
}

fn case() -> Case {
    case_of(|_| {})
}

/// [`case`], with `before` done first: the archive holds what it did.
fn case_of(before: impl FnOnce(&Case)) -> Case {
    let f = fx();
    f.commit_file("main", Some("main"), "a", "one");
    let old = f.commit_file("main", Some("main"), "b", "two");
    let tree = |c: &str| git(&f.bare, &["rev-parse", &format!("{c}^{{tree}}")]);
    let orphan = git(&f.bare, &["commit-tree", &tree(&old), "-m", "a picture"]);
    git(&f.bare, &["update-ref", "refs/mf/archived/agent/p/1", &orphan]);
    let new_root = git(&f.bare, &["commit-tree", &tree(&format!("{old}~1")), "-m", "public"]);
    let tip = git(&f.bare, &["commit-tree", &tree(&old), "-p", &new_root, "-m", "since"]);
    git(&f.bare, &["update-ref", "refs/heads/agent/public", &tip]);
    note(&f.bare, &tip, "pass");
    let old_roots = git(&f.bare, &["rev-list", "--max-parents=0", &old, &orphan]).lines().map(str::to_string).collect();
    f.forge.repo_create(&f.owner, "tools").unwrap();
    let mut root = Root::new(f.forge.root.dir.clone());
    root.config = f.d.path().join("conf/mf.toml");
    std::fs::create_dir_all(root.config.parent().unwrap()).unwrap();
    let c = Case { f, root, old, tip, new_root, old_roots };
    std::fs::write(&c.root.config, "[history.r]\nfrontier_file = \"r.frontier\"\n").unwrap();
    c.guard(&c.old_roots);
    before(&c);
    c.archive();
    c
}

fn note(repo: &Path, sha: &str, status: &str) {
    let note = serde_json::json!({ "status": status, "run": 1, "sha": sha, "ref": "refs/heads/agent/public", "started": "", "log": "" });
    crate::git::note_write(repo, CI_NOTES, sha, &note.to_string()).unwrap();
}

impl Case {
    fn guard(&self, roots: &[String]) {
        std::fs::write(self.root.config.with_file_name("r.frontier"), format!("# old roots\n{}\n", roots.join("\n"))).unwrap();
    }

    fn archive(&self) {
        let from = self.f.d.path().join("snapshot.git");
        let o = Command::new("git").args(["clone", "-q", "--mirror"]).arg(&self.f.bare).arg(&from).output().unwrap();
        assert!(o.status.success());
        let refs = self.f.d.path().join("refs.txt");
        std::fs::write(&refs, list_of(&from).unwrap()).unwrap();
        register(&self.root, &Register { name: "r-legacy", from: &from, refs: &refs, owner: "person:alex", readers: &[] }).unwrap();
    }

    fn switch(&self, text: &str) -> PathBuf {
        let file = self.f.d.path().join("reset-once.toml");
        std::fs::write(&file, text).unwrap();
        file
    }

    fn reset(&self) -> PathBuf {
        let Case { old, tip, new_root, .. } = self;
        self.switch(&format!("action = \"reset\"\nrepo = \"r\"\nreport = \"tools\"\narchive = \"r-legacy\"\nold = \"{old}\"\ntip = \"{tip}\"\nroot = \"{new_root}\"\n"))
    }

    fn back(&self) -> PathBuf {
        self.switch("action = \"back\"\nrepo = \"r\"\nreport = \"tools\"\n")
    }

    fn main(&self) -> String {
        git(&self.f.bare, &["rev-parse", MAIN])
    }

    fn kept(&self) -> PathBuf {
        self.root.dir.join("archive/r-old.git")
    }

    fn owners(&self) -> i64 {
        crate::store::open(&self.root.dir).unwrap().query_row("SELECT COUNT(*) FROM branch_owner", [], |r| r.get(0)).unwrap()
    }

    fn own(&self, repo: &str) {
        let c = crate::store::open(&self.root.dir).unwrap();
        c.execute("INSERT INTO branch_owner (repo, git_ref, actor) VALUES (?1, 'refs/heads/agent/x', 'a')", [repo]).unwrap();
    }

    fn resets_logged(&self) -> usize {
        git(&self.f.bare, &["cat-file", "blob", "refs/mf/audit:audit.jsonl"]).matches("history_reset").count()
    }
}

#[test]
fn a_reset_leaves_only_the_new_history_and_back_returns_the_old() {
    let c = case();
    c.own("r");
    c.own("other");
    let before = list_of(&c.f.bare).unwrap();
    let file = c.reset();
    run(&c.root, &file).unwrap();

    assert_eq!(c.main(), c.tip);
    let refs: Vec<String> = list_of(&c.f.bare).unwrap().lines().map(|l| l.split_once(' ').unwrap().1.to_string()).collect();
    assert_eq!(refs, [MAIN, "refs/mf/audit", "refs/mf/reviews-migrated", CI_NOTES]);
    let old = Command::new("git").arg("--git-dir").arg(&c.f.bare).args(["cat-file", "-e", &c.old]).status().unwrap();
    assert!(!old.success(), "the old commits are not in the new repository");
    assert_eq!(list_of(&c.kept()).unwrap(), before);
    assert_eq!((c.owners(), c.resets_logged()), (1, 1), "only r's rows go");
    // The guard now stands between an old clone and the new repository.
    assert!(crate::push_guard::old_history(&c.kept(), &c.old_roots, std::slice::from_ref(&c.old)).unwrap().is_some());
    run(&c.root, &file).unwrap();
    assert_eq!(c.resets_logged(), 1);

    // Back is refused while the guard is on, then done.
    let file = c.back();
    assert!(run(&c.root, &file).is_err());
    assert_eq!(c.main(), c.tip);
    c.guard(&[]);
    std::fs::write(&file, format!("{}# again\n", std::fs::read_to_string(&file).unwrap())).unwrap();
    run(&c.root, &file).unwrap();
    assert_eq!(c.main(), c.old);
    assert_eq!(list_of(&c.f.bare).unwrap(), before);
    assert!(!c.kept().exists());
}

/// Installations roll back to builds of the old history: packages are no part of the repository.
#[test]
fn packages_keep_their_versions_and_pins_through_a_reset_and_the_upkeep_after_it() {
    let c = case();
    let forge = &c.f.forge;
    let upload = |version: &str, commit: &str| {
        forge.package_upload_meta(&c.f.owner, "r", "app-main", version, "app", &mut version.as_bytes(), None, Some(commit), None).unwrap();
    };
    for v in ["v1", "v2", "v3"] {
        upload(v, &c.old);
    }
    forge.package_pin(&c.f.owner, "r", "app-main", "v1").unwrap();
    run(&c.root, &c.reset()).unwrap();
    upload("v4", &c.tip);
    let keep = crate::retention::RetentionConfig { log_days: 7, versions: 2, fetch_days: 30 };
    crate::retention::run_once(forge, &keep, std::time::SystemTime::now()).unwrap();
    let left: Vec<String> = forge.package_versions("r", "app-main").unwrap().into_iter().map(|v| v.version).collect();
    assert_eq!(left, ["v4", "v3", "v1"], "the newest two and the pinned one, whichever history built it");
    let pins: Vec<String> = forge.package_pins("r").unwrap().into_iter().map(|p| p.version).collect();
    assert_eq!(pins, ["v1"]);
}

#[test]
fn an_unmet_condition_changes_nothing() {
    type Spoil = fn(&mut Case);
    let cases: &[(&str, Spoil)] = &[
        ("main", |c| c.old = c.tip.clone()),
        ("target", |c| c.new_root = c.tip.clone()),
        ("target", |c| {
            // The new root's files are not main's.
            c.tip = c.new_root.clone();
        }),
        ("ci", |c| note(&c.f.bare, &c.tip, "fail")),
        ("archive", |c| {
            git(&c.f.bare, &["update-ref", "refs/heads/agent/later", &c.old]);
        }),
        ("archive", |c| {
            let archive = c.root.repo_path("r-legacy").unwrap();
            let refs = list_of(&archive).unwrap();
            // Remove an object from the copy, not from the source. Its ref digest still agrees.
            std::fs::remove_file(archive.join("objects").join(&c.old[..2]).join(&c.old[2..])).unwrap();
            assert_eq!(list_of(&archive).unwrap(), refs);
            assert!(check(&c.root).unwrap()["r-legacy"].is_ok());
        }),
        ("idle", |c| {
            let db = crate::store::open(&c.root.dir).unwrap();
            db.execute("INSERT INTO spool (repo, git_ref, sha, pushed_by, added) VALUES ('r', 'refs/heads/main', 'x', 'a', '')", []).unwrap();
        }),
        ("frontier", |c| c.guard(&c.old_roots[..1])),
        ("frontier", |c| {
            let mut roots = c.old_roots.clone();
            roots.push(c.old.clone());
            c.guard(&roots);
        }),
        ("frontier", |c| {
            let mut roots = c.old_roots.clone();
            roots.push(c.new_root.clone());
            c.guard(&roots);
        }),
    ];
    for (step, spoil) in cases {
        let mut c = case();
        spoil(&mut c);
        let before = list_of(&c.f.bare).unwrap();
        let err = run(&c.root, &c.reset()).unwrap_err().to_string();
        assert!(err.ends_with(&format!("at step {step}")), "{step}: {err}");
        assert_eq!(list_of(&c.f.bare).unwrap(), before, "{step}");
        assert!(!c.kept().exists(), "{step}");
    }
}

#[test]
fn the_old_mains_ci_result_counts_for_the_same_files_only_when_named() {
    let with = |c: &Case, from: &str| {
        let file = c.reset();
        c.switch(&format!("{}ci_from = \"{from}\"\n", std::fs::read_to_string(file).unwrap()))
    };
    let refused = |c: &Case, file: PathBuf| {
        assert!(run(&c.root, &file).unwrap_err().to_string().ends_with("at step ci"));
        assert!(!c.kept().exists());
    };
    // The old main has no passing run, or ci_from names another commit, or the new run goes on.
    for (old_note, tip_note, from_old) in [(None, "fail", true), (Some("fail"), "fail", true), (Some("pass"), "fail", false), (Some("pass"), "running", true)] {
        let c = case_of(|c| {
            note(&c.f.bare, &c.tip, tip_note);
            if let Some(status) = old_note {
                note(&c.f.bare, &c.old, status);
            }
        });
        let file = with(&c, if from_old { &c.old } else { &c.new_root });
        refused(&c, file);
    }

    let c = case_of(|c| {
        note(&c.f.bare, &c.tip, "fail");
        note(&c.f.bare, &c.old, "pass");
    });
    run(&c.root, &with(&c, &c.old)).unwrap();
    let said: CiNote = serde_json::from_str(&crate::git::note_show(&c.f.bare, CI_NOTES, &c.tip).unwrap().unwrap()).unwrap();
    assert_eq!((said.status.as_str(), said.sha.as_str(), said.git_ref.as_str()), ("pass", c.tip.as_str(), MAIN));
    assert!(said.summary.unwrap().ends_with("the same tree (the run on this commit ended fail)"));
}

#[test]
fn the_prepared_branch_cannot_reclassify_an_old_root_as_new() {
    let c = case();
    let old_root = git(&c.f.bare, &["rev-list", "--max-parents=0", MAIN]);
    let tip = git(&c.f.bare, &["commit-tree", &format!("{}^{{tree}}", c.old), "-p", &old_root, "-m", "not a rewrite"]);
    let branch = "refs/heads/agent/public";
    git(&c.f.bare, &["update-ref", branch, &tip]);
    c.guard(&c.old_roots.iter().filter(|r| *r != &old_root).cloned().collect::<Vec<_>>());
    let refs = list_of(&c.f.bare).unwrap();
    let err = guard_covers(&c.root, "r", &c.f.bare, &refs, &old_root, branch).unwrap_err();
    assert_eq!(err.to_string(), "the replacement root is in the old history");
}

#[test]
fn waiting_to_merge_when_green_is_not_idle() {
    let c = case();
    let db = crate::store::open(&c.root.dir).unwrap();
    db.execute("CREATE TABLE IF NOT EXISTS when_green (repo TEXT, git_ref TEXT, sha TEXT, by TEXT, at TEXT)", []).unwrap();
    db.execute("INSERT INTO when_green (repo, git_ref, sha, by, at) VALUES ('r', 'refs/heads/agent/public', ?1, 'a', '')", [&c.tip]).unwrap();
    let before = list_of(&c.f.bare).unwrap();
    assert!(run(&c.root, &c.reset()).unwrap_err().to_string().ends_with("at step idle"));
    assert_eq!(list_of(&c.f.bare).unwrap(), before);
    assert_eq!(db.query_row("SELECT sha FROM when_green WHERE repo = 'r'", [], |r| r.get::<_, String>(0)).unwrap(), c.tip);
    assert!(!c.kept().exists());
}

/// A runner job of `repo` in `state`, last heard of `ago` seconds ago.
fn runner_job(c: &Case, id: i64, repo: &str, state: &str, ago: i64, timeout_s: i64) {
    let seen = chrono::Utc::now().timestamp() - ago;
    crate::store::open(&c.root.dir).unwrap().execute(
        "INSERT INTO remote_jobs (id, profile, repo, sha, git_ref, job, run, script, env, timeout_s, log, state, claimed_by, claimed_at, beat, created)
         VALUES (?1, 'host', ?2, ?3, 'refs/heads/main', 'e2e/e2e', 1, 'true', '{}', ?4, '/nonexistent', ?5, 'runner.host', ?6, ?6, ?6)",
        rusqlite::params![id, repo, c.old, timeout_s, state, seen],
    ).unwrap();
}

fn jobs(c: &Case) -> Vec<(i64, String)> {
    let db = crate::store::open(&c.root.dir).unwrap();
    db.prepare("SELECT id, state FROM remote_jobs ORDER BY id").unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap()
}

const DAYS: i64 = 12 * 24 * 3600;

fn with_dead(c: &Case, ids: &str) -> PathBuf {
    let file = c.reset();
    c.switch(&format!("{}dead_jobs = [{ids}]\n", std::fs::read_to_string(file).unwrap()))
}

#[test]
fn dead_runner_jobs_named_in_the_file_are_passed_over_and_come_back() {
    let c = case();
    for id in [699, 700, 701] {
        runner_job(&c, id, "r", "claimed", DAYS, 3600);
    }
    let dead: Vec<_> = jobs(&c);
    // Without the list the check is as strict as ever.
    assert!(run(&c.root, &c.reset()).unwrap_err().to_string().ends_with("at step idle"));
    run(&c.root, &with_dead(&c, "699, 700, 701")).unwrap();
    assert_eq!(c.main(), c.tip);
    assert!(jobs(&c).is_empty(), "the swap takes the repository's rows along");

    c.guard(&[]);
    run(&c.root, &c.back()).unwrap();
    assert_eq!(c.main(), c.old);
    assert_eq!(jobs(&c), dead);
}

#[test]
fn a_named_job_that_may_live_or_any_other_open_job_refuses_the_reset() {
    type Spoil = fn(&Case);
    let cases: &[(&str, Spoil)] = &[
        ("missing", |_| {}),
        ("alive", |c| runner_job(c, 701, "r", "claimed", 60, 3600)),
        ("within its own time", |c| runner_job(c, 701, "r", "claimed", 2 * DEAD_AFTER, 3 * DEAD_AFTER)),
        ("old claim, started a minute ago", |c| {
            runner_job(c, 701, "r", "claimed", DAYS, 3600);
            let db = crate::store::open(&c.root.dir).unwrap();
            db.execute("UPDATE remote_jobs SET started = ?1 WHERE id = 701", [chrono::Utc::now().timestamp() - 60]).unwrap();
        }),
        ("queued", |c| runner_job(c, 701, "r", "queued", DAYS, 3600)),
        ("done", |c| runner_job(c, 701, "r", "done", DAYS, 3600)),
        ("another repository's", |c| runner_job(c, 701, "other", "claimed", DAYS, 3600)),
        ("a fourth, not named", |c| {
            runner_job(c, 701, "r", "claimed", DAYS, 3600);
            runner_job(c, 702, "r", "claimed", DAYS, 3600);
        }),
    ];
    for (what, spoil) in cases {
        let c = case();
        runner_job(&c, 699, "r", "claimed", DAYS, 3600);
        runner_job(&c, 700, "r", "claimed", DAYS, 3600);
        spoil(&c);
        let (before, rows) = (list_of(&c.f.bare).unwrap(), jobs(&c));
        let err = run(&c.root, &with_dead(&c, "699, 700, 701")).unwrap_err().to_string();
        assert!(err.ends_with("at step idle"), "{what}: {err}");
        assert_eq!((list_of(&c.f.bare).unwrap(), jobs(&c)), (before, rows), "{what}");
        assert!(!c.kept().exists(), "{what}");
    }
}

fn caller(c: &Case, repo: &str, principal: &str) {
    crate::store::open(&c.root.dir).unwrap().execute(
        "INSERT INTO branch_callers (repo, git_ref, role, principal, session, at) VALUES (?1, 'refs/heads/agent/x', 'developer', ?2, 's', '')",
        [repo, principal],
    ).unwrap();
}

fn callers(c: &Case) -> Vec<(String, String)> {
    let db = crate::store::open(&c.root.dir).unwrap();
    db.prepare("SELECT repo, principal FROM branch_callers ORDER BY repo").unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap()
}

#[test]
fn both_transitions_recover_from_the_rename_and_database_boundaries_without_the_switch() {
    for cut in 0..4 {
        let c = case();
        let before = list_of(&c.f.bare).unwrap();
        c.own("r");
        caller(&c, "r", "old-developer");
        caller(&c, "other", "other-developer");
        let switch: Switch = toml::from_str(&std::fs::read_to_string(c.reset()).unwrap()).unwrap();
        let mut state = State { file: "0".repeat(64), repo: "r".into(), report: "tools".into(), old: c.old.clone(), tip: c.tip.clone(), result: "running".into(), ..State::default() };
        let r = prepare_forward(&c.root, &switch, &mut state).unwrap();
        if cut >= 1 {
            rename_repo(&c.f.bare, &c.kept()).unwrap();
        }
        if cut >= 2 {
            if cut == 2 {
                // The rename syscall returned, but neither affected parent has been synced.
                std::fs::rename(staged(&c.root, &r), &c.f.bare).unwrap();
            } else {
                rename_repo(&staged(&c.root, &r), &c.f.bare).unwrap();
            }
        }
        if cut >= 3 {
            db::finish(&c.root.dir, &r).unwrap();
            // The DB commit already happened. A second application would lose this row.
            caller(&c, "r", "after-reset-db");
        }
        on_start(&c.root, None).unwrap();
        assert_eq!(c.main(), c.tip, "cut {cut}");
        assert_eq!(list_of(&c.kept()).unwrap(), before);
        assert_eq!(c.owners(), 0);
        let other = ("other".into(), "other-developer".into());
        let new = ("r".into(), "after-reset-db".into());
        if cut < 3 {
            assert_eq!(callers(&c).as_slice(), std::slice::from_ref(&other));
            caller(&c, "r", "after-reset-db");
        }
        on_start(&c.root, None).unwrap();
        assert_eq!(callers(&c), [other.clone(), new]);
        assert_eq!(c.resets_logged(), 1);

        c.guard(&[]);
        let mut state = State { file: "1".repeat(64), action: Action::Back, repo: "r".into(), report: "tools".into(), result: "running".into(), ..State::default() };
        let r = prepare_back(&c.root, &mut state).unwrap();
        if cut >= 1 {
            rename_repo(&c.f.bare, &aside(&c.root, &r)).unwrap();
        }
        if cut >= 2 {
            set_writable(&c.kept(), true).unwrap();
            if cut == 2 {
                std::fs::rename(c.kept(), &c.f.bare).unwrap();
            } else {
                rename_repo(&c.kept(), &c.f.bare).unwrap();
            }
        }
        if cut >= 3 {
            db::finish(&c.root.dir, &r).unwrap();
            crate::store::open(&c.root.dir).unwrap().execute("UPDATE branch_callers SET principal = 'after-back-db' WHERE repo = 'r'", []).unwrap();
        }
        for _ in 0..2 {
            on_start(&c.root, None).unwrap();
            assert_eq!(list_of(&c.f.bare).unwrap(), before, "cut {cut}");
            assert_eq!(c.owners(), 1);
            let principal = if cut < 3 { "old-developer" } else { "after-back-db" };
            assert_eq!(callers(&c), [other.clone(), ("r".into(), principal.into())]);
            assert!(!c.kept().exists());
        }
    }
}

#[test]
fn a_wrong_repository_in_a_pending_move_stops_startup_without_a_switch() {
    let c = case();
    let sw: Switch = toml::from_str(&std::fs::read_to_string(c.reset()).unwrap()).unwrap();
    let mut state = State { file: "a".repeat(64), repo: "r".into(), report: "tools".into(), old: c.old.clone(), tip: c.tip.clone(), result: "running".into(), ..State::default() };
    let r = prepare_forward(&c.root, &sw, &mut state).unwrap();
    rename_repo(&c.f.bare, &c.kept()).unwrap();
    std::fs::write(staged(&c.root, &r).join(REPLACEMENT), "wrong operation").unwrap();
    for _ in 0..2 {
        assert!(on_start(&c.root, None).unwrap_err().to_string().contains("needs recovery"));
        assert!(!c.f.bare.exists());
        assert_eq!(list_of(&c.kept()).unwrap(), list_of(&c.root.repo_path("r-legacy").unwrap()).unwrap());
    }
}

#[test]
fn a_schema_change_refuses_back_before_intent_or_renames() {
    let c = case();
    caller(&c, "r", "old-developer");
    run(&c.root, &c.reset()).unwrap();
    caller(&c, "r", "replacement-developer");
    let db = crate::store::open(&c.root.dir).unwrap();
    db.execute_batch("ALTER TABLE branch_callers ADD COLUMN added_after_reset TEXT").unwrap();
    c.guard(&[]);
    assert!(run(&c.root, &c.back()).unwrap_err().to_string().ends_with("at step rows"));
    let records = db::records(&c.root.dir).unwrap();
    assert_eq!(records[0].phase, Phase::Reset);
    assert!(records[0].armed);
    assert!(load(&c.root).unwrap().unwrap().intent.is_none());
    assert!(!aside(&c.root, &records[0]).exists());
    assert!(c.kept().exists());
    assert_eq!(c.main(), c.tip);
    assert_eq!(callers(&c), [("r".into(), "replacement-developer".into())]);
}

#[test]
fn back_restores_queue_review_rows_even_after_unrelated_queue_upkeep() {
    let c = case();
    let db = crate::merge_queue::db_root(&c.root).unwrap();
    db.execute_batch(
        "INSERT INTO merge_queue (id, repo, git_ref, by, added, state, why) VALUES
            (1, 'r', 'refs/heads/agent/old', 'a', '', 'dropped', 'old'),
            (2, 'tools', 'refs/heads/agent/other', 'a', '', 'queued', 'other');
         INSERT INTO queue_review_seen VALUES (1, 'old-one', 2, 0), (1, 'old-two', 5, 1), (2, 'other', 8, 0);",
    ).unwrap();
    let reviews = || {
        db.prepare("SELECT entry, head, seen, ord FROM queue_review_seen ORDER BY entry, ord").unwrap()
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap()
    };
    let before = reviews();
    run(&c.root, &c.reset()).unwrap();
    assert_eq!(reviews(), before[2..]);
    crate::merge_queue::own(&c.f.forge, &c.f.owner, "tools", "agent/other", "unrelated upkeep").unwrap();
    db.execute_batch(
        "INSERT INTO merge_queue (id, repo, git_ref, by, added, state, why)
             VALUES (3, 'r', 'refs/heads/agent/new', 'a', '', 'dropped', 'new');
         INSERT INTO queue_review_seen VALUES (3, 'replacement', 13, 0);",
    ).unwrap();
    c.guard(&[]);
    run(&c.root, &c.back()).unwrap();
    assert_eq!(reviews(), before);
    assert_eq!(db.query_row("SELECT state FROM merge_queue WHERE id = 2", [], |r| r.get::<_, String>(0)).unwrap(), "dropped");
}

#[test]
fn back_is_refused_for_a_repository_github_may_be_sent() {
    let c = case();
    run(&c.root, &c.reset()).unwrap();
    c.guard(&[]);
    std::fs::write(c.root.config.with_file_name("github.toml"), "[repos]\nr = \"someone/r\"\n").unwrap();
    assert!(run(&c.root, &c.back()).unwrap_err().to_string().ends_with("at step github"));
    assert_eq!(c.main(), c.tip);
}

#[test]
fn enabling_github_disarms_back_even_after_its_mapping_is_removed() {
    let c = case();
    run(&c.root, &c.reset()).unwrap();
    let path = c.root.config.with_file_name("github.toml");
    std::fs::write(&path, "[repos]\nr = \"someone/r\"\n").unwrap();
    // A back switch and GitHub in the same config cannot activate either half with the guard off.
    c.guard(&[]);
    assert!(on_start(&c.root, Some(&c.back())).is_err());
    assert!(db::records(&c.root.dir).unwrap()[0].armed);
    assert_eq!(c.main(), c.tip);
    c.guard(&c.old_roots);
    on_start(&c.root, None).unwrap();
    assert!(!db::records(&c.root.dir).unwrap()[0].armed);
    std::fs::remove_file(path).unwrap();
    c.guard(&[]);
    assert!(on_start(&c.root, Some(&c.switch("action = \"back\"\nrepo = \"r\"\nreport = \"tools\"\n# mapping removed\n"))).is_err());
    assert_eq!(c.main(), c.tip);
}

#[test]
fn a_merge_must_disarm_before_main_moves_and_returning_to_the_tip_does_not_rearm() {
    let c = case();
    run(&c.root, &c.reset()).unwrap();
    let next = git(&c.f.bare, &["commit-tree", &format!("{}^{{tree}}", c.tip), "-p", &c.tip, "-m", "next"]);
    git(&c.f.bare, &["update-ref", "refs/heads/agent/next", &next]);
    let result = serde_json::json!({ "status": "pass", "run": 2, "sha": next, "ref": "refs/heads/agent/next", "started": "", "log": "" });
    crate::git::note_write(&c.f.bare, CI_NOTES, &next, &result.to_string()).unwrap();
    c.f.forge.approve(&c.f.owner, "r", "agent/next").unwrap();
    let db = crate::store::open(&c.root.dir).unwrap();
    db.execute_batch("CREATE TRIGGER reject_disarm BEFORE UPDATE OF armed ON reset_repo BEGIN SELECT RAISE(ABORT, 'test disarm failure'); END;").unwrap();
    let e = c.f.forge.merge(&c.f.owner, "r", "agent/next").unwrap_err();
    assert!(format!("{e:?}").contains("test disarm failure"));
    assert_eq!(c.main(), c.tip);
    assert!(db::records(&c.root.dir).unwrap()[0].armed);
    db.execute_batch("DROP TRIGGER reject_disarm").unwrap();
    c.f.forge.merge(&c.f.owner, "r", "agent/next").unwrap();
    assert_eq!(c.main(), next);
    assert!(!db::records(&c.root.dir).unwrap()[0].armed);
    git(&c.f.bare, &["update-ref", MAIN, &c.tip]);
    c.guard(&[]);
    assert!(on_start(&c.root, Some(&c.back())).is_err());
    assert_eq!(c.main(), c.tip);
}

#[test]
fn the_shipped_config_reads_its_history_lists_and_they_fit_the_switch() {
    let program = Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/wicket/program");
    let dir = tempfile::tempdir().unwrap();
    let mut root = Root::new(dir.path());
    root.config = program.join("mf.toml");
    let frontier = |repo: &str| crate::push_guard::frontier(&root, repo).unwrap().commits;
    let conf: toml::Table = toml::from_str(&std::fs::read_to_string(&root.config).unwrap()).unwrap();
    for (repo, guard) in conf.get("history").and_then(|v| v.as_table()).into_iter().flatten() {
        // An absolute path is a file the server keeps itself: it isn't shipped.
        if guard.get("frontier_file").and_then(|v| v.as_str()).is_some_and(|f| Path::new(f).is_relative()) {
            frontier(repo);
        }
    }
    // The list for wicket reads, whether or not mf.toml names it yet.
    let list = std::fs::read_to_string(program.join("wicket.frontier")).unwrap();
    crate::push_guard::parse_frontier(&list).unwrap();
    // A reset needs the guard on, and a way back needs it off.
    let Ok(text) = std::fs::read_to_string(program.join("reset-once.toml")) else { return };
    let switch: Switch = toml::from_str(&text).unwrap();
    assert_eq!(frontier(&switch.repo).is_empty(), switch.action == Action::Back);
}
