//! Who is calling (mf-dlf.7): wicket's egress adds `Wicket-Caller` to a request to mf, a compact
//! JWS naming the calling agent (its spiffe id) and, if it has one, its session. mf records the
//! verified caller per branch (who pushed, who requested review, who reviewed) so a notice can go
//! to the session that asked for it, not to every session of a shared mf token.
//!
//! The header is attribution, never authorization: the mf token (or ID token) still decides what
//! a request may do. A missing, unsigned, forged, expired or misdirected header is ignored, and
//! the request goes on as it always did. Nothing here may refuse a request.
//!
//! Wicket's spec (wk-onc50.18, dev2 2026-12-18): the value is an *envelope*, header
//! `{alg: EdDSA, typ: wicket-caller+jwt, wid: <the run's identity JWS>}`, signed with the agent
//! instance's key (the identity's `cnf` key, which never leaves wicket's process), payload
//! `{aud, method, path, session?, iat, jti}`. mf checks, in order:
//!
//! 1. `wid` verifies against a configured issuer key (EdDSA, `typ: wicket-id+jwt`, `iat` not
//!    past now + 60 s, `exp` not past), which gives the identity's claims;
//! 2. the envelope's signature verifies with `claims.cnf.jwk.x`;
//! 3. `aud` is one of the names mf is served under, `method` and `path` (without the query) are
//!    the request's, and `|now - iat| <= 60 s`.
//!
//! The caller is then `claims.sub` (the agent's spiffe id, stable across hibernate and wake) and
//! the payload's `session` (1-32 of `[a-z0-9-]`). There is no `jti` dedupe, since the header only
//! says who: the `jti` is logged with the verified caller.
//!
//! mf.toml:
//! ```toml
//! [auth.caller]
//! aud = ["home1.local:20000", "forge.mf:8470"]   # the host:port names mf is served under
//! # skew_s = 60
//! [[auth.caller.jwks]]                           # wicket's issuer key(s), pasted from its JWKS
//! kty = "OKP"
//! crv = "Ed25519"
//! kid = "..."
//! x = "..."
//! ```

use crate::config::Root;
use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

/// A verified caller.
#[derive(Debug, Clone, PartialEq)]
pub struct Caller {
    /// The agent's spiffe id (`claims.sub`).
    pub principal: String,
    /// The session's name in its box; None for a box of one session.
    pub session: Option<String>,
    /// The run it called from, for the log.
    pub run: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The host:port names mf is served under: a header's `aud` must be one.
    pub aud: Vec<String>,
    /// Wicket's issuer key(s), as its JWKS publishes them.
    pub jwks: Vec<crate::oidc::Jwk>,
    #[serde(default = "d_skew")]
    pub skew_s: i64,
}

fn d_skew() -> i64 {
    60
}

/// `[auth.caller]` in mf.toml: None when it isn't configured (every header is then ignored).
pub fn load(root: &Root) -> Result<Option<Config>> {
    let Some(v) = crate::config::serve::optional_section(&root.config, "auth")? else { return Ok(None) };
    let Some(c) = v.get("caller") else { return Ok(None) };
    let c: Config = c.clone().try_into().with_context(|| format!("{}: [auth.caller]", root.config.display()))?;
    anyhow::ensure!(!c.aud.is_empty() && !c.jwks.is_empty(), "{}: [auth.caller] needs aud and at least one jwks key", root.config.display());
    Ok(Some(c))
}

