use super::*;
use ring::signature::{Ed25519KeyPair, KeyPair};

struct Wicket {
    issuer: Ed25519KeyPair,
    agent: Ed25519KeyPair,
    cfg: Config,
}

fn key() -> Ed25519KeyPair {
    Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap().as_ref()).unwrap()
}

fn b64(v: &[u8]) -> String {
    B64.encode(v)
}

fn jws(key: &Ed25519KeyPair, header: Value, payload: Value) -> String {
    let msg = format!("{}.{}", b64(header.to_string().as_bytes()), b64(payload.to_string().as_bytes()));
    format!("{msg}.{}", b64(key.sign(msg.as_bytes()).as_ref()))
}

const NOW: i64 = 1_800_000_000;

impl Wicket {
    fn new() -> Wicket {
        let issuer = key();
        let jwk = serde_json::json!({ "kty": "OKP", "crv": "Ed25519", "kid": "k1", "x": b64(issuer.public_key().as_ref()) });
        let cfg = Config { aud: vec!["home1.local:20000".into()], jwks: vec![serde_json::from_value(jwk).unwrap()], skew_s: 60 };
        Wicket { issuer, agent: key(), cfg }
    }

    fn identity(&self, iat: i64, exp: i64) -> String {
        let claims = serde_json::json!({ "sub": "spiffe://t/t/default/z/wicket-dev/a/dev1", "run": "run_1", "iat": iat, "exp": exp, "cnf": { "jwk": { "kty": "OKP", "crv": "Ed25519", "x": b64(self.agent.public_key().as_ref()) } } });
        jws(&self.issuer, serde_json::json!({ "alg": "EdDSA", "typ": "wicket-id+jwt", "kid": "k1" }), claims)
    }

    /// A header for `POST path`, as wicket's egress signs it.
    fn header(&self, method: &str, path: &str, session: Option<&str>, iat: i64) -> String {
        let mut p = serde_json::json!({ "aud": "home1.local:20000", "method": method, "path": path, "iat": iat, "jti": "j1" });
        if let Some(s) = session {
            p["session"] = s.into();
        }
        jws(&self.agent, serde_json::json!({ "alg": "EdDSA", "typ": "wicket-caller+jwt", "wid": self.identity(NOW - 10, NOW + 300) }), p)
    }
}

const PATH: &str = "/api/repos/r/request";

#[test]
fn a_header_signed_by_the_issuers_identity_names_its_agent_and_session() {
    let w = Wicket::new();
    let got = verify(&w.cfg, &w.header("POST", PATH, Some("review-2"), NOW), "POST", PATH, NOW).unwrap();
    assert_eq!(got, Caller { principal: "spiffe://t/t/default/z/wicket-dev/a/dev1".into(), session: Some("review-2".into()), run: Some("run_1".into()) });
    let none = verify(&w.cfg, &w.header("POST", PATH, None, NOW), "POST", PATH, NOW).unwrap();
    assert_eq!(none.session, None, "a box of one session has none");
}

#[test]
fn a_forged_unsigned_or_misdirected_header_is_ignored() {
    let w = Wicket::new();
    let good = w.header("POST", PATH, None, NOW);
    let bad = |h: &str, why: &str| {
        let e = verify(&w.cfg, h, "POST", PATH, NOW).unwrap_err();
        assert!(e.contains(why), "{e}");
    };
    bad("", "not a compact JWS");
    bad("a.b.c", "not JSON");
    // The identity signed by someone who isn't the issuer.
    let mut forged = Wicket::new();
    forged.cfg = w.cfg.clone();
    bad(&forged.header("POST", PATH, None, NOW), "not signed by a configured issuer key");
    // The envelope signed by a key the identity doesn't name.
    let p = serde_json::json!({ "aud": "home1.local:20000", "method": "POST", "path": PATH, "iat": NOW, "jti": "j" });
    let stolen = jws(&key(), serde_json::json!({ "alg": "EdDSA", "typ": "wicket-caller+jwt", "wid": w.identity(NOW - 10, NOW + 300) }), p);
    bad(&stolen, "not signed by the identity's key");
    // wicket's own types (wicket_identity::CALLER_TYP, IDENTITY_TYP, mf-dlf.7 2026-12-19: mf had
    // asked for `wicket-message` / `wicket-identity`, so it ignored every real header). An agent's
    // signed message (`wicket-msg+jwt`) never passes as a caller header.
    let p = serde_json::json!({ "aud": "home1.local:20000", "method": "POST", "path": PATH, "iat": NOW, "jti": "j" });
    for typ in ["wicket-msg+jwt", "wicket-message"] {
        let msg = jws(&w.agent, serde_json::json!({ "alg": "EdDSA", "typ": typ, "wid": w.identity(NOW - 10, NOW + 300) }), p.clone());
        bad(&msg, "not EdDSA / wicket-caller+jwt");
    }
    // Another request's header, replayed.
    let e = verify(&w.cfg, &good, "POST", "/api/repos/r/approve", NOW).unwrap_err();
    assert!(e.contains("signed for"), "{e}");
    assert!(verify(&w.cfg, &good, "GET", PATH, NOW).is_err(), "and another method's");
    // A name mf isn't served under.
    let mut other = w.cfg.clone();
    other.aud = vec!["elsewhere:1".into()];
    assert!(verify(&other, &good, "POST", PATH, NOW).unwrap_err().contains("not a name this server is served under"));
    // Old, and from the future.
    assert!(verify(&w.cfg, &w.header("POST", PATH, None, NOW - 61), "POST", PATH, NOW).unwrap_err().contains("window"));
    assert!(verify(&w.cfg, &w.header("POST", PATH, None, NOW + 61), "POST", PATH, NOW).unwrap_err().contains("window"));
    assert!(verify(&w.cfg, &w.header("POST", PATH, None, NOW - 60), "POST", PATH, NOW).is_ok(), "the window is 60 s");
    // An identity that has expired.
    let expired = jws(&w.agent, serde_json::json!({ "alg": "EdDSA", "typ": "wicket-caller+jwt", "wid": w.identity(NOW - 600, NOW - 1) }), serde_json::json!({ "aud": "home1.local:20000", "method": "POST", "path": PATH, "iat": NOW }));
    bad(&expired, "expired");
    // A session wicket would never name.
    for s in ["", "Upper", "has space", &"a".repeat(33)] {
        assert!(verify(&w.cfg, &w.header("POST", PATH, Some(s), NOW), "POST", PATH, NOW).unwrap_err().contains("session"), "{s:?}");
    }
}

