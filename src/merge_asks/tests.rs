//! mf-elq1, with a simulated authenticator: a P-256 key that answers as a browser's get() does.

use super::*;
use crate::base::{Error, MAIN};
use crate::merge_queue::{add_when_green, hold_file, step, sweep_asks, sweep_when_green_all, when_green_ci};
use crate::testfx::{Fx, fx};
use crate::webauthn::{b64u, decision_challenge};
use serde_json::{Value, json};
use p256::elliptic_curve::Generate;
use sha2::Digest;

const ORIGIN: &str = "http://localhost:1234";
const WF: &str = ".mf/workflows/build.yml";
const BRANCH: &str = "agent/x";
const FULL: &str = "refs/heads/agent/x";

struct T {
    f: Fx,
    key: p256::ecdsa::SigningKey,
}

fn body(run: &str) -> String {
    format!("name: build\nrun: {run}\n# a\n# b\n# c\n# d\n# e\n# f\n# g\n# h\ntail: main\n")
}

/// A forge with passkey pages and alex's passkey, and `agent/x`, green, changing a protected file.
fn setup() -> (T, String) {
    let f = fx();
    std::fs::write(&f.forge.root.config, format!("[web]\norigin = \"{ORIGIN}\"\nrp_id = \"localhost\"\n")).unwrap();
    let key = p256::ecdsa::SigningKey::generate();
    let p = key.verifying_key().to_sec1_point(false);
    crate::store::open(&f.forge.root.dir)
        .unwrap()
        .execute(
            "INSERT INTO passkeys (id, user, x, y, sign_count, name, created) VALUES (?1, 'alex', ?2, ?3, 0, 'test', '2026-12-22T00:00:00Z')",
            rusqlite::params![b64u(b"alex-key"), p.x().unwrap().to_vec(), p.y().unwrap().to_vec()],
        )
        .unwrap();
    f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\".mf/workflows/**\"]\n");
    f.commit_file("main", None, WF, &body("main"));
    let head = f.commit_file(BRANCH, Some("main"), WF, &body("signed"));
    let t = T { f, key };
    t.green(&head);
    (t, head)
}

impl T {
    fn green(&self, sha: &str) {
        self.f.note_on(sha, FULL, "pass", 1, "2999-01-01T00:00:00Z");
    }
    /// Asks for the branch's merge, as `mf merge --queue --when-green` does.
    fn ask(&self) {
        add_when_green(&self.f.forge, &self.f.owner, "r", &[BRANCH.to_string()]).unwrap();
    }
    fn sql(&self) -> rusqlite::Connection {
        db(&self.f.forge.root).unwrap()
    }
    /// The one request on the person's dashboard.
    fn need(&self) -> Option<String> {
        let v = crate::passkeys::waiting_for(&self.f.forge.root, "alex").unwrap();
        assert!(v.len() <= 1, "one item for a branch: {v:?}");
        v.first().map(|a| a["id"].as_str().unwrap().to_string())
    }
    fn row(&self, id: &str) -> Ask {
        load(&self.sql(), id).unwrap().unwrap()
    }
    fn view(&self, id: &str) -> Value {
        crate::passkeys::approve_options(&self.f.forge.root, id).unwrap()
    }
    fn state(&self, id: &str) -> String {
        self.view(id)["state"].as_str().unwrap().to_string()
    }
    fn challenge(&self, id: &str) -> Result<Value, Error> {
        crate::passkeys::approve_challenge(&self.f.forge.root, id, &json!({ "action": self.row(id).action }))
    }
    /// The authenticator's answer to a challenge.
    fn answer(&self, asked: &Value) -> Value {
        use p256::ecdsa::signature::Signer;
        let cdj = json!({ "type": "webauthn.get", "challenge": asked["challenge"], "origin": ORIGIN, "crossOrigin": false }).to_string().into_bytes();
        let mut ad = sha2::Sha256::digest(b"localhost").to_vec();
        ad.push(0x05);
        ad.extend_from_slice(&1u32.to_be_bytes());
        let mut msg = ad.clone();
        msg.extend_from_slice(&sha2::Sha256::digest(&cdj));
        let sig: p256::ecdsa::Signature = self.key.sign(&msg);
        json!({ "challenge_id": asked["challenge_id"], "id": b64u(b"alex-key"), "clientDataJSON": b64u(&cdj), "authenticatorData": b64u(&ad), "signature": b64u(sig.to_der().as_bytes()) })
    }
    fn finish(&self, id: &str, answer: &Value) -> Result<Value, Error> {
        crate::passkeys::approve_finish(&self.f.forge.root, id, answer)
    }
    fn sign(&self, id: &str) -> Result<Value, Error> {
        let asked = self.challenge(id)?;
        self.finish(id, &self.answer(&asked))
    }
    fn tick(&self) {
        sweep_when_green_all(&self.f.forge).unwrap();
        self.sweep_asks();
    }
    /// The sweep of the requests as it runs with the queue's lock free. Not the real lock, which
    /// every test of this process shares.
    fn sweep_asks(&self) {
        sweep(&self.f.forge.root, || Some(())).unwrap();
    }
    fn main_holds(&self, path: &str, what: &str) -> bool {
        self.f.git(&["--git-dir", self.f.bare.to_str().unwrap(), "show", &format!("{MAIN}:{path}")]).contains(what)
    }
}

fn refusal(r: Result<Value, Error>) -> String {
    match r {
        Err(Error::Refused(v)) => v["error"].as_str().unwrap().to_string(),
        other => panic!("not refused: {other:?}"),
    }
}

