use super::*;
use crate::testfx::{Fx, PrincipalsReply, fake_gateway_principals, fx, messages};
use serde_json::Value;

const COORD: &str = "spiffe://wicket.test/t/t0/z/project/a/coordinator";
const DEV: &str = "spiffe://wicket.test/t/t0/z/project-dev/a/developer";
const OTHER: &str = "spiffe://wicket.test/t/t0/z/other/a/coordinator";
const BRANCH: &str = "agent/mf-6gxb-wake";
const ACTOR: &str = "coord-actor";
const OTHER_ACTOR: &str = "other-actor";

fn send(root: &Root, repo: &str, branch: &str, sha: &str) -> Result<()> {
    send_merge(&Forge::new(root.clone()), repo, branch, sha, None, false, |_| {})
}

fn send_merge(forge: &Forge, repo: &str, branch: &str, sha: &str, prior: Option<&CiNote>, queue: bool, warn: impl FnOnce(String)) -> Result<()> {
    if let Some(notice) = prepare_merge(forge, repo, sha, prior, queue)? {
        send_prepared(forge, repo, branch, sha, notice, warn)?;
    }
    Ok(())
}

fn merge_key(repo: &str, sha: &str, branch: &str) -> String {
    format!("coordinator-merged:{repo}:{sha}:{branch}")
}

fn configure(f: &Fx, branch: &str, from: &str, actor: &str) -> String {
    f.commit_file(branch, Some(from), PATH, &format!("coordinator = {actor:?}\n"))
}

fn link(f: &Fx, actor: &str, provider: &str, subject: &str) {
    crate::identity_api::add(&f.forge.root, &f.owner, &json!({ "actor": actor, "provider": provider, "subject": subject })).unwrap();
}

fn fixture() -> (Fx, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
    let f = fx();
    let (url, sent, _) = fake_gateway_principals(PrincipalsReply::Answer(json!({ "principals": [
        { "id": COORD, "state": "hibernated" }, { "id": DEV, "state": "hibernated" }
    ] })));
    std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = {url:?}\n")).unwrap();
    (f, sent)
}

#[test]
fn only_pinned_trusted_main_sets_the_actor() {
    let f = fx();
    let old = f.commit("main", Some("main"), "nothing-configured");
    let rogue = configure(&f, BRANCH, "main", OTHER_ACTOR);
    let root = &f.forge.root;
    assert_eq!(coordinator_actor(root, "r", &old).unwrap(), None);
    assert_eq!(coordinator_actor(root, "r", &rogue).unwrap(), None);
    let head = configure(&f, "main", "main", ACTOR);
    assert_eq!(coordinator_actor(root, "r", &rogue).unwrap(), None);
    assert_eq!(coordinator_actor(root, "r", &head).unwrap().as_deref(), Some(ACTOR));
    configure(&f, "main", "main", OTHER_ACTOR);
    assert_eq!(coordinator_actor(root, "r", &head).unwrap().as_deref(), Some(OTHER_ACTOR));
}

#[test]
fn strict_opt_in_is_separate_from_old_config_readers_and_developer_notices() {
    let (f, sent) = fixture();
    link(&f, ACTOR, super::super::WICKET, COORD);
    let unconfigured = crate::git::resolve(&f.bare, MAIN).unwrap().unwrap();
    send(&f.forge.root, "r", BRANCH, &unconfigured).unwrap();
    let existing = "reviewers = ['rev']\nmain_watchers = ['watch']\n[merge_queue]\nmax_batch = 8\n";
    f.commit_file("main", Some("main"), crate::repoconf::PATH, existing);
    f.commit_file("main", Some("main"), crate::repoconf::NOTICES_PATH, "quiet_merged_hibernated = true\n");
    let valid = configure(&f, "main", "main", ACTOR);
    assert_eq!(coordinator_actor(&f.forge.root, "r", &valid).unwrap().as_deref(), Some(ACTOR));
    let former = format!("principal = {COORD:?}");
    let literal = format!("coordinator = {COORD:?}");
    for invalid in [&former, &literal, "coordinator = 42", "coordiantor = 'typo'", "coordinator = ''", "coordinator = 'two words'", "coordinator = 'coord#session'"] {
        let head = f.commit_file("main", Some("main"), PATH, invalid);
        assert!(send(&f.forge.root, "r", BRANCH, &head).is_err(), "{invalid}");
        let c = crate::repoconf::RepoConfig::load(&f.bare).unwrap();
        assert_eq!(c.reviewers, ["rev"]);
        assert_eq!(c.main_watchers, ["watch"]);
        assert_eq!(c.merge_queue_settings().0.max_batch, 8);
        assert!(crate::repoconf::Notices::quiet_merged_hibernated(&f.bare));
    }
    crate::repoconf::RepoConfig::check(existing).unwrap();
    assert!(sent.lock().unwrap().is_empty());
}

