//! One test per kind of waiting (mf-pg06.8): fixed facts, a fixed clock, no sleeps.

use super::*;

/// 2026-12-26T12:00:00Z.
const NOW: i64 = 1_798_286_400;
const MIN: i64 = 60;

fn job(f: impl FnOnce(&mut Job)) -> Job {
    let mut j = Job { job: "ci/test".into(), status: "running".into(), box_started: Some(NOW - 5 * MIN), usual_s: Some(720), node: Some("n2".into()), ends_at: Some(NOW + 10 * MIN), ..Job::default() };
    f(&mut j);
    j
}

fn ci_of(j: Job) -> Ci {
    Ci { run: Some(7), jobs: vec![j], ..Ci::default() }
}

fn only(w: Vec<Wait>) -> Wait {
    assert_eq!(w.len(), 1, "{w:?}");
    w.into_iter().next().unwrap()
}

fn queued(ci: Option<Ci>) -> Branch {
    Branch { queued: Some(Queued { ahead: true, batch_run: Some(7), ..Queued::default() }), ci, ..Branch::default() }
}

#[test]
fn a_running_job_says_its_machine_its_usual_time_and_its_limit() {
    let w = only(ci_waits(&ci_of(job(|_| {})), NOW));
    assert_eq!((w.kind, w.listed, w.run), ("running", false, Some(7)));
    assert_eq!(w.text, "ci/test runs on n2; usually 12 min. Its time limit ends it.");
    assert_eq!((w.since.as_deref(), w.until.as_deref()), (Some("2026-12-26T11:55:00Z"), Some("2026-12-26T12:10:00Z")));
}

#[test]
fn a_run_of_45_minutes_that_usually_takes_12_is_listed_as_much_slower() {
    // 2026-12-26: a queue candidate ran 45 minutes on a slow machine into its limit, twice, and
    // the page said nothing.
    let w = only(branch_waits(&queued(Some(ci_of(job(|j| j.box_started = Some(NOW - 45 * MIN))))), NOW));
    assert_eq!((w.kind, w.listed), ("slow", true));
    assert_eq!(w.text, "ci/test runs on n2, much slower than usual (usually 12 min). Its time limit ends it.");
    // Twice the usual but not five minutes over it is not.
    let w = only(ci_waits(&ci_of(job(|j| (j.usual_s, j.box_started) = (Some(60), Some(NOW - 3 * MIN)))), NOW));
    assert_eq!(w.kind, "running");
}

#[test]
fn what_mf_doesnt_know_of_a_job_is_left_out() {
    let w = only(ci_waits(&ci_of(job(|j| (j.node, j.ends_at, j.usual_s) = (None, None, None))), NOW));
    assert_eq!(w.text, "ci/test runs; no usual time yet.");
    assert_eq!(w.until, None);
}

#[test]
fn a_github_job_is_never_slow() {
    let j = job(|j| (j.github, j.box_started, j.started) = (true, None, Some(NOW - 300 * MIN)));
    let w = only(ci_waits(&ci_of(j), NOW));
    assert_eq!((w.kind, w.listed), ("github", false));
    assert_eq!(w.text, "ci/test is on GitHub.");
    assert_eq!(w.since.as_deref(), Some("2026-12-26T07:00:00Z"));
}

#[test]
fn a_job_waiting_for_githubs_machine_doesnt_wait_for_a_box_or_a_worker() {
    let j = job(|j| (j.github, j.status, j.there, j.box_started, j.started) = (true, "queued".into(), Some("waiting".into()), None, Some(NOW - 30 * MIN)));
    let mut ci = ci_of(j);
    // Its run's row is still in the spool while it goes.
    ci.spool = Some(Spool { place: 1, of: 1, claimed: true, put_back: None, queued_at: Some(NOW - 30 * MIN) });
    let w = only(ci_waits(&ci, NOW));
    assert_eq!((w.kind, w.text.as_str()), ("github", "ci/test waits for GitHub's machine."));
}