#[test]
fn an_exact_protected_folder_move_of_600_kb_and_a_small_edit_can_be_signed() {
    let (t, _) = setup();
    let chunk = (0..834).map(|i| format!("# unchanged content {i:05}: a complete line for the old file\n")).collect::<String>();
    let pairs: Vec<_> = (0..12).map(|i| (format!(".mf/workflows/old/file-{i:02}.yml"), format!(".mf/workflows/new/file-{i:02}.yml"))).collect();
    assert!((590_000..=620_000).contains(&(chunk.len() * pairs.len())));
    t.f.git(&["checkout", "-q", "main"]);
    let w = t.f.d.path().join("w");
    std::fs::create_dir_all(w.join(".mf/workflows/old")).unwrap();
    for (old, _) in &pairs {
        std::fs::write(w.join(old), &chunk).unwrap();
    }
    t.f.git(&["add", "-A"]);
    t.f.git(&["commit", "-q", "-m", "populate the folder"]);
    let main = t.f.publish("main");
    t.f.git(&["checkout", "-q", "-B", BRANCH, "main"]);
    t.f.git(&["mv", ".mf/workflows/old", ".mf/workflows/new"]);
    let head = t.f.commit_file(BRANCH, None, WF, &body("changed"));
    let paths = crate::policy::human_only_changes(&t.f.bare, Some(&main), &head).unwrap();
    let old_bytes = crate::git::diff_of_paths_bytes(&t.f.bare, &main, &head, &paths, &[]).unwrap().len();
    assert!(old_bytes > 1_200_000, "full delete/add patches: {old_bytes}");
    t.green(&head);
    t.ask();
    let id = t.need().expect("the full protected change fits and can be asked");
    let v = t.view(&id);
    let r = &v["review"];
    let oid = crate::git::blob_id(&t.f.bare, &main, &pairs[0].0).unwrap().unwrap();
    let summary: String = pairs.iter().map(|(old, new)| format!("From: {old:?}\nTo:   {new:?}\nBlob: {oid}  Mode: 100644\n\n")).collect();
    assert!(v["action"].as_str().unwrap().contains("and 5 more"), "the page still shows all 24 endpoints");
    assert_eq!(r["moves"], summary);
    let patch = r["diff"].as_str().unwrap();
    assert!(patch.contains("-run: main") && patch.contains("+run: changed") && !patch.contains("unchanged content"), "{patch}");
    assert_eq!(r["paths"], json!([WF]));
    assert!(summary.len() + patch.len() < 3000);
    assert_eq!((r["diff_ok"].as_bool(), r["diff_cut"].as_bool()), (Some(true), Some(false)), "{r}");
    t.sign(&id).unwrap();
    assert_eq!(t.row(&id).state, "approved");
    assert!(crate::merge_queue::passkey_needed(&t.f.forge, &t.f.bare, "r", FULL, &head, "alex").unwrap().is_none());
}

#[test]
fn an_exact_move_open_before_its_digest_changed_needs_one_new_ask_and_signature() {
    let (t, _) = setup();
    t.f.git(&["checkout", "-q", "-B", BRANCH, "main"]);
    t.f.git(&["mv", WF, ".mf/workflows/renamed.yml"]);
    t.f.git(&["commit", "-q", "-m", "exact move"]);
    let head = t.f.publish(BRANCH);
    t.green(&head);
    let main = crate::git::resolve(&t.f.bare, MAIN).unwrap().unwrap();
    let mut paths = crate::policy::human_only_changes(&t.f.bare, Some(&main), &head).unwrap();
    paths.sort();
    // The exact pre-deploy digest: individual tree entries, without the named move pair.
    let mut legacy = sha2::Sha256::new();
    for path in &paths {
        let entry = |rev| crate::git::tree_entry(&t.f.bare, rev, path).unwrap().unwrap_or_else(|| "none".into());
        legacy.update(format!("{path}\0{}\0{}\n", entry(&main), entry(&head)));
    }
    let old_digest = hex::encode(legacy.finalize());
    let old_action = crate::policy::merge_action("r", FULL, &head, &paths, &old_digest);
    let recorded = crate::passkeys::approval_for(&t.f.forge.root, "alex", "mf-queue", &old_action).unwrap().unwrap_err();
    let old = recorded["id"].as_str().unwrap();
    let c = t.sql();
    crate::store::set_passkey_asked(&c, "r", FULL, "alex", &old_digest, old, &old_action).unwrap();
    // A real synthetic authenticator answer, to a challenge already open before upgrade.
    let nonce = [7u8; 32];
    c.execute(
        "INSERT INTO approval_challenges (id, approval, action, nonce, expires) VALUES ('before-deploy', ?1, ?2, ?3, ?4)",
        rusqlite::params![old, old_action, nonce.as_slice(), now() + 3600],
    ).unwrap();
    let answer = t.answer(&json!({ "challenge_id": "before-deploy", "challenge": b64u(&decision_challenge(&nonce, &old_action)) }));
    assert_eq!(t.state(old), "stale");
    assert!(refusal(t.challenge(old)).contains("Ask again"));
    assert!(refusal(t.finish(old, &answer)).contains("Ask again"));
    assert_eq!(t.row(old).state, "waiting");
    // Even a legacy row that had already been signed cannot authorize the current change.
    c.execute("UPDATE approvals SET state = 'approved' WHERE id = ?1", [old]).unwrap();
    assert!(crate::merge_queue::passkey_needed(&t.f.forge, &t.f.bare, "r", FULL, &head, "alex").unwrap().is_some());
    c.execute("UPDATE approvals SET state = 'waiting' WHERE id = ?1", [old]).unwrap();
    t.ask();
    let fresh = t.need().expect("the current digest is asked again");
    assert_ne!(old, fresh);
    assert_ne!(crate::policy::parse_merge_action(&t.row(&fresh).action).unwrap().3, old_digest);
    assert_eq!(t.view(old)["current"], format!("/ui/approve/{fresh}"));
    t.ask();
    assert_eq!(t.need(), Some(fresh.clone()), "retries find the same ask");
    assert!(refusal(t.finish(&fresh, &answer)).contains("lapsed"));
    t.sign(&fresh).unwrap();
    assert_eq!(t.row(&fresh).state, "approved");
    assert_eq!(t.row(old).state, "waiting");
}

#[test]
fn reclassifying_a_move_at_the_same_head_refuses_the_open_challenge() {
    let (t, _) = setup();
    let to = "archive/build.yml";
    t.f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\".mf/workflows/**\", \"archive/**\"]\n");
    t.f.git(&["checkout", "-q", "-B", BRANCH, "main"]);
    std::fs::create_dir_all(t.f.d.path().join("w/archive")).unwrap();
    t.f.git(&["mv", WF, to]);
    t.f.git(&["commit", "-q", "-m", "archive the workflow"]);
    let head = t.f.publish(BRANCH);
    t.green(&head);
    t.ask();
    let id = t.need().unwrap();
    let original = t.view(&id);
    let review = &original["review"];
    assert_eq!(review["diff"], "");
    assert!(review["moves"].as_str().unwrap().contains(to));
    let challenge = t.challenge(&id).unwrap();
    t.f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\".mf/workflows/**\"]\n");
    assert_eq!(t.state(&id), "stale");
    assert!(refusal(t.finish(&id, &t.answer(&challenge))).contains("Ask again"));
    assert_eq!(t.row(&id).state, "waiting");
    t.ask();
    let next = t.need().unwrap();
    assert_ne!(id, next);
    let refreshed = t.view(&next);
    let after = &refreshed["review"];
    assert_eq!(review["sha"], head);
    assert_eq!(after["sha"], head);
    assert_ne!(after["digest"], review["digest"]);
    let patch = after["diff"].as_str().unwrap();
    assert!(patch.contains("-run: main") && patch.contains("+run: main"), "{patch}");
    t.sign(&next).unwrap();
    assert_eq!(t.row(&next).state, "approved");
}