#[test]
fn unresolved_actor_warns_once_and_never_claims_or_uses_another_provider() {
    let (f, sent) = fixture();
    let sha = configure(&f, "main", "main", ACTOR);
    let mut warnings = Vec::new();
    let mut try_send = || send_merge(&f.forge, "r", BRANCH, &sha, None, false, |line| warnings.push(line)).unwrap();
    try_send(); // no link
    link(&f, ACTOR, "another-provider", OTHER);
    try_send(); // don't use another provider even if its subject looks like a Wicket agent
    for subject in ["not-a-principal", "spiffe://test/t/t0/z/project/u/person", &format!("{COORD}#session")] {
        link(&f, ACTOR, super::super::WICKET, subject);
        try_send();
    }
    assert!(sent.lock().unwrap().is_empty());
    // A valid relink is looked up afresh and still has its single send attempt.
    link(&f, ACTOR, super::super::WICKET, COORD);
    try_send();
    try_send();
    assert_eq!(warnings, [format!("mf: r: coordinator {ACTOR} has no valid linked Wicket agent identity; merge notice skipped")]);
    assert_eq!(messages(&sent, 1), [json!({ "to": COORD, "body": { "kind": "merged", "repo": "r", "sha": sha, "branch": BRANCH, "checks": { "state": "none" } } })]);
}

#[test]
fn link_warning_keys_are_scoped_and_bounded_without_eviction() {
    let mut seen = HashSet::new();
    let key = |root: &str, repo: &str, actor: &str| (PathBuf::from(root), repo.into(), actor.into());
    for k in [key("root1", "r", ACTOR), key("root2", "r", ACTOR), key("root1", "s", ACTOR), key("root1", "r", OTHER_ACTOR)] {
        assert!(first_warning(&mut seen, k.clone()));
        assert!(!first_warning(&mut seen, k));
    }
    for i in seen.len()..WARN_LIMIT {
        assert!(first_warning(&mut seen, key("root1", "r", &format!("actor-{i}"))));
    }
    assert!(!first_warning(&mut seen, key("root1", "r", "overflow")));
    assert!(!first_warning(&mut seen, key("root1", "r", ACTOR)));
    assert_eq!(seen.len(), WARN_LIMIT);
}

#[test]
fn only_successful_landing_wakes_the_hibernated_coordinator_despite_developer_quieting() {
    let (f, sent) = fixture();
    configure(&f, "main", "main", ACTOR);
    link(&f, ACTOR, super::super::WICKET, COORD);
    let old = f.commit_file("main", Some("main"), crate::repoconf::NOTICES_PATH, "quiet_merged_hibernated = true\n");
    let sha = f.commit(BRANCH, Some("main"), "change");
    let full_ref = format!("refs/heads/{BRANCH}");
    let c = crate::store::open(&f.forge.root.dir).unwrap();
    crate::store::identity_set(&c, "dev1", super::super::WICKET, DEV).unwrap();
    crate::store::set_branch_owner(&c, "r", &full_ref, "dev1").unwrap();
    f.note_on(&sha, &full_ref, "pass", 1, "2999-01-01T00:00:00Z");

    let lock = f.bare.join("refs/heads/main.lock");
    std::fs::write(&lock, "synthetic competing ref update").unwrap();
    let failed = f.forge.merge(&f.owner, "r", BRANCH).unwrap_err();
    assert!(format!("{failed:?}").contains("main.lock"), "wrong failure: {failed:?}");
    assert_eq!(crate::git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(old.as_str()));
    std::fs::remove_file(lock).unwrap();

    f.forge.merge(&f.owner, "r", BRANCH).unwrap();
    let expected = json!([{ "to": COORD, "body": { "kind": "merged", "repo": "r", "sha": sha, "branch": BRANCH, "checks": { "state": "none" } } }]);
    assert_eq!(messages(&sent, 1), expected.as_array().unwrap().as_slice());
    // Sending again from the same on-disk state is a no-op, even after restart.
    let restarted = crate::forge::Forge::new(f.forge.root.clone());
    send(&restarted.root, "r", BRANCH, &sha).unwrap();
    assert_eq!(*sent.lock().unwrap(), expected.as_array().unwrap().as_slice());
}

