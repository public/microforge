//! Nothing is removed for its age on a time mf can't confirm (mf-lal1). A machine's clock can be
//! wrong by weeks, its monotonic clock and uptime with it (virtual machines on a host that was
//! suspended), so mf can't tell that from inside. Before such a pass it reads the time from a
//! server outside: the `Date` of an answer over verified TLS from `[clock] url`, or from the
//! backup store, or from the LFS store (a store only over https and on another machine). No source, no answer, or a difference of more than
//! [`TOLERANCE_SECS`] means the pass removes nothing and says why. `[clock] url = "local"` trusts
//! this machine's clock on purpose.
//!
//! What the answer proves: a time from outside this machine. Behind a proxy that ends TLS (a
//! wicket box, on a host it inspects) it may be the proxy's clock, not the server's; that is
//! outside the box too, which is what matters here.
//!
//! A pass takes the time [`confirm`] returns and fixes its cutoffs from it, so a clock that jumps
//! while it runs changes nothing it may remove.

use crate::config::Root;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// How far this machine's clock may be from the server's.
pub const TOLERANCE_SECS: i64 = 300;

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ClockConfig {
    /// `https://host[:port]`, or "local".
    url: String,
    /// Trust exactly the certificates in this PEM file, instead of the public roots.
    ca_file: Option<PathBuf>,
}

#[derive(Debug, PartialEq)]
enum Source {
    Local,
    Server { url: String, ca_file: Option<PathBuf> },
    None,
}

/// Whether `url` may be asked: over TLS, or plain HTTP on this machine's loopback.
fn askable(url: &str) -> bool {
    if url.contains('@') {
        return false;
    }
    if url.starts_with("https://") {
        return true;
    }
    url.strip_prefix("http://").is_some_and(|rest| {
        let host = rest.split('/').next().unwrap_or_default();
        let host = match host.rsplit_once(':') {
            Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
            _ => host,
        };
        ["127.0.0.1", "localhost", "[::1]"].contains(&host)
    })
}

/// Whether `url` is a store the time may be taken from without being told to: over TLS, and on
/// another machine. One on this machine answers with this machine's clock.
fn elsewhere(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://").filter(|_| !url.contains('@')) else { return false };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next(),
        None => authority.split(':').next(),
    };
    let host = host.unwrap_or_default().trim_end_matches('.').to_ascii_lowercase();
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => !(ip.to_canonical().is_loopback() || ip.to_canonical().is_unspecified()),
        Err(_) => !host.is_empty() && host != "localhost" && !host.ends_with(".localhost"),
    }
}

fn source(root: &Root) -> Result<Source> {
    if !root.config.exists() {
        return Ok(Source::None);
    }
    if let Some(v) = crate::config::serve::optional_section(&root.config, "clock")? {
        let c: ClockConfig = v.try_into().with_context(|| format!("{}: [clock]", root.config.display()))?;
        if c.url == "local" {
            return Ok(Source::Local);
        }
        let url = c.url.trim_end_matches('/').to_string();
        if !askable(&url) || url.split_once("://").is_some_and(|(_, h)| h.contains('/')) {
            bail!("{}: [clock] url is https://host[:port], or \"local\"", root.config.display());
        }
        return Ok(Source::Server { url, ca_file: c.ca_file });
    }
    for table in ["backup", "lfs"] {
        let Some(v) = crate::config::serve::optional_section(&root.config, table)? else { continue };
        let Some(s3) = v.get("s3") else { continue };
        let Some(url) = s3.get("endpoint").and_then(|e| e.as_str()).filter(|u| elsewhere(u)) else { continue };
        let ca_file = s3.get("ca_file").and_then(|f| f.as_str()).map(PathBuf::from);
        return Ok(Source::Server { url: url.trim_end_matches('/').to_string(), ca_file });
    }
    Ok(Source::None)
}

/// The last confirmed time of each data root this process has one for.
fn last_confirmed() -> &'static Mutex<HashMap<PathBuf, DateTime<Utc>>> {
    static LAST: OnceLock<Mutex<HashMap<PathBuf, DateTime<Utc>>>> = OnceLock::new();
    LAST.get_or_init(Default::default)
}

