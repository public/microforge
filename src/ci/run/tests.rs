//! The run's state machine, driven by events alone (mf-8o9.3.2): no thread, box, checkout or
//! gateway. A test says which jobs ended and how, and reads what the machine did.

use super::*;

fn pj(id: &str, needs: &[&str]) -> PlannedJob {
    PlannedJob { id: id.into(), runs_on: "default".into(), lfs: false, needs: needs.iter().map(|s| s.to_string()).collect(), env: Default::default(), timeout_minutes: None, continue_on_error: false, publish: None, warm: None, steps: vec![], notice: None, unpublished: None }
}

fn note(plan: &[PlannedJob]) -> CiNote {
    let jobs: Vec<serde_json::Value> = plan.iter().map(|j| serde_json::json!({ "job": j.id, "runs_on": "default", "status": "queued", "attempt": 1 })).collect();
    serde_json::from_value(serde_json::json!({ "status": "queued", "run": 1, "sha": "a".repeat(40), "ref": "refs/heads/x", "started": "2026-12-19T00:00:00Z", "log": "mf ci log 1", "jobs": jobs })).unwrap()
}

/// A run's machine, its note and the plan, with the world outside fixed.
struct Fake {
    plan: Vec<PlannedJob>,
    m: Machine,
    n: CiNote,
    alongside: Vec<bool>,
    signed: Vec<bool>,
    stopped: Option<String>,
    released: bool,
    /// Whether a thread is free for a job.
    threads: bool,
    publisher_ready: bool,
}

impl Fake {
    fn new(plan: Vec<PlannedJob>) -> Fake {
        let n = note(&plan);
        let k = plan.len();
        Fake { m: Machine::new(k), n, alongside: vec![false; k], signed: vec![false; k], plan, stopped: None, released: false, threads: true, publisher_ready: false }
    }

    fn advance(&mut self) -> Step {
        let ready = self.publisher_ready;
        let signed_ready = move |_: usize, _: &CiNote| if ready { Ready::Yes } else { Ready::Wait };
        let gate = Gate { stopped: self.stopped.clone(), may_publish: true, released: self.released, signed_ready: &signed_ready };
        let shape = Shape { plan: &self.plan, builds_alongside: &self.alongside, consumes_signed: &self.signed };
        let threads = self.threads;
        self.m.advance(&shape, &mut self.n, &gate, &mut |_| threads)
    }

    /// Job `id` ends with `status`: the event that moves the run.
    fn end(&mut self, id: &str, status: &str) -> Step {
        let j = self.n.jobs.iter_mut().find(|j| j.job == id).unwrap();
        assert!(matches!(j.status.as_str(), "queued" | "running"), "{id} ended twice");
        j.status = status.into();
        self.m.ended();
        self.advance()
    }

    fn status(&self, id: &str) -> (&str, Option<&str>) {
        let j = self.n.jobs.iter().find(|j| j.job == id).unwrap();
        (j.status.as_str(), j.summary.as_deref())
    }
}

#[test]
fn a_run_with_no_needs_starts_every_job_at_once_and_is_done_when_the_last_ends() {
    let mut r = Fake::new(vec![pj("ci/a", &[]), pj("ci/b", &[])]);
    let s = r.advance();
    assert_eq!((s.started.as_slice(), s.done), (&[0, 1][..], false));
    assert_eq!(r.m.running(), 2);
    let s = r.end("ci/a", "pass");
    assert_eq!((s.started.len(), s.done), (0, false), "b still runs");
    let s = r.end("ci/b", "pass");
    assert!(s.done, "no job runs and none can start");
}

#[test]
fn a_job_starts_when_the_job_it_needs_has_passed_and_not_before() {
    let mut r = Fake::new(vec![pj("ci/build", &[]), pj("ci/test", &["ci/build"])]);
    assert_eq!(r.advance().started, [0], "test waits for build");
    assert_eq!(r.advance(), Step::default(), "another event changes nothing while build runs");
    let s = r.end("ci/build", "pass");
    assert_eq!(s.started, [1]);
    assert!(r.end("ci/test", "pass").done);
}