#[test]
fn a_protected_diff_too_long_to_show_waits_to_be_split() {
    let (t, _) = setup();
    let mut big = String::from("name: build\nrun: |\n");
    for i in 0..9000 {
        big.push_str(&format!("  echo protected line {i:05} abcdefghijklmnopqrstuvwxyz\n"));
    }
    let head = t.f.commit_file(BRANCH, None, WF, &big);
    t.green(&head);
    let asked = add_when_green(&t.f.forge, &t.f.owner, "r", &[BRANCH.to_string()]).unwrap_err();
    assert!(format!("{asked:?}").contains("split"), "{asked:?}");
    assert!(t.need().is_none(), "it isn't asked for");
    // One asked before mf stopped asking for these: still shown, and never signed.
    let main = crate::git::resolve(&t.f.bare, MAIN).unwrap().unwrap();
    let paths = vec![WF.to_string()];
    let digest = crate::policy::protected_digest(&t.f.bare, Some(&main), &head, &paths).unwrap();
    let old = crate::policy::merge_action("r", FULL, &head, &paths, &digest);
    let id = crate::passkeys::approval_for(&t.f.forge.root, "alex", "mf", &old).unwrap().unwrap_err()["id"].as_str().unwrap().to_string();
    let v = t.view(&id);
    assert_eq!(v["state"].as_str(), Some("open"), "{v}");
    let r = &v["review"];
    assert_eq!((r["diff_ok"].as_bool(), r["diff_cut"].as_bool()), (Some(false), Some(true)), "{r}");
    assert!(r["diff_hidden_bytes"].as_u64().unwrap() > 0, "{r}");
    assert!(r["diff"].as_str().unwrap().len() <= 400_000, "{r}");
    assert!(r["problem"].as_str().unwrap().contains("split to be approved"), "{r}");
    for refused in [refusal(t.challenge(&id)), refusal(t.finish(&id, &json!({})))] {
        assert!(refused.contains("bytes are not shown") && refused.contains("split"), "{refused}");
    }
    t.sql().execute("UPDATE approvals SET state = 'approved' WHERE id = ?1", [&id]).unwrap();
    let action = t.row(&id).action.clone();
    let main_before = git_resolve(&t.f.bare, "main");
    let refused = refusal(t.f.forge.merge(&t.f.owner, "r", BRANCH));
    assert!(refused.contains("split"), "{refused}");
    assert_eq!(git_resolve(&t.f.bare, "main"), main_before, "main did not move");
    assert!(crate::merge_queue::passkey_needed(&t.f.forge, &t.f.bare, "r", FULL, &head, "alex").unwrap().is_some(), "the queue still holds it");
    let refused = crate::passkeys::approval_state(&t.f.forge.root, "alex", &action, &id).unwrap_err().to_string();
    assert!(refused.contains("split"), "{refused}");
    let refused = match crate::passkeys::approval_for(&t.f.forge.root, "alex", "mf", &action) {
        Err(Error::Refused(v)) => v["error"].as_str().unwrap().to_string(),
        other => panic!("not refused: {other:?}"),
    };
    assert!(refused.contains("split"), "{refused}");
    assert!(t.need().is_none(), "nobody is left to approve what can't be signed");
}

#[test]
fn a_protected_diff_git_cannot_print_is_refused_and_not_shown() {
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    crate::git::fail_diff_with_for_test(Some("simulated diff failure"));
    let v = t.view(&id);
    assert_eq!(v["state"].as_str(), Some("open"), "{v}");
    assert_eq!(v["review"]["diff_ok"].as_bool(), Some(false), "{v}");
    assert!(v["review"]["diff"].is_null(), "no error text stands in the diff box: {v}");
    let problem = v["review"]["problem"].as_str().unwrap();
    assert!(problem.contains("mf can't show the protected change"), "{problem}");
    crate::git::fail_diff_with_for_test(Some("simulated diff failure"));
    let refused = refusal(t.challenge(&id));
    assert!(refused.contains("mf can't show the protected change"), "{refused}");
    crate::git::fail_diff_with_for_test(Some("simulated diff failure"));
    let refused = refusal(t.finish(&id, &json!({})));
    assert!(refused.contains("mf can't show the protected change"), "{refused}");
    t.sql().execute("UPDATE approvals SET state = 'approved' WHERE id = ?1", [&id]).unwrap();
    let main_before = git_resolve(&t.f.bare, "main");
    crate::git::fail_diff_with_for_test(Some("simulated diff failure"));
    let refused = refusal(t.f.forge.merge(&t.f.owner, "r", BRANCH));
    assert!(refused.contains("mf can't show the protected change"), "{refused}");
    assert_eq!(git_resolve(&t.f.bare, "main"), main_before, "main did not move");
    crate::git::fail_diff_with_for_test(None);
}

#[test]
fn signing_archiving_restoring_and_queueing_asks_for_a_new_approval() {
    let _serial = crate::archive::test_serial();
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    t.sign(&id).unwrap();
    assert_eq!(t.row(&id).state, "approved");
    crate::archive::archive_manual(&t.f.forge, &t.f.owner, "r", BRANCH, "old work").unwrap();
    let row = t.row(&id);
    assert_eq!((row.state.as_str(), row.ended.as_deref()), ("waiting", Some("withdrawn")), "{} {:?}", row.state, row.ended);
    crate::archive::restore_manual(&t.f.forge, &t.f.owner, "r", BRANCH).unwrap();
    t.ask();
    let fresh = t.need().expect("a new approval is asked after the restore");
    assert_ne!(fresh, id);
    let f = t.row(&fresh);
    assert_eq!((f.state.as_str(), f.ended.as_deref()), ("waiting", None), "{} {:?}", f.state, f.ended);
    // The old signature is history, not an approval: the merge path asks for the new one.
    let asked = t.challenge(&fresh).unwrap();
    assert!(asked["challenge"].is_string());
}

