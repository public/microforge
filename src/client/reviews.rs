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
        self.print(&v, |v| {
            let queue = v["queue"].as_str().map(|q| format!("\n{q}")).unwrap_or_default();
            format!("approved {} at {}{queue}", v["ref"].as_str().unwrap_or(""), v["sha"].as_str().unwrap_or(""))
        });
        Ok(())
    }

    pub fn review(&self, repo: &str, branch: &str, verdict: &str, comments: Option<String>, no_queue: bool, commit: Option<&str>) -> Result<()> {
        let v = self.post(
            &format!("/api/repos/{}/review", enc(repo)),
            json!({ "ref": branch, "verdict": verdict, "comments": comments, "no_queue": no_queue, "commit": commit }),
        )?;
        // A server from before the guard ignores it (mf-usez): say so when it mattered.
        if let Some(want) = commit
            && v["sha"].as_str() != Some(want)
        {
            let next = if verdict == "approve" {
                format!("it may be queued already; if that isn't the commit you read, take the approval back with mf review changes {branch} -m \"<why>\"")
            } else {
                "if that isn't the commit you read, read it and record a new verdict".into()
            };
            anyhow::bail!("this server is too old to check --commit {want}: it recorded the verdict on {}; {next}", v["sha"].as_str().unwrap_or("?"));
        }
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
            let archived = v["archived"].as_object().map(|a| {
                let who = a["by"].as_str().unwrap_or("unknown");
                let by = a["on_behalf_of"].as_str().map(|o| format!("{who} for {o}")).unwrap_or_else(|| who.to_string());
                format!(
                    "\n\narchived by {by} at {}{}{}",
                    a["at"].as_str().unwrap_or("?"),
                    a["why"].as_str().map(|w| format!(": {w}")).unwrap_or_default(),
                    a["restore"].as_str().map(|r| format!("\nrestore with `{r}`")).unwrap_or_default()
                )
            }).unwrap_or_default();
            if r.is_null() {
                return format!("{}: no review yet{threads}{archived}", v["ref"].as_str().unwrap_or(""));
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
            if let Some(comment) = v["auto_review_comment"].as_str() {
                s.push_str("\n\nAutomatic review comment (not a verdict):\n");
                s.push_str(comment.trim_end());
            }
            s.push_str(&threads);
            s.push_str(&archived);
            s
        });
        Ok(())
    }
}

/// `mf whoami`'s text: whom the token acts as, what it may do, and its limits. The fields the
/// server sends are the limits (mf-ufy.3, mf-hz1.1, mf-gah.1): an absent one means its default in
/// config::Principal, and without a role it only says its role and grants decide, rather than
/// guessing what an older server left out. Grants can narrow or widen what the flags allow, so
/// the role's actions are said with the right grants.
pub(super) fn whoami_text(v: &Value) -> String {
    let who = match v["agent"].as_str() {
        Some(a) => format!("{a} for {}", v["user"].as_str().unwrap_or("?")),
        None => v["user"].as_str().unwrap_or("?").to_string(),
    };
    let role = v["role"].as_str();
    let read_only = v["read_only"].as_bool().unwrap_or(false) || role == Some("reader");
    let no_merge = v["no_merge"].as_bool().unwrap_or(false);
    let push: Option<Vec<&str>> = v["push"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect());
    let runner = v["agent"].as_str().and_then(|a| a.strip_prefix("runner.")).filter(|p| !p.is_empty());
    let push_line = || match push.as_deref() {
        None => "push: may push any branch but main (grants can narrow)".to_string(),
        Some([]) => "push: may not push any branch".to_string(),
        Some(ps) => format!("push: may push only branches matching {} (grants can narrow)", ps.join(", ")),
    };
    let mut lines = vec![who];
    if let Some(profile) = runner {
        if read_only || no_merge {
            let (flag, verb) = match (read_only, no_merge) {
                (true, true) => ("read-only and --no-merge flags", "block"),
                (true, false) => ("read-only flag", "blocks"),
                _ => ("--no-merge flag", "blocks"),
            };
            lines.push(format!("runner: its {flag} {verb} the runner's calls; may only fetch its repos with git only (no LFS)"));
        } else {
            lines.push(format!("runner: may only run the \"{profile}\" profile's jobs and fetch its repos with git only (no LFS)"));
        }
    } else if read_only {
        lines.push("read-only: may only read and fetch; cannot push, review, merge, tag, publish or change anything".to_string());
    } else if no_merge {
        lines.push(push_line());
        lines.push("review: with the right grants, run CI, ask for review and open, reply to or address threads".to_string());
        lines.push("limits: may not approve, merge, queue a merge or manage tokens".to_string());
        lines.push("other writes: none (no API tags, package uploads or new repos)".to_string());
    } else {
        match role {
            Some("owner") | Some("agent") => {
                lines.push(push_line());
                lines.push("review and merge: with the right grants, review, approve and merge on green CI".to_string());
                // `--repos` limits which repos the token may use; creating a new repo needs maintain
                // on `*` and the token's own repo list to cover it, so say so only when unrestricted.
                let create = if v.get("repos").is_none() { ", create repos with maintain on *" } else { "" };
                lines.push(format!("other writes: with the right grants, API tags, package uploads{create}"));
                lines.push("tags: protected API tags (v* by default) need a person's own owner token and admin on the repository when grants exist".to_string());
                if role == Some("owner") {
                    if v["agent"].as_str().is_none() {
                        lines.push("server: person's own owner token with admin on *: passkeys, identities, CI drain, revoke other tokens".to_string());
                    } else {
                        lines.push("server: cannot enrol or delete passkeys, change identities or set the CI drain; may revoke itself and tokens it minted".to_string());
                    }
                }
            }
            _ => lines.push("its role and grants decide what it may do".to_string()),
        }
    }
    if let Some(r) = v["repos"].as_array() {
        let names: Vec<&str> = r.iter().filter_map(Value::as_str).collect();
        if names.is_empty() {
            lines.push("repos: none".to_string());
        } else {
            lines.push(format!("repos: only the repos {}", names.join(", ")));
        }
    }
    if let Some(r) = v["read_repos"].as_array() {
        let names: Vec<&str> = r.iter().filter_map(Value::as_str).collect();
        if names.contains(&"*") {
            lines.push("may also read every repo".to_string());
        } else if !names.is_empty() {
            lines.push(format!("may also read the repos {}", names.join(", ")));
        }
    }
    if let Some(e) = v["expires"].as_str() {
        lines.push(expiry_line(e));
    }
    lines.join("\n")
}

/// How long is left, in one short rounded-up unit: days, hours, minutes or seconds.
pub(super) fn time_left_words(secs: i64) -> String {
    let secs = secs.max(1);
    if secs < 60 {
        return format!("{secs}s");
    }
    let minutes = (secs + 59) / 60;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = (secs + 3599) / 3600;
    if hours < 24 { format!("{hours}h") } else { format!("{}d", (secs + 86399) / 86400) }
}

/// `expires in 2h (2026-12-28T15:09:20Z)`, the raw value when it can't be read, or `expired`.
fn expiry_line(e: &str) -> String {
    match chrono::DateTime::parse_from_rfc3339(e) {
        Ok(t) => {
            let left = (t.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_seconds();
            if left <= 0 { format!("expired at {e}") } else { format!("expires in {} ({e})", time_left_words(left)) }
        }
        Err(_) => format!("expires {e}"),
    }
}
