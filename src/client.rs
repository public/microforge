//! The `mf` client commands: thin calls to the HTTP API. Human text by
//! default, the API's JSON with `--json`.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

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

    pub fn audit_show(&self, repo: &str, tail: Option<usize>) -> Result<()> {
        let mut v = self.get(&format!("/api/repos/{}/audit", enc(repo)))?;
        if let (Some(n), Some(lines)) = (tail, v["lines"].as_array_mut()) {
            let skip = lines.len().saturating_sub(n);
            lines.drain(..skip);
        }
        self.print(&v, |v| {
            let mut out: Vec<String> = v["lines"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|l| {
                    let mut who = l["actor"].as_str().unwrap_or("?").to_string();
                    if let Some(b) = l["on_behalf_of"].as_str() {
                        who.push_str(&format!(" for {b}"));
                    }
                    let what = match l["event"].as_str().unwrap_or("") {
                        "review" => format!("{} {}", l["verdict"].as_str().unwrap_or(""), l["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/")),
                        "merge" => format!("merge {}", l["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/")),
                        "tag" => format!("tag {}", l["tag"].as_str().unwrap_or("")),
                        "package_upload" => format!("publish {} {} {}", l["package"].as_str().unwrap_or(""), l["version"].as_str().unwrap_or(""), l["file"].as_str().unwrap_or("")),
                        "package_delete" => format!("delete {} {}", l["package"].as_str().unwrap_or(""), l["version"].as_str().unwrap_or("")),
                        e => e.to_string(),
                    };
                    let sha = l["sha"].as_str().map(|s| format!(" {}", &s[..12.min(s.len())])).unwrap_or_default();
                    format!("{:>4} {} {who}: {what}{sha}", l["seq"], l["at"].as_str().unwrap_or(""))
                })
                .collect();
            if out.is_empty() {
                out.push("no audit log yet".into());
            }
            out.push(match &v["verified"] {
                Value::Bool(true) => "verified: the chain is whole".into(),
                e => format!("NOT VERIFIED: {}", e.as_str().unwrap_or("?")),
            });
            out.join("\n")
        });
        Ok(())
    }

    pub fn tag_list(&self, repo: &str) -> Result<()> {
        let v = self.get(&format!("/api/repos/{}/tags", enc(repo)))?;
        self.print(&v, |v| {
            let tags = v.as_array().cloned().unwrap_or_default();
            if tags.is_empty() {
                return "no tags".to_string();
            }
            tags.iter()
                .map(|t| {
                    let sha = t["sha"].as_str().unwrap_or("");
                    format!("{} {} {}", t["tag"].as_str().unwrap_or(""), &sha[..12.min(sha.len())], t["message"].as_str().unwrap_or("")).trim_end().to_string()
                })
                .collect::<Vec<_>>()
                .join("\n")
        });
        Ok(())
    }

    pub fn tag_create(&self, repo: &str, name: &str, rev: Option<&str>, message: Option<&str>) -> Result<()> {
        let v = self.post(&format!("/api/repos/{}/tags", enc(repo)), json!({ "name": name, "rev": rev, "message": message }))?;
        self.print(&v, |v| {
            let sha = v["sha"].as_str().unwrap_or("");
            let mut out = format!("tagged {} at {}", v["tag"].as_str().unwrap_or(""), &sha[..12.min(sha.len())]);
            if let Some(why) = v["chosen"].as_str() {
                out.push_str(&format!(" ({why})"));
            }
            for r in v["released"].as_array().into_iter().flatten() {
                out.push_str(&format!("\nreleased {} {}: {} {}'s files, unchanged ({})", r["package"].as_str().unwrap_or("?"), r["version"].as_str().unwrap_or("?"), r["from"]["package"].as_str().unwrap_or("?"), &r["from"]["version"].as_str().unwrap_or("?")[..12.min(r["from"]["version"].as_str().unwrap_or("").len())], r["files"].as_array().into_iter().flatten().filter_map(|f| f.as_str()).collect::<Vec<_>>().join(", ")));
            }
            out
        });
        Ok(())
    }

    pub fn commit(&self, repo: &str, rev: &str, since: Option<&str>) -> Result<()> {
        let mut path = format!("/api/repos/{}/commits/{}", enc(repo), enc(rev));
        if let Some(b) = since {
            path.push_str(&format!("?since={}", enc(b)));
        }
        let v = self.get(&path)?;
        self.print(&v, |v| {
            let sha = v["sha"].as_str().unwrap_or("?");
            let mut s = match v["behind_main"].as_u64() {
                Some(0) => format!("{sha}: main's head"),
                Some(n) => format!("{sha}: on main, {n} commit(s) behind its head"),
                None => format!("{sha}: not on main"),
            };
            if let (Some(b), Some(d)) = (v["since"].as_str(), v["descends"].as_bool()) {
                s.push_str(&format!("\n{} {b}", if d { "descends from" } else { "does not descend from" }));
            }
            s
        });
        Ok(())
    }

    fn version_line(v: &Value) -> String {
        let files: Vec<&str> = v["files"].as_array().into_iter().flatten().filter_map(|f| f["name"].as_str()).collect();
        format!(
            "{} (#{}, {} by {}): {}",
            v["version"].as_str().unwrap_or("?"),
            v["id"],
            v["created"].as_str().unwrap_or("?"),
            v["created_by"].as_str().unwrap_or("?"),
            files.join(", ")
        )
    }

    pub fn package_list(&self, repo: &str, package: Option<&str>) -> Result<()> {
        match package {
            None => {
                let v = self.get(&format!("/api/repos/{}/packages", enc(repo)))?;
                self.print(&v, |v| {
                    let rows: Vec<String> = v.as_array().into_iter().flatten()
                        .map(|p| format!("{} ({} versions)", p["package"].as_str().unwrap_or("?"), p["versions"]))
                        .collect();
                    if rows.is_empty() { "no packages".into() } else { rows.join("\n") }
                });
            }
            Some(p) => {
                let v = self.get(&format!("/api/repos/{}/packages/{}", enc(repo), enc(p)))?;
                self.print(&v, |v| {
                    let rows: Vec<String> = v.as_array().into_iter().flatten().map(Self::version_line).collect();
                    if rows.is_empty() { format!("no versions of {p}") } else { rows.join("\n") }
                });
            }
        }
        Ok(())
    }

    pub fn package_show(&self, repo: &str, package: &str, version: &str) -> Result<()> {
        let v = self.get(&format!("/api/repos/{}/packages/{}/{}", enc(repo), enc(package), enc(version)))?;
        self.print(&v, |v| {
            let mut s = Self::version_line(v);
            for f in v["files"].as_array().into_iter().flatten() {
                s.push_str(&format!("\n  {}  {}  {} bytes", f["sha256"].as_str().unwrap_or("?"), f["name"].as_str().unwrap_or("?"), f["size"]));
            }
            s
        });
        Ok(())
    }

    pub fn package_upload(&self, repo: &str, package: &str, version: &str, files: &[std::path::PathBuf]) -> Result<()> {
        let mut out = vec![];
        for f in files {
            let name = f.file_name().and_then(|n| n.to_str()).with_context(|| format!("{}: no file name", f.display()))?;
            let file = std::fs::File::open(f).with_context(|| format!("opening {}", f.display()))?;
            let len = file.metadata()?.len();
            let url = format!("{}/api/repos/{}/packages/{}/{}/{}", self.url.trim_end_matches('/'), enc(repo), enc(package), enc(version), enc(name));
            let res = agent(&self.url).put(&url)
                .set_auth(self.token.as_deref())
                .set("Content-Type", "application/octet-stream")
                .set("Content-Length", &len.to_string())
                .timeout(Duration::from_secs(3600))
                .send(file);
            let v: Value = match res {
                Ok(r) => r.into_json()?,
                Err(ureq::Error::Status(status, r)) => {
                    return Err(ApiError { status, body: r.into_json().unwrap_or(Value::Null) }).with_context(|| format!("uploading {name}"));
                }
                Err(e) => return Err(e).with_context(|| format!("talking to {}", self.url)),
            };
            if !self.json {
                println!("{}  {}  {} bytes", v["sha256"].as_str().unwrap_or("?"), name, v["size"]);
            }
            out.push(v);
        }
        if self.json {
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        Ok(())
    }

    pub fn package_download(&self, repo: &str, package: &str, version: &str, file: &str, output: Option<&std::path::Path>) -> Result<()> {
        use sha2::Digest;
        let info = self.get(&format!("/api/repos/{}/packages/{}/{}", enc(repo), enc(package), enc(version)))?;
        let want = info["files"].as_array().into_iter().flatten()
            .find(|f| f["name"] == file)
            .and_then(|f| f["sha256"].as_str().map(str::to_string))
            .with_context(|| format!("{package} {version} has no file {file}"))?;
        let dest = output.map(std::path::Path::to_path_buf).unwrap_or_else(|| file.into());
        let url = format!("/api/repos/{}/packages/{}/{}/{}", enc(repo), enc(package), enc(version), enc(file));
        let res = agent(&self.url).get(&format!("{}{url}", self.url.trim_end_matches('/')))
            .set_auth(self.token.as_deref())
            .timeout(Duration::from_secs(3600))
            .call();
        let mut body = match res {
            Ok(r) => r.into_reader(),
            Err(ureq::Error::Status(status, r)) => return Err(ApiError { status, body: r.into_json().unwrap_or(Value::Null) }.into()),
            Err(e) => return Err(e).with_context(|| format!("talking to {}", self.url)),
        };
        let dir = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        let mut hash = sha2::Sha256::new();
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = std::io::Read::read(&mut body, &mut buf)?;
            if n == 0 { break; }
            hash.update(&buf[..n]);
            std::io::Write::write_all(&mut tmp, &buf[..n])?;
        }
        let got = hex::encode(hash.finalize());
        if got != want {
            bail!("{file}: sha256 {got}, the package says {want}");
        }
        tmp.persist(&dest).map_err(|e| e.error).with_context(|| format!("writing {}", dest.display()))?;
        self.print(&json!({ "file": file, "sha256": got, "path": dest }), |_| format!("{got}  {}", dest.display()));
        Ok(())
    }

    pub fn package_delete(&self, repo: &str, package: &str, version: &str) -> Result<()> {
        let v: Value = self.call("DELETE", &format!("/api/repos/{}/packages/{}/{}", enc(repo), enc(package), enc(version)), None)?.into_json()?;
        self.print(&v, |_| format!("deleted {package} {version}"));
        Ok(())
    }

    pub fn package_pin(&self, repo: &str, package: &str, version: &str, pin: bool) -> Result<()> {
        let v: Value = if pin {
            self.call("POST", &format!("/api/repos/{}/pins", enc(repo)), Some(serde_json::json!({ "package": package, "version": version })))?.into_json()?
        } else {
            self.call("DELETE", &format!("/api/repos/{}/pins/{}/{}", enc(repo), enc(package), enc(version)), None)?.into_json()?
        };
        self.print(&v, |_| format!("{} {package} {version}", if pin { "pinned" } else { "unpinned" }));
        Ok(())
    }

    pub fn package_pins(&self, repo: &str) -> Result<()> {
        let v = self.get(&format!("/api/repos/{}/pins", enc(repo)))?;
        self.print(&v, |v| {
            let rows: Vec<String> = v.as_array().into_iter().flatten()
                .map(|p| format!("{} {}  pinned by {} at {}", p["package"].as_str().unwrap_or("?"), p["version"].as_str().unwrap_or("?"), p["by"].as_str().unwrap_or("?"), p["at"].as_str().unwrap_or("?")))
                .collect();
            if rows.is_empty() { "no pins".into() } else { rows.join("\n") }
        });
        Ok(())
    }

    pub fn repo_list(&self) -> Result<()> {
        let v = self.get("/api/repos")?;
        self.print(&v, |v| {
            v.as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n")).unwrap_or_default()
        });
        Ok(())
    }

    /// `mf token add` over the API: prints the token alone (or the whole answer with --json).
    pub fn token_add(&self, user: Option<&str>, agent: &str, repos: &[String], expires: &str, read_only: bool, push: &[String], no_merge: bool) -> Result<()> {
        let mut body = json!({ "agent": agent, "expires": expires });
        if !push.is_empty() {
            body["push"] = json!(push);
        }
        if no_merge {
            body["no_merge"] = true.into();
        }
        if read_only {
            body["read_only"] = true.into();
        }
        if let Some(u) = user {
            body["user"] = u.into();
        }
        if !repos.is_empty() {
            body["repos"] = json!(repos);
        }
        let v = self.post("/api/tokens", body)?;
        if self.json {
            println!("{}", serde_json::to_string_pretty(&v)?);
        } else {
            println!("{}", v["token"].as_str().unwrap_or_default());
            let repos = v["repos"].as_array().map(|r| r.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")).unwrap_or_else(|| "all repos".into());
            let ro = if v["read_only"] == true { ", read-only" } else { "" };
            eprintln!("mf: token {} for {} as {}, {repos}{ro}, expires {}", v["id"].as_str().unwrap_or(""), v["user"].as_str().unwrap_or(""), agent, v["expires"].as_str().unwrap_or("never"));
        }
        Ok(())
    }

    pub fn token_list(&self) -> Result<()> {
        let v = self.get("/api/tokens")?;
        self.print(&v, |v| {
            v.as_array().into_iter().flatten().map(|t| {
                let who = match t["agent"].as_str() { Some(a) => format!("{a} for {}", t["user"].as_str().unwrap_or("")), None => t["user"].as_str().unwrap_or("").to_string() };
                let repos = t["repos"].as_array().map(|r| r.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")).unwrap_or_else(|| "all repos".into());
                let exp = match t["expires"].as_str() { None => "never expires".to_string(), Some(e) if t["expired"] == true => format!("EXPIRED {e}"), Some(e) => format!("expires {e}") };
                let ro = if t["read_only"] == true { ", read-only" } else { "" };
                let push = t["push"].as_array().map(|p| format!(", pushes {}", p.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(","))).unwrap_or_default();
                let nm = if t["no_merge"] == true { ", no merge" } else { "" };
                format!("{} {who} ({}) {repos}{ro}{push}{nm}, {exp}", t["id"].as_str().unwrap_or(""), t["role"].as_str().unwrap_or(""))
            }).collect::<Vec<_>>().join("\n")
        });
        Ok(())
    }

    pub fn identity_add(&self, actor: &str, provider: &str, subject: &str) -> Result<()> {
        let v = self.post("/api/identities", json!({ "actor": actor, "provider": provider, "subject": subject }))?;
        self.print(&v, |v| format!("linked {} at {}: {}", v["actor"].as_str().unwrap_or(""), v["provider"].as_str().unwrap_or(""), v["subject"].as_str().unwrap_or("")));
        Ok(())
    }

    pub fn identity_list(&self, actor: Option<&str>) -> Result<()> {
        let v = self.get(&match actor {
            Some(a) => format!("/api/identities?actor={}", enc(a)),
            None => "/api/identities".into(),
        })?;
        self.print(&v, |v| v.as_array().into_iter().flatten().map(|i| format!("{} {} {}", i["actor"].as_str().unwrap_or(""), i["provider"].as_str().unwrap_or(""), i["subject"].as_str().unwrap_or(""))).collect::<Vec<_>>().join("\n"));
        Ok(())
    }

    pub fn identity_remove(&self, actor: &str, provider: &str) -> Result<()> {
        let v = self.call("DELETE", &format!("/api/identities/{}/{}", enc(actor), enc(provider)), None)?.into_json::<Value>()?;
        self.print(&v, |_| format!("unlinked {actor} at {provider}"));
        Ok(())
    }

    pub fn token_revoke(&self, id: &str) -> Result<()> {
        let v = self.call("DELETE", &format!("/api/tokens/{}", enc(id)), None)?.into_json::<Value>()?;
        self.print(&v, |v| format!("revoked {}", v["revoked"].as_str().unwrap_or("")));
        Ok(())
    }

    pub fn repo_create(&self, name: &str) -> Result<()> {
        let v = self.post("/api/repos", json!({ "name": name }))?;
        let url = format!("{}/git/{name}.git", self.url.trim_end_matches('/'));
        self.print(&v, |_| format!("created {name}\nclone: git clone {url}"));
        Ok(())
    }

    pub fn repo_import(&self, name: &str, from: &str, branches: &[String]) -> Result<()> {
        let v = self.post("/api/repos/import", json!({ "name": name, "from": from, "branches": branches }))?;
        self.print(&v, |v| {
            let main = v["main"].as_str().unwrap_or("");
            let lfs = &v["lfs"];
            format!(
                "imported {name}: main at {}, {} branch(es), {} tag(s), {} LFS object(s){}",
                &main[..12.min(main.len())],
                v["branches"].as_array().map_or(0, Vec::len),
                v["tags"],
                lfs["objects"].as_u64().unwrap_or(0),
                // What the import couldn't bring: the objects a source no longer has, and why it
                // fetched none at all (mf-1l2.8).
                match (lfs["missing"].as_array(), lfs["note"].as_str()) {
                    (Some(m), _) if !m.is_empty() => format!(", {} not at the source ({})", m.len(), m.iter().filter_map(|o| o.as_str()).take(3).collect::<Vec<_>>().join(", ")),
                    (_, Some(note)) => format!(" ({note})"),
                    _ => String::new(),
                }
            )
        });
        Ok(())
    }

    pub fn status(&self, repo: &str, branch: &str) -> Result<()> {
        heartbeat_branch(branch);
        let v = self.get(&format!("/api/repos/{}/status?ref={}", enc(repo), enc(branch)))?;
        self.print(&v, |v| {
            let sha = v["sha"].as_str().unwrap_or("");
            let ci = match &v["ci"] {
                Value::Null => "none".to_string(),
                c => {
                    let timing = timed(c);
                    format!("{} (run {}){}", c["status"].as_str().unwrap_or("?"), c["run"], if timing.is_empty() { String::new() } else { format!(" — {timing}") })
                }
            };
            let issue = v["issue"].as_str().map(|i| format!(" (issue {i})")).unwrap_or_default();
            let mut s = format!(
                "{}{issue} at {}\nci:        {ci}\napproved:  {}\nmerged:    {}\nmergeable: {}",
                v["ref"].as_str().unwrap_or(""),
                &sha[..12.min(sha.len())],
                v["approved"],
                v["merged"],
                v["mergeable"]
            );
            for r in v["reasons"].as_array().into_iter().flatten() {
                s.push_str(&format!("\n  - {}", r.as_str().unwrap_or("")));
            }
            s
        });
        Ok(())
    }

    /// A branch's (or bead's) whole outcome history (mf-em5); with neither, --since names the batch.
    pub fn outcome(&self, repo: &str, target: Option<&str>, since: Option<&str>) -> Result<()> {
        let mut q: Vec<String> = vec![];
        if let Some(t) = target {
            q.push(format!("ref={}", enc(t)));
        }
        if let Some(s) = since {
            q.push(format!("since={}", enc(s)));
        }
        let path = format!("/api/repos/{}/outcome{}", enc(repo), if q.is_empty() { String::new() } else { format!("?{}", q.join("&")) });
        let v = self.get(&path)?;
        self.print(&v, outcome_text);
        Ok(())
    }

    fn ci(&self, repo: &str, branch: &str) -> Result<Value> {
        self.get(&format!("/api/repos/{}/ci?ref={}", enc(repo), enc(branch)))
    }

    /// The branch's CI, the server holding the answer up to `wait` seconds for a final result.
    fn ci_waiting(&self, repo: &str, branch: &str, wait: u64) -> Result<Value> {
        self.get(&format!("/api/repos/{}/ci?ref={}&wait={wait}", enc(repo), enc(branch)))
    }

    fn ci_line(v: &Value) -> String {
        let sha = v["sha"].as_str().unwrap_or("");
        match &v["ci"] {
            Value::Null => format!("{}: no CI result yet", &sha[..12.min(sha.len())]),
            c => {
                let timing = timed(c);
                format!(
                    "{}: {} (run {}, {}){}",
                    &sha[..12.min(sha.len())],
                    c["status"].as_str().unwrap_or("?"),
                    c["run"],
                    c["summary"].as_str().unwrap_or("in progress"),
                    if timing.is_empty() { String::new() } else { format!(" — {timing}") }
                )
            }
        }
    }

    pub fn ci_status(&self, repo: &str, branch: &str) -> Result<()> {
        let v = self.ci(repo, branch)?;
        let ann = self.get(&format!("/api/repos/{}/ci/annotations?ref={}", enc(repo), enc(branch))).unwrap_or(serde_json::Value::Null);
        self.print(&v, |v| {
            // A failed run's annotations come first (mf-i1t): the failed test, where, and why.
            let mut s = String::new();
            let notes = Self::annotation_lines(&ann);
            if !notes.is_empty() {
                s.push_str("annotations:\n");
                for l in notes {
                    s.push_str("  "); s.push_str(&l); s.push('\n');
                }
            }
            s.push_str(&Self::ci_line(v));
            for j in v["ci"]["jobs"].as_array().into_iter().flatten() {
                let timing = timed(j);
                s.push_str(&format!(
                    "\n  {:<9} {} ({}){}{}{}",
                    j["status"].as_str().unwrap_or("?"),
                    j["job"].as_str().unwrap_or("?"),
                    j["runs_on"].as_str().unwrap_or("?"),
                    j["summary"].as_str().map(|x| format!(" — {x}")).unwrap_or_default(),
                    j["run"].as_u64().map(|r| format!(" [run {r}]")).unwrap_or_default(),
                    if timing.is_empty() { String::new() } else { format!(" — {timing}") }
                ));
                // A job that failed lists its steps: which failed, and what never ran.
                if j["status"] == "fail" {
                    for (i, st) in j["steps"].as_array().into_iter().flatten().enumerate() {
                        s.push_str(&format!(
                            "\n      {:<8} step {}: {}{}",
                            st["status"].as_str().unwrap_or("?"),
                            i + 1,
                            st["name"].as_str().unwrap_or("?"),
                            st["duration_s"].as_u64().map(|d| format!(" ({d}s)")).unwrap_or_default()
                        ));
                    }
                }
            }
            s
        });
        Ok(())
    }

    /// Block until the branch head's CI result is final. Exits non-zero
    /// unless it passed, so agents can `mf ci wait x && ...`.
    pub fn ci_wait(&self, repo: &str, branch: &str, timeout: Duration) -> Result<bool> {
        heartbeat_branch(branch);
        let deadline = Instant::now() + timeout;
        loop {
            // The server holds the request until the result is final (up to 20 s, mf-8sr.5); an
            // older server answers at once, and the pause below keeps that from spinning.
            let left = deadline.saturating_duration_since(Instant::now()).as_secs().min(20);
            let asked = Instant::now();
            let v = self.ci_waiting(repo, branch, left)?;
            let done = v["ci"]["status"].as_str().is_some_and(|s| matches!(s, "pass" | "fail" | "error"))
                && v["ci"]["sha"] == v["sha"];
            if done {
                self.print(&v, Self::ci_line);
                return Ok(v["ci"]["status"] == "pass");
            }
            if Instant::now() >= deadline {
                self.print(&v, Self::ci_line);
                bail!("timed out waiting for CI");
            }
            if asked.elapsed() < Duration::from_secs(1) {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }

    /// A run's artifacts: listed, or one fetched to `output` (default: its own file name here).
    pub fn ci_artifact(&self, repo: &str, run: u64, job: Option<&str>, path: Option<&str>, output: Option<&std::path::Path>) -> Result<()> {
        let mut url = format!("/api/repos/{}/ci/artifact/{run}?", enc(repo));
        if let Some(j) = job {
            url.push_str(&format!("job={}&", enc(j)));
        }
        let Some(p) = path else {
            let v = self.get(&url)?;
            self.print(&v, |v| {
                let rows: Vec<String> = v.as_array().into_iter().flatten().map(|a| format!("{}  {}  {} bytes", a["job"].as_str().unwrap_or("?"), a["path"].as_str().unwrap_or("?"), a["size"])).collect();
                if rows.is_empty() { format!("run {run} kept no artifacts") } else { rows.join("\n") }
            });
            return Ok(());
        };
        url.push_str(&format!("path={}", enc(p)));
        let res = agent(&self.url).get(&format!("{}{url}", self.url.trim_end_matches('/'))).set_auth(self.token.as_deref()).timeout(Duration::from_secs(3600)).call();
        let mut body = match res {
            Ok(r) => r.into_reader(),
            Err(ureq::Error::Status(status, r)) => return Err(ApiError { status, body: r.into_json().unwrap_or(Value::Null) }.into()),
            Err(e) => return Err(e).with_context(|| format!("talking to {}", self.url)),
        };
        let dest = output.map(std::path::Path::to_path_buf).unwrap_or_else(|| p.rsplit('/').next().unwrap_or(p).into());
        let dir = dest.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        let n = std::io::copy(&mut body, &mut tmp)?;
        tmp.persist(&dest).map_err(|e| e.error)?;
        if self.json {
            println!("{}", json!({ "run": run, "path": p, "saved": dest, "size": n }));
        } else {
            println!("saved {} ({n} bytes)", dest.display());
        }
        Ok(())
    }

    /// The annotations of a CI answer, one line each (level, gate, place, title), the message
    /// below as the text it is.
    fn annotation_lines(v: &Value) -> Vec<String> {
        let mut out = vec![];
        for (job, j) in v["jobs"].as_object().into_iter().flatten() {
            out.push(format!("===== {job} (run {})", j["run"]));
            for a in j["annotations"].as_array().into_iter().flatten() {
                let place = match (a["file"].as_str(), a["line"].as_u64()) {
                    (Some(f), Some(l)) => format!(" {f}:{l}"),
                    (Some(f), None) => format!(" {f}"),
                    _ => String::new(),
                };
                let gate = a["gate"].as_str().map(|g| format!(" [{g}]")).unwrap_or_default();
                let title = a["title"].as_str().map(|t| format!(": {t}")).unwrap_or_default();
                out.push(format!("{}{gate}{place}{title}", a["level"].as_str().unwrap_or("?")));
                for l in a["message"].as_str().unwrap_or("").lines() {
                    out.push(format!("    {l}"));
                }
            }
        }
        out
    }

    pub fn ci_annotations(&self, repo: &str, rev: &str) -> Result<()> {
        let v = self.get(&format!("/api/repos/{}/ci/annotations?ref={}", enc(repo), enc(rev)))?;
        self.print(&v, |v| {
            let out = Self::annotation_lines(v);
            if out.is_empty() { format!("no annotations on {}", &v["sha"].as_str().unwrap_or("")[..12.min(v["sha"].as_str().unwrap_or("").len())]) } else { out.join("\n") }
        });
        Ok(())
    }

    /// A run's job summaries, printed as the Markdown text they are (never rendered).
    pub fn ci_summary(&self, repo: &str, run: u64, job: Option<&str>) -> Result<()> {
        let path = match job {
            Some(j) => format!("/api/repos/{}/ci/summary/{run}?job={}", enc(repo), enc(j)),
            None => format!("/api/repos/{}/ci/summary/{run}", enc(repo)),
        };
        let text = self.call("GET", &path, None)?.into_string()?;
        if self.json {
            println!("{}", json!({ "run": run, "summary": text }));
        } else {
            print!("{text}");
        }
        Ok(())
    }

    pub fn ci_log(&self, repo: &str, run: u64, job: Option<&str>, tail: Option<usize>) -> Result<()> {
        let path = match job {
            Some(j) => format!("/api/repos/{}/ci/log/{run}?job={}", enc(repo), enc(j)),
            None => format!("/api/repos/{}/ci/log/{run}", enc(repo)),
        };
        let text = self.call("GET", &path, None)?.into_string()?;
        let text = match tail {
            Some(n) => {
                let lines: Vec<&str> = text.lines().collect();
                lines[lines.len().saturating_sub(n)..].join("\n") + "\n"
            }
            None => text,
        };
        if self.json {
            println!("{}", json!({ "run": run, "log": text }));
        } else {
            print!("{text}");
        }
        Ok(())
    }

    /// The branches `targets` name, in order: a branch as given; an issue or epic id, every open
    /// branch for it in `repo`, those with fewer commits ahead of main first (a stack's ancestors).
    pub fn resolve(&self, repo: &str, targets: &[String]) -> Result<Vec<String>> {
        let mut out: Vec<String> = vec![];
        let mut queue: Option<Vec<Value>> = None;
        for t in targets {
            let looks_like_id = !t.contains('/') && t.contains('-') && crate::forge::issue_of(&format!("refs/heads/agent/{t}-x")).as_deref() == Some(t.as_str());
            if !looks_like_id {
                out.push(t.clone());
                continue;
            }
            let items = match &queue {
                Some(q) => q.clone(),
                None => {
                    let q = self.get(&format!("/api/queue?repo={}", enc(repo)))?.as_array().cloned().unwrap_or_default();
                    queue = Some(q.clone());
                    q
                }
            };
            let mut hits: Vec<&Value> = items
                .iter()
                .filter(|i| i["repo"] == repo && (i["issue"].as_str() == Some(t.as_str()) || i["epic"].as_str() == Some(t.as_str())))
                .collect();
            if hits.is_empty() {
                // Not an issue with branches: perhaps a branch with no slash in its name.
                out.push(t.clone());
                continue;
            }
            hits.sort_by_key(|i| (i["ahead"].as_u64().unwrap_or(u64::MAX), i["ref"].as_str().unwrap_or("").to_string()));
            for i in hits {
                let b = i["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/").to_string();
                if !out.contains(&b) {
                    out.push(b);
                }
            }
        }
        Ok(out)
    }

    /// `act` on each branch `targets` names (see resolve), stopping at the first that fails.
    pub fn each(&self, repo: &str, targets: &[String], verb: &str, act: impl Fn(&str) -> Result<()>) -> Result<()> {
        let branches = self.resolve(repo, targets)?;
        if branches.len() > 1 && !self.json {
            eprintln!("mf: {verb} {} branch(es), in this order: {}", branches.len(), branches.join(", "));
        }
        for (n, b) in branches.iter().enumerate() {
            if let Err(e) = act(b) {
                let rest = &branches[n + 1..];
                if rest.is_empty() {
                    return Err(e).with_context(|| format!("{verb} {b}"));
                }
                return Err(e).with_context(|| format!("{verb} stopped at {b}; not done: {}", rest.join(", ")));
            }
        }
        Ok(())
    }

    pub fn approve(&self, repo: &str, branch: &str) -> Result<()> {
        let v = self.post(&format!("/api/repos/{}/approve", enc(repo)), json!({ "ref": branch }))?;
        self.print(&v, |v| format!("approved {} at {}", v["ref"].as_str().unwrap_or(""), v["sha"].as_str().unwrap_or("")));
        Ok(())
    }

    pub fn review(&self, repo: &str, branch: &str, verdict: &str, comments: Option<String>) -> Result<()> {
        let v = self.post(
            &format!("/api/repos/{}/review", enc(repo)),
            json!({ "ref": branch, "verdict": verdict, "comments": comments }),
        )?;
        self.print(&v, |v| {
            let what = if verdict == "approve" { "approved" } else { "requested changes on" };
            format!("{what} {} at {}", v["ref"].as_str().unwrap_or(""), v["sha"].as_str().unwrap_or(""))
        });
        Ok(())
    }

    pub fn passkey_enrol(&self) -> Result<()> {
        let v = self.post("/api/passkeys/enrol", json!({}))?;
        self.print(&v, |v| format!("Open this in your browser within 10 minutes to make a passkey for {}:\n{}", v["user"].as_str().unwrap_or("?"), v["url"].as_str().unwrap_or("?")));
        Ok(())
    }

    pub fn passkey_list(&self) -> Result<()> {
        let v = self.get("/api/passkeys")?;
        self.print(&v, |v| {
            let rows: Vec<String> = v.as_array().into_iter().flatten().map(|k| format!("{}  {}  {}", k["id"].as_str().unwrap_or("?"), k["name"].as_str().unwrap_or("?"), k["created"].as_str().unwrap_or("?"))).collect();
            if rows.is_empty() { "no passkeys (mf passkey enrol)".into() } else { rows.join("\n") }
        });
        Ok(())
    }

    pub fn passkey_revoke(&self, id: &str) -> Result<()> {
        let v: Value = self.call("DELETE", &format!("/api/passkeys/{}", enc(id)), None)?.into_json()?;
        self.print(&v, |_| format!("revoked {id}"));
        Ok(())
    }

    /// Ask for an approval of `action`; with `wait`, whether it was approved in time.
    pub fn passkey_approve(&self, action: &str, wait: Option<u64>) -> Result<bool> {
        let v = self.post("/api/approvals", json!({ "action": action }))?;
        let id = v["id"].as_str().unwrap_or("").to_string();
        if !self.json {
            println!("Approve with your passkey:\n{}", v["url"].as_str().unwrap_or("?"));
        }
        let Some(secs) = wait else {
            if self.json {
                println!("{v}");
            }
            return Ok(true);
        };
        let until = Instant::now() + Duration::from_secs(secs);
        loop {
            let s = self.get(&format!("/api/approvals/{}", enc(&id)))?;
            let state = s["state"].as_str().unwrap_or("").to_string();
            if state != "waiting" || Instant::now() >= until {
                if self.json {
                    println!("{s}");
                } else {
                    println!("{state}");
                }
                return Ok(state == "approved");
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    pub fn whoami_json(&self) -> Result<Value> {
        self.get("/api/whoami")
    }

    pub fn whoami(&self) -> Result<()> {
        let v = self.get("/api/whoami")?;
        self.print(&v, |v| {
            let may = "may push any branch but main, review, merge on green CI, tag, publish and create repos";
            let who = match v["agent"].as_str() {
                Some(a) => format!("{a} for {}", v["user"].as_str().unwrap_or("?")),
                None => v["user"].as_str().unwrap_or("?").to_string(),
            };
            let mut s = format!("{who}\n{may}");
            if let Some(r) = v["repos"].as_array() {
                let names: Vec<&str> = r.iter().filter_map(Value::as_str).collect();
                s.push_str(&format!("\nonly the repos {}", names.join(", ")));
            }
            if let Some(e) = v["expires"].as_str() {
                s.push_str(&format!("\nexpires {e}"));
            }
            s
        });
        Ok(())
    }

    /// `mf prime` (mf-tj0.2): the repo's rules from main, this identity's claimed issues with their
    /// branches (CI, review, what each waits on), then the top of `bd ready`. bd's own sections
    /// are skipped, saying why, when bd isn't there.
    pub fn prime(&self, repo: &str, ready: usize) -> Result<()> {
        let p = self.get(&format!("/api/repos/{}/prime", enc(repo)))?;
        let rules = p["text"].as_str().map(str::to_string).unwrap_or_else(|| DEFAULT_PRIME.to_string());
        let actor = bd_actor();
        let claimed = bd_json(&["list", "--status", "in_progress", "--assignee", &actor, "--json"]);
        // A session starting (or compacting) is alive: renew its claims' leases.
        if let Ok(list) = &claimed {
            for id in list.as_array().into_iter().flatten().filter_map(|i| i["id"].as_str()) {
                heartbeat(id);
            }
        }
        let top = bd_json(&["ready", "--json"]);
        let queue = self.get(&format!("/api/queue?repo={}", enc(repo))).unwrap_or(Value::Null);
        if self.json {
            println!("{}", serde_json::to_string_pretty(&json!({ "repo": repo, "rules": rules, "actor": actor, "claimed": claimed.as_ref().ok(), "ready": top.as_ref().ok(), "queue": queue }))?);
            return Ok(());
        }
        println!("{}", rules.trim_end());
        println!("\n## Your claimed issues ({actor})");
        match &claimed {
            Err(e) => println!("(bd: {e})"),
            Ok(v) if v.as_array().is_none_or(|a| a.is_empty()) => println!("none"),
            Ok(v) => {
                for i in v.as_array().into_iter().flatten() {
                    let id = i["id"].as_str().unwrap_or("?");
                    println!("- {id} P{} {}", i["priority"], i["title"].as_str().unwrap_or(""));
                    let mine: Vec<&Value> = queue.as_array().into_iter().flatten().filter(|b| b["issue"].as_str() == Some(id)).collect();
                    if mine.is_empty() {
                        println!("    no branch yet");
                    }
                    for b in mine {
                        let ci = b["ci"].as_str().unwrap_or("none");
                        let verdict = b["verdict"].as_str().map(|v| format!(", review {v}")).unwrap_or_default();
                        println!("    {} CI {ci}{verdict}: {}", b["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/"), b["why"].as_str().unwrap_or(""));
                    }
                }
            }
        }
        println!("\n## Ready (bd ready, top {ready})");
        match &top {
            Err(e) => println!("(bd: {e})"),
            Ok(v) => {
                let items: Vec<&Value> = v.as_array().into_iter().flatten().filter(|i| i["issue_type"] != "epic").take(ready).collect();
                if items.is_empty() {
                    println!("none");
                }
                for i in items {
                    println!("- {} P{} {}", i["id"].as_str().unwrap_or("?"), i["priority"], i["title"].as_str().unwrap_or(""));
                }
            }
        }
        Ok(())
    }

    pub fn queue(&self, repo: Option<&str>, by_state: bool) -> Result<()> {
        let path = match repo {
            Some(r) => format!("/api/queue?repo={}", enc(r)),
            None => "/api/queue".to_string(),
        };
        let v = self.get(&path)?;
        if !by_state {
            self.print(&v, queue_by_issue);
            return Ok(());
        }
        self.print(&v, queue_by_state);
        Ok(())
    }

    /// Block until something happens to the branch: CI finishes on its head,
    /// a new review verdict lands, it is merged, or its head moves. Prints the
    /// event and the branch's state; returns false on timeout.
    pub fn wait(&self, repo: &str, branch: &str, timeout: Duration) -> Result<bool> {
        let snapshot = |c: &Client| -> Result<(Value, Value)> {
            let st = c.get(&format!("/api/repos/{}/status?ref={}", enc(repo), enc(branch)))?;
            let rv = c.get(&format!("/api/repos/{}/review?ref={}", enc(repo), enc(branch)))?;
            Ok((st, rv))
        };
        let ci_final = |st: &Value| {
            st["ci"]["sha"] == st["sha"]
                && st["ci"]["status"].as_str().is_some_and(|s| matches!(s, "pass" | "fail" | "error"))
        };
        let (st0, rv0) = snapshot(self)?;
        // What already happened and still needs the agent counts too: a merge,
        // or "changes" on the head that came after the latest review request.
        // Only "changes" needs the agent; after an approval it waits for the merge.
        let unanswered_verdict = |st: &Value, rv: &Value| {
            rv["for_head"] == true && st["verdict_since_request"] == true && rv["review"]["verdict"] == "changes"
        };
        let already = if st0["merged"] == true {
            Some("merged")
        } else if unanswered_verdict(&st0, &rv0) {
            Some("review")
        } else {
            None
        };
        if already.is_none() {
            // Anything from here on wakes it (a test, or a person, can act once this is said).
            eprintln!("mf: waiting from here on");
        }
        let deadline = Instant::now() + timeout;
        let mut first = true;
        loop {
            let (st, rv) = if first && already.is_some() {
                (st0.clone(), rv0.clone())
            } else {
                std::thread::sleep(Duration::from_secs(2));
                snapshot(self)?
            };
            let event = if first && already.is_some() {
                already
            } else if st["merged"] == true && st0["merged"] != true {
                Some("merged")
            } else if st["sha"] != st0["sha"] {
                Some("moved")
            } else if rv["review"] != rv0["review"] || rv["threads"] != rv0["threads"] {
                Some("review")
            } else if ci_final(&st) && st["ci"] != st0["ci"] {
                Some("ci")
            } else {
                None
            };
            first = false;
            if let Some(event) = event {
                let v = json!({ "event": event, "status": st, "review": rv["review"] });
                self.print(&v, |v| {
                    let detail = match event {
                        "ci" => format!("CI {}", v["status"]["ci"]["status"].as_str().unwrap_or("?")),
                        "review" => format!(
                            "{} by {} — run: mf review show {branch}",
                            v["review"]["verdict"].as_str().unwrap_or("?"),
                            v["review"]["actor"].as_str().unwrap_or("?")
                        ),
                        "merged" => match v["status"]["issue"].as_str() {
                            Some(i) => format!("merged (mf says so on {i}; closing it is its coordinator's)"),
                            None => "merged".to_string(),
                        },
                        _ => format!("head moved to {}", v["status"]["sha"].as_str().unwrap_or("?")),
                    };
                    format!("{event}: {detail}")
                });
                return Ok(true);
            }
            if Instant::now() >= deadline {
                if self.json {
                    println!("{}", json!({ "event": "timeout" }));
                } else {
                    println!("timeout: nothing changed");
                }
                return Ok(false);
            }
        }
    }

    pub fn ci_run(&self, repo: &str, branch: &str, first: bool) -> Result<()> {
        heartbeat_branch(branch);
        let v = self.post(&format!("/api/repos/{}/ci/run", enc(repo)), json!({ "ref": branch, "first": first }))?;
        self.print(&v, |v| {
            let sha = v["sha"].as_str().unwrap_or("");
            let state = match (v["already"] == true, v["first"] == true, first) {
                (_, true, _) => "CI queued first, ahead of everything waiting",
                (true, false, true) => "already running (nothing waits to move)",
                (true, _, _) => "already queued or running",
                _ => "CI queued",
            };
            format!("{} at {}: {state} (mf ci wait {branch})", v["ref"].as_str().unwrap_or(""), &sha[..12.min(sha.len())])
        });
        Ok(())
    }

    pub fn request_review(&self, repo: &str, branch: &str, note: Option<String>, replaces: Option<String>) -> Result<()> {
        heartbeat_branch(branch);
        let v = self.post(&format!("/api/repos/{}/request", enc(repo)), json!({ "ref": branch, "note": note, "replaces": replaces }))?;
        self.print(&v, |v| {
            let sha = v["sha"].as_str().unwrap_or("");
            let again = if v["already"] == true { " (already requested)" } else { "" };
            format!("review requested for {} at {}{again}", v["ref"].as_str().unwrap_or(""), &sha[..12.min(sha.len())])
        });
        Ok(())
    }

    /// Acts on a review thread (open, reply, addressed, resolve, dismiss, reopen); `v` is the body.
    pub fn review_thread(&self, repo: &str, v: Value) -> Result<()> {
        let act = v["act"].as_str().unwrap_or("").to_string();
        let r = self.post(&format!("/api/repos/{}/review/threads", enc(repo)), v)?;
        self.print(&r, |r| {
            let t = &r["thread"];
            let what = match act.as_str() {
                "open" => "opened",
                "reply" => "replied on",
                "addressed" => "marked addressed:",
                "resolve" => "resolved",
                "dismiss" => "dismissed",
                _ => "reopened",
            };
            format!("{what} {} on {} ({})", t["id"].as_str().unwrap_or("?"), r["ref"].as_str().unwrap_or(""), t["state"].as_str().unwrap_or(""))
        });
        Ok(())
    }

    pub fn review_threads(&self, repo: &str, branch: &str, open: bool) -> Result<()> {
        let v = self.get(&format!("/api/repos/{}/review/threads?ref={}{}", enc(repo), enc(branch), if open { "&open=1" } else { "" }))?;
        self.print(&v, |v| {
            let ts = v["threads"].as_array().cloned().unwrap_or_default();
            if ts.is_empty() {
                return format!("{}: no {}threads", v["ref"].as_str().unwrap_or(""), if open { "open " } else { "" });
            }
            let mut s = String::new();
            for t in ts {
                let at = match t["anchor"].as_object() {
                    Some(a) => {
                        let p = a["path"].as_str().unwrap_or("?");
                        // No lines: the thread is on the whole file (mf-1l2.4).
                        let lines = match a.get("lines") {
                            Some(l) => {
                                let (x, y) = (l[0].as_u64().unwrap_or(0), l[1].as_u64().unwrap_or(0));
                                format!("{p}:{}", if x == y { x.to_string() } else { format!("{x}-{y}") })
                            }
                            None => p.to_string(),
                        };
                        format!("{lines} at {}", &a["commit"].as_str().unwrap_or("")[..12.min(a["commit"].as_str().unwrap_or("").len())])
                    }
                    None => "the whole branch".into(),
                };
                // Where its lines are now (mf-t50.4): moved with the code, or outdated.
                let now = match t["now"].as_object() {
                    Some(n) if n["outdated"] == true => match n["path"].as_str() {
                        Some(_) => ", outdated: those lines have changed since".to_string(),
                        None => ", outdated: the file is gone".to_string(),
                    },
                    Some(n) => {
                        let p = n["path"].as_str().unwrap_or("?");
                        let same = Some(p) == t["anchor"].get("path").and_then(Value::as_str) && n.get("lines") == t["anchor"].get("lines");
                        if same {
                            String::new()
                        } else {
                            match n.get("lines") {
                                Some(l) => {
                                    let (x, y) = (l[0].as_u64().unwrap_or(0), l[1].as_u64().unwrap_or(0));
                                    format!(", now {p}:{}", if x == y { format!("{x}") } else { format!("{x}-{y}") })
                                }
                                None => format!(", now {p}"),
                            }
                        }
                    }
                    None => String::new(),
                };
                s.push_str(&format!("{} {} on {at}{now}\n", t["id"].as_str().unwrap_or("?"), t["state"].as_str().unwrap_or("?")));
                if let Some(snip) = t["anchor"].get("snippet").and_then(Value::as_str) {
                    for l in snip.lines() {
                        s.push_str(&format!("    | {l}\n"));
                    }
                }
                for m in t["messages"].as_array().cloned().unwrap_or_default() {
                    let by = m["by"].as_str().unwrap_or("?");
                    let body = m["body"].as_str().unwrap_or("").trim_end();
                    let extra = m["commit"].as_str().map(|c| format!(" in {}", &c[..12.min(c.len())])).unwrap_or_default();
                    s.push_str(&format!("  {} {by}{extra}: {}\n", m["kind"].as_str().unwrap_or("?"), body.replace('\n', "\n    ")));
                }
            }
            s.trim_end().to_string()
        });
        Ok(())
    }

    pub fn review_show(&self, repo: &str, branch: &str) -> Result<()> {
        let v = self.get(&format!("/api/repos/{}/review?ref={}", enc(repo), enc(branch)))?;
        self.print(&v, |v| {
            let r = &v["review"];
            // Threads still to act on (mf-t50.3), after the verdict or alone.
            let n = v["threads"].as_array().map_or(0, Vec::len);
            let threads = if n == 0 { String::new() } else { format!("\n\n{n} thread(s) to act on: mf review threads {branch} --open") };
            if r.is_null() {
                return format!("{}: no review yet{threads}", v["ref"].as_str().unwrap_or(""));
            }
            let sha = v["reviewed"].as_str().unwrap_or("");
            let verdict = if r["verdict"] == "approve" { "approved" } else { "changes requested" };
            let when = match v["commits_since"].as_u64() {
                Some(0) => "on the head commit".to_string(),
                Some(n) => format!("{n} commit(s) before the head"),
                None => String::new(),
            };
            let mut s = format!(
                "{verdict} by {}{} on {} ({when}, {})",
                r["actor"].as_str().unwrap_or("?"),
                r["on_behalf_of"].as_str().filter(|b| Some(*b) != r["actor"].as_str()).map(|b| format!(" for {b}")).unwrap_or_default(),
                &sha[..12.min(sha.len())],
                r["at"].as_str().unwrap_or("")
            );
            if let Some(c) = r["comments"].as_str() {
                s.push_str("\n\n");
                s.push_str(c.trim_end());
            }
            s.push_str(&threads);
            s
        });
        Ok(())
    }

    pub fn ci_drain(&self, on: bool, in_turn: bool) -> Result<Value> {
        self.post("/api/ci/drain", json!({ "drain": on, "in_turn": in_turn }))
    }

    pub fn ci_drain_state(&self) -> Result<Value> {
        self.get("/api/ci/drain")
    }

    /// Owns a batch's failure for a branch (mf-26o): mf drops it with `why` and retests the rest.
    pub fn own(&self, repo: &str, branch: &str, why: &str) -> Result<()> {
        let v = self.post(&format!("/api/repos/{}/merge-queue/own", enc(repo)), json!({ "ref": branch, "why": why }))?;
        self.print(&v, |v| format!("{} left the merge queue: {}", v["dropped"]["ref"].as_str().unwrap_or(branch).trim_start_matches("refs/heads/"), v["dropped"]["why"].as_str().unwrap_or("")));
        Ok(())
    }

    pub fn merge_queue(&self, repo: &str, branches: &[String], first: bool, force: bool) -> Result<()> {
        for b in branches {
            heartbeat_branch(b);
        }
        let v = self.post(&format!("/api/repos/{}/merge-queue", enc(repo)), json!({ "refs": branches, "first": first, "force": force }))?;
        self.print(&v, |v| {
            v["queue"].as_array().into_iter().flatten().map(|q| {
                let e = &q["entry"];
                format!("#{} {} — {}", q["place"], e["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/"), e["why"].as_str().unwrap_or(""))
            }).collect::<Vec<_>>().join("\n")
        });
        Ok(())
    }

    /// Record a `--when-green` request (mf-6ub): a branch whose own CI already passed joins the
    /// queue now; one still running is queued when that head passes.
    pub fn merge_queue_when_green(&self, repo: &str, branches: &[String]) -> Result<()> {
        for b in branches {
            heartbeat_branch(b);
        }
        let v = self.post(&format!("/api/repos/{}/merge-queue", enc(repo)), json!({ "refs": branches, "when_green": true }))?;
        self.print(&v, |v| {
            let mut said: Vec<String> = v["queue"].as_array().into_iter().flatten().map(|q| {
                let e = &q["entry"];
                format!("#{} {} — {}", q["place"], e["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/"), e["why"].as_str().unwrap_or(""))
            }).collect();
            said.extend(v["when_green"].as_array().into_iter().flatten().map(|w| {
                format!("{} — queues when its CI passes (asked by {} at {})", w["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/"), w["by"].as_str().unwrap_or("?"), w["at"].as_str().unwrap_or("?"))
            }));
            said.join("\n")
        });
        Ok(())
    }

    pub fn merge(&self, repo: &str, branch: &str) -> Result<()> {
        heartbeat_branch(branch);
        let v = self.post(&format!("/api/repos/{}/merge", enc(repo)), json!({ "ref": branch }))?;
        self.print(&v, |v| {
            let mut s = format!("main is now {}", v["merged"].as_str().unwrap_or(""));
            if let Some(next) = v["next"].as_str() {
                s.push_str(&format!("\nnext: {next}"));
            }
            s
        });
        Ok(())
    }
}

/// A duration as people say it: seconds, then minutes and hours once they read better.
fn span(s: u64) -> String {
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    if h > 0 {
        if m > 0 { format!("{h}h{m}m") } else { format!("{h}h") }
    } else if m > 0 {
        if sec > 0 { format!("{m}m{sec}s") } else { format!("{m}m") }
    } else {
        format!("{sec}s")
    }
}

/// How long something waited and then ran, never as one total (mf-og6). An old note without the
/// split still shows its one duration.
fn timed_parts(waited_s: Option<u64>, ran_s: Option<u64>, duration_s: Option<u64>) -> String {
    match (waited_s, ran_s) {
        (Some(w), Some(r)) => format!("ran {} after waiting {}", span(r), span(w)),
        _ => duration_s.map(|d| format!("took {}", span(d))).unwrap_or_default(),
    }
}

fn timed(v: &Value) -> String {
    timed_parts(v["waited_s"].as_u64(), v["ran_s"].as_u64(), v["duration_s"].as_u64())
}

/// How long a queued branch has waited and run so far, never as one total: a finished run from
/// its note's split, a running one from its queued/started time to its job box's start and then
/// to now.
fn queue_timing(i: &Value) -> String {
    let finished = timed_parts(i["ci_waited_s"].as_u64(), i["ci_ran_s"].as_u64(), i["ci_duration_s"].as_u64());
    if !finished.is_empty() {
        return finished;
    }
    let at = |s: &str| chrono::DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp());
    let from = i["queued_at"].as_str().or(i["ci_started"].as_str());
    match (i["ci"].as_str(), from.and_then(at), i["ci_running_since"].as_str().and_then(at)) {
        (Some("running"), Some(from), Some(box_start)) => {
            let ran = (chrono::Utc::now().timestamp() - box_start).max(0) as u64;
            format!("ran {} after waiting {}", span(ran), span((box_start - from).max(0) as u64))
        }
        (Some("queued") | Some("running"), Some(from), _) => format!("waiting {}", span((chrono::Utc::now().timestamp() - from).max(0) as u64)),
        _ => String::new(),
    }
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

/// A branch's merge state, as one phrase (mf-grr.2).
fn merge_phrase(i: &Value) -> Option<String> {
    match i["merge"].as_str()? {
        "ready" => Some("on main's head".into()),
        "behind" => Some(format!("{} behind main, merges cleanly", i["behind"].as_u64().unwrap_or(0))),
        "conflicts" => {
            let files: Vec<&str> = i["conflicts"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let shown = files.iter().take(4).copied().collect::<Vec<_>>().join(", ");
            let more = if files.len() > 4 { format!(" and {} more", files.len() - 4) } else { String::new() };
            Some(format!("conflicts with main: {shown}{more}"))
        }
        other => Some(other.to_string()),
    }
}

/// `mf queue`'s default view (mf-grr.1): each repo's branches under their issue, issues under
/// their epic, with counts; each branch with what it waits on and how it stands against main.
/// Branches no one has run CI on are counted, not listed (`--json` lists them).
/// Where a repo keeps its session rules, read from main (mf prime).
pub const PRIME_PATH: &str = ".mf/prime.md";

/// mf prime's rules for a repo without .mf/prime.md on main.
const DEFAULT_PRIME: &str = "# Working here\n\n\
- Claim an issue before you start (bd update <id> --claim) and work on agent/<id>-<slug>.\n\
- Push your branch; CI runs on every push. main moves only by mf merge, on green CI and a fast-forward.\n\
- mf queue shows what each branch waits on; mf merge --queue lands siblings in turn.\n\
- Close your issue with what you did (bd close <id> --reason ...) once it is merged.\n";

/// The actor bd records for claims: $BEADS_ACTOR, else git's user.name, else $USER (as bd's --actor says).
fn bd_actor() -> String {
    if let Ok(a) = std::env::var("BEADS_ACTOR") {
        if !a.is_empty() {
            return a;
        }
    }
    let git = std::process::Command::new("git").args(["config", "user.name"]).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| !s.is_empty());
    git.or_else(|| std::env::var("USER").ok()).unwrap_or_default()
}

/// Renew the lease on a claimed issue (mf-tj0.5): best effort and silent. bd's lease is short
/// (5 minutes) and the beads server reclaims leases stale for two hours, so a live session's
/// mf commands keep its claim; a dead session's comes back to `bd ready`.
pub fn heartbeat(issue: &str) {
    let bd = std::env::var("MF_BD").unwrap_or_else(|_| "bd".into());
    let Ok(mut child) = std::process::Command::new(&bd).args(["heartbeat", issue]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn() else { return };
    // Never hold the command up for long: a server that doesn't answer is skipped.
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Renew the lease on the issue a branch works on (`agent/<issue>-…`), if it names one.
pub fn heartbeat_branch(branch: &str) {
    let full = if branch.starts_with("refs/") { branch.to_string() } else { format!("refs/heads/{branch}") };
    if let Some(issue) = crate::forge::issue_of(&full) {
        heartbeat(&issue);
    }
}

/// A bd command's JSON, or why it couldn't be had.
fn bd_json(args: &[&str]) -> std::result::Result<Value, String> {
    let bd = std::env::var("MF_BD").unwrap_or_else(|_| "bd".into());
    let o = std::process::Command::new(&bd).args(args).output().map_err(|e| format!("{bd} isn't available here ({e})"))?;
    if !o.status.success() {
        return Err(String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("failed").to_string());
    }
    serde_json::from_slice(&o.stdout).map_err(|e| format!("unreadable output: {e}"))
}

pub fn queue_by_state(v: &Value) -> String {
    let items = v.as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        return "nothing open".to_string();
    }
    let mut out = vec![];
    for (key, title) in [
        ("review", "Needs your review"),
        ("queue", "In the merge queue"),
        ("merge", "Ready to merge"),
        ("ci", "Waiting on CI"),
        ("agent", "Waiting on the agent"),
        ("run", "No CI yet"),
    ] {
        let mut group: Vec<_> = items.iter().filter(|i| i["waiting_on"] == key).collect();
        if group.is_empty() {
            continue;
        }
        // A reviewer picks the oldest request first (mf-a2w), not the queue's repo order.
        if key == "review" {
            group.sort_by(|a, b| a["requested_at"].as_str().unwrap_or("").cmp(b["requested_at"].as_str().unwrap_or("")));
        }
        out.push(format!("{title}:"));
        // Branches that never had CI can be many (an import's): show a few.
        let show = if key == "run" { 10 } else { group.len() };
        if group.len() > show {
            out.push(format!("  ({} branches; the first {show}, all with --json)", group.len()));
        }
        for i in group.into_iter().take(show) {
            let branch = i["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/");
            let sha = i["sha"].as_str().unwrap_or("");
            let extra = review_entry_notes(i);
            out.push(format!(
                "  {}/{branch} {} — {}{}",
                i["repo"].as_str().unwrap_or(""),
                &sha[..8.min(sha.len())],
                i["why"].as_str().unwrap_or(""),
                if extra.is_empty() { String::new() } else { format!("; {extra}") }
            ));
        }
    }
    out.join("\n")
}

/// What a reviewer needs on a row beyond its state (mf-nqs): what the last verdict was on and how
/// much the author added since, merges of main counted apart, whether the branch moved since its
/// request, and the request's note (its first line: a row is one line).
fn review_entry_notes(i: &Value) -> String {
    let mut parts: Vec<String> = vec![];
    if let (Some(v), Some(s)) = (i["last_verdict"].as_object(), i["since"].as_object()) {
        let sha = v["sha"].as_str().unwrap_or("");
        let (commits, merges) = (s["commits"].as_u64().unwrap_or(0), s["merges"].as_u64().unwrap_or(0));
        let commits_said = if commits == 1 { "1 commit".to_string() } else { format!("{commits} commits") };
        let merges_said = match merges {
            0 => String::new(),
            1 => " (1 merge of main)".to_string(),
            n => format!(" ({n} merges of main)"),
        };
        parts.push(format!("since {} on {}: {commits_said}{merges_said}", v["kind"].as_str().unwrap_or("a verdict"), &sha[..12.min(sha.len())]));
    }
    if i["pushed_since_request"] == true {
        parts.push("pushed since request".to_string());
    }
    if let Some(n) = i["note"].as_str().and_then(|n| n.lines().find(|l| !l.trim().is_empty())) {
        parts.push(format!("note: {n}"));
    }
    parts.join("; ")
}

pub fn queue_by_issue(v: &Value) -> String {
    use std::collections::BTreeMap;
    let items = v.as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        return "nothing open".to_string();
    }
    // repo -> epic (or "") -> issue (or "") -> branches
    let mut tree: BTreeMap<String, BTreeMap<String, BTreeMap<String, Vec<&Value>>>> = BTreeMap::new();
    let mut idle: BTreeMap<String, usize> = BTreeMap::new();
    for i in &items {
        let repo = i["repo"].as_str().unwrap_or("").to_string();
        if i["waiting_on"] == "run" {
            *idle.entry(repo).or_default() += 1;
            continue;
        }
        let issue = i["issue"].as_str().unwrap_or("").to_string();
        // The server says; an older one doesn't, and the id says the same (mf-7b2.13 is under mf-7b2).
        let epic = i["epic"].as_str().map(str::to_string).or_else(|| crate::forge::epic_of(&issue)).unwrap_or_else(|| issue.clone());
        tree.entry(repo).or_default().entry(epic).or_default().entry(issue).or_default().push(i);
    }
    let mut out = vec![];
    let repos: std::collections::BTreeSet<&String> = tree.keys().chain(idle.keys()).collect();
    for repo in repos {
        out.push(format!("{repo}:"));
        if let Some(epics) = tree.get(repo) {
            // Branches with no issue last.
            let mut keys: Vec<&String> = epics.keys().collect();
            keys.sort_by_key(|k| (k.is_empty(), (*k).clone()));
            for epic in keys {
                let issues = &epics[epic];
                let n: usize = issues.values().map(Vec::len).sum();
                let label = if epic.is_empty() { "no issue".to_string() } else { epic.clone() };
                let what = if issues.len() > 1 || issues.keys().any(|k| k != epic) {
                    format!("{label}: {} issue(s), {n} branch(es)", issues.len())
                } else {
                    format!("{label}: {n} branch(es)")
                };
                out.push(format!("  {what}"));
                for (issue, branches) in issues {
                    let indent = if issue != epic && !issue.is_empty() {
                        out.push(format!("    {issue}"));
                        "      "
                    } else {
                        "    "
                    };
                    for i in branches {
                        let branch = i["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/");
                        let sha = i["sha"].as_str().unwrap_or("");
                        let mut said = i["why"].as_str().unwrap_or("").to_string();
                        if let Some(m) = merge_phrase(i) {
                            said = format!("{said}; {m}");
                        }
                        if let Some(q) = i["merge_queue"].as_object() {
                            said = format!("{said}; merge queue #{}: {}", q["place"], q["why"].as_str().unwrap_or(""));
                        }
                        if let Some(d) = i["dropped"].as_str() {
                            said = format!("{said}; dropped from the merge queue: {d}");
                        }
                        let timing = queue_timing(i);
                        if !timing.is_empty() {
                            said = format!("{said}; {timing}");
                        }
                        out.push(format!("{indent}{branch} {} — {said}", &sha[..8.min(sha.len())]));
                    }
                }
            }
        }
        if let Some(n) = idle.get(repo) {
            out.push(format!("  and {n} branch(es) with no CI yet (mf ci run starts one; --json lists them)"));
        }
    }
    out.join("\n")
}

fn outcome_text(v: &Value) -> String {
    let branches = v["branches"].as_array().cloned().unwrap_or_default();
    if branches.is_empty() {
        return "no branches in this history".to_string();
    }
    let mut out = vec![];
    for b in branches {
        let name = b["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/");
        let issue = b["issue"].as_str().map(|i| format!(" ({i})")).unwrap_or_default();
        out.push(format!("{name}{issue}"));
        for h in b["heads"].as_array().into_iter().flatten() {
            let sha = h["sha"].as_str().unwrap_or("");
            let at = h["at"].as_str().unwrap_or("time unknown");
            out.push(format!("  head {} pushed/seen {}", &sha[..12.min(sha.len())], at));
            for r in h["runs"].as_array().into_iter().flatten() {
                let failed: Vec<String> = r["failed_jobs"].as_array().into_iter().flatten().map(|j| format!("{} {}", j["job"].as_str().unwrap_or("?"), j["status"].as_str().unwrap_or("?"))).collect();
                let timing = timed(r);
                out.push(format!(
                    "    CI run {} {} (started {}){}{}{}",
                    r["run"],
                    r["status"].as_str().unwrap_or("?"),
                    r["started"].as_str().unwrap_or("?"),
                    r["summary"].as_str().map(|s| format!(": {s}")).unwrap_or_default(),
                    if timing.is_empty() { String::new() } else { format!("; {timing}") },
                    if failed.is_empty() { String::new() } else { format!("; failed: {}", failed.join(", ")) }
                ));
            }
            for r in h["reviews"].as_array().into_iter().flatten() {
                let who = match r["on_behalf_of"].as_str() {
                    Some(b) => format!("{} for {b}", r["actor"].as_str().unwrap_or("?")),
                    None => r["actor"].as_str().unwrap_or("?").to_string(),
                };
                let said = r["comments"].as_str().and_then(|c| c.lines().next()).map(|l| format!(" — {l}")).unwrap_or_default();
                out.push(format!("    review {} by {who} at {}{said}", r["verdict"].as_str().unwrap_or("?"), r["at"].as_str().unwrap_or("?")));
            }
        }
        for q in b["queue"].as_array().into_iter().flatten() {
            let when = q["dropped_at"].as_str().or(q["at"].as_str()).or(q["added"].as_str()).unwrap_or("?");
            let cand = q["candidate"].as_str().map(|s| format!(" {}", &s[..12.min(s.len())])).unwrap_or_default();
            out.push(format!("  queue {} at {when}{cand}: {}", q["state"].as_str().unwrap_or("?"), q["why"].as_str().unwrap_or("")));
        }
        for m in b["merges"].as_array().into_iter().flatten() {
            let who = m["on_behalf_of"].as_str().map(|x| format!("{} for {x}", m["by"].as_str().unwrap_or("?"))).unwrap_or_else(|| m["by"].as_str().unwrap_or("?").to_string());
            out.push(format!("  merged {} into main at {} by {who}", &m["sha"].as_str().unwrap_or("")[..12.min(m["sha"].as_str().unwrap_or("").len())], m["at"].as_str().unwrap_or("?")));
        }
        for f in b["main_broken_by"].as_array().into_iter().flatten() {
            // The green run that ended the red streak says this merge broke main (mf-7ki): name
            // the fix, so the branch's history reads as what happened, not just what failed.
            let cut = |s: &Value| s.as_str().map(|s| s[..12.min(s.len())].to_string()).unwrap_or_else(|| "?".into());
            let how = match f["how"].as_str() {
                Some("revert") => "a revert",
                _ => "a fix-forward",
            };
            out.push(format!("  broke main: merge {} (main red at {}, run {}), fixed by {} {}", cut(&f["sha"]), cut(&f["red"]), f["run"], how, cut(&f["fix"])));
        }
        for r in b["reverts"].as_array().into_iter().flatten() {
            out.push(format!("  reverted by {} at {}: {}", &r["sha"].as_str().unwrap_or("")[..12.min(r["sha"].as_str().unwrap_or("").len())], r["at"].as_str().unwrap_or("?"), r["subject"].as_str().unwrap_or("")));
        }
    }
    out.join("\n")
}

/// Where a client command's token comes from (mf-i0f.2, mf-7b2.2): MF_TOKEN, else the file
/// MF_TOKEN_FILE names, else none at all when MF_TOKEN_INJECTED=1 (in a wicket box whose egress
/// adds the Authorization header, so the box never holds the token).
pub fn token_from_env() -> Result<Option<String>> {
    if let Ok(t) = std::env::var("MF_TOKEN") {
        if !t.trim().is_empty() {
            return Ok(Some(t.trim().to_string()));
        }
    }
    if let Some(f) = std::env::var_os("MF_TOKEN_FILE") {
        let t = std::fs::read_to_string(&f).with_context(|| format!("reading MF_TOKEN_FILE ({})", std::path::Path::new(&f).display()))?;
        if t.trim().is_empty() {
            anyhow::bail!("MF_TOKEN_FILE ({}) is empty", std::path::Path::new(&f).display());
        }
        return Ok(Some(t.trim().to_string()));
    }
    if std::env::var("MF_TOKEN_INJECTED").as_deref() == Ok("1") {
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

/// The HTTP agent every client command uses. With `MF_CA_FILE` set (a PEM
/// file), it trusts exactly the certificates in it, e.g. mf's self-signed
/// certificate for home1.local; otherwise the usual public roots.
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
mod tests {
    use super::{outcome_text, queue_by_state, server_of};
    use serde_json::json;

    #[test]
    fn a_ci_line_says_how_long_it_ran_after_waiting_never_one_total() {
        let v = json!({"sha": "abcdef012345", "ci": {"status": "pass", "run": 3, "summary": "green", "waited_s": 574, "ran_s": 71, "duration_s": 645}});
        let s = super::Client::ci_line(&v);
        assert!(s.contains("ran 1m11s after waiting 9m34s"), "{s}");
        assert!(!s.contains("645"), "one combined total isn't shown: {s}");
        // An older note has no split, and still shows its own duration.
        let old = json!({"sha": "abcdef012345", "ci": {"status": "pass", "run": 3, "summary": "green", "duration_s": 645}});
        let s = super::Client::ci_line(&old);
        assert!(s.contains("took 10m45s") && !s.contains("after waiting"), "{s}");
    }

    #[test]
    fn an_annotation_line_leads_with_the_failed_test_and_where() {
        // mf-i1t: `mf ci status` puts a failed run's annotations first: failed test, where, why.
        let v = json!({"sha": "abcdef012345", "jobs": {"ci/test": {"run": 9, "annotations": [
            {"level": "error", "gate": "tests", "title": "test b::fails failed", "file": "src/b.rs", "line": 42, "message": "test b::fails failed at src/b.rs:42: left: 1\nright: 2"}
        ]}}});
        let lines = super::Client::annotation_lines(&v);
        assert!(lines[0].contains("ci/test"), "{lines:?}");
        assert!(lines[1].contains("error [tests] src/b.rs:42: test b::fails failed") && lines[2].contains("left: 1"), "{lines:?}");
    }

    #[test]
    fn a_queue_line_says_how_long_a_run_ran_after_waiting() {
        let v = json!([{
            "repo": "r", "ref": "refs/heads/agent/mf-og6", "sha": "abcdef012345", "issue": "mf-og6",
            "why": "green: ready to merge", "waiting_on": "merge", "ci_waited_s": 574, "ci_ran_s": 71, "ci_duration_s": 645
        }]);
        let s = super::queue_by_issue(&v);
        assert!(s.contains("ran 1m11s after waiting 9m34s"), "{s}");
        assert!(!s.contains("645"), "one combined total isn't shown: {s}");
    }

    #[test]
    fn a_queue_line_says_how_long_a_running_branch_has_run_after_waiting() {
        // A running branch has no note split yet: its job box's live start and its queue time
        // say how long it has run and waited so far.
        let now = chrono::Utc::now();
        let q = (now - chrono::Duration::seconds(645)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let b = (now - chrono::Duration::seconds(71)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let v = json!([{
            "repo": "r", "ref": "refs/heads/agent/mf-og6", "sha": "abcdef012345", "issue": "mf-og6",
            "why": "CI has not finished", "waiting_on": "ci", "ci": "running", "queued_at": q, "ci_running_since": b
        }]);
        let s = super::queue_by_issue(&v);
        assert!(s.contains("ran 1m1") && s.contains("after waiting 9m3"), "{s}");
        assert!(s.contains("; ran ") && !s.contains("; took "), "{s}");
    }

    #[test]
    fn an_outcome_run_says_how_long_it_ran_after_waiting() {
        let v = json!({"branches": [{
            "ref": "refs/heads/agent/mf-og6", "issue": "mf-og6",
            "heads": [{"sha": "abcdef012345", "at": "2026-12-09T19:00:00Z", "runs": [{
                "run": 3, "status": "pass", "started": "2026-12-09T19:00:00Z", "summary": "green",
                "waited_s": 574, "ran_s": 71, "duration_s": 645
            }], "reviews": []}]
        }]});
        let s = super::outcome_text(&v);
        assert!(s.contains("ran 1m11s after waiting 9m34s"), "{s}");
        assert!(!s.contains("645"), "one combined total isn't shown: {s}");
    }

    #[test]
    fn the_by_state_queue_names_the_merge_queue_and_puts_the_oldest_request_first() {
        // mf-a2w: a reviewer picks their work from what mf says is ready, so the by-state view has
        // a merge-queue group, and review requests oldest first.
        let items = serde_json::json!([
            { "repo": "r", "ref": "refs/heads/agent/new", "sha": "bbbbbbbb", "waiting_on": "review", "why": "review requested 2026-12-10T09:00:00Z", "requested_at": "2026-12-10T09:00:00Z" },
            { "repo": "r", "ref": "refs/heads/agent/q", "sha": "cccccccc", "waiting_on": "queue", "why": "in the merge queue, place 1", "requested_at": null },
            { "repo": "r", "ref": "refs/heads/agent/old", "sha": "aaaaaaaa", "waiting_on": "review", "why": "review requested 2026-12-09T21:45:00Z", "requested_at": "2026-12-09T21:45:00Z" },
        ]);
        let out = queue_by_state(&items);
        let review = out.find("Needs your review:").unwrap_or_else(|| panic!("no review group: {out}"));
        let queue = out.find("In the merge queue:").unwrap_or_else(|| panic!("no merge queue group: {out}"));
        assert!(review < queue, "a request to answer comes before the queue: {out}");
        let (new, old) = (out.find("r/agent/new").unwrap(), out.find("r/agent/old").unwrap());
        assert!(old < new, "the oldest request first: {out}");
        assert!(out[queue..].contains("r/agent/q") && out[queue..].contains("in the merge queue, place 1"), "{out}");
    }

    #[test]
    fn the_by_state_rows_carry_the_note_what_changed_since_and_the_stack() {
        // mf-nqs: a reviewer reading `mf queue --by-state` sees the author's note (its first line),
        // that the branch moved since the request, and the last verdict with what came after it.
        let items = serde_json::json!([
            { "repo": "r", "ref": "refs/heads/agent/x", "sha": "abcdef0123456789", "waiting_on": "review",
              "why": "review requested 2026-12-10T09:00:00Z", "requested_at": "2026-12-10T09:00:00Z",
              "note": "tested: cargo test --bin mf\nnot run: e2e", "pushed_since_request": true,
              "stacked_on": "agent/base",
              "last_verdict": { "sha": "0123456789abcdef", "kind": "changes", "at": "2026-12-09T21:00:00Z" },
              "since": { "commits": 3, "merges": 1 } },
        ]);
        let out = queue_by_state(&items);
        assert!(out.contains("note: tested: cargo test --bin mf"), "the note's first line: {out}");
        assert!(!out.contains("not run: e2e"), "a row is one line: {out}");
        assert!(out.contains("pushed since request"), "{out}");
        assert!(out.contains("since changes on 0123456789ab: 3 commits (1 merge of main)"), "{out}");
    }

    #[test]
    fn a_branchs_outcome_says_it_broke_main_and_what_fixed_it() {
        let v = serde_json::json!({ "branches": [{
            "ref": "refs/heads/agent/mf-7ki-a", "heads": [], "reviews": [], "queue": [], "merges": [], "reverts": [],
            "main_broken_by": [{
                "sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "red": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "run": 20, "fix": "cccccccccccccccccccccccccccccccccccccccc", "how": "revert", "at": "2026-12-09T12:00:00Z",
            }],
        }] });
        let text = outcome_text(&v);
        assert!(text.contains("broke main: merge aaaaaaaaaaaa (main red at bbbbbbbbbbbb, run 20), fixed by a revert cccccccccccc"), "the outcome doesn't say it broke main: {text}");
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
}