#[test]
fn a_cleanup_that_keeps_failing_keeps_the_row_and_restoring_needs_a_new_approval_and_signature() {
    let _serial = crate::archive::test_serial();
    let (t, head) = setup();
    t.ask();
    let old = t.need().expect("the signed approval is asked for");
    t.sign(&old).unwrap();
    assert_eq!(t.row(&old).state, "approved");
    crate::archive::set_failing_cleanup_step(Some("asks"));
    let r = crate::archive::archive_manual(&t.f.forge, &t.f.owner, "r", BRANCH, "old work").unwrap();
    assert!(r["cleanup_failures"].as_array().is_some_and(|a| a.iter().any(|x| x.as_str().unwrap_or("").contains("persistent failure in asks"))), "{r}");
    assert!(crate::archive::pending_cleanup_blocking_push(&t.f.forge.root.dir, "r", FULL).is_some());
    // A second archive retries and still keeps the row; mf keeps trying.
    let r2 = crate::archive::archive_manual(&t.f.forge, &t.f.owner, "r", BRANCH, "old work").unwrap();
    assert!(r2["cleanup_failures"].as_array().is_some_and(|a| a.iter().any(|x| x.as_str().unwrap_or("").contains("persistent failure in asks"))), "{r2}");
    assert!(crate::archive::pending_cleanup_blocking_push(&t.f.forge.root.dir, "r", FULL).is_some(), "the row and push refusal stand");
    let e = crate::archive::restore_manual(&t.f.forge, &t.f.owner, "r", BRANCH).unwrap_err();
    assert!(format!("{e:?}").contains("unfinished archive cleanup") && format!("{e:?}").contains("persistent failure in asks"), "{e:?}");
    assert_eq!(git_resolve(&t.f.bare, BRANCH).as_deref(), None, "still archived while the cleanup keeps failing");
    // The fault goes away: restore finishes the cleanup, ending the old signed approval and
    // closing the review, then restores the branch.
    crate::archive::set_failing_cleanup_step(None);
    let restored = crate::archive::restore_manual(&t.f.forge, &t.f.owner, "r", BRANCH).unwrap();
    assert_eq!(restored["sha"].as_str(), Some(head.as_str()), "{restored}");
    assert_eq!(t.row(&old).state, "waiting");
    assert_eq!(t.row(&old).ended.as_deref(), Some("withdrawn"));
    assert_eq!(git_resolve(&t.f.bare, BRANCH).as_deref(), Some(head.as_str()));
    // The restored branch asks for a new approval, and only a new signature works.
    t.ask();
    let fresh = t.need().expect("a new approval is asked after the restore");
    assert_ne!(fresh, old);
    assert_eq!(t.row(&fresh).state, "waiting");
    assert!(t.challenge(&old).is_err(), "the old signed row is no longer signable");
    assert!(t.challenge(&fresh).is_ok(), "the new approval can be signed");
    // This test authenticator always sends a counter of 1; reset the stored counter for the new signature.
    t.sql().execute("UPDATE passkeys SET sign_count = 0", []).unwrap();
    t.sign(&fresh).unwrap();
    assert_eq!(t.row(&fresh).state, "approved");
}

fn git_resolve(repo: &std::path::Path, branch: &str) -> Option<String> {
    crate::git::resolve(repo, &format!("refs/heads/{branch}")).unwrap()
}

#[test]
fn a_signature_already_used_by_a_merge_stays_as_history() {
    let (t, head) = setup();
    t.ask();
    let id = t.need().unwrap();
    t.sign(&id).unwrap();
    t.f.forge.merge(&t.f.owner, "r", BRANCH).unwrap();
    assert_eq!(t.row(&id).state, "approved", "used signature is kept");
    end_archived_scoped(&t.f.forge.root, "r", FULL, Some(&head), "archived").unwrap();
    assert_eq!(t.row(&id).state, "approved", "cleanup leaves a used signature as it is");
}

#[test]
fn a_request_much_older_than_an_hour_is_signed_merges_and_its_signature_still_verifies() {
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    t.sql().execute("UPDATE approvals SET created = created - 30 * 86400", []).unwrap();
    t.tick();
    assert_eq!((t.need(), t.state(&id), t.row(&id).expires), (Some(id.clone()), "open".into(), NO_END));
    t.sign(&id).unwrap();
    assert_eq!(t.need(), None);
    t.tick();
    step(&t.f.forge).unwrap();
    step(&t.f.forge).unwrap();
    assert!(t.main_holds(WF, "run: signed"), "merged");
    // What was signed checks again from what is stored.
    let c = t.sql();
    let action = t.row(&id).action;
    let blob = |column: &str| -> Vec<u8> {
        c.query_row(&format!("SELECT {column} FROM approvals a JOIN passkeys p ON p.id = a.cred WHERE a.id = ?1"), [&id], |r| r.get(0)).unwrap()
    };
    let (nonce, cdj, ad, sig, x, y) = (blob("a.nonce"), blob("a.cdj"), blob("a.ad"), blob("a.sig"), blob("p.x"), blob("p.y"));
    let cred = crate::webauthn::Credential { id: b"alex-key".to_vec(), x: x.try_into().unwrap(), y: y.try_into().unwrap(), sign_count: 0 };
    let rp = crate::webauthn::RelyingParty { rp_id: "localhost".into(), origin: ORIGIN.into() };
    rp.verify_assertion(&decision_challenge(&nonce, &action), &cred, &cdj, &ad, &sig).unwrap();
}

#[test]
fn a_push_to_the_protected_file_replaces_the_request_and_the_old_link_leads_to_the_new_one() {
    let (t, _) = setup();
    t.ask();
    let old = t.need().unwrap();
    let asked = t.challenge(&old).unwrap();
    let head = t.f.commit_file(BRANCH, None, WF, &body("other"));
    t.green(&head);
    // Until its merge is asked for, the old one is parked: not listed, not signable.
    assert_eq!((t.need(), t.state(&old)), (None, "parked".into()));
    assert!(refusal(t.finish(&old, &t.answer(&asked))).contains("moved on"));
    assert!(refusal(t.challenge(&old)).contains("moved on"));
    t.tick();
    t.ask();
    let new = t.need().unwrap();
    assert_ne!(new, old);
    let v = t.view(&old);
    assert_eq!((v["state"].as_str(), v["current"].as_str()), (Some("replaced"), Some(format!("/ui/approve/{new}").as_str())), "{v}");
    assert!(refusal(t.challenge(&old)).starts_with("Replaced"));
    assert!(refusal(t.finish(&old, &t.answer(&asked))).starts_with("Replaced"));
    // As an older mf reads it: over, not refused.
    let row = t.row(&old);
    assert!(row.state == "waiting" && row.expires <= now(), "{} {}", row.state, row.expires);
    assert_eq!(crate::passkeys::approval_state(&t.f.forge.root, "alex", &row.action, &old).unwrap(), "expired");
    t.sign(&new).unwrap();
}

