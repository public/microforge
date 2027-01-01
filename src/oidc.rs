//! OIDC ID tokens from trusted issuers (mf-9o4): a JWT works as a bearer (and as git's Basic
//! password) beside mf tokens, with the rights the first matching rule of its issuer grants.
//!
//! Why the JWT itself and not an RFC 8693 exchange for an mf token: the caller (wicket's egress)
//! only attaches the run's ID token to a request, it can't make an exchange round trip first; an
//! exchange would also need mf to mint, store and sweep extra short-lived tokens for no gain, as
//! the ID token is already short-lived and per run. Verification is stateless but for the cached
//! JWKS, and a mapped JWT is exactly as strong as a token one could mint (repos, read-only, push
//! patterns, no-merge, role): a rule can never grant owner.
//!
//! Cost per JWT request: mf.toml is read and parsed and mf.db opened (as for the other
//! per-request sections), one signature check against cached keys. A fetch of the discovery
//! document and JWKS (an unknown kid, or an expired cache) happens at most once per
//! `jwks_min_refresh_s` per issuer: `tried` is set under the cache lock before fetching, so
//! concurrent requests return at once with the keys known. The one request that fetches holds its
//! slot for at most 2 x 10 s (discovery, then JWKS, each with a 10 s timeout).
//!
//! mf.toml:
//! ```toml
//! [[auth.oidc]]
//! issuer = "https://wicket.example"     # must equal the token's iss and the discovery document's
//! audience = "mf"
//! # jwks_url = "https://..."            # default: jwks_uri from <issuer>/.well-known/openid-configuration
//! # ca_file = "/path/ca.pem"            # to trust the issuer's TLS, for discovery and the JWKS
//! # max_lifetime_s = 3600  skew_s = 60  jwks_ttl_s = 3600  jwks_min_refresh_s = 30
//!
//! [[auth.oidc.rules]]                   # in order; the first whose claims all match wins
//! match = { zone = "wicket-dev" }       # a claim equals a value, or is one of a list; an array claim contains it
//! user = "alex"                         # the person it acts for
//! repos = ["wicket"]                    # required: ["*"] for every repo
//! push = ["agent/*"]
//! no_merge = true
//! # read_only = true, or role = "reader"
//! ```

use crate::config::{Principal, Role, Root};
use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Why a JWT was refused: the HTTP status and what to tell the caller.
#[derive(Debug, PartialEq)]
pub struct Refused {
    pub status: u16,
    pub why: String,
}

