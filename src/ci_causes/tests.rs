use super::*;

fn note(status: &str, run: u64, sha: &str, git_ref: &str, jobs: Value) -> CiNote {
    serde_json::from_value(json!({
        "status": status, "run": run, "sha": sha, "ref": git_ref, "started": "2026-12-20T10:00:00Z", "duration_s": 60,
        "log": format!("mf ci log {run}"), "jobs": jobs,
    }))
    .unwrap()
}

fn job(status: &str, summary: &str, cause: Option<&str>) -> Value {
    let mut j = json!({ "job": "ci/test", "runs_on": "rust", "status": status, "summary": summary, "node": "n1" });
    if let Some(c) = cause {
        j["cause"] = json!(c);
    }
    j
}

fn cause_of(n: &CiNote) -> (String, Option<String>) {
    let c = decide(n, false).expect("a cause");
    (c.cause, c.kind)
}

#[test]
fn each_way_a_run_ends_gets_its_one_cause_from_its_jobs_kinds_never_their_words() {
    let at = |status: &str, cause: Option<&str>, summary: &str| cause_of(&note(status, 1, "a", "refs/heads/agent/x", json!([job(status, summary, cause)])));
    // The job's own: a failed test, its own timeout, its box ending of its own doing.
    assert_eq!(at("fail", Some(FAILED), "step 3 (tests) failed: exit 101"), (FAIL.into(), Some(FAILED.into())));
    assert_eq!(at("fail", Some(TIMEOUT), "anything"), (FAIL.into(), Some(TIMEOUT.into())), "a job's timeout is its own (mf-g2eq)");
    assert_eq!(at("fail", Some(BOX_ENDED), "anything"), (FAIL.into(), Some(BOX_ENDED.into())));
    // The infrastructure's, whatever the summary says: its kind is kept, and where.
    for k in [NEVER_STARTED, BOX_DIED, START_TIMEOUT, NO_ROOM, SETUP] {
        assert_eq!(at("error", Some(k), "renamed words"), (INFRA.into(), Some(k.into())), "{k}");
    }
    // A bare error may be the branch's own (a missing LFS object): its failure, as the merge queue
    // counts it (mf-gdya review). A run the server stopped under is neither: interrupted.
    assert_eq!(at("error", Some(ERROR), "renamed words"), (FAIL.into(), Some(ERROR.into())));
    assert_eq!(at("error", Some(INTERRUPTED), "renamed words"), (INTERRUPTED.into(), Some(INTERRUPTED.into())));
    let both = note("error", 1, "a", "refs/heads/agent/x", json!([job("error", "x", Some(NEVER_STARTED)), { "job": "ci/lint", "runs_on": "rust", "status": "error", "summary": "y", "cause": INTERRUPTED }]));
    assert_eq!(cause_of(&both).0, INTERRUPTED, "interrupted beside an infrastructure error");
    let c = decide(&note("error", 1, "a", "refs/heads/agent/x", json!([job("error", "x", Some(NO_ROOM))])), false).unwrap();
    assert_eq!(c.resource.as_deref(), Some("n1"), "{c:?}");
    // A failure of its own beside an infrastructure error is a failure.
    let mixed = note("fail", 1, "a", "refs/heads/agent/x", json!([job("error", "x", Some(NEVER_STARTED)), { "job": "ci/lint", "runs_on": "rust", "status": "fail", "summary": "y", "cause": FAILED }]));
    assert_eq!(cause_of(&mixed).0, FAIL);
    // Superseded, and conflict when the queue dropped its branch so.
    let sup = note("superseded", 1, "a", "refs/heads/agent/x", json!([]));
    assert_eq!(decide(&sup, false).unwrap().cause, SUPERSEDED);
    assert_eq!(decide(&sup, true).unwrap().cause, CONFLICT);
    // A pass, or a run still going, has none.
    for s in ["pass", "running", "queued", "pending"] {
        assert!(decide(&note(s, 1, "a", "refs/heads/agent/x", json!([])), false).is_none(), "{s}");
    }
}

#[test]
fn a_record_from_before_the_structured_cause_reads_its_words_and_says_unknown_where_they_dont_settle_it() {
    let at = |status: &str, summary: &str| cause_of(&note(status, 1, "a", "refs/heads/agent/x", json!([job(status, summary, None)])));
    assert_eq!(at("fail", "step 3 (tests) failed: exit 101"), (FAIL.into(), Some(FAILED.into())));
    assert_eq!(at("fail", "timed out after 2700s"), (FAIL.into(), Some(TIMEOUT.into())));
    assert_eq!(at("error", "starting the job's box: gateway spawn: not started: timed out reading response"), (INFRA.into(), Some(NEVER_STARTED.into())));
    // Before mf-gdya, a box that died twice of the infrastructure read so too: not guessed.
    assert_eq!(at("fail", "its box ended without a status: out of memory, stopped, or its 2700s timeout (the log says which)").0, UNKNOWN);
    let bare = note("fail", 1, "a", "refs/heads/agent/x", json!([{ "job": "ci/test", "runs_on": "rust", "status": "fail" }]));
    assert_eq!(cause_of(&bare).0, UNKNOWN, "no summary, no cause: unknown");
    assert_eq!(cause_of(&note("fail", 1, "a", "refs/heads/agent/x", json!([]))).0, UNKNOWN, "no jobs: unknown");
}