#[test]
fn a_push_that_leaves_the_protected_files_keeps_the_same_request() {
    let (t, first) = setup();
    t.ask();
    let id = t.need().unwrap();
    let asked = t.challenge(&id).unwrap();
    let head = t.f.commit_file(BRANCH, None, "NOTES", "plain\n");
    t.green(&head);
    t.tick();
    assert_eq!((t.need(), t.state(&id)), (None, "parked".into()));
    t.ask();
    assert_eq!(t.need(), Some(id.clone()));
    assert!(t.row(&id).action.contains(&head) && !t.row(&id).action.contains(&first));
    // Started on the old text, finished on the new: refused.
    assert!(refusal(t.finish(&id, &t.answer(&asked))).contains("changed while you were signing"));
    t.sign(&id).unwrap();
}

#[test]
fn main_changing_the_same_file_ends_nothing_until_the_branch_takes_it_in() {
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    t.f.commit_file("main", Some("main"), WF, &body("signed").replace("tail: main", "tail: moved"));
    t.f.commit_file("main", None, WF, &body("main").replace("tail: main", "tail: moved"));
    t.tick();
    assert_eq!((t.need(), t.state(&id)), (Some(id.clone()), "open".into()));
    t.f.git(&["checkout", "-q", BRANCH]);
    t.f.git(&["merge", "-q", "--no-ff", "-X", "theirs", "-m", "take main in", "main"]);
    let head = t.f.commit_file(BRANCH, None, WF, &body("signed, after main").replace("tail: main", "tail: moved"));
    t.green(&head);
    t.ask();
    let new = t.need().unwrap();
    assert_ne!(new, id);
    assert_eq!(t.state(&id), "replaced");
}

#[test]
fn a_request_that_waits_for_nothing_any_more_is_gone() {
    // The --when-green request lapses (its CI failed): withdrawn.
    let (t, head) = setup();
    t.f.note_on(&head, FULL, "running", 2, "2999-01-02T00:00:00Z");
    t.ask();
    crate::merge_queue::ask_passkey(&t.f.forge, &t.f.bare, "r", FULL, &head, &[WF.to_string()], "alex", "mf-queue");
    let id = t.need().unwrap();
    assert!(t.row(&id).held, "held from the start");
    when_green_ci(&t.f.forge, "r", FULL, &head, "fail").unwrap();
    // A reader hides it and signs nothing, but only the sweep ends it.
    assert_eq!((t.need(), t.state(&id)), (None, "idle".into()));
    assert!(refusal(t.challenge(&id)).contains("Nothing is waiting"));
    assert!(t.row(&id).ended.is_none());
    t.sweep_asks();
    assert_eq!(t.state(&id), "withdrawn");

    // A reviewer asks for changes: the queue's judgement lapses the request, and it goes with it.
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    t.f.forge.review_with_queue(&t.f.owner, "r", BRANCH, "changes", Some("no".into()), true).unwrap();
    t.tick();
    assert_eq!((t.need(), t.state(&id)), (None, "withdrawn".into()));

    // The branch is deleted: withdrawn.
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    t.f.git(&["--git-dir", t.f.bare.to_str().unwrap(), "update-ref", "-d", FULL]);
    t.sweep_asks();
    assert_eq!((t.need(), t.state(&id)), (None, "withdrawn".into()));
    assert!(refusal(t.challenge(&id)).contains("branch is gone"));

    // Its commit is on main: merged, not "gone".
    let (t, head) = setup();
    t.ask();
    let id = t.need().unwrap();
    t.f.git(&["--git-dir", t.f.bare.to_str().unwrap(), "update-ref", MAIN, &head]);
    t.f.git(&["--git-dir", t.f.bare.to_str().unwrap(), "update-ref", "-d", FULL]);
    assert_eq!(t.state(&id), "merged");
    assert_eq!(t.need(), None);
}

#[test]
fn a_direct_merges_request_ends_on_changes_given_after_it() {
    let (t, _) = setup();
    t.f.forge.review_with_queue(&t.f.owner, "r", BRANCH, "changes", Some("before".into()), true).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    t.f.forge.merge(&t.f.owner, "r", BRANCH).unwrap_err();
    let id = t.need().expect("changes from before it was asked don't end it");
    assert!(!t.row(&id).held);
    t.f.forge.review_with_queue(&t.f.owner, "r", BRANCH, "changes", Some("after".into()), true).unwrap();
    t.sweep_asks();
    assert_eq!((t.need(), t.state(&id)), (None, "withdrawn".into()));
}

#[test]
fn a_name_used_again_is_not_merged_by_its_old_queue_entry() {
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    t.sql()
        .execute(
            "INSERT INTO merge_queue (repo, git_ref, by, added, state, why, sha, head, approved) VALUES ('r', ?1, 'alex', 'then', 'merged', '', ?2, ?2, ?2)",
            rusqlite::params![FULL, "1".repeat(40)],
        )
        .unwrap();
    t.sweep_asks();
    assert_eq!((t.need(), t.state(&id)), (Some(id.clone()), "open".into()));
}