#[test]
fn a_job_that_says_what_it_waits_for_is_listed_until_then() {
    let j = job(|j| j.waiting = Some((NOW + 20 * MIN, "one deploy per 30 minutes".into())));
    let w = only(ci_waits(&ci_of(j), NOW));
    assert_eq!((w.kind, w.listed, w.until.as_deref()), ("job_waits", true, Some("2026-12-26T12:20:00Z")));
    assert_eq!(w.text, "ci/test waits: one deploy per 30 minutes.");
    // A job that goes on earlier says `until` now, which ends the wait at once.
    let j = job(|j| j.waiting = Some((NOW, "going on".into())));
    assert_eq!(only(ci_waits(&ci_of(j), NOW)).kind, "running");
    // Once that time is past, it just runs again.
    let j = job(|j| j.waiting = Some((NOW - MIN, "one deploy per 30 minutes".into())));
    assert_eq!(only(ci_waits(&ci_of(j), NOW)).kind, "running");
}

fn waiting_job() -> Job {
    job(|j| (j.status, j.box_started, j.started) = ("queued".into(), None, Some(NOW - 2 * MIN)))
}

fn spool(f: impl FnOnce(&mut Spool)) -> Spool {
    let mut s = Spool { place: 3, of: 5, queued_at: Some(NOW - 30 * MIN), ..Spool::default() };
    f(&mut s);
    s
}

#[test]
fn a_box_with_no_room_says_what_is_short_and_promises_only_room_there() {
    let raw = "no room on node n2 for the box: memory: it asks for 8.0 GiB, and 3.0 of the node's 30.0 are free";
    let ci = Ci { line: Some(Line { place: 1, refused: Some(raw.into()), pending: None }), spool: Some(spool(|s| s.claimed = true)), ..ci_of(waiting_job()) };
    let w = only(ci_waits(&ci, NOW));
    assert_eq!((w.kind, w.listed), ("room", true));
    assert_eq!(w.text, "Waits for a box: too little memory (needs 8.0 GiB, 3.0 of 30.0 free). Starts when there is room there.");
    // Since its job began waiting for a box, which the note keeps: not since it was queued.
    assert_eq!(w.since.as_deref(), Some("2026-12-26T11:58:00Z"));
}

#[test]
fn wickets_own_words_never_reach_the_page() {
    // Its answer is free text: here it names another repository's box, branch and run.
    let other = "a box named mf-ci-secret-repo-tests runs agent/plan for run_01abc";
    for (said, why) in [
        (format!("gateway spawn: not started: {other}"), "wicket did not start it, and its log says why"),
        (format!("not started: may start at most 4 boxes: {other}"), "mf has as many boxes as wicket allows it"),
        (format!("no node of this tenant may take this box now: {other}"), "no machine has room for it"),
    ] {
        let ci = Ci { line: Some(Line { place: 1, refused: Some(said), pending: None }), ..ci_of(waiting_job()) };
        assert_eq!(only(ci_waits(&ci, NOW)).text, format!("Waits for a box: {why}. mf keeps asking."));
    }
}

#[test]
fn what_is_kept_of_a_running_job_goes_with_it() {
    let at = |n| job_live("gone-test", n, "ci/test");
    // A box's word after the job's end adds nothing.
    job_box("gone-test", 1, "ci/test", Some("n2".into()), NOW);
    assert_eq!(at(1), Live::default());
    job_starts("gone-test", 2, "ci/test", false);
    job_box("gone-test", 2, "ci/test", Some("n2".into()), NOW);
    assert_eq!(at(2).ends_at, Some(NOW));
    let panicked = std::thread::spawn(|| {
        let _gone = GoneOnPanic("gone-test".into(), 2, "ci/test".into());
        panic!("test: a job's thread dies");
    });
    assert!(panicked.join().is_err());
    assert_eq!(at(2), Live::default());
}

