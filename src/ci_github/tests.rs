use super::*;
use crate::testfx::{Fx, fx_of};
use crate::workflow::PlannedStep;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const WRAPPER_TEXT: &str = "name: mf\non: push\njobs:\n  job:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n      - run: bash .mf-github/run.sh\n";

/// A GitHub that runs what it is pushed: the run is queued at first, then in progress, then ends
/// with `conclusion`. It checks each pushed commit is what mf may push.
#[derive(Default)]
struct Fake {
    pushes: Mutex<Vec<(String, String)>>,
    deleted: Mutex<Vec<String>>,
    /// The runs' answers so far, to step through the states.
    polls: AtomicUsize,
    conclusion: Mutex<Option<String>>,
    /// No answer to anything but the push.
    silent: AtomicBool,
    /// The push fails.
    refuse_push: AtomicBool,
    /// The push fails with these words of git's, whatever is pushed.
    push_says: Mutex<Option<String>>,
    /// The run never leaves the queue.
    no_runner: AtomicBool,
    /// The report fails.
    no_report: AtomicBool,
    /// What GitHub says the run is of, changed: (other sha, other branch, other path, other event).
    lie: Mutex<Option<fn(&mut GhRun)>>,
    /// Branches there besides the pushed ones (for the sweep).
    extra: Mutex<Vec<String>>,
    /// The run's artifacts as GitHub lists them (None: it lists none), and the zip of one.
    listed: Mutex<Option<serde_json::Value>>,
    zip: Mutex<Vec<u8>>,
    /// The download fails, or its reading panics.
    no_download: AtomicBool,
    panics: AtomicBool,
    /// The run and artifact-list calls fail, as a hung GitHub does.
    silent_list: AtomicBool,
    /// The limits the artifact fetch passed to run and artifacts.
    run_limits: Mutex<Vec<Duration>>,
    artifact_limits: Mutex<Vec<Duration>>,
    /// The run call fails this many times before answering.
    run_fails: AtomicUsize,
}

impl Fake {
    fn passing() -> Arc<Fake> {
        let f = Fake::default();
        *f.conclusion.lock().unwrap() = Some("success".into());
        Arc::new(f)
    }
    fn with(conclusion: &str) -> Arc<Fake> {
        let f = Fake::default();
        *f.conclusion.lock().unwrap() = Some(conclusion.into());
        Arc::new(f)
    }
    fn the_run(&self) -> Option<GhRun> {
        let (commit, branch) = self.pushes.lock().unwrap().last().cloned()?;
        let n = self.polls.fetch_add(1, Ordering::SeqCst);
        let status = if self.no_runner.load(Ordering::SeqCst) || n < 1 {
            "queued"
        } else if n < 3 {
            "in_progress"
        } else {
            "completed"
        };
        let mut r = GhRun {
            id: 77,
            head_sha: commit,
            head_branch: Some(branch),
            path: WORKFLOW_PATH.into(),
            event: "push".into(),
            status: status.into(),
            conclusion: if status == "completed" { self.conclusion.lock().unwrap().clone() } else { None },
            html_url: "https://github.com/o/r/actions/runs/77".into(),
            run_attempt: 1,
        };
        if let Some(l) = *self.lie.lock().unwrap() {
            l(&mut r);
        }
        Some(r)
    }
}

fn quiet() -> Tell {
    std::sync::Arc::new(|_| {})
}

fn git_in(repo: &Path, args: &[&str]) -> String {
    String::from_utf8(git_out(repo, args).unwrap()).unwrap().trim().to_string()
}

impl Github for Fake {
    fn push(&self, repo: &Path, commit: &str, branch: &str) -> Result<()> {
        if let Some(said) = self.push_says.lock().unwrap().clone() {
            bail!("{said}");
        }
        // What mf may push: a commit without parents, the wrapper its only workflow, the job's
        // files beside it.
        assert_eq!(git_in(repo, &["rev-list", "--parents", "-n1", commit]), commit, "a pushed commit has no parents");
        assert_eq!(git_in(repo, &["ls-tree", "-r", "--name-only", &format!("{commit}:.github")]), "workflows/mf.yml");
        assert_eq!(git_in(repo, &["show", &format!("{commit}:{WORKFLOW_PATH}")]), WRAPPER_TEXT.trim_end());
        assert_eq!(git_in(repo, &["ls-tree", "--name-only", &format!("{commit}:{JOB_DIR}")]), "job.json\nrun.sh");
        assert!(branch.starts_with("mf/r/"), "{branch}");
        if self.refuse_push.load(Ordering::SeqCst) {
            bail!("HTTP 403");
        }
        self.pushes.lock().unwrap().push((commit.into(), branch.into()));
        Ok(())
    }
    fn runs(&self, _branch: &str, _sha: &str) -> Result<Vec<GhRun>> {
        if self.silent.load(Ordering::SeqCst) {
            bail!("connection refused");
        }
        Ok(self.the_run().into_iter().collect())
    }
    fn run(&self, _id: u64, limit: Duration) -> Result<GhRun> {
        self.run_limits.lock().unwrap().push(limit);
        if self.silent.load(Ordering::SeqCst) {
            bail!("connection refused");
        }
        if self.run_fails.load(Ordering::SeqCst) > 0 {
            self.run_fails.fetch_sub(1, Ordering::SeqCst);
            bail!("connection refused");
        }
        self.the_run().context("no run")
    }
    fn report(&self, run: &GhRun) -> Result<String> {
        if self.no_report.load(Ordering::SeqCst) {
            bail!("HTTP 502");
        }
        let jobs = serde_json::json!({"jobs": [{
            "name": "job", "status": "completed", "conclusion": run.conclusion,
            "check_run_url": "https://api.github.com/repos/o/r/check-runs/901",
            "steps": [
                {"number": 1, "name": "Set up job", "status": "completed", "conclusion": "success", "started_at": "2026-12-24T10:00:00Z", "completed_at": "2026-12-24T10:00:02Z"},
                {"number": 2, "name": "Run bash .mf-github/run.sh", "status": "completed", "conclusion": run.conclusion, "started_at": "2026-12-24T10:00:02Z", "completed_at": "2026-12-24T10:01:00Z"},
            ],
        }]});
        let failed = run.conclusion.as_deref() == Some("failure");
        Ok(report_text(run, &jobs, &|cid| {
            assert_eq!(cid, 901);
            Ok(if failed {
                serde_json::json!([{"path": "src/a.rs", "start_line": 12, "annotation_level": "failure", "title": "tests::it_adds", "message": "assertion failed: 1 + 1 == 3"}])
            } else {
                serde_json::json!([])
            })
        }))
    }
    fn artifacts(&self, id: u64, name: &str, limit: Duration) -> Result<serde_json::Value> {
        self.artifact_limits.lock().unwrap().push(limit);
        assert_eq!((id, name), (77, "mf-out-1"), "its own run, this one name");
        if self.silent_list.load(Ordering::SeqCst) {
            bail!("connection refused");
        }
        Ok(self.listed.lock().unwrap().clone().unwrap_or_else(|| serde_json::json!({"total_count": 0, "artifacts": []})))
    }
    fn artifact_zip(&self, id: u64, _limit: Duration) -> Result<Box<dyn Read>> {
        assert_eq!(id, 9);
        assert!(!self.panics.load(Ordering::SeqCst), "the fake's panic");
        if self.no_download.load(Ordering::SeqCst) {
            bail!("HTTP 410");
        }
        Ok(Box::new(std::io::Cursor::new(self.zip.lock().unwrap().clone())))
    }
    fn delete(&self, branch: &str) -> Result<()> {
        self.deleted.lock().unwrap().push(branch.into());
        self.extra.lock().unwrap().retain(|b| b != branch);
        Ok(())
    }
    fn branches(&self, prefix: &str) -> Result<Vec<String>> {
        let deleted = self.deleted.lock().unwrap().clone();
        let mut v: Vec<String> = self.pushes.lock().unwrap().iter().map(|(_, b)| b.clone()).filter(|b| !deleted.contains(b)).collect();
        v.extend(self.extra.lock().unwrap().iter().cloned());
        Ok(v.into_iter().filter(|b| b.starts_with(prefix)).collect())
    }
}

/// A forge whose repo "r" sends `ci/test` to GitHub, keeping `secret/*` home; and a branch.
struct T {
    f: Fx,
    job: PlannedJob,
    main: String,
    queue: crate::queue_inputs::Queue,
    log: PathBuf,
}

fn setup_with(config: &str) -> T {
    setup_of("sha1", config)
}

fn setup_of(format: &str, config: &str) -> T {
    let f = fx_of(format);
    std::fs::write(f.forge.root.config.with_file_name(REPOS_FILE), "[repos]\nr = \"public/microforge\"\n").unwrap();
    f.commit_file("main", Some("main"), WRAPPER, WRAPPER_TEXT);
    // The tests' settings are written as a `[github]` table, for reading; the file has none.
    let main = if config.is_empty() { f.commit("main", None, "nothing") } else { f.commit_file("main", None, SETTING, config.strip_prefix("[github]\n").unwrap_or(config)) };
    let job = PlannedJob {
        id: "ci/test".into(),
        runs_on: "default".into(),
        lfs: false,
        needs: vec![],
        env: BTreeMap::new(),
        timeout_minutes: None,
        continue_on_error: false,
        steps: vec![PlannedStep { name: "test".into(), run: "cargo test".into(), env: BTreeMap::new(), working_directory: None }],
        publish: None,
        warm: None,
        notice: None,
        unpublished: None,
    };
    let log = f.d.path().join("job.log");
    T { f, job, main, queue: Default::default(), log }
}

fn setup() -> T {
    setup_with("[github]\nrepo = \"public/microforge\"\njobs = [\"ci/test\"]\nhome = [\"secret/*\"]\n")
}

/// A queue of open entries, with nothing recorded about the candidate.
fn queued(branches: &[&str]) -> crate::queue_inputs::Queue {
    let rows = branches.iter().map(|b| crate::queue_inputs::Row { git_ref: format!("refs/heads/{b}"), head: None, open: true }).collect();
    crate::queue_inputs::Queue { rows, inputs: None }
}

impl T {
    fn ask<'a>(&'a self, sha: &'a str, git_ref: &'a str) -> Ask<'a> {
        Ask {
            repo: &self.f.bare,
            repo_name: "r",
            sha,
            git_ref,
            candidate: None,
            main: Some(&self.main),
            run: 5,
            attempt: 1,
            lineage: None,
            scheduled: false,
            job: &self.job,
            timeout: Duration::from_secs(60),
            db_root: &self.f.forge.root.dir,
            queue: &self.queue,
        }
    }
    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
    fn allowed(&self) -> Allowed {
        Allowed::check(&self.f.forge.root, "r", &self.f.bare).unwrap().expect("r is listed")
    }
}

fn never() -> bool {
    false
}

fn go(gh: &Fake, a: &Ask, log: &Path) -> Ran {
    run_job(gh, a, log, &never, TEST_PATIENCE)
}

fn row_of(t: &T, a: &Ask) -> Option<Row> {
    row(&db(&t.f.forge.root.dir).unwrap(), a).unwrap()
}

#[test]
fn a_passing_run_on_github_is_the_jobs_pass_with_its_report_and_its_branch_goes() {
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let gh = Fake::passing();
    let a = t.ask(&sha, "refs/heads/agent/x");
    let ran = go(&gh, &a, &t.log);
    assert!(matches!(ran, Ran::Done(Outcome::Exited(0))), "{ran:?}");
    let pushes = gh.pushes.lock().unwrap().clone();
    assert_eq!(pushes.len(), 1);
    let (commit, branch) = &pushes[0];
    assert!(branch.starts_with("mf/r/5/ci/test-1-"), "{branch}");
    // The pushed tree is the tested one, but for .github and the job's files.
    let job_json: serde_json::Value = serde_json::from_str(&git_in(&t.f.bare, &["show", &format!("{commit}:{JOB_DIR}/job.json")])).unwrap();
    assert_eq!(job_json["sha"], sha.as_str());
    assert_eq!(job_json["env"]["MF_SHA"], sha.as_str());
    assert_eq!(job_json["env"]["MF_BASE"], t.main.as_str());
    // Nothing public names the tested branch.
    assert_eq!(job_json["env"]["MF_REF"], format!("refs/heads/{branch}"));
    for what in [&job_json.to_string(), &git_in(&t.f.bare, &["cat-file", "commit", commit]), branch] {
        assert!(!what.contains("agent/x"), "{what}");
    }
    assert!(git_in(&t.f.bare, &["cat-file", "commit", commit]).contains("author microforge <mf@localhost> 0 +0000"));
    let run_sh = git_in(&t.f.bare, &["show", &format!("{commit}:{JOB_DIR}/run.sh")]);
    assert!(run_sh.starts_with("#!/bin/bash\nset -eo pipefail\nexport MF_BASE="), "{run_sh}");
    assert!(run_sh.contains("cargo test"), "{run_sh}");
    assert_eq!(git_in(&t.f.bare, &["show", &format!("{commit}:a.rs")]), "a.rs");
    assert_eq!(gh.deleted.lock().unwrap().as_slice(), std::slice::from_ref(branch));
    let log = t.log();
    assert!(log.contains("https://github.com/o/r/actions/runs/77"), "{log}");
    assert!(log.contains("step 2: Run bash .mf-github/run.sh: success after 58s"), "{log}");
    let r = row_of(&t, &a).unwrap();
    assert_eq!((r.state.as_str(), r.result.as_deref(), r.run_id), ("done", Some("pass"), Some(77)));
}

#[test]
fn a_failing_run_is_the_jobs_failure_and_its_log_names_the_failed_test() {
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let gh = Fake::with("failure");
    let ran = go(&gh, &t.ask(&sha, "refs/heads/agent/x"), &t.log);
    assert!(matches!(ran, Ran::Done(Outcome::Exited(1))), "{ran:?}");
    let log = t.log();
    assert!(log.contains("failure: src/a.rs:12: tests::it_adds: assertion failed: 1 + 1 == 3"), "{log}");
}

#[test]
fn a_report_github_wont_give_leaves_the_verdict_as_the_run_said() {
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let gh = Fake::with("failure");
    gh.no_report.store(true, Ordering::SeqCst);
    let ran = go(&gh, &t.ask(&sha, "refs/heads/agent/x"), &t.log);
    assert!(matches!(ran, Ran::Done(Outcome::Exited(1))), "{ran:?}");
    assert!(t.log().contains("report of the run is unreadable"), "{}", t.log());
}

#[test]
fn a_queue_candidate_runs_there_too() {
    let mut t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    t.queue = queued(&["agent/y", "agent/x"]);
    let gh = Fake::passing();
    let mut a = t.ask(&sha, "refs/heads/agent/x");
    a.candidate = Some("refs/mf/queue/3");
    assert!(std::process::Command::new("git").arg("--git-dir").arg(&t.f.bare).args(["update-ref", "refs/mf/queue/3", &sha]).status().unwrap().success());
    assert!(matches!(go(&gh, &a, &t.log), Ran::Done(Outcome::Exited(0))));
    let (commit, _) = gh.pushes.lock().unwrap()[0].clone();
    let job_json: serde_json::Value = serde_json::from_str(&git_in(&t.f.bare, &["show", &format!("{commit}:{JOB_DIR}/job.json")])).unwrap();
    assert_eq!(job_json["env"]["MF_QUEUE_CANDIDATE"], "1", "a candidate has the signal: {job_json}");
    let keys: Vec<&String> = job_json["env"].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["MF_BASE", "MF_JOB", "MF_QUEUE_CANDIDATE", "MF_REF", "MF_SHA"]);
    assert_eq!(gh.pushes.lock().unwrap().len(), 1);
}