#[test]
fn a_job_whose_need_failed_is_skipped_saying_which_and_the_run_ends() {
    let mut r = Fake::new(vec![pj("ci/build", &[]), pj("ci/test", &["ci/build"]), pj("ci/ship", &["ci/test"])]);
    r.advance();
    let s = r.end("ci/build", "fail");
    // One pass in plan order: test is skipped, and ship, looked at after it, sees that.
    assert_eq!(r.status("ci/test"), ("skipped", Some("needs ci/build, which did not pass")));
    assert!(s.dirty);
    assert!(s.done, "nothing runs and nothing can start");
    assert_eq!(r.status("ci/ship"), ("skipped", Some("needs ci/test, which did not pass")));
}

#[test]
fn a_job_whose_need_is_not_in_the_plan_is_left_unrun_when_nothing_else_runs() {
    let mut r = Fake::new(vec![pj("ci/ship", &["ci/ghost"])]);
    let s = r.advance();
    assert!(s.done);
    assert_eq!(r.status("ci/ship"), ("skipped", Some("needs ci/ghost, which did not pass")));
}

#[test]
fn a_stopped_run_skips_the_jobs_not_started_and_leaves_the_running_ones_to_end() {
    let mut r = Fake::new(vec![pj("ci/a", &[]), pj("ci/b", &["ci/a"])]);
    r.advance();
    r.stopped = Some("stopped: its merge queue run had already failed".into());
    let s = r.advance();
    assert_eq!((s.started.len(), s.done), (0, false), "a is still running, so the run isn't over");
    assert_eq!(r.status("ci/b"), ("skipped", Some("stopped: its merge queue run had already failed")));
    assert!(r.end("ci/a", "skipped").done);
}

#[test]
fn a_job_that_passed_in_an_earlier_run_is_kept_and_what_needs_it_starts_at_once() {
    let mut r = Fake::new(vec![pj("ci/build", &[]), pj("ci/test", &["ci/build"])]);
    r.n.jobs[0].status = "pass".into();
    r.n.jobs[0].run = Some(3);
    let s = r.advance();
    assert_eq!(s.started, [1]);
    assert!(r.end("ci/test", "pass").done);
}

#[test]
fn a_run_of_only_kept_jobs_is_done_at_its_first_step() {
    let mut r = Fake::new(vec![pj("ci/build", &[])]);
    r.n.jobs[0].status = "pass".into();
    r.n.jobs[0].run = Some(3);
    assert!(r.advance().done);
}

#[test]
fn a_job_with_no_thread_free_waits_and_starts_on_a_later_event_and_the_run_is_not_done_meanwhile() {
    let mut r = Fake::new(vec![pj("ci/a", &[])]);
    r.threads = false;
    let s = r.advance();
    assert_eq!((s.started.len(), s.deferred, s.done), (0, true, false), "nothing is running, yet the run isn't over");
    r.threads = true;
    assert_eq!(r.advance().started, [0]);
}

#[test]
fn a_job_building_alongside_ignores_its_needs_and_a_signed_consumer_waits_for_the_release() {
    let mut r = Fake::new(vec![pj("ci/build", &["ci/test"]), pj("ci/test", &[]), pj("ci/deploy", &["ci/build"])]);
    r.alongside[0] = true;
    r.signed[2] = true;
    let s = r.advance();
    assert_eq!(s.started, [0, 1], "build starts beside test; deploy waits");
    r.end("ci/build", "pass");
    r.end("ci/test", "pass");
    // Build and test passed but the signed package isn't released: deploy holds, so the run isn't over.
    let s = r.advance();
    assert_eq!((s.started.len(), s.done), (0, true), "nothing can start: the run is over without it");
    assert_eq!(r.status("ci/deploy").1, Some("its needs never ran"));
}

#[test]
fn a_signed_consumer_starts_once_its_publisher_is_ready() {
    let mut r = Fake::new(vec![pj("ci/build", &[]), pj("ci/deploy", &["ci/build"])]);
    r.signed[1] = true;
    r.advance();
    r.publisher_ready = true;
    let s = r.end("ci/build", "pass");
    assert_eq!(s.started, [1]);
}
