use super::*;
use crate::config::{NewToken, Role, Root};

/// A data root whose mf.db is as today's build leaves it: tokens, a passkey user, grants, and
/// records naming people and agents that hold no token, with the people migration not yet run.
fn today_shaped() -> (tempfile::TempDir, Root, Connection) {
    let d = tempfile::tempdir().unwrap();
    let root = Root::new(d.path());
    root.ensure().unwrap();
    root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
    root.add_token("bob", Role::Agent, &NewToken { agent: Some("dev1".into()), ..Default::default() }).unwrap();
    let c = crate::store::open(&root.dir).unwrap();
    c.execute_batch("DELETE FROM people; DELETE FROM person_logins; DELETE FROM forge_roles; DELETE FROM meta WHERE key = 'people_migrated';").unwrap();
    c.execute("INSERT INTO passkeys (id, user, x, y, sign_count, name, created) VALUES ('k', 'pat', x'00', x'00', 0, 'k', '2026-01-01T00:00:00Z')", []).unwrap();
    // The token log: carol's revoked token, and an agent of hers that is gone.
    let log = root.audit_path();
    std::fs::write(&log, "").unwrap();
    crate::audit::append_file(&log, "shell:root", "token_add", json!({ "token": "x", "user": "carol", "agent": "old-agent" })).unwrap();
    crate::audit::append_file(&log, "shell:root", "token_revoke", json!({ "token": "x", "user": "carol", "agent": "old-agent" })).unwrap();
    crate::store::identity_set(&c, "ghost", crate::wake::WICKET, "spiffe://t/z/a/ghost").unwrap();
    crate::store::set_branch_owner(&c, "r", "refs/heads/agent/x", "dev1").unwrap();
    (d, root, c)
}

fn state(c: &Connection, h: &str) -> Option<(String, Option<String>)> {
    get(c, h).unwrap().map(|p| (p.state, p.seen_as))
}

#[test]
fn todays_users_become_people_and_every_other_recorded_name_a_tombstone_once() {
    let (_d, root, c) = today_shaped();
    migrate(&c, &root.dir).unwrap();
    assert_eq!(state(&c, "alex"), Some(("active".into(), None)));
    assert!(is_admin(&c, "alex").unwrap(), "a person's own owner token: admin");
    assert_eq!(state(&c, "bob"), Some(("active".into(), None)));
    assert!(!is_admin(&c, "bob").unwrap());
    assert_eq!(state(&c, "pat"), Some(("active".into(), None)), "a passkey's person");
    assert_eq!(state(&c, "carol"), Some(("tombstone".into(), Some("person".into()))), "named as a user in the token log");
    assert_eq!(state(&c, "old-agent"), Some(("tombstone".into(), Some("actor".into()))));
    assert_eq!(state(&c, "ghost"), Some(("tombstone".into(), Some("actor".into()))), "an identity's actor");
    assert_eq!(state(&c, "dev1"), None, "a live token's agent is an agent, not a tombstone");
    assert_eq!(state(&c, "shell:root"), None, "not a name");
    let log = std::fs::read_to_string(root.audit_path()).unwrap();
    let line: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    assert_eq!(line["event"], "people_migrated", "{line}");
    assert_eq!(line["admins"], json!(["alex"]), "{line}");
    assert!(line["tombstones"].as_array().unwrap().iter().any(|t| t == "carol"), "{line}");
    crate::audit::verify_lines(&log, None).expect("the chain still verifies");
    // Once: a second run changes nothing and writes no line.
    let before = list_json(&c).unwrap();
    migrate(&c, &root.dir).unwrap();
    assert_eq!(list_json(&c).unwrap(), before);
    assert_eq!(std::fs::read_to_string(root.audit_path()).unwrap(), log);
}

#[test]
fn a_tombstone_is_never_given_to_a_new_person_and_a_persons_name_never_to_an_agent() {
    let (_d, root, c) = today_shaped();
    migrate(&c, &root.dir).unwrap();
    let new_token = |user: &str, agent: Option<&str>| root.add_token(user, Role::Agent, &NewToken { agent: agent.map(str::to_string), ..Default::default() });
    let e = new_token("carol", None).unwrap_err().to_string();
    assert!(e.contains("records already hold"), "{e}");
    assert!(new_token("old-agent", None).is_err(), "nor an old agent's name, as a person");
    assert!(new_token("Alex", None).unwrap_err().to_string().contains("only in case"));
    assert!(new_token("dev1", None).unwrap_err().to_string().contains("agent's name"), "a live agent's name isn't a person's");
    let e = new_token("alex", Some("carol")).unwrap_err().to_string();
    assert!(e.contains("former person"), "a former person's name isn't an agent's: {e}");
    assert!(new_token("alex", Some("bob")).unwrap_err().to_string().contains("is a person"));
    assert!(new_token("alex", Some("old-agent")).is_ok(), "an old agent's name may be an agent's again");
    // A new person, by a token for them.
    new_token("dana", None).unwrap();
    assert_eq!(state(&c, "dana"), Some(("active".into(), None)));
}

