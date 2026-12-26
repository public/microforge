use super::*;
use crate::config::{hash_token, Lookup, NewToken, Role};
use crate::webauthn::b64u;
use p256::ecdsa::signature::Signer;
use p256::elliptic_curve::Generate;
use sha2::Digest;

const ORIGIN: &str = "http://localhost:1234";

struct T {
    f: crate::testfx::Fx,
    got: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    key: p256::ecdsa::SigningKey,
}

/// A forge with passkey pages, a gateway, alex's wicket identity and a passkey of alex's (and one
/// of bob's), whose private keys the test holds.
fn setup_fx() -> T {
    let f = crate::testfx::fx();
    let (url, got) = crate::testfx::fake_gateway();
    std::fs::write(&f.forge.root.config, format!("[web]\norigin = \"{ORIGIN}\"\nrp_id = \"localhost\"\n[wake]\ngateway = \"{url}\"\nowners = [\"alex\"]\n")).unwrap();
    let c = crate::store::open(&f.forge.root.dir).unwrap();
    crate::store::identity_set(&c, "alex", crate::wake::WICKET, "spiffe://t/z/a/alex").unwrap();
    let key = p256::ecdsa::SigningKey::generate();
    for (id, user, k) in [("alex-key", "alex", &key), ("bob-key", "bob", &p256::ecdsa::SigningKey::generate())] {
        let p = k.verifying_key().to_sec1_point(false);
        c.execute(
            "INSERT INTO passkeys (id, user, x, y, sign_count, name, created) VALUES (?1, ?2, ?3, ?4, 0, 'test', '2026-12-22T00:00:00Z')",
            rusqlite::params![b64u(id.as_bytes()), user, p.x().unwrap().to_vec(), p.y().unwrap().to_vec()],
        )
        .unwrap();
    }
    T { f, got, key }
}

fn token(t: &T, agent: &str, expires_in: chrono::Duration) -> (String, String) {
    let exp = chrono::Utc::now() + expires_in;
    let secret = t.f.forge.root.add_token("alex", Role::Agent, &NewToken { agent: Some(agent.into()), expires: Some(exp), ..Default::default() }).unwrap();
    let sha = hash_token(&secret);
    (secret, sha)
}

fn entry(t: &T, sha: &str) -> crate::config::TokenEntry {
    t.f.forge.root.users().unwrap().tokens.into_iter().find(|e| e.sha256 == sha).unwrap()
}

fn asks(t: &T) -> Vec<(String, String, String)> {
    let c = crate::store::open(&t.f.forge.root.dir).unwrap();
    let mut st = c.prepare("SELECT id, user, action FROM approvals WHERE state = 'waiting' ORDER BY created").unwrap();
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect()
}

/// A passkey's answer to approval `id`, as a browser's get() gives it.
fn sign(t: &T, id: &str, cred: &str, key: &p256::ecdsa::SigningKey, count: u32) -> serde_json::Value {
    let c = crate::store::open(&t.f.forge.root.dir).unwrap();
    let action: String = c.query_row("SELECT action FROM approvals WHERE id = ?1", [id], |r| r.get(0)).unwrap();
    let asked = crate::passkeys::approve_challenge(&t.f.forge.root, id, &json!({ "action": action })).unwrap();
    let cdj = json!({ "type": "webauthn.get", "challenge": asked["challenge"], "origin": ORIGIN, "crossOrigin": false }).to_string().into_bytes();
    let mut ad = sha2::Sha256::digest(b"localhost").to_vec();
    ad.push(0x05);
    ad.extend_from_slice(&count.to_be_bytes());
    let mut msg = ad.clone();
    msg.extend_from_slice(&sha2::Sha256::digest(&cdj));
    let sig: p256::ecdsa::Signature = key.sign(&msg);
    json!({ "challenge_id": asked["challenge_id"], "id": b64u(cred.as_bytes()), "clientDataJSON": b64u(&cdj), "authenticatorData": b64u(&ad), "signature": b64u(sig.to_der().as_bytes()) })
}

