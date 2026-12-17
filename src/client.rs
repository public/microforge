//! The `mf` client commands: thin calls to the HTTP API. Human text by
//! default, the API's JSON with `--json`.
//!
//! The transport is here; the commands that change on their own live in
//! submodules: `queue` (queue, merge and waiting), `packages`, `reviews`,
//! `tags`, `tokens` (tokens, identities, passkeys, repos and the audit log) and
//! `watch` (branch event streams).

use anyhow::{Context, Result};
use serde_json::Value;
use std::time::Duration;

mod packages;
pub(crate) mod queue;
mod reviews;
mod tags;
mod tokens;
mod watch;

pub use queue::PRIME_PATH;

pub struct Client {
    pub url: String,
    pub token: Option<String>,
    pub json: bool,
}

/// An API call that came back with an error status.
#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub body: Value,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = self.body.get("error").and_then(Value::as_str).unwrap_or("request failed");
        write!(f, "{msg} (HTTP {})", self.status)?;
        if let Some(rs) = self.body.get("reasons").and_then(Value::as_array) {
            for r in rs {
                write!(f, "\n  - {}", r.as_str().unwrap_or_default())?;
            }
        }
        Ok(())
    }
}
impl std::error::Error for ApiError {}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl Client {
    fn call(&self, method: &str, path: &str, body: Option<Value>) -> Result<ureq::Response> {
        let req = agent(&self.url).request(method, &format!("{}{path}", self.url.trim_end_matches('/')))
            .set_auth(self.token.as_deref())
            .timeout(Duration::from_secs(60));
        let res = match body {
            Some(b) => req.send_json(b),
            None => req.call(),
        };
        match res {
            Ok(r) => Ok(r),
            Err(ureq::Error::Status(status, r)) => {
                let body = r.into_json().unwrap_or(Value::Null);
                Err(ApiError { status, body }.into())
            }
            Err(e) => Err(e).with_context(|| format!("talking to {}", self.url)),
        }
    }

    fn get(&self, path: &str) -> Result<Value> {
        Ok(self.call("GET", path, None)?.into_json()?)
    }

    pub(crate) fn post(&self, path: &str, body: Value) -> Result<Value> {
        Ok(self.call("POST", path, Some(body))?.into_json()?)
    }

    /// A raw body (a log chunk, a tarball) to `path`, with this client's token: its JSON answer.
    pub(crate) fn send_raw(&self, method: &str, path: &str, body: impl std::io::Read) -> Result<Value> {
        let req = agent(&self.url).request(method, &format!("{}{path}", self.url.trim_end_matches('/'))).set_auth(self.token.as_deref()).timeout(Duration::from_secs(600));
        match req.send(body) {
            Ok(r) => Ok(r.into_json()?),
            Err(ureq::Error::Status(status, r)) => Err(ApiError { status, body: r.into_json().unwrap_or(Value::Null) }.into()),
            Err(e) => Err(e).with_context(|| format!("talking to {}", self.url)),
        }
    }

    fn print(&self, v: &Value, human: impl FnOnce(&Value) -> String) {
        if self.json {
            println!("{}", serde_json::to_string_pretty(v).unwrap());
        } else {
            println!("{}", human(v));
        }
    }
}

/// Where a client command's token comes from (mf-i0f.2, mf-7b2.2): MF_TOKEN, else the file
/// MF_TOKEN_FILE names, else none at all when MF_TOKEN_INJECTED=1 (in a wicket box whose egress
/// adds the Authorization header, so the box never holds the token).
pub fn token_from_env() -> Result<Option<String>> {
    token_from(|k| std::env::var_os(k))
}

/// As token_from_env, from the variables `var` gives.
fn token_from(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Result<Option<String>> {
    if let Some(t) = var("MF_TOKEN").and_then(|t| t.into_string().ok())
        && !t.trim().is_empty()
    {
        return Ok(Some(t.trim().to_string()));
    }
    if let Some(f) = var("MF_TOKEN_FILE") {
        let t = std::fs::read_to_string(&f).with_context(|| format!("reading MF_TOKEN_FILE ({})", std::path::Path::new(&f).display()))?;
        if t.trim().is_empty() {
            anyhow::bail!("MF_TOKEN_FILE ({}) is empty", std::path::Path::new(&f).display());
        }
        return Ok(Some(t.trim().to_string()));
    }
    if var("MF_TOKEN_INJECTED").is_some_and(|v| v == "1") {
        return Ok(None);
    }
    anyhow::bail!("no microforge token: looked at MF_TOKEN, then MF_TOKEN_FILE (neither is set); in a box whose egress adds it, set MF_TOKEN_INJECTED=1")
}

/// `Authorization: Bearer <token>`, or nothing when the token is added on the way (MF_TOKEN_INJECTED).
trait SetAuth {
    fn set_auth(self, token: Option<&str>) -> Self;
}

impl SetAuth for ureq::Request {
    fn set_auth(self, token: Option<&str>) -> Self {
        match token {
            Some(t) => self.set("Authorization", &format!("Bearer {t}")),
            None => self,
        }
    }
}

/// Whether `url`'s host is this machine: never through a proxy (ureq 2 has no NO_PROXY).
fn is_loopback(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let host = rest.split(['/', '?']).next().unwrap_or("");
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let host = if let Some(h) = host.strip_prefix('[') { h.split(']').next().unwrap_or("") } else { host.split(':').next().unwrap_or("") };
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|a| a.is_loopback())
}