#[test]
fn the_repos_records_names_become_tombstones_at_the_first_start() {
    let f = crate::testfx::fx();
    let root = &f.forge.root;
    let p = crate::config::Principal { user: "yan".into(), role: Role::Agent, agent: Some("zed".into()), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
    crate::audit::append(&f.bare, &p, "merge", json!({ "ref": "refs/heads/agent/x" })).unwrap();
    let made = scan_history(root).unwrap();
    let c = crate::store::open(&root.dir).unwrap();
    assert_eq!(state(&c, "yan"), Some(("tombstone".into(), Some("person".into()))), "{made:?}");
    assert_eq!(state(&c, "zed"), Some(("tombstone".into(), Some("actor".into()))));
    assert!(scan_history(root).unwrap().is_empty(), "once");
    let log = std::fs::read_to_string(root.audit_path()).unwrap();
    assert!(log.contains("people_history_scanned"), "{log}");
}

#[test]
fn only_an_unexpired_unrestricted_owner_token_with_admin_on_star_makes_a_forge_admin() {
    // mf-spl.7.3 review (2): a repo-scoped or expired owner token, or an owner whose * grant
    // was lowered, was made the forge's admin.
    let (_d, root, c) = today_shaped();
    let soon = chrono::Utc::now() + chrono::Duration::seconds(2);
    root.add_token("sam", Role::Owner, &NewToken { repos: Some(vec!["r1".into()]), ..Default::default() }).unwrap();
    root.add_token("eve", Role::Owner, &NewToken { expires: Some(soon), ..Default::default() }).unwrap();
    root.add_token("lou", Role::Owner, &NewToken::default()).unwrap();
    c.execute_batch("DELETE FROM people; DELETE FROM person_logins; DELETE FROM forge_roles; DELETE FROM meta WHERE key = 'people_migrated';").unwrap();
    // lou's * grant lowered by an admin since; eve's token expired.
    c.execute("UPDATE grants SET role = 'maintain' WHERE principal IN ('lou', 'person:lou') AND repo = '*'", []).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(3));
    migrate(&c, &root.dir).unwrap();
    assert!(is_admin(&c, "alex").unwrap());
    for p in ["sam", "eve", "lou"] {
        assert_eq!(state(&c, p).map(|s| s.0).as_deref(), Some("active"), "{p} is a person");
        assert!(!is_admin(&c, p).unwrap(), "{p} is no forge admin");
    }
    // Locally too: a repo-scoped owner token makes no admin.
    root.add_token("bea", Role::Owner, &NewToken { repos: Some(vec!["r1".into()]), ..Default::default() }).unwrap();
    assert!(!is_admin(&c, "bea").unwrap());
    root.add_token("ann", Role::Owner, &NewToken::default()).unwrap();
    assert!(is_admin(&c, "ann").unwrap(), "an unrestricted one does");
}

#[test]
fn a_name_both_a_persons_and_an_agents_keeps_the_person_and_the_agent_each_their_rights() {
    // mf-spl.7.3 review (3): bob's own token, and an agent alex named bob (possible before):
    // the migration dropped bob the person, and his own token was then Revoked.
    let (_d, root, c) = today_shaped();
    root.add_token("bob", Role::Owner, &NewToken { repos: Some(vec!["r1".into()]), ..Default::default() }).unwrap();
    // Today's build had no people check: alex's agent named bob.
    c.execute_batch("DELETE FROM people; DELETE FROM person_logins; DELETE FROM forge_roles; DELETE FROM meta WHERE key IN ('people_migrated', 'grants_typed');").unwrap();
    c.execute("UPDATE tokens SET agent = 'bob' WHERE agent = 'dev1'", []).unwrap();
    c.execute_batch("DELETE FROM grants WHERE principal LIKE 'person:%'; DELETE FROM grants WHERE principal = 'dev1';").unwrap();
    crate::grants::put(&c, &crate::grants::Grant { principal: "bob".into(), repo: "r2".into(), role: crate::grants::GrantRole::Write, push: None, expires: None, created_by: "t".into(), created: String::new() }).unwrap();
    migrate(&c, &root.dir).unwrap();
    crate::grants::type_principals(&c, &root.dir).unwrap();
    assert_eq!(state(&c, "bob").map(|s| s.0).as_deref(), Some("active"), "bob is a person");
    let log = std::fs::read_to_string(root.audit_path()).unwrap();
    let line = log.lines().find(|l| l.contains("\"people_migrated\"")).unwrap();
    assert!(line.contains("\"also_agents\":[\"bob\"]"), "the collision is said: {line}");
    // bob's own token: his old rights, now under person:bob.
    let mk = |agent: Option<&str>| crate::config::Principal { user: if agent.is_some() { "alex".into() } else { "bob".into() }, role: if agent.is_some() { Role::Agent } else { Role::Owner }, agent: agent.map(str::to_string), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
    let mut p = mk(None);
    crate::grants::resolve(&root, &mut p, "r1").expect("bob's own token still reaches r1");
    assert_eq!(p.role, Role::Owner);
    let mut a = mk(Some("bob"));
    crate::grants::resolve(&root, &mut a, "r2").expect("agent bob keeps its own grant");
    assert!(!a.read_only);
}