#[test]
fn a_token_in_use_near_expiry_asks_its_person_and_their_passkey_moves_the_same_tokens_date() {
    let t = setup_fx();
    let root = &t.f.forge.root;
    let (secret, sha) = token(&t, "dev", chrono::Duration::days(5));
    let old = entry(&t, &sha).expires.unwrap();
    touch(root, &sha, chrono::Utc::now().timestamp());
    let said = run_once(root, chrono::Utc::now()).unwrap();
    assert_eq!(said.len(), 1, "{said:?}");
    let a = asks(&t);
    assert_eq!(a.len(), 1, "one approval asked: {a:?}");
    assert_eq!(a[0].1, "alex", "of the token's person");
    assert!(a[0].2.contains(&sha[..12]) && a[0].2.contains(&old) && a[0].2.contains("90 more days"), "{}", a[0].2);
    let sent = crate::testfx::messages(&t.got, 1);
    assert_eq!(sent[0]["to"], "spiffe://t/z/a/alex", "{sent:?}");
    assert_eq!(sent[0]["body"]["kind"], "token_renewal", "{sent:?}");
    assert!(sent[0]["body"]["approve"].as_str().unwrap().ends_with(&format!("/ui/approve/{}", a[0].0)), "{sent:?}");
    // The ask waits as long as the token lives, not an hour.
    let until: i64 = crate::store::open(&root.dir).unwrap().query_row("SELECT expires FROM approvals WHERE id = ?1", [&a[0].0], |r| r.get(0)).unwrap();
    assert_eq!(until, parse(&old).unwrap().timestamp());
    // Asked once: another pass asks nothing more.
    assert!(run_once(root, chrono::Utc::now()).unwrap().is_empty());
    assert_eq!(asks(&t).len(), 1);

    // Alex approves with the passkey: the same token (same hash, same secret) lives 90 more days.
    crate::passkeys::approve_finish(root, &a[0].0, &sign(&t, &a[0].0, "alex-key", &t.key, 1)).unwrap();
    let e = entry(&t, &sha);
    let want = rfc(parse(&old).unwrap() + chrono::Duration::days(90));
    assert_eq!(e.expires.as_deref(), Some(want.as_str()), "the date moved");
    match root.users().unwrap().find(&secret, chrono::Utc::now() + chrono::Duration::days(30)) {
        Lookup::Valid(p) => assert_eq!(p.expires.as_deref(), Some(want.as_str())),
        other => panic!("the same secret still works after the old date: {other:?}"),
    }
    assert_eq!(root.users().unwrap().tokens.len(), 1, "no token was added or replaced");
    let log = std::fs::read_to_string(root.audit_path()).unwrap();
    assert!(log.contains("\"token_renew\"") && log.contains(&want), "{log}");
    // A renewed token isn't asked about again until it nears its new date.
    assert!(run_once(root, chrono::Utc::now()).unwrap().is_empty());
}

#[test]
fn an_unused_or_long_unused_token_raises_no_ask() {
    let t = setup_fx();
    let root = &t.f.forge.root;
    let (_, never) = token(&t, "never", chrono::Duration::days(5));
    let (_, stale) = token(&t, "stale", chrono::Duration::days(5));
    let (_, far) = token(&t, "far", chrono::Duration::days(20));
    let now = chrono::Utc::now();
    touch(root, &stale, now.timestamp() - 31 * 86_400);
    touch(root, &far, now.timestamp());
    assert!(run_once(root, now).unwrap().is_empty());
    assert!(asks(&t).is_empty(), "no approval asked");
    let _ = never;
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(t.got.lock().unwrap().is_empty(), "nobody told");
}

#[test]
fn no_answer_brings_one_reminder_and_then_the_token_expires_as_before() {
    let t = setup_fx();
    let root = &t.f.forge.root;
    let (secret, sha) = token(&t, "dev", chrono::Duration::days(6));
    let old = entry(&t, &sha).expires.unwrap();
    let now = chrono::Utc::now();
    touch(root, &sha, now.timestamp());
    run_once(root, now).unwrap();
    assert!(run_once(root, now + chrono::Duration::days(1)).unwrap().is_empty(), "no reminder yet");
    assert_eq!(run_once(root, now + chrono::Duration::days(3)).unwrap().len(), 1, "the reminder");
    assert!(run_once(root, now + chrono::Duration::days(4)).unwrap().is_empty(), "only one");
    let sent = crate::testfx::messages(&t.got, 2);
    assert_eq!(sent.iter().map(|m| m["body"]["kind"].as_str().unwrap()).collect::<Vec<_>>(), ["token_renewal", "token_renewal_reminder"]);
    assert_eq!(entry(&t, &sha).expires.as_deref(), Some(old.as_str()), "unchanged");
    assert!(matches!(root.users().unwrap().find(&secret, now + chrono::Duration::days(7)), Lookup::Expired(_)), "expires as before");
}