fn rows(f: &crate::testfx::Fx) -> Vec<(i64, String, String)> {
    let c = crate::store::open(&f.forge.root.dir).unwrap();
    table(&c).unwrap();
    let mut st = c.prepare("SELECT run, cause, class FROM run_causes ORDER BY run").unwrap();
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|r| r.unwrap()).collect()
}

#[test]
fn at_a_runs_end_its_cause_goes_on_its_note_and_into_mf_db_and_a_rerun_that_passes_makes_it_flaky() {
    let f = crate::testfx::fx();
    let sha = f.commit("agent/x", Some("main"), "x");
    let mut failed = note("fail", 11, &sha, "refs/heads/agent/x", json!([job("fail", "step 3 (tests) failed: exit 101", Some(FAILED))]));
    decide_and_keep(&f.forge, "r", &mut failed);
    assert_eq!(failed.cause.as_ref().map(|c| c.cause.as_str()), Some(FAIL), "on its note");
    assert_eq!(rows(&f), [(11, FAIL.to_string(), "branch".to_string())]);
    // A rerun of the same commit passes the job that failed: the failure was flaky.
    let mut passed = note("pass", 12, &sha, "refs/heads/agent/x", json!([job("pass", "exit 0", None)]));
    decide_and_keep(&f.forge, "r", &mut passed);
    assert!(passed.cause.is_none());
    assert_eq!(rows(&f), [(11, FLAKY.to_string(), "branch".to_string())], "the pass has no row; the failure is flaky now");
    // A pass that kept the failed job from an earlier run proves nothing.
    let mut again = note("fail", 13, &sha, "refs/heads/agent/x", json!([job("fail", "exit 1", Some(FAILED))]));
    decide_and_keep(&f.forge, "r", &mut again);
    let mut kept: CiNote = note("pass", 14, &sha, "refs/heads/agent/x", json!([{ "job": "ci/test", "runs_on": "rust", "status": "pass", "run": 12 }]));
    decide_and_keep(&f.forge, "r", &mut kept);
    assert_eq!(rows(&f)[1], (13, FAIL.to_string(), "branch".to_string()));
}

#[test]
fn a_queue_candidates_run_stopped_after_its_branch_was_dropped_for_a_conflict_is_a_conflict() {
    let f = crate::testfx::fx();
    let head = f.commit("agent/c", Some("main"), "c");
    crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/c".to_string()], true).unwrap();
    let c = crate::store::open(&f.forge.root.dir).unwrap();
    c.execute("UPDATE merge_queue SET state = 'dropped', why = 'conflicts with main: a.rs' WHERE git_ref = 'refs/heads/agent/c'", []).unwrap();
    let mut n = note("superseded", 21, &head, "refs/heads/agent/c", json!([]));
    n.pushed_by = Some("mf-queue".into());
    decide_and_keep(&f.forge, "r", &mut n);
    assert_eq!(n.cause.as_ref().map(|c| c.cause.as_str()), Some(CONFLICT));
    // A branch's own run superseded by a push is superseded.
    let mut b = note("superseded", 22, &head, "refs/heads/agent/c", json!([]));
    decide_and_keep(&f.forge, "r", &mut b);
    assert_eq!(b.cause.as_ref().map(|c| c.cause.as_str()), Some(SUPERSEDED));
    assert_eq!(rows(&f), [(21, CONFLICT.to_string(), "queue".to_string()), (22, SUPERSEDED.to_string(), "branch".to_string())]);
}