#[test]
fn concurrent_attempts_claim_one_merge_per_repo_sha_and_branch() {
    let f = fx();
    let root = &f.forge.root;
    let take = |repo, branch, sha| claim(&crate::store::open(&root.dir).unwrap(), &merge_key(repo, sha, branch), CLAIMED).unwrap();
    std::thread::scope(|s| {
        let a = s.spawn(|| take("r", BRANCH, "c"));
        let b = s.spawn(|| take("r", BRANCH, "c"));
        assert_ne!(a.join().unwrap(), b.join().unwrap());
    });
    assert!(!take("r", BRANCH, "c"));
    assert!(take("elsewhere", BRANCH, "c"));
    assert!(take("r", "agent/another", "c"));
    assert!(take("r", BRANCH, "d"));
}

#[test]
fn gateway_failure_or_unreadable_receipt_does_not_release_the_claim() {
    for reply in [
        r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"recipient refused"}]}}"#,
        "truncated reply",
    ] {
        let f = fx();
        let sha = configure(&f, "main", "main", ACTOR);
        link(&f, ACTOR, super::super::WICKET, COORD);
        let root = &f.forge.root;
        let gateway = tiny_http::Server::http("127.0.0.1:0").unwrap();
        std::fs::write(&root.config, format!("[wake]\ngateway = \"http://{}/mcp\"\n", gateway.server_addr())).unwrap();
        std::thread::scope(|s| {
            let sender = s.spawn(|| send(root, "r", BRANCH, &sha).unwrap());
            let mut req = gateway.recv_timeout(std::time::Duration::from_secs(10)).unwrap().expect("missing gateway call");
            let rpc: serde_json::Value = serde_json::from_reader(req.as_reader()).unwrap();
            assert_eq!(rpc["params"]["name"], "send_message");
            assert_eq!(rpc["params"]["arguments"]["to"], COORD);
            req.respond(tiny_http::Response::from_string(reply)).unwrap();
            sender.join().unwrap();
        });
        drop(gateway);
        assert!(!claim(&crate::store::open(&root.dir).unwrap(), &merge_key("r", &sha, BRANCH), CLAIMED).unwrap());
        send(root, "r", BRANCH, &sha).unwrap();
    }
}

fn job_note(sha: &str, run: u64, git_ref: &str, status: &str, jobs: Value) -> CiNote {
    serde_json::from_value(json!({ "status": status, "run": run, "sha": sha, "ref": git_ref, "started": "2026-12-31T08:00:00Z", "log": "log", "jobs": jobs })).unwrap()
}

fn checks_fixture() -> (Fx, std::sync::Arc<std::sync::Mutex<Vec<Value>>>, String, String) {
    let (f, sent) = fixture();
    configure(&f, "main", "main", ACTOR);
    link(&f, ACTOR, super::super::WICKET, COORD);
    use std::io::Write;
    std::fs::OpenOptions::new().append(true).open(&f.forge.root.config).unwrap()
        .write_all(b"\n[ci]\nsandbox = 'none'\njobs = 2\ntimeout_s = 60\n[ci.env]\nPATH = '/usr/bin:/bin'\nHOME = '/tmp'\n").unwrap();
    let workflow = "on:\n  push:\n    branches: [main]\njobs:\n  test:\n    steps:\n      - run: 'true'\n";
    f.commit_file("main", Some("main"), ".mf/workflows/native.yml", workflow);
    let sha = f.commit_file("main", Some("main"), ".mf/workflows/github.yml", workflow);
    let newer = f.commit("main", Some("main"), "another merge");
    (f, sent, sha, newer)
}