#[test]
fn a_job_in_line_says_its_place_and_names_nobody_ahead() {
    let ci = Ci { line: Some(Line { place: 3, ..Line::default() }), ..ci_of(waiting_job()) };
    let w = only(ci_waits(&ci, NOW));
    assert_eq!((w.kind, w.text.as_str()), ("line", "Waits for a box, 3rd in the line every repository shares."));
}

#[test]
fn a_spooled_commit_says_its_place_and_one_put_back_when_it_is_tried_again() {
    let w = only(ci_waits(&Ci { spool: Some(spool(|_| {})), ..Ci::default() }, NOW));
    assert_eq!((w.kind, w.text.as_str()), ("spool", "Waits for a CI worker, 3rd of 5 in line."));
    let w = only(ci_waits(&Ci { spool: Some(spool(|s| s.put_back = Some((2, NOW + MIN)))), ..Ci::default() }, NOW));
    assert_eq!((w.kind, w.text.as_str()), ("put_back", "Failed to start 2 times; mf tries again."));
    assert_eq!(w.until.as_deref(), Some("2026-12-26T12:01:00Z"));
}

#[test]
fn a_paused_queue_says_who_and_why_to_every_queued_branch() {
    let q = queue_wait(&Queue { paused: Some(("alex".into(), "main is red".into(), Some(NOW - MIN))), drain: Some(Drain::default()), ..Queue::default() }).unwrap();
    assert_eq!((q.kind, q.text.as_str()), ("paused", "The queue is paused by alex: main is red. An owner resumes it."));
    let mut b = queued(Some(ci_of(job(|_| {}))));
    b.queued.as_mut().unwrap().held = Some(q.clone());
    assert_eq!(only(branch_waits(&b, NOW)), q);
}

#[test]
fn a_drain_says_who_why_and_when_it_lapses() {
    let d = Drain { by: Some("oval".into()), why: Some("deploy waits for room on home1".into()), since: Some(NOW - MIN), leased: true };
    let q = queue_wait(&Queue { drain: Some(d), turn: true, ..Queue::default() }).unwrap();
    assert_eq!((q.kind, q.until.as_deref()), ("drain", None), "a lease is renewed: no end is promised");
    assert_eq!(q.text, "New jobs are on hold by oval: deploy waits for room on home1. They start when the hold is lifted, or once its holder stops renewing it.");
}

#[test]
fn a_deploys_turn_says_what_is_queued_goes_first() {
    let q = queue_wait(&Queue { turn: true, ..Queue::default() }).unwrap();
    assert_eq!((q.kind, q.text.as_str()), ("turn", "New jobs are on hold for a deploy; what was queued before it goes first."));
}

#[test]
fn a_hold_over_main_says_what_releases_it() {
    let q = queue_wait(&Queue { hold: Some((true, Some(9), Some(NOW - MIN))), ..Queue::default() }).unwrap();
    assert_eq!((q.kind, q.run), ("main", Some(9)));
    assert_eq!(q.text, "Held: main fails the same way (run 9). Released when main passes, main moves, or an owner can release it with mf queue release.");
    let q = queue_wait(&Queue { hold: Some((false, None, None)), ..Queue::default() }).unwrap();
    assert_eq!(q.text, "Waits for main's own result on the failing test.");
}

#[test]
fn a_lingering_batch_says_for_whom_and_until_when() {
    let q = queue_wait(&Queue { linger: Some(("agent/x".into(), NOW + 3 * MIN)), ..Queue::default() }).unwrap();
    assert_eq!((q.kind, q.until.as_deref()), ("linger", Some("2026-12-26T12:03:00Z")));
    assert_eq!(q.text, "The batch waits for agent/x, whose CI is almost done.");
}