#[test]
fn github_giving_no_answer_sends_the_job_home_once_with_no_verdict_of_its_own() {
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let gh = Fake::passing();
    gh.silent.store(true, Ordering::SeqCst);
    let a = t.ask(&sha, "refs/heads/agent/x");
    let ran = go(&gh, &a, &t.log);
    assert!(matches!(&ran, Ran::Home(why) if why.contains("didn't answer")), "{ran:?}");
    assert!(gh.deleted.lock().unwrap().is_empty(), "silence is not proof the run ended");
    // Asked again (a restart before the job ran here), it stays home: GitHub's run, if it ever
    // comes, is never this job's verdict.
    gh.silent.store(false, Ordering::SeqCst);
    let again = go(&gh, &a, &t.log);
    assert!(matches!(again, Ran::Home(_)), "{again:?}");
    assert_eq!(gh.pushes.lock().unwrap().len(), 1);
    assert_eq!(row_of(&t, &a).unwrap().state, "home");
}

#[test]
fn a_refused_push_or_no_runner_or_a_cancelled_run_sends_it_home() {
    for case in ["push", "runner", "cancelled"] {
        let t = setup();
        let sha = t.f.commit("agent/x", Some("main"), "a.rs");
        let gh = Fake::with(if case == "cancelled" { "cancelled" } else { "success" });
        gh.refuse_push.store(case == "push", Ordering::SeqCst);
        gh.no_runner.store(case == "runner", Ordering::SeqCst);
        let ran = go(&gh, &t.ask(&sha, "refs/heads/agent/x"), &t.log);
        assert!(matches!(ran, Ran::Home(_)), "{case}: {ran:?}");
        assert!(t.log().contains("the job runs here"), "{case}: {}", t.log());
        assert_eq!(gh.deleted.lock().unwrap().len(), usize::from(case == "cancelled"), "only the cancelled run was seen to finish");
    }
}

#[test]
fn a_restarted_mf_picks_its_run_up_again_without_pushing_again() {
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let gh = Fake::passing();
    let a = t.ask(&sha, "refs/heads/agent/x");
    // The first mf pushed and saw the run start, then stopped (as a restart does).
    let n = AtomicUsize::new(0);
    let quit = || n.fetch_add(1, Ordering::SeqCst) >= 3;
    let mut first = None;
    std::thread::scope(|s| {
        first = Some(s.spawn(|| run_job(gh.as_ref(), &a, &t.log, &quit, TEST_PATIENCE)).join().unwrap());
    });
    // A stop isn't proof that GitHub stopped. Put the row back as a killed mf leaves it.
    assert!(matches!(first, Some(Ran::Stopped)));
    assert!(gh.deleted.lock().unwrap().is_empty());
    let c = db(&t.f.forge.root.dir).unwrap();
    let mut r = row(&c, &a).unwrap().unwrap();
    assert_eq!(r.run_id, Some(77));
    r.state = "pushed".into();
    put(&c, &a, &r, "public/microforge").unwrap();
    let ran = go(&gh, &a, &t.log);
    assert!(matches!(ran, Ran::Done(Outcome::Exited(0))), "{ran:?}");
    assert_eq!(gh.pushes.lock().unwrap().len(), 1, "not pushed again");
    assert!(t.log().contains("picking up GitHub branch"), "{}", t.log());
    // And a job that is done says its verdict again, from mf.db, asking GitHub nothing.
    let polls = gh.polls.load(Ordering::SeqCst);
    assert!(matches!(go(&gh, &a, &t.log), Ran::Done(Outcome::Exited(0))));
    assert_eq!(gh.polls.load(Ordering::SeqCst), polls);
}

#[test]
fn a_branch_kept_home_is_never_pushed() {
    // By its name.
    let t = setup();
    let sha = t.f.commit("secret/fix", Some("main"), "a.rs");
    let gh = Fake::passing();
    let ran = go(&gh, &t.ask(&sha, "refs/heads/secret/fix"), &t.log);
    assert!(matches!(&ran, Ran::Home(why) if why.contains("secret/*")), "{ran:?}");
    // By a commit that says so, below the branch's head.
    t.f.git(&["checkout", "-q", "-B", "agent/y", "main"]);
    std::fs::write(t.f.d.path().join("w/b.rs"), "b").unwrap();
    t.f.git(&["add", "-A"]);
    t.f.git(&["commit", "-q", "-m", "fix the token check\n\nmf: home"]);
    t.f.publish("agent/y");
    let sha = t.f.commit("agent/y", None, "c.rs");
    let ran = go(&gh, &t.ask(&sha, "refs/heads/agent/y"), &t.log);
    assert!(matches!(&ran, Ran::Home(why) if why.contains("mf: home")), "{ran:?}");
    // A candidate whose queue holds a branch kept home.
    let mut t2 = setup();
    let sha = t2.f.commit("agent/x", Some("main"), "a.rs");
    t2.queue = queued(&["secret/fix", "agent/x"]);
    let mut a = t2.ask(&sha, "refs/heads/agent/x");
    a.candidate = Some("refs/mf/queue/4");
    let ran = go(&gh, &a, &t2.log);
    assert!(matches!(&ran, Ran::Home(why) if why.contains("merge queue holds secret/fix")), "{ran:?}");
    assert!(gh.pushes.lock().unwrap().is_empty());
}

#[test]
fn a_tree_with_a_blob_over_githubs_limit_stays_home() {
    let t = setup();
    let big = vec![0u8; BLOB_MAX as usize + 1];
    std::fs::create_dir_all(t.f.d.path().join("w")).unwrap();
    t.f.git(&["checkout", "-q", "-B", "agent/big", "main"]);
    std::fs::write(t.f.d.path().join("w/dolt"), big).unwrap();
    t.f.git(&["add", "-A"]);
    t.f.git(&["commit", "-q", "-m", "a big binary"]);
    let sha = t.f.publish("agent/big");
    let gh = Fake::passing();
    let ran = go(&gh, &t.ask(&sha, "refs/heads/agent/big"), &t.log);
    assert!(matches!(&ran, Ran::Home(why) if why.contains("dolt is 104857601 bytes")), "{ran:?}");
    assert!(gh.pushes.lock().unwrap().is_empty());
}

#[test]
fn what_the_setting_leaves_out_is_not_pushed_and_the_log_says_so() {
    let t = setup_with("[github]\nrepo = \"public/microforge\"\njobs = [\"ci/test\"]\nleave_out = [\"deploy/beads/dolt\", \"vendor\"]\n");
    t.f.commit_file("agent/x", Some("main"), "deploy/beads/dolt", "a big binary");
    t.f.commit_file("agent/x", None, "vendor/a/b.rs", "b");
    t.f.commit_file("agent/x", None, "vendorish.rs", "kept: not under vendor/");
    let sha = t.f.commit_file("agent/x", None, ".github/workflows/theirs.yml", "on: push");
    let gh = Fake::passing();
    assert!(matches!(go(&gh, &t.ask(&sha, "refs/heads/agent/x"), &t.log), Ran::Done(Outcome::Exited(0))));
    let commit = gh.pushes.lock().unwrap()[0].0.clone();
    let all = git_in(&t.f.bare, &["ls-tree", "-r", "--name-only", &commit]);
    assert!(!all.contains("dolt") && !all.contains("vendor/") && !all.contains("theirs.yml"), "{all}");
    assert!(all.contains("vendorish.rs") && all.contains(SETTING), "{all}");
    let log = t.log();
    assert!(log.contains("left out of the tree on GitHub") && log.contains("  deploy/beads/dolt (12 bytes)") && log.contains("  vendor/a/b.rs"), "{log}");
}

#[test]
fn a_run_of_another_commit_branch_workflow_or_event_is_never_the_jobs() {
    let lies: [fn(&mut GhRun); 4] = [
        |r| r.head_sha = "0".repeat(40),
        |r| r.head_branch = Some("mf/r/5/ci/test-1-other".into()),
        |r| r.path = ".github/workflows/other.yml".into(),
        |r| r.event = "workflow_dispatch".into(),
    ];
    for lie in lies {
        let t = setup();
        let sha = t.f.commit("agent/x", Some("main"), "a.rs");
        let gh = Fake::passing();
        *gh.lie.lock().unwrap() = Some(lie);
        let ran = go(&gh, &t.ask(&sha, "refs/heads/agent/x"), &t.log);
        assert!(matches!(&ran, Ran::Home(why) if why.contains("no run of it")), "{ran:?}");
    }
}

#[test]
fn publishing_and_scheduled_jobs_never_go_whatever_the_config_says_and_mains_go_as_listed() {
    let mut t = setup_with("[github]\nrepo = \"public/microforge\"\njobs = [\"ci/test\"]\n");
    let gh = Fake::passing();
    let main = t.main.clone();
    // Main's runs go as any branch's (Alex): the list alone decides.
    let ran = go(&gh, &t.ask(&main, "refs/heads/main"), &t.log);
    assert!(matches!(&ran, Ran::Done(Outcome::Exited(0))), "{ran:?}");
    assert_eq!(gh.pushes.lock().unwrap().len(), 1);
    for job in ["build/build", "build/deploy"] {
        let real = t.job.id.clone();
        t.job.id = job.into();
        let ran = go(&gh, &t.ask(&main, "refs/heads/main"), &t.log);
        assert!(matches!(&ran, Ran::Home(why) if why.contains("not one of")), "{job}: {ran:?}");
        t.job.id = real;
    }
    gh.pushes.lock().unwrap().clear();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let mut a = t.ask(&sha, "refs/heads/agent/x");
    a.scheduled = true;
    assert!(matches!(go(&gh, &a, &t.log), Ran::Home(why) if why.contains("scheduled")));
    let mut a = t.ask(&sha, "refs/tags/v1");
    a.git_ref = "refs/tags/v1";
    assert!(matches!(go(&gh, &a, &t.log), Ran::Home(_)));
    t.job.publish = Some(crate::workflow::Publish { package: "mf".into(), version: "1".into(), files: vec!["mf".into()], sign: vec![] });
    let ran = go(&gh, &t.ask(&sha, "refs/heads/agent/x"), &t.log);
    assert!(matches!(&ran, Ran::Home(why) if why.contains("publishes")), "{ran:?}");
    assert!(gh.pushes.lock().unwrap().is_empty());
}

#[test]
fn a_repo_or_job_that_doesnt_ask_and_a_broken_setting_stay_home() {
    for config in ["", "[github]\nrepo = \"public/microforge\"\njobs = [\"ci/other\"]\n", "[github]\nrepo = \"no-slash\"\njobs = [\"ci/test\"]\n", "[github]\nrepo = \"o/r\"\nbogus = 1\n"] {
        let t = setup_with(config);
        let sha = t.f.commit("agent/x", Some("main"), "a.rs");
        let gh = Fake::passing();
        let ran = go(&gh, &t.ask(&sha, "refs/heads/agent/x"), &t.log);
        assert!(matches!(ran, Ran::Home(_)), "{config:?}: {ran:?}");
        assert!(gh.pushes.lock().unwrap().is_empty());
    }
}

#[test]
fn a_run_past_the_jobs_time_is_its_timeout() {
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let gh = Fake::passing();
    let a = t.ask(&sha, "refs/heads/agent/x");
    // A run that started long ago, as mf.db says: past its 60 s and the grace.
    let c = db(&t.f.forge.root.dir).unwrap();
    gh.pushes.lock().unwrap().push(("c".repeat(40), "mf/r/5/ci/test-1-aaaa".into()));
    gh.polls.store(1, Ordering::SeqCst);
    let r = Row { branch: "mf/r/5/ci/test-1-aaaa".into(), commit: "c".repeat(40), run_id: Some(77), state: "pushed".into(), pushed_at: now() - 600, started_at: Some(now() - 600), result: None, why: None };
    put(&c, &a, &r, "public/microforge").unwrap();
    let ran = go(&gh, &a, &t.log);
    assert!(matches!(ran, Ran::Done(Outcome::TimedOut)), "{ran:?}");
    assert_eq!(row_of(&t, &a).unwrap().result.as_deref(), Some("timeout"));
}

#[test]
fn the_sweep_deletes_leftover_branches_but_not_a_live_jobs() {
    let t = setup();
    let gh = Fake::passing();
    let c = db(&t.f.forge.root.dir).unwrap();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let a = t.ask(&sha, "refs/heads/agent/x");
    put(&c, &a, &Row { branch: "mf/r/5/ci/test-1-live".into(), commit: "c".repeat(40), run_id: None, state: "pushed".into(), pushed_at: now(), started_at: None, result: None, why: None }, "public/microforge").unwrap();
    *gh.extra.lock().unwrap() = vec!["mf/r/5/ci/test-1-live".into(), "mf/r/1/ci/test-1-old".into(), "mf/other/1/x-1-n".into()];
    assert_eq!(sweep(gh.as_ref(), &c, "r").unwrap(), 1);
    assert_eq!(gh.deleted.lock().unwrap().as_slice(), ["mf/r/1/ci/test-1-old".to_string()]);
}

#[test]
fn githubs_log_lines_lose_their_stamps_and_escapes_and_a_long_one_keeps_its_end() {
    let raw = "2026-12-24T10:00:00.1234567Z \u{1b}[32mok\u{1b}[0m test a\n2026-12-24T10:00:01.0000000Z plain\u{7}\n";
    assert_eq!(clean_log(raw.as_bytes()), "ok test a\nplain\n");
    let long = format!("{}\nthe end\n", "x".repeat(LOG_MAX));
    let c = clean_log(long.as_bytes());
    assert!(c.starts_with("microforge: GitHub's log was"), "{}", &c[..80]);
    assert!(c.ends_with("the end\n"));
}

/// mf's side writes the bundle and request; the box (`mf ci github-box`) pushes from them alone,
/// sweeps leftovers but not live branches, and mf takes its result.
#[test]
fn the_github_box_runs_mfs_request_from_its_bundle_and_mf_takes_its_verdict() {
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let gh = Fake::passing();
    gh.extra.lock().unwrap().extend(["mf/r/1/ci/test-1-dead".to_string(), "mf/r/2/ci/test-1-live".to_string(), "other/keep".to_string()]);
    let dir = t.f.d.path().join("box");
    let a = t.ask(&sha, "refs/heads/agent/x");
    let req = write_request(&a, &t.allowed(), &["mf/r/2/ci/test-1-live".to_string()], &dir, &|_| {}).unwrap().unwrap();
    assert!(req.branch.starts_with("mf/r/5/ci/test-1-") && req.sweep_prefix.as_deref() == Some("mf/r/"), "{req:?}");
    // The bundle's ref doesn't stay in mf's repo.
    assert!(git_out(&t.f.bare, &["rev-parse", "--verify", BUNDLE_REF]).is_err());
    let out = dir.join("result.json");
    let res = github_box(gh.as_ref(), &dir.join("req.json"), &out, TEST_PATIENCE).unwrap();
    assert_eq!((res.conclusion.as_str(), res.run_id), ("pass", Some(77)), "{res:?}");
    assert_eq!(gh.pushes.lock().unwrap()[0], (req.commit.clone(), req.branch.clone()));
    let deleted = gh.deleted.lock().unwrap().clone();
    assert!(deleted.contains(&req.branch) && deleted.contains(&"mf/r/1/ci/test-1-dead".to_string()), "{deleted:?}");
    assert!(!deleted.iter().any(|b| b.ends_with("-live") || b == "other/keep"), "{deleted:?}");
    // Its result says what went, as GitHub took it.
    let mut said = res.deleted.clone();
    said.sort();
    let mut took = deleted.clone();
    took.sort();
    took.dedup();
    assert_eq!(said, took);
    assert_eq!(read_result(&out, &req), Ok(Verdict::Pass));

    // A failing run is a verdict; a refused push is none, and mf runs the job at home.
    for (fake, want) in [(Fake::with("failure"), Ok(Verdict::Fail)), (Fake::passing(), Err("the push failed".to_string()))] {
        if want.is_err() {
            fake.refuse_push.store(true, Ordering::SeqCst);
        }
        let dir = t.f.d.path().join(format!("box-{}", want.is_ok()));
        let req = write_request(&a, &t.allowed(), &[], &dir, &|_| {}).unwrap().unwrap();
        github_box(fake.as_ref(), &dir.join("req.json"), &dir.join("result.json"), TEST_PATIENCE).unwrap();
        let got = read_result(&dir.join("result.json"), &req);
        match (&got, &want) {
            (Ok(g), Ok(w)) => assert_eq!(g, w),
            (Err(g), Err(w)) => assert!(g.contains(w.as_str()), "{g}"),
            _ => panic!("{got:?}, not {want:?}"),
        }
    }
}