#[test]
fn a_challenge_lapses_works_once_and_is_for_one_request_and_one_text() {
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    let lapsed = t.challenge(&id).unwrap();
    t.sql().execute("UPDATE approval_challenges SET expires = ?1", [now() - 1]).unwrap();
    assert!(refusal(t.finish(&id, &t.answer(&lapsed))).contains("lapsed"));
    // Of another request (a free-text one).
    let other = crate::passkeys::ask(&t.f.forge.root, "alex", "dev", "something else").unwrap()["id"].as_str().unwrap().to_string();
    let theirs = t.challenge(&other).unwrap();
    assert!(refusal(t.finish(&id, &t.answer(&theirs))).contains("lapsed"));
    // A page from before the deploy sends none.
    let mut none = t.answer(&theirs);
    none.as_object_mut().unwrap().remove("challenge_id");
    assert!(refusal(t.finish(&id, &none)).contains("reload"));
    // A text retargeted between the challenge and the answer.
    let before = t.challenge(&id).unwrap();
    let action = t.row(&id).action;
    assert!(crate::passkeys::retarget_waiting(&t.f.forge.root, "alex", &action, &format!("{action} ")).unwrap());
    assert!(refusal(t.finish(&id, &t.answer(&before))).contains("changed while you were signing"));
    crate::passkeys::retarget_waiting(&t.f.forge.root, "alex", &format!("{action} "), &action).unwrap();
    // The text the page shows must be the request's.
    assert!(refusal(crate::passkeys::approve_challenge(&t.f.forge.root, &id, &json!({ "action": "another" }))).contains("changed"));
    // A new one works, once.
    let asked = t.challenge(&id).unwrap();
    let answer = t.answer(&asked);
    t.finish(&id, &answer).unwrap();
    assert!(refusal(t.finish(&id, &answer)).contains("already approved"));
}

#[test]
fn of_two_signings_at_once_one_wins() {
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    let answers = [t.answer(&t.challenge(&id).unwrap()), t.answer(&t.challenge(&id).unwrap())];
    let gate = std::sync::Barrier::new(2);
    let won = std::thread::scope(|s| {
        let both: Vec<_> = answers
            .iter()
            .map(|a| {
                let (t, gate, id) = (&t.f.forge.root, &gate, &id);
                s.spawn(move || {
                    gate.wait();
                    crate::passkeys::approve_finish(t, id, a).is_ok()
                })
            })
            .collect();
        both.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count()
    });
    assert_eq!(won, 1);
}

#[test]
fn what_cant_be_read_ends_nothing_and_signs_nothing() {
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    // A policy that can't be read: the protected change can't be worked out.
    let good = t.f.git(&["--git-dir", t.f.bare.to_str().unwrap(), "rev-parse", MAIN]);
    t.f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\n");
    t.sweep_asks();
    assert_eq!(t.state(&id), "unreadable");
    assert!(refusal(t.challenge(&id)).contains("can't check"));
    assert!(t.row(&id).ended.is_none() && t.need() == Some(id.clone()));
    t.f.git(&["--git-dir", t.f.bare.to_str().unwrap(), "update-ref", MAIN, &good]);
    assert_eq!(t.state(&id), "open");
}

#[test]
fn a_free_text_request_that_reads_like_a_merge_keeps_its_hour_and_replaces_nothing() {
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    let like = t.row(&id).action;
    // The same branch and commit, another version by its digest.
    let other = format!("{} (diff {})", &like[..like.rfind(" (diff ").unwrap()], "0".repeat(64));
    let text = crate::passkeys::ask(&t.f.forge.root, "alex", "dev", &other).unwrap()["id"].as_str().unwrap().to_string();
    assert!(t.row(&text).expires <= now() + 3600 && t.row(&text).merge().is_none());
    let plain = crate::passkeys::ask(&t.f.forge.root, "alex", "dev", "delete the old tags").unwrap();
    assert!(t.view(plain["id"].as_str().unwrap())["note"].as_str().unwrap().contains("one hour"));
    let longer = crate::passkeys::ask_until(&t.f.forge.root, "alex", "mf", "keep a token", now() + 86_400).unwrap();
    assert!(t.view(longer["id"].as_str().unwrap())["note"].is_null(), "a token's renewal waits longer");
    assert!(t.row(&id).live(), "the real one stands");
    t.ask();
    assert!(t.row(&text).ended.is_none(), "and a real ask replaces no free-text one");
    t.sql().execute("UPDATE approvals SET expires = ?2 WHERE id = ?1", rusqlite::params![text, now() - 1]).unwrap();
    assert_eq!(t.state(&text), "expired");
}

#[test]
fn rows_from_before_the_deploy() {
    // Unexpired: it loses its end time and stays open.
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    t.sql().execute("UPDATE approvals SET kind = NULL, held = NULL, expires = ?1", [now() + 100]).unwrap();
    t.sweep_asks();
    assert!(t.row(&id).expires == NO_END && t.row(&id).held);
    // Expired: never brought back, and it says so, with where the branch's request is now.
    t.sql().execute("UPDATE approvals SET kind = NULL, expires = ?1", [now() - 1]).unwrap();
    assert_eq!((t.need(), t.state(&id)), (None, "withdrawn".into()));
    t.tick();
    let new = t.need().expect("the sweep asks anew for a branch that still waits");
    assert_ne!(new, id);
    let v = t.view(&id);
    assert_eq!((v["state"].as_str(), v["current"].as_str()), (Some("replaced"), Some(format!("/ui/approve/{new}").as_str())), "{v}");
}

#[test]
fn a_stop_between_ending_the_old_and_making_the_new_leaves_the_old() {
    let (t, _) = setup();
    t.ask();
    let old = t.need().unwrap();
    let head = t.f.commit_file(BRANCH, None, WF, &body("other"));
    t.green(&head);
    t.sql().execute_batch("CREATE TRIGGER stop BEFORE UPDATE OF ended ON approvals BEGIN SELECT RAISE(ABORT, 'stopped'); END").unwrap();
    t.ask();
    assert!(t.row(&old).live(), "nothing half done");
    let n: i64 = t.sql().query_row("SELECT COUNT(*) FROM approvals", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 1);
}

#[test]
fn the_sweep_withdraws_nothing_while_a_request_is_on_its_way_into_the_queue() {
    // Holds the process-wide queue lock while it runs a sweep; serialized with archive tests
    // that need the same lock (their wait is 2500 ms under test).
    let _serial = crate::archive::test_serial();
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    let file = hold_file();
    // As between a --when-green request being taken and its entry being written.
    t.sql().execute("DELETE FROM when_green", []).unwrap();
    sweep_asks(&t.f.forge).unwrap();
    assert!(t.row(&id).live(), "not while the queue's lock is held");
    drop(file);
    // And one that arrives between the sweep's reads and its taking the lock.
    let c = t.sql();
    let head = t.f.git(&["rev-parse", BRANCH]).trim().to_string();
    sweep(&t.f.forge.root, || {
        c.execute("INSERT INTO when_green (repo, git_ref, sha, by, at) VALUES ('r', ?1, ?2, 'alex', 'now')", rusqlite::params![FULL, head]).unwrap();
        Some(())
    })
    .unwrap();
    assert!(t.row(&id).live(), "looked at again under the lock");
    c.execute("DELETE FROM when_green", []).unwrap();
    t.sweep_asks();
    assert_eq!(t.state(&id), "withdrawn");
}

