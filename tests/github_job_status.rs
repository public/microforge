//! mf-91te: the read model of a native job on GitHub, on fixtures in the shape of GitHub's API.

#[path = "../src/ci_github_status.rs"]
mod status;

use serde_json::{Value, json};
use status::{Identity, Sent, State, View, read};

const SHA: &str = "1111111111111111111111111111111111111111";
const COMMIT: &str = "2222222222222222222222222222222222222222";

fn sent() -> Sent<'static> {
    Sent {
        identity: Identity { repo: "r".into(), run: 7, job: "ci/test".into(), attempt: 2, git_ref: "refs/heads/agent/x".into(), sha: SHA.into() },
        gh_repo: "own/proj",
        branch: "mf/r/7/ci/test-2-ab",
        commit: COMMIT,
        gh_run_id: Some(42),
        dispatched_at: Some("2026-12-31T07:00:00+00:00"),
        home: None,
    }
}

fn run(status: &str, conclusion: Value) -> Value {
    json!({ "id": 42, "run_attempt": 1, "head_sha": COMMIT, "head_branch": "mf/r/7/ci/test-2-ab", "event": "push",
        "path": ".github/workflows/mf.yml", "repository": { "full_name": "Own/Proj" }, "status": status,
        "conclusion": conclusion, "html_url": "https://evil.example/x" })
}

fn job(status: &str, started: Value, completed: Value) -> Value {
    json!({ "id": 9, "run_id": 42, "run_attempt": 1, "head_sha": COMMIT, "name": "job", "status": status,
        "created_at": "2026-12-31T07:00:20Z", "started_at": started, "completed_at": completed })
}

fn view(run: Value, job: Value) -> View {
    read(&sent(), Some(&run), Some(&json!({ "jobs": [job] }))).unwrap()
}

#[test]
fn before_a_runner_takes_it_the_job_waits_on_github_with_no_start() {
    let v = read(&sent(), None, None).unwrap();
    let out = serde_json::to_value(&v).unwrap();
    assert_eq!(out, json!({ "repo": "r", "run": 7, "job": "ci/test", "attempt": 2, "ref": "refs/heads/agent/x", "sha": SHA, "runner": "github", "state": "unseen", "waits_for": "github" }));

    // GitHub stamps started_at on a queued job, and calls a run in progress before any runner has it.
    for status in ["queued", "waiting", "in_progress"] {
        let v = view(run(status, Value::Null), job("queued", json!("2026-12-31T07:00:21Z"), Value::Null));
        assert_eq!((v.state, v.waits_for), (State::Queued, Some("github")), "{status}");
        assert_eq!(v.queued_at.as_deref(), Some("2026-12-31T07:00:20Z"));
        assert_eq!((v.started_at, v.waited_s, v.ran_s), (None, None, None));
    }
    // With no job listed, "in_progress" says neither.
    let v = read(&sent(), Some(&run("in_progress", Value::Null)), None).unwrap();
    assert_eq!((v.state, v.waits_for), (State::Unknown, None));
}

#[test]
fn running_and_done_take_the_jobs_times_and_a_link_built_by_mf() {
    let v = view(run("in_progress", Value::Null), job("in_progress", json!("2026-12-31T07:03:00Z"), Value::Null));
    assert_eq!((v.state, v.waits_for), (State::Running, None));
    assert_eq!(v.link.as_deref(), Some("https://github.com/own/proj/actions/runs/42/attempts/1"));
    assert_eq!((v.waited_s, v.ran_s, v.completed_at), (Some(180), None, None));

    for (conclusion, state) in [("success", State::Pass), ("failure", State::Fail), ("timed_out", State::Timeout), ("cancelled", State::NoVerdict), ("<script>", State::NoVerdict)] {
        let v = view(run("completed", json!(conclusion)), job("completed", json!("2026-12-31T07:03:00Z"), json!("2026-12-31T08:05:05+01:00")));
        assert_eq!(v.state, state, "{conclusion}");
        assert_eq!((v.started_at.as_deref(), v.completed_at.as_deref()), (Some("2026-12-31T07:03:00Z"), Some("2026-12-31T07:05:05Z")));
        assert_eq!((v.waited_s, v.ran_s), (Some(180), Some(125)));
    }
}

#[test]
fn missing_or_out_of_order_stamps_give_no_durations() {
    let done = |s: Value, c: Value| view(run("completed", json!("success")), job("completed", s, c));
    let v = done(Value::Null, json!("soon"));
    assert_eq!((v.state, v.started_at, v.completed_at, v.waited_s, v.ran_s), (State::Pass, None, None, None, None));
    // GitHub's start before mf's dispatch, and its end before its start: nothing is claimed, not zero.
    let v = done(json!("2026-12-31T06:59:59Z"), json!("2026-12-31T06:59:00Z"));
    assert_eq!((v.waited_s, v.ran_s), (None, None));
}

#[test]
fn going_home_is_mfs_fact_beside_githubs_state() {
    let s = Sent { home: Some("no GitHub runner took it in 900s"), ..sent() };
    let v = read(&s, Some(&run("queued", Value::Null)), None).unwrap();
    assert_eq!((v.state, v.waits_for, v.home.as_deref()), (State::Queued, None, s.home));
    assert_eq!(read(&s, None, None).unwrap().state, State::Unseen);
}

#[test]
fn a_wrong_or_ambiguous_identity_is_refused() {
    let ok = || run("completed", json!("success"));
    for (field, other) in [("id", json!(43)), ("head_sha", json!(SHA)), ("head_branch", json!("main")), ("event", json!("pull_request")), ("path", json!(".github/workflows/x.yml")), ("repository", json!({ "full_name": "other/proj" })), ("repository", Value::Null), ("run_attempt", Value::Null)] {
        let mut x = ok();
        x[field] = other;
        assert!(read(&sent(), Some(&x), None).is_err(), "{field}");
    }
    let good = || job("completed", Value::Null, Value::Null);
    let mut bad = vec![vec![good(), good()]];
    for (field, other) in [("run_id", json!(41)), ("run_attempt", json!(2)), ("run_attempt", Value::Null), ("head_sha", json!(SHA)), ("name", json!("other"))] {
        let mut j = good();
        j[field] = other;
        bad.push(vec![j]);
    }
    for jobs in bad {
        assert!(read(&sent(), Some(&ok()), Some(&json!({ "jobs": jobs }))).is_err(), "{jobs:?}");
    }
    let s = Sent { gh_repo: "own/../x", ..sent() };
    assert!(read(&s, Some(&ok()), None).is_err());
}