#[test]
fn a_branch_behind_the_batch_waits_for_it_and_one_in_it_is_not_listed() {
    let mut b = queued(None);
    let w = only(branch_waits(&b, NOW));
    assert_eq!((w.kind, w.listed, w.text.as_str()), ("in_batch", false, "Is in the batch under test (run 7)."));
    b.queued.as_mut().unwrap().next = true;
    let w = only(branch_waits(&b, NOW));
    assert_eq!((w.kind, w.listed, w.text.as_str()), ("batch_ahead", true, "Waits for the batch ahead (run 7); it is tested when that ends."));
    // A failed batch is searched, not just tested.
    b.queued.as_mut().unwrap().searching = true;
    assert_eq!(only(branch_waits(&b, NOW)).text, "Waits for the search of the failed batch ahead (run 7) to finish.");
    b.queued.as_mut().unwrap().searching = false;
    // With no batch under test there is nothing ahead to wait for.
    b.queued.as_mut().unwrap().ahead = false;
    let w = only(branch_waits(&b, NOW));
    assert_eq!((w.kind, w.text.as_str()), ("starting", "In the merge queue; its test run hasn't started yet."));
}

#[test]
fn a_draft_says_it_only_in_its_row() {
    let w = only(branch_waits(&Branch { draft: true, review: Some(None), ..Branch::default() }, NOW));
    assert_eq!((w.kind, w.listed, w.text.as_str()), ("draft", false, "Draft: its agent isn't done."));
}

#[test]
fn a_branch_waiting_for_a_review_or_a_passkey_is_listed() {
    let w = only(branch_waits(&Branch { review: Some(Some(NOW - 90 * MIN)), ..Branch::default() }, NOW));
    assert_eq!((w.kind, w.listed, w.since.as_deref()), ("review", true, Some("2026-12-26T10:30:00Z")));
    let w = only(branch_waits(&Branch { passkey: Some(Some(NOW)), ..Branch::default() }, NOW));
    assert_eq!((w.kind, w.listed, w.text.as_str()), ("passkey", true, "Waits for a passkey: approve it on What needs you."));
    let b = Branch { unsignable: Some("Split it.".into()), when_green: Some((Some(4), None, true)), ..Branch::default() };
    let w = only(branch_waits(&b, NOW));
    assert_eq!((w.kind, w.listed, w.text.as_str()), ("passkey", true, "Can't be signed: Split it."));
}

#[test]
fn a_branch_for_its_agent_says_why_only_in_its_row() {
    for (why, text) in [
        (Agent::CiFailed(Some(4)), "Waits for its agent: CI failed (run 4). A new push releases it."),
        (Agent::Changes, "Waits for its agent: changes were requested."),
        (Agent::Conflicts, "Waits for its agent: it conflicts with main."),
        (Agent::NoCi, "No CI run yet; mf ci run starts one."),
    ] {
        let w = only(branch_waits(&Branch { agent: Some((why, None)), ..Branch::default() }, NOW));
        assert_eq!((w.kind, w.listed, w.text.as_str()), ("agent", false, text));
    }
}

#[test]
fn an_approved_branch_says_it_queues_by_itself_or_that_nobody_queued_it() {
    let w = only(branch_waits(&Branch { when_green: Some((Some(4), None, false)), ..Branch::default() }, NOW));
    assert_eq!((w.kind, w.listed, w.text.as_str()), ("when_green", true, "Queues by itself when run 4 passes."));
    let w = only(branch_waits(&Branch { when_green: Some((Some(4), None, true)), ..Branch::default() }, NOW));
    assert_eq!(w.text, "Its CI passed; mf queues it by itself.");
    let w = only(branch_waits(&Branch { ready: Some(None), ..Branch::default() }, NOW));
    assert_eq!((w.kind, w.listed, w.text.as_str()), ("ready", true, "Ready to merge; nobody has queued it."));
}

#[test]
fn a_branchs_own_run_is_only_its_rows() {
    let ci = Ci { spool: Some(spool(|_| {})), ..Ci::default() };
    let w = only(branch_waits(&Branch { ci: Some(ci), ..Branch::default() }, NOW));
    assert_eq!((w.kind, w.listed), ("spool", false));
}

