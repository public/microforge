//! Server settings and the config file tables (mf-4hc): `[serve]` and the checks that load it.
//!
//! Tokens and principals live in `config.rs`; these settings are here so changes to limits and
//! timeouts don't touch the module every caller of a principal imports.

use super::Root;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// One table of the config file, e.g. `serve` or `ci`.
pub fn section(path: &Path, name: &str) -> Result<toml::Value> {
    let name_ = name;
    optional_section(path, name_)?.with_context(|| format!("{}: no [{name}] table", path.display()))
}

/// One table of the config file, or None if it has none (for optional ones, like [backup], [lfs]).
pub fn optional_section(path: &Path, name: &str) -> Result<Option<toml::Value>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {} (mf config example prints one to start from)", path.display()))?;
    let mut doc: toml::Table = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    for key in doc.keys() {
        if !["serve", "ci", "clock", "backup", "lfs", "mirror", "release", "import", "maintenance", "orphans", "retention", "web", "beads", "wake", "auth", "repo", "history", "push"].contains(&key.as_str()) {
            bail!("{}: unknown table [{key}] (only [serve], [ci], [clock], [backup], [lfs], [mirror], [release], [import], [maintenance], [orphans], [retention], [web], [beads], [wake], [auth], [push], [history.<repo>] and [repo.<name>])", path.display());
        }
    }
    Ok(doc.remove(name))
}

/// `[serve]`: where mf listens. Every field but TLS is required; TLS is all three or none.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Serve {
    pub listen: String,
    pub tls_listen: Option<String>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// Requests handled at once; more get 503 until one ends (mf-gah.4).
    #[serde(default = "Limits::default_requests")]
    pub max_requests: usize,
    /// The largest git push body, in MiB: it's spooled to disk under the data root first.
    #[serde(default = "Limits::default_push_mib")]
    pub max_push_mib: u64,
    /// Live (unexpired) tokens one person may hold.
    #[serde(default = "Limits::default_tokens")]
    pub max_tokens: usize,
    /// Tokens one person may mint through the API in an hour.
    #[serde(default = "Limits::default_mints")]
    pub mints_per_hour: usize,
    /// Seconds a client has to send a request's headers (and finish a TLS handshake); a kept-alive
    /// connection idle this long closes (mf-gah.9).
    #[serde(default = "Serve::default_header_timeout")]
    pub header_timeout_s: u64,
    /// Seconds a body may stall, either way, before the request fails.
    #[serde(default = "Serve::default_io_timeout")]
    pub io_timeout_s: u64,
    /// Connections at once, per listener; past it, new ones are closed at once.
    #[serde(default = "Serve::default_max_conns")]
    pub max_conns: usize,
    /// Connections one client address may hold before it has sent a request head; past it, new
    /// ones from that address are closed at once. Clients behind one proxy share an address:
    /// raise it if a burst through one proxy is refused.
    #[serde(default = "Serve::default_anon_per_ip")]
    pub anon_per_ip: usize,
}

/// What one server takes on at once, from `[serve]` (mf-gah.4).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    pub max_requests: usize,
    pub max_push: u64,
    pub max_tokens: usize,
    pub mints_per_hour: usize,
}

impl Limits {
    fn default_requests() -> usize {
        64
    }
    fn default_push_mib() -> u64 {
        2048
    }
    fn default_tokens() -> usize {
        100
    }
    fn default_mints() -> usize {
        30
    }
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            max_requests: Limits::default_requests(),
            max_push: Limits::default_push_mib() << 20,
            max_tokens: Limits::default_tokens(),
            mints_per_hour: Limits::default_mints(),
        }
    }
}

/// Default `[serve] io_timeout_s`: the longest a request body may stall either way. The clone
/// slot wait uses the same bound (mf-u7x9), so a clone waits no longer than a request may stall.
pub(crate) const DEFAULT_IO_TIMEOUT_S: u64 = 300;

impl Serve {
    fn default_header_timeout() -> u64 {
        30
    }
    fn default_io_timeout() -> u64 {
        DEFAULT_IO_TIMEOUT_S
    }
    fn default_max_conns() -> usize {
        512
    }

    fn default_anon_per_ip() -> usize {
        crate::http::ANON_PER_IP
    }

    pub fn timeouts(&self) -> crate::http::Timeouts {
        crate::http::Timeouts {
            header: std::time::Duration::from_secs(self.header_timeout_s),
            io: std::time::Duration::from_secs(self.io_timeout_s),
            max_conns: self.max_conns,
            anon_per_ip: self.anon_per_ip,
        }
    }