#[test]
fn publisher_snapshot_uses_main_before_at_landing() {
    let (f, sent, _, _) = checks_fixture();
    let workflow = "jobs:\n  build:\n    steps:\n      - run: 'true'\n    publish:\n      package: fixture\n      version: ${MF_SHA}\n      files: [out]\n";
    let old = f.commit_file("main", Some("main"), ".mf/workflows/publish.yml", workflow);
    let sha = f.commit(BRANCH, Some("main"), "change");
    let prior = job_note(&sha, 1, &format!("refs/heads/{BRANCH}"), "pass", json!([
        { "job": "publish/build", "runs_on": "default", "status": "pass" }
    ]));
    f.forge.write_ci_note(&f.bare, &prior).unwrap();
    let old_note = CiNote { sha: old.clone(), git_ref: MAIN.into(), ..prior };
    let unpinned = prepare_merge(&f.forge, "r", &old, Some(&old_note), false).unwrap().unwrap();
    assert_eq!(unpinned.checks, json!({ "state": "unknown" }));
    f.forge.merge(&f.owner, "r", BRANCH).unwrap();
    assert_eq!(crate::git::resolve(&f.bare, &crate::ci_publish::base_ref(&sha)).unwrap(), Some(old));
    let got = messages(&sent, 1);
    assert_eq!(got[0]["body"]["checks"], json!({ "state": "outstanding", "outstanding_workflows": ["github", "native", "publish"] }));
}

#[test]
fn carried_queue_passes_do_not_make_a_followup_due_even_after_a_manual_run() {
    let (f, sent, sha, _) = checks_fixture();
    let jobs = json!([
        { "job": "native/test", "runs_on": "default", "status": "pass" },
        { "job": "github/test", "runs_on": "default", "status": "pass" }
    ]);
    let candidate = job_note(&sha, 1, "refs/mf/queue/1", "pass", jobs.clone());
    send_merge(&f.forge, "r", BRANCH, &sha, Some(&candidate), true, |_| {}).unwrap();
    let got = messages(&sent, 1);
    assert_eq!(got[0]["body"]["checks"], json!({ "state": "settled", "carried_jobs": ["github/test", "native/test"], "carry_source": "queue" }));
    let manual = job_note(&sha, 2, MAIN, "pass", jobs);
    f.forge.write_ci_note(&f.bare, &manual).unwrap();
    send_settled(&f.forge, "r", &sha, 2).unwrap();
    assert_eq!(sent.lock().unwrap().len(), 1);
}

#[test]
fn a_branch_landed_with_another_gets_one_notice_and_leaves_the_checks_to_the_other() {
    let (f, sent, sha, _) = checks_fixture();
    send_merge(&f.forge, "r", BRANCH, &sha, None, true, |_| {}).unwrap();
    let main_run = job_note(&sha, 2, MAIN, "pass", json!([
        { "job": "native/test", "runs_on": "default", "status": "pass" },
        { "job": "github/test", "runs_on": "default", "status": "pass" }
    ]));
    f.forge.write_ci_note(&f.bare, &main_run).unwrap();
    // Main's run has passed already, and still the notice claims nothing about it.
    landed_with(&f.forge, "r", "refs/heads/agent/held", &sha);
    let got = messages(&sent, 2);
    assert_eq!(got[1]["body"], json!({ "kind": "merged", "repo": "r", "sha": sha, "branch": "agent/held", "checks": { "state": "unknown" } }));
    send_settled(&f.forge, "r", &sha, 2).unwrap();
    let got = messages(&sent, 3);
    assert_eq!((&got[2]["body"]["kind"], &got[2]["body"]["branch"]), (&json!("checks_settled"), &json!(BRANCH)));
    assert_eq!(sent.lock().unwrap().len(), 3);
}