#[test]
fn a_jobs_node_and_limit_are_kept_while_it_goes() {
    job_starts("live-r", 1, "ci/test", false);
    job_box("live-r", 1, "ci/test", Some("n2".into()), NOW);
    assert_eq!(job_live("live-r", 1, "ci/test"), Live { github: false, node: Some("n2".into()), ends_at: Some(NOW) });
    job_ended("live-r", 1, "ci/test");
    assert_eq!(job_live("live-r", 1, "ci/test"), Live::default());
}

/// The board's waits for `branch`, as mf builds them.
fn on_board(forge: &crate::forge::Forge, branch: &str) -> Vec<(String, String, Option<String>)> {
    let board = forge.queue(None).unwrap();
    let full = format!("refs/heads/{branch}");
    let rows = board.as_array().unwrap_or_else(|| board["items"].as_array().unwrap());
    let row = rows.iter().find(|r| r["ref"] == full.as_str()).unwrap_or_else(|| panic!("no {branch} on {board}"));
    row["waits"].as_array().unwrap().iter().map(|w| (w["kind"].as_str().unwrap().to_string(), w["text"].as_str().unwrap().to_string(), w["since"].as_str().map(String::from))).collect()
}

fn kinds(w: &[(String, String, Option<String>)]) -> Vec<&str> {
    w.iter().map(|w| w.0.as_str()).collect()
}

