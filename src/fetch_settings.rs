//! What the fetch box gets of a checkout's cargo config and toolchain files (mf-wgx.10): new
//! files, holding only the settings a download needs.

use anyhow::{Context, Result, bail};
use toml::{Table, Value};

/// A file to write (none: write nothing), and the names of the settings left out of it.
pub struct Taken {
    pub body: Option<String>,
    pub left_out: Vec<String>,
}

fn table(rel: &str, body: &[u8]) -> Result<Table> {
    let text = std::str::from_utf8(body).with_context(|| format!("{rel}: not UTF-8, so the fetch can't read its settings"))?;
    // The parser's message quotes the file's lines, so it isn't passed on.
    toml::from_str(text).map_err(|_| anyhow::anyhow!("{rel}: not TOML, so the fetch can't read its settings"))
}

/// The entries of `from` that `keep` takes, the others named in `left_out`.
fn only(from: Table, at: &str, left_out: &mut Vec<String>, mut keep: impl FnMut(&str, Value, &str, &mut Vec<String>) -> Option<Value>) -> Table {
    let mut to = Table::new();
    for (k, v) in from {
        let name = if at.is_empty() { k.clone() } else { format!("{at}.{k}") };
        if let Some(v) = keep(&k, v, &name, left_out) {
            to.insert(k, v);
        }
    }
    to
}

/// `value` when `ok`, else named in `left_out`.
fn take(value: Value, ok: bool, name: &str, left_out: &mut Vec<String>) -> Option<Value> {
    if !ok {
        left_out.push(name.to_string());
    }
    ok.then_some(value)
}

/// A table of named tables, each with only the keys `ok` takes.
fn named(value: Value, at: &str, left_out: &mut Vec<String>, ok: impl Fn(&str, &Value) -> bool) -> Option<Value> {
    let Value::Table(all) = value else { return take(value, false, at, left_out) };
    let all = only(all, at, left_out, |_, v, name, left_out| match v {
        Value::Table(t) => Some(Value::Table(only(t, name, left_out, |k, v, name, left_out| {
            let fits = ok(k, &v);
            take(v, fits, name, left_out)
        }))),
        v => take(v, false, name, left_out),
    });
    Some(Value::Table(all))
}

/// One `[patch.<source>]` entry: a version, or where a crate comes from instead.
fn patched(value: Value, at: &str, left_out: &mut Vec<String>) -> Option<Value> {
    match value {
        Value::String(_) => Some(value),
        Value::Table(t) => Some(Value::Table(only(t, at, left_out, |k, v, name, left_out| {
            let fits = match k {
                "version" | "path" | "git" | "branch" | "tag" | "rev" | "registry" | "package" => v.is_str(),
                "default-features" | "default_features" | "optional" => v.is_bool(),
                "features" => v.as_array().is_some_and(|a| a.iter().all(Value::is_str)),
                _ => false,
            };
            take(v, fits, name, left_out)
        }))),
        v => take(v, false, at, left_out),
    }
}

/// A `.cargo/config` or `.cargo/config.toml` as the fetch box gets it.
pub fn cargo_config(rel: &str, body: &[u8]) -> Result<Taken> {
    let mut left_out = Vec::new();
    let kept = only(table(rel, body)?, "", &mut left_out, |k, v, at, left_out| match k {
        "registries" => named(v, at, left_out, |k, v| matches!(k, "index" | "protocol") && v.is_str()),
        "source" => named(v, at, left_out, |k, v| {
            matches!(k, "registry" | "replace-with" | "git" | "branch" | "tag" | "rev" | "directory" | "local-registry") && v.is_str()
        }),
        "net" => match v {
            Value::Table(t) => Some(Value::Table(only(t, at, left_out, |k, v, name, left_out| {
                let fits = k == "retry" && v.is_integer() || k == "git-fetch-with-cli" && v.is_bool();
                take(v, fits, name, left_out)
            }))),
            v => take(v, false, at, left_out),
        },
        "patch" => match v {
            Value::Table(sources) => Some(Value::Table(only(sources, at, left_out, |_, v, at, left_out| match v {
                Value::Table(crates) => Some(Value::Table(only(crates, at, left_out, |_, v, at, left_out| patched(v, at, left_out)))),
                v => take(v, false, at, left_out),
            }))),
            v => take(v, false, at, left_out),
        },
        "paths" => {
            let fits = v.as_array().is_some_and(|a| a.iter().all(Value::is_str));
            take(v, fits, at, left_out)
        }
        // Named one level down, which says more than the table's own name.
        _ => match v {
            Value::Table(t) if !t.is_empty() => {
                left_out.extend(t.keys().map(|s| format!("{at}.{s}")));
                None
            }
            v => take(v, false, at, left_out),
        },
    });
    Ok(Taken { body: Some(toml::to_string(&kept).with_context(|| format!("writing {rel}"))?), left_out })
}