#[test]
fn the_queue_says_a_signed_branch_is_ready() {
    let (t, head) = setup();
    t.f.note_on(&head, FULL, "pass", 1, "2999-01-01T00:00:00Z");
    t.f.forge.merge(&t.f.owner, "r", BRANCH).unwrap_err();
    let why = |t: &T| {
        let q = t.f.forge.queue(Some("r")).unwrap();
        q.to_string()
    };
    assert!(why(&t).contains("needs a passkey"), "{}", why(&t));
    t.sign(&t.need().unwrap()).unwrap();
    assert!(!why(&t).contains("needs a passkey") && why(&t).contains("green: ready to merge"), "{}", why(&t));
}

#[test]
fn signing_is_refused_once_the_protected_files_read_otherwise_at_the_same_head() {
    let (t, _) = setup();
    let head = t.f.commit_file(BRANCH, None, "NOTES", "plain\n");
    t.green(&head);
    t.ask();
    let id = t.need().unwrap();
    let asked = t.challenge(&id).unwrap();
    // main now protects NOTES too: what the person was shown is no longer the protected change.
    t.f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\".mf/workflows/**\", \"NOTES\"]\n");
    assert!(refusal(t.finish(&id, &t.answer(&asked))).contains("Ask again"));
    assert_eq!((t.state(&id), t.need()), ("stale".into(), None));
    assert!(t.row(&id).live(), "not ended: a new ask replaces it");
}

/// Past the second in which a verdict and an ask would read as the same moment.
fn next_second() {
    std::thread::sleep(std::time::Duration::from_millis(1100));
}

fn changes(t: &T, why: &str) {
    t.f.forge.review_with_queue(&t.f.owner, "r", BRANCH, "changes", Some(why.into()), true).unwrap();
}

#[test]
fn a_direct_merge_asked_for_after_changes_keeps_its_request() {
    // A new head of the same protected files keeps the id; the same head keeps the text too.
    for push in [true, false] {
        let (t, _) = setup();
        t.f.forge.merge(&t.f.owner, "r", BRANCH).unwrap_err();
        let id = t.need().unwrap();
        next_second();
        if push {
            let head = t.f.commit_file(BRANCH, None, "NOTES", "plain\n");
            t.green(&head);
        }
        changes(&t, "no");
        next_second();
        // Asked for all the same, after the changes.
        t.f.forge.merge(&t.f.owner, "r", BRANCH).unwrap_err();
        t.sweep_asks();
        assert_eq!((t.need(), t.state(&id)), (Some(id.clone()), "open".into()), "push: {push}");
        next_second();
        changes(&t, "still no");
        t.sweep_asks();
        assert_eq!(t.state(&id), "withdrawn", "changes after it still end it");
    }
}

#[test]
fn a_retargeted_request_is_asked_when_retargeted() {
    let (t, _) = setup();
    t.f.forge.merge(&t.f.owner, "r", BRANCH).unwrap_err();
    let id = t.need().unwrap();
    t.sql().execute("UPDATE approvals SET created = created - 100", []).unwrap();
    let (before, action) = (t.row(&id).created, t.row(&id).action);
    let head = t.f.commit_file(BRANCH, None, "NOTES", "plain\n");
    let old = parse(&action).unwrap().sha;
    assert!(crate::passkeys::retarget_waiting(&t.f.forge.root, "alex", &action, &action.replace(&old, &head)).unwrap());
    assert!(t.row(&id).created >= before + 100);
    // A free-text request with the same words is never given another action.
    let text = crate::passkeys::ask(&t.f.forge.root, "alex", "dev", &action).unwrap();
    let text = text["id"].as_str().unwrap();
    assert!(!crate::passkeys::retarget_waiting(&t.f.forge.root, "alex", &action, "another").unwrap());
    assert_eq!(t.row(text).action, action);
}

#[test]
fn a_config_on_main_that_cant_be_read_ends_no_request_for_anyones_changes() {
    let (t, _) = setup();
    t.f.forge.merge(&t.f.owner, "r", BRANCH).unwrap_err();
    let id = t.need().unwrap();
    next_second();
    t.f.commit_file("main", Some("main"), ".mf/config.toml", "reviewers = [\n");
    t.sweep_asks();
    assert_eq!(t.state(&id), "open", "no changes to weigh: the merge that repairs it can be signed");
    changes(&t, "no");
    t.sweep_asks();
    assert!(t.row(&id).live(), "whose changes count can't be told: nothing ends");
    assert_eq!(t.state(&id), "unreadable");
    assert!(t.challenge(&id).is_err());
}