fn no(status: u16, why: impl Into<String>) -> Refused {
    Refused { status, why: why.into() }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// Claim name to the value (or list of values) it must have; all must match.
    #[serde(rename = "match")]
    pub matches: toml::Table,
    /// The person the agent acts for.
    pub user: String,
    pub repos: Option<Vec<String>>,
    /// Repos it may only read, beside `repos` (mf-hz1.1); `["*"]` for every repo.
    pub read_repos: Option<Vec<String>>,
    pub push: Option<Vec<String>>,
    #[serde(default)]
    pub no_merge: bool,
    #[serde(default)]
    pub read_only: bool,
    /// `agent` (default) or `reader`; never `owner`.
    pub role: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Issuer {
    pub issuer: String,
    pub audience: String,
    pub jwks_url: Option<String>,
    pub ca_file: Option<PathBuf>,
    #[serde(default = "d_lifetime")]
    pub max_lifetime_s: i64,
    #[serde(default = "d_skew")]
    pub skew_s: i64,
    #[serde(default = "d_ttl")]
    pub jwks_ttl_s: u64,
    #[serde(default = "d_floor")]
    pub jwks_min_refresh_s: u64,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

fn d_lifetime() -> i64 {
    3600
}
fn d_skew() -> i64 {
    60
}
fn d_ttl() -> u64 {
    3600
}
fn d_floor() -> u64 {
    30
}

/// `[auth]` in mf.toml: the trusted issuers. None configured: JWTs are never looked at.
pub fn load(root: &Root) -> Result<Vec<Issuer>> {
    let Some(v) = crate::config::serve::optional_section(&root.config, "auth")? else { return Ok(vec![]) };
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Auth {
        #[serde(default)]
        oidc: Vec<Issuer>,
        /// `[auth.caller]` (caller.rs, mf-dlf.7) is read there.
        #[serde(default)]
        #[allow(dead_code)]
        caller: Option<toml::Value>,
    }
    let a: Auth = v.try_into().with_context(|| format!("{}: [auth]", root.config.display()))?;
    for i in &a.oidc {
        check(i).with_context(|| format!("{}: [[auth.oidc]] {}", root.config.display(), i.issuer))?;
    }
    Ok(a.oidc)
}

/// The trust root is fetched over https, or from this machine: a plain-http issuer or JWKS on a
/// network could be swapped by whoever alters that traffic, and then mints accepted tokens.
fn secure(url: &str) -> Result<()> {
    let Some((scheme, rest)) = url.split_once("://") else { bail!("{url:?}: not a URL") };
    if scheme == "https" {
        return Ok(());
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = host.rsplit('@').next().unwrap_or_default();
    let name = if host.starts_with('[') { host.split(']').next().map(|h| format!("{h}]")).unwrap_or_default() } else { host.split(':').next().unwrap_or_default().to_string() };
    if scheme == "http" && ["127.0.0.1", "localhost", "[::1]"].contains(&name.as_str()) {
        return Ok(());
    }
    bail!("{url:?}: the issuer's keys are fetched over https (http only from localhost)")
}

fn check(i: &Issuer) -> Result<()> {
    if i.issuer.is_empty() || i.audience.is_empty() {
        bail!("issuer and audience are required");
    }
    secure(&i.issuer)?;
    if let Some(u) = &i.jwks_url {
        secure(u)?;
    }
    if i.max_lifetime_s < 1 || i.skew_s < 0 {
        bail!("max_lifetime_s is at least 1 and skew_s at least 0");
    }
    for r in &i.rules {
        if r.matches.is_empty() {
            bail!("a rule with an empty match would grant everyone: name a claim");
        }
        for (k, v) in &r.matches {
            let ok = match v {
                toml::Value::Array(a) => !a.is_empty() && a.iter().all(scalar),
                v => scalar(v),
            };
            if !ok {
                bail!("rule match {k:?}: a string, number or boolean, or a list of them");
            }
        }
        match r.role.as_deref() {
            None | Some("agent") | Some("reader") => {}
            Some(o) => bail!("rule role {o:?}: agent or reader (a rule never grants owner)"),
        }
        let name_ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
        if !name_ok(&r.user) {
            bail!("rule user {:?}: letters, digits, '-', '_' or '.'", r.user);
        }
        // The rule is the only gate here, so "every repo" must be said: repos = ["*"].
        let Some(repos) = &r.repos else { bail!("a rule needs repos: name them, or repos = [\"*\"] for every repo") };
        if repos.is_empty() {
            bail!("a rule's repos is empty: it would grant nothing");
        }
        for repo in repos.iter().filter(|r| *r != "*") {
            crate::config::valid_repo_name(repo)?;
        }
        if let Some(rr) = &r.read_repos {
            for x in rr.iter().filter(|x| *x != "*") {
                crate::config::valid_repo_name(x)?;
            }
            if rr.is_empty() || (rr.len() > 1 && rr.iter().any(|x| x == "*")) {
                bail!("read_repos is a list of repo names, or [\"*\"] alone");
            }
        }
        if repos.iter().any(|r| r == "*") && repos.len() > 1 {
            bail!("repos = [\"*\"] stands alone");
        }
    }
    Ok(())
}

fn scalar(v: &toml::Value) -> bool {
    matches!(v, toml::Value::String(_) | toml::Value::Integer(_) | toml::Value::Boolean(_))
}

/// Whether a bearer looks like a JWT at all (three base64url parts, a JSON header): anything else
/// is an mf token (or junk) and not this module's business.
pub fn looks_like_jwt(t: &str) -> bool {
    let mut p = t.split('.');
    let (Some(h), Some(_), Some(_), None) = (p.next(), p.next(), p.next(), p.next()) else { return false };
    B64.decode(h).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).is_some_and(|v| v.is_object())
}

/// One public key of a JWKS.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Jwk {
    kty: String,
    pub(crate) kid: Option<String>,
    alg: Option<String>,
    #[serde(rename = "use")]
    use_: Option<String>,
    crv: Option<String>,
    x: Option<String>,
    y: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

impl Jwk {
    /// An Ed25519 public key from its base64url `x` (a `cnf` key of a wicket identity, mf-dlf.7).
    pub(crate) fn ed25519(x: &str) -> Jwk {
        Jwk { kty: "OKP".into(), kid: None, alg: None, use_: None, crv: Some("Ed25519".into()), x: Some(x.into()), y: None, n: None, e: None }
    }
}

#[derive(Default)]
struct Keys {
    keys: Option<Vec<Jwk>>,
    fetched: Option<Instant>,
    tried: Option<Instant>,
    jwks_uri: Option<String>,
}

static CACHE: OnceLock<Mutex<HashMap<String, Keys>>> = OnceLock::new();

fn agent(i: &Issuer, url: &str) -> Result<ureq::Agent> {
    let host = url.split_once("://").map(|(_, h)| h).unwrap_or_default();
    let local = ["127.0.0.1", "localhost", "[::1]"].iter().any(|l| host.starts_with(l));
    let mut b = ureq::AgentBuilder::new().timeout(Duration::from_secs(10)).try_proxy_from_env(!local);
    if let Some(ca) = &i.ca_file {
        use rustls::pki_types::{CertificateDer, pem::PemObject};
        let mut roots = rustls::RootCertStore::empty();
        for c in CertificateDer::pem_file_iter(ca).with_context(|| format!("reading {}", ca.display()))? {
            roots.add(c?)?;
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions()?.with_root_certificates(roots).with_no_client_auth();
        b = b.tls_config(Arc::new(tls));
    }
    Ok(b.build())
}

fn fetch(i: &Issuer, jwks_uri: Option<String>) -> Result<(String, Vec<Jwk>)> {
    let uri = match (i.jwks_url.clone(), jwks_uri) {
        (Some(u), _) | (None, Some(u)) => u,
        (None, None) => {
            let url = format!("{}/.well-known/openid-configuration", i.issuer.trim_end_matches('/'));
            let doc: Value = agent(i, &url)?.get(&url).call().with_context(|| format!("fetching {url}"))?.into_json()?;
            if doc["issuer"].as_str() != Some(i.issuer.as_str()) {
                bail!("{url} names issuer {}, not {}", doc["issuer"], i.issuer);
            }
            let u = doc["jwks_uri"].as_str().with_context(|| format!("{url} has no jwks_uri"))?.to_string();
            secure(&u).with_context(|| format!("{url}'s jwks_uri"))?;
            u
        }
    };
    let doc: Value = agent(i, &uri)?.get(&uri).call().with_context(|| format!("fetching {uri}"))?.into_json()?;
    let keys: Vec<Jwk> = doc["keys"].as_array().context("the JWKS has no keys")?.iter().filter_map(|k| serde_json::from_value(k.clone()).ok()).collect();
    Ok((uri, keys))
}

/// The issuer's keys: cached, refreshed when stale or when `kid` is unknown, never more often
/// than the floor between fetches. A failed refresh keeps the keys already known.
fn keys_for(i: &Issuer, kid: Option<&str>) -> Result<Vec<Jwk>> {
    let id = format!("{}|{}", i.issuer, i.jwks_url.clone().unwrap_or_default());
    let cache = CACHE.get_or_init(Default::default);
    let uri = {
        let mut g = cache.lock().unwrap();
        let st = g.entry(id.clone()).or_default();
        let fresh = st.fetched.is_some_and(|t| t.elapsed() < Duration::from_secs(i.jwks_ttl_s));
        let have = st.keys.as_ref().is_some_and(|k| match kid {
            Some(kid) => k.iter().any(|j| j.kid.as_deref() == Some(kid)),
            None => !k.is_empty(),
        });
        if fresh && have {
            return Ok(st.keys.clone().unwrap());
        }
        if st.tried.is_some_and(|t| t.elapsed() < Duration::from_secs(i.jwks_min_refresh_s)) {
            return st.keys.clone().context("the issuer's keys could not be fetched (tried a moment ago)");
        }
        st.tried = Some(Instant::now());
        st.jwks_uri.clone()
    };
    let got = fetch(i, uri);
    let mut g = cache.lock().unwrap();
    let st = g.entry(id).or_default();
    match got {
        Ok((uri, keys)) => {
            st.jwks_uri = Some(uri);
            st.keys = Some(keys.clone());
            st.fetched = Some(Instant::now());
            Ok(keys)
        }
        Err(e) => st.keys.clone().ok_or(e),
    }
}

pub(crate) fn verify_sig(alg: &str, k: &Jwk, msg: &[u8], sig: &[u8]) -> bool {
    use ring::signature as s;
    let dec = |v: &Option<String>| v.as_deref().and_then(|v| B64.decode(v).ok());
    match (alg, k.kty.as_str()) {
        ("ES256", "EC") if k.crv.as_deref() == Some("P-256") => {
            let (Some(x), Some(y)) = (dec(&k.x), dec(&k.y)) else { return false };
            if x.len() != 32 || y.len() != 32 {
                return false;
            }
            let point: Vec<u8> = [&[4u8][..], &x, &y].concat();
            s::UnparsedPublicKey::new(&s::ECDSA_P256_SHA256_FIXED, point).verify(msg, sig).is_ok()
        }
        ("EdDSA", "OKP") if k.crv.as_deref() == Some("Ed25519") => {
            let Some(x) = dec(&k.x) else { return false };
            s::UnparsedPublicKey::new(&s::ED25519, x).verify(msg, sig).is_ok()
        }
        ("RS256", "RSA") => {
            let (Some(n), Some(e)) = (dec(&k.n), dec(&k.e)) else { return false };
            ring::rsa::PublicKeyComponents { n, e }.verify(&s::RSA_PKCS1_2048_8192_SHA256, msg, sig).is_ok()
        }
        _ => false,
    }
}

fn claim_is(have: &Value, want: &toml::Value) -> bool {
    let one = |h: &Value, w: &toml::Value| match (h, w) {
        (Value::String(a), toml::Value::String(b)) => a == b,
        (Value::Bool(a), toml::Value::Boolean(b)) => a == b,
        (Value::Number(a), toml::Value::Integer(b)) => a.as_i64() == Some(*b),
        _ => false,
    };
    let wants: Vec<&toml::Value> = match want {
        toml::Value::Array(a) => a.iter().collect(),
        w => vec![w],
    };
    match have {
        Value::Array(hs) => hs.iter().any(|h| wants.iter().any(|w| one(h, w))),
        h => wants.iter().any(|w| one(h, w)),
    }
}

fn matching<'a>(i: &'a Issuer, claims: &Value) -> Option<&'a Rule> {
    i.rules.iter().find(|r| r.matches.iter().all(|(k, v)| claims.get(k).is_some_and(|h| claim_is(h, v))))
}

/// Checks `token` against the trusted issuers at time `now` (Unix seconds). `Ok(None)`: no
/// issuer is configured for it (an mf token's business, or junk). Otherwise the principal its
/// first matching rule grants and the subject it is, or why not.
pub fn verify(issuers: &[Issuer], token: &str, now: i64) -> Result<Option<(Principal, String)>, Refused> {
    if issuers.is_empty() || !looks_like_jwt(token) {
        return Ok(None);
    }
    let parts: Vec<&str> = token.split('.').collect();
    let json = |p: &str| -> Option<Value> { serde_json::from_slice(&B64.decode(p).ok()?).ok() };
    let (Some(header), Some(claims)) = (json(parts[0]), json(parts[1])) else { return Err(no(401, "the token is not a JWT with JSON header and claims")) };
    let iss = claims["iss"].as_str().ok_or_else(|| no(401, "the token has no iss"))?;
    let Some(i) = issuers.iter().find(|i| i.issuer == iss) else { return Err(no(401, format!("the issuer {iss:?} is not trusted"))) };
    let alg = header["alg"].as_str().unwrap_or_default();
    if !["ES256", "EdDSA", "RS256"].contains(&alg) {
        return Err(no(401, format!("the token's alg {alg:?} is not accepted (ES256, EdDSA, RS256)")));
    }
    let kid = header["kid"].as_str();
    let keys = keys_for(i, kid).map_err(|e| no(401, format!("cannot get the issuer's keys: {e:#}")))?;
    let sig = B64.decode(parts[2]).map_err(|_| no(401, "the token's signature is not base64url"))?;
    let msg = format!("{}.{}", parts[0], parts[1]);
    let candidates: Vec<&Jwk> = keys.iter().filter(|k| kid.is_none_or(|kid| k.kid.as_deref() == Some(kid)) && k.use_.as_deref().is_none_or(|u| u == "sig") && k.alg.as_deref().is_none_or(|a| a == alg)).collect();
    if candidates.is_empty() {
        return Err(no(401, format!("no key {} in the issuer's JWKS", kid.unwrap_or("(the token names none)"))));
    }
    if !candidates.iter().any(|k| verify_sig(alg, k, msg.as_bytes(), &sig)) {
        return Err(no(401, "the token's signature does not verify against the issuer's keys"));
    }
    // Signed by the issuer; now what it says.
    let aud_ok = match &claims["aud"] {
        Value::String(a) => a == &i.audience,
        Value::Array(a) => a.iter().any(|a| a.as_str() == Some(i.audience.as_str())),
        _ => false,
    };
    if !aud_ok {
        return Err(no(401, format!("the token's audience is not {:?}", i.audience)));
    }
    let num = |k: &str| claims[k].as_i64().or_else(|| claims[k].as_f64().map(|f| f as i64));
    let exp = num("exp").ok_or_else(|| no(401, "the token has no exp"))?;
    if exp <= now - i.skew_s {
        return Err(no(401, "the token has expired"));
    }
    if num("nbf").is_some_and(|n| n > now + i.skew_s) {
        return Err(no(401, "the token is not valid yet (nbf)"));
    }
    let iat = num("iat").ok_or_else(|| no(401, "the token has no iat, so its lifetime can't be bounded"))?;
    if iat > now + i.skew_s {
        return Err(no(401, "the token was issued in the future (iat)"));
    }
    if exp - iat > i.max_lifetime_s || exp - now > i.max_lifetime_s + i.skew_s {
        return Err(no(401, format!("the token lives longer than the {} s this server accepts", i.max_lifetime_s)));
    }
    let sub = claims["sub"].as_str().filter(|s| !s.is_empty() && !s.chars().any(char::is_control)).ok_or_else(|| no(401, "the token has no usable sub"))?;
    let Some(rule) = matching(i, &claims) else { return Err(no(403, format!("no rule of issuer {iss:?} grants the token's claims (sub {sub})"))) };
    // The actor: the agent claim when it is a plain name, else the sub.
    let name_ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    let actor = claims["agent"].as_str().filter(|a| name_ok(a)).unwrap_or(sub).to_string();
    // Grants and archives know a person by this prefix. Any other sub with a colon is a name like
    // any (spiffe://..., repo:..., system:serviceaccount:...).
    if actor.get(..crate::grants::PERSON.len()).is_some_and(|s| s.eq_ignore_ascii_case(crate::grants::PERSON)) {
        return Err(no(403, format!("an OIDC actor may not be named {actor}: {} names a person (have the issuer send an agent claim)", crate::grants::PERSON)));
    }
    if actor.starts_with("runner.") {
        return Err(no(403, "an OIDC actor may not be named runner.*: that is the runner API's"));
    }
    if crate::config::RESERVED_ACTORS.contains(&actor.as_str()) {
        return Err(no(403, format!("an OIDC actor may not be named {actor}: mf acts under that name")));
    }

    let p = Principal {
        user: rule.user.clone(),
        role: if rule.role.as_deref() == Some("reader") { Role::Reader } else { Role::Agent },
        agent: Some(actor),
        repos: rule.repos.clone().filter(|r| !r.iter().any(|x| x == "*")),
        read_repos: rule.read_repos.clone(),
        expires: chrono::DateTime::from_timestamp(exp, 0).map(|t| t.to_rfc3339()),
        read_only: rule.read_only || rule.role.as_deref() == Some("reader"),
        push: rule.push.clone(),
        no_merge: rule.no_merge,
    };
    Ok(Some((p, sub.to_string())))
}

/// Records the actor as a wicket identity on first use (mf-9o4), so CI and review notices reach
/// it with no `mf identity add`. A link already there is never replaced: whoever names an agent
/// in a claim can't repoint another actor's notices.
pub fn record_identity(root: &Root, p: &Principal, sub: &str) {
    let actor = p.actor();
    // The agent claim is the issuer's word, not proof of whose it is: link only an actor that is
    // the sub itself or the sub's last path segment (spiffe://.../a/<agent>), so a JWT can't claim
    // an unlinked name (a person, or an agent not yet linked) for its own sub.
    if actor != sub && sub.rsplit('/').next() != Some(actor.as_str()) {
        return;
    }
    let Ok(c) = crate::store::open(&root.dir) else { return };
    // Asked first: a write on every request would make them wait for each other.
    if matches!(crate::store::identity(&c, &actor, crate::wake::WICKET), Ok(None)) {
        let _ = crate::store::identity_first_use(&c, &actor, crate::wake::WICKET, sub);
    }
}

/// What the server does with a bearer its token table doesn't know.
pub fn authenticate(root: &Root, token: &str) -> Result<Option<Principal>, Refused> {
    if !looks_like_jwt(token) {
        return Ok(None);
    }
    let issuers = load(root).map_err(|e| no(401, format!("the server's [auth] is broken: {e:#}")))?;
    let got = verify(&issuers, token, chrono::Utc::now().timestamp())?;
    // Whose a name is must be known before it is given: unread, the sign-in waits.
    let unread = |a: &str, sub: &str, e: anyhow::Error| {
        eprintln!("mf: {sub} can't sign in as {a}: reading whose name that is: {e:#}");
        no(503, format!("reading whose name {a} is: {e:#}"))
    };
    // A person's name is theirs: an ID token's actor may not take it (records would name them).
    if let Some((p, sub)) = &got
        && let Some(a) = p.agent.as_deref()
        && root.users().map_err(|e| unread(a, sub, e))?.tokens.iter().any(|t| t.user.eq_ignore_ascii_case(a))
    {
        return Err(no(403, format!("an OIDC actor may not be named {a}: that is a person's name")));
    }
    // Nor one mf's people hold, a person with no token or a former person (mf-spl.7.3).
    if let Some((p, sub)) = &got
        && let Some(a) = p.agent.as_deref()
        && let Some(why) = crate::store::open(&root.dir).and_then(|c| crate::people::reserved_for_agent(&c, a)).map_err(|e| unread(a, sub, e))?
    {
        return Err(no(403, format!("an OIDC actor may not be named {a}: {why}")));
    }
    // Nor a name with a right of its own (a reviewer's, an archive reader's): the agent claim is
    // chosen by whoever spawns the agent, so only the identity registered for such a name has it.
    if let Some((p, sub)) = &got
        && let Some(a) = p.agent.as_deref()
        && let Some(why) = crate::reserved_names::refused(root, a, &crate::reserved_names::Caller::SignsIn(sub)).map_err(|e| unread(a, sub, e))?
    {
        return Err(no(403, why));
    }
    // One actor name, one issuer (mf-spl.7.3): agents' grants are held by name, so a second
    // issuer naming the same actor would take the first one's grants. The first issuer to name an
    // actor keeps it, claimed last, so a token refused for another reason claims nothing. The
    // first issuer after this build is deployed wins, not the one that named it before: mf kept no
    // issuer per name until now (DESIGN-people.md says so).
    if let Some((p, _)) = &got
        && let Some(a) = p.agent.as_deref()
    {
        let iss = token.split('.').nth(1).and_then(|b| B64.decode(b).ok()).and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|v| v["iss"].as_str().map(str::to_string)).unwrap_or_default();
        let c = crate::store::open(&root.dir).map_err(|e| no(503, format!("reading mf.db: {e:#}")))?;
        c.execute("INSERT OR IGNORE INTO oidc_actors (actor, issuer, first_seen) VALUES (?1, ?2, ?3)", rusqlite::params![a, iss, chrono::Utc::now().to_rfc3339()]).map_err(|e| no(503, format!("recording the actor's issuer: {e}")))?;
        let first: String = c.query_row("SELECT issuer FROM oidc_actors WHERE actor = ?1", [a], |r| r.get(0)).map_err(|e| no(503, format!("reading the actor's issuer: {e}")))?;
        if first != iss {
            return Err(no(403, format!("an OIDC actor may not be named {a} by {iss}: {first} names that agent")));
        }
    }
    Ok(got.map(|(p, sub)| {
        record_identity(root, &p, &sub);
        p
    }))
}