/// A `rust-toolchain` or `rust-toolchain.toml` as the fetch box gets it: its channel alone, or no
/// file when it names none.
pub fn toolchain(rel: &str, body: &[u8]) -> Result<Taken> {
    let legacy = !rel.ends_with(".toml");
    let text = std::str::from_utf8(body).with_context(|| format!("{rel}: not UTF-8, so the fetch can't read its settings"))?;
    // rustup's old form: `rust-toolchain` holding one line, the channel.
    let line = text.strip_suffix('\n').unwrap_or(text);
    let line = line.strip_suffix('\r').unwrap_or(line);
    let mut left_out = Vec::new();
    let channel = if legacy && !line.contains('\n') && !line.contains('=') && !line.starts_with('[') {
        Some(Value::String(line.trim().to_string()))
    } else {
        let mut top = table(rel, body)?;
        let mut toolchain = match top.remove("toolchain") {
            Some(Value::Table(t)) => t,
            _ => bail!("{rel}: no [toolchain] table, so the fetch can't read its channel"),
        };
        let channel = toolchain.remove("channel");
        left_out.extend(top.keys().cloned().chain(toolchain.keys().map(|k| format!("toolchain.{k}"))));
        channel
    };
    let Some(channel) = channel else { return Ok(Taken { body: None, left_out }) };
    let plain = |c: &str| c.starts_with(|c: char| c.is_ascii_alphanumeric()) && c.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    let Some(channel) = channel.as_str().filter(|c| plain(c)) else {
        bail!("{rel}: the fetch takes a channel of letters, digits, '.', '_' and '-' only (a release such as 1.80 or nightly-2025-01-01)");
    };
    let body = if legacy { format!("{channel}\n") } else { format!("[toolchain]\nchannel = \"{channel}\"\n") };
    Ok(Taken { body: Some(body), left_out })
}