#[test]
fn what_mf_writes_is_what_the_board_says() {
    let f = crate::testfx::fx();
    let note = |branch: &str, status: &str, run: u64| {
        let sha = f.commit_file(branch, Some("main"), branch.trim_start_matches("agent/"), branch);
        if !status.is_empty() {
            f.note_on(&sha, &format!("refs/heads/{branch}"), status, run, "2026-12-26T10:00:00Z");
        }
        sha
    };
    note("agent/ready", "pass", 1);
    note("agent/failed", "fail", 2);
    note("agent/draft", "pass", 3);
    f.forge.review_draft(&f.owner, "r", "agent/draft", true).unwrap();
    note("agent/asked", "pass", 4);
    f.forge.request_review(&f.owner, "r", "agent/asked", None, None).unwrap();
    note("agent/changes", "pass", 5);
    f.forge.review(&f.owner, "r", "agent/changes", "changes", Some("say why".to_string())).unwrap();
    let spooled = note("agent/spooled", "", 0);
    let c = crate::store::open(&f.forge.root.dir).unwrap();
    crate::store::spool_add(&c, &crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/spooled".into(), sha: spooled, pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None }).unwrap();
    note("agent/green", "running", 6);
    crate::merge_queue::add_when_green(&f.forge, &f.owner, "r", &["agent/green".to_string()]).unwrap();
    for (branch, kind) in [("agent/ready", "ready"), ("agent/failed", "agent"), ("agent/draft", "draft"), ("agent/asked", "review"), ("agent/changes", "agent"), ("agent/spooled", "spool"), ("agent/green", "when_green")] {
        let w = on_board(&f.forge, branch);
        assert_eq!(kinds(&w).first(), Some(&kind), "{branch}: {w:?}");
    }
    note("agent/queued", "pass", 7);
    crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/queued".to_string()], false).unwrap();
    let w = on_board(&f.forge, "agent/queued");
    assert_eq!(kinds(&w), ["starting"], "{w:?}");
    note("agent/noci", "", 0);
    let w = on_board(&f.forge, "agent/noci");
    assert_eq!(w.iter().map(|w| w.1.as_str()).collect::<Vec<_>>(), ["No CI run yet; mf ci run starts one."], "{w:?}");
    // A worker takes it, fails to start it and puts it back.
    let (id, _) = crate::store::spool_claim(&c, "test", i64::MAX).unwrap().unwrap();
    crate::store::spool_put_back(&c, id).unwrap();
    let w = on_board(&f.forge, "agent/spooled");
    assert_eq!(kinds(&w), ["put_back"], "{w:?}");
    crate::merge_queue::pause::pause(&f.forge, &f.owner, "r", "release day").unwrap();
    let w = on_board(&f.forge, "agent/queued");
    assert_eq!(kinds(&w), ["paused"], "{w:?}");
    assert!(w[0].1.contains("release day") && w[0].2.is_some(), "{w:?}");
}

#[test]
fn a_real_run_says_its_jobs_waits_and_forgets_them_at_their_end() {
    // mf-pg06.8: mf's own run of a job that says by mark what it waits for, another just running,
    // and a third in its line for boxes: all are said together.
    let f = crate::testfx::fx();
    std::fs::write(&f.forge.root.config, "[ci]\nsandbox = \"none\"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = \"/usr/local/bin:/usr/bin:/bin\"\nHOME = \"/tmp\"\n").unwrap();
    let go = f.d.path().join("go");
    let until = chrono::Utc::now().timestamp() + 3600;
    let steps = format!("    runs-on: default\n    steps:\n      - run: |\n          echo \"::$MF_MARK waiting until={until}::a deploy slot\"\n          while [ ! -e {} ]; do sleep 0.1; done\n", go.display());
    let quiet: String = steps.lines().filter(|l| !l.contains("MF_MARK")).map(|l| format!("{l}\n")).collect();
    let workflow = format!("jobs:\n  pg068a:\n{steps}  pg068b:\n{quiet}");
    let sha = f.commit_file("agent/real", Some("main"), ".mf/workflows/ci.yml", &workflow);
    let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/real".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
    let forge = f.forge.clone();
    let running = std::thread::spawn(move || crate::ci::run_commit(&forge, &job, None).unwrap());
    let mut seen = vec![];
    for _ in 0..300 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if f.forge.ci_note(&f.bare, &sha).unwrap().is_none() {
            continue;
        }
        seen = on_board(&f.forge, "agent/real");
        if kinds(&seen) == ["job_waits", "running"] {
            break;
        }
    }
    let run = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().run;
    // A third job of the run in mf's own line for boxes, refused for want of room.
    let line = crate::ci_line::line_for("pg068-test-gateway");
    let why = "no room on node n2 for the box: memory: it asks for 8.0 GiB, and 3.0 of the node's 30.0 are free";
    let id = line.join_refused(2, 1, "8 GiB".into(), std::time::Instant::now(), Some(("r".into(), run, "ci/pg068c".into())), why);
    let beside = on_board(&f.forge, "agent/real");
    line.leave(id);
    let kept = |j: &str| job_is_kept("r", run, j);
    let was_kept = kept("ci/pg068a") || kept("ci/pg068b");
    std::fs::write(&go, "").unwrap();
    running.join().unwrap();
    assert_eq!(kinds(&seen), ["job_waits", "running"], "{seen:?}");
    assert_eq!(kinds(&beside), ["job_waits", "running", "room"], "{beside:?}");
    assert!(beside[2].1.starts_with("Waits for a box: too little memory"), "{beside:?}");
    assert!(was_kept && !kept("ci/pg068a") && !kept("ci/pg068b"), "what was kept of a job ends with it");
    let times: i64 = crate::store::open(&f.forge.root.dir).unwrap().query_row("SELECT COUNT(*) FROM job_times WHERE repo = 'r'", [], |r| r.get(0)).unwrap();
    assert_eq!(times, 2, "each pass's time is recorded");
}

#[test]
fn a_waiting_box_is_said_beside_a_running_job_since_it_began_waiting() {
    let mut ci = ci_of(job(|_| {}));
    ci.jobs.push(waiting_job());
    ci.line = Some(Line { place: 2, ..Line::default() });
    let w = ci_waits(&ci, NOW);
    assert_eq!(w.iter().map(|w| w.kind).collect::<Vec<_>>(), ["running", "line"]);
    assert_eq!(w[1].since.as_deref(), Some("2026-12-26T11:58:00Z"));
    // Not known: no time rather than a wrong one.
    let ci = Ci { line: Some(Line { place: 2, ..Line::default() }), spool: Some(spool(|_| {})), ..Ci::default() };
    assert_eq!(only(ci_waits(&ci, NOW)).since, None);
}