/// A test issuer: keys generated here, its discovery document and JWKS served over HTTP, tokens
/// signed with them. Shared with the e2e-style server test below.
#[cfg(test)]
pub mod testissuer {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};

    pub enum Key {
        Ed(Ed25519KeyPair),
        Ec(EcdsaKeyPair),
    }

    pub struct TestKey {
        pub kid: String,
        pub key: Key,
    }

    impl TestKey {
        pub fn ed(kid: &str) -> TestKey {
            let rng = SystemRandom::new();
            let pk = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
            TestKey { kid: kid.into(), key: Key::Ed(Ed25519KeyPair::from_pkcs8(pk.as_ref()).unwrap()) }
        }
        pub fn ec(kid: &str) -> TestKey {
            let rng = SystemRandom::new();
            let pk = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
            TestKey { kid: kid.into(), key: Key::Ec(EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pk.as_ref(), &rng).unwrap()) }
        }
        pub fn jwk(&self) -> Value {
            match &self.key {
                Key::Ed(k) => serde_json::json!({ "kty": "OKP", "crv": "Ed25519", "kid": self.kid, "use": "sig", "x": B64.encode(k.public_key().as_ref()) }),
                Key::Ec(k) => {
                    let p = k.public_key().as_ref();
                    serde_json::json!({ "kty": "EC", "crv": "P-256", "kid": self.kid, "use": "sig", "x": B64.encode(&p[1..33]), "y": B64.encode(&p[33..65]) })
                }
            }
        }
        /// A signed JWT with this header `alg` and these claims.
        pub fn sign(&self, claims: &Value) -> String {
            let alg = match self.key {
                Key::Ed(_) => "EdDSA",
                Key::Ec(_) => "ES256",
            };
            self.sign_as(alg, claims)
        }
        pub fn sign_as(&self, alg: &str, claims: &Value) -> String {
            let h = B64.encode(serde_json::to_vec(&serde_json::json!({ "alg": alg, "typ": "JWT", "kid": self.kid })).unwrap());
            let c = B64.encode(serde_json::to_vec(claims).unwrap());
            let msg = format!("{h}.{c}");
            let sig = match &self.key {
                Key::Ed(k) => k.sign(msg.as_bytes()).as_ref().to_vec(),
                Key::Ec(k) => k.sign(&SystemRandom::new(), msg.as_bytes()).unwrap().as_ref().to_vec(),
            };
            format!("{msg}.{}", B64.encode(sig))
        }
    }

    /// Serves `/.well-known/openid-configuration` and `/jwks`, from the keys it is given now.
    pub struct Server {
        pub url: String,
        pub keys: Arc<Mutex<Vec<Value>>>,
        pub fetches: Arc<std::sync::atomic::AtomicUsize>,
    }

    pub fn serve() -> Server {
        let s = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", s.server_addr().to_ip().unwrap().port());
        let keys: Arc<Mutex<Vec<Value>>> = Default::default();
        let fetches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (k, f, base) = (keys.clone(), fetches.clone(), url.clone());
        std::thread::spawn(move || {
            for req in s.incoming_requests() {
                let body = match req.url() {
                    "/.well-known/openid-configuration" => serde_json::json!({ "issuer": base, "jwks_uri": format!("{base}/jwks") }),
                    "/jwks" => {
                        f.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        serde_json::json!({ "keys": *k.lock().unwrap() })
                    }
                    _ => {
                        let _ = req.respond(tiny_http::Response::from_string("no").with_status_code(404));
                        continue;
                    }
                };
                let _ = req.respond(tiny_http::Response::from_string(body.to_string()));
            }
        });
        Server { url, keys, fetches }
    }

    pub fn claims(iss: &str, now: i64) -> Value {
        serde_json::json!({ "iss": iss, "aud": "mf", "sub": "spiffe://wicket.claude-box/t/t0/z/wicket-dev/a/dev1", "agent": "dev1", "zone": "wicket-dev", "iat": now, "exp": now + 600 })
    }
}