/// The proxy the environment names for `url`'s scheme, as host:port.
fn proxy_for(url: &str) -> Option<String> {
    let names: &[&str] = if url.starts_with("https://") {
        &["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
    } else {
        &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
    };
    let v = names.iter().find_map(|n| std::env::var(n).ok().filter(|v| !v.trim().is_empty()))?;
    let rest = v.trim().split_once("://").map_or(v.trim(), |(_, r)| r);
    let hostport = rest.split('/').next()?.rsplit_once('@').map_or(rest.split('/').next()?, |(_, h)| h);
    Some(if hostport.contains(':') { hostport.to_string() } else { format!("{hostport}:80") })
}

/// `url`'s host:port, the port its scheme's when it names none.
fn netloc(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    let host = rest.split(['/', '?']).next().unwrap_or("");
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let has_port = if host.starts_with('[') { host.contains("]:") } else { host.contains(':') };
    if has_port { host.to_string() } else { format!("{host}:{}", if scheme == "https" { 443 } else { 80 }) }
}

/// A loopback listener whose every connection is a CONNECT tunnel to `target` through `proxy`
/// (mf-7b2.2). ureq 2, given a proxy, sends its request inside the tunnel in absolute form
/// (`GET https://host:port/path`), which wicket's inspecting egress refused (it compared the
/// URL's host:port with a tunnel target it holds without the port); so ureq instead connects
/// here, believing this is the server, and sends the usual origin form; the tunnel does the
/// CONNECT. TLS and the request are ureq's own, end to end.
fn tunnel(proxy: String, target: String) -> std::io::Result<std::net::SocketAddr> {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    let local = l.local_addr()?;
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let (proxy, target) = (proxy.clone(), target.clone());
            std::thread::spawn(move || {
                let open = || -> std::io::Result<std::net::TcpStream> {
                    let mut up = std::net::TcpStream::connect(&proxy)?;
                    write!(up, "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n")?;
                    // The proxy's answer, up to the blank line, a byte at a time so nothing after it is eaten.
                    let mut head = Vec::new();
                    let mut b = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if up.read(&mut b)? == 0 || head.len() > 16 * 1024 {
                            return Err(std::io::Error::other("the proxy closed before answering CONNECT"));
                        }
                        head.push(b[0]);
                    }
                    let status = String::from_utf8_lossy(&head).lines().next().unwrap_or("").to_string();
                    if status.split_whitespace().nth(1) != Some("200") {
                        return Err(std::io::Error::other(format!("the proxy refused CONNECT {target}: {status}")));
                    }
                    Ok(up)
                };
                let up = match open() {
                    Ok(u) => u,
                    Err(e) => {
                        eprintln!("mf: {e}");
                        return;
                    }
                };
                let (mut a, mut b) = (c, up);
                let (Ok(mut a2), Ok(mut b2)) = (a.try_clone(), b.try_clone()) else { return };
                let t = std::thread::spawn(move || {
                    std::io::copy(&mut a2, &mut b2).ok();
                    b2.shutdown(std::net::Shutdown::Write).ok();
                });
                std::io::copy(&mut b, &mut a).ok();
                a.shutdown(std::net::Shutdown::Write).ok();
                t.join().ok();
            });
        }
    });
    Ok(local)
}