#[test]
fn a_signature_that_lands_while_asking_makes_no_second_request() {
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    let action = t.row(&id).action;
    t.sign(&id).unwrap();
    // As approval_for goes on after it found nothing approved.
    let c = t.sql();
    let asked = ask(&c, "alex", "dev", &action, &parse(&action).unwrap(), "second", &[0; 32]).unwrap();
    assert_eq!(asked, Asked::Signed(id));
    assert_eq!(c.query_row("SELECT COUNT(*) FROM approvals", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
}

#[test]
fn a_challenge_that_was_used_is_refused_even_on_a_row_that_waits() {
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    let asked = t.challenge(&id).unwrap();
    let answer = t.answer(&asked);
    t.finish(&id, &answer).unwrap();
    // No mf makes a signed row wait again; the challenge alone refuses it if one did.
    t.sql().execute("UPDATE approvals SET state = 'waiting'", []).unwrap();
    assert!(refusal(t.finish(&id, &answer)).contains("lapsed or was used"));
}

#[test]
fn a_direct_merge_after_the_queue_let_go_is_not_withdrawn_for_being_held_by_nothing() {
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    assert!(t.row(&id).held);
    // What held it is gone and the sweep hasn't come by yet.
    t.sql().execute("DELETE FROM when_green", []).unwrap();
    t.f.forge.merge(&t.f.owner, "r", BRANCH).unwrap_err();
    t.sweep_asks();
    assert_eq!((t.need(), t.state(&id)), (Some(id.clone()), "open".into()));
}

/// One pass of the merge queue's worker, as mf serve makes it.
fn worker(t: &T) {
    crate::merge_queue::tick(&t.f.forge);
}

#[test]
fn a_policy_that_cant_be_read_keeps_the_when_green_request_and_it_goes_on_once_repaired() {
    let (t, head) = setup();
    t.ask();
    let id = t.need().unwrap();
    let waits = || crate::merge_queue::when_green_for(&t.f.forge, "r", FULL).unwrap().is_some();
    t.f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\n");
    for _ in 0..2 {
        worker(&t);
        t.sweep_asks();
        assert!(waits() && t.row(&id).ended.is_none(), "the worker ends nothing");
    }
    // A verdict arriving gets there without the sweep.
    when_green_ci(&t.f.forge, "r", FULL, &head, "pass").unwrap();
    t.sweep_asks();
    assert!(waits() && t.row(&id).ended.is_none(), "nor does a CI verdict");
    assert_eq!(t.state(&id), "unreadable");
    t.f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\".mf/workflows/**\"]\n");
    worker(&t);
    assert_eq!((t.need(), t.state(&id)), (Some(id.clone()), "open".into()));
    t.sign(&id).unwrap();
    for _ in 0..3 {
        worker(&t);
    }
    assert!(t.main_holds(WF, "run: signed"), "merged by itself");
}

#[test]
fn a_when_green_call_that_fails_on_a_later_branch_asks_nobody() {
    let (t, _) = setup();
    let other = t.f.commit_file("agent/b", Some("main"), "B", "b\n");
    t.f.note_on(&other, "refs/heads/agent/b", "fail", 3, "2999-01-01T00:00:00Z");
    add_when_green(&t.f.forge, &t.f.owner, "r", &[BRANCH.to_string(), "agent/b".to_string()]).unwrap_err();
    let n: i64 = t.sql().query_row("SELECT (SELECT COUNT(*) FROM approvals) + (SELECT COUNT(*) FROM when_green)", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 0);
    t.ask();
    assert!(t.row(&t.need().unwrap()).held);
}

#[test]
fn an_end_found_before_the_request_was_asked_again_is_not_written() {
    let (t, _) = setup();
    t.ask();
    let id = t.need().unwrap();
    let read = t.row(&id);
    // Asked again since it was read.
    t.sql().execute("UPDATE approvals SET created = created + 1", []).unwrap();
    settle(&t.sql(), &read, &Standing::Ended("withdrawn".into(), "x".into())).unwrap();
    assert!(t.row(&id).live());
    settle(&t.sql(), &t.row(&id), &Standing::Ended("withdrawn".into(), "x".into())).unwrap();
    assert!(!t.row(&id).live());
}

#[test]
fn a_branch_that_cant_be_read_ends_nothing() {
    let (t, head) = setup();
    t.ask();
    let id = t.need().unwrap();
    let object = t.f.bare.join("objects").join(&head[..2]).join(&head[2..]);
    let good = std::fs::read(&object).unwrap();
    std::fs::remove_file(&object).unwrap();
    std::fs::write(&object, b"not an object").unwrap();
    worker(&t);
    when_green_ci(&t.f.forge, "r", FULL, &head, "pass").unwrap();
    t.sweep_asks();
    assert!(t.row(&id).ended.is_none(), "{:?}", t.row(&id).ended_why);
    assert!(crate::merge_queue::when_green_for(&t.f.forge, "r", FULL).unwrap().is_some());
    assert_eq!(t.state(&id), "unreadable");
    std::fs::remove_file(&object).unwrap();
    std::fs::write(&object, good).unwrap();
    assert_eq!(t.state(&id), "open");
}

#[test]
fn an_open_passkey_request_is_what_the_board_says_its_branch_waits_for() {
    // mf-pg06.8: the request is made by mf's own code; the board says since when.
    for reviewers in [false, true] {
        let (t, head) = setup();
        if reviewers {
            t.f.commit_file("main", Some("main"), ".mf/config.toml", "reviewers = [\"rev\"]\n");
        }
        let wait = || {
            let board = t.f.forge.queue(None).unwrap();
            let rows = board.as_array().unwrap_or_else(|| board["items"].as_array().unwrap());
            rows.iter().find(|r| r["ref"] == FULL).unwrap()["waits"][0].clone()
        };
        if !reviewers {
            let w = wait();
            assert_eq!((w["kind"].as_str(), w["text"].as_str(), w["since"].as_str()), (Some("passkey"), Some("Needs a passkey: queue or merge it, and mf asks for one."), None), "{w}");
        }
        t.ask();
        let id = t.need().expect("mf asked for a passkey");
        let w = wait();
        assert_eq!((w["kind"].as_str(), w["text"].as_str()), (Some("passkey"), Some("Waits for a passkey: approve it on What needs you.")), "reviewers {reviewers}: {w}");
        let since = chrono::DateTime::parse_from_rfc3339(w["since"].as_str().unwrap()).unwrap().timestamp();
        assert_eq!(since, t.row(&id).created, "{head}");
    }
}

#[test]
fn the_board_asks_no_passkey_of_a_branch_not_passed_or_already_signed() {
    // mf-pg06.8: an ask stays open while a head's CI runs again, and a signed one needs none.
    let (t, head) = setup();
    t.ask();
    let id = t.need().expect("mf asked for a passkey");
    let gather = || crate::waiting::gather::Repo::read(&t.f.forge, "r", Default::default(), Default::default());
    let kinds = || {
        let row = json!({ "ref": FULL, "sha": head, "ci": "running", "waiting_on": "ci", "why": "CI has not finished" });
        gather().row(&row, None, &Value::Null, &None).iter().map(|w| w.kind).collect::<Vec<_>>()
    };
    assert!(!kinds().contains(&"passkey"), "{:?}", kinds());
    assert!(gather().unsigned_protected(FULL, &head), "protected, unsigned");
    t.sign(&id).unwrap();
    assert!(!gather().unsigned_protected(FULL, &head), "signed");
}

#[test]
fn a_refused_plain_add_has_the_page_built_again() {
    // mf-pg06.8: `mf merge --queue` asked for the passkey; the page must not go on saying to do so.
    let (t, _) = setup();
    let marker = crate::base::queue_board_dirty_marker(&t.f.forge.root.dir, "r");
    let _ = std::fs::remove_file(&marker);
    crate::merge_queue::add(&t.f.forge, &t.f.owner, "r", &[BRANCH.to_string()], false).unwrap_err();
    assert!(marker.exists());
}