#[test]
fn exact_main_verdicts_after_restart_are_once_only_and_exclude_kept_jobs() {
    let (f, sent, first, second) = checks_fixture();
    let candidate = job_note(&first, 1, "refs/mf/queue/1", "pass", json!([
        { "job": "native/test", "runs_on": "default", "status": "pass" }
    ]));
    let later = "agent/later";
    send_merge(&f.forge, "r", BRANCH, &first, Some(&candidate), true, |_| {}).unwrap();
    send_merge(&f.forge, "r", later, &second, None, false, |_| {}).unwrap();
    let got = messages(&sent, 2);
    assert_eq!(got[0]["body"]["checks"], json!({ "state": "outstanding", "outstanding_workflows": ["github"], "carried_jobs": ["native/test"], "carry_source": "queue" }));
    assert_eq!(got[1]["body"]["checks"], json!({ "state": "outstanding", "outstanding_workflows": ["github", "native"] }));
    let db = crate::store::open(&f.forge.root.dir).unwrap();
    let key = merge_key("r", &first, BRANCH);
    assert_eq!(db.query_row("SELECT value FROM meta WHERE key = ?1", [&key], |r| r.get::<_, String>(0)).unwrap(), OUTSTANDING);
    // The old version's key-only insert must still conflict with the new claim.
    assert_eq!(db.execute("INSERT INTO meta(key,value) VALUES (?1,'claimed') ON CONFLICT(key) DO NOTHING", [&key]).unwrap(), 0);
    drop(db);
    let restarted = Forge::new(f.forge.root.clone());
    let second_note = job_note(&second, 3, MAIN, "running", json!([
        { "job": "native/test", "runs_on": "default", "status": "running" },
        { "job": "github/test", "runs_on": "default", "status": "pass" },
        { "job": "native/dependent", "runs_on": "default", "status": "skipped", "summary": "needs native/test, which did not pass" }
    ]));
    restarted.write_ci_note(&f.bare, &second_note).unwrap();
    let db = crate::store::open(&restarted.root.dir).unwrap();
    let runner = crate::store::remote_add(&db, &crate::store::RemoteJob {
        profile: "default".into(), repo: "r".into(), sha: second.clone(), git_ref: MAIN.into(), job: "native/test".into(), run: 3,
        script: "exit 1".into(), env: "{}".into(), timeout_s: 60, log: f.d.path().join("test.log").display().to_string(),
        id: 0, state: "queued".into(), claimed_by: None, claimed_at: None, beat: None, exit_code: None, timed_out: None, why: None, created: 1,
    }).unwrap();
    db.execute("UPDATE remote_jobs SET state = 'done', exit_code = 1 WHERE id = ?1", [runner]).unwrap();
    drop(db);
    crate::ci_workers::adopt(&restarted, "r", &second).unwrap();
    let got = messages(&sent, 3);
    assert_eq!(got[2]["body"], json!({ "kind": "checks_settled", "repo": "r", "sha": second, "branch": later, "checks": { "state": "settled", "run": 3, "status": "fail", "jobs": [{"job":"native/test","status":"fail"}, {"job":"github/test","status":"pass"}, {"job":"native/dependent","status":"skipped"}] } }));
    // Native mf-dispatched GitHub verdicts flow into the same note; no GitHub API or dispatch here.
    let first_note = job_note(&first, 2, MAIN, "pass", json!([
        { "job": "native/test", "runs_on": "default", "status": "pass", "run": 1 },
        { "job": "github/test", "runs_on": "default", "status": "pass" }
    ]));
    restarted.write_ci_note(&f.bare, &first_note).unwrap();
    std::thread::scope(|s| {
        let other = s.spawn(|| send_settled(&restarted, "r", &first, 2).unwrap());
        send_settled(&restarted, "r", &first, 2).unwrap();
        other.join().unwrap();
    });
    let got = messages(&sent, 4);
    assert_eq!(got[3]["body"], json!({ "kind": "checks_settled", "repo": "r", "sha": first, "branch": BRANCH, "checks": { "state": "settled", "run": 2, "status": "pass", "jobs": [{"job":"github/test","status":"pass"}] } }));
    send_settled(&restarted, "r", &second, 3).unwrap();
    assert_eq!(sent.lock().unwrap().len(), 4);
}