#[test]
fn the_serving_caller_is_this_threads_for_one_request() {
    assert_eq!(current(), None);
    let c = Caller { principal: "p".into(), session: None, run: None };
    {
        let _g = serving(Some(c.clone()));
        assert_eq!(current(), Some(c));
        assert_eq!(std::thread::spawn(current).join().unwrap(), None, "another thread's request is not this one's");
    }
    assert_eq!(current(), None, "and it ends with the request");
}

#[test]
fn a_line_is_logged_once_per_key_and_the_config_is_read_again_only_when_the_file_changes() {
    // Wicket's egress adds the header to every call: a request neither logs a line of its own nor
    // parses mf.toml for it (mf-dlf.7 review).
    assert!(log_once("test: same key".into(), || "x".into()));
    assert!(!log_once("test: same key".into(), || unreachable!("not formatted twice")));
    assert!(log_once("test: another".into(), || "y".into()));
    let f = crate::testfx::fx();
    let w = Wicket::new();
    std::fs::write(&f.forge.root.config, "[serve]\n").unwrap();
    assert_eq!(config_of(&f.forge.root).unwrap().map(|c| c.aud), None, "no [auth.caller]: every header is ignored");
    std::thread::sleep(std::time::Duration::from_millis(20));
    let toml = |aud: &str| format!("[auth.caller]\naud = [\"{aud}\"]\n[[auth.caller.jwks]]\nkty = \"OKP\"\ncrv = \"Ed25519\"\nkid = \"k1\"\nx = \"{}\"\n", b64(w.issuer.public_key().as_ref()));
    std::fs::write(&f.forge.root.config, toml("a:1")).unwrap();
    assert_eq!(config_of(&f.forge.root).unwrap().unwrap().aud, ["a:1"], "a changed file is read again");
    // Unchanged, a broken file isn't reached: the cached config answers.
    let at = std::fs::metadata(&f.forge.root.config).unwrap().modified().unwrap();
    assert_eq!(config_of(&f.forge.root).unwrap().unwrap().aud, ["a:1"]);
    std::fs::write(&f.forge.root.config, toml("b:2")).unwrap();
    assert_ne!(std::fs::metadata(&f.forge.root.config).unwrap().modified().unwrap(), at);
    assert_eq!(config_of(&f.forge.root).unwrap().unwrap().aud, ["b:2"]);
}

#[test]
fn the_deployed_mf_toml_configures_callers() {
    // mf-dlf.7: with no [auth.caller] every header is ignored and all of a shared token's notices go to
    // one identity; a section that doesn't parse would do the same silently.
    let doc: toml::Table = toml::from_str(include_str!("../../deploy/wicket/program/mf.toml")).unwrap();
    let c: Config = doc["auth"]["caller"].clone().try_into().unwrap();
    assert!(c.aud.iter().any(|a| a == "home1.local:20000"), "{:?}", c.aud);
    assert_eq!(c.jwks.len(), 1);
    assert_eq!(c.jwks[0].kid.as_deref(), Some("6bf3d69af5412cf4"));
}