#[test]
fn a_token_cannot_renew_itself_or_another_and_only_its_persons_passkey_approves() {
    let t = setup_fx();
    let root = &t.f.forge.root;
    let (secret, sha) = token(&t, "dev", chrono::Duration::days(5));
    let (_, other) = token(&t, "other", chrono::Duration::days(5));
    let old = entry(&t, &sha).expires.unwrap();
    let old_other = entry(&t, &other).expires.unwrap();
    let p = match root.users().unwrap().find(&secret, chrono::Utc::now()) {
        Lookup::Valid(p) => p,
        other => panic!("{other:?}"),
    };
    // The token asks its person for the very text mf would ask (for itself and the other), and
    // the person approves it: not mf's ask, so nothing moves.
    for (s, o) in [(&sha, &old), (&other, &old_other)] {
        let e = entry(&t, s);
        let text = action(&e, o, &rfc(parse(o).unwrap() + chrono::Duration::days(90)));
        let ask = crate::passkeys::ask_api(root, &p, &json!({ "action": text })).unwrap();
        let id = ask["id"].as_str().unwrap().to_string();
        crate::passkeys::approve_finish(root, &id, &sign(&t, &id, "alex-key", &t.key, if s == &sha { 1 } else { 2 })).unwrap();
        assert!(!renew(root, &id).unwrap(), "a token's own ask renews nothing");
    }
    touch(root, &sha, chrono::Utc::now().timestamp());
    touch(root, &other, chrono::Utc::now().timestamp());
    // mf's pass sees the token's approved look-alikes and asks afresh: they are not its asks.
    assert_eq!(run_once(root, chrono::Utc::now()).unwrap().len(), 2);
    assert_eq!(entry(&t, &sha).expires.as_deref(), Some(old.as_str()));
    assert_eq!(entry(&t, &other).expires.as_deref(), Some(old_other.as_str()));
    // mf's own ask: a token can't answer it (the finish needs a passkey of the token's person),
    // nor can another person's passkey.
    let ours: String = crate::store::open(&root.dir).unwrap().query_row("SELECT approval FROM token_renewals WHERE sha256 = ?1", [&sha], |r| r.get(0)).unwrap();
    let bob = sign(&t, &ours, "bob-key", &p256::ecdsa::SigningKey::generate(), 9);
    assert!(crate::passkeys::approve_finish(root, &ours, &bob).is_err(), "bob's passkey isn't alex's");
    let mut forged = sign(&t, &ours, "alex-key", &p256::ecdsa::SigningKey::generate(), 9);
    forged["id"] = json!(b64u(b"alex-key"));
    assert!(crate::passkeys::approve_finish(root, &ours, &forged).is_err(), "a signature not by alex's passkey");
    assert!(!renew(root, &ours).unwrap());
    assert_eq!(entry(&t, &sha).expires.as_deref(), Some(old.as_str()), "still the old date");
    // And there is no API route that moves a token's date: over HTTP, the token's own call to
    // finish the approval without a passkey is refused.
    let url = crate::server::serve_here(crate::forge::Forge::new(root.clone()));
    let r = ureq::post(&format!("{url}/api/approvals/{ours}/finish")).set("Authorization", &format!("Bearer {secret}")).send_json(json!({}));
    assert!(r.is_err(), "no passkey answer, no approval");
    assert_eq!(entry(&t, &sha).expires.as_deref(), Some(old.as_str()));
}