/// The server's time. Only an answer on a connection to it counts: a proxy that refuses, answers
/// before there is one, and that is an error here.
fn server_time(url: &str, ca_file: Option<&Path>) -> Result<DateTime<Utc>> {
    let cfg = crate::s3::S3Config {
        endpoint: url.to_string(),
        bucket: String::new(),
        region: String::new(),
        prefix: String::new(),
        access_key_id: String::new(),
        secret_file: PathBuf::new(),
        ca_file: ca_file.map(Path::to_path_buf),
    };
    crate::s3::Client::shared(cfg)?.server_date()
}

/// The time now, from outside, if this machine's clock agrees with it. The error says why not and
/// what to do, in one line.
pub fn confirm(root: &Root) -> Result<DateTime<Utc>, String> {
    let (url, ca_file) = match source(root).map_err(|e| format!("the time can't be confirmed: {e:#}"))? {
        Source::Local => return Ok(Utc::now()),
        Source::None => return Err("the time can't be confirmed: there is no [backup] or [lfs] store on another machine, over https, to ask; set [clock] url in mf.toml to an https:// server, or to \"local\" to trust this machine's clock".to_string()),
        Source::Server { url, ca_file } => (url, ca_file),
    };
    let theirs = server_time(&url, ca_file.as_deref()).map_err(|e| format!("the time can't be confirmed: no answer from {url} ({e:#}); it is asked again at the next pass"))?;
    let off = (Utc::now() - theirs).num_seconds();
    if off.abs() > TOLERANCE_SECS {
        return Err(format!("this machine's clock is {} s {} the time at {url}: correct the clock", off.abs(), if off > 0 { "ahead of" } else { "behind" }));
    }
    last_confirmed().lock().unwrap_or_else(|e| e.into_inner()).insert(root.dir.clone(), theirs);
    Ok(theirs)
}

/// Whether a stamp lies past `now`, beyond what clocks may differ by: written while the clock was
/// wrong, and taken for "never" by what would otherwise wait for it.
pub fn ahead(stamp: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    stamp - now > chrono::Duration::seconds(TOLERANCE_SECS)
}

/// A time as git reads it in `--prune=` and `gc.pruneExpire`.
pub fn git_date(t: DateTime<Utc>) -> String {
    format!("@{} +0000", t.timestamp())
}

/// `gc.pruneExpire` for git's own auto gc, which would otherwise count `age` back from this
/// machine's clock: a fixed date counted from the last confirmed time, which stays safe however
/// old that gets, or "never" while there is none. None with `url = "local"`: git's own.
pub fn auto_gc_expiry(root: &Root, age: Duration) -> Option<String> {
    if matches!(source(root), Ok(Source::Local)) {
        return None;
    }
    let last = last_confirmed().lock().unwrap_or_else(|e| e.into_inner()).get(&root.dir).copied();
    let cutoff = last.zip(chrono::Duration::from_std(age).ok()).map(|(t, a)| git_date(t - a));
    Some(cutoff.unwrap_or_else(|| "never".to_string()))
}