#[test]
fn unfinished_publication_and_wrong_or_unknown_runs_are_not_notices() {
    let (f, sent, sha, unrelated) = checks_fixture();
    send_merge(&f.forge, "r", BRANCH, &sha, None, false, |_| {}).unwrap();
    let jobs = json!([{ "job": "native/deploy", "runs_on": "default", "status": "pass", "summary": "exit 0 (newer deploy took over)" }]);
    let valid = job_note(&sha, 9, MAIN, "pass", jobs.clone());
    let mut scheduled = valid.clone();
    scheduled.scheduled = vec!["native".into()];
    let other = job_note(&unrelated, 9, MAIN, "pass", jobs);
    f.forge.write_ci_note(&f.bare, &other).unwrap();
    send_settled(&f.forge, "r", &unrelated, 9).unwrap();
    for mut n in [scheduled, { let mut n = valid.clone(); n.git_ref = "refs/mf/queue/1".into(); n }, { let mut n = valid.clone(); n.status = "superseded".into(); n }, { let mut n = valid.clone(); n.jobs[0].summary = Some(format!("{}: newer landed commit ran it", crate::ci::SUPERSEDED)); n }] {
        f.forge.write_ci_note(&f.bare, &n).unwrap();
        send_settled(&f.forge, "r", &sha, 9).unwrap();
        // A duplicate or recovered result for another run of the same SHA is also ignored.
        n.run = 10;
        f.forge.write_ci_note(&f.bare, &n).unwrap();
        send_settled(&f.forge, "r", &sha, 9).unwrap();
    }
    f.forge.write_ci_note(&f.bare, &valid).unwrap();
    let held = crate::ci_publish::held_dir(&f.forge, "r", &sha);
    std::fs::create_dir_all(&held).unwrap();
    send_settled(&f.forge, "r", &sha, 9).unwrap();
    std::fs::remove_dir(held).unwrap();
    let mut owed = valid.clone();
    owed.summary = Some(format!("{}still signing", crate::ci_publish::PUBLISHING));
    f.forge.write_ci_note(&f.bare, &owed).unwrap();
    send_settled(&f.forge, "r", &sha, 9).unwrap();
    assert_eq!(sent.lock().unwrap().len(), 1);
    f.forge.write_ci_note(&f.bare, &valid).unwrap();
    send_settled(&f.forge, "r", &sha, 9).unwrap();
    let got = messages(&sent, 2);
    assert_eq!(got[1]["body"]["checks"]["jobs"], json!([{ "job": "native/deploy", "status": "pass" }]));
    assert!(!got[1]["body"].to_string().contains("deployed"));
}

#[test]
fn a_fast_result_waits_behind_the_merge_message_and_is_not_lost() {
    let (f, _, sha, _) = checks_fixture();
    let gateway = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let config = std::fs::read_to_string(&f.forge.root.config).unwrap();
    let (_, ci) = config.split_once("[ci]").unwrap();
    std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"http://{}/mcp\"\n[ci]{ci}", gateway.server_addr())).unwrap();
    std::thread::scope(|s| {
        let sender = s.spawn(|| send_merge(&f.forge, "r", BRANCH, &sha, None, false, |_| {}).unwrap());
        let mut merge = gateway.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();
        let rpc: Value = serde_json::from_reader(merge.as_reader()).unwrap();
        assert_eq!(rpc["params"]["arguments"]["body"]["kind"], "merged");
        let note = job_note(&sha, 9, MAIN, "pass", json!([{ "job": "native/test", "runs_on": "default", "status": "pass" }]));
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        // Also exercise the loser inserting the same in-flight key. It must not clear the winner.
        send_merge(&f.forge, "r", BRANCH, &sha, None, false, |_| {}).unwrap();
        assert!(Sending::contains(&f.forge.root, &merge_key("r", &sha, BRANCH)));
        send_settled(&f.forge, "r", &sha, 9).unwrap();
        assert!(gateway.try_recv().unwrap().is_none());
        let ok = r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"sent"}]}}"#;
        merge.respond(tiny_http::Response::from_string(ok)).unwrap();
        let mut result = gateway.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();
        let rpc: Value = serde_json::from_reader(result.as_reader()).unwrap();
        assert_eq!(rpc["params"]["arguments"]["body"]["kind"], "checks_settled");
        result.respond(tiny_http::Response::from_string(ok)).unwrap();
        sender.join().unwrap();
    });
}