#[test]
fn using_a_token_records_its_last_use_and_the_list_shows_it() {
    let t = setup_fx();
    let root = &t.f.forge.root;
    let (secret, sha) = token(&t, "dev", chrono::Duration::days(20));
    let (_, idle) = token(&t, "idle", chrono::Duration::days(20));
    let url = crate::server::serve_here(crate::forge::Forge::new(root.clone()));
    ureq::get(&format!("{url}/api/whoami")).set("Authorization", &format!("Bearer {secret}")).call().unwrap();
    let used = last_used(&crate::store::open(&root.dir).unwrap()).unwrap();
    assert!(used.get(&sha).is_some_and(|u| chrono::Utc::now().timestamp() - u < 60), "{used:?}");
    assert!(!used.contains_key(&idle));
    let owner = root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
    let list: serde_json::Value = ureq::get(&format!("{url}/api/tokens")).set("Authorization", &format!("Bearer {owner}")).call().unwrap().into_json().unwrap();
    let row = |id: &str| list.as_array().unwrap().iter().find(|r| r["id"] == id[..12]).unwrap().clone();
    assert!(row(&sha)["last_used"].as_str().is_some_and(|s| s.starts_with("20")), "{list}");
    assert!(row(&idle)["last_used"].is_null(), "{list}");
    let text = crate::client::tokens::tokens_text(&list);
    assert!(text.lines().any(|l| l.starts_with(&sha[..12]) && l.contains("last used 20")), "{text}");
    assert!(text.lines().any(|l| l.starts_with(&idle[..12]) && l.ends_with("never used")), "{text}");
    // Revoking a token forgets its use.
    root.revoke_token(&sha[..12]).unwrap();
    assert!(!last_used(&crate::store::open(&root.dir).unwrap()).unwrap().contains_key(&sha));
}

#[test]
fn a_person_with_no_inbox_still_finds_the_ask_and_the_owners_are_told() {
    // Coordinator (mf-hz1.6): alex may have no linked wicket identity; the ask must not be
    // dropped silently. It waits on their needs page, and `[wake] owners` hear who has no inbox.
    let t = setup_fx();
    let root = &t.f.forge.root;
    let c = crate::store::open(&root.dir).unwrap();
    c.execute("DELETE FROM identities WHERE actor = 'alex'", []).unwrap();
    crate::store::identity_set(&c, "sam", crate::wake::WICKET, "spiffe://t/z/a/sam").unwrap();
    let conf = std::fs::read_to_string(&root.config).unwrap().replace("owners = [\"alex\"]", "owners = [\"alex\", \"sam\"]");
    std::fs::write(&root.config, conf).unwrap();
    let (_, sha) = token(&t, "dev", chrono::Duration::days(5));
    touch(root, &sha, chrono::Utc::now().timestamp());
    assert_eq!(run_once(root, chrono::Utc::now()).unwrap().len(), 1);
    let waiting = crate::passkeys::waiting_for(root, "alex").unwrap();
    assert!(waiting.len() == 1 && waiting[0]["action"].as_str().unwrap().contains(&sha[..12]), "on alex's needs page: {waiting:?}");
    let needs = t.f.forge.needs(&t.f.owner).unwrap();
    assert!(needs["approvals"].as_array().unwrap().iter().any(|a| a["action"].as_str().unwrap_or("").contains(&sha[..12])), "in /api/needs: {needs}");
    let sent = crate::testfx::messages(&t.got, 1);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!((sent[0]["to"].as_str(), sent[0]["body"]["kind"].as_str()), (Some("spiffe://t/z/a/sam"), Some("token_renewal_no_inbox")), "{sent:?}");
    assert!(sent[0]["body"]["text"].as_str().unwrap().contains("alex has an expiring token and no inbox"), "{sent:?}");
}