#[test]
fn a_job_of_a_sha256_repo_goes_to_github_from_its_bundle_as_a_sha1_ones_does() {
    for (format, len) in [("sha1", 40), ("sha256", 64)] {
        let t = setup_of(format, "repo = \"public/microforge\"\njobs = [\"ci/test\"]\n");
        let sha = t.f.commit("agent/x", Some("main"), "a.rs");
        let gh = Fake::passing();
        let dir = t.f.d.path().join("box");
        let a = t.ask(&sha, "refs/heads/agent/x");
        let req = write_request(&a, &t.allowed(), &[], &dir, &|_| {}).unwrap().unwrap();
        assert_eq!((sha.len(), req.commit.len()), (len, len), "{format}");
        let res = github_box(gh.as_ref(), &dir.join("req.json"), &dir.join("result.json"), TEST_PATIENCE).unwrap();
        assert_eq!((res.conclusion.as_str(), res.commit.len()), ("pass", len), "{format}: {res:?}");
        assert_eq!(read_result(&dir.join("result.json"), &req), Ok(Verdict::Pass), "{format}");
    }
}

#[test]
fn a_job_kept_home_writes_no_request_and_mf_never_starts_a_box() {
    let t = setup();
    let sha = t.f.commit("secret/fix", Some("main"), "a.rs");
    let dir = t.f.d.path().join("box");
    let got = write_request(&t.ask(&sha, "refs/heads/secret/fix"), &t.allowed(), &[], &dir, &|_| {}).unwrap();
    assert!(matches!(&got, Err(why) if why.contains("kept home")), "{got:?}");
    // Never there (a scheduled run): no request either.
    let main = t.main.clone();
    let got = write_request(&Ask { scheduled: true, ..t.ask(&main, crate::base::MAIN) }, &t.allowed(), &[], &dir, &|_| {}).unwrap();
    assert!(matches!(&got, Err(why) if why.contains("scheduled")), "{got:?}");
    assert!(!dir.join("req.json").exists());
}

/// What the box hands back is data: mf takes a verdict only from a small, well-formed result of
/// its own commit and branch, with a run.
#[test]
fn mf_takes_no_verdict_from_a_result_that_is_big_malformed_or_of_another_commit() {
    let d = tempfile::tempdir().unwrap();
    let req = BoxRequest { repo: "o/r".into(), branch: "mf/r/1/ci/test-1-ab".into(), commit: "a".repeat(40), bundle: "commit.bundle".into(), timeout_s: 60, sweep_prefix: None, live: vec![], delete: vec![], main: false, pickup: false, known_run: None };
    let p = d.path().join("result.json");
    let ok = serde_json::json!({"commit": req.commit, "branch": req.branch, "run_id": 7, "conclusion": "pass", "terminal": true});
    std::fs::write(&p, ok.to_string()).unwrap();
    assert_eq!(read_result(&p, &req), Ok(Verdict::Pass));
    let bad = |v: serde_json::Value, want: &str| {
        std::fs::write(&p, v.to_string()).unwrap();
        let got = read_result(&p, &req);
        assert!(matches!(&got, Err(w) if w.contains(want)), "{v}: {got:?}");
    };
    let mut v = ok.clone();
    v["commit"] = "b".repeat(40).into();
    bad(v, "another commit");
    let mut v = ok.clone();
    v["branch"] = "mf/r/1/ci/test-1-cd".into();
    bad(v, "another commit");
    let mut v = ok.clone();
    v["conclusion"] = "success".into();
    bad(v, "none of mf's");
    let mut v = ok.clone();
    v["run_id"] = serde_json::Value::Null;
    bad(v, "does not establish");
    let mut v = ok.clone();
    v["terminal"] = false.into();
    bad(v, "does not establish");
    let mut v = ok.clone();
    v["extra"] = 1.into();
    bad(v, "malformed");
    let mut v = ok.clone();
    v["why"] = "x".repeat(70_000).into();
    bad(v, "over");
    bad(serde_json::json!({"commit": req.commit, "branch": req.branch, "run_id": null, "conclusion": "home", "why": "no runner"}), "no runner");
    std::fs::remove_file(&p).unwrap();
    assert!(read_result(&p, &req).unwrap_err().contains("no result"));
}

/// Both of git's words for a rejected push of main mean the mains have parted (mf-zumk); other
/// words are git's alone.
#[test]
fn either_of_gits_words_for_parted_mains_is_said_in_mfs_plain_ones() {
    let t = setup();
    let sha = t.f.commit("main", None, "a.rs");
    let dir = t.f.d.path().join("box");
    std::fs::create_dir_all(&dir).unwrap();
    git_out(&t.f.bare, &["update-ref", BUNDLE_REF, &sha]).unwrap();
    git_out(&t.f.bare, &["bundle", "create", "--quiet", &dir.join("main.bundle").to_string_lossy(), BUNDLE_REF]).unwrap();
    let req = BoxRequest { repo: "o/r".into(), branch: "main".into(), commit: sha, bundle: "main.bundle".into(), timeout_s: 60, sweep_prefix: None, live: vec![], delete: vec![], main: true, pickup: false, known_run: None };
    std::fs::write(dir.join("req.json"), serde_json::to_string(&req).unwrap()).unwrap();
    for (said, parted) in [(" ! [rejected] x -> main (non-fast-forward)", true), (" ! [rejected] x -> main (fetch first)", true), (" ! [remote rejected] x -> main (pre-receive hook declined)", false)] {
        let gh = Fake::passing();
        *gh.push_says.lock().unwrap() = Some(said.into());
        let why = github_box(gh.as_ref(), &dir.join("req.json"), &dir.join("result.json"), TEST_PATIENCE).unwrap().why.unwrap();
        assert_eq!(why.starts_with(MAINS_PARTED), parted, "{said}: {why}");
        assert!(why.contains(said), "{why}");
    }
}

/// The box checks its request, and pushes nothing with history, whatever the request says.
#[test]
fn the_box_refuses_a_request_not_of_mfs_shape_or_a_commit_with_parents() {
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let dir = t.f.d.path().join("box");
    let a = t.ask(&sha, "refs/heads/agent/x");
    let req = write_request(&a, &t.allowed(), &[], &dir, &|_| {}).unwrap().unwrap();
    let gh = Fake::passing();
    let try_req = |r: &BoxRequest| {
        std::fs::write(dir.join("req.json"), serde_json::to_string(r).unwrap()).unwrap();
        github_box(gh.as_ref(), &dir.join("req.json"), &dir.join("result.json"), TEST_PATIENCE).map_err(|e| format!("{e:#}"))
    };
    for (r, want) in [
        (BoxRequest { branch: "agent/x".into(), ..req.clone() }, "not one of mf's"),
        (BoxRequest { branch: "mf/r/../x".into(), ..req.clone() }, "not one of mf's"),
        (BoxRequest { bundle: "../commit.bundle".into(), ..req.clone() }, "beside the request"),
        (BoxRequest { commit: "HEAD".into(), ..req.clone() }, "not a sha"),
        (BoxRequest { repo: "o".into(), ..req.clone() }, "owner/name"),
        (BoxRequest { sweep_prefix: Some("mf/".into()), ..req.clone() }, "sweep_prefix"),
        (BoxRequest { sweep_prefix: Some("mf/other/".into()), ..req.clone() }, "not under"),
        (BoxRequest { commit: sha.clone(), ..req.clone() }, "the bundle holds"),
    ] {
        let got = try_req(&r);
        assert!(matches!(&got, Err(e) if e.contains(want)), "{r:?}: {got:?}");
    }
    // A bundle of a commit with history: refused before any push.
    git_out(&t.f.bare, &["update-ref", BUNDLE_REF, &sha]).unwrap();
    git_out(&t.f.bare, &["bundle", "create", "--quiet", &dir.join("commit.bundle").to_string_lossy(), BUNDLE_REF]).unwrap();
    let got = try_req(&BoxRequest { commit: sha.clone(), ..req.clone() });
    assert!(matches!(&got, Err(e) if e.contains("has parents")), "{got:?}");
    assert!(gh.pushes.lock().unwrap().is_empty());
    assert!(!dir.join("result.json").exists());
}

/// The pushed commit is by whom main's config says, never the branch's: a branch's own
/// setting file naming someone else changes nothing.
#[test]
fn the_pushed_commit_is_by_whom_mains_setting_names_and_a_branch_cant_change_it() {
    let t = setup_with("[github]\nrepo = \"public/microforge\"\njobs = [\"ci/test\"]\nauthor_name = \"Alex Example\"\nauthor_email = \"alex@example.org\"\n");
    t.f.commit_file("agent/x", Some("main"), SETTING, "repo = \"public/microforge\"\njobs = [\"ci/test\"]\nauthor_name = \"Someone Else\"\nauthor_email = \"else@example.org\"\n");
    let sha = t.f.commit("agent/x", None, "a.rs");
    let gh = Fake::passing();
    assert!(matches!(go(&gh, &t.ask(&sha, "refs/heads/agent/x"), &t.log), Ran::Done(Outcome::Exited(0))));
    let commit = gh.pushes.lock().unwrap()[0].0.clone();
    let c = git_in(&t.f.bare, &["cat-file", "commit", &commit]);
    assert!(c.contains("author Alex Example <alex@example.org> 0 +0000") && c.contains("committer Alex Example <alex@example.org> 0 +0000"), "{c}");
    assert!(!c.contains("else@"), "{c}");
    for bad in [(Some("A"), None), (None, Some("a@b")), (Some("A"), Some("no-at")), (Some("A <x>"), Some("a@b"))] {
        let s = Setting { repo: "o/r".into(), author_name: bad.0.map(String::from), author_email: bad.1.map(String::from), ..Default::default() };
        assert!(s.check().is_err(), "{bad:?}");
    }
}

/// What goes is public: nothing pushed names the tested branch, a bead or a person (but the
/// setting's author): not job.json, the job's env (MF_JOB is one of main's setting's jobs), run.sh,
/// the commit or the branch.
#[test]
fn nothing_pushed_names_the_tested_branch_a_bead_or_a_person() {
    let t = setup_with("[github]\nrepo = \"public/microforge\"\njobs = [\"ci/test\"]\n");
    let branch = "agent/mf-x9y8-fix-for-somebody";
    t.f.commit_file(branch, Some("main"), "a.rs", "fn a() {}");
    let sha = t.f.commit(branch, None, "b.rs");
    let gh = Fake::passing();
    let git_ref = format!("refs/heads/{branch}");
    assert!(matches!(go(&gh, &t.ask(&sha, &git_ref), &t.log), Ran::Done(Outcome::Exited(0))));
    let (commit, pushed) = gh.pushes.lock().unwrap()[0].clone();
    let job_json = git_in(&t.f.bare, &["show", &format!("{commit}:{JOB_DIR}/job.json")]);
    let run_sh = git_in(&t.f.bare, &["show", &format!("{commit}:{JOB_DIR}/run.sh")]);
    let c = git_in(&t.f.bare, &["cat-file", "commit", &commit]);
    for what in [&job_json, &run_sh, &c, &pushed] {
        for secret in ["agent/", "mf-x9y8", "somebody", "t@t", "\nauthor t ", "user.email"] {
            assert!(!what.contains(secret), "{secret:?} in {what}");
        }
    }
    let v: serde_json::Value = serde_json::from_str(&job_json).unwrap();
    let keys: Vec<&String> = v["env"].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["MF_BASE", "MF_JOB", "MF_REF", "MF_SHA"]);
    let mut top: Vec<&String> = v.as_object().unwrap().keys().collect();
    top.sort();
    assert_eq!(top, ["attempt", "env", "job", "nonce", "repo", "run", "sha"]);
    assert_eq!(v["env"]["MF_JOB"], "ci/test");
    assert_eq!(c.lines().last().unwrap(), format!("mf: r run 5 job ci/test of {sha}"));
}

/// An mf from before mf-200p reads `.mf/config.toml` alone, and the setting's own file leaves
/// that config as it was: a rollback to one only runs every job at home.
#[test]
fn the_setting_file_leaves_the_repos_config_readable_by_any_mf() {
    let t = setup();
    t.f.commit_file("main", None, crate::repoconf::PATH, "ignore_branches = [\"__dolt_*\"]\n");
    let c = crate::repoconf::RepoConfig::load(&t.f.bare).unwrap();
    assert!(c.ignores("__dolt_x"));
    assert!(Setting::load(&t.f.bare).unwrap().is_some());
}

/// The tests that turn GitHub off, or set the box's command, one at a time: both are mf's own.
pub(super) static BOXES: Mutex<()> = Mutex::new(());