/// mf serve's start: says what clean-up by age is checked against, and asks once.
pub fn at_serve_start(root: &Root) {
    let root = root.clone();
    std::thread::spawn(move || match confirm(&root) {
        Ok(_) => match source(&root) {
            Ok(Source::Local) => eprintln!("mf serve: [clock] url = \"local\": clean-up by age trusts this machine's clock"),
            Ok(Source::Server { url, .. }) => eprintln!("mf serve: before anything is removed for its age, the time is checked against {url}"),
            _ => {}
        },
        Err(why) => eprintln!("mf serve: nothing is removed for its age while this holds: {why}"),
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A server that answers every request with `status`, a Date `ago` before now and `more`.
    pub(crate) fn time_server(status: u16, ago: i64, more: Option<(&'static str, &'static str)>) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        std::thread::spawn(move || {
            for req in server.incoming_requests() {
                let date = (Utc::now() - chrono::Duration::seconds(ago)).format("%a, %d %b %Y %H:%M:%S GMT").to_string();
                let header = tiny_http::Header::from_bytes("Date", date).unwrap();
                let mut answer = tiny_http::Response::empty(status).with_header(header);
                if let Some((name, value)) = more {
                    answer.add_header(tiny_http::Header::from_bytes(name, value).unwrap());
                }
                let _ = req.respond(answer);
            }
        });
        url
    }

    fn root_with(d: &Path, toml: &str) -> Root {
        let root = Root::new(d);
        root.ensure().unwrap();
        std::fs::write(&root.config, toml).unwrap();
        root
    }

    #[test]
    fn only_a_server_that_agrees_with_this_clock_confirms_it() {
        let d = tempfile::tempdir().unwrap();
        let weeks = 27 * 86400;
        let at = |url: &str| confirm(&root_with(d.path(), &format!("[clock]\nurl = \"{url}\"\n")));
        // Any status counts: a store refuses an unsigned request and still says the time.
        assert!(at(&time_server(403, 0, None)).is_ok());
        let ahead = at(&time_server(200, weeks, None)).unwrap_err();
        assert!(ahead.contains("ahead of") && ahead.contains("correct the clock"), "{ahead}");
        let behind = at(&time_server(200, -weeks, None)).unwrap_err();
        assert!(behind.contains("behind"), "{behind}");
        // Answers that must not count: none, and a proxy's refusal in the server's place.
        let refused = at(&time_server(403, 0, Some(("x-wicket", "outside-reach")))).unwrap_err();
        assert!(refused.contains("the proxy answered in its place"), "{refused}");
        let silent = at("http://127.0.0.1:1").unwrap_err();
        assert!(silent.contains("no answer from"), "{silent}");
        assert!(confirm(&root_with(d.path(), "")).unwrap_err().contains("set [clock] url"));
        assert!(at("local").is_ok());
        // Without TLS anything on the way could answer.
        for url in ["http://example.com", "http://127.0.0.1.example.com", "ftp://example.com"] {
            assert!(at(url).unwrap_err().contains("https://host"), "{url}");
        }
    }

    #[test]
    fn a_store_on_this_machine_or_without_tls_is_not_asked_unless_clock_url_names_it() {
        let d = tempfile::tempdir().unwrap();
        let store = |url: &str| source(&root_with(d.path(), &format!("[backup.s3]\nendpoint = \"{url}\"\n"))).unwrap();
        for url in ["http://127.0.0.1:9000", "https://127.0.0.1:9000", "https://127.5.0.1", "https://localhost:9000", "https://LocalHost./x", "https://[::1]:9000", "https://[::ffff:127.0.0.1]", "https://0.0.0.0", "http://s3.example.com"] {
            assert_eq!(store(url), Source::None, "{url}");
        }
        assert_eq!(store("https://s3.example.com/"), Source::Server { url: "https://s3.example.com".into(), ca_file: None });
        // The LFS store is asked when the backup store can't be.
        let both = "[backup.s3]\nendpoint = \"http://127.0.0.1:9000\"\n[lfs.s3]\nendpoint = \"https://lfs.example.com\"\n";
        assert_eq!(source(&root_with(d.path(), both)).unwrap(), Source::Server { url: "https://lfs.example.com".into(), ca_file: None });
        // Said on purpose, loopback is asked.
        assert_eq!(source(&root_with(d.path(), "[clock]\nurl = \"http://127.0.0.1:9000\"\n")).unwrap(), Source::Server { url: "http://127.0.0.1:9000".into(), ca_file: None });
    }

    #[test]
    fn a_stamp_past_the_tolerance_is_ahead() {
        let now = Utc::now();
        assert!(ahead(now + chrono::Duration::days(27), now));
        assert!(!ahead(now + chrono::Duration::seconds(TOLERANCE_SECS), now) && !ahead(now - chrono::Duration::days(27), now));
    }

    #[test]
    fn auto_gc_gets_a_date_from_the_last_confirmed_time_or_never() {
        let d = tempfile::tempdir().unwrap();
        let age = Duration::from_secs(3600);
        let root = root_with(d.path(), &format!("[clock]\nurl = \"{}\"\n", time_server(200, 60, None)));
        assert_eq!(auto_gc_expiry(&root, age).as_deref(), Some("never"));
        let theirs = confirm(&root).unwrap();
        assert_eq!(auto_gc_expiry(&root, age), Some(git_date(theirs - chrono::Duration::seconds(3600))));
        assert_eq!(auto_gc_expiry(&root_with(d.path(), "[clock]\nurl = \"local\"\n"), age), None);
    }
}