#[cfg(test)]
mod tests {
    use super::testissuer::*;
    use super::*;

    fn issuer(url: &str) -> Issuer {
        let mut i: Issuer = toml::from_str(&format!(
            r#"
issuer = "{url}"
audience = "mf"
jwks_min_refresh_s = 0
[[rules]]
match = {{ zone = "wicket-dev" }}
user = "alex"
repos = ["wicket"]
push = ["agent/*"]
no_merge = true
[[rules]]
match = {{ zone = ["wicket-review", "x"] }}
user = "alex"
repos = ["*"]
role = "reader"
"#
        ))
        .unwrap();
        check(&i).unwrap();
        i.ca_file = None;
        i
    }

    fn now() -> i64 {
        chrono::Utc::now().timestamp()
    }

    #[test]
    fn a_token_from_a_trusted_issuer_gets_what_its_first_rule_grants_and_the_rest_are_refused() {
        let s = serve();
        let key = TestKey::ed("k1");
        s.keys.lock().unwrap().push(key.jwk());
        let i = vec![issuer(&s.url)];
        let t = now();
        let ok = |c: Value| verify(&i, &key.sign(&c), t);
        let (p, sub) = ok(claims(&s.url, t)).unwrap().unwrap();
        assert_eq!(sub, "spiffe://wicket.claude-box/t/t0/z/wicket-dev/a/dev1");
        assert_eq!((p.actor().as_str(), p.user.as_str(), p.role, p.no_merge, p.read_only), ("dev1", "alex", Role::Agent, true, false));
        assert_eq!((p.repos, p.push), (Some(vec!["wicket".into()]), Some(vec!["agent/*".into()])));
        // The second rule: a list of values, a reader.
        let mut c = claims(&s.url, t);
        c["zone"] = "wicket-review".into();
        let (p, _) = ok(c).unwrap().unwrap();
        assert!(p.read_only && p.role == Role::Reader);
        // No agent claim: the sub is the actor.
        let mut c = claims(&s.url, t);
        c.as_object_mut().unwrap().remove("agent");
        assert_eq!(ok(c).unwrap().unwrap().0.actor(), "spiffe://wicket.claude-box/t/t0/z/wicket-dev/a/dev1");
        // Whatever form the issuer gives it, but for a person's grant key.
        let as_sub = |sub: &str| {
            let mut c = claims(&s.url, t);
            c.as_object_mut().unwrap().remove("agent");
            c["sub"] = sub.into();
            ok(c)
        };
        for sub in ["repo:org/app:ref:refs/heads/main", "system:serviceaccount:ci:builder", "personal:x"] {
            assert_eq!(as_sub(sub).unwrap().unwrap().0.actor(), sub);
        }
        for sub in ["person:alex", "Person:alex", "person:"] {
            assert_eq!(as_sub(sub).unwrap_err().status, 403, "{sub}");
        }
        // Refusals, each saying which.
        let why = |c: Value, status: u16| {
            let e = ok(c).unwrap_err();
            assert_eq!(e.status, status, "{}", e.why);
            e.why
        };
        let mut c = claims(&s.url, t);
        c["zone"] = "elsewhere".into();
        assert!(why(c, 403).contains("no rule"));
        let mut c = claims(&s.url, t);
        c["aud"] = "other".into();
        assert!(why(c, 401).contains("audience"));
        let mut c = claims(&s.url, t);
        c["exp"] = (t - 3600).into();
        c["iat"] = (t - 4200).into();
        assert!(why(c, 401).contains("expired"));
        let mut c = claims(&s.url, t);
        c["exp"] = (t + 7200).into();
        assert!(why(c, 401).contains("lives longer"));
        let mut c = claims(&s.url, t);
        c["nbf"] = (t + 3600).into();
        assert!(why(c, 401).contains("not valid yet"));
        let mut c = claims(&s.url, t);
        c["iss"] = "https://evil.example".into();
        assert!(why(c, 401).contains("not trusted"));
        let mut c = claims(&s.url, t);
        c["agent"] = "runner.x".into();
        assert!(why(c, 403).contains("runner"));
        for n in ["mf-ci", "mf-queue"] {
            let mut c = claims(&s.url, t);
            c["agent"] = n.into();
            assert!(why(c, 403).contains(n));
        }
        // A signature by another key, under the same kid, and an alg that isn't accepted.
        let forged = TestKey::ed("k1").sign(&claims(&s.url, t));
        assert!(verify(&i, &forged, t).unwrap_err().why.contains("signature"));
        let none = key.sign_as("none", &claims(&s.url, t));
        assert!(verify(&i, &none, t).unwrap_err().why.contains("alg"));
        let hs = key.sign_as("HS256", &claims(&s.url, t));
        assert!(verify(&i, &hs, t).unwrap_err().why.contains("alg"));
        // An mf token is no JWT: not this module's.
        assert_eq!(verify(&i, "mf_abc", t), Ok(None));
    }