/// Whether `s` is a session name wicket would give: 1-32 of `[a-z0-9-]`.
fn session_ok(s: &str) -> bool {
    (1..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn json(p: &str) -> Option<Value> {
    serde_json::from_slice(&B64.decode(p).ok()?).ok()
}

/// Verifies a `Wicket-Caller` header value for a request `method` `path` (no query) at `now`.
/// Err says why it is ignored, for the log.
pub fn verify(cfg: &Config, header: &str, method: &str, path: &str, now: i64) -> Result<Caller, String> {
    let parts: Vec<&str> = header.trim().split('.').collect();
    let [eh, ep, es] = parts[..] else { return Err("not a compact JWS".into()) };
    let (Some(env_h), Some(payload)) = (json(eh), json(ep)) else { return Err("the envelope's header or payload is not JSON".into()) };
    // wicket's CALLER_TYP (wicket_identity::sign_caller). Not a message's (`wicket-msg+jwt`): an agent's
    // signed message must never pass as a caller header, or anyone it wrote to could replay it here.
    if env_h["alg"] != "EdDSA" || env_h["typ"] != "wicket-caller+jwt" {
        return Err(format!("the envelope is {} / {}, not EdDSA / wicket-caller+jwt", env_h["alg"], env_h["typ"]));
    }
    // 1. The identity, signed by the issuer.
    let wid = env_h["wid"].as_str().ok_or("the envelope names no identity (wid)")?;
    let ip: Vec<&str> = wid.split('.').collect();
    let [ih, ic, is] = ip[..] else { return Err("the identity is not a compact JWS".into()) };
    let (Some(id_h), Some(claims)) = (json(ih), json(ic)) else { return Err("the identity's header or claims are not JSON".into()) };
    // wicket_identity::IDENTITY_TYP.
    if id_h["alg"] != "EdDSA" || id_h["typ"] != "wicket-id+jwt" {
        return Err(format!("the identity is {} / {}, not EdDSA / wicket-id+jwt", id_h["alg"], id_h["typ"]));
    }
    let sig = B64.decode(is).map_err(|_| "the identity's signature is not base64url")?;
    let signed = format!("{ih}.{ic}");
    let kid = id_h["kid"].as_str();
    let issued = cfg.jwks.iter().filter(|k| kid.is_none_or(|kid| k.kid.as_deref() == Some(kid))).any(|k| crate::oidc::verify_sig("EdDSA", k, signed.as_bytes(), &sig));
    if !issued {
        return Err("the identity is not signed by a configured issuer key".into());
    }
    let num = |v: &Value, k: &str| v[k].as_i64().or_else(|| v[k].as_f64().map(|f| f as i64));
    let (iat, exp) = (num(&claims, "iat").ok_or("the identity has no iat")?, num(&claims, "exp").ok_or("the identity has no exp")?);
    if iat > now + cfg.skew_s {
        return Err("the identity was issued in the future".into());
    }
    if exp < now {
        return Err("the identity has expired".into());
    }
    // 2. The envelope, signed by the identity's key.
    let x = claims["cnf"]["jwk"]["x"].as_str().ok_or("the identity has no cnf key")?;
    let agent_key = crate::oidc::Jwk::ed25519(x);
    let esig = B64.decode(es).map_err(|_| "the envelope's signature is not base64url")?;
    if !crate::oidc::verify_sig("EdDSA", &agent_key, format!("{eh}.{ep}").as_bytes(), &esig) {
        return Err("the envelope is not signed by the identity's key".into());
    }
    // 3. What it says about this request.
    let aud = payload["aud"].as_str().unwrap_or_default();
    if !cfg.aud.iter().any(|a| a == aud) {
        return Err(format!("aud {aud:?} is not a name this server is served under"));
    }
    if payload["method"].as_str() != Some(method) || payload["path"].as_str() != Some(path) {
        return Err(format!("it was signed for {} {}, not {method} {path}", payload["method"], payload["path"]));
    }
    let at = num(&payload, "iat").ok_or("the envelope has no iat")?;
    if (now - at).abs() > cfg.skew_s {
        return Err("the envelope's iat is out of the window".into());
    }
    let principal = claims["sub"].as_str().filter(|s| !s.is_empty() && !s.chars().any(char::is_control)).ok_or("the identity has no usable sub")?.to_string();
    let session = match payload.get("session") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if session_ok(s) => Some(s.clone()),
        Some(_) => return Err("the session is not a name of 1-32 of a-z, 0-9 and -".into()),
    };
    Ok(Caller { principal, session, run: claims["run"].as_str().map(str::to_string) })
}

thread_local! {
    /// The verified caller of the request this thread is serving, if any (mf-dlf.7): set by the
    /// server around a request, read where a push or a review event is recorded.
    static CURRENT: std::cell::RefCell<Option<Caller>> = const { std::cell::RefCell::new(None) };
}

/// The verified caller of the request being served on this thread.
pub fn current() -> Option<Caller> {
    CURRENT.with(|c| c.borrow().clone())
}

/// Serves under `caller` until the guard drops.
pub struct Serving(Option<Caller>);

pub fn serving(caller: Option<Caller>) -> Serving {
    Serving(CURRENT.with(|c| c.replace(caller)))
}

impl Drop for Serving {
    fn drop(&mut self) {
        CURRENT.with(|c| *c.borrow_mut() = self.0.take());
    }
}

/// mf.toml's `[auth.caller]` per config file, read again only when the file's mtime changes: wicket's
/// egress adds the header to every call, so a request must not parse mf.toml for it.
type Cached = (Option<SystemTime>, Option<Config>);
static CONFIGS: Mutex<Option<HashMap<PathBuf, Cached>>> = Mutex::new(None);

/// When a line was last logged, by what it said: a verified caller once per (principal, session) per
/// `LOG_EVERY`, and a refusal's reason once per reason, so a rotated issuer key is one line a few
/// minutes, not one per request.
static LOGGED: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
const LOG_EVERY: Duration = Duration::from_secs(300);

/// Logs `line` unless the same `key` was logged within LOG_EVERY; says whether it did.
fn log_once(key: String, line: impl FnOnce() -> String) -> bool {
    let mut g = LOGGED.lock().unwrap();
    let m = g.get_or_insert_with(HashMap::new);
    if m.get(&key).is_some_and(|t| t.elapsed() < LOG_EVERY) {
        return false;
    }
    if m.len() > 1000 {
        m.retain(|_, t| t.elapsed() < LOG_EVERY);
    }
    m.insert(key, Instant::now());
    eprintln!("{}", line());
    true
}

/// `load`, cached by the config file's mtime.
fn config_of(root: &Root) -> Result<Option<Config>> {
    let mtime = std::fs::metadata(&root.config).and_then(|m| m.modified()).ok();
    let mut g = CONFIGS.lock().unwrap();
    let m = g.get_or_insert_with(HashMap::new);
    if let Some((at, cfg)) = m.get(&root.config)
        && *at == mtime
        && mtime.is_some()
    {
        return Ok(cfg.clone());
    }
    let cfg = load(root)?;
    m.insert(root.config.clone(), (mtime, cfg.clone()));
    Ok(cfg)
}

/// The verified caller of a request from its `Wicket-Caller` header, if the server is configured
/// for them and the header is good. A bad one is logged (once in a while) and ignored.
pub fn from_header(root: &Root, header: Option<&str>, method: &str, path: &str) -> Option<Caller> {
    let header = header?;
    let cfg = match config_of(root) {
        Ok(Some(c)) => c,
        Ok(None) => return None,
        Err(e) => {
            log_once("broken".into(), || format!("mf: [auth.caller] is broken, so Wicket-Caller headers are ignored: {e:#}"));
            return None;
        }
    };
    match verify(&cfg, header, method, path, chrono::Utc::now().timestamp()) {
        Ok(c) => {
            log_once(format!("ok {} {:?}", c.principal, c.session), || format!("mf: caller {} session {} run {} (jti {})", c.principal, c.session.as_deref().unwrap_or("-"), c.run.as_deref().unwrap_or("-"), jti_of(header)));
            Some(c)
        }
        Err(why) => {
            log_once(format!("no {why}"), || format!("mf: ignoring Wicket-Caller on {method} {path}: {why}"));
            None
        }
    }
}

fn jti_of(header: &str) -> String {
    header.split('.').nth(1).and_then(json).and_then(|p| p["jti"].as_str().map(str::to_string)).unwrap_or_default()
}

#[cfg(test)]
mod tests;