#[test]
fn a_pass_asks_only_for_a_row_it_claimed_and_takes_over_a_dead_passs_claim() {
    // mf-537q (1): two passes at once both asked, and the second's id replaced the first's.
    let t = setup_fx();
    let root = &t.f.forge.root;
    let (_, sha) = token(&t, "dev", chrono::Duration::days(5));
    let old = entry(&t, &sha).expires.unwrap();
    let now = chrono::Utc::now();
    touch(root, &sha, now.timestamp());
    let c = crate::store::open(&root.dir).unwrap();
    // Another pass is mid-ask: it holds the row.
    c.execute("INSERT INTO token_renewals (sha256, expires, approval, asked) VALUES (?1, ?2, 'claim:other', ?3)", params![sha, old, now.timestamp()]).unwrap();
    assert!(run_once(root, now).unwrap().is_empty(), "the row is another pass's");
    assert!(asks(&t).is_empty(), "nothing asked");
    // That pass died: ten minutes on, its claim is taken over and the ask made once.
    assert_eq!(run_once(root, now + chrono::Duration::minutes(11)).unwrap().len(), 1);
    let a = asks(&t);
    assert_eq!(a.len(), 1, "{a:?}");
    let held: String = c.query_row("SELECT approval FROM token_renewals WHERE sha256 = ?1", [&sha], |r| r.get(0)).unwrap();
    assert_eq!(held, a[0].0, "the row holds the ask made, not a claim");
    assert!(!claim(&c, &entry(&t, &sha), &old, "claim:late", None, now.timestamp()).unwrap(), "an asked row can't be claimed");
    let log = std::fs::read_to_string(root.audit_path()).unwrap();
    assert!(log.contains("\"token_renewal_ask\"") && log.contains(&a[0].0), "the ask is audited: {log}");
}

#[test]
fn an_unwritable_audit_log_moves_no_expiry_and_stops_no_other_tokens_pass() {
    // mf-537q (2), (3): the renewal's audit line was written after the commit, and one token's
    // error ended the pass for every token.
    let t = setup_fx();
    let root = &t.f.forge.root;
    let now = chrono::Utc::now();
    let (_, sha) = token(&t, "dev", chrono::Duration::days(5));
    let (_, sha2) = token(&t, "dev2", chrono::Duration::days(5));
    touch(root, &sha, now.timestamp());
    touch(root, &sha2, now.timestamp());
    let old = entry(&t, &sha).expires.unwrap();
    // The audit log can't be written (a directory where the file goes).
    let log = root.audit_path();
    let kept = std::fs::read(&log).unwrap_or_default();
    std::fs::remove_file(&log).ok();
    std::fs::create_dir(&log).unwrap();
    let said = run_once(root, now).unwrap();
    assert_eq!(said.len(), 2, "each token's error said, the pass not ended: {said:?}");
    assert!(said.iter().all(|s| s.contains("renewal:")), "{said:?}");
    assert_eq!(asks(&t).len(), 2, "both asked all the same");
    assert_eq!(crate::testfx::messages(&t.got, 2).len(), 2, "and both told");
    let id = asks(&t).into_iter().find(|a| a.2.contains(&sha[..12])).unwrap().0;
    let _ = crate::passkeys::approve_finish(root, &id, &sign(&t, &id, "alex-key", &t.key, 1));
    assert!(!renew(root, &id).unwrap_or(false));
    assert_eq!(entry(&t, &sha).expires.as_deref(), Some(old.as_str()), "no expiry moves unaudited");
    // The log back: the next pass renews it, audited.
    std::fs::remove_dir(&log).unwrap();
    std::fs::write(&log, kept).unwrap();
    assert!(run_once(root, now).unwrap().iter().any(|s| s.starts_with("renewed token")));
    assert_ne!(entry(&t, &sha).expires.as_deref(), Some(old.as_str()));
    assert!(std::fs::read_to_string(&log).unwrap().contains("\"token_renew\""));
}

#[test]
fn with_no_gateway_nobody_is_said_to_have_no_inbox() {
    // mf-537q (4): with no [wake] gateway the owners were told alex has "no inbox".
    let t = setup_fx();
    let root = &t.f.forge.root;
    std::fs::write(&root.config, format!("[web]\norigin = \"{ORIGIN}\"\nrp_id = \"localhost\"\n")).unwrap();
    let (_, sha) = token(&t, "dev", chrono::Duration::days(5));
    touch(root, &sha, chrono::Utc::now().timestamp());
    assert_eq!(run_once(root, chrono::Utc::now()).unwrap().len(), 1, "asked");
    let log = std::fs::read_to_string(root.audit_path()).unwrap();
    assert!(log.contains("\"token_renewal_ask\"") && !log.contains("no_inbox"), "{log}");
    assert_eq!(crate::wake::tell_person(root, "alex", "x", json!({})), crate::wake::Told::NoGateway);
}