    #[test]
    fn a_rotated_key_is_picked_up_from_the_jwks_and_es256_works() {
        let s = serve();
        let old = TestKey::ec("old");
        s.keys.lock().unwrap().push(old.jwk());
        let i = vec![issuer(&s.url)];
        let t = now();
        assert!(verify(&i, &old.sign(&claims(&s.url, t)), t).unwrap().is_some(), "ES256 verifies");
        let fetched = s.fetches.load(std::sync::atomic::Ordering::SeqCst);
        verify(&i, &old.sign(&claims(&s.url, t)), t).unwrap();
        assert_eq!(s.fetches.load(std::sync::atomic::Ordering::SeqCst), fetched, "a known kid is served from the cache");
        // The issuer rotates: a new kid, and the old key gone.
        let new = TestKey::ed("new");
        *s.keys.lock().unwrap() = vec![new.jwk()];
        assert!(verify(&i, &new.sign(&claims(&s.url, t)), t).unwrap().is_some(), "an unknown kid refreshes the keys");
        assert!(verify(&i, &new.sign(&claims(&s.url, t)), t).is_ok());
    }

    #[test]
    fn the_refresh_floor_bounds_fetches_for_unknown_kids() {
        let s = serve();
        s.keys.lock().unwrap().push(TestKey::ed("k").jwk());
        let mut i = issuer(&s.url);
        i.jwks_min_refresh_s = 3600;
        let i = vec![i];
        let t = now();
        let stranger = TestKey::ed("stranger");
        for _ in 0..5 {
            assert!(verify(&i, &stranger.sign(&claims(&s.url, t)), t).is_err());
        }
        assert_eq!(s.fetches.load(std::sync::atomic::Ordering::SeqCst), 1, "unknown kids can't make mf fetch on every request");
    }