#[test]
fn past_runs_are_filled_in_from_the_notes_history_where_the_record_allows_and_unknown_where_it_doesnt() {
    let f = crate::testfx::fx();
    let a = f.commit("agent/a", Some("main"), "a");
    let b = f.commit("agent/b", Some("main"), "b");
    // Old notes, as mf wrote them before causes: each write a version in the notes' history.
    f.forge.write_ci_note(&f.bare, &note("fail", 31, &a, "refs/heads/agent/a", json!([job("fail", "step 3 (tests) failed: exit 101", None)]))).unwrap();
    f.forge.write_ci_note(&f.bare, &note("pass", 32, &a, "refs/heads/agent/a", json!([job("pass", "exit 0", None)]))).unwrap();
    f.forge.write_ci_note(&f.bare, &note("fail", 33, &b, "refs/heads/agent/b", json!([job("fail", "its box ended without a status: out of memory, stopped, or its 2700s timeout (the log says which)", None)]))).unwrap();
    f.forge.write_ci_note(&f.bare, &note("error", 34, &b, "refs/heads/agent/b", json!([job("error", "starting the job's box: gateway spawn: not started", None)]))).unwrap();
    // A run already kept live is left as it is.
    let c = crate::store::open(&f.forge.root.dir).unwrap();
    let mut live = note("error", 34, &b, "refs/heads/agent/b", json!([job("error", "x", Some(NO_ROOM))]));
    live.cause = decide(&live, false);
    keep(&c, "r", &live, chrono::Utc::now()).unwrap();
    assert_eq!(backfill(&f.forge, "r", &f.bare).unwrap(), 2, "runs 31 and 33 filled in, 34 kept as it was");
    let got = rows(&f);
    assert_eq!(got.iter().map(|(r, c, _)| (*r, c.as_str())).collect::<Vec<_>>(), [(31, FLAKY), (33, UNKNOWN), (34, INFRA)], "{got:?}");
    assert_eq!(backfill(&f.forge, "r", &f.bare).unwrap(), 0, "once per repo");
    // Counted per day, repo and cause, each count with its runs' links.
    let v = counts(&f.forge, &["r".to_string()], Some("2026-12-20"), Some("2026-12-20")).unwrap();
    let groups = v.as_array().unwrap();
    let flaky = groups.iter().find(|g| g["cause"] == FLAKY).unwrap_or_else(|| panic!("{v}"));
    assert_eq!((flaky["day"].as_str(), flaky["repo"].as_str(), flaky["count"].as_u64()), (Some("2026-12-20"), Some("r"), Some(1)), "{flaky}");
    assert_eq!(flaky["runs"][0]["run"], 31);
    assert_eq!(flaky["runs"][0]["url"], format!("/ui/ci/r/agent/a?sha={a}"));
    assert_eq!(flaky["runs"][0]["log"], "mf ci log 31");
    assert!(groups.iter().any(|g| g["cause"] == UNKNOWN && g["count"] == 1), "unknown is counted: {v}");
    // Days outside the range, and repos not asked for, aren't counted.
    assert!(counts(&f.forge, &["r".to_string()], Some("2026-12-21"), None).unwrap().as_array().unwrap().iter().all(|g| g["day"] != "2026-12-20"));
    assert!(counts(&f.forge, &["other".to_string()], None, None).unwrap().as_array().unwrap().is_empty());
}

#[test]
fn a_backfill_claims_its_repo_first_so_a_second_request_meanwhile_scans_nothing() {
    // rev-pg06.7: the meta key was written only at the end, so every concurrent or retried GET
    // scanned the whole notes history. The claim comes first; a stale one is taken over.
    let f = crate::testfx::fx();
    let a = f.commit("agent/a", Some("main"), "a");
    f.forge.write_ci_note(&f.bare, &note("fail", 41, &a, "refs/heads/agent/a", json!([job("fail", "step 3 (tests) failed: exit 101", None)]))).unwrap();
    let c = crate::store::open(&f.forge.root.dir).unwrap();
    table(&c).unwrap();
    let now = chrono::Utc::now().timestamp();
    c.execute("INSERT INTO meta (key, value) VALUES ('run_causes_backfilled:r', ?1)", [format!("running {now}")]).unwrap();
    assert_eq!(backfill(&f.forge, "r", &f.bare).unwrap(), 0, "another holds it: nothing scanned");
    assert!(rows(&f).is_empty());
    c.execute("UPDATE meta SET value = ?1 WHERE key = 'run_causes_backfilled:r'", [format!("running {}", now - BACKFILL_STALE_S - 1)]).unwrap();
    assert_eq!(backfill(&f.forge, "r", &f.bare).unwrap(), 1, "a stale claim is taken over");
    let v: String = c.query_row("SELECT value FROM meta WHERE key = 'run_causes_backfilled:r'", [], |r| r.get(0)).unwrap();
    assert!(!v.starts_with("running"), "done: {v}");
    assert_eq!(backfill(&f.forge, "r", &f.bare).unwrap(), 0, "once per repo");
}

#[test]
fn the_queue_and_causes_read_an_old_notes_words_the_same_way() {
    // rev-pg06.7: "(exit 97)" and "not started" were infra in the queue and fails in causes, "no
    // node had room" the other way. One reading: ci_causes::legacy_kind.
    for s in ["its box couldn't reach mf's job feed or fetch its job (exit 97)", "gateway spawn: not started", "not run: no node had room for its box in 720 min (x); mf ci run asks again", "starting the job's box: x", "its box (run_1) never fetched its payload within 30s"] {
        assert!(is_infra(legacy_kind("error", s)), "{s}: {}", legacy_kind("error", s));
    }
    assert_eq!(legacy_kind("error", "lfs: big.bin: its object is missing"), ERROR);
}