#[test]
fn mains_ordinary_wait_for_a_worker_is_not_stuck() {
    let spooled = |ago: i64| ci_waits(&Ci { spool: Some(spool(|s| (s.claimed, s.queued_at) = (true, Some(NOW - ago)))), ..Ci::default() }, NOW);
    assert!(main_waits(spooled(60), false, NOW).is_empty());
    assert_eq!(main_waits(spooled(60), true, NOW).len(), 1, "main is held over");
    assert_eq!(main_waits(spooled(301), false, NOW).len(), 1, "unusual");
}

#[test]
fn a_passkey_nobody_was_asked_for_says_what_asks_and_names_no_page() {
    let w = only(branch_waits(&Branch { passkey: Some(None), when_green: Some((Some(4), None, true)), ..Branch::default() }, NOW));
    assert_eq!((w.kind, w.since, w.text.as_str()), ("passkey", None, "Needs a passkey: queue or merge it, and mf asks for one."));
    // One asked for comes before a review.
    let w = only(branch_waits(&Branch { passkey: Some(Some(NOW - MIN)), review: Some(None), ..Branch::default() }, NOW));
    assert_eq!((w.kind, w.text.as_str()), ("passkey", "Waits for a passkey: approve it on What needs you."));
}

#[test]
fn a_box_wait_is_since_a_job_without_its_box_began_waiting() {
    let mut ci = ci_of(job(|_| {}));
    // One between its box and its "running" note has waited: its earlier start isn't this wait's.
    ci.jobs.push(Job { status: "queued".into(), started: Some(NOW - 30 * MIN), box_started: Some(NOW - MIN), ..waiting_job() });
    ci.jobs.push(waiting_job());
    ci.line = Some(Line { place: 2, ..Line::default() });
    let w = ci_waits(&ci, NOW);
    assert_eq!(w.last().unwrap().since.as_deref(), Some("2026-12-26T11:58:00Z"));
}

#[test]
fn open_threads_are_said_where_the_branch_is_on_its_way_to_main() {
    let held = |b: Branch| Branch { threads: Some(2), ..b };
    let said = "2 review threads are open and hold the merge until they are resolved or dismissed.";
    let w = only(branch_waits(&held(Branch { ready: Some(Some(NOW)), ..Branch::default() }), NOW));
    assert_eq!((w.kind, w.text.as_str(), w.listed), ("threads", said, true));
    for b in [queued(None), Branch { passkey: Some(None), ..Branch::default() }, Branch { when_green: Some((Some(7), None, false)), ..Branch::default() }] {
        let w = branch_waits(&held(b), NOW);
        assert_eq!(w.last().map(|w| w.text.as_str()), Some(said), "{w:?}");
        assert!(w.len() > 1, "{w:?}");
    }
    let mut passed = queued(None);
    passed.queued.as_mut().unwrap().standing = Some(Standing::Passed(Some(7)));
    assert_eq!(branch_waits(&passed, NOW)[0].text, "Its test run passed (run 7); the queue merges it next.");
    assert_eq!(branch_waits(&held(passed), NOW)[0].text, "Its test run passed (run 7).");
    let one = only(branch_waits(&Branch { threads: Some(1), ready: Some(None), ..Branch::default() }, NOW));
    assert_eq!(one.text, "1 review thread is open and holds the merge until it is resolved or dismissed.");
}

