//! The `mf` client commands: thin calls to the HTTP API. Human text by
//! default, the API's JSON with `--json`.
//!
//! The transport is here; the commands that change on their own live in
//! submodules: `queue` (queue, merge and waiting), `packages`, `reviews`,
//! `tags`, `tokens` (tokens, identities, passkeys, repos and the audit log) and
//! `watch` (branch event streams).

use anyhow::{Context, Result};
use serde_json::Value;
use std::time::{Duration, Instant};

mod archive;
mod backup;
mod packages;
pub(crate) mod queue;
mod reviews;
mod tags;
pub(crate) mod tokens;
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
        self.call_with_timeout(method, path, body, Duration::from_secs(60))
    }

    fn call_with_timeout(&self, method: &str, path: &str, body: Option<Value>, timeout: Duration) -> Result<ureq::Response> {
        let req = agent(&self.url).request(method, &format!("{}{path}", self.url.trim_end_matches('/')))
            .set_auth(self.token.as_deref())
            .timeout(timeout);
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

    /// A GET that may take longer than the ordinary minute (an archive list over a big repository).
    fn get_long(&self, path: &str) -> Result<Value> {
        Ok(self.call_with_timeout("GET", path, None, Duration::from_secs(600))?.into_json()?)
    }

    /// A GET for a waiter (`mf wait`, `mf ci wait`; mf-27p1): a failure that is mf away or
    /// restarting (a deploy: connection refused or reset, 502, 503, 504) is retried, each pause
    /// doubling from BACKOFF_FIRST to BACKOFF_MAX, until it has failed so for `p.within` in a
    /// row, or until the wait's own deadline (`p.until`), whichever is first; it says so on stderr
    /// once per wait. Anything else (401, 403, 404, ...) ends it at once.
    pub(crate) fn get_patiently(&self, path: &str, p: &mut Patience) -> Result<Value> {
        let mut pause = BACKOFF_FIRST;
        loop {
            match self.get(path) {
                Ok(v) => {
                    p.failing_since = None;
                    return Ok(v);
                }
                Err(e) if transient(&e) => {
                    let since = *p.failing_since.get_or_insert_with(Instant::now);
                    let left = p.within.saturating_sub(since.elapsed());
                    if left.is_zero() {
                        return Err(e.context(format!("{} kept failing for {}s", self.url, p.within.as_secs())));
                    }
                    let left = match p.until {
                        Some(end) if end.saturating_duration_since(Instant::now()).is_zero() => {
                            return Err(e.context(format!("{} kept failing until the wait's --timeout", self.url)));
                        }
                        Some(end) => left.min(end.saturating_duration_since(Instant::now())),
                        None => left,
                    };
                    if !p.said {
                        p.said = true;
                        eprintln!("mf: {e:#}: retrying for up to {}s (mf restarts during a deploy)", p.within.as_secs());
                    }
                    std::thread::sleep(pause.min(left));
                    pause = (pause * 2).min(BACKOFF_MAX);
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub(crate) fn post(&self, path: &str, body: Value) -> Result<Value> {
        Ok(self.call("POST", path, Some(body))?.into_json()?)
    }

    /// A POST that may take longer than the ordinary minute (archiving a long `--in-main` list).
    fn post_long(&self, path: &str, body: Value) -> Result<Value> {
        Ok(self.call_with_timeout("POST", path, Some(body), Duration::from_secs(600))?.into_json()?)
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

/// How long a waiter keeps retrying mf while it is away (mf-27p1): longer than a deploy's restart.
pub(crate) const PATIENCE: Duration = if cfg!(test) { Duration::from_secs(3) } else { Duration::from_secs(600) };
const BACKOFF_FIRST: Duration = if cfg!(test) { Duration::from_millis(50) } else { Duration::from_secs(1) };
const BACKOFF_MAX: Duration = if cfg!(test) { Duration::from_millis(400) } else { Duration::from_secs(15) };

/// A waiter's retrying, across its requests: since when they have failed, and whether it said so.
#[derive(Debug)]
pub(crate) struct Patience {
    pub within: Duration,
    /// The wait's own deadline (its --timeout): no retrying past it.
    until: Option<Instant>,
    failing_since: Option<Instant>,
    said: bool,
}

impl Patience {
    pub(crate) fn new(within: Duration) -> Patience {
        Patience { within, until: None, failing_since: None, said: false }
    }

    /// Retrying stops at `deadline` too (the wait's --timeout), even within `within`.
    pub(crate) fn until(mut self, deadline: Instant) -> Patience {
        self.until = Some(deadline);
        self
    }
}

/// Whether an error from a call is mf away or restarting, which a waiter outlasts (mf-27p1): a
/// gateway's 502/503/504, or the connection refused, reset or cut off.
pub(crate) fn transient(e: &anyhow::Error) -> bool {
    if let Some(a) = e.downcast_ref::<ApiError>() {
        return matches!(a.status, 502..=504);
    }
    if let Some(ureq::Error::Transport(t)) = e.downcast_ref::<ureq::Error>() {
        return matches!(t.kind(), ureq::ErrorKind::ConnectionFailed | ureq::ErrorKind::Io | ureq::ErrorKind::ProxyConnect);
    }
    // The answer's body cut off part way (into_json's own read).
    e.downcast_ref::<std::io::Error>().is_some_and(|io| {
        use std::io::ErrorKind::*;
        matches!(io.kind(), ConnectionReset | ConnectionAborted | ConnectionRefused | BrokenPipe | UnexpectedEof | TimedOut)
    })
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

/// A URL's lower-case host and effective port (80/443 when omitted).
fn url_host_port(url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = if let Some(after) = authority.strip_prefix('[') {
        let (h, tail) = after.split_once(']')?;
        let p = match tail {
            "" => None,
            tail => Some(tail.strip_prefix(':')?.parse::<u16>().ok()?),
        };
        (h, p)
    } else if authority.matches(':').count() == 1 {
        let (h, p) = authority.split_once(':')?;
        (h, Some(p.parse::<u16>().ok()?))
    } else {
        (authority, None)
    };
    if host.is_empty() {
        return None;
    }
    let port = match port {
        Some(p) => p,
        None => match scheme.to_ascii_lowercase().as_str() {
            "http" => 80,
            "https" => 443,
            _ => return None,
        },
    };
    Some((host.to_ascii_lowercase(), port))
}

/// Split one `NO_PROXY` entry into its host part and optional port. Bracketed IPv6 may carry a
/// port; an unbracketed IPv6 literal has none.
fn no_proxy_entry(entry: &str) -> Option<(String, Option<u16>)> {
    let entry = entry.trim();
    if let Some(after) = entry.strip_prefix('[') {
        let (host, tail) = after.split_once(']')?;
        if host.is_empty() {
            return None;
        }
        let port = match tail {
            "" => None,
            tail => Some(tail.strip_prefix(':')?.parse::<u16>().ok()?),
        };
        return Some((host.to_string(), port));
    }
    match entry.matches(':').count() {
        0 if !entry.is_empty() => Some((entry.to_string(), None)),
        1 => {
            let (host, port) = entry.rsplit_once(':')?;
            if host.is_empty() {
                return None;
            }
            Some((host.to_string(), Some(port.parse::<u16>().ok()?)))
        }
        0 => None,
        _ => Some((entry.to_string(), None)),
    }
}

/// Whether a `NO_PROXY`/`no_proxy` value names `host` (and `port` when the entry has one).
/// Entries are comma-separated; blanks and case are ignored. A domain matches the host and
/// everything below it (a leading dot means the same), an IP matches only itself, a port limits
/// the entry to that port, and `*` matches every host.
fn no_proxy_matches(no_proxy: &str, host: &str, port: u16) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']').trim_end_matches('.').to_ascii_lowercase();
    for raw in no_proxy.split(',') {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        if raw == "*" {
            return true;
        }
        let Some((entry_host, entry_port)) = no_proxy_entry(raw) else { continue };
        if let Some(p) = entry_port
            && p != port
        {
            continue;
        }
        let base = entry_host.trim_matches('.').to_ascii_lowercase();
        if base.is_empty() {
            continue;
        }
        if base == "*" {
            return true;
        }
        if host == base {
            return true;
        }
        if base.parse::<std::net::IpAddr>().is_err() && host.ends_with(&format!(".{base}")) {
            return true;
        }
    }
    false
}

/// `no_proxy` wins over `NO_PROXY`, as in curl.
fn no_proxy_from(var: impl Fn(&str) -> Option<String>) -> Option<String> {
    var("no_proxy").or_else(|| var("NO_PROXY"))
}

fn no_proxy_env() -> Option<String> {
    no_proxy_from(|k| std::env::var(k).ok())
}

/// Whether `url`'s host is this machine: never through a proxy.
fn is_loopback(url: &str) -> bool {
    let Some((host, _)) = url_host_port(url) else { return false };
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|a| a.is_loopback())
}

/// Whether the environment's `NO_PROXY`/`no_proxy` names this URL's server.
fn no_proxy_bypasses(url: &str) -> bool {
    let Some((host, port)) = url_host_port(url) else { return false };
    no_proxy_env().is_some_and(|v| no_proxy_matches(&v, &host, port))
}

/// The HTTP agent every client command uses. With `MF_CA_FILE` set (a PEM
/// file), it trusts exactly the certificates in it, e.g. mf's self-signed
/// certificate for home1.local; otherwise the usual public roots.
pub(crate) fn agent(url: &str) -> &'static ureq::Agent {
    static PROXIED: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    static DIRECT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    // Through the proxy the environment names (HTTPS_PROXY, HTTP_PROXY, ALL_PROXY), as a wicket
    // box reaches mf only through its egress proxy (mf-7b2.2); direct for a server on this
    // machine's loopback or named by NO_PROXY/no_proxy. A process talks to one server, so one
    // agent will do; both keep MF_CA_FILE.
    let direct = is_loopback(url) || no_proxy_bypasses(url);
    let cell = if direct { &DIRECT } else { &PROXIED };
    cell.get_or_init(|| {
        let b = ureq::AgentBuilder::new().try_proxy_from_env(!direct);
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

/// The repo name from this directory's `origin` remote, when it is an mf remote
/// (`<server>/git/<name>.git`).
pub fn repo_from_origin() -> Option<String> {
    repo_of(&origin_url()?)
}

/// The repo an mf remote names; none for any other URL (mf-shve): a CI job's partial checkout
/// has its job feed's `.../origin` as its origin, which named a repo "origin" to every mf
/// command run in it without -R.
fn repo_of(remote: &str) -> Option<String> {
    mf_remote(remote).map(|(_, repo)| repo)
}

#[cfg(test)]
mod loopback_tests {
    #[test]
    fn only_an_mf_remote_names_a_repo() {
        // mf-shve: a job checkout's origin is its feed's (`$MF_FEED/origin`), and any other
        // remote that isn't `<server>/git/<name>.git` names no repo either.
        assert_eq!(super::repo_of("https://home1.local:20000/git/microforge.git").as_deref(), Some("microforge"));
        assert_eq!(super::repo_of("http://alex:tok@127.0.0.1:8470/mf/git/wicket.git/").as_deref(), Some("wicket"));
        for foreign in ["http://127.0.0.1:41234/job/0123abcd/origin", "mf-feed:origin-not-set", "git@github.com:acme/app.git", "/srv/repos/app.git", "https://example.com/acme/app.git"] {
            assert_eq!(super::repo_of(foreign), None, "{foreign}");
        }
    }

    #[test]
    fn loopback_hosts_skip_the_proxy() {
        for u in ["http://127.0.0.1:8470", "http://localhost:1/x", "https://[::1]:443/git", "http://u:p@127.0.0.2:9"] {
            assert!(super::is_loopback(u), "{u}");
        }
        for u in ["https://home1.local:20000", "http://mf.invalid:8470", "https://192.168.68.62:20000"] {
            assert!(!super::is_loopback(u), "{u}");
        }
    }

    #[test]
    fn no_proxy_matches_hosts_domains_ips_ports_blanks_and_case() {
        for (np, host, port) in [
            ("wicket.internal", "wicket.internal", 80),
            ("wicket.internal", "forge.mf.wicket.internal", 80),
            (".wicket.internal", "forge.mf.wicket.internal", 80),
            ("WICKET.INTERNAL", "FORGE.MF.WICKET.INTERNAL", 443),
            ("evil.test, wicket.internal , bad", "forge.mf.wicket.internal", 80),
            ("10.0.0.7", "10.0.0.7", 80),
            ("[::1]:8080", "::1", 8080),
            ("10.0.0.7:8080", "10.0.0.7", 8080),
            ("example.com:443", "example.com", 443),
            ("*", "anything.invalid", 1234),
            ("*:8080", "anything.invalid", 8080),
            (" .Example.COM. ", "sub.example.com", 80),
        ] {
            assert!(super::no_proxy_matches(np, host, port), "{np:?} should match {host}:{port}");
        }
        for (np, host, port) in [
            ("wicket.internal", "evilwicket.internal", 80),
            (".wicket.internal", "evilwicket.internal", 80),
            ("wicket.internal", "wicket.internal.evil", 80),
            ("10.0.0.7", "1.10.0.0.7", 80),
            ("10.0.0.7:8080", "10.0.0.7", 80),
            ("10.0.0.7:8080", "10.0.0.7", 443),
            ("[::1]:8080", "::1", 80),
            ("", "example.com", 80),
            (", ,", "example.com", 80),
            ("example.com:notaport", "example.com", 80),
            ("*:8080", "anything.invalid", 80),
        ] {
            assert!(!super::no_proxy_matches(np, host, port), "{np:?} should not match {host}:{port}");
        }
        assert_eq!(super::url_host_port("https://u:p@Example.COM/x"), Some(("example.com".into(), 443)));
        assert_eq!(super::url_host_port("http://[::1]:8470/x"), Some(("::1".into(), 8470)));
        assert_eq!(super::url_host_port("http://0.0.0.0/x"), Some(("0.0.0.0".into(), 80)));
        let pick = |lower: Option<&str>, upper: Option<&str>| {
            super::no_proxy_from(|k| match k {
                "no_proxy" => lower.map(str::to_string),
                "NO_PROXY" => upper.map(str::to_string),
                _ => None,
            })
        };
        assert_eq!(pick(Some("lower.test"), Some("upper.test")).as_deref(), Some("lower.test"));
        assert_eq!(pick(Some(""), Some("upper.test")).as_deref(), Some(""), "lower-case wins even blank");
        assert_eq!(pick(None, Some("upper.test")).as_deref(), Some("upper.test"));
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
        for kept in ["fn call(", "fn set_auth", "fn agent(", "fn token_from_env("] {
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
        // whoami names who it acts as and describes the limits its fields show.
        let a = whoami_text(&as_token(&url, &agent).whoami_json().unwrap());
        assert_eq!(a.lines().next(), Some("alex"), "{a}");
        assert!(a.contains("with the right grants") && a.contains("merge on green CI"), "{a}");
        let o = whoami_text(&as_token(&url, &owner).whoami_json().unwrap());
        assert_eq!(o.lines().next(), Some("alex"), "{o}");
        assert!(o.contains("server: person's own owner token with admin on *"), "{o}");
        let v = as_token(&url, &agent).whoami_json().unwrap();
        assert_eq!((v["user"].as_str(), v["role"].as_str()), (Some("alex"), Some("agent")));
        // Only a named agent's token expires by default (mf-8n4); this one names none.
        assert!(v.get("expires").is_none_or(|e| e.is_null()) && v.get("repos").is_none(), "no expiry, every repo: {v}");
        assert!(as_token(&url, "mf_wrong").whoami_json().is_err(), "whoami with a bad token");
    }

    #[test]
    fn whoami_text_says_what_this_token_may_do() {
        use serde_json::json;
        let future = (chrono::Utc::now() + chrono::Duration::hours(2)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        // A developer's token: its push patterns, review work, limits and none of the other writes.
        let dev = whoami_text(&json!({
            "user": "alex", "agent": "dev1", "role": "agent",
            "repos": ["demo"], "push": ["agent/*"], "no_merge": true,
            "expires": future
        }));
        assert_eq!(dev.lines().next(), Some("dev1 for alex"), "{dev}");
        assert!(dev.lines().any(|l| l == "push: may push only branches matching agent/* (grants can narrow)"), "{dev}");
        assert!(dev.lines().any(|l| l.starts_with("review: with the right grants, run CI, ask for review")), "{dev}");
        assert!(dev.lines().any(|l| l.starts_with("limits: may not approve, merge")), "{dev}");
        assert!(dev.lines().any(|l| l.starts_with("other writes: none")), "{dev}");
        assert!(dev.contains("repos: only the repos demo"), "{dev}");
        assert!(dev.contains(&format!("expires in 2h ({future})")), "{dev}");
        assert!(!dev.contains("may push any branch") && !dev.contains("merge on green CI") && !dev.contains("own its branch"), "{dev}");

        // A read-only or reader token reads and fetches, nothing more.
        for v in [json!({"user": "alex", "role": "reader"}), json!({"user": "alex", "role": "agent", "read_only": true})] {
            let t = whoami_text(&v);
            assert!(t.lines().any(|l| l.starts_with("read-only: may only read and fetch")), "{t}");
            assert!(!t.contains("may push") && !t.contains("merge on green CI") && !t.contains("create repos"), "{t}");
        }

        // A runner token runs its profile's jobs and git-fetches its repos, never LFS.
        let runner = whoami_text(&json!({"user": "alex", "agent": "runner.ci", "role": "agent"}));
        assert!(runner.lines().any(|l| l == "runner: may only run the \"ci\" profile's jobs and fetch its repos with git only (no LFS)"), "{runner}");
        assert!(!runner.contains("may push") && !runner.contains("merge on green CI"), "{runner}");
        // A runner also --read-only or --no-merge can't make the runner's calls: fetch only.
        for (flag, text, verb) in [("read-only", "read-only flag", "blocks"), ("no-merge", "--no-merge flag", "blocks")] {
            let mut v = json!({"user": "alex", "agent": "runner.ci", "role": "agent", "repos": ["rr"]});
            v[flag.replace('-', "_")] = json!(true);
            let t = whoami_text(&v);
            assert!(t.lines().any(|l| l == format!("runner: its {text} {verb} the runner's calls; may only fetch its repos with git only (no LFS)")), "{t}");
            assert!(!t.contains("run the \"ci\" profile's jobs"), "{t}");
            assert!(!t.contains("may push") && !t.contains("merge on green CI"), "{t}");
        }
        let both = whoami_text(&json!({"user": "alex", "agent": "runner.ci", "role": "agent", "repos": ["rr"], "read_only": true, "no_merge": true}));
        assert!(both.lines().any(|l| l == "runner: its read-only and --no-merge flags block the runner's calls; may only fetch its repos with git only (no LFS)"), "{both}");

        // A push limit without --no-merge keeps review, merge and repo writes with grants.
        let restricted = whoami_text(&json!({"user": "alex", "role": "agent", "push": ["agent/*"]}));
        assert!(restricted.lines().any(|l| l == "push: may push only branches matching agent/* (grants can narrow)"), "{restricted}");
        assert!(!restricted.contains("may push any branch"), "{restricted}");
        assert!(restricted.lines().any(|l| l == "review and merge: with the right grants, review, approve and merge on green CI"), "{restricted}");
        assert!(restricted.lines().any(|l| l == "other writes: with the right grants, API tags, package uploads, create repos with maintain on *"), "{restricted}");
        assert!(restricted.lines().any(|l| l == "tags: protected API tags (v* by default) need a person's own owner token and admin on the repository when grants exist"), "{restricted}");
        assert!(!restricted.lines().any(|l| l.starts_with("server:")));
        // Limited to some repos, it does not claim it can create repos.
        let scoped = whoami_text(&json!({"user": "alex", "role": "agent", "repos": ["demo"]}));
        assert!(scoped.contains("repos: only the repos demo") && !scoped.contains("create repos"), "{scoped}");

        // An owner's own token has owner-only server actions with the right grant; an owner-role
        // token naming an agent says what it cannot do and what it still may.
        let owner = whoami_text(&json!({"user": "alex", "role": "owner"}));
        assert!(owner.lines().any(|l| l == "server: person's own owner token with admin on *: passkeys, identities, CI drain, revoke other tokens"), "{owner}");
        assert!(!owner.contains("administer"), "{owner}");
        let owner_agent = whoami_text(&json!({"user": "alex", "agent": "dev1", "role": "owner"}));
        assert!(owner_agent.lines().any(|l| l == "server: cannot enrol or delete passkeys, change identities or set the CI drain; may revoke itself and tokens it minted"), "{owner_agent}");
        assert!(!owner_agent.contains("administer") && !owner_agent.contains("owner-only") && !owner_agent.contains("list passkeys"), "{owner_agent}");

        // Extra read-only repos, expiry forms, and a server that sends fewer fields: say less, never guess.
        let read = whoami_text(&json!({"user": "alex", "role": "agent", "repos": ["demo"], "read_repos": ["other", "*"]}));
        assert!(read.contains("repos: only the repos demo") && read.contains("may also read every repo"), "{read}");
        assert_eq!(super::reviews::time_left_words(3599), "1h");
        assert_eq!(super::reviews::time_left_words(7199), "2h");
        assert_eq!(super::reviews::time_left_words(86399), "1d");
        let past = whoami_text(&json!({"user": "alex", "role": "agent", "expires": "2000-01-01T00:00:00Z"}));
        assert_eq!(past.lines().last(), Some("expired at 2000-01-01T00:00:00Z"), "{past}");
        let bad = whoami_text(&json!({"user": "alex", "role": "agent", "expires": "whenever"}));
        assert_eq!(bad.lines().last(), Some("expires whenever"), "{bad}");
        let bare = whoami_text(&json!({"user": "me"}));
        assert_eq!(bare, "me\nits role and grants decide what it may do", "{bare}");
        assert!(!bare.contains("may push") && !bare.contains("merge") && !bare.contains("create repos") && !bare.contains("tag"), "{bare}");
        let no_role = whoami_text(&json!({"user": "me", "push": ["agent/*"], "repos": ["demo"]}));
        assert_eq!(no_role, "me\nits role and grants decide what it may do\nrepos: only the repos demo", "{no_role}");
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

    /// A server on loopback answering each connection with the next of `answers` (a status, or
    /// None: closed unanswered, as mf going down mid-request), then 200 with `last` for good; and
    /// how many requests it has had.
    fn scripted(answers: Vec<Option<u16>>, last: Value) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{BufRead, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = n.clone();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                let mut r = std::io::BufReader::new(c.try_clone().unwrap());
                let mut line = String::new();
                while r.read_line(&mut line).is_ok_and(|k| k > 0) && line != "\r\n" {
                    line.clear();
                }
                let k = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (code, body) = match answers.get(k) {
                    Some(None) => continue,
                    Some(Some(code)) => (*code, json!({"error": "scripted"}).to_string()),
                    None => (200, last.to_string()),
                };
                let _ = write!(c, "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        (url, n)
    }

    /// A server answering each request by its number and path (`/api/...?...`) through `answer`;
    /// how many it was asked.
    fn served(answer: impl Fn(usize, &str) -> (u16, Value) + Send + 'static) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{BufRead, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = n.clone();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                let mut r = std::io::BufReader::new(c.try_clone().unwrap());
                let mut first = String::new();
                let _ = r.read_line(&mut first);
                let path = first.split_whitespace().nth(1).unwrap_or("").to_string();
                let mut line = String::new();
                while r.read_line(&mut line).is_ok_and(|k| k > 0) && line != "\r\n" {
                    line.clear();
                }
                let k = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (code, body) = answer(k, &path);
                let body = body.to_string();
                let _ = write!(c, "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        (url, n)
    }

    #[test]
    fn a_waiter_whose_server_loses_changes_mid_wait_polls_every_2s_not_at_once() {
        // mf-i3lj review: replaced mid-wait by a build without `changes` (404 no route), mf wait
        // took "" as the generation, which every later 404 matched at once: it asked again with
        // no pause until its deadline. It now falls back to looking every 2 s.
        let (url, n) = served(|_, path| {
            if path.contains("/changes") {
                if path.contains("since=") {
                    (404, json!({"error": "no route for GET /api/repos/r/changes"}))
                } else {
                    (200, json!({"generation": "g1"}))
                }
            } else {
                (200, json!({"sha": "a1", "merged": false, "review": null}))
            }
        });
        let t = Instant::now();
        assert!(!client(&url).wait("r", "feature", Duration::from_secs(5)).unwrap(), "nothing happened: a timeout");
        assert!(t.elapsed() >= Duration::from_secs(5), "{:?}", t.elapsed());
        // changes, status, review; the 404; one look; then a look (2 requests) every 2 s.
        let asked = n.load(std::sync::atomic::Ordering::SeqCst);
        assert!(asked <= 12, "asked {asked} times in 5 s");
    }

    fn client(url: &str) -> Client {
        Client { url: url.to_string(), token: Some("t".into()), json: true }
    }

    #[test]
    fn a_waiter_outlasts_mf_restarting_and_says_so() {
        // mf-27p1: one 502 while a deploy restarted mf ended `mf wait` and `mf ci wait` (and the
        // e2e wait test, its waiter's output empty). Refused, cut off, 502, 503 and 504 are retried.
        let pass = json!({"sha": "a1", "ci": {"sha": "a1", "status": "pass", "run": 1, "summary": "ok"}});
        let (url, n) = scripted(vec![None, Some(502), Some(503), Some(504)], pass);
        assert!(client(&url).ci_wait("r", "feature", Duration::from_secs(30)).unwrap(), "CI passed");
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 5, "every failure was asked again");

        let merged = json!({"sha": "a1", "merged": true, "review": null});
        let (url, n) = scripted(vec![Some(502), None], merged);
        assert!(client(&url).wait("r", "feature", Duration::from_secs(30)).unwrap(), "the merge is its event");
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 5, "two failures, then changes (mf-i3lj), status and review");

        // mf not listening at all (between its old and new process) is the same.
        let dead = { let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap(); format!("http://{}", l.local_addr().unwrap()) };
        let e = client(&dead).get("/api/whoami").unwrap_err();
        assert!(transient(&e), "{e:#}");
    }

    #[test]
    fn a_waiter_ends_at_once_on_a_real_error_and_after_its_patience_on_a_lasting_one() {
        for code in [401, 403, 404, 500] {
            let (url, n) = scripted(vec![Some(code)], json!({}));
            let t = Instant::now();
            let e = client(&url).ci_wait("r", "feature", Duration::from_secs(30)).unwrap_err();
            assert_eq!(e.downcast_ref::<ApiError>().map(|a| a.status), Some(code), "{e:#}");
            assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 1, "{code} isn't asked again");
            assert!(t.elapsed() < Duration::from_secs(1), "{code}: at once");
        }
        // mf gone for longer than any restart: the waiter ends once PATIENCE has passed, saying why.
        let (url, n) = scripted(vec![Some(502); 1000], json!({}));
        let t = Instant::now();
        let e = client(&url).wait("r", "feature", Duration::from_secs(60)).unwrap_err();
        assert!(t.elapsed() >= PATIENCE && t.elapsed() < PATIENCE + Duration::from_secs(2), "{:?}", t.elapsed());
        assert!(format!("{e:#}").contains("kept failing for 3s"), "{e:#}");
        assert_eq!(e.downcast_ref::<ApiError>().map(|a| a.status), Some(502));
        assert!(n.load(std::sync::atomic::Ordering::SeqCst) > 3, "it retried meanwhile");
    }

    #[test]
    fn a_waiter_retries_no_longer_than_its_own_timeout() {
        // `mf wait --timeout 1` doesn't sit out PATIENCE (10 min outside tests) in a 502 loop.
        for wait in [true, false] {
            let (url, _) = scripted(vec![Some(502); 1000], json!({}));
            let t = Instant::now();
            let c = client(&url);
            let e = if wait { c.wait("r", "feature", Duration::from_secs(1)) } else { c.ci_wait("r", "feature", Duration::from_secs(1)) }.unwrap_err();
            assert!(t.elapsed() < PATIENCE - Duration::from_secs(1), "wait {wait}: {:?}", t.elapsed());
            assert!(format!("{e:#}").contains("kept failing until the wait's --timeout"), "{e:#}");
            assert_eq!(e.downcast_ref::<ApiError>().map(|a| a.status), Some(502));
        }
    }
    #[test]
    fn a_waiter_and_branch_watch_end_at_once_on_an_archived_branch() {
        use std::io::{BufRead, Write};
        let archived = json!({
            "sha": "a1", "merged": false, "merge": "archived", "review": null,
            "archived": { "manual": true, "why": "old work", "by": "alex" }
        });
        let (url, n) = scripted(vec![], archived);
        let t = Instant::now();
        assert!(client(&url).wait("r", "feature", Duration::from_secs(30)).unwrap(), "an archived branch is already an event");
        assert!(t.elapsed() < Duration::from_secs(1), "wait ended at once: {:?}", t.elapsed());
        assert!(n.load(std::sync::atomic::Ordering::SeqCst) >= 2);

        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for c in l.incoming().take(1) {
                let Ok(mut c) = c else { continue };
                let mut r = std::io::BufReader::new(c.try_clone().unwrap());
                let mut line = String::new();
                while r.read_line(&mut line).is_ok_and(|k| k > 0) && line != "\r\n" {
                    line.clear();
                }
                let body = "id: 7\nevent: archived\ndata: {\"event\":\"archived\",\"branch\":\"feature\",\"archived\":{\"why\":\"old work\"}}\n\n";
                let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}");
                let _ = c.flush();
            }
        });
        let t = Instant::now();
        client(&url).watch("r", Some("feature"), false).unwrap();
        assert!(t.elapsed() < Duration::from_secs(1), "a branch watch ends at once on archived: {:?}", t.elapsed());
    }

}
