//! A job's prior failures as a hint (mf-zgot): `MF_PRIOR_FAILURES` and `MF_BISECT`.
//!
//! A job box gets `MF_PRIOR_FAILURES`, a path in the box to a JSON Lines file of the tests that
//! failed in an earlier run of the same job, one object per test (`classname`, `name`, `file`,
//! `line`; all but `name` left out when the report doesn't say), so a retest can run those first.
//! Two cases:
//!
//! - A merge queue bisect retest (`MF_BISECT=1`): the queue records, as it spools the retest, the
//!   failed batch's candidate it searches; each job of the retest gets that batch run's failures
//!   for the same job.
//! - A branch run: the failures of that branch's latest earlier run of the same job that failed
//!   with a report. A pass of that job on the branch clears them.
//!
//! Never on main, never on a batch's first run. Tests mf quarantined are left out: they are
//! expected to fail, and a job that stopped on one would cut its report short. mf never narrows
//! or chooses tests itself: what a job does with the hint is its own (docs/manual.md, "Prior failures").

use crate::ci::FailedTest;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

/// The hint's file, in the job's box directory.
pub const FILE: &str = "prior-failures.jsonl";

/// How long a recorded failure is kept: a branch idle this long gets no hint.
const KEEP_S: i64 = 30 * 24 * 3600;

/// The most tests one hint names: a job that failed more than this is broken, not flaky.
const MAX_TESTS: usize = 500;

pub(crate) fn setup(c: &Connection) -> rusqlite::Result<()> {
    // `key` is the branch's ref for a branch run, `queue:<candidate>` for a merge queue run.
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS job_failures (repo TEXT NOT NULL, key TEXT NOT NULL, job TEXT NOT NULL, run INTEGER NOT NULL, tests TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (repo, key, job));
         CREATE TABLE IF NOT EXISTS bisect_retests (repo TEXT NOT NULL, sha TEXT NOT NULL, batch TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (repo, sha));",
    )
}

/// What a job is told of its prior failures.
#[derive(Debug, Default, PartialEq)]
pub struct Hint {
    /// A merge queue bisect retest.
    pub bisect: bool,
    /// The tests that failed before, and the run they failed in.
    pub tests: Vec<FailedTest>,
    pub from_run: Option<u64>,
}

fn queue_key(sha: &str) -> String {
    format!("queue:{sha}")
}

/// Records that the queue spools `sha` to retest part of the failed batch `batch`.
pub fn record_bisect(root: &Path, repo: &str, sha: &str, batch: &str) -> Result<()> {
    let c = crate::store::open(root)?;
    let at = chrono::Utc::now().timestamp();
    c.execute(
        "INSERT INTO bisect_retests (repo, sha, batch, at) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(repo, sha) DO NOTHING",
        params![repo, sha, batch, at],
    )?;
    c.execute("DELETE FROM bisect_retests WHERE at < ?1", params![at - KEEP_S])?;
    Ok(())
}

/// Records a job's end: its failures (not quarantined) when it failed with a report, or, on a
/// branch, clears them when it passed. Nothing on main.
#[allow(clippy::too_many_arguments)]
pub fn record_end(root: &Path, repo: &str, git_ref: &str, sha: &str, queue_run: bool, run: u64, job: &str, status: &str, failed: &[FailedTest]) -> Result<()> {
    if git_ref == crate::base::MAIN {
        return Ok(());
    }
    let key = if queue_run { queue_key(sha) } else { git_ref.to_string() };
    let c = crate::store::open(root)?;
    let at = chrono::Utc::now().timestamp();
    match status {
        "fail" if !failed.is_empty() => {
            let tests = to_jsonl(failed);
            c.execute(
                "INSERT INTO job_failures (repo, key, job, run, tests, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(repo, key, job) DO UPDATE SET run = excluded.run, tests = excluded.tests, at = excluded.at
                 WHERE excluded.run >= job_failures.run",
                params![repo, key, job, run as i64, tests, at],
            )?;
            c.execute("DELETE FROM job_failures WHERE at < ?1", params![at - KEEP_S])?;
        }
        "pass" if !queue_run => {
            c.execute("DELETE FROM job_failures WHERE repo = ?1 AND key = ?2 AND job = ?3 AND run <= ?4", params![repo, key, job, run as i64])?;
        }
        _ => {}
    }
    Ok(())
}