    #[test]
    fn a_rule_that_would_grant_everyone_or_owner_is_refused_at_load() {
        let bad = |rule: &str| {
            let i: Issuer = toml::from_str(&format!("issuer = \"https://i\"\naudience = \"mf\"\n[[rules]]\nuser = \"a\"\nrepos = [\"r\"]\n{rule}")).unwrap();
            check(&i).unwrap_err().to_string()
        };
        assert!(bad("match = {}").contains("empty match"));
        assert!(bad("match = { zone = \"z\" }\nread_repos = [\"a\", \"*\"]").contains("alone"));
        assert!(bad("match = { zone = \"z\" }\nrole = \"owner\"").contains("never grants owner"));
    }

    #[test]
    fn the_trust_root_is_https_or_local_and_a_rule_names_its_repos() {
        let load = |extra: &str, rule: &str| -> String {
            let i: Issuer = toml::from_str(&format!("issuer = \"https://i\"\naudience = \"mf\"\n{extra}\n[[rules]]\nmatch = {{ zone = \"z\" }}\nuser = \"a\"\n{rule}")).unwrap();
            check(&i).err().map(|e| e.to_string()).unwrap_or_default()
        };
        assert_eq!(load("", "repos = [\"r\"]"), "");
        assert_eq!(load("", "repos = [\"*\"]"), "");
        assert!(load("jwks_url = \"http://example.com/jwks\"", "repos = [\"r\"]").contains("over https"));
        assert!(load("jwks_url = \"http://127.0.0.1.evil.com/jwks\"", "repos = [\"r\"]").contains("over https"));
        assert!(load("jwks_url = \"http://localhost:1/jwks\"", "repos = [\"r\"]").is_empty());
        assert!(load("", "push = [\"agent/*\"]").contains("needs repos"));
        let i: Issuer = toml::from_str("issuer = \"http://example.com\"\naudience = \"mf\"").unwrap();
        assert!(check(&i).unwrap_err().to_string().contains("over https"));
    }