    pub fn limits(&self) -> Limits {
        Limits { max_requests: self.max_requests, max_push: self.max_push_mib << 20, max_tokens: self.max_tokens, mints_per_hour: self.mints_per_hour }
    }

    pub fn load(path: &Path) -> Result<Serve> {
        let s: Serve = section(path, "serve")?.try_into().with_context(|| format!("{}: [serve]", path.display()))?;
        let n = [s.tls_listen.is_some(), s.tls_cert.is_some(), s.tls_key.is_some()].iter().filter(|x| **x).count();
        if n != 0 && n != 3 {
            bail!("{}: [serve] tls_listen, tls_cert and tls_key go together", path.display());
        }
        if [s.max_requests as u64, s.max_push_mib, s.max_tokens as u64, s.mints_per_hour as u64, s.header_timeout_s, s.io_timeout_s, s.max_conns as u64, s.anon_per_ip as u64].contains(&0) {
            bail!("{}: [serve] max_requests, max_push_mib, max_tokens, mints_per_hour, header_timeout_s, io_timeout_s, max_conns and anon_per_ip are at least 1", path.display());
        }
        Ok(s)
    }
}

/// A data root from before mf.toml: write one from its ci.toml (if any) and the
/// address mf serve was started with, spelling out the values that server ran
/// with, and set ci.toml aside. Done once; mf.toml is the server's from then on.
pub fn migrate(root: &Root, listen: &str) -> Result<()> {
    let ci_path = root.dir.join("ci.toml");
    let mut ci: toml::Table = match std::fs::read_to_string(&ci_path) {
        Ok(t) => toml::from_str(&t).with_context(|| format!("parsing {}", ci_path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", ci_path.display())),
    };
    // What a server before mf.toml did when ci.toml said nothing.
    let set = |ci: &mut toml::Table, k: &str, v: toml::Value| {
        ci.entry(k.to_string()).or_insert(v);
    };
    set(&mut ci, "sandbox", "bwrap".into());
    set(&mut ci, "jobs", 4.into());
    set(&mut ci, "timeout_s", 1800.into());
    let boxed = matches!(ci.get("sandbox").and_then(|v| v.as_str()), Some("wicket") | Some("spawn"));
    if boxed {
        set(&mut ci, "memory", "1g".into());
        set(&mut ci, "cpus", 1.into());
    }
    if let Some(toml::Value::Table(w)) = ci.get_mut("wicket") {
        w.entry("bin".to_string()).or_insert("wicket".into());
    } else if ci.get("sandbox").and_then(|v| v.as_str()) == Some("wicket") {
        ci.insert("wicket".into(), toml::Value::Table(toml::Table::from_iter([("bin".to_string(), "wicket".into())])));
    }
    let env = ci.entry("env".to_string()).or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if let toml::Value::Table(env) = env {
        env.entry("PATH".to_string()).or_insert("/usr/local/bin:/usr/bin:/bin".into());
        env.entry("HOME".to_string()).or_insert("/tmp".into());
    }
    let mut doc = toml::Table::new();
    doc.insert("serve".into(), toml::Value::Table(toml::Table::from_iter([("listen".to_string(), listen.into())])));
    doc.insert("ci".into(), toml::Value::Table(ci));
    let text = format!(
        "# Written by mf on {} from {} and mf serve's --listen: the values that server ran with, spelled out.\n# This file is the server's config from now on (mf config example shows every field).\n{}",
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        if ci_path.exists() { "ci.toml" } else { "no ci.toml" },
        toml::to_string(&doc)?
    );
    let tmp = root.config.with_extension("toml.new");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &root.config)?;
    if ci_path.exists() {
        std::fs::rename(&ci_path, root.dir.join("ci.toml.migrated"))?;
    }
    Ok(())
}

#[cfg(test)]
mod anon_per_ip_tests {
    use super::*;

    fn load(body: &str) -> Result<Serve> {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("mf.toml");
        std::fs::write(&path, format!("[serve]\nlisten = \"127.0.0.1:0\"\n{body}")).unwrap();
        Serve::load(&path)
    }

    #[test]
    fn anon_per_ip_defaults_is_set_by_config_and_is_at_least_one() {
        assert_eq!(load("").unwrap().timeouts().anon_per_ip, crate::http::ANON_PER_IP);
        assert_eq!(load("anon_per_ip = 5\n").unwrap().timeouts().anon_per_ip, 5);
        let e = format!("{:#}", load("anon_per_ip = 0\n").unwrap_err());
        assert!(e.contains("anon_per_ip") && e.contains("at least 1"), "{e}");
    }
}