/// A stand-in wicket for the GitHub box (mf-200p): `spawn` runs the bootstrap here, or refuses
/// with `refusal`; it records each spawn's arguments. `await_message` reports a box's end once its
/// process has exited.
pub(super) fn github_gateway(dir: PathBuf, refusal: Option<&'static str>) -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
    static N: AtomicUsize = AtomicUsize::new(0);
    let feed_port = crate::ci_spawn::Feed::shared(0).unwrap().port;
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let asks = Arc::new(Mutex::new(vec![]));
    let a = asks.clone();
    std::thread::spawn(move || {
        let mut boxes: Vec<(String, Arc<AtomicBool>)> = vec![];
        for mut req in server.incoming_requests() {
            let mut body = String::new();
            std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            let mut error = false;
            let text = match v["params"]["name"].as_str().unwrap() {
                "spawn" => {
                    let args = v["params"]["arguments"].clone();
                    a.lock().unwrap().push(args.clone());
                    if let Some(why) = refusal.filter(|w| w.starts_with("queued:")) {
                        why.to_string()
                    } else if let Some(why) = refusal {
                        error = true;
                        format!("error: {why}")
                    } else {
                        let run = format!("run_01testgithub{}", N.fetch_add(1, Ordering::SeqCst));
                        let cmd: Vec<String> = args["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                        let mut argv = cmd[3..].to_vec();
                        let d = dir.join(&run);
                        std::fs::create_dir_all(&d).unwrap();
                        argv[4] = d.display().to_string();
                        let mut child = Command::new("bash").arg("-c").arg(&cmd[2]).args(&argv).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
                        let done = Arc::new(AtomicBool::new(false));
                        let d2 = done.clone();
                        std::thread::spawn(move || {
                            child.wait().unwrap();
                            d2.store(true, Ordering::SeqCst);
                        });
                        boxes.push((run.clone(), done));
                        format!("started {run} on node local")
                    }
                }
                "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                "await_message" => {
                    std::thread::sleep(Duration::from_millis(200));
                    match boxes.iter().position(|(_, d)| d.load(Ordering::SeqCst)) {
                        Some(i) => {
                            let (run, _) = boxes.remove(i);
                            format!(r#"{{"kind":"run_finished","run":"{run}","node":"local","status":"succeeded"}}"#)
                        }
                        None => "no message".into(),
                    }
                }
                other => panic!("unexpected tool {other}"),
            };
            let mut result = serde_json::json!({ "content": [{ "type": "text", "text": text }] });
            if error {
                result["isError"] = true.into();
            }
            let resp = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": result });
            req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
        }
    });
    (format!("http://127.0.0.1:{port}/mcp"), asks)
}

pub(super) fn runner(gateway: String) -> crate::ci_spawn::SpawnRunner {
    crate::ci_spawn::SpawnRunner { gateway, feed_port: 0, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 }
}

/// The box's stand-ins for `mf ci github-box`: GitHub's verdict on mf's commit, or a box that
/// writes no result. Each shows its request in the job's log.
fn box_passes(r: &BoxRequest) -> String {
    let deleted = std::iter::once(r.branch.clone()).chain(r.delete.iter().cloned()).collect();
    let res = BoxResult { commit: r.commit.clone(), branch: r.branch.clone(), run_id: Some(77), conclusion: "pass".into(), why: None, deleted, terminal: true, out: None };
    format!("cat \"$MF_BOX/req.json\"; echo 'microforge: ran on GitHub, pass'; printf '%s' '{}' > \"$MF_BOX/result.json\"", serde_json::to_string(&res).unwrap())
}
fn box_fails(r: &BoxRequest) -> String {
    box_passes(r).replace("\"pass\"", "\"fail\"")
}
/// A verdict, but GitHub took none of its deletes.
fn box_deletes_nothing(r: &BoxRequest) -> String {
    let res = BoxResult { commit: r.commit.clone(), branch: r.branch.clone(), run_id: Some(77), conclusion: "pass".into(), why: None, deleted: vec![], terminal: true, out: None };
    format!("printf '%s' '{}' > \"$MF_BOX/result.json\"", serde_json::to_string(&res).unwrap())
}
/// mf's own program refusing its request (a bad bundle, say) before any delete.
fn box_bails(_: &BoxRequest) -> String {
    "echo 'mf ci github-box: the bundle holds x' >&2; exit 1".into()
}
fn box_says_nothing(_: &BoxRequest) -> String {
    "cat \"$MF_BOX/req.json\"; exit 0".into()
}

fn send_as(t: &T, a: &Ask, r: Option<&crate::ci_spawn::SpawnRunner>, cmd: fn(&BoxRequest) -> String) -> Option<Result<Outcome>> {
    *BOX_COMMAND.lock().unwrap() = Some(cmd);
    let work = t.f.d.path().join("work");
    send(a, &t.allowed(), &t.log, r, &never, &work, &quiet())
}

#[test]
fn a_job_goes_to_github_from_a_box_of_its_own_and_its_verdict_comes_back_from_it() {
    let _one = BOXES.lock().unwrap_or_else(|e| e.into_inner());
    reset_off();
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let (gw, asks) = github_gateway(t.f.d.path().join("boxes"), None);
    let r = runner(gw);
    let a = t.ask(&sha, "refs/heads/agent/x");
    // A branch an earlier box could not delete after it saw GitHub complete the run.
    let c = db(a.db_root).unwrap();
    let old = Ask { run: 1, ..t.ask(&sha, "refs/heads/agent/x") };
    put(&c, &old, &Row { branch: "mf/r/1/ci/test-1-dead".into(), commit: "c".repeat(40), run_id: Some(70), state: "terminal_left".into(), pushed_at: 1, started_at: None, result: None, why: None }, "public/microforge").unwrap();

    let got = send_as(&t, &a, Some(&r), box_passes).expect("a verdict").unwrap();
    assert!(matches!(got, Outcome::Exited(0)), "{got:?}");
    let log = t.log();
    assert!(log.contains("goes to GitHub (public/microforge) from a box of its own") && log.contains("microforge: ran on GitHub, pass"), "{log}");
    assert!(log.contains(r#""delete": ["#) && log.contains("mf/r/1/ci/test-1-dead"), "the request lists the leftover: {log}");
    assert_eq!(row(&c, &old).unwrap().unwrap().state, "swept");
    let mine = row(&c, &a).unwrap().unwrap();
    assert_eq!((mine.state.as_str(), mine.result.as_deref()), ("done", Some("pass")));
    // Its box: small, mf's own image, the GitHub zone, ending with mf.
    let args = asks.lock().unwrap()[0].clone();
    assert_eq!(args["name"], BOX_NAME);
    assert_eq!(args["zone"]["limits"]["memory"], "512m", "{args}");
    // It mostly sleeps: it reserves next to nothing, so it never waits for a job box's room.
    assert_eq!((args["zone"]["limits"]["memory_reserve"].as_str(), args["zone"]["limits"]["cpus_reserve"].as_f64()), (Some("128m"), Some(0.05)), "{args}");
    // Its reach is exactly what was approved, of its own repo.
    assert_eq!(args["zone"]["reach"][0]["paths"], serde_json::json!(["/public/microforge.git/info/refs"]));
    assert_eq!(args["zone"]["reach"][2]["paths"], serde_json::json!(["/repos/public/microforge/**"]));
    assert!(args.get("image").is_none() && args.get("survive_parent").is_none(), "{args}");
    assert_eq!(args["zone"]["reach"], box_zone(&t.allowed())["reach"]);
    assert_eq!(args["zone"]["inject"], box_zone(&t.allowed())["inject"]);

    // A failure is the job's failure.
    let got = send_as(&t, &Ask { attempt: 2, ..t.ask(&sha, "refs/heads/agent/x") }, Some(&r), box_fails).expect("a verdict").unwrap();
    assert!(matches!(got, Outcome::Exited(1)), "{got:?}");
    // A box that hands back no result is no verdict: the job runs here, once, as planned.
    let a3 = Ask { attempt: 3, ..t.ask(&sha, "refs/heads/agent/x") };
    assert!(send_as(&t, &a3, Some(&r), box_says_nothing).is_none());
    assert!(t.log().contains("runs here, not on GitHub: no result from the GitHub box"), "{}", t.log());
    // Its branch may still be running on GitHub: keep it recoverable and out of the sweep.
    assert_eq!(row(&c, &a3).unwrap().unwrap().state, "pushing");
    assert!(leftovers(&c, "r", "public/microforge").unwrap().is_empty());
    assert!(off("public/microforge").is_none(), "a box without a verdict leaves GitHub on");
    *BOX_COMMAND.lock().unwrap() = None;
}

#[test]
fn without_github_reach_or_its_token_yet_mf_runs_every_job_here_and_asks_once() {
    // mf-200p: the branch is deployed before mf's zone has GitHub's reach and token (they are
    // added by hand after). wicket refuses the box's zone as beyond mf's: GitHub goes off at
    // once, and every job after runs here with no box asked for, until it is asked again.
    let _one = BOXES.lock().unwrap_or_else(|e| e.into_inner());
    reset_off();
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let (gw, asks) = github_gateway(t.f.d.path().join("boxes"), Some("the zone exceeds yours: reach github.com, api.github.com; inject github-write-pat"));
    let r = runner(gw);
    for attempt in 1..=3 {
        let a = Ask { attempt, ..t.ask(&sha, "refs/heads/agent/x") };
        let t0 = Instant::now();
        assert!(send_as(&t, &a, Some(&r), box_passes).is_none(), "attempt {attempt} runs here");
        assert!(t0.elapsed() < Duration::from_secs(5), "no wait: {:?}", t0.elapsed());
    }
    assert_eq!(asks.lock().unwrap().len(), 1, "one box asked for, then none");
    assert!(off("public/microforge").is_some_and(|w| w.contains("exceeds yours")), "{:?}", off("public/microforge"));
    let log = t.log();
    assert_eq!(log.matches("runs here, not on GitHub: GitHub is off for this mf").count(), 2, "{log}");
    // A gateway that failed to answer is no refusal: GitHub stays on.
    reset_off();
    assert!(!refused("gateway spawn (http://x/mcp): connection refused") && !refused("gateway spawn: HTTP 502: bad gateway"));
    assert!(refused("starting the job's box: gateway spawn: error: the zone is not within yours"));
    // No spawn sandbox: the GitHub box has nowhere to run, so every job runs here.
    assert!(send_as(&t, &Ask { attempt: 4, ..t.ask(&sha, "refs/heads/agent/x") }, None, box_passes).is_none());
    assert!(off("public/microforge").is_some_and(|w| w.contains("sandbox")), "{:?}", off("public/microforge"));
    reset_off();
    *BOX_COMMAND.lock().unwrap() = None;
}

#[test]
fn no_box_but_the_github_boxs_has_githubs_reach_or_its_token() {
    // The must-fix (mf-200p review): the token and GitHub's hosts are in the GitHub box's zone
    // only. Every other box mf spawns is built with `zone: None`, which the source says, and its
    // spawn holds neither.
    let src = |p: &str| std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(p)).unwrap();
    let non_test = |s: String| s.split("\n#[cfg(test)]\nmod tests").next().unwrap().to_string();
    for p in ["src/ci.rs", "src/ci_spawn.rs", "src/ci/run.rs", "src/ci_github.rs"] {
        let s = non_test(src(p));
        // Each whole literal (one made from another, `..*child`, keeps its zone).
        let n = s.match_indices("Child {").filter(|(i, _)| s[i + 7..].trim_start().starts_with("name:")).count();
        assert!(n > 0 || p == "src/ci/run.rs", "{p}: no Child found: the scan is out of date");
        let none = s.matches("zone: None").count();
        let github = s.matches("zone: Some(&zone)").count();
        match p {
            "src/ci_github.rs" => assert_eq!((n, github, none), (1, 1, 0), "{p}"),
            _ => assert_eq!((n, github), (none, 0), "{p}: every Child here says zone: None"),
        }
        assert!(!s.contains(GITHUB_SECRET) || p == "src/ci_github.rs", "{p} names the token");
    }
    let job = crate::ci_spawn::Child { name: "mf-ci-x", image: None, memory: "1g", cpus: 1, reach: &["index.crates.io".into()], job_box: true, nodes: Default::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
    let t = setup();
    let zone = box_zone(&t.allowed());
    for (c, github) in [(job, false), (crate::ci_spawn::Child { job_box: false, ..job }, false), (crate::ci_spawn::Child { zone: Some(&zone), job_box: false, reach: &[], ..job }, true)] {
        let args = crate::ci_spawn::spawn_args("http://gw", 1, &c, "s", Duration::from_secs(60)).to_string();
        assert_eq!(args.contains("github") || args.contains("inject"), github, "{args}");
    }
}

#[test]
fn nodes_short_only_of_room_keep_github_on_and_nodes_that_never_take_its_box_turn_it_off() {
    // mf-200p: with placement {any: true} wicket's scheduler skips a node whose CA doesn't cover
    // GitHub's hosts by itself, and names it only when no node fits. A list with a node short only
    // of room is a box to wait for (full nodes are just when GitHub is wanted): GitHub stays on,
    // the job waits a while and runs here. A list of nodes that never take it turns GitHub off.
    let _one = BOXES.lock().unwrap_or_else(|e| e.into_inner());
    let ca = "wicket-n2 (its CA doesn't cover *.blob.core.windows.net and its policy keeps them out)";
    let lasting: &'static str = Box::leak(format!("no node of this tenant may take this box now: {ca}, ovh (no label ci (wanted ci=true))").into_boxed_str());
    let mixed: &'static str = Box::leak(format!("no node of this tenant may take this box now: local (0.0 vCPU, 100 MiB free), {ca}").into_boxed_str());
    let room: &'static str = "no node of this tenant may take this box now: local (0.0 vCPU, 100 MiB free), ovh (0.1 vCPU, 64 MiB free)";
    for (refusal, goes_off) in [(lasting, true), (mixed, false), (room, false)] {
        reset_off();
        let t = setup();
        let sha = t.f.commit("agent/x", Some("main"), "a.rs");
        let (gw, asks) = github_gateway(t.f.d.path().join("boxes"), Some(refusal));
        let r = runner(gw);
        let t0 = Instant::now();
        assert!(send_as(&t, &t.ask(&sha, "refs/heads/agent/x"), Some(&r), box_passes).is_none(), "{refusal}: runs here");
        let waited = t0.elapsed();
        assert_eq!(off("public/microforge").is_some(), goes_off, "{refusal}: {:?}", off("public/microforge"));
        if goes_off {
            assert!(waited < Duration::from_secs(3) && asks.lock().unwrap().len() == 1, "no wait for a box no node takes: {waited:?}");
            assert!(off("public/microforge").unwrap().contains("CA doesn't cover"), "{:?}", off("public/microforge"));
            // The next job asks for no box.
            assert!(send_as(&t, &Ask { attempt: 2, ..t.ask(&sha, "refs/heads/agent/x") }, Some(&r), box_passes).is_none());
            assert_eq!(asks.lock().unwrap().len(), 1);
        } else {
            assert!(asks.lock().unwrap().len() > 1, "{refusal}: it waited for room, asking again");
        }
    }
    reset_off();
    *BOX_COMMAND.lock().unwrap() = None;
}

#[test]
fn past_the_servers_github_boxes_a_job_runs_here_and_github_stays_on() {
    let _one = BOXES.lock().unwrap_or_else(|e| e.into_inner());
    reset_off();
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let (gw, asks) = github_gateway(t.f.d.path().join("boxes"), None);
    let r = crate::ci_spawn::SpawnRunner { github_boxes: 0, ..runner(gw) };
    assert!(send_as(&t, &t.ask(&sha, "refs/heads/agent/x"), Some(&r), box_passes).is_none());
    assert!(t.log().contains("0 GitHub boxes are running already ([ci.spawn] github_boxes)"), "{}", t.log());
    assert!(asks.lock().unwrap().is_empty() && off("public/microforge").is_none());
    *BOX_COMMAND.lock().unwrap() = None;
}

#[test]
fn a_spawn_queued_while_wickets_control_host_is_away_runs_the_job_here_at_once_and_github_stays_on() {
    let _one = BOXES.lock().unwrap_or_else(|e| e.into_inner());
    reset_off();
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let q = "queued: spawn needs approval, and wicket's control host is unreachable from your node. It is made as q-01abc when the control host is back; call await_grant with request_id q-01abc to follow it.";
    let (gw, asks) = github_gateway(t.f.d.path().join("boxes"), Some(q));
    let r = runner(gw);
    let t0 = Instant::now();
    assert!(send_as(&t, &t.ask(&sha, "refs/heads/agent/x"), Some(&r), box_passes).is_none());
    assert!(t0.elapsed() < Duration::from_secs(3), "no wait for a queued box: {:?}", t0.elapsed());
    assert_eq!(asks.lock().unwrap().len(), 1);
    assert!(off("public/microforge").is_none(), "{:?}", off("public/microforge"));
    assert!(t.log().contains("queued"), "{}", t.log());
    *BOX_COMMAND.lock().unwrap() = None;
}

#[test]
fn jobs_preparing_at_once_each_bundle_their_own_commit_and_leave_no_ref_in_mfs_repo() {
    // rev-github: one fixed BUNDLE_REF in mf's repo raced, 20 of 60 requests wrong (another job's
    // commit in the bundle, or "writing its bundle" failing).
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let a = t.ask(&sha, "refs/heads/agent/x");
    let s = t.allowed();
    let wrong = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|sc| {
        for th in 0..4 {
            let (a, s, wrong, root) = (&a, &s, &wrong, t.f.d.path());
            sc.spawn(move || {
                for i in 0..15 {
                    let dir = root.join(format!("race-{th}-{i}"));
                    let ok = match write_request(a, s, &[], &dir, &|_| {}) {
                        Ok(Ok(req)) => {
                            let heads = std::process::Command::new("git").arg("bundle").arg("list-heads").arg(dir.join(&req.bundle)).output().unwrap();
                            String::from_utf8_lossy(&heads.stdout).trim() == format!("{} {BUNDLE_REF}", req.commit)
                        }
                        _ => false,
                    };
                    if !ok {
                        wrong.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
        }
    });
    assert_eq!(wrong.load(Ordering::SeqCst), 0);
    let refs = String::from_utf8(git_out(&t.f.bare, &["for-each-ref", "--format=%(refname)"]).unwrap()).unwrap();
    assert!(!refs.contains("mf-github"), "{refs}");
}

/// A box that says what it was asked, then waits for the test to hand it a result: the GitHub box
/// that is still running. `$MF_BOX/req.json` is copied to `$MF_GITHUB_HELD/req.json`.
fn box_held(_: &BoxRequest) -> String {
    let held = HELD.lock().unwrap().clone().unwrap().display().to_string();
    format!("cp \"$MF_BOX/req.json\" '{held}/.req' && mv '{held}/.req' \"{held}/req-$(basename \"$MF_BOX\").json\"; while [ ! -e '{held}/release' ]; do sleep 0.05; done; cp '{held}/result.json' \"$MF_BOX/result.json\"")
}
static HELD: Mutex<Option<PathBuf>> = Mutex::new(None);

/// The requests boxes were given so far, once there are `n` of them.
fn held_requests(held: &Path, n: usize) -> Vec<BoxRequest> {
    let t0 = Instant::now();
    loop {
        let got: Vec<BoxRequest> = std::fs::read_dir(held)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("req-"))
            .map(|e| serde_json::from_str(&std::fs::read_to_string(e.path()).unwrap()).unwrap())
            .collect();
        if got.len() >= n {
            return got;
        }
        assert!(t0.elapsed() < Duration::from_secs(30), "no {n}th box");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_restart_while_the_github_box_runs_keeps_the_jobs_branch_and_does_not_delete_it() {
    let _one = BOXES.lock().unwrap_or_else(|e| e.into_inner());
    reset_off();
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let held = t.f.d.path().join("held");
    std::fs::create_dir_all(&held).unwrap();
    *HELD.lock().unwrap() = Some(held.clone());
    let (gw, _) = github_gateway(t.f.d.path().join("boxes"), None);
    let r = runner(gw);
    let gh = Fake::passing();
    let first = Ask { lineage: Some(42), ..t.ask(&sha, "refs/heads/agent/x") };
    // The restarted mf queues the same spool lineage again, under a new run number.
    let again = Ask { run: 6, lineage: Some(42), ..t.ask(&sha, "refs/heads/agent/x") };
    let c = db(first.db_root).unwrap();
    std::thread::scope(|s| {
        // The first mf: its box pushes, and GitHub's job runs.
        let old_mf = s.spawn(|| send_as(&t, &first, Some(&r), box_held));
        let sent = held_requests(&held, 1).remove(0);
        let repo = &t.f.bare;
        gh.push(repo, &sent.commit, &sent.branch).unwrap();
        // It dies: a new process has no box running.
        LIVE.lock().unwrap().clear();
        // Another job's box meanwhile leaves that branch alone.
        assert_eq!(leftovers(&c, "r", "public/microforge").unwrap(), Vec::<String>::new());

        let new_mf = s.spawn(|| send_as(&t, &again, Some(&r), box_held));
        let asked = held_requests(&held, 2);
        let picked = asked.into_iter().find(|q| q.pickup).expect("the second box only waits");
        assert_eq!((&picked.branch, &picked.commit), (&sent.branch, &sent.commit));
        assert!(!picked.delete.contains(&sent.branch), "{picked:?}");
        assert!(gh.deleted.lock().unwrap().is_empty(), "kept while its run runs");
        // That box's program, against the same GitHub: it sees the run through.
        let dir = t.f.d.path().join("second");
        save_request(&picked, &dir).unwrap();
        github_box(gh.as_ref(), &dir.join("req.json"), &held.join("result.json"), TEST_PATIENCE).unwrap();
        std::fs::write(held.join("release"), "").unwrap();
        let got = new_mf.join().unwrap().expect("GitHub's verdict").unwrap();
        assert!(matches!(got, Outcome::Exited(0)), "{got:?}");
        // The dead mf's thread is only the test's: its box ends with the same file.
        let _ = old_mf.join().unwrap();
    });
    assert_eq!(gh.pushes.lock().unwrap().len(), 1, "one GitHub run for the job");
    assert_eq!(*gh.deleted.lock().unwrap(), vec![gh.pushes.lock().unwrap()[0].1.clone()], "deleted after its run, once");
    assert_eq!(row(&c, &again).unwrap().unwrap().state, "done");
    assert!(t.log().contains("mf stopped while job ci/test of run 5 was on GitHub"), "{}", t.log());
    *BOX_COMMAND.lock().unwrap() = None;
}

#[test]
fn a_failed_pickup_stays_recoverable_and_old_age_does_not_prove_completion() {
    let _one = BOXES.lock().unwrap_or_else(|e| e.into_inner());
    reset_off();
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let other = t.f.commit("agent/x", None, "b.rs");
    let github = "public/microforge";
    let a = Ask { lineage: Some(42), ..t.ask(&sha, "refs/heads/agent/x") };
    let c = db(a.db_root).unwrap();
    let row_at_push = Row { branch: "mf/r/5/ci/test-1-ab".into(), commit: "c".repeat(40), run_id: Some(77), state: "pushed".into(), pushed_at: 1, started_at: None, result: None, why: None };
    put(&c, &a, &row_at_push, github).unwrap();
    for no in [Ask { sha: &other, ..a }, Ask { git_ref: "refs/heads/agent/y", ..a }, Ask { lineage: Some(43), ..a }] {
        assert!(matches!(recovery(&c, &no, github).unwrap(), Recovery::New));
    }
    assert!(recovery(&c, &a, "public/other").is_err());
    let taken = recovery(&c, &a, github).unwrap();
    assert!(matches!(taken, Recovery::Wait(_)));
    assert!(recovery(&c, &a, github).is_err(), "one caller at a time");
    drop(taken);

    let (gw, asks) = github_gateway(t.f.d.path().join("boxes"), None);
    let runner = runner(gw);
    let again = Ask { run: 6, ..a };
    assert!(send_as(&t, &again, Some(&runner), box_says_nothing).is_none());
    let later = Ask { run: 7, ..a };
    let Recovery::Wait(wait) = recovery(&c, &later, github).unwrap() else { panic!("the job is still recoverable") };
    assert_eq!((wait.branch, wait.commit, wait.run_id, wait.pushed_at), (row_at_push.branch, row_at_push.commit, Some(77), 1));
    assert_eq!(asks.lock().unwrap().len(), 1);
    assert!(leftovers(&c, "r", github).unwrap().is_empty(), "age and a failed waiter do not prove that GitHub finished");
    *BOX_COMMAND.lock().unwrap() = None;
}

#[test]
fn only_the_requeued_spool_lineage_reuses_a_github_verdict_left_before_mfs_note() {
    let _one = BOXES.lock().unwrap_or_else(|e| e.into_inner());
    reset_off();
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let a = t.ask(&sha, "refs/heads/agent/x");
    let c = db(a.db_root).unwrap();
    let job = crate::hooks::Job { repo: "r".into(), git_ref: a.git_ref.into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
    let enqueue = || {
        crate::store::spool_add(&c, &job).unwrap();
        crate::store::spool_last_id(&c).unwrap()
    };
    let spool = enqueue();
    let lineage = |id| Some(crate::store::spool_lineage(&c, id).unwrap());
    let first = Ask { lineage: lineage(spool), ..a };
    let logs = t.f.d.path().join("logs");
    let log = |run| crate::ci::log_file(&logs, run, Some(&t.job.id));
    let (gw, asks) = github_gateway(t.f.d.path().join("boxes"), None);
    let runner = runner(gw);
    *BOX_COMMAND.lock().unwrap() = Some(box_passes);
    let send_to = |a: &Ask, sandbox| send(a, &t.allowed(), &log(a.run), sandbox, &never, &t.f.d.path().join("work"), &quiet());
    assert!(matches!(send_to(&first, Some(&runner)), Some(Ok(Outcome::Exited(0)))));
    let old_out = crate::ci::out_dir(&log(first.run));
    std::fs::create_dir_all(&old_out).unwrap();
    std::fs::write(old_out.join("summary.md"), "Completed remotely").unwrap();
    // Pretend mf went down after the terminal result was saved but before posting its CI note.
    // Put the same work back at the back of the line, changing the spool row's id.
    crate::store::spool_put_back(&c, spool).unwrap();
    let moved = crate::store::spool_last_id(&c).unwrap();
    assert_ne!(moved, spool);
    let resumed = Ask { run: 6, lineage: lineage(moved), ..a };
    assert!(matches!(send_to(&resumed, None), Some(Ok(Outcome::Exited(0)))));
    assert!(std::fs::read_to_string(log(resumed.run)).unwrap().contains("reusing GitHub run 77's pass"));
    assert_eq!(std::fs::read_to_string(crate::ci::out_dir(&log(resumed.run)).join("summary.md")).unwrap(), "Completed remotely");
    assert_eq!(asks.lock().unwrap().len(), 1, "the restarted job asked for no box and made no push");

    // Same commit, branch and job, but a fresh request: it must get its own verdict.
    let ordinary = Ask { run: 7, lineage: lineage(enqueue()), ..a };
    *BOX_COMMAND.lock().unwrap() = Some(box_fails);
    assert!(matches!(send_to(&ordinary, Some(&runner)), Some(Ok(Outcome::Exited(1)))));
    assert_eq!(asks.lock().unwrap().len(), 2);
    *BOX_COMMAND.lock().unwrap() = None;
}

#[test]
fn only_the_branches_a_box_says_it_deleted_are_marked_deleted() {
    // rev-github: a box that exited 1 before its delete loop (a bad bundle) had every leftover
    // marked deleted; they stayed public and were never listed again.
    let _one = BOXES.lock().unwrap_or_else(|e| e.into_inner());
    reset_off();
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let (gw, _) = github_gateway(t.f.d.path().join("boxes"), None);
    let r = runner(gw);
    let c = db(t.ask(&sha, "refs/heads/agent/x").db_root).unwrap();
    let old = Ask { run: 1, ..t.ask(&sha, "refs/heads/agent/x") };
    put(&c, &old, &Row { branch: "mf/r/1/ci/test-1-dead".into(), commit: "c".repeat(40), run_id: Some(70), state: "terminal_left".into(), pushed_at: 1, started_at: None, result: None, why: None }, "public/microforge").unwrap();
    for (attempt, cmd) in [(1, box_bails as fn(&BoxRequest) -> String), (2, box_deletes_nothing)] {
        let a = Ask { attempt, ..t.ask(&sha, "refs/heads/agent/x") };
        let _ = send_as(&t, &a, Some(&r), cmd);
        assert_eq!(row(&c, &old).unwrap().unwrap().state, "terminal_left", "attempt {attempt}: the leftover is still there to delete");
        let mine = row(&c, &a).unwrap().unwrap();
        let state = if attempt == 1 { "pushing" } else { "terminal_left" };
        assert_eq!(mine.state, state, "attempt {attempt}: {mine:?}");
    }
    // A box that deleted them: both marked.
    let a = Ask { attempt: 3, ..t.ask(&sha, "refs/heads/agent/x") };
    assert!(send_as(&t, &a, Some(&r), box_passes).is_some());
    assert_eq!(row(&c, &old).unwrap().unwrap().state, "swept");
    assert_eq!(row(&c, &a).unwrap().unwrap().state, "done");
    *BOX_COMMAND.lock().unwrap() = None;
}

#[test]
fn a_tree_with_a_path_that_isnt_utf8_stays_home() {
    let t = setup();
    let mut c = Command::new("git").arg("--git-dir").arg(&t.f.bare).args(["hash-object", "-w", "--stdin"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    std::io::Write::write_all(&mut c.stdin.take().unwrap(), b"x").unwrap();
    let blob = String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap().trim().to_string();
    let mut line = format!("100644 blob {blob}\t").into_bytes();
    line.extend_from_slice(b"caf\xe9.rs\n");
    let mut m = Command::new("git").arg("--git-dir").arg(&t.f.bare).arg("mktree").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    std::io::Write::write_all(&mut m.stdin.take().unwrap(), &line).unwrap();
    let tree = String::from_utf8(m.wait_with_output().unwrap().stdout).unwrap().trim().to_string();
    let e = files(&t.f.bare, &tree, &[]).unwrap_err();
    assert!(format!("{e:#}").contains("isn't UTF-8"), "{e:#}");
}

#[test]
fn a_candidates_queue_mf_cant_read_is_an_error_never_an_empty_queue() {
    // rev-github: places() read an unreadable mf.db as an empty queue, so a queued branch kept
    // home went unchecked and its tree public. try_job runs the job here on this Err.
    let t = setup();
    let sha = t.main.clone();
    let read = || crate::queue_inputs::read(&t.f.forge, &t.f.bare, "r", "refs/mf/queue/1", &sha);
    assert!(read().unwrap().rows.is_empty());
    let db = t.f.forge.root.dir.join(crate::store::FILE);
    std::fs::write(&db, b"not a database, not at all: a file of plain words long enough to be read").unwrap();
    assert!(read().is_err());
}

/// The server's github.toml: without an exact entry for the repo and its GitHub repo, nothing
/// goes to GitHub and the job's log says why.
#[test]
fn a_server_list_that_does_not_allow_the_pair_sends_nothing_to_github() {
    for (server, want) in [
        (None, "github.toml is missing"),
        (Some("[repos]\nr = \"someone/else\"\n"), "lists someone/else for r, not public/microforge"),
        (Some("[repos]\nother = \"public/microforge\"\n"), "r is not listed in github.toml"),
        (Some("[repos]\nr = \"public/microforge\"\nother = \"Public/MicroForge\"\n"), "both name GitHub repo"),
        (Some("[repos]\nr = \"public/microforge\"\n[extra]\nx = 1\n"), "unknown"),
        (Some("[repos]\nr = \"public/microforge/extra\"\n"), "owner/name"),
        (Some("[repos]\nr = \"public/microforge\n"), "github.toml is unreadable"),
    ] {
        let t = setup();
        let file = t.f.forge.root.config.with_file_name("github.toml");
        match server {
            Some(text) => std::fs::write(&file, text).unwrap(),
            None => std::fs::remove_file(&file).unwrap(),
        }
        let sha = t.f.commit("agent/x", Some("main"), "a.rs");
        let gh = Fake::passing();
        let ran = go(&gh, &t.ask(&sha, "refs/heads/agent/x"), &t.log);
        assert!(matches!(&ran, Ran::Home(_)), "{server:?}: {ran:?}");
        assert!(gh.pushes.lock().unwrap().is_empty(), "{server:?}: a push");
        let log = t.log();
        assert!(log.contains("runs here, not on GitHub") && log.contains(want), "{server:?}: {log}");
    }
}

#[test]
fn a_second_repo_naming_the_same_github_repo_sends_no_test_box_or_request() {
    let t = setup();
    let other = t.f.forge.root.repo_path("other").unwrap();
    let o = Command::new("git").args(["init", "--quiet", "--bare"]).arg(&other).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let o = Command::new("git").arg("--git-dir").arg(&other).args(["fetch", "--quiet", &t.f.bare.to_string_lossy(), "refs/heads/main:refs/heads/main"]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let main = git_in(&other, &["rev-parse", "main"]);
    let work = t.f.d.path().join("work");
    let (gw, asks) = github_gateway(t.f.d.path().join("boxes"), None);
    let r = runner(gw);
    let ctx = crate::ci::JobCtx {
        forge: t.f.forge.as_ref(),
        repo_name: "other",
        run: 6,
        attempt: 1,
        may_publish: true,
        hold_publish: false,
        repo: &other,
        sha: &main,
        git_ref: "refs/heads/agent/x",
        candidate: None,
        main: Some(&main),
        work: &work,
        scheduled: false,
        mark: "",
        queue_run: false,
        retry: None,
    };
    assert!(try_job(&ctx, &t.job, &t.log, Duration::from_secs(60), Some(&r), None, &never, &quiet()).is_none());
    assert!(asks.lock().unwrap().is_empty(), "no box asked for: {:?}", asks.lock().unwrap());
    assert!(work.read_dir().is_err() || work.read_dir().unwrap().next().is_none(), "no request written");
    assert!(t.log().contains("other is not listed in github.toml"), "{}", t.log());
}

#[test]
fn a_branchs_own_github_file_changes_nothing() {
    // The server allows r -> public/microforge: a branch's files naming another GitHub repo change nothing.
    let t = setup();
    t.f.commit_file("agent/x", Some("main"), SETTING, "repo = \"evil/other\"\njobs = [\"ci/test\"]\n");
    t.f.commit_file("agent/x", None, "github.toml", "[repos]\nr = \"evil/other\"\n");
    let sha = t.f.commit("agent/x", None, "a.rs");
    let gh = Fake::passing();
    assert!(matches!(go(&gh, &t.ask(&sha, "refs/heads/agent/x"), &t.log), Ran::Done(Outcome::Exited(0))), "{}", t.log());
    assert_eq!(gh.pushes.lock().unwrap().len(), 1);
    // The server denies r: a branch's own copy allowing it changes nothing either.
    let t = setup();
    t.f.commit_file("agent/x", Some("main"), "github.toml", "[repos]\nr = \"public/microforge\"\n");
    t.f.commit_file("agent/x", None, SETTING, "repo = \"public/microforge\"\njobs = [\"ci/test\"]\n");
    let sha = t.f.commit("agent/x", None, "a.rs");
    std::fs::remove_file(t.f.forge.root.config.with_file_name("github.toml")).unwrap();
    let gh = Fake::passing();
    let ran = go(&gh, &t.ask(&sha, "refs/heads/agent/x"), &t.log);
    assert!(matches!(ran, Ran::Home(_)), "{ran:?}");
    assert!(gh.pushes.lock().unwrap().is_empty());
}

#[test]
fn the_shipped_github_toml_lists_the_public_repos() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/wicket/program/github.toml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let repos = GithubRepos::parse(&text).unwrap();
    let got: Vec<(&str, &str)> = repos.repos.iter().map(|(r, gh)| (r.as_str(), gh.as_str())).collect();
    assert_eq!(got, [("ducat", "public/ducat"), ("footprint", "public/footprint"), ("ma", "public/ma"), ("microforge", "public/microforge"), ("oval", "public/oval"), ("pen", "public/pen")], "{text}");
}

#[test]
fn a_listed_repo_without_a_github_setting_sends_nothing_to_github() {
    // A repo named in the server's github.toml whose main has no .mf/github.toml does nothing at
    // all: no GitHub job box or request, and no push-main box.
    let t = setup_with("");
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let gh = Fake::passing();
    let ran = go(&gh, &t.ask(&sha, "refs/heads/agent/x"), &t.log);
    assert!(matches!(ran, Ran::Home(_)), "{ran:?}");
    assert!(gh.pushes.lock().unwrap().is_empty());
    assert!(Allowed::check(&t.f.forge.root, "r", &t.f.bare).unwrap().is_none());
}

#[test]
fn the_github_repos_parser_refuses_unknown_tables_bad_names_and_duplicates() {
    for (text, want) in [
        ("", "no [repos]"),
        ("repos = \"x\"\n", "[repos] must be a table"),
        ("[repos]\nr = \"public/microforge\"\n[extra]\nx = 1\n", "unknown"),
        ("[repos]\n\"../r\" = \"public/microforge\"\n", "invalid repo name"),
        ("[repos]\nr = \"public\"\n", "owner/name"),
        ("[repos]\nr = \"public/microforge/extra\"\n", "owner/name"),
        ("[repos]\nr = 3\n", "must be a string owner/name"),
        ("[repos]\nr = \"public/microforge\"\nother = \"PUBLIC/MICROFORGE\"\n", "both name GitHub repo"),
    ] {
        let e = format!("{:#}", GithubRepos::parse(text).unwrap_err());
        assert!(e.contains(want), "{text:?}: {e}");
    }
    let empty = GithubRepos::parse("[repos]\n").unwrap();
    assert!(empty.repos.is_empty());
    let one = GithubRepos::parse("[repos]\nr = \"public/microforge\"\n").unwrap();
    assert_eq!(one.get("r"), Some("public/microforge"));
    assert_eq!(one.get("other"), None);
}

#[test]
fn a_denial_is_logged_once_per_repo_and_reason_and_cleared_when_allowed() {
    let t = setup();
    let file = t.f.forge.root.config.with_file_name(REPOS_FILE);
    let key = denial_key(&t.f.forge.root, "r");
    std::fs::write(&file, "[repos]\nother = \"public/microforge\"\n").unwrap();
    assert!(Allowed::check(&t.f.forge.root, "r", &t.f.bare).is_err());
    let last = |k: &str| DENIED.get().unwrap().lock().unwrap().get(k).cloned();
    assert_eq!(last(&key).as_deref(), Some("r is not listed in github.toml"));
    // Same reason again leaves the one record; a new reason replaces it.
    assert!(Allowed::check(&t.f.forge.root, "r", &t.f.bare).is_err());
    assert_eq!(last(&key).as_deref(), Some("r is not listed in github.toml"));
    std::fs::write(&file, "[repos]\nr = \"someone/else\"\n").unwrap();
    assert!(Allowed::check(&t.f.forge.root, "r", &t.f.bare).is_err());
    assert!(last(&key).is_some_and(|e| e.contains("lists someone/else for r")));
    // Allowed clears it for a later denial to be logged again.
    std::fs::write(&file, "[repos]\nr = \"public/microforge\"\n").unwrap();
    assert!(Allowed::check(&t.f.forge.root, "r", &t.f.bare).unwrap().is_some());
    assert_eq!(last(&key), None);
}

#[test]
fn github_request_main_uses_the_server_list_and_names_why_it_stays_home() {
    let t = setup();
    let main = t.main.clone();
    std::fs::remove_file(t.f.forge.root.config.with_file_name(REPOS_FILE)).unwrap();
    let dir = t.f.d.path().join("req");
    let e = github_request_main(&t.f.bare, &t.f.forge.root, &main, "main", "ci/test", 1, &dir).unwrap_err().to_string();
    assert!(e.contains("it stays home: github.toml is missing"), "{e}");
    assert!(!dir.join("req.json").exists());
    assert_eq!(root_for_repo(&t.f.bare).unwrap().dir, t.f.forge.root.dir);
}

#[test]
fn a_manual_github_request_refuses_a_root_live_in_another_box() {
    let t = setup();
    let root = &t.f.forge.root;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
    std::fs::write(root.dir.join("serve.lock"), format!("other-box-fixture:1:ab\n{now}\n")).unwrap();
    let dir = t.f.d.path().join("req");
    let e = github_request_main(&t.f.bare, root, &t.main, "main", "ci/test", 1, &dir).unwrap_err();
    assert!(e.to_string().contains("from another box or machine"), "{e:#}");
    assert!(!dir.exists());
}

// mf-x4dd: a GitHub job's $MF_OUT.

use super::artifact::{self, OutSaid};

const DEFLATED: zip::CompressionMethod = zip::CompressionMethod::Deflated;

fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, bytes) in entries {
        w.start_file(*name, zip::write::SimpleFileOptions::default().compression_method(DEFLATED)).unwrap();
        w.write_all(bytes).unwrap();
    }
    w.finish().unwrap().into_inner()
}

/// GitHub's list: run 77's one artifact, of `size` bytes.
fn listing(size: u64) -> serde_json::Value {
    serde_json::json!({"total_count": 1, "artifacts": [{"id": 9, "name": "mf-out-1", "size_in_bytes": size, "workflow_run": {"id": 77}}]})
}

fn with_artifact(conclusion: &str, zip: Vec<u8>) -> Arc<Fake> {
    let f = Fake::with(conclusion);
    *f.listed.lock().unwrap() = Some(listing(zip.len() as u64));
    *f.zip.lock().unwrap() = zip;
    f.pushes.lock().unwrap().push(("c".repeat(40), "mf/r/x".into()));
    f
}

/// What `fetch` says of `gh`'s artifact, the tar it left, and its lines.
fn fetched(gh: &Fake) -> (Option<OutSaid>, Option<Vec<u8>>, String) {
    let d = tempfile::tempdir().unwrap();
    let said = Mutex::new(String::new());
    let got = artifact::fetch(gh, 77, d.path(), Duration::from_secs(60), Duration::from_millis(1), &|t| said.lock().unwrap().push_str(t));
    assert!(!d.path().join("out.zip").exists(), "no zip is left behind");
    (got, std::fs::read(d.path().join("out.tar")).ok(), said.into_inner().unwrap())
}

fn refused_for(gh: &Fake, why: &str) {
    let (got, tar, _) = fetched(gh);
    assert!(matches!(&got, Some(OutSaid::Dropped(w)) if w.contains(why)), "{why}: {got:?}");
    assert!(tar.is_none(), "{why}: nothing is kept");
}

#[test]
fn the_boxs_fetch_takes_the_one_tar_of_the_one_artifact_and_nothing_else() {
    let tar = b"not looked into here".to_vec();
    let gh = with_artifact("success", zip_of(&[("mf-out.tar", &tar)]));
    let (got, kept, said) = fetched(&gh);
    assert_eq!((got, kept.as_deref(), said.as_str()), (Some(OutSaid::Got(tar.len() as u64)), Some(tar.as_slice()), ""));

    // A wrapper without the upload, or a job that got nowhere: one line, and nothing for mf.
    let none = Fake::passing();
    none.pushes.lock().unwrap().push(("c".repeat(40), "mf/r/x".into()));
    let (got, kept, said) = fetched(&none);
    assert!(got.is_none() && kept.is_none(), "{got:?}");
    assert_eq!(said.lines().count(), 1, "{said}");

    refused_for(&with_artifact("success", zip_of(&[("mf-out.tar", b"a"), ("other", b"b")])), "2 entries");
    refused_for(&with_artifact("success", zip_of(&[])), "0 entries");
    for name in ["other.tar", "../mf-out.tar", "/mf-out.tar", "d/mf-out.tar"] {
        refused_for(&with_artifact("success", zip_of(&[(name, b"a")])), "other than the file mf-out.tar");
    }
    let mut link = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    link.add_symlink("mf-out.tar", "/etc/passwd", zip::write::SimpleFileOptions::default()).unwrap();
    refused_for(&with_artifact("success", link.finish().unwrap().into_inner()), "other than the file");
    let mut dir = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    dir.add_directory("mf-out.tar", zip::write::SimpleFileOptions::default()).unwrap();
    refused_for(&with_artifact("success", dir.finish().unwrap().into_inner()), "other than the file");
    refused_for(&with_artifact("success", b"PK nothing of a zip".to_vec()), "doesn't read");
    refused_for(&with_artifact("success", zip_of(&[("mf-out.tar", &b"PK\x01\x02".repeat(2000))]).into_iter().chain(b"PK\x01\x02".repeat(1001)).collect()), "too many files");

    // The download, and GitHub's list of it.
    let gh = with_artifact("success", zip_of(&[("mf-out.tar", b"a")]));
    gh.no_download.store(true, Ordering::SeqCst);
    refused_for(&gh, "HTTP 410");
    let gh = with_artifact("success", zip_of(&[("mf-out.tar", b"a")]));
    gh.panics.store(true, Ordering::SeqCst);
    refused_for(&gh, "panicked");
    let one = listing(10)["artifacts"][0].clone();
    let with = |key: &str, v: serde_json::Value| {
        let mut l = listing(10);
        l["artifacts"][0][key] = v;
        l
    };
    for (listed, why) in [
        (serde_json::json!({"total_count": 2, "artifacts": [one.clone(), one.clone()]}), "lists 2 artifacts"),
        (serde_json::json!({"total_count": 2, "artifacts": [one.clone()]}), "not the one artifact"),
        (with("name", "mf-out-2".into()), "not the one artifact"),
        (with("workflow_run", serde_json::json!({"id": 76})), "not the one artifact"),
        (with("size_in_bytes", (crate::ci_spawn::OUT_TAR_MAX + 1).into()), "more than 64 MiB"),
        (serde_json::json!({"message": "Not Found"}), "has no artifacts"),
    ] {
        let gh = with_artifact("success", zip_of(&[("mf-out.tar", b"a")]));
        *gh.listed.lock().unwrap() = Some(listed);
        refused_for(&gh, why);
    }
}

#[test]
fn a_zip_bomb_and_a_size_that_lies_are_cut_at_the_cap() {
    let big = vec![0u8; crate::ci_spawn::OUT_TAR_MAX as usize + 1];
    // It says its size, over the cap.
    let honest = zip_of(&[("mf-out.tar", &big)]);
    refused_for(&with_artifact("success", honest.clone()), "more than 64 MiB");
    // It says 10 bytes, in its central directory and where the data starts: the bytes unpacked
    // are what is counted.
    let lie = |mut z: Vec<u8>| {
        let central = z.windows(4).rposition(|w| w == b"PK\x01\x02").unwrap();
        z[central + 24..central + 28].copy_from_slice(&10u32.to_le_bytes());
        z
    };
    refused_for(&with_artifact("success", lie(honest)), "");
    refused_for(&with_artifact("success", lie(zip_of(&[("mf-out.tar", &[7u8; 4096])]))), "");
    // A download past the cap, whatever GitHub listed.
    let gh = with_artifact("success", big);
    *gh.listed.lock().unwrap() = Some(listing(10));
    refused_for(&gh, "more than 64 MiB");
}

#[test]
fn fetch_respects_its_deadline_on_the_run_and_artifact_requests() {
    // The run and artifact-list calls get only the time the fetch has left, and a failed call
    // does not sleep past the deadline for its retry (mf-uz8b).
    let gh = with_artifact("success", zip_of(&[("mf-out.tar", b"a")]));
    let d = tempfile::tempdir().unwrap();
    let limit = Duration::from_secs(9);
    let got = artifact::fetch(gh.as_ref(), 77, d.path(), limit, Duration::from_millis(1), &|_| {});
    assert!(matches!(got, Some(OutSaid::Got(1))), "{got:?}");
    for (what, limits) in [("run", &gh.run_limits), ("artifacts", &gh.artifact_limits)] {
        let limits = limits.lock().unwrap();
        assert_eq!(limits.len(), 1, "{what}: one call");
        assert!(limits[0] > Duration::ZERO && limits[0] <= limit, "{what}: bounded by the fetch limit {limit:?}: {:?}", limits[0]);
    }

    // A failed first run is retried with the time left after the pause, not the original limit.
    let gh = with_artifact("success", zip_of(&[("mf-out.tar", b"a")]));
    gh.run_fails.store(1, Ordering::SeqCst);
    let d = tempfile::tempdir().unwrap();
    let limit = Duration::from_secs(10);
    let pause = Duration::from_millis(200);
    let got = artifact::fetch(gh.as_ref(), 77, d.path(), limit, pause, &|_| {});
    assert!(matches!(got, Some(OutSaid::Got(1))), "{got:?}");
    let limits = gh.run_limits.lock().unwrap();
    assert_eq!(limits.len(), 2, "the failed run was retried once");
    assert!(limits[0] <= limit && limits[0] > Duration::from_secs(9), "the first call gets the fetch limit: {:?}", limits[0]);
    assert!(limits[1] <= limit - pause && limits[1] < limits[0], "the retry gets the remaining time, not the original limit: {:?}", limits[1]);
    drop(limits);
    let artifacts = gh.artifact_limits.lock().unwrap();
    assert_eq!(artifacts.len(), 1);
    assert!(artifacts[0] <= limit - pause && artifacts[0] > Duration::ZERO, "the artifact list gets the remaining time: {:?}", artifacts[0]);

    // A failing run: the 6 s retry pause would pass the 5 s deadline, so there is no sleep/retry.
    let gh = Fake::with("success");
    gh.silent.store(true, Ordering::SeqCst);
    let d = tempfile::tempdir().unwrap();
    let t = Instant::now();
    let got = artifact::fetch(gh.as_ref(), 77, d.path(), Duration::from_secs(5), Duration::from_secs(6), &|_| {});
    assert!(matches!(got, Some(OutSaid::Dropped(_))), "{got:?}");
    assert!(t.elapsed() < Duration::from_secs(1), "no sleep past the fetch deadline: {:?}", t.elapsed());
    assert_eq!(gh.run_limits.lock().unwrap().len(), 1, "no retry past the deadline");
    assert!(gh.artifact_limits.lock().unwrap().is_empty());

    // A failing artifact list: the same bound.
    let gh = with_artifact("success", zip_of(&[("mf-out.tar", b"a")]));
    gh.silent_list.store(true, Ordering::SeqCst);
    let d = tempfile::tempdir().unwrap();
    let t = Instant::now();
    let got = artifact::fetch(gh.as_ref(), 77, d.path(), Duration::from_secs(5), Duration::from_secs(6), &|_| {});
    assert!(matches!(got, Some(OutSaid::Dropped(_))), "{got:?}");
    assert!(t.elapsed() < Duration::from_secs(1), "no sleep past the fetch deadline: {:?}", t.elapsed());
    assert_eq!(gh.artifact_limits.lock().unwrap().len(), 1, "no retry past the deadline");
}

#[test]
fn after_fetch_covers_sending_the_out_tar_and_the_result() {
    let sleeps = |n: u64| n * (n - 1) / 2;
    let out_relinks = RELINK_LIMIT_S * (OUT_SEND_TRIES - 1);
    let result_relinks = RELINK_LIMIT_S * (RESULT_SEND_TRIES - 1);
    let worst = OUT_SEND_TRIES * OUT_SEND_LIMIT_S + sleeps(OUT_SEND_TRIES) + out_relinks + RESULT_SEND_TRIES * RESULT_SEND_LIMIT_S + sleeps(RESULT_SEND_TRIES) + result_relinks;
    assert!(artifact::AFTER_FETCH >= Duration::from_secs(worst), "AFTER_FETCH {:?} must cover run.sh's {}s worst case of sending out.tar ({} tries, {}s each, {} relink(s) <= {}s) then result.json ({} tries, {}s each, {} relink(s) <= {}s)", artifact::AFTER_FETCH, worst, OUT_SEND_TRIES, OUT_SEND_LIMIT_S, OUT_SEND_TRIES - 1, RELINK_LIMIT_S, RESULT_SEND_TRIES, RESULT_SEND_LIMIT_S, RESULT_SEND_TRIES - 1, RELINK_LIMIT_S);
    // The generated script uses these same limits, no relink after the last try, and .mf-feed
    // honours the call-site timeout.
    let d = tempfile::tempdir().unwrap();
    let req = BoxRequest { repo: "o/r".into(), branch: "mf/r/1/ci/test-1-ab".into(), commit: "a".repeat(40), bundle: "commit.bundle".into(), timeout_s: 60, sweep_prefix: None, live: vec![], delete: vec![], main: false, pickup: false, known_run: None };
    write_payload(d.path(), &req).unwrap();
    let script = std::fs::read_to_string(d.path().join("run.sh")).unwrap();
    let out_tries = (1..=OUT_SEND_TRIES).map(|i| i.to_string()).collect::<Vec<_>>().join(" ");
    let result_tries = (1..=RESULT_SEND_TRIES).map(|i| i.to_string()).collect::<Vec<_>>().join(" ");
    assert!(script.contains(&format!("for i in {out_tries}; do")), "{script}");
    assert!(script.contains(&format!("for i in {result_tries}; do")), "{script}");
    assert!(script.contains(&format!("--max-time {} --noproxy '*' -H 'Expect:' -T \"$MF_BOX/out.tar\"", OUT_SEND_LIMIT_S)), "{script}");
    assert!(script.contains(&format!("--max-time {} --noproxy '*' -H 'Expect:' -T \"$MF_BOX/result.json\"", RESULT_SEND_LIMIT_S)), "{script}");
    assert_eq!(script.matches(&format!("MF_FEED_TIMEOUT={RELINK_LIMIT_S} bash \"$MF_BOX/.mf-feed\"")).count(), 2, "{script}");
    assert!(script.contains(&format!("[ \"$i\" != \"{OUT_SEND_TRIES}\" ]")), "{script}");
    assert!(script.contains(&format!("[ \"$i\" != \"{RESULT_SEND_TRIES}\" ]")), "{script}");
    assert!(crate::ci_spawn::BOOT.contains("MF_FEED_TIMEOUT:-60"), "the relink timeout is an env override in .mf-feed");
}

#[test]
fn the_box_fetches_after_the_verdict_and_says_so_in_its_result() {
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let a = t.ask(&sha, "refs/heads/agent/x");
    let tar = b"the tar".to_vec();
    for (conclusion, broken) in [("success", false), ("failure", false), ("success", true), ("failure", true)] {
        let zip = if broken { b"nothing".to_vec() } else { zip_of(&[("mf-out.tar", &tar)]) };
        let gh = with_artifact(conclusion, zip);
        gh.pushes.lock().unwrap().clear();
        let dir = t.f.d.path().join(format!("box-{conclusion}-{broken}"));
        let req = write_request(&a, &t.allowed(), &[], &dir, &|_| {}).unwrap().unwrap();
        let res = github_box(gh.as_ref(), &dir.join("req.json"), &dir.join("result.json"), TEST_PATIENCE).unwrap();
        let want = if conclusion == "success" { "pass" } else { "fail" };
        assert_eq!(res.conclusion, want, "broken={broken}");
        assert_eq!(matches!(res.out, Some(OutSaid::Got(7))), !broken, "{:?}", res.out);
        assert_eq!(std::fs::read(dir.join("out.tar")).ok(), (!broken).then(|| tar.clone()));
        assert_eq!(read_box_result(&dir.join("result.json"), &req).unwrap().out, res.out);
    }
}

/// A box that leaves `make`'s tar where the GitHub box leaves the run's, and its result.
fn box_with(r: &BoxRequest, conclusion: &str, out: Option<OutSaid>, make: &str) -> String {
    let res = BoxResult { commit: r.commit.clone(), branch: r.branch.clone(), run_id: Some(77), conclusion: conclusion.into(), why: None, deleted: vec![r.branch.clone()], terminal: true, out };
    format!("cd \"$MF_BOX\" && mkdir -p o && ( {make} ) && printf '%s' '{}' > \"$MF_BOX/result.json\"", serde_json::to_string(&res).unwrap())
}

const REPORT: &str = r##"mkdir o/artifacts o/empty && echo "<testsuites><testsuite name=\"s\" tests=\"1\"><testcase classname=\"c\" name=\"t\"><failure message=\"boom\">at src/a.rs:1</failure></testcase></testsuite></testsuites>" > o/artifacts/junit.xml && echo "# Said" > o/summary.md && echo h > o/.hidden && tar -C o -cf "$MF_BOX/out.tar" ."##;

fn out_passes(r: &BoxRequest) -> String {
    box_with(r, "pass", Some(OutSaid::Got(1)), REPORT)
}
fn out_fails(r: &BoxRequest) -> String {
    box_with(r, "fail", Some(OutSaid::Got(1)), REPORT)
}
fn out_link(r: &BoxRequest) -> String {
    box_with(r, "pass", Some(OutSaid::Got(1)), r#"echo k > o/kept && ln -s /etc/passwd o/link && tar -C o -cf "$MF_BOX/out.tar" ."#)
}
fn out_climbs(r: &BoxRequest) -> String {
    box_with(r, "pass", Some(OutSaid::Got(1)), r#"echo k > o/kept && tar -C o -P --transform 's,kept,../kept,' -cf "$MF_BOX/out.tar" kept"#)
}
fn out_no_tar(r: &BoxRequest) -> String {
    box_with(r, "pass", Some(OutSaid::Got(1)), r#"echo k > "$MF_BOX/out.tar""#)
}
fn out_empty_tar(r: &BoxRequest) -> String {
    box_with(r, "fail", Some(OutSaid::Got(0)), r#": > "$MF_BOX/out.tar""#)
}
fn out_empty_tar_one(r: &BoxRequest) -> String {
    box_with(r, "fail", Some(OutSaid::Got(1)), r#": > "$MF_BOX/out.tar""#)
}
fn out_lost(r: &BoxRequest) -> String {
    box_with(r, "pass", Some(OutSaid::Got(1)), "true")
}
fn out_dropped(r: &BoxRequest) -> String {
    box_with(r, "fail", Some(OutSaid::Dropped("its zip says no".into())), "true")
}
fn out_none(r: &BoxRequest) -> String {
    box_with(r, "pass", None, "true")
}
fn out_home(r: &BoxRequest) -> String {
    box_with(r, "home", Some(OutSaid::Got(1)), r#"echo k > o/kept && tar -C o -cf "$MF_BOX/out.tar" ."#)
}

#[test]
fn mf_reads_the_boxs_tar_as_a_home_jobs_and_the_verdict_never_changes() {
    let _one = BOXES.lock().unwrap_or_else(|e| e.into_inner());
    reset_off();
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let (gw, _) = github_gateway(t.f.d.path().join("boxes"), None);
    let r = runner(gw);
    let out = crate::ci::out_dir(&t.log);
    let note = t.log.with_extension("out-note");
    let mut attempt = 0;
    let mut go = |cmd: fn(&BoxRequest) -> String| {
        attempt += 1;
        let _ = std::fs::remove_dir_all(&out);
        let _ = std::fs::remove_file(&note);
        std::fs::write(&t.log, "").unwrap();
        send_as(&t, &Ask { attempt, ..t.ask(&sha, "refs/heads/agent/x") }, Some(&r), cmd)
    };

    for (cmd, code) in [(out_passes as fn(&BoxRequest) -> String, 0), (out_fails, 1)] {
        // A report that names a failure changes nothing of a pass.
        let got = go(cmd).expect("a verdict").unwrap();
        assert!(matches!(got, Outcome::Exited(c) if c == code), "{got:?}");
        assert!(out.join("artifacts/junit.xml").is_file() && out.join(".hidden").is_file() && out.join("empty").is_dir(), "{}", t.log());
        assert!(t.log().contains("$MF_OUT: kept 3 file(s)"), "{}", t.log());
        let report = crate::ci::job_report(&t.log);
        assert_eq!(report.failed.len(), 1, "{:?}", report.wrong);
        assert_eq!(crate::ci::job_summary(&t.log).as_deref(), Some("Said"));
    }

    // A link or a path out refuses the whole tar, as a home box's does.
    for (cmd, why) in [
        (out_link as fn(&BoxRequest) -> String, "./link: only plain files and directories"),
        (out_climbs, "../kept: only plain files and directories"),
        (out_no_tar, "it is not a plain tar"),
        (out_empty_tar_one, "it is not a plain tar"),
        (out_lost, "it never reached mf"),
        (out_dropped, "its zip says no"),
    ] {
        assert!(go(cmd).expect("a verdict").is_ok());
        assert!(t.log().contains("$MF_OUT: kept nothing:") && t.log().contains(why), "{why}: {}", t.log());
        assert!(!out.exists() && note.exists(), "{why}");
    }
    assert!(matches!(go(out_dropped).expect("a verdict"), Ok(Outcome::Exited(1))));

    // A checkout that failed leaves an empty out.tar from the pack step: that is no $MF_OUT, not
    // a malformed tar, and the verdict stays the failed job's.
    let got = go(out_empty_tar).expect("a verdict");
    assert!(matches!(got, Ok(Outcome::Exited(1))), "{got:?}");
    assert!(!t.log().contains("not a plain tar") && !t.log().contains("$MF_OUT"), "{}", t.log());

    // No artifact (the box said its line): mf adds nothing, not to the log nor the summary.
    go(out_none).expect("a verdict").unwrap();
    assert!(!t.log().contains("$MF_OUT") && !out.exists() && !note.exists(), "{}", t.log());
    // A job that comes home keeps nothing of GitHub's: it writes its own.
    assert!(go(out_home).is_none());
    assert!(!out.exists(), "{}", t.log());
    *BOX_COMMAND.lock().unwrap() = None;
}

#[test]
fn the_download_follows_githubs_redirect_and_its_errors_never_show_the_signed_url() {
    let store = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let store_url = format!("http://127.0.0.1:{}/blob?sig=SECRET", store.server_addr().to_ip().unwrap().port());
    let api = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let api_url = format!("http://127.0.0.1:{}", api.server_addr().to_ip().unwrap().port());
    std::thread::spawn(move || {
        for _ in 0..3 {
            let req = api.recv().unwrap();
            let url = req.url().to_string();
            if url == "/repos/o/r/actions/runs/77/artifacts?name=mf-out-1&per_page=10" {
                req.respond(tiny_http::Response::from_string(listing(3).to_string())).unwrap();
            } else {
                assert_eq!(url, "/repos/o/r/actions/artifacts/9/zip");
                let to = tiny_http::Header::from_bytes("Location", store_url.as_str()).unwrap();
                req.respond(tiny_http::Response::empty(302).with_header(to)).unwrap();
            }
        }
    });
    std::thread::spawn(move || {
        store.recv().unwrap().respond(tiny_http::Response::from_string("zip")).unwrap();
        store.recv().unwrap().respond(tiny_http::Response::empty(403)).unwrap();
    });
    let gh = Http { api: api_url, git: String::new(), repo: "o/r".into(), ca: None, agent: ureq::AgentBuilder::new().timeout(Duration::from_secs(5)).redirects(3).build(), format: "sha1" };
    assert_eq!(gh.artifacts(77, "mf-out-1", Duration::from_secs(5)).unwrap(), listing(3));
    let mut body = String::new();
    gh.artifact_zip(9, Duration::from_secs(5)).unwrap().read_to_string(&mut body).unwrap();
    assert_eq!(body, "zip");
    let e = format!("{:#}", gh.artifact_zip(9, Duration::from_secs(5)).err().unwrap());
    assert!(e.contains("HTTP 403") && e.contains("/blob") && !e.contains("SECRET"), "{e}");
}

#[test]
fn http_run_and_artifacts_stop_at_their_limit_before_headers_and_mid_body() {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::Arc;
    for (what, mid_body) in [("run", false), ("run", true), ("artifacts", false), ("artifacts", true)] {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}", l.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_server = stop.clone();
        let server = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut req = Vec::new();
            let mut b = [0u8; 1024];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut b).unwrap_or(0);
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&b[..n]);
            }
            if mid_body {
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"id\":").unwrap();
                s.flush().unwrap();
            }
            let t = Instant::now();
            while !stop_server.load(Ordering::SeqCst) && t.elapsed() < Duration::from_secs(6) {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let gh = Http { api, git: String::new(), repo: "o/r".into(), ca: None, agent: ureq::AgentBuilder::new().timeout(Duration::from_secs(5)).build(), format: "sha1" };
        let t = Instant::now();
        let res = if what == "run" { gh.run(77, Duration::from_millis(200)).map(|_| ()) } else { gh.artifacts(77, "mf-out-1", Duration::from_millis(200)).map(|_| ()) };
        let elapsed = t.elapsed();
        stop.store(true, Ordering::SeqCst);
        server.join().unwrap();
        assert!(res.is_err(), "{what} mid_body={mid_body}: must fail at 200ms");
        assert!(elapsed < Duration::from_secs(2), "{what} mid_body={mid_body}: took {elapsed:?}, not its 200ms limit");
    }
}

#[test]
fn the_wrapper_uploads_what_mf_looks_for() {
    let w = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(WRAPPER)).unwrap();
    let doc: serde_yaml::Value = serde_yaml::from_str(&w).unwrap();
    let steps = doc["jobs"]["job"]["steps"].as_sequence().unwrap();
    let [.., job, pack, upload] = steps.as_slice() else { panic!("{w}") };
    assert_eq!(job["name"], "the job");
    for s in [pack, upload] {
        assert_eq!((s["if"].as_str(), s["continue-on-error"].as_bool()), (Some("always()"), Some(true)), "{w}");
    }
    assert_eq!(pack["run"].as_str(), Some(format!(r#"tar -C "$RUNNER_TEMP/out" -cf "$RUNNER_TEMP/{}" ."#, artifact::ENTRY).as_str()));
    assert_eq!(upload["with"]["name"].as_str(), Some(format!("{}-${{{{ github.run_attempt }}}}", artifact::ARTIFACT).as_str()));
    assert_eq!(upload["with"]["path"].as_str(), Some(format!("${{{{ runner.temp }}}}/{}", artifact::ENTRY).as_str()));
    let action = upload["uses"].as_str().unwrap().strip_prefix("actions/upload-artifact@").unwrap();
    assert!(action.len() == 40 && action.chars().all(|c| c.is_ascii_hexdigit()), "pinned by commit: {action}");
    assert_eq!(upload["with"]["retention-days"].as_u64(), Some(1));
}

// mf-91te: the GitHub box's reports of its run.

/// GitHub's answers for mf's push of `commit` to `branch`: the run, and its one job.
fn facts(commit: &str, branch: &str, status: &str, job_status: &str) -> serde_json::Value {
    let done = job_status == "completed";
    serde_json::json!({
        "run": { "id": 77, "run_attempt": 1, "head_sha": commit, "head_branch": branch, "event": "push", "path": WORKFLOW_PATH,
            "repository": { "full_name": "public/microforge" }, "status": status, "conclusion": if done { Some("success") } else { None } },
        "jobs": { "jobs": [{ "run_id": 77, "run_attempt": 1, "head_sha": commit, "name": "job", "status": job_status,
            "conclusion": if done { Some("success") } else { None }, "created_at": "2099-01-01T00:00:00Z", "started_at": "2099-01-01T00:01:00Z",
            "completed_at": if done { Some("2099-01-01T00:03:00Z") } else { None } }] },
    })
}

static HOLD: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// A box that reports a run of another commit, then its run running; then, once let go, passed.
fn box_reports(r: &BoxRequest) -> String {
    let dir = HOLD.lock().unwrap().clone().unwrap();
    let say = |name: &str, v: serde_json::Value| format!("printf '%s' '{v}' | curl -sSf --max-time 5 --noproxy '*' --data-binary @- \"$MF_FEED/progress\" >/dev/null 2>&1 && echo '{name} taken' || echo '{name} refused'");
    let wait = |f: &str| format!("for i in $(seq 600); do [ -e '{}' ] && break; sleep 0.05; done", dir.join(f).display());
    [
        say("other", facts(&"e".repeat(40), &r.branch, "in_progress", "in_progress")),
        say("running", facts(&r.commit, &r.branch, "in_progress", "in_progress")),
        wait("go"),
        say("done", facts(&r.commit, &r.branch, "completed", "completed")),
        box_passes(r),
    ]
    .join("\n")
}

#[test]
fn the_github_boxs_reports_reach_mf_mid_run_and_at_the_end() {
    let _one = BOXES.lock().unwrap_or_else(|e| e.into_inner());
    reset_off();
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let (gw, _) = github_gateway(t.f.d.path().join("boxes"), None);
    let r = runner(gw);
    let a = t.ask(&sha, "refs/heads/agent/x");
    let hold = t.f.d.path().join("hold");
    std::fs::create_dir_all(&hold).unwrap();
    *HOLD.lock().unwrap() = Some(hold.clone());
    let db_root = a.db_root.to_path_buf();
    let mid = std::thread::spawn(move || {
        let c = db(&db_root).unwrap();
        let t0 = Instant::now();
        let v = loop {
            if let Ok(Some(v)) = progress::view(&c, "r", 5, "ci/test", 1) {
                break Some(v);
            }
            if t0.elapsed() > Duration::from_secs(20) {
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let bound: Option<i64> = c.query_row("SELECT run_id FROM github_jobs", [], |r| r.get(0)).unwrap();
        std::fs::write(hold.join("go"), "").unwrap();
        (v, bound)
    });
    let got = send_as(&t, &a, Some(&r), box_reports).expect("a verdict").unwrap();
    assert!(matches!(got, Outcome::Exited(0)), "{got:?}");
    let (mid, bound) = mid.join().unwrap();
    let mid = serde_json::to_value(mid.expect("a report while the box ran")).unwrap();
    assert_eq!(bound, None, "a report never binds the run");
    assert_eq!((mid["state"].as_str(), mid["ref"].as_str(), mid["sha"].as_str()), (Some("running"), Some("refs/heads/agent/x"), Some(sha.as_str())));
    assert_eq!(mid["link"], "https://github.com/public/microforge/actions/runs/77/attempts/1");
    assert_eq!(mid["started_at"], "2099-01-01T00:01:00Z");
    assert!(mid.get("ran_s").is_none() && mid.get("completed_at").is_none() && mid.get("home").is_none(), "{mid}");

    let log = t.log();
    assert!(log.contains("other refused") && log.contains("running taken") && log.contains("done taken"), "{log}");
    let c = db(a.db_root).unwrap();
    let v = serde_json::to_value(progress::view(&c, "r", 5, "ci/test", 1).unwrap().unwrap()).unwrap();
    assert_eq!((v["state"].as_str(), v["ran_s"].as_u64()), (Some("pass"), Some(120)), "{v}");
    // The run is the result's.
    assert_eq!(row(&c, &a).unwrap().unwrap().run_id, Some(77));
    *BOX_COMMAND.lock().unwrap() = None;
}

/// A box whose run is queued on GitHub when it ends without a result.
fn box_queues_and_goes(r: &BoxRequest) -> String {
    format!("printf '%s' '{}' | curl -sSf --max-time 5 --noproxy '*' --data-binary @- \"$MF_FEED/progress\" >/dev/null", facts(&r.commit, &r.branch, "queued", "queued"))
}

#[test]
fn a_job_that_goes_home_keeps_what_github_said_beside_why() {
    let _one = BOXES.lock().unwrap_or_else(|e| e.into_inner());
    reset_off();
    let t = setup();
    let sha = t.f.commit("agent/x", Some("main"), "a.rs");
    let (gw, _) = github_gateway(t.f.d.path().join("boxes"), None);
    let r = runner(gw);
    let a = t.ask(&sha, "refs/heads/agent/x");
    assert!(send_as(&t, &a, Some(&r), box_queues_and_goes).is_none(), "it runs here");
    let c = db(a.db_root).unwrap();
    let v = serde_json::to_value(progress::view(&c, "r", 5, "ci/test", 1).unwrap().unwrap()).unwrap();
    assert_eq!(v["state"], "queued", "{v}");
    assert!(v["home"].as_str().unwrap().contains("no result"), "{v}");
    assert!(v.get("waits_for").is_none() && v.get("started_at").is_none(), "{v}");
    // Its branch may still be on GitHub: the row stays for the next box, bound to no run.
    let row = row(&c, &a).unwrap().unwrap();
    assert_eq!((row.state.as_str(), row.run_id), ("pushing", None));
    *BOX_COMMAND.lock().unwrap() = None;
}

#[test]
fn only_a_github_boxs_slot_takes_progress() {
    let d = tempfile::tempdir().unwrap();
    let feed = crate::ci_spawn::Feed::shared(0).unwrap();
    feed.test_add_result_slot("not-a-github-box", d.path(), d.path().join("result")).unwrap();
    let url = format!("http://127.0.0.1:{}/job/not-a-github-box", feed.port);
    let e = progress::post(Some(&url), &serde_json::json!({})).unwrap_err();
    assert!(e.to_string().starts_with("curl "), "{e:#}");
}

#[test]
fn the_box_tells_mf_only_what_changes_and_asks_no_more_once_a_runner_has_the_job() {
    let commit = "c".repeat(40);
    let gh = Fake::passing();
    let now = std::sync::Mutex::new(("queued", "queued"));
    let asked = AtomicUsize::new(0);
    let told = std::sync::Mutex::new(vec![]);
    let deaf = AtomicBool::new(false);
    let ask = |_| {
        asked.fetch_add(1, Ordering::SeqCst);
        let (run, job) = *now.lock().unwrap();
        let mut v = facts(&commit, "mf/r/5/x", run, job);
        v["jobs"]["jobs"][0]["steps"] = serde_json::json!(["x".repeat(100_000)]);
        Ok(v["jobs"].clone())
    };
    let post = |v: &serde_json::Value| {
        if deaf.load(Ordering::SeqCst) {
            bail!("no answer");
        }
        told.lock().unwrap().push(v.clone());
        Ok(())
    };
    let tell = progress::Reporting::new(gh.as_ref(), "public/microforge", Duration::ZERO, &ask, &post);
    let look = |run: &str, job: &'static str, as_run: &'static str| {
        *now.lock().unwrap() = (as_run, job);
        let x = GhRun { id: 77, head_sha: commit.clone(), head_branch: None, path: WORKFLOW_PATH.into(), event: "push".into(), status: run.into(), conclusion: None, html_url: String::new(), run_attempt: 1 };
        tell.tell(&x);
        (asked.load(Ordering::SeqCst), told.lock().unwrap().len())
    };
    assert_eq!(look("queued", "queued", "queued"), (1, 1));
    assert_eq!(look("queued", "queued", "queued"), (2, 1), "asked again, nothing new to say");
    // A report mf didn't take is sent at the next look.
    deaf.store(true, Ordering::SeqCst);
    assert_eq!(look("in_progress", "in_progress", "in_progress"), (3, 1));
    deaf.store(false, Ordering::SeqCst);
    assert_eq!(look("in_progress", "in_progress", "in_progress"), (4, 2));
    assert_eq!(look("in_progress", "in_progress", "in_progress"), (4, 2), "a runner has it: nothing to ask");
    assert_eq!(look("completed", "completed", "completed"), (5, 3));
    let last = told.lock().unwrap()[2].to_string();
    assert!(last.len() < 2048 && !last.contains("steps"), "{last}");

    // With no runner yet, an unchanged run's jobs are not asked for at every look.
    asked.store(0, Ordering::SeqCst);
    *now.lock().unwrap() = ("queued", "queued");
    let slow = progress::Reporting::new(gh.as_ref(), "public/microforge", Duration::from_secs(600), &ask, &post);
    for status in ["queued", "queued", "queued", "in_progress"] {
        slow.tell(&GhRun { id: 77, head_sha: commit.clone(), head_branch: None, path: WORKFLOW_PATH.into(), event: "push".into(), status: status.into(), conclusion: None, html_url: String::new(), run_attempt: 1 });
    }
    assert_eq!(asked.load(Ordering::SeqCst), 2, "once, and once more when the run changed");
}

/// mf-ms8z: a queue candidate's run that a restarted mf finishes is judged as the same candidate,
/// and one it can't name stays here.
#[test]
fn a_candidates_run_taken_over_keeps_home_what_the_candidate_holds() {
    for known in [true, false] {
        let t = setup();
        let f = &t.f;
        std::fs::write(f.forge.root.config.with_file_name(REPOS_FILE), "[repos]\nr = \"public/resumed\"\n").unwrap();
        f.commit_file("main", Some("main"), SETTING, "repo = \"public/resumed\"\njobs = [\"ci/test\"]\nhome = [\"secret/*\"]\n");
        f.commit_file("main", None, ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let (gw, asks) = github_gateway(f.d.path().join("boxes"), Some("no room in this test"));
        let feed = crate::ci_spawn::Feed::shared(0).unwrap().port;
        std::fs::write(&f.forge.root.config, format!("[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"1g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = {feed}\nstart_timeout_s = 60\n")).unwrap();
        for branch in ["secret/fix", "agent/a"] {
            f.commit(branch, Some("main"), &branch.replace('/', "-"));
            crate::merge_queue::add(&f.forge, &f.owner, "r", &[branch.to_string()], true).unwrap();
        }
        crate::merge_queue::step(&f.forge).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let (id, sha): (i64, String) = c.query_row("SELECT id, sha FROM spool WHERE git_ref = 'refs/heads/agent/a'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        c.execute("UPDATE spool SET claimed_by = 'this:one' WHERE id = ?1", [id]).unwrap();
        let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 31, "sha": sha, "ref": "refs/heads/agent/a", "pushed_by": "mf-queue", "started": "2999-01-01T00:00:00Z", "log": "mf ci log 31",
            "jobs": [{ "job": "ci/test", "runs_on": "default", "status": "queued", "summary": "" }],
        }))
        .unwrap();
        let resume = crate::ci::Resume { note, boxes: Default::default(), ends: Default::default(), cancelled: None, spool: known.then_some(id) };
        crate::ci::resume_run(&f.forge, "r", &sha, resume).unwrap();
        let asked: Vec<_> = asks.lock().unwrap().iter().filter(|a| a["name"].as_str().is_some_and(|n| n.starts_with("mf-github"))).cloned().collect();
        assert!(asked.is_empty(), "known {known}: no GitHub box: {asked:?}");
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        let said = serde_json::to_string(&note).unwrap();
        let why = if known { "it holds secret/fix" } else { "its merge queue candidate is unknown" };
        assert!(said.contains(why), "known {known}: {said}");
    }
}

#[test]
fn the_queues_run_of_main_alone_is_the_one_that_needs_no_candidate() {
    let t = setup();
    let (bare, main) = (&t.f.bare, t.main.as_str());
    let tree = git_in(bare, &["rev-parse", &format!("{main}^{{tree}}")]);
    let alone = git_in(bare, &["-c", "user.name=t", "-c", "user.email=t@t", "commit-tree", &tree, "-p", main, "-m", "main alone"]);
    assert!(main_alone(bare, &alone, Some(main)));
    assert!(!main_alone(bare, &t.f.commit("agent/x", Some("main"), "x"), Some(main)));
    assert!(!main_alone(bare, &alone, None));
}
