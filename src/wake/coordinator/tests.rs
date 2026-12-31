use super::*;
use crate::testfx::{Fx, PrincipalsReply, fake_gateway_principals, fx, messages};

const COORD: &str = "spiffe://wicket.test/t/t0/z/project/a/coordinator";
const DEV: &str = "spiffe://wicket.test/t/t0/z/project-dev/a/developer";
const OTHER: &str = "spiffe://wicket.test/t/t0/z/other/a/coordinator";
const BRANCH: &str = "agent/mf-6gxb-wake";
const ACTOR: &str = "coord-actor";
const OTHER_ACTOR: &str = "other-actor";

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
    let root = &f.forge.root;
    let mut warnings = Vec::new();
    let mut try_send = || send_with_warning(root, "r", BRANCH, &sha, |line| warnings.push(line)).unwrap();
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
    assert_eq!(messages(&sent, 1), [json!({ "to": COORD, "body": { "kind": "merged", "repo": "r", "sha": sha, "branch": BRANCH } })]);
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
    let expected = json!([{ "to": COORD, "body": { "kind": "merged", "repo": "r", "sha": sha, "branch": BRANCH } }]);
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
    let take = |repo, branch, sha| claim(&crate::store::open(&root.dir).unwrap(), repo, branch, sha).unwrap();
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
        assert!(!claim(&crate::store::open(&root.dir).unwrap(), "r", BRANCH, &sha).unwrap());
        send(root, "r", BRANCH, &sha).unwrap();
    }
}