    #[test]
    fn a_discovery_document_pointing_the_jwks_at_plain_http_is_refused_at_fetch() {
        let idp = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", idp.server_addr().to_ip().unwrap().port());
        let base = url.clone();
        std::thread::spawn(move || {
            for req in idp.incoming_requests() {
                let _ = req.respond(tiny_http::Response::from_string(serde_json::json!({ "issuer": base, "jwks_uri": "http://example.com/jwks" }).to_string()));
            }
        });
        let e = fetch(&issuer(&url), None).unwrap_err();
        assert!(format!("{e:#}").contains("over https"), "{e:#}");
    }

    #[test]
    fn a_jwt_naming_an_actor_its_sub_does_not_end_in_does_not_link_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Root::new(tmp.path());
        root.ensure().unwrap();
        let p = |agent: &str| Principal { user: "alex".into(), role: Role::Agent, agent: Some(agent.into()), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        let linked = |c: &rusqlite::Connection, a: &str| crate::store::identity(c, a, crate::wake::WICKET).unwrap();
        record_identity(&root, &p("victim"), "spiffe://t/z/wicket-dev/a/dev1");
        let c = crate::store::open(&root.dir).unwrap();
        assert_eq!(linked(&c, "alex (victim)"), None);
        assert_eq!(linked(&c, "victim"), None);
        record_identity(&root, &p("dev1"), "spiffe://t/z/wicket-dev/a/dev1");
        assert!(linked(&c, &p("dev1").actor()).is_some());
    }