/// The hint for job `job` of run `run` of `sha` on `git_ref`. `auto_quarantine` is the repo's
/// setting (mf-txke): when off, only owner quarantine marks keep a test out of the hint.
#[allow(clippy::too_many_arguments)]
pub fn for_job(root: &Path, repo: &str, git_ref: &str, sha: &str, queue_run: bool, run: u64, job: &str, auto_quarantine: bool) -> Result<Hint> {
    if git_ref == crate::base::MAIN {
        return Ok(Hint::default());
    }
    let c = crate::store::open(root)?;
    let mut hint = Hint::default();
    let since = chrono::Utc::now().timestamp() - KEEP_S;
    let key = if queue_run {
        let batch: Option<String> = c.query_row("SELECT batch FROM bisect_retests WHERE repo = ?1 AND sha = ?2 AND at >= ?3", params![repo, sha, since], |r| r.get(0)).optional()?;
        match batch {
            // A batch's first run (or a rebuilt batch's) is no retest: it gets nothing.
            None => return Ok(hint),
            Some(b) => {
                hint.bisect = true;
                queue_key(&b)
            }
        }
    } else {
        git_ref.to_string()
    };
    let row: Option<(i64, String)> = c
        .query_row("SELECT run, tests FROM job_failures WHERE repo = ?1 AND key = ?2 AND job = ?3 AND run < ?4 AND at >= ?5", params![repo, key, job, run as i64, since], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    if let Some((from, tests)) = row {
        // Quarantined since it failed (mf-zgot review): a job that stopped on it would cut its
        // report short, and quarantine's pass conversion would refuse it.
        let mut kept = vec![];
        for t in from_jsonl(&tests) {
            let quarantined = match crate::store::quarantine_get(&c, repo, t.classname.as_deref(), &t.test)? {
                Some(q) => crate::ci::quarantine_counts(&q, auto_quarantine),
                None => false,
            };
            if !quarantined {
                kept.push(t);
            }
        }
        hint.tests = kept;
        hint.from_run = (!hint.tests.is_empty()).then_some(from.max(0) as u64);
    }
    Ok(hint)
}

/// The tests a merge queue candidate's run failed, over all its jobs (mf-gey1): what the branches
/// sharing its files are told failed. Empty when no job's test report named one.
pub fn queue_failed_tests(root: &Path, repo: &str, sha: &str) -> Result<Vec<FailedTest>> {
    let c = crate::store::open(root)?;
    let mut st = c.prepare("SELECT tests FROM job_failures WHERE repo = ?1 AND key = ?2 ORDER BY job")?;
    let rows = st.query_map(params![repo, queue_key(sha)], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows.iter().flat_map(|t| from_jsonl(t)).collect())
}

/// One line of the file, its fields in this order.
#[derive(serde::Serialize)]
struct Line<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    classname: Option<&'a str>,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<u64>,
}

/// The file's text: one JSON object per test.
pub fn to_jsonl(tests: &[FailedTest]) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut out = String::new();
    for t in tests.iter().filter(|t| seen.insert((t.classname.clone(), t.test.clone()))).take(MAX_TESTS) {
        let line = Line { classname: t.classname.as_deref(), name: &t.test, file: t.file.as_deref(), line: t.line };
        out.push_str(&serde_json::to_string(&line).unwrap_or_default());
        out.push('\n');
    }
    out
}

fn from_jsonl(text: &str) -> Vec<FailedTest> {
    text.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| {
            Some(FailedTest {
                test: v["name"].as_str()?.to_string(),
                classname: v["classname"].as_str().map(str::to_string),
                file: v["file"].as_str().map(str::to_string),
                line: v["line"].as_u64(),
            })
        })
        .collect()
}