/// The HTTP agent every client command uses. With `MF_CA_FILE` set (a PEM
/// file), it trusts exactly the certificates in it, e.g. mf's self-signed
/// certificate for home1.local; otherwise the usual public roots.
pub(crate) fn agent(url: &str) -> &'static ureq::Agent {
    static PROXIED: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    static DIRECT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    // Through the proxy the environment names (HTTPS_PROXY, HTTP_PROXY), as a wicket box reaches
    // mf only through its egress proxy (mf-7b2.2), by a CONNECT tunnel of our own; never for a
    // server on this machine's loopback. A process talks to one server, so one tunnel will do.
    let direct = is_loopback(url);
    let cell = if direct { &DIRECT } else { &PROXIED };
    cell.get_or_init(|| {
        let mut b = ureq::AgentBuilder::new();
        if let (false, Some(proxy)) = (direct, proxy_for(url)) {
            let target = netloc(url);
            match tunnel(proxy, target.clone()) {
                Ok(local) => {
                    b = b.resolver(move |netloc: &str| -> std::io::Result<Vec<std::net::SocketAddr>> {
                        if netloc == target {
                            Ok(vec![local])
                        } else {
                            std::net::ToSocketAddrs::to_socket_addrs(netloc).map(|a| a.collect())
                        }
                    });
                }
                Err(e) => eprintln!("mf: a tunnel through the proxy: {e}"),
            }
        }
        let Some(path) = std::env::var_os("MF_CA_FILE") else { return b.build() };
        match pinned_roots(std::path::Path::new(&path)) {
            Ok(roots) => {
                let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
                let cfg = rustls::ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .expect("rustls' default protocol versions")
                    .with_root_certificates(roots)
                    .with_no_client_auth();
                b.tls_config(std::sync::Arc::new(cfg)).build()
            }
            Err(e) => {
                eprintln!("mf: MF_CA_FILE: {e:#}");
                std::process::exit(1)
            }
        }
    })
}

fn pinned_roots(path: &std::path::Path) -> anyhow::Result<rustls::RootCertStore> {
    use rustls::pki_types::{CertificateDer, pem::PemObject};
    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_file_iter(path).with_context(|| format!("reading {}", path.display()))? {
        roots.add(c.with_context(|| format!("parsing {}", path.display()))?)?;
    }
    if roots.is_empty() {
        anyhow::bail!("{}: no certificate in it", path.display());
    }
    Ok(roots)
}