/// The log's line for what was left out: names only, never values.
pub fn left_out_line(all: &[String]) -> String {
    const SHOWN: usize = 20;
    let names: Vec<String> = all.iter().take(SHOWN).map(|n| n.escape_debug().to_string().chars().take(120).collect()).collect();
    let more = all.len().saturating_sub(SHOWN);
    let more = if more == 0 { String::new() } else { format!(", and {more} more") };
    format!("microforge: the fetch box gets only the settings a download needs; left out: {}{more}\n", names.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(body: &str) -> (Table, Vec<String>) {
        let t = cargo_config(".cargo/config.toml", body.as_bytes()).unwrap();
        (toml::from_str(&t.body.unwrap()).unwrap(), t.left_out)
    }

    #[test]
    fn a_config_keeps_only_what_a_download_needs() {
        let kept = r#"paths = ["vendor/a"]
[registries.acme]
index = "sparse+https://crates.example.org/index/"
protocol = "sparse"
[source.crates-io]
replace-with = "mirror"
[source.mirror]
registry = "sparse+https://mirror.example.org/"
[source.pinned]
git = "https://git.example.org/a.git"
branch = "b"
tag = "t"
rev = "r"
directory = "d"
local-registry = "l"
[net]
retry = 3
git-fetch-with-cli = true
[patch.crates-io]
a = "1.0"
b = { git = "https://git.example.org/b.git", rev = "r", default-features = false, features = ["x"] }
"#;
        let (got, left) = config(kept);
        assert_eq!(got, toml::from_str::<Table>(kept).unwrap());
        assert!(left.is_empty(), "{left:?}");

        let (got, left) = config(
            r#"include = "x.toml"
[env]
ACME_NAME = "acme-value"
[build]
jobs = 2
[registry]
default = "acme"
global-credential-providers = ["acme-helper"]
[registries.acme]
index = "sparse+https://crates.example.org/index/"
token = "acme-value"
credential-provider = "acme-helper"
[http]
proxy = "acme-value"
[net]
offline = true
[source.mirror]
registry = 3
[patch.crates-io]
a = { version = "1", artifact = "bin" }
"#,
        );
        let want = r#"[registries.acme]
index = "sparse+https://crates.example.org/index/"
[net]
[source.mirror]
[patch.crates-io]
a = { version = "1" }
"#;
        assert_eq!(got, toml::from_str::<Table>(want).unwrap());
        let mut left = left;
        left.sort();
        assert_eq!(left, ["build.jobs", "env.ACME_NAME", "http.proxy", "include", "net.offline", "patch.crates-io.a.artifact", "registries.acme.credential-provider", "registries.acme.token", "registry.default", "registry.global-credential-providers", "source.mirror.registry"]);
        assert!(!left_out_line(&left).contains("acme-value"));

        // Another type than the key's own is not kept either.
        for body in ["registries = \"a\"", "source = 1", "net = []", "patch = \"a\"", "paths = [1]", "[registries]\na = \"b\"", "[patch]\na = 1", "[patch.x]\na = 1", "[net]\nretry = \"1\""] {
            let (got, left) = config(body);
            assert!(!left.is_empty() && got.values().all(|v| v.as_table().is_some_and(|t| t.values().all(|v| v.as_table().is_some_and(Table::is_empty)))), "{body}: {got:?} {left:?}");
        }
        for body in [&b"a ="[..], b"\xff"] {
            let e = cargo_config("sub/.cargo/config", body).err().unwrap();
            assert!(format!("{e:#}").starts_with("sub/.cargo/config: not "), "{e:#}");
        }
    }

    #[test]
    fn a_toolchain_file_keeps_its_channel_alone() {
        let body = |rel: &str, s: &str| toolchain(rel, s.as_bytes()).map(|t| t.body);
        for (rel, s) in [("rust-toolchain", "1.80\n"), ("rust-toolchain", "1.80\r\n"), ("rust-toolchain", "1.80")] {
            assert_eq!(body(rel, s).unwrap().as_deref(), Some("1.80\n"), "{s:?}");
        }
        for rel in ["rust-toolchain", "a/rust-toolchain.toml"] {
            let t = toolchain(rel, b"[toolchain]\nchannel = \"nightly-2025-01-01\"\ncomponents = [\"c\"]\ntargets = [\"t\"]\npath = \"/p\"\nprofile = \"m\"\n").unwrap();
            let want = if rel.ends_with(".toml") { "[toolchain]\nchannel = \"nightly-2025-01-01\"\n" } else { "nightly-2025-01-01\n" };
            assert_eq!(t.body.as_deref(), Some(want));
            assert_eq!(t.left_out.len(), 4, "{:?}", t.left_out);
            assert_eq!(body(rel, "[toolchain]\npath = \"/p\"\n").unwrap(), None);
        }
        for (rel, s) in [
            ("rust-toolchain", "a/b"),
            ("rust-toolchain", "../x"),
            ("rust-toolchain", "-x"),
            ("rust-toolchain", "1.80\n1.81\n"),
            ("rust-toolchain", ""),
            ("rust-toolchain.toml", "1.80\n"),
            ("rust-toolchain.toml", "[toolchain]\nchannel = \"a b\"\n"),
            ("rust-toolchain.toml", "[toolchain]\nchannel = 1\n"),
            ("rust-toolchain.toml", "channel = \"1.80\"\n"),
        ] {
            assert!(body(rel, s).is_err(), "{rel} {s:?}");
        }
    }
}