    #[test]
    fn an_id_token_takes_a_reviewers_name_only_as_its_registered_identity() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), ".mf/config.toml", "reviewers = [\"dev1\"]\n");
        let root = &f.forge.root;
        let s = serve();
        let key = TestKey::ed("k1");
        s.keys.lock().unwrap().push(key.jwk());
        let toml = format!("[[auth.oidc]]\nissuer = \"{}\"\naudience = \"mf\"\njwks_min_refresh_s = 0\n[[auth.oidc.rules]]\nmatch = {{ zone = \"wicket-dev\" }}\nuser = \"alex\"\nrepos = [\"r\"]\nno_merge = true\n", s.url);
        std::fs::write(&root.config, toml).unwrap();
        let t = now();
        let sub = "spiffe://wicket.claude-box/t/t0/z/wicket-dev/a/dev1";
        let tok = |agent: &str, sub: &str| {
            let mut c = claims(&s.url, t);
            c["agent"] = agent.into();
            c["sub"] = sub.into();
            key.sign(&c)
        };
        // Named like the reviewer, but no identity is registered for it: refused, and not linked.
        let e = authenticate(root, &tok("dev1", sub)).unwrap_err();
        assert!(e.status == 403 && e.why.contains("reviewer"), "{}", e.why);
        let c = crate::store::open(&root.dir).unwrap();
        assert_eq!(crate::store::identity(&c, "dev1", crate::wake::WICKET).unwrap(), None);
        // Registered to another identity: still refused.
        crate::store::identity_set(&c, "dev1", crate::wake::WICKET, "spiffe://wicket.claude-box/t/t0/z/wicket-dev/a/other").unwrap();
        assert!(authenticate(root, &tok("dev1", sub)).is_err());
        // Its own registered identity is accepted; another name is unaffected.
        crate::store::identity_set(&c, "dev1", crate::wake::WICKET, sub).unwrap();
        assert_eq!(authenticate(root, &tok("dev1", sub)).unwrap().unwrap().actor(), "dev1");
        assert!(authenticate(root, &tok("dev2", "spiffe://wicket.claude-box/t/t0/z/wicket-dev/a/dev2")).unwrap().is_some());
        // While a repo's file doesn't parse, agents sign in; what that links registers nothing.
        let linked = |a: &str| crate::store::identity(&c, a, crate::wake::WICKET).unwrap().is_some();
        let dev3 = tok("dev3", "spiffe://wicket.claude-box/t/t0/z/wicket-dev/a/dev3");
        f.commit_file("main", Some("main"), ".mf/config.toml", "reviewers = [\"dev3\"\n");
        assert!(authenticate(root, &dev3).unwrap().is_some() && linked("dev3"));
        f.commit_file("main", Some("main"), ".mf/config.toml", "reviewers = [\"dev3\"]\n");
        assert_eq!(authenticate(root, &dev3).unwrap_err().status, 403);
        f.commit_file("main", Some("main"), ".mf/config.toml", "");
        assert!(authenticate(root, &dev3).unwrap().is_some());
        // Named a reviewer after its first use: the same, until an owner registers it.
        f.commit_file("main", Some("main"), ".mf/config.toml", "reviewers = [\"dev2\"]\n");
        let (sub2, dev2) = ("spiffe://wicket.claude-box/t/t0/z/wicket-dev/a/dev2", tok("dev2", "spiffe://wicket.claude-box/t/t0/z/wicket-dev/a/dev2"));
        assert!(linked("dev2"));
        assert_eq!(authenticate(root, &dev2).unwrap_err().status, 403);
        crate::identity_api::add(root, &f.owner, &serde_json::json!({ "actor": "dev2", "provider": "wicket", "subject": sub2 })).unwrap();
        assert!(authenticate(root, &dev2).unwrap().is_some());
        // A first use never changes what is registered, to another subject or the same.
        for s in ["spiffe://t/z/x/a/dev2", sub2] {
            crate::store::identity_first_use(&c, "dev2", crate::wake::WICKET, s).unwrap();
            assert!(crate::store::identity_registered(&c, "dev2", crate::wake::WICKET, sub2).unwrap(), "{s}");
        }
        // What an older mf linked counts as registered, so an update locks no one out.
        c.execute("INSERT INTO identities (actor, provider, subject, added) VALUES ('old', 'wicket', 'spiffe://t/a/old', '')", []).unwrap();
        assert!(crate::store::identity_registered(&c, "old", crate::wake::WICKET, "spiffe://t/a/old").unwrap());
        // Repos, people or tokens that can't be read: only a 503, whoever it is.
        let dev4 = tok("dev4", "spiffe://wicket.claude-box/t/t0/z/wicket-dev/a/dev4");
        let (repos, aside) = (root.repos_dir(), root.dir.join("aside"));
        std::fs::rename(&repos, &aside).unwrap();
        assert_eq!(authenticate(root, &dev4).unwrap_err().status, 503);
        std::fs::rename(&aside, &repos).unwrap();
        for table in ["people", "tokens"] {
            c.execute_batch(&format!("ALTER TABLE {table} RENAME TO aside; CREATE TABLE {table} (x)")).unwrap();
            assert_eq!(authenticate(root, &dev4).unwrap_err().status, 503, "{table}");
            c.execute_batch(&format!("DROP TABLE {table}; ALTER TABLE aside RENAME TO {table}")).unwrap();
        }
        assert!(authenticate(root, &dev4).unwrap().is_some());
    }

    #[test]
    fn a_second_issuer_may_not_name_an_actor_the_first_named_nor_any_a_person() {
        // mf-spl.7.3: agents' grants are held by name, so one actor name belongs to one issuer.
        let f = crate::testfx::fx();
        let root = &f.forge.root;
        let (s1, s2) = (serve(), serve());
        let (k1, k2) = (TestKey::ed("k1"), TestKey::ed("k2"));
        s1.keys.lock().unwrap().push(k1.jwk());
        s2.keys.lock().unwrap().push(k2.jwk());
        let section = |url: &str| format!("[[auth.oidc]]\nissuer = \"{url}\"\naudience = \"mf\"\njwks_min_refresh_s = 0\n[[auth.oidc.rules]]\nmatch = {{ zone = \"wicket-dev\" }}\nuser = \"alex\"\nrepos = [\"r\"]\nno_merge = true\n");
        std::fs::write(&root.config, format!("{}{}", section(&s1.url), section(&s2.url))).unwrap();
        let t = now();
        let tok = |k: &TestKey, iss: &str, agent: &str| {
            let mut c = claims(iss, t);
            c["agent"] = agent.into();
            k.sign(&c)
        };
        assert!(authenticate(root, &tok(&k1, &s1.url, "dev7")).unwrap().is_some(), "the first issuer to name dev7");
        assert!(authenticate(root, &tok(&k1, &s1.url, "dev7")).unwrap().is_some(), "and again");
        let e = authenticate(root, &tok(&k2, &s2.url, "dev7")).unwrap_err();
        assert!(e.status == 403 && e.why.contains("names that agent"), "{}", e.why);
        assert!(authenticate(root, &tok(&k2, &s2.url, "dev8")).unwrap().is_some(), "its own names are its");
        // The guide's way to give a name to another issuer.
        crate::store::open(&root.dir).unwrap().execute("DELETE FROM oidc_actors WHERE actor = 'dev7'", []).unwrap();
        assert!(authenticate(root, &tok(&k2, &s2.url, "dev7")).unwrap().is_some(), "freed, it is the next issuer's");
        // A person with no token (a migrated passkey person, say) is still a person's name.
        crate::people::add(&crate::store::open(&root.dir).unwrap(), "pat", "t").unwrap();
        let e = authenticate(root, &tok(&k1, &s1.url, "pat")).unwrap_err();
        assert!(e.status == 403 && e.why.contains("is a person"), "{}", e.why);
    }
}