fn origin_url() -> Option<String> {
    let out = std::process::Command::new("git").args(["remote", "get-url", "origin"]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The server from this directory's `origin` remote, if it is an mf remote
/// (`http(s)://host[:port][/prefix]/git/<name>.git`): everything before `/git/`.
pub fn url_from_origin() -> Option<String> {
    server_of(&origin_url()?)
}

/// The server and repo an mf remote names, when it is one: `mf setup` asks that repo's LFS
/// endpoint at the server the clone's origin names.
pub(crate) fn mf_remote(remote: &str) -> Option<(String, String)> {
    let server = server_of(remote)?;
    let repo = remote.trim().trim_end_matches('/').rsplit_once("/git/")?.1.strip_suffix(".git")?;
    Some((server, repo.to_string()))
}

/// The server part of an mf git URL, without any user or token in it.
fn server_of(remote: &str) -> Option<String> {
    let (scheme, rest) = remote.split_once("://")?;
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let i = rest.rfind("/git/")?;
    let (host, path) = (&rest[..i], &rest[i + 5..]);
    if host.is_empty() || !path.trim_end_matches('/').ends_with(".git") || path.trim_end_matches('/').contains('/') {
        return None;
    }
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    Some(format!("{scheme}://{host}"))
}

/// The repo name from this directory's `origin` remote (`.../<name>.git`).
pub fn repo_from_origin() -> Option<String> {
    let out = std::process::Command::new("git").args(["remote", "get-url", "origin"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8(out.stdout).ok()?;
    let last = url.trim().trim_end_matches('/').rsplit('/').next()?;
    Some(last.strip_suffix(".git").unwrap_or(last).to_string())
}

#[cfg(test)]
mod loopback_tests {
    #[test]
    fn loopback_hosts_skip_the_proxy() {
        for u in ["http://127.0.0.1:8470", "http://localhost:1/x", "https://[::1]:443/git", "http://u:p@127.0.0.2:9"] {
            assert!(super::is_loopback(u), "{u}");
        }
        for u in ["https://home1.local:20000", "http://mf.invalid:8470", "https://192.168.68.62:20000"] {
            assert!(!super::is_loopback(u), "{u}");
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use super::reviews::whoami_text;
    use super::tokens::tokens_text;
    use super::*;
    use crate::config::{NewToken, Role, Root};
    use crate::forge::Forge;

    /// The split itself (mf-55v): the transport stays in client.rs, and the commands that change
    /// separately are in their own files, so a change to packages needs none of the queue code read.
    #[test]
    fn the_client_is_split_into_the_groups_that_change_separately() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let base = std::fs::read_to_string(dir.join("src/client.rs")).unwrap();
        let base = base.split("#[cfg(test)]").next().unwrap();
        for (file, moved) in [
            ("queue.rs", &["fn status(", "fn queue(", "fn wait(", "fn ci_run(", "fn merge(", "fn merge_queue(", "fn request_review(", "fn prime(", "fn queue_by_state("][..]),
            ("packages.rs", &["fn package_upload(", "fn package_list(", "fn commit("][..]),
            ("reviews.rs", &["fn whoami(", "fn review_show(", "fn review(", "fn approve(", "fn review_threads("][..]),
            ("tags.rs", &["fn tag_create(", "fn tag_list("][..]),
            ("tokens.rs", &["fn token_add(", "fn token_list(", "fn token_revoke("][..]),
        ] {
            let text = std::fs::read_to_string(dir.join("src/client").join(file)).unwrap();
            let prod = text.split("#[cfg(test)]").next().unwrap();
            for f in moved {
                assert!(!base.contains(f), "{f} left the base for {file}");
                assert!(prod.contains(f), "{file} holds {f}");
            }
        }
        for kept in ["fn call(", "fn set_auth", "fn tunnel(", "fn token_from_env("] {
            assert!(base.contains(kept), "the transport keeps {kept}");
        }
        // And no doc comment is left stranded: every `///` line is followed directly by code
        // or another doc line, never a blank line (mf-55v review: the split duplicated doc blocks).
        for file in ["src/client.rs", "src/client/queue.rs", "src/client/packages.rs", "src/client/reviews.rs", "src/client/tags.rs", "src/client/tokens.rs", "src/client/watch.rs"] {
            let text = std::fs::read_to_string(dir.join(file)).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            for (i, line) in lines.iter().enumerate() {
                if line.trim_start().starts_with("///") {
                    assert!(
                        i + 1 < lines.len() && !lines[i + 1].trim().is_empty(),
                        "{file}:{}: a doc comment is followed by a blank line: {line:?}",
                        i + 1
                    );
                }
            }
        }
    }

    #[test]
    fn the_server_comes_from_an_mf_remote() {
        assert_eq!(server_of("http://127.0.0.1:8470/git/microforge.git").as_deref(), Some("http://127.0.0.1:8470"));
        assert_eq!(server_of("https://forge.example/mf/git/wicket.git/").as_deref(), Some("https://forge.example/mf"));
        // Credentials in a URL never reach the client's URL.
        assert_eq!(server_of("http://agent:tok@10.0.0.2:20000/git/x.git").as_deref(), Some("http://10.0.0.2:20000"));
        for not_mf in ["git@github.com:o/r.git", "https://github.com/o/r.git", "ssh://h/git/r.git", "http://h/git/a/b.git", "http:///git/r.git"] {
            assert_eq!(server_of(not_mf), None, "{not_mf}");
        }
    }

    /// A data root with alex's owner token in it: the root's directory, the root, and the token.
    fn root_with_owner() -> (tempfile::TempDir, Root, String) {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        let owner = root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        (d, root, owner)
    }

    fn as_token(url: &str, t: &str) -> Client {
        Client { url: url.to_string(), token: Some(t.to_string()), json: false }
    }

    #[test]
    fn whoami_names_the_person_and_role() {
        let (_d, root, owner) = root_with_owner();
        let agent = root.add_token("alex", Role::Agent, &NewToken::default()).unwrap();
        let url = crate::server::serve_here(Forge::new(root));
        // Every token may do everything (mf-8n4); whoami names who it acts as.
        let a = whoami_text(&as_token(&url, &agent).whoami_json().unwrap());
        assert_eq!(a.lines().next(), Some("alex"), "{a}");
        assert!(a.contains("merge on green CI"), "{a}");
        let o = whoami_text(&as_token(&url, &owner).whoami_json().unwrap());
        assert_eq!(o.lines().next(), Some("alex"), "{o}");
        let v = as_token(&url, &agent).whoami_json().unwrap();
        assert_eq!((v["user"].as_str(), v["role"].as_str()), (Some("alex"), Some("agent")));
        // Only a named agent's token expires by default (mf-8n4); this one names none.
        assert!(v.get("expires").is_none_or(|e| e.is_null()) && v.get("repos").is_none(), "no expiry, every repo: {v}");
        assert!(as_token(&url, "mf_wrong").whoami_json().is_err(), "whoami with a bad token");
    }

    #[test]
    fn the_client_finds_its_token_in_mf_token_then_mf_token_file_or_is_told_it_is_injected() {
        let (d, root, tok) = root_with_owner();
        let url = crate::server::serve_here(Forge::new(root));
        let from = |env: &[(&str, &str)]| token_from(|k| env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.into()));
        let whoami = |token: Option<String>| Client { url: url.clone(), token, json: false }.whoami_json();
        let file = d.path().join("token");
        std::fs::write(&file, format!("{tok}\n")).unwrap();
        let file = file.to_str().unwrap();
        assert!(whoami_text(&whoami(from(&[("MF_TOKEN_FILE", file)]).unwrap()).unwrap()).starts_with("alex"));
        // MF_TOKEN wins over the file.
        let t = from(&[("MF_TOKEN", "mf_wrong"), ("MF_TOKEN_FILE", file)]).unwrap();
        assert_eq!(t.as_deref(), Some("mf_wrong"));
        assert!(whoami(t).is_err(), "MF_TOKEN before MF_TOKEN_FILE");
        // Neither: it says where it looked.
        let e = format!("{:#}", from(&[]).unwrap_err());
        assert!(e.contains("looked at MF_TOKEN, then MF_TOKEN_FILE"), "{e}");
        // Injected: no Authorization header leaves the client, so this server (with nothing in between) refuses it.
        let t = from(&[("MF_TOKEN_INJECTED", "1")]).unwrap();
        assert_eq!(t, None);
        let e = format!("{:#}", whoami(t).unwrap_err());
        assert!(e.contains("401"), "{e}");
    }

    #[test]
    fn tokens_are_minted_over_the_api_no_wider_than_the_minting_one() {
        let (_d, root, owner) = root_with_owner();
        let log = root.audit_path();
        let url = crate::server::serve_here(Forge::new(root));
        let o = as_token(&url, &owner);
        o.repo_create("wicket").unwrap();
        o.repo_create("microforge").unwrap();
        // mf token add with no --root mints over the API: the token alone on stdout, for a pipe.
        let scoped = o.token_add(None, "builder", &["wicket".into()], &[], "2d", false, &[], false).unwrap()["token"].as_str().unwrap().to_string();
        assert!(scoped.starts_with("mf_") && !scoped.contains(' '));
        let s = as_token(&url, &scoped);
        let v = s.whoami_json().unwrap();
        assert_eq!((v["user"].as_str(), v["agent"].as_str()), (Some("alex"), Some("builder")), "{v}");
        assert!(v["expires"].as_str().is_some(), "{v}");
        // It reaches its repo and no other.
        s.queue(Some("wicket"), false, false, false).unwrap();
        assert!(s.queue(Some("microforge"), false, false, false).is_err(), "a repo outside the scoped token's");
        // It mints nothing wider than itself: other repos, a later or no expiry, another person, no agent.
        let refused = |r: Result<Value>, why: &str| {
            let e = format!("{:#}", r.unwrap_err());
            assert!(e.contains(why), "expected {why:?} in: {e}");
        };
        refused(s.token_add(None, "x", &["microforge".into()], &[], "1h", false, &[], false), "may not use the repo");
        refused(s.token_add(None, "x", &[], &[], "30d", false, &[], false), "must expire by then");
        refused(s.token_add(None, "x", &[], &[], "never", false, &[], false), "never does");
        refused(s.token_add(Some("bob"), "x", &[], &[], "1h", false, &[], false), "only for alex");
        // The CLI asks for --agent before it calls (e2e); the API refuses a mint without one too.
        refused(o.post("/api/tokens", json!({ "expires": "1h" })), "an agent name is required");
        // Narrower is fine, and inherits its repos.
        let narrower = s.token_add(None, "helper", &[], &[], "1h", false, &[], false).unwrap()["token"].as_str().unwrap().to_string();
        let v = as_token(&url, &narrower).whoami_json().unwrap();
        assert_eq!(v["repos"], json!(["wicket"]), "{v}");
        // List shows this person's tokens, with no secrets; revoke removes one, which then stops working.
        let tokens = o.get("/api/tokens").unwrap();
        let listed = tokens_text(&tokens);
        assert!(listed.contains("builder for alex") && listed.contains("helper for alex") && !listed.contains(&narrower), "{listed}");
        let id = tokens.as_array().unwrap().iter().find(|t| t["agent"] == "helper").unwrap()["id"].as_str().unwrap().to_string();
        s.token_revoke(&id).unwrap();
        assert!(as_token(&url, &narrower).whoami_json().is_err(), "a revoked token");
        // The token log names who minted and revoked over the API, and still verifies.
        let log = std::fs::read_to_string(log).unwrap();
        assert!(log.contains("\"via\":\"api\"") && log.contains("token_revoke"), "{log}");
        crate::audit::verify_lines(&log, None).unwrap();
    }
}