/// Writes the hint's file into `boxdir` when it names tests; what the job's log says of it.
pub fn write(boxdir: &Path, hint: &Hint) -> Result<Option<String>> {
    let mut said = vec![];
    if hint.bisect {
        said.push("microforge: MF_BISECT=1: this run retests part of a failed merge queue batch".to_string());
    }
    if !hint.tests.is_empty() {
        std::fs::write(boxdir.join(FILE), to_jsonl(&hint.tests))?;
        let from = hint.from_run.map(|r| format!(" in run {r}")).unwrap_or_default();
        said.push(format!("microforge: MF_PRIOR_FAILURES: {} test(s) of this job that failed{from}", hint.tests.len().min(MAX_TESTS)));
    }
    Ok((!said.is_empty()).then(|| said.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(name: &str, classname: Option<&str>) -> FailedTest {
        FailedTest { test: name.into(), classname: classname.map(Into::into), file: Some("src/lib.rs".into()), line: Some(3) }
    }

    #[test]
    fn the_file_is_one_json_object_per_test_and_reads_back() {
        let tests = vec![t("a::b", Some("pkg")), FailedTest { test: "c".into(), classname: None, file: None, line: None }, t("a::b", Some("pkg"))];
        let text = to_jsonl(&tests);
        assert_eq!(text, "{\"classname\":\"pkg\",\"name\":\"a::b\",\"file\":\"src/lib.rs\",\"line\":3}\n{\"name\":\"c\"}\n", "deduplicated, unknown fields left out");
        assert_eq!(from_jsonl(&text), tests[..2].to_vec());
    }

    #[test]
    fn a_branch_gets_its_previous_failed_run_and_a_pass_clears_it_and_main_never() {
        let f = crate::testfx::fx();
        let root = f.forge.root.dir.clone();
        let b = "refs/heads/agent/x";
        assert_eq!(for_job(&root, "r", b, "s1", false, 1, "ci/test", true).unwrap(), Hint::default(), "a first run gets nothing");
        record_end(&root, "r", b, "s1", false, 1, "ci/test", "fail", &[t("a", None)]).unwrap();
        let h = for_job(&root, "r", b, "s2", false, 2, "ci/test", true).unwrap();
        assert_eq!((h.bisect, h.tests.len(), h.from_run), (false, 1, Some(1)));
        assert!(for_job(&root, "r", b, "s2", false, 2, "ci/other", true).unwrap().tests.is_empty(), "only the same job's");
        assert!(for_job(&root, "r", "refs/heads/agent/y", "s2", false, 2, "ci/test", true).unwrap().tests.is_empty(), "only the same branch's");
        assert!(for_job(&root, "r", b, "s1", false, 1, "ci/test", true).unwrap().tests.is_empty(), "never its own run's");
        assert!(for_job(&root, "r", b, "s2", true, 2, "ci/test", true).unwrap().tests.is_empty(), "a queue candidate of the branch is no branch run");
        record_end(&root, "r", b, "s2", false, 2, "ci/test", "pass", &[]).unwrap();
        assert!(for_job(&root, "r", b, "s3", false, 3, "ci/test", true).unwrap().tests.is_empty(), "a pass clears it");
        record_end(&root, "r", crate::base::MAIN, "m", false, 4, "ci/test", "fail", &[t("a", None)]).unwrap();
        assert_eq!(for_job(&root, "r", crate::base::MAIN, "m2", false, 5, "ci/test", true).unwrap(), Hint::default(), "never on main");
    }

    #[test]
    fn a_test_quarantined_since_it_failed_is_left_out_and_an_old_failure_is_none() {
        let f = crate::testfx::fx();
        let root = f.forge.root.dir.clone();
        let b = "refs/heads/agent/q";
        record_end(&root, "r", b, "s1", false, 1, "ci/test", "fail", &[t("a", Some("pkg")), t("b", Some("pkg"))]).unwrap();
        let c = crate::store::open(&root).unwrap();
        crate::store::quarantine_add(&c, "r", Some("pkg"), "a", None, None, "main", None, None, Some(9), Some("ci/test"), 1).unwrap();
        let h = for_job(&root, "r", b, "s2", false, 2, "ci/test", true).unwrap();
        assert_eq!(h.tests.iter().map(|t| t.test.as_str()).collect::<Vec<_>>(), vec!["b"], "a is quarantined now: {h:?}");
        crate::store::quarantine_add(&c, "r", Some("pkg"), "b", None, None, "main", None, None, Some(9), Some("ci/test"), 1).unwrap();
        let h = for_job(&root, "r", b, "s2", false, 2, "ci/test", true).unwrap();
        assert_eq!((h.tests.len(), h.from_run), (0, None), "nothing left to name: {h:?}");
        // Automatic quarantine off (mf-txke): mf's own marks don't hide prior failures; an
        // owner's manual mark still does.
        let h = for_job(&root, "r", b, "s2", false, 2, "ci/test", false).unwrap();
        assert_eq!(h.tests.iter().map(|t| t.test.as_str()).collect::<Vec<_>>(), vec!["a", "b"], "automatic marks ignored with auto quarantine off: {h:?}");
        crate::store::quarantine_add(&c, "r", Some("pkg"), "a", None, None, "owner", Some("known"), Some("alex"), None, None, 10).unwrap();
        let h = for_job(&root, "r", b, "s2", false, 2, "ci/test", false).unwrap();
        assert_eq!(h.tests.iter().map(|t| t.test.as_str()).collect::<Vec<_>>(), vec!["b"], "an owner mark still counts: {h:?}");
        // A failure older than KEEP_S names nothing, pruned or not.
        record_end(&root, "r", "refs/heads/agent/old", "s1", false, 1, "ci/test", "fail", &[t("c", None)]).unwrap();
        c.execute("UPDATE job_failures SET at = at - ?1 WHERE key = 'refs/heads/agent/old'", [KEEP_S + 10]).unwrap();
        assert!(for_job(&root, "r", "refs/heads/agent/old", "s2", false, 2, "ci/test", true).unwrap().tests.is_empty());
        record_bisect(&root, "r", "cand", "batch").unwrap();
        c.execute("UPDATE bisect_retests SET at = at - ?1", [KEEP_S + 10]).unwrap();
        assert!(!for_job(&root, "r", "refs/heads/agent/old", "cand", true, 3, "ci/test", true).unwrap().bisect, "an old retest record is none");
    }

    /// A job that says what it was given, and fails `pkg::tests::bad` (with a JUnit report) when
    /// its checkout has a file `bad`.
    const WORKFLOW: &str = r#"jobs:
  test:
    runs-on: default
    steps:
      - run: |
          echo "given prior=${MF_PRIOR_FAILURES:-none} bisect=${MF_BISECT:-none}"
          if [ -n "${MF_PRIOR_FAILURES:-}" ]; then echo "file: $(cat "$MF_PRIOR_FAILURES")"; fi
          if [ -e bad ]; then
            printf '%s\n' '<testsuite tests="2"><testcase name="tests::bad" classname="pkg" file="src/lib.rs" line="8"><failure>boom</failure></testcase><testcase name="tests::good" classname="pkg"/></testsuite>' > "$MF_OUT/junit.xml"
            exit 1
          fi
"#;

    const BAD: &str = r#"file: {"classname":"pkg","name":"tests::bad","file":"src/lib.rs","line":8}"#;

    fn ci_fixture() -> crate::testfx::Fx {
        let f = crate::testfx::fx();
        std::fs::write(&f.forge.root.config, "[ci]\nsandbox = \"none\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n").unwrap();
        f.commit_file("main", None, ".mf/workflows/ci.yml", WORKFLOW);
        f
    }

    /// Runs CI for `sha` as pushed to `git_ref` (by the merge queue when `queue`); its verdict and
    /// its job's log.
    fn run(f: &crate::testfx::Fx, git_ref: &str, sha: &str, queue: bool) -> (String, String) {
        let job = crate::hooks::Job { repo: "r".into(), git_ref: git_ref.into(), sha: sha.into(), pushed_by: if queue { "mf-queue" } else { "alex" }.into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        crate::ci::run_commit(&f.forge, &job, None).unwrap();
        let note = f.forge.ci_note(&f.bare, sha).unwrap().unwrap();
        let log = std::fs::read_to_string(crate::ci::log_file(&f.forge.root.logs_dir().join("r"), note.run, Some("ci/test"))).unwrap();
        (note.status, log)
    }

    #[test]
    fn a_branchs_second_run_of_a_failed_job_gets_its_failures_and_its_first_run_and_main_do_not() {
        let f = ci_fixture();
        let (st, log) = run(&f, "refs/heads/main", &f.git(&["rev-parse", "main"]), false);
        assert_eq!(st, "pass", "{log}");
        let first = f.commit_file("agent/mf-x", Some("main"), "bad", "x");
        let (st, log) = run(&f, "refs/heads/agent/mf-x", &first, false);
        assert_eq!(st, "fail", "{log}");
        assert!(log.contains("given prior=none bisect=none"), "a first run gets nothing: {log}");
        let second = f.commit_file("agent/mf-x", None, "other", "y");
        let (st, log) = run(&f, "refs/heads/agent/mf-x", &second, false);
        assert_eq!(st, "fail", "{log}");
        assert!(log.contains("given prior=") && !log.contains("given prior=none") && log.contains("bisect=none"), "{log}");
        assert!(log.contains(BAD), "the first run's failed test, one JSON object per line: {log}");
        assert!(!log.contains("tests::good"), "only what failed: {log}");
        assert!(log.contains("MF_PRIOR_FAILURES: 1 test(s) of this job that failed in run"), "the log says where it came from: {log}");
        // Main fails the same test now: still never a hint on main.
        let main = f.commit_file("main", Some("main"), "bad", "x");
        let (st, log) = run(&f, "refs/heads/main", &main, false);
        assert_eq!(st, "fail", "{log}");
        let main2 = f.commit_file("main", None, "more", "z");
        let (_, log) = run(&f, "refs/heads/main", &main2, false);
        assert!(log.contains("given prior=none bisect=none"), "never on main: {log}");
    }

    #[test]
    fn a_bisect_retest_gets_the_batch_runs_failures_and_mf_bisect_and_the_batch_run_does_not() {
        use crate::merge_queue::{add, load, step};
        let f = ci_fixture();
        let names = ["agent/mf-1-a", "agent/mf-2-b", "agent/mf-3-c", "agent/mf-4-d"];
        for b in names {
            match b {
                "agent/mf-3-c" => f.commit_file(b, Some("main"), "bad", "x"),
                _ => f.commit(b, Some("main"), b.rsplit('-').next().unwrap()),
            };
            add(&f.forge, &f.owner, "r", &[b.to_string()], true).unwrap();
        }
        step(&f.forge).unwrap();
        let entry = |b: &str| load(&f.forge).unwrap().into_iter().filter(|e| e.git_ref == format!("refs/heads/{b}")).max_by_key(|e| e.id).unwrap();
        let cand = |i: usize| entry(names[i]).sha.unwrap();
        let top = cand(3);
        let (st, log) = run(&f, "refs/heads/agent/mf-4-d", &top, true);
        assert_eq!(st, "fail", "c's bad file fails the batch: {log}");
        assert!(log.contains("given prior=none bisect=none"), "a batch's first run gets nothing: {log}");
        // main's own run passed those jobs, so the batch is searched, not held (mf-zy1d).
        let main = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
        let mut green = f.forge.ci_note(&f.bare, &top).unwrap().unwrap();
        green.sha = main;
        green.git_ref = crate::base::MAIN.into();
        green.status = "pass".into();
        for j in &mut green.jobs {
            j.status = "pass".into();
            j.run = None;
        }
        f.forge.write_ci_note(&f.bare, &green).unwrap();
        // The search: b first (the lower half), which passes, then c.
        step(&f.forge).unwrap();
        let (st, log) = run(&f, "refs/heads/agent/mf-2-b", &cand(1), true);
        assert_eq!(st, "pass", "{log}");
        assert!(log.contains("bisect=1") && log.contains(BAD), "a retest gets the batch run's failures: {log}");
        step(&f.forge).unwrap();
        let (st, log) = run(&f, "refs/heads/agent/mf-3-c", &cand(2), true);
        assert_eq!(st, "fail", "{log}");
        assert!(log.contains("bisect=1") && log.contains(BAD), "{log}");
        // c is dropped; d is rebuilt without it, and its new batch run is no retest.
        step(&f.forge).unwrap();
        assert_eq!(entry(names[2]).state, "dropped", "{:?}", entry(names[2]));
        let rebuilt = cand(3);
        assert_ne!(rebuilt, top);
        let (st, log) = run(&f, "refs/heads/agent/mf-4-d", &rebuilt, true);
        assert_eq!(st, "pass", "{log}");
        assert!(log.contains("given prior=none bisect=none"), "the rebuilt batch gets full CI with no hint: {log}");
    }
}
