//! Tokens, identities, passkeys, repos and the audit log: the account and
//! administration commands (`mf token ...`, `mf identity ...`, `mf passkey ...`,
//! `mf repo ...`, `mf audit show`).

use super::{Client, enc};
use anyhow::Result;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

impl Client {
    /// `mf token add` over the API: prints the token alone (or the whole answer with --json), and
    /// returns the answer.
    #[allow(clippy::too_many_arguments)]
    pub fn token_add(&self, user: Option<&str>, agent: &str, repos: &[String], read_repos: &[String], expires: &str, read_only: bool, push: &[String], no_merge: bool) -> Result<Value> {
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
        if !read_repos.is_empty() {
            body["read_repos"] = json!(read_repos);
        }
        let v = self.post("/api/tokens", body)?;
        if self.json {
            println!("{}", serde_json::to_string_pretty(&v)?);
        } else {
            println!("{}", v["token"].as_str().unwrap_or_default());
            let repos = v["repos"].as_array().map(|r| r.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")).unwrap_or_else(|| "all repos".into());
            let ro = if v["read_only"] == true { ", read-only" } else { "" };
            let repos = match v["read_repos"].as_array() { Some(r) => format!("{repos} (reads also {})", r.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")), None => repos };
            eprintln!("mf: token {} for {} as {}, {repos}{ro}, expires {}", v["id"].as_str().unwrap_or(""), v["user"].as_str().unwrap_or(""), agent, v["expires"].as_str().unwrap_or("never"));
        }
        Ok(v)
    }

    pub fn token_list(&self) -> Result<()> {
        let v = self.get("/api/tokens")?;
        self.print(&v, tokens_text);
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
        self.print(&v, |v| v.as_array().into_iter().flatten().map(|i| format!("{} {} {}{}", i["actor"].as_str().unwrap_or(""), i["provider"].as_str().unwrap_or(""), i["subject"].as_str().unwrap_or(""), if i["first_use"] == true { " (first use, not registered)" } else { "" })).collect::<Vec<_>>().join("\n"));
        Ok(())
    }

    pub fn identity_remove(&self, actor: &str, provider: &str) -> Result<()> {
        let v = self.call("DELETE", &format!("/api/identities/{}/{}", enc(actor), enc(provider)), None)?.into_json::<Value>()?;
        self.print(&v, |_| format!("unlinked {actor} at {provider}"));
        Ok(())
    }

    pub fn grant_add(&self, repo: &str, principal: &str, role: &str, push: &[String], expires: Option<&str>) -> Result<()> {
        let mut body = json!({ "principal": principal, "role": role });
        if !push.is_empty() {
            body["push"] = json!(push);
        }
        if let Some(e) = expires {
            body["expires"] = e.into();
        }
        let v = self.post(&format!("/api/repos/{}/grants", enc(repo)), body)?;
        self.print(&v, |v| format!("{} is {} on {}", v["principal"].as_str().unwrap_or(""), v["role"].as_str().unwrap_or(""), v["repo"].as_str().unwrap_or("")));
        Ok(())
    }

    pub fn grant_list(&self, repo: &str) -> Result<()> {
        let v = self.get(&format!("/api/repos/{}/grants", enc(repo)))?;
        self.print(&v, |v| {
            v.as_array()
                .into_iter()
                .flatten()
                .map(|g| {
                    let push = g["push"].as_array().map(|p| format!(", pushes {}", p.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(","))).unwrap_or_default();
                    let exp = g["expires"].as_str().map(|e| format!(", expires {e}")).unwrap_or_default();
                    format!("{} {} on {}{push}{exp}", g["principal"].as_str().unwrap_or(""), g["role"].as_str().unwrap_or(""), g["repo"].as_str().unwrap_or(""))
                })
                .collect::<Vec<_>>()
                .join("\n")
        });
        Ok(())
    }

    pub fn grant_rm(&self, repo: &str, principal: &str) -> Result<()> {
        let v = self.call("DELETE", &format!("/api/repos/{}/grants/{}", enc(repo), enc(principal)), None)?.into_json::<Value>()?;
        self.print(&v, |_| format!("{principal} has no grant on {repo} now"));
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

    pub fn repo_list(&self) -> Result<()> {
        let v = self.get("/api/repos")?;
        self.print(&v, |v| {
            v.as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n")).unwrap_or_default()
        });
        Ok(())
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
                        "register_once" => {
                            let refs = l["refs"].as_u64().map(|n| format!(", {n} refs, sha256 {}", l["refs_sha256"].as_str().unwrap_or(""))).unwrap_or_default();
                            let audit = l["audit_commit"].as_str().map(|c| format!(", audit log at {c}")).unwrap_or_default();
                            format!("register_once {} at step {}{refs}{audit}", l["result"].as_str().unwrap_or(""), l["step"].as_str().unwrap_or(""))
                        }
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
}

/// `mf token list`'s text: a line per token, never the token itself.
pub(crate) fn tokens_text(v: &Value) -> String {
    v.as_array().into_iter().flatten().map(|t| {
        let who = match t["agent"].as_str() { Some(a) => format!("{a} for {}", t["user"].as_str().unwrap_or("")), None => t["user"].as_str().unwrap_or("").to_string() };
        let repos = t["repos"].as_array().map(|r| r.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")).unwrap_or_else(|| "all repos".into());
        let exp = match t["expires"].as_str() { None => "never expires".to_string(), Some(e) if t["expired"] == true => format!("EXPIRED {e}"), Some(e) => format!("expires {e}") };
        let ro = if t["read_only"] == true { ", read-only" } else { "" };
        let repos = match t["read_repos"].as_array() { Some(r) => format!("{repos} (reads also {})", r.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")), None => repos };
        let push = t["push"].as_array().map(|p| format!(", pushes {}", p.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(","))).unwrap_or_default();
        let nm = if t["no_merge"] == true { ", no merge" } else { "" };
        let last = t["last_used"].as_str().map_or_else(|| "never used".to_string(), |u| format!("last used {u}"));
        format!("{} {who} ({}) {repos}{ro}{push}{nm}, {exp}, {last}", t["id"].as_str().unwrap_or(""), t["role"].as_str().unwrap_or(""))
    }).collect::<Vec<_>>().join("\n")
}
