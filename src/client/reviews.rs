//! Reviews and identity: `mf whoami`, `mf approve`, `mf review ...` (verdicts,
//! showing a review, its threads) and resolving branch targets for them.

use super::{Client, enc};
use anyhow::{Context, Result};
use serde_json::{Value, json};

impl Client {
    /// The branches `targets` name, in order: a branch as given; an issue or epic id, every open
    /// branch for it in `repo`, those with fewer commits ahead of main first (a stack's ancestors).
    pub fn resolve(&self, repo: &str, targets: &[String]) -> Result<Vec<String>> {
        let mut out: Vec<String> = vec![];
        let mut queues: std::collections::HashMap<String, Vec<Value>> = Default::default();
        for t in targets {
            let looks_like_id = !t.contains('/') && t.contains('-') && crate::base::issue_of(&format!("refs/heads/agent/{t}-x")).as_deref() == Some(t.as_str());
            if !looks_like_id {
                out.push(t.clone());
                continue;
            }
            // Just this issue's branches (mf-cv9): resolving an id must not build the whole board.
            let items = match queues.get(t) {
                Some(q) => q.clone(),
                None => {
                    let q = self.get(&format!("/api/queue?repo={}&issue={}", enc(repo), enc(t)))?.as_array().cloned().unwrap_or_default();
                    queues.insert(t.clone(), q.clone());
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
        self.approve_with(repo, branch, false)
    }

    pub fn approve_with(&self, repo: &str, branch: &str, no_queue: bool) -> Result<()> {
        let v = self.post(&format!("/api/repos/{}/approve", enc(repo)), json!({ "ref": branch, "no_queue": no_queue }))?;
        self.print(&v, |v| format!("approved {} at {}", v["ref"].as_str().unwrap_or(""), v["sha"].as_str().unwrap_or("")));
        Ok(())
    }

    pub fn review(&self, repo: &str, branch: &str, verdict: &str, comments: Option<String>) -> Result<()> {
        self.review_with(repo, branch, verdict, comments, false)
    }

    pub fn review_with(&self, repo: &str, branch: &str, verdict: &str, comments: Option<String>, no_queue: bool) -> Result<()> {
        let v = self.post(
            &format!("/api/repos/{}/review", enc(repo)),
            json!({ "ref": branch, "verdict": verdict, "comments": comments, "no_queue": no_queue }),
        )?;
        self.print(&v, |v| {
            let what = if verdict == "approve" { "approved" } else { "requested changes on" };
            let queue = v["queue"].as_str().map(|q| format!("\n{q}")).unwrap_or_default();
            format!("{what} {} at {}{queue}", v["ref"].as_str().unwrap_or(""), v["sha"].as_str().unwrap_or(""))
        });
        Ok(())
    }

    pub fn whoami_json(&self) -> Result<Value> {
        self.get("/api/whoami")
    }

    pub fn whoami(&self) -> Result<()> {
        let v = self.get("/api/whoami")?;
        self.print(&v, whoami_text);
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

    pub fn review_draft(&self, repo: &str, branch: &str, draft: bool) -> Result<()> {
        let v = self.post(&format!("/api/repos/{}/review/draft", enc(repo)), json!({ "ref": branch, "draft": draft }))?;
        self.print(&v, |v| {
            let sha = v["sha"].as_str().unwrap_or("");
            let again = if v["already"] == true { " (already)" } else { "" };
            format!("{} {} at {}{again}", if v["draft"] == true { "draft" } else { "undrafted" }, v["ref"].as_str().unwrap_or(""), &sha[..12.min(sha.len())])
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
}

/// `mf whoami`'s text: whom the token acts as, what it may do, and its limits.
pub(super) fn whoami_text(v: &Value) -> String {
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
}