#[test]
fn a_drop_hides_neither_a_later_review_nor_changes_and_is_over_once_queued_again() {
    let dropped = |why: &str| Some(Dropped { why: why.into(), ci: None, since: None });
    let b = Branch { dropped: dropped("conflicts with main: a"), review: Some(Some(NOW)), ..Branch::default() };
    assert_eq!(branch_waits(&b, NOW).iter().map(|w| w.kind).collect::<Vec<_>>(), ["dropped", "review"]);
    let b = Branch { dropped: dropped("conflicts with main: a"), agent: Some((Agent::Changes, Some(NOW))), ..Branch::default() };
    let w = branch_waits(&b, NOW);
    assert_eq!(w.iter().map(|w| (w.kind, w.listed)).collect::<Vec<_>>(), [("dropped", true), ("agent", true)]);
    // The drop that is those changes says them once.
    let b = Branch { dropped: dropped("oval asked for changes on its queued head abc after it was queued"), agent: Some((Agent::Changes, None)), ..Branch::default() };
    assert_eq!(branch_waits(&b, NOW).len(), 1);
    let b = Branch { dropped: dropped("x"), passkey: Some(Some(NOW)), draft: true, ..Branch::default() };
    assert_eq!(branch_waits(&b, NOW).iter().map(|w| w.kind).collect::<Vec<_>>(), ["passkey", "dropped", "draft"]);
    let b = Branch { dropped: dropped("x"), when_green: Some((Some(7), None, false)), ..Branch::default() };
    assert_eq!(branch_waits(&b, NOW).iter().map(|w| w.kind).collect::<Vec<_>>(), ["when_green"]);
    let b = Branch { dropped: dropped("x"), ..queued(None) };
    assert!(branch_waits(&b, NOW).iter().all(|w| w.kind != "dropped"));
}

#[test]
fn a_drop_that_says_to_queue_again_says_it_once() {
    let text = |why: &str| only(branch_waits(&Branch { dropped: Some(Dropped { why: why.into(), ci: None, since: None }), ..Branch::default() }, NOW)).text;
    assert_eq!(text("its head moved: queue it again"), "Dropped: its head moved: queue it again.");
    assert_eq!(text("conflicts with main: a"), "Dropped: conflicts with main: a. Rebase and push.");
}

#[test]
fn what_releases_a_drop_goes_by_its_kind_never_by_what_a_person_wrote_in_it() {
    let text = |why: &str| only(branch_waits(&Branch { dropped: Some(Dropped { why: why.into(), ci: None, since: None }), ..Branch::default() }, NOW)).text;
    let owned = "its author owned the batch's failure: my change breaks the one ahead of it in the queue";
    assert_eq!(text(owned), format!("Dropped: {owned}. Push a fix or queue it again."));
    let changes = "rev asked for changes on its queued head abc after it was queued: please ask for a review from security";
    assert_eq!(text(changes), format!("Dropped: {changes}. Push a fix."));
    let echoed = "its author owned the batch's failure: rev asked for changes on its queued head, so queue it again";
    assert!(text(echoed).ends_with(" Push a fix or queue it again."), "{}", text(echoed));
    assert!(text("conflicts with main: a (with the 2 branches ahead of it in the queue)").ends_with(" Once those have merged, rebase and push."));
    // A name may hold a ':'; more than one word before mf's is no name, and chooses nothing.
    let named = "oidc:rev asked for changes on its queued head abc after it was queued";
    assert_eq!(text(named), format!("Dropped: {named}. Push a fix."));
    let quoted = "history guard refused a commit saying rev asked for changes on its queued head abc";
    assert_eq!(text(quoted), format!("Dropped: {quoted}. Push a fix or queue it again."));
    // What releases it is at the end of the reason, never only somewhere inside.
    let inside = "history guard refused a commit saying queue it again when you like";
    assert_eq!(text(inside), format!("Dropped: {inside}. Push a fix or queue it again."));
}

#[test]
fn held_over_main_the_branch_under_test_says_how_its_run_goes() {
    let held = wait("main", "Held: main fails.".into(), None, true);
    let mut b = queued(Some(ci_of(job(|_| {}))));
    b.queued.as_mut().unwrap().held = Some(held);
    assert_eq!(branch_waits(&b, NOW)[0].kind, "main");
    b.queued.as_mut().unwrap().under_test = true;
    assert_eq!(branch_waits(&b, NOW)[0].kind, "running");
    // A pause holds it all the same.
    b.queued.as_mut().unwrap().held = Some(wait("paused", "Paused.".into(), None, true));
    assert_eq!(branch_waits(&b, NOW)[0].kind, "paused");
}
