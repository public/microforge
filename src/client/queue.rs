//! Queue, merge and waiting commands: `mf queue`, `mf wait`, `mf status`,
//! `mf outcome`, `mf ci ...`, `mf merge` and its queue, `mf prime`, `mf own`
//! and the review request that puts a branch up to wait.

use super::{ApiError, Client, SetAuth, agent, enc};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

impl Client {
    pub fn status(&self, repo: &str, branch: &str) -> Result<()> {
        heartbeat_branch(branch);
        let v = self.get(&format!("/api/repos/{}/status?ref={}", enc(repo), enc(branch)))?;
        self.print(&v, |v| {
            let sha = v["sha"].as_str().unwrap_or("");
            let ci = match &v["ci"] {
                Value::Null => "none".to_string(),
                c => {
                    let timing = timed(c);
                    format!("{} (run {}){}", status_label(c), c["run"], if timing.is_empty() { String::new() } else { format!(" — {timing}") })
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
            if let Some(a) = v["archived"].as_object() {
                let who = a["by"].as_str().unwrap_or("unknown");
                let by = a["on_behalf_of"].as_str().map(|o| format!("{who} for {o}")).unwrap_or_else(|| who.to_string());
                s.push_str(&format!(
                    "\narchived: {} at {} by {}{}",
                    a["sha"].as_str().unwrap_or("?"),
                    a["at"].as_str().unwrap_or("?"),
                    by,
                    a["why"].as_str().map(|w| format!(": {w}")).unwrap_or_default()
                ));
                if let Some(r) = a["restore"].as_str() {
                    s.push_str(&format!("\nrestore: {r}"));
                }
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

    /// The repo's change generation (mf-i3lj): at once with no `since`, else once it differs from
    /// `since` or after `wait` seconds. None from a server without the route (404).
    fn changes(&self, repo: &str, since: Option<&str>, wait: u64, p: &mut super::Patience) -> Result<Option<String>> {
        let mut path = format!("/api/repos/{}/changes?wait={wait}", enc(repo));
        if let Some(g) = since {
            path.push_str(&format!("&since={}", enc(g)));
        }
        match self.get_patiently(&path, p) {
            Ok(v) => Ok(v["generation"].as_str().map(str::to_string)),
            Err(e) if e.downcast_ref::<super::ApiError>().is_some_and(|a| a.status == 404 && a.body["error"].as_str().is_some_and(|m| m.starts_with("no route"))) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The branch's CI, the server holding the answer up to `wait` seconds for a final result.
    fn ci_waiting(&self, repo: &str, branch: &str, wait: u64, p: &mut super::Patience) -> Result<Value> {
        self.get_patiently(&format!("/api/repos/{}/ci?ref={}&wait={wait}", enc(repo), enc(branch)), p)
    }

    pub(crate) fn ci_line(v: &Value) -> String {
        let sha = v["sha"].as_str().unwrap_or("");
        match &v["ci"] {
            // Queued, its run not numbered yet (mf-4xpc): its place in line and why it waits.
            Value::Null => match v["waiting"]["said"].as_str() {
                Some(w) => format!("{}: queued, not started yet: {w}", &sha[..12.min(sha.len())]),
                None => format!("{}: no CI result yet", &sha[..12.min(sha.len())]),
            },
            c => {
                let timing = timed(c);
                // A run before's note while this head's run waits unnumbered (mf-4xpc): the note
                // says what ran before, then its place in line and why it waits.
                let waiting = v["waiting"]["said"].as_str().map(|w| format!("; {w}")).unwrap_or_default();
                format!(
                    "{}: {} (run {}, {}){waiting}{}",
                    &sha[..12.min(sha.len())],
                    status_label(c),
                    c["run"],
                    c["summary"].as_str().unwrap_or("in progress"),
                    if timing.is_empty() { String::new() } else { format!(" — {timing}") }
                )
            }
        }
    }

    pub fn ci_status(&self, repo: &str, branch: &str) -> Result<()> {
        let mut v = self.ci(repo, branch)?;
        // The repo's connection to GitHub (mf-uaa4.1); an older server has none.
        if let Ok(mut g) = self.get(&format!("/api/repos/{}/ci/github", enc(repo)))
            && g["connection"].is_object()
        {
            v["github"] = g["connection"].take();
        }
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
            if let Some(c) = cause_said(&v["ci"]["cause"]) {
                s.push_str(&format!("\n  {c}"));
            }
            for j in v["ci"]["jobs"].as_array().into_iter().flatten() {
                let timing = [timed(j), job_facts(j)].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" — ");
                s.push_str(&format!(
                    "\n  {:<9} {} ({}){}{}{}",
                    status_label(j),
                    j["job"].as_str().unwrap_or("?"),
                    j["runs_on"].as_str().unwrap_or("?"),
                    j["summary"].as_str().map(|x| format!(" — {x}")).unwrap_or_default(),
                    j["run"].as_u64().map(|r| format!(" [run {r}]")).unwrap_or_default(),
                    if timing.is_empty() { String::new() } else { format!(" — {timing}") }
                ));
                // Why it hasn't started: a drain's pause and its start attempts (mf-zo62, mf-pg06.17).
                for l in start_lines(j) {
                    s.push_str(&format!("\n      {l}"));
                }
                // A running job's marked lines so far (mf-h97j): its progress and what failed.
                if let Some(live) = j["live"].as_object() {
                    if let Some(n) = live.get("progress_n").and_then(Value::as_u64) {
                        let total = live.get("progress_total").and_then(Value::as_u64).map(|t| format!("/{t}")).unwrap_or_default();
                        s.push_str(&format!("\n      progress {n}{total}"));
                    }
                    for t in live.get("failed").and_then(Value::as_array).into_iter().flatten() {
                        let name = t["test"].as_str().unwrap_or("?");
                        let label = match t["classname"].as_str() {
                            Some(c) if !c.is_empty() && !name.starts_with(&format!("{c}::")) => format!("{c}::{name}"),
                            _ => name.to_string(),
                        };
                        let place = match (t["file"].as_str(), t["line"].as_u64()) {
                            (Some(f), Some(l)) => format!(" at {f}:{l}"),
                            (Some(f), None) => format!(" at {f}"),
                            _ => String::new(),
                        };
                        s.push_str(&format!("\n      failed so far: test {label}{place}"));
                    }
                    for e in live.get("errors").and_then(Value::as_array).into_iter().flatten() {
                        s.push_str(&format!("\n      error so far: {}", e.as_str().unwrap_or("?")));
                    }
                }
                // Warnings on a passed job: the test, where, and why it warned.
                for w in j["warnings"].as_array().into_iter().flatten() {
                    let place = match (w["file"].as_str(), w["line"].as_u64()) {
                        (Some(f), Some(l)) => format!(" at {f}:{l}"),
                        (Some(f), None) => format!(" at {f}"),
                        _ => String::new(),
                    };
                    if w["kind"].as_str() == Some("quarantined") {
                        let name = w["test"].as_str().unwrap_or("?");
                        let label = match w["classname"].as_str() {
                            Some(c) if !c.is_empty() && !name.starts_with(&format!("{c}::")) => format!("{c}::{name}"),
                            _ => name.to_string(),
                        };
                        s.push_str(&format!("\n      warning: test {} quarantined (failed{})", label, place));
                    } else {
                        let count = w["count"].as_u64().map(|c| format!("; {c} run(s) so far")).unwrap_or_default();
                        let retries = w["retries"].as_u64().unwrap_or(1);
                        s.push_str(&format!(
                            "\n      warning: test {} passed only on retry after {} failed attempt(s){}{}",
                            w["test"].as_str().unwrap_or("?"),
                            retries,
                            place,
                            count
                        ));
                    }
                }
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
            for l in github_lines(v).into_iter().chain(connection_lines(&v["github"])) {
                s.push_str(&format!("\n{l}"));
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
        let mut patience = super::Patience::new(super::PATIENCE).until(deadline);
        loop {
            // The server holds the request until the result is final (up to 20 s, mf-8sr.5); an
            // older server answers at once, and the pause below keeps that from spinning.
            let left = deadline.saturating_duration_since(Instant::now()).as_secs().min(20);
            let asked = Instant::now();
            let v = self.ci_waiting(repo, branch, left, &mut patience)?;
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

    /// Quarantined and flaky tests for a repo, with since-when (mf-wqy.1, mf-wqy.2).
    pub fn ci_tests(&self, repo: &str) -> Result<()> {
        let v = self.get(&format!("/api/repos/{}/tests", enc(repo)))?;
        self.print(&v, |v| {
            let when = |ts: i64| chrono::DateTime::from_timestamp(ts, 0).map(|d| d.to_rfc3339()).unwrap_or_else(|| ts.to_string());
            let mut out = String::new();
            let q = v["quarantined"].as_array().cloned().unwrap_or_default();
            if !q.is_empty() {
                out.push_str("quarantined:\n");
                for t in &q {
                    let place = match (t["file"].as_str(), t["line"].as_u64()) {
                        (Some(f), Some(l)) => format!(" at {f}:{l}"),
                        (Some(f), None) => format!(" at {f}"),
                        _ => String::new(),
                    };
                    let issue = t["issue"].as_str().map(|i| format!("; issue {i}")).unwrap_or_default();
                    let reason = t["reason"].as_str().map(|r| format!("; {r}")).unwrap_or_default();
                    let name = t["test"].as_str().unwrap_or("?");
                    let label = match t["classname"].as_str() {
                        Some(c) if !c.is_empty() && !name.starts_with(&format!("{c}::")) => format!("{c}::{name}"),
                        _ => name.to_string(),
                    };
                    out.push_str(&format!(
                        "  {} since {} ({} failure(s), last failed {}; {}{}{}{})\n",
                        label,
                        when(t["since"].as_i64().unwrap_or(0)),
                        t["count"].as_u64().unwrap_or(0),
                        when(t["last_at"].as_i64().unwrap_or(0)),
                        t["source"].as_str().unwrap_or("?"),
                        place,
                        issue,
                        reason
                    ));
                }
            }
            let fl = v["flaky"].as_array().cloned().unwrap_or_default();
            if !fl.is_empty() {
                out.push_str("flaky:\n");
                for t in &fl {
                    let place = match (t["file"].as_str(), t["line"].as_u64()) {
                        (Some(f), Some(l)) => format!(" at {f}:{l}"),
                        (Some(f), None) => format!(" at {f}"),
                        _ => String::new(),
                    };
                    let name = t["test"].as_str().unwrap_or("?");
                    let label = match t["classname"].as_str() {
                        Some(c) if !c.is_empty() && !name.starts_with(&format!("{c}::")) => format!("{c}::{name}"),
                        _ => name.to_string(),
                    };
                    out.push_str(&format!(
                        "  {} since {} ({} pass-with-warnings run(s), {} retry attempt(s){})\n",
                        label,
                        when(t["first_at"].as_i64().unwrap_or(0)),
                        t["count"].as_u64().unwrap_or(0),
                        t["retries"].as_u64().unwrap_or(0),
                        place
                    ));
                }
            }
            if out.is_empty() { "no quarantined or flaky tests\n".into() } else { out }
        });
        Ok(())
    }

    /// Mark a test quarantined (owner, mf-wqy.2).
    pub fn ci_quarantine(&self, repo: &str, classname: Option<&str>, test: &str, file: Option<&str>, line: Option<u64>, message: Option<&str>) -> Result<()> {
        let mut body = json!({ "test": test });
        if let Some(c) = classname { body["classname"] = json!(c); }
        if let Some(f) = file { body["file"] = json!(f); }
        if let Some(l) = line { body["line"] = json!(l); }
        if let Some(m) = message { body["message"] = json!(m); }
        let v = self.post(&format!("/api/repos/{}/quarantine", enc(repo)), body)?;
        self.print(&v, |v| {
            let name = v["quarantined"]["test"].as_str().unwrap_or(test);
            let label = match v["quarantined"]["classname"].as_str() {
                Some(c) if !c.is_empty() && !name.starts_with(&format!("{c}::")) => format!("{c}::{name}"),
                _ => name.to_string(),
            };
            format!("quarantined {label} (since {}); it warns instead of failing main and batches until it passes on main", v["quarantined"]["since"].as_i64().unwrap_or(0))
        });
        Ok(())
    }

    /// Lift a test's quarantine (owner, mf-wqy.2).
    pub fn ci_unquarantine(&self, repo: &str, classname: Option<&str>, test: &str) -> Result<()> {
        let mut body = json!({ "test": test });
        if let Some(c) = classname { body["classname"] = json!(c); }
        let v = self.post(&format!("/api/repos/{}/unquarantine", enc(repo)), body)?;
        self.print(&v, |v| format!("{} {}", if v["removed"] == true { "unquarantined" } else { "not quarantined:" }, test));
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
        // A job's start attempts head its log (mf-pg06.17); a server without them says nothing.
        let attempts = match job {
            Some(j) => self.get(&format!("/api/repos/{}/ci/attempts/{run}?job={}", enc(repo), enc(j))).map(|v| v["attempts"].clone()).unwrap_or(Value::Null),
            None => Value::Null,
        };
        let text = match tail {
            Some(n) => {
                let lines: Vec<&str> = text.lines().collect();
                lines[lines.len().saturating_sub(n)..].join("\n") + "\n"
            }
            None => text,
        };
        if self.json {
            let mut v = json!({ "run": run, "log": text });
            if attempts.is_array() {
                v["attempts"] = attempts;
            }
            println!("{v}");
        } else {
            if !attempts.as_array().is_none_or(|a| a.is_empty()) {
                println!("mf: start attempts of this job:");
                for l in attempt_lines_all(&attempts) {
                    println!("  {l}");
                }
                println!();
            }
            print!("{text}");
        }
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

    pub fn queue(&self, repo: Option<&str>, by_state: bool, all: bool, needs_review: bool) -> Result<()> {
        let mut query: Vec<String> = vec![];
        if let Some(r) = repo {
            query.push(format!("repo={}", enc(r)));
        }
        if all {
            query.push("all=1".into());
        }
        if needs_review {
            query.push("needs_review=1".into());
        }
        let path = format!("/api/queue{}", if query.is_empty() { String::new() } else { format!("?{}", query.join("&")) });
        let v = self.get(&path)?;
        if needs_review {
            self.print(&v, queue_needs_review);
            return Ok(());
        }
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
        // mf restarting (a deploy) doesn't end the wait: its requests outlast it (mf-27p1).
        let deadline = Instant::now() + timeout;
        let mut patience = super::Patience::new(super::PATIENCE).until(deadline);
        let snapshot = |c: &Client, patience: &mut super::Patience| -> Result<(Value, Value)> {
            let st = c.get_patiently(&format!("/api/repos/{}/status?ref={}", enc(repo), enc(branch)), patience)?;
            let rv = c.get_patiently(&format!("/api/repos/{}/review?ref={}", enc(repo), enc(branch)), patience)?;
            Ok((st, rv))
        };
        let ci_final = |st: &Value| {
            st["ci"]["sha"] == st["sha"]
                && st["ci"]["status"].as_str().is_some_and(|s| matches!(s, "pass" | "fail" | "error"))
        };
        // The repo's generation, read before the first look (mf-i3lj): later looks happen only
        // once it moves, the server holding each ask until then. None: an older server, without
        // `changes`, looked at every 2 s as before.
        let mut seen = self.changes(repo, None, 0, &mut patience)?;
        let (st0, rv0) = snapshot(self, &mut patience)?;
        // What already happened and still needs the agent counts too: a merge,
        // or "changes" on the head that came after the latest review request.
        // Only "changes" needs the agent; after an approval it waits for the merge.
        let unanswered_verdict = |st: &Value, rv: &Value| {
            rv["for_head"] == true && st["verdict_since_request"] == true && rv["review"]["verdict"] == "changes"
        };
        let archived = |st: &Value| st["merge"] == "archived" || st["archived"]["manual"] == true;
        let already = if archived(&st0) {
            Some("archived")
        } else if st0["merged"] == true {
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
        let mut first = true;
        loop {
            let (st, rv) = if first && already.is_some() {
                (st0.clone(), rv0.clone())
            } else if let Some(g) = seen.clone() {
                let left = deadline.saturating_duration_since(Instant::now()).as_secs().clamp(1, 20);
                match self.changes(repo, Some(g.as_str()), left, &mut patience)? {
                    // The server no longer has `changes` (replaced mid-wait by an older build, such
                    // as a deploy's rollback): one look now, then the 2 s polling below. Never an
                    // empty generation, which every later 404 would match at once, asking again
                    // with no pause until the deadline (mf-i3lj review).
                    None => {
                        seen = None;
                        snapshot(self, &mut patience)?
                    }
                    // Nothing changed: no look, unless the wait is over.
                    Some(now) if now == g => {
                        if Instant::now() >= deadline {
                            (st0.clone(), rv0.clone())
                        } else {
                            continue;
                        }
                    }
                    Some(now) => {
                        seen = Some(now);
                        snapshot(self, &mut patience)?
                    }
                }
            } else {
                std::thread::sleep(Duration::from_secs(2));
                snapshot(self, &mut patience)?
            };
            let event = if first && already.is_some() {
                already
            } else if archived(&st) && !archived(&st0) {
                Some("archived")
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
                        "archived" => match v["status"]["archived"]["why"].as_str() {
                            Some(w) if !w.is_empty() => w.to_string(),
                            _ => "archived".to_string(),
                        },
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
        self.print(&v, |v| ci_run_said(v, branch, first));
        Ok(())
    }

    pub fn request_review(&self, repo: &str, branch: &str, note: Option<String>, replaces: Option<String>, own_reviewer: bool) -> Result<()> {
        heartbeat_branch(branch);
        let v = self.post(&format!("/api/repos/{}/request", enc(repo)), json!({ "ref": branch, "note": note, "replaces": replaces, "own_reviewer": own_reviewer }))?;
        self.print(&v, |v| {
            let sha = v["sha"].as_str().unwrap_or("");
            let again = if v["already"] == true { " (already requested)" } else { "" };
            let who = if own_reviewer { "; using your own reviewer" } else { "" };
            format!("review requested for {} at {}{again}{who}", v["ref"].as_str().unwrap_or(""), &sha[..12.min(sha.len())])
        });
        Ok(())
    }

    pub fn ci_drain(&self, on: bool, in_turn: bool, lease: Option<u64>) -> Result<Value> {
        self.ci_drain_except(on, in_turn, lease, None)
    }

    /// `ci_drain`, letting `except`'s run through (mf-ivaz): "<repo>@<commit>", a deploy's own.
    pub fn ci_drain_except(&self, on: bool, in_turn: bool, lease: Option<u64>, except: Option<&str>) -> Result<Value> {
        self.ci_drain_why(on, in_turn, lease, except, None)
    }

    /// `ci_drain_except`, saying why (mf-vkss): the queue page shows it beside who and until when.
    pub fn ci_drain_why(&self, on: bool, in_turn: bool, lease: Option<u64>, except: Option<&str>, why: Option<&str>) -> Result<Value> {
        let mut body = json!({ "drain": on, "in_turn": in_turn });
        if let Some(w) = why {
            body["why"] = json!(w);
        }
        if let Some(e) = except {
            body["except"] = json!(e);
        }
        if let Some(secs) = lease {
            body["for"] = json!(secs);
        }
        self.post("/api/ci/drain", body)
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

    /// Withdraws a branch from the queue or cancels its pending request, without judging it.
    pub fn unqueue(&self, repo: &str, branch: &str, why: &str) -> Result<()> {
        let v = self.post(&format!("/api/repos/{}/merge-queue/unqueue", enc(repo)), json!({ "ref": branch, "why": why }))?;
        self.print(&v, |v| {
            let what = if v["removed_entry"].as_bool() == Some(true) { "removed from the merge queue" } else { "pending queue request cancelled" };
            format!("{}: {what}: {}", branch.trim_start_matches("refs/heads/"), v["why"].as_str().unwrap_or(""))
        });
        Ok(())
    }

    /// Pauses the repo's merge queue (mf-zy1d, owner only), saying why.
    pub fn queue_pause(&self, repo: &str, why: &str) -> Result<()> {
        let v = self.post(&format!("/api/repos/{}/merge-queue/pause", enc(repo)), json!({ "why": why }))?;
        self.print(&v, |v| format!("{repo}'s merge queue is paused by {}: {}; mf queue resume to go on", v["paused"]["by"].as_str().unwrap_or("?"), v["paused"]["why"].as_str().unwrap_or("")));
        Ok(())
    }

    /// Ends the repo's hold on a failed main by hand (mf-pmqn, owner only), or reruns main alone.
    pub fn queue_release(&self, repo: &str, why: &str, rerun: bool) -> Result<()> {
        let v = self.post(&format!("/api/repos/{}/merge-queue/release", enc(repo)), json!({ "why": why, "rerun": rerun }))?;
        self.print(&v, |v| if rerun { format!("{repo}: main runs again alone; its verdict decides the hold") } else { format!("{repo}'s hold is released by {}: the batch runs again", v["released_by"].as_str().unwrap_or("?")) });
        Ok(())
    }

    /// Resumes the repo's merge queue (mf-zy1d, owner only).
    pub fn queue_resume(&self, repo: &str) -> Result<()> {
        let v = self.post(&format!("/api/repos/{}/merge-queue/resume", enc(repo)), json!({}))?;
        self.print(&v, |v| if v["resumed"].is_null() { format!("{repo}'s merge queue wasn't paused") } else { format!("{repo}'s merge queue goes on") });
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
                format!("{} — queues when green (asked by {} at {})", w["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/"), w["by"].as_str().unwrap_or("?"), w["at"].as_str().unwrap_or("?"))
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
/// The GitHub Actions runs imported for a commit (mf-wtcx), under mf's own verdict: they are
/// shown, never counted.
fn github_lines(v: &Value) -> Vec<String> {
    let mut out = vec![];
    for g in v["github_runs"].as_array().into_iter().flatten() {
        let fork = g["head_repo"].as_str().map(|r| format!(", from {r}")).unwrap_or_default();
        let timing = timed(g);
        out.push(format!(
            "GitHub run {}: {} ({}{}{fork}){} — not counted by mf\n  {}",
            g["run"],
            status_label(g),
            g["workflow"].as_str().unwrap_or("?"),
            g["event"].as_str().map(|e| format!(", {e}")).unwrap_or_default(),
            if timing.is_empty() { String::new() } else { format!(" — {timing}") },
            g["link"].as_str().unwrap_or("")
        ));
        for j in g["jobs"].as_array().into_iter().flatten() {
            let timing = timed(j);
            out.push(format!(
                "  {:<9} {}{}",
                status_label(j),
                j["job"].as_str().unwrap_or("?"),
                if timing.is_empty() { String::new() } else { format!(" — {timing}") }
            ));
        }
    }
    out
}

/// The repo's connection to GitHub (mf-uaa4.1), as `GET /api/repos/{r}/ci/github` gives it.
fn connection_lines(c: &Value) -> Vec<String> {
    if !c.is_object() {
        return vec![];
    }
    let s = |k: &str| c[k].as_str();
    let (name, reason) = (s("github"), s("reason"));
    let mut out = vec![match (s("setting"), c["connected"] == true) {
        (Some("set"), true) => format!("GitHub: connected to {}", s("url").or(name).unwrap_or("?")),
        (Some("set"), false) => format!("GitHub: set up for {}, not used: {}", name.unwrap_or("?"), reason.unwrap_or("?")),
        (Some("unreadable"), _) => format!("GitHub: not used: {}", reason.unwrap_or("its setting is unreadable")),
        _ => match s("reads") {
            Some(r) => format!("GitHub: mf reads the Actions runs of {r}; no job runs there and main is not pushed there"),
            None => "GitHub: not connected".into(),
        },
    }];
    let set = s("setting") == Some("set");
    if set {
        let jobs: Vec<&str> = c["jobs"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        out.push(match (jobs.is_empty(), c["connected"] == true) {
            (true, _) => "  no job runs there".into(),
            (false, true) => format!("  jobs that run there: {}", jobs.join(", ")),
            (false, false) => format!("  jobs set to run there, run here meanwhile: {}", jobs.join(", ")),
        });
    }
    let main = &c["main"];
    let at = |v: &Value| v.as_str().unwrap_or("?").replace('T', " ").replace('Z', " UTC");
    match main["sha"].as_str() {
        Some(sha) => out.push(format!("  main pushed {} to {} at {}", sha.get(..12).unwrap_or(sha), main["github"].as_str().unwrap_or("?"), at(&main["pushed_at"]))),
        None if set && c["push_main"] == true => out.push("  main never pushed yet".into()),
        None => {}
    }
    if set && c["push_main"] != true {
        out.push("  main is not pushed there".into());
    }
    if main["behind_since"].is_string() {
        let failures = main["failures"].as_u64().map(|n| format!(" ({n} failure(s) in a row)")).unwrap_or_default();
        // Not said again when the first line already says it.
        let error = main["error"].as_str().filter(|e| Some(*e) != reason).map(|e| format!(": {e}")).unwrap_or_default();
        out.push(format!("  behind since {}{failures}{error}", at(&main["behind_since"])));
    }
    out
}

fn timed_parts(waited_s: Option<u64>, ran_s: Option<u64>, duration_s: Option<u64>) -> String {
    match (waited_s, ran_s) {
        (Some(w), Some(r)) => format!("ran {} after waiting {}", span(r), span(w)),
        _ => duration_s.map(|d| format!("took {}", span(d))).unwrap_or_default(),
    }
}

/// Where and how a job ran (mf-ern9): its node, its warm directory, and its running time split
/// into compiling (and the rest) and tests. Empty for a job whose note has none of them.
/// Why a job hasn't started, under its line in `mf ci status`: held by a drain, who paused CI and
/// until when (mf-zo62), not "queued for room"; then its start attempts (mf-pg06.17).
fn start_lines(j: &Value) -> Vec<String> {
    github_line(j).into_iter().chain(j["paused"]["said"].as_str().map(str::to_string)).chain(attempt_lines(j)).collect()
}

/// What a job has to do with GitHub (mf-91te): its state there and the run's link, or why it ran
/// at mf's instead.
fn github_line(j: &Value) -> Option<String> {
    let g = j.get("github").filter(|g| g.is_object())?;
    if let Some(why) = g["home"].as_str() {
        return Some(format!("not on GitHub: {why}"));
    }
    // Waiting and running are said only of a job that still is.
    let live = matches!(j["status"].as_str(), Some("queued" | "running"));
    let state = match g["state"].as_str().filter(|s| live || *s == "done") {
        Some("waiting") => ": waiting for GitHub's machine",
        Some("running") => ": running",
        Some("done") => ": done",
        _ => "",
    };
    let link = g["link"].as_str().map(|l| format!(" {l}")).unwrap_or_default();
    Some(format!("GitHub{state}{link}"))
}

/// A job's start attempts (mf-pg06.17), one line each, when there is something to say: more than
/// one, or one whose box never fetched its payload.
fn attempt_lines(j: &Value) -> Vec<String> {
    let Some(a) = j["attempts"].as_array() else { return vec![] };
    if a.len() < 2 && a.iter().all(|x| x["fetched"] == true) {
        return vec![];
    }
    attempt_lines_all(&j["attempts"])
}

/// Every start attempt, one line each: "start 2 at 16:04:11 on n1: no room: ...".
fn attempt_lines_all(a: &Value) -> Vec<String> {
    a.as_array()
        .into_iter()
        .flatten()
        .map(|x| {
            let at = x["at"].as_str().and_then(|t| t.get(11..19)).unwrap_or("?");
            let node = x["node"].as_str().map(|n| format!(" on {n}")).unwrap_or_default();
            format!("start {} at {at}{node}: {}", x["seq"], x["said"].as_str().unwrap_or("?"))
        })
        .collect()
}

fn job_facts(v: &Value) -> String {
    let mut parts = vec![];
    if let Some(n) = v["node"].as_str() {
        parts.push(format!("node {n}"));
    }
    if let Some(w) = v["warm"].as_str() {
        parts.push(format!("warm {w}"));
    }
    if let Some(c) = v["compile_s"].as_u64() {
        parts.push(format!("compile {}", span(c)));
    }
    if let Some(t) = v["test_s"].as_u64() {
        parts.push(format!("tests {}", span(t)));
    }
    parts.join(", ")
}

fn timed(v: &Value) -> String {
    timed_parts(v["waited_s"].as_u64(), v["ran_s"].as_u64(), v["duration_s"].as_u64())
}

/// How many test warnings a run or job carries (mf-wqy.1): summary rows give warning_count,
/// notes give each job's warnings, and a note's count sums its jobs.
fn warning_count(v: &Value) -> usize {
    if let Some(n) = v["warning_count"].as_u64() {
        return n as usize;
    }
    if let Some(a) = v["warnings"].as_array() {
        return a.len();
    }
    v["jobs"].as_array().map(|jobs| jobs.iter().map(warning_count).sum()).unwrap_or(0)
}

/// The status word people read: a passing run or job with warnings says so.
fn status_label(v: &Value) -> String {
    let s = v["status"].as_str().unwrap_or("?");
    if s == "pass" && warning_count(v) > 0 { "pass with warnings".into() } else { s.into() }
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

/// A branch's merge state, as one phrase (mf-grr.2). A merge-queue entry owned by someone else
/// comes with no merge check (merge null); the queue text says it waits its turn (mf-cv9).
fn merge_phrase(i: &Value) -> Option<String> {
    if i["merge"].is_null() {
        return (i["waiting_on"] == "queue" && i["merge_queue"].is_object()).then(|| "waiting its turn".into());
    }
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
    if let Ok(a) = std::env::var("BEADS_ACTOR")
        && !a.is_empty()
    {
        return a;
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
    if let Some(issue) = crate::base::issue_of(&full) {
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

/// The reviewer's sweep (mf-dlf.3): just the branches to look at now, oldest first (the server
/// sorted them), with why each is there and the same reviewer extras as `--by-state`.
pub fn queue_needs_review(v: &Value) -> String {
    let items = v.as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        return "nothing needs review".to_string();
    }
    let mut out = vec!["Needs review:".to_string()];
    for i in &items {
        let branch = i["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/");
        let sha = i["sha"].as_str().unwrap_or("");
        let why = match i["requested_at"].as_str() {
            Some(at) => format!("review requested {at}"),
            None if i["requested"] == true => "review requested".to_string(),
            None => "green, no verdict".to_string(),
        };
        let extra = review_entry_notes(i);
        out.push(format!(
            "  {}/{branch} {} — {}{}",
            i["repo"].as_str().unwrap_or(""),
            &sha[..8.min(sha.len())],
            why,
            if extra.is_empty() { String::new() } else { format!("; {extra}") }
        ));
    }
    out.join("\n")
}

/// One of the server's "why isn't this moving" sentences (mf-pg06.8), as it gave it, then its
/// times: "(for 45m, since 12:01Z; until 12:46Z)".
fn wait_line(w: &Value, now: chrono::DateTime<chrono::Utc>) -> String {
    let at = |k: &str| w[k].as_str().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| t.with_timezone(&chrono::Utc));
    let clock = |t: chrono::DateTime<chrono::Utc>| {
        if t.date_naive() == now.date_naive() { t.format("%H:%MZ").to_string() } else { t.format("%Y-%m-%d %H:%MZ").to_string() }
    };
    let mut times = vec![];
    if let Some(since) = at("since") {
        times.push(format!("for {}, since {}", span((now - since).num_seconds().max(0) as u64), clock(since)));
    }
    if let Some(until) = at("until") {
        times.push(format!("until {}", clock(until)));
    }
    let text = w["text"].as_str().unwrap_or("");
    if times.is_empty() { text.to_string() } else { format!("{text} ({})", times.join("; ")) }
}

/// A repo's own sentences, once: every row carries them.
fn queue_wait_lines(items: &[Value], repo: &str) -> Vec<String> {
    let now = chrono::Utc::now();
    let of_repo = items.iter().filter(|i| i["repo"].as_str() == Some(repo)).find_map(|i| i["queue_waits"].as_array().filter(|w| !w.is_empty()));
    // A rebuild that failed leaves the last copy: said, with since when (mf-pg06.8).
    let old = items.iter().filter(|i| i["repo"].as_str() == Some(repo)).find_map(|i| i["stale_since"].as_str());
    let old = old.map(|t| format!("  mf couldn't work this out again: it shows how things stood at {t}."));
    let reviewers = items.iter().filter(|i| i["repo"].as_str() == Some(repo)).find_map(|i| {
        let r = i["auto_review_repo"]["running"].as_u64()?;
        let note = i["auto_review_repo"]["note"].as_str().map(|n| format!("; {n}")).unwrap_or_default();
        Some(format!("  Automatic reviewers: {r} running{note}."))
    });
    of_repo.into_iter().flatten().map(|w| format!("  {}", wait_line(w, now))).chain(old).chain(reviewers).collect()
}

/// Whether a branch has been untouched for over 3 days (mf-28z3): an unknown time, a queued
/// branch or one with a live passkey ask is current.
fn untouched(row: &Value, now: chrono::DateTime<chrono::Utc>) -> bool {
    if !row["merge_queue"].is_null() || waits_on(row, "passkey") {
        return false;
    }
    row["last_touched"].as_str().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).is_some_and(|t| (now - t.with_timezone(&chrono::Utc)).num_seconds() > 3 * 86400)
}

/// Whether a branch has a sentence of `kind`.
fn waits_on(row: &Value, kind: &str) -> bool {
    row["waits"].as_array().is_some_and(|w| w.iter().any(|w| w["kind"] == kind))
}

/// Where a branch's row is headed, and its word there: what the queue did with it, or what holds
/// it, over what its head looks like (mf-pg06.8). A queued or review-waiting branch stays where
/// it is looked for.
fn group_and_why(row: &Value) -> (&str, &str) {
    let on = row["waiting_on"].as_str().unwrap_or("");
    let why = row["why"].as_str().unwrap_or("");
    match on {
        "queue" | "review" => (on, why),
        _ if waits_on(row, "dropped") => ("dropped", "dropped"),
        "merge" if waits_on(row, "threads") => ("threads", "threads open"),
        _ => (on, why),
    }
}

/// A branch's sentences, under its line.
fn wait_lines<'a>(row: &'a Value, indent: &'a str) -> impl Iterator<Item = String> + 'a {
    let now = chrono::Utc::now();
    let auto = &row["auto_review"];
    let review = auto["status"].as_str().map(|status| {
        let since = (status == "waiting").then(|| auto["since"].as_str()).flatten().map(|s| format!(" since {s}")).unwrap_or_default();
        let reason = auto["reason"].as_str().or((status == "waiting").then_some("waiting for a place"))
            .map(|s| format!(" ({s})")).unwrap_or_default();
        format!("{indent}  Automatic reviewer: {status}{since}{reason}.")
    });
    row["waits"].as_array().into_iter().flatten().flat_map(move |w| {
        // A drop for CI: the command that shows why.
        let log = w["run"].as_u64().filter(|_| w["kind"] == "dropped").map(|run| format!("{indent}    mf ci log {run} shows why."));
        [format!("{indent}  {}", wait_line(w, now))].into_iter().chain(log)
    }).chain(review)
}

pub fn queue_by_state(v: &Value) -> String {
    let items = v.as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        return "nothing open".to_string();
    }
    let mut out = vec![];
    let repos: std::collections::BTreeSet<&str> = items.iter().filter_map(|i| i["repo"].as_str()).collect();
    for repo in repos {
        let said = queue_wait_lines(&items, repo);
        if !said.is_empty() {
            out.push(format!("{repo}:"));
            out.extend(said);
        }
    }
    let now = chrono::Utc::now();
    for (key, title) in [
        ("review", "Needs your review"),
        ("dropped", "Dropped from the merge queue"),
        ("queue", "In the merge queue"),
        ("merge", "Ready to merge"),
        ("threads", "Held by open review threads"),
        ("ci", "Waiting on CI"),
        ("agent", "Waiting on the agent"),
        ("run", "No CI yet"),
    ] {
        let mut group: Vec<_> = items.iter().filter(|i| group_and_why(i).0 == key).collect();
        if group.is_empty() {
            continue;
        }
        // A reviewer picks the oldest request first (mf-a2w), not the queue's repo order; untouched
        // branches go last (mf-28z3).
        if key == "review" {
            group.sort_by(|a, b| untouched(a, now).cmp(&untouched(b, now)).then_with(|| a["requested_at"].as_str().unwrap_or("").cmp(b["requested_at"].as_str().unwrap_or(""))));
        } else {
            group.sort_by_key(|i| untouched(i, now));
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
            let warnings = i["warning_count"].as_u64().unwrap_or(0);
            let warn = if warnings > 0 { format!("; pass with warnings ({warnings} test warning(s))") } else { String::new() };
            out.push(format!(
                "  {}/{branch} {} — {}{}{warn}",
                i["repo"].as_str().unwrap_or(""),
                &sha[..8.min(sha.len())],
                group_and_why(i).1,
                if extra.is_empty() { String::new() } else { format!("; {extra}") }
            ));
            out.extend(wait_lines(i, "  "));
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

/// `mf queue`'s default view (mf-grr.1): each repo's branches under their issue, issues under
/// their epic, with counts; each branch with what it waits on and how it stands against main.
/// Branches no one has run CI on are counted, not listed (`--json` lists them).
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
        let epic = i["epic"].as_str().map(str::to_string).or_else(|| crate::base::epic_of(&issue)).unwrap_or_else(|| issue.clone());
        tree.entry(repo).or_default().entry(epic).or_default().entry(issue).or_default().push(i);
    }
    let mut out = vec![];
    let repos: std::collections::BTreeSet<&String> = tree.keys().chain(idle.keys()).collect();
    let now = chrono::Utc::now();
    for repo in repos {
        out.push(format!("{repo}:"));
        // An owner's pause of the repo's merge queue (mf-zy1d), once at the top.
        if let Some(p) = items.iter().filter(|i| i["repo"].as_str() == Some(repo.as_str())).find_map(|i| i["merge_queue"]["paused"].as_str()) {
            out.push(format!("  merge queue {p}"));
        }
        out.extend(queue_wait_lines(&items, repo.as_str()));
        if let Some(epics) = tree.get(repo) {
            // Branches with no issue last.
            let mut keys: Vec<&String> = epics.keys().collect();
            keys.sort_by_key(|k| (k.is_empty(), (*k).clone()));
            for epic in keys {
                let issues = &epics[epic];
                let n: usize = issues.values().map(Vec::len).sum();
                let label = if epic.is_empty() { "no issue".to_string() } else { epic.clone() };
                let what = if issues.len() > 1 || issues.keys().any(|k| k != epic) {
                    format!("{label}: {} issue(s), {n} {}", issues.len(), if n == 1 { "branch" } else { "branches" })
                } else {
                    format!("{label}: {n} {}", if n == 1 { "branch" } else { "branches" })
                };
                out.push(format!("  {what}"));
                for (issue, branches) in issues {
                    let indent = if issue != epic && !issue.is_empty() {
                        out.push(format!("    {issue}"));
                        "      "
                    } else {
                        "    "
                    };
                    let mut branches: Vec<&Value> = branches.to_vec();
                    branches.sort_by_key(|i| untouched(i, now));
                    for i in branches {
                        let branch = i["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/");
                        let sha = i["sha"].as_str().unwrap_or("");
                        let mut said = group_and_why(i).1.to_string();
                        if let Some(m) = merge_phrase(i) {
                            said = format!("{said}; {m}");
                        }
                        if let Some(q) = i["merge_queue"].as_object() {
                            let paused = q.get("paused").and_then(Value::as_str).map(|p| format!(" ({p})")).unwrap_or_default();
                            said = format!("{said}; merge queue #{}{paused}: {}", q["place"], q["why"].as_str().unwrap_or(""));
                        }
                        // Said once: a drop's own sentence is among the waits below.
                        let in_waits = i["waits"].as_array().is_some_and(|w| w.iter().any(|w| w["kind"] == "dropped"));
                        if let Some(d) = i["dropped"].as_str().filter(|_| !in_waits) {
                            said = format!("{said}; dropped from the merge queue: {d}");
                        }
                        let timing = queue_timing(i);
                        if !timing.is_empty() {
                            said = format!("{said}; {timing}");
                        }
                        let warnings = i["warning_count"].as_u64().unwrap_or(0);
                        if warnings > 0 {
                            said.push_str(&format!("; pass with warnings ({warnings} test warning(s))"));
                        }
                        out.push(format!("{indent}{branch} {} — {said}", &sha[..8.min(sha.len())]));
                        out.extend(wait_lines(i, indent));
                    }
                }
            }
        }
        if let Some(n) = idle.get(repo) {
            out.push(format!("  and {n} {} with no CI yet (mf ci run starts one; --json lists them)", if *n == 1 { "branch" } else { "branches" }));
        }
    }
    out.join("\n")
}

fn outcome_text(v: &Value) -> String {
    let warned: Vec<String> = ["audit_warnings", "evidence_warnings"]
        .iter()
        .flat_map(|k| v[*k].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .map(|w| format!("warning: {w}"))
        .collect();
    let branches = v["branches"].as_array().cloned().unwrap_or_default();
    if branches.is_empty() {
        return warned.into_iter().chain(["no branches in this history".to_string()]).collect::<Vec<_>>().join("\n");
    }
    let mut out = warned;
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
                    status_label(r),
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
        if let Some(a) = b["archived"].as_object() {
            let who = a["by"].as_str().unwrap_or("unknown");
            let by = a["on_behalf_of"].as_str().map(|o| format!("{who} for {o}")).unwrap_or_else(|| who.to_string());
            out.push(format!(
                "  archived {} by {}{} at {}{}",
                a["sha"].as_str().unwrap_or("?"),
                by,
                a["why"].as_str().map(|w| format!(": {w}")).unwrap_or_default(),
                a["at"].as_str().unwrap_or("?"),
                a["restore"].as_str().map(|r| format!("; restore with `{r}`")).unwrap_or_default()
            ));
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

/// A run's cause as `mf ci status` says it (mf-pg06.7), the one the API counts.
fn cause_said(c: &Value) -> Option<String> {
    let cause = c["cause"].as_str()?;
    let more: Vec<String> = [c["kind"].as_str().map(str::to_string), c["resource"].as_str().map(|r| format!("on {r}"))].into_iter().flatten().collect();
    Some(if more.is_empty() { format!("cause: {cause}") } else { format!("cause: {cause} ({})", more.join(", ")) })
}

/// What `mf ci run` says of the server's answer `v` (mf-9fz6: a run whose waiting jobs moved to the
/// front names them).
fn ci_run_said(v: &Value, branch: &str, first: bool) -> String {
    let sha = v["sha"].as_str().unwrap_or("");
    let jobs: Vec<&str> = v["moved_jobs"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let moved = format!("moved its waiting job{} ({}) to the front of the box line, behind main's jobs and the jobs already granted room", if jobs.len() == 1 { "" } else { "s" }, jobs.join(", "));
    let state = match (v["already"] == true, v["first"] == true, first) {
        (_, true, _) if !jobs.is_empty() => moved.as_str(),
        (_, true, _) => "CI queued first, ahead of everything waiting",
        (true, false, true) => "already running (nothing waits to move)",
        (true, _, _) => "already queued or running",
        _ => "CI queued",
    };
    format!("{} at {}: {state} (mf ci wait {branch})", v["ref"].as_str().unwrap_or(""), &sha[..12.min(sha.len())])
}

#[cfg(test)]
mod tests {
    #[test]
    fn imported_github_runs_are_listed_apart_and_said_not_to_count() {
        let v = serde_json::json!({ "github_runs": [{ "run": 12, "status": "fail", "workflow": "ci", "event": "push", "head_repo": "x/r", "waited_s": 5, "ran_s": 65, "link": "https://github.com/o/r/actions/runs/1/attempts/1", "jobs": [{ "job": "ci/test", "status": "fail" }] }] });
        let got = super::github_lines(&v).join("\n");
        assert!(got.contains("GitHub run 12:") && got.contains("(ci, push, from x/r)") && got.contains("not counted by mf") && got.contains("ci/test") && got.contains("actions/runs/1"), "{got}");
        assert!(super::github_lines(&serde_json::json!({})).is_empty());
    }

    use super::{attempt_lines, cause_said, ci_run_said, job_facts, outcome_text, queue_by_state, start_lines};
    use serde_json::json;

    #[test]
    fn a_jobs_start_attempts_are_listed_under_it_when_there_is_something_to_say() {
        // mf-pg06.17: each start in a line, when there were several or one never started.
        let at = |seq: u64, fetched: bool, said: &str| json!({ "seq": seq, "at": "2026-12-23T16:04:11Z", "node": "n1", "fetched": fetched, "said": said });
        let j = json!({ "attempts": [at(1, false, "no room: home1: no room for the box: CPU"), at(2, true, "started: ran to its own end")] });
        assert_eq!(attempt_lines(&j), ["start 1 at 16:04:11 on n1: no room: home1: no room for the box: CPU", "start 2 at 16:04:11 on n1: started: ran to its own end"]);
        assert!(attempt_lines(&json!({ "attempts": [at(1, true, "started: ran to its own end")] })).is_empty(), "one start that ran says nothing more");
        assert_eq!(attempt_lines(&json!({ "attempts": [at(1, false, "ended before it started: x")] })).len(), 1, "one that never started is said");
        assert!(attempt_lines(&json!({})).is_empty());
        let held = json!({ "paused": { "said": "paused by oval until 17:35 UTC: CI is draining" }, "attempts": [at(1, false, "no room: x")] });
        assert_eq!(start_lines(&held), ["paused by oval until 17:35 UTC: CI is draining", "start 1 at 16:04:11 on n1: no room: x"], "a drain's pause first");
        let there = json!({ "status": "queued", "github": { "state": "waiting", "link": "https://github.com/o/r/actions/runs/7" } });
        assert_eq!(start_lines(&there), ["GitHub: waiting for GitHub's machine https://github.com/o/r/actions/runs/7"]);
        let ended = json!({ "status": "error", "github": { "state": "running" } });
        assert_eq!(start_lines(&ended), ["GitHub"]);
        assert_eq!(start_lines(&json!({ "github": { "home": "no verdict" } })), ["not on GitHub: no verdict"]);
    }

    #[test]
    fn mf_ci_status_says_how_the_repo_stands_with_github() {
        use super::connection_lines;
        use serde_json::{Value, json};
        let said = |c: Value| connection_lines(&c).join("\n");
        let sha = "0123456789abcdef";
        let pushed = json!({ "github": "o/r", "sha": sha, "pushed_at": "2026-12-31T10:00:00Z" });
        assert_eq!(said(Value::Null), "", "an older server");
        assert_eq!(said(json!({ "setting": "none", "connected": false, "main": {} })), "GitHub: not connected");
        assert_eq!(said(json!({ "setting": "none", "connected": false, "reads": "o/r", "main": {} })), "GitHub: mf reads the Actions runs of o/r; no job runs there and main is not pushed there");
        let set = |connected: bool, jobs: Value, push: bool, reason: Value, main: Value| json!({ "setting": "set", "connected": connected, "github": "o/r", "url": "https://github.com/o/r", "jobs": jobs, "push_main": push, "reason": reason, "main": main });
        assert_eq!(said(set(true, json!(["ci/test", "ci/lint"]), true, Value::Null, pushed.clone())), "GitHub: connected to https://github.com/o/r\n  jobs that run there: ci/test, ci/lint\n  main pushed 0123456789ab to o/r at 2026-12-31 10:00:00 UTC");
        assert_eq!(said(set(true, json!([]), false, Value::Null, json!({}))), "GitHub: connected to https://github.com/o/r\n  no job runs there\n  main is not pushed there");
        assert_eq!(said(set(true, json!([]), true, Value::Null, json!({ "behind_since": "2026-12-31T10:00:00Z", "failures": 2, "error": "rejected" }))), "GitHub: connected to https://github.com/o/r\n  no job runs there\n  main never pushed yet\n  behind since 2026-12-31 10:00:00 UTC (2 failure(s) in a row): rejected");
        assert_eq!(said(set(false, json!(["ci/test"]), true, json!("not listed"), json!({ "behind_since": "2026-12-31T10:00:00Z", "error": "not listed" }))), "GitHub: set up for o/r, not used: not listed\n  jobs set to run there, run here meanwhile: ci/test\n  main never pushed yet\n  behind since 2026-12-31 10:00:00 UTC");
        assert_eq!(said(json!({ "setting": "unreadable", "connected": false, "reason": "its GitHub setting is unreadable: x", "main": {} })), "GitHub: not used: its GitHub setting is unreadable: x");
    }

    #[test]
    fn mf_ci_status_says_a_runs_cause_as_the_api_counts_it() {
        assert_eq!(cause_said(&json!({ "cause": "infra", "kind": "never-started", "resource": "rust" })).as_deref(), Some("cause: infra (never-started, on rust)"));
        assert_eq!(cause_said(&json!({ "cause": "superseded" })).as_deref(), Some("cause: superseded"));
        assert_eq!(cause_said(&json!(null)), None);
    }

    #[test]
    fn ci_run_first_names_the_waiting_jobs_it_moved() {
        // mf-9fz6: --first on a run already waiting for boxes says which of its jobs moved.
        let v = json!({ "ref": "refs/heads/agent/x", "sha": "abcdef0123456789", "already": true, "first": true, "moved_jobs": ["ci/build", "ci/test"] });
        let said = ci_run_said(&v, "agent/x", true);
        assert!(said.contains("moved its waiting jobs (ci/build, ci/test) to the front of the box line"), "{said}");
        let v = json!({ "ref": "refs/heads/agent/x", "sha": "abcdef0123456789", "already": true, "first": false, "moved_jobs": [] });
        assert!(ci_run_said(&v, "agent/x", true).contains("already running (nothing waits to move)"));
    }

    #[test]
    fn a_jobs_facts_read_as_people_say_them() {
        // mf-ern9: mf ci status's job line says where and how the job ran.
        let j = serde_json::json!({ "node": "local", "warm": "hit", "compile_s": 86, "test_s": 575 });
        assert_eq!(job_facts(&j), "node local, warm hit, compile 1m26s, tests 9m35s");
        assert_eq!(job_facts(&serde_json::json!({ "node": "ovh" })), "node ovh");
        assert_eq!(job_facts(&serde_json::json!({})), "");
    }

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
    fn mf_queue_text_leaves_batch_stats_to_json() {
        let v = json!([{
            "repo": "r", "ref": "refs/heads/agent/mf-1", "sha": "abcdef012345", "issue": "mf-1",
            "why": "in the merge queue", "waiting_on": "queue",
            "merge_queue": { "place": 1, "state": "rebased", "why": "testing" },
            "n": 7, "p": 0.9, "seen": 20.0, "bad": 2.0,
            "merge_queue_settings": { "pass_chance": 0.5, "remember": 30, "min_batch": 1, "max_batch": 32 }
        }]);
        let s = super::queue_by_issue(&v);
        assert!(!s.contains("merge queue: n="), "no batch stats line in text: {s}");
        assert!(!s.contains("pass_chance") && !s.contains("seen="), "no settings in text: {s}");
        assert!(s.contains("agent/mf-1"), "{s}");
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
    fn a_pass_with_warnings_run_and_job_say_so() {
        // mf-wqy.1: it is still "pass" in the API for gates, and people read "pass with warnings".
        let v = json!({"sha": "abcdef012345", "ci": {
            "status": "pass", "run": 3, "summary": "1 job(s) passed with warnings", "duration_s": 645,
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "duration_s": 645,
                "warnings": [{ "kind": "flaky", "test": "tests::flaky", "file": "src/lib.rs", "line": 8, "retries": 1, "count": 2 }] }]
        }});
        let s = super::Client::ci_line(&v);
        assert!(s.contains("pass with warnings") && s.contains("1 job(s) passed with warnings"), "{s}");
        let j = &v["ci"]["jobs"][0];
        assert_eq!(super::status_label(j), "pass with warnings");
        assert_eq!(super::warning_count(j), 1);
        let row = json!({"status": "pass", "warning_count": 1});
        assert_eq!(super::status_label(&row), "pass with warnings");
        assert_eq!(super::status_label(&json!({"status": "pass", "warning_count": 0})), "pass");
        let q = json!([{ "repo": "r", "ref": "refs/heads/agent/x", "sha": "abcdef012345", "waiting_on": "merge", "why": "green: ready to merge", "warning_count": 1 }]);
        let s = super::queue_by_state(&q);
        assert!(s.contains("pass with warnings") && s.contains("1 test warning(s)"), "{s}");
        let s = super::queue_by_issue(&q);
        assert!(s.contains("pass with warnings") && s.contains("1 test warning(s)"), "{s}");
        let o = json!({"branches": [{"ref": "refs/heads/agent/x", "heads": [{"sha": "abcdef012345", "at": "2026-12-17T10:00:00Z", "runs": [{
            "run": 3, "status": "pass", "started": "2026-12-17T10:00:00Z", "summary": "1 job(s) passed with warnings",
            "warning_count": 1, "warnings": [{"test": "tests::flaky", "count": 2}],
        }], "reviews": []}], "queue": [], "merges": [], "reverts": [], "main_broken_by": []}]});
        let s = super::outcome_text(&o);
        assert!(s.contains("CI run 3 pass with warnings"), "{s}");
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
    fn an_outcome_warns_when_the_run_history_table_cannot_be_read() {
        let v = json!({"evidence_warnings": ["CI run history in mf.db could not be read: boom; only the latest runs in CI notes are shown"], "branches": []});
        let s = outcome_text(&v);
        assert!(s.contains("warning: CI run history in mf.db could not be read: boom; only the latest runs in CI notes are shown"), "{s}");
        assert!(s.contains("no branches in this history"), "{s}");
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
    fn mf_queue_heads_a_dropped_or_held_branch_as_such_and_says_where_to_look() {
        let row = |name: &str, on: &str, waits: serde_json::Value| serde_json::json!({ "repo": "r", "ref": format!("refs/heads/agent/{name}"), "sha": "a1a1a1a1", "waiting_on": on, "why": "green: ready to merge", "dropped": null, "waits": waits });
        let rows = serde_json::json!([
            row("gone", "merge", serde_json::json!([{ "kind": "dropped", "text": "The queue dropped it.", "run": 4 }])),
            row("talk", "merge", serde_json::json!([{ "kind": "threads", "text": "1 review thread is open." }])),
            row("seen", "review", serde_json::json!([{ "kind": "dropped", "text": "The queue dropped it." }, { "kind": "review", "text": "Waits for a review." }])),
        ]);
        let out = queue_by_state(&rows);
        assert!(out.contains("Needs your review:\n  r/agent/seen"), "{out}");
        assert!(out.contains("Dropped from the merge queue:\n  r/agent/gone a1a1a1a1 — dropped\n"), "{out}");
        assert!(out.contains("Held by open review threads:\n  r/agent/talk a1a1a1a1 — threads open\n"), "{out}");
        assert!(out.contains("mf ci log 4 shows why.") && !out.contains("ready to merge\n  r/agent/gone"), "{out}");
        let tree = super::queue_by_issue(&rows);
        assert!(tree.contains("agent/gone a1a1a1a1 — dropped") && tree.contains("agent/talk a1a1a1a1 — threads open") && tree.contains("mf ci log 4 shows why."), "{tree}");
    }

    #[test]
    fn mf_queue_heads_threads_on_a_green_branch_and_names_a_log_only_for_a_drop() {
        let row = |kind: &str| serde_json::json!({ "repo": "r", "ref": "refs/heads/agent/x", "sha": "a1a1a1a1", "waiting_on": "merge", "why": "green: ready to merge",
            "waits": [{ "kind": kind, "text": "Said.", "run": 4 }] });
        assert_eq!(super::group_and_why(&row("threads")), ("threads", "threads open"));
        let said = |kind: &str| super::wait_lines(&row(kind), "").collect::<Vec<_>>().join("\n");
        assert!(said("dropped").contains("mf ci log 4"));
        assert!(!said("passed").contains("mf ci log"), "{}", said("passed"));
    }

    #[test]
    fn mf_queue_prints_the_servers_sentences_with_their_times() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-26T12:46:00Z").unwrap().with_timezone(&chrono::Utc);
        let w = serde_json::json!({ "text": "ci/test runs on n2.", "since": "2026-12-26T12:01:00Z", "until": "2026-12-26T13:00:00Z" });
        assert_eq!(super::wait_line(&w, now), "ci/test runs on n2. (for 45m, since 12:01Z; until 13:00Z)");
        let w = serde_json::json!({ "text": "Draft: its agent isn't done." });
        assert_eq!(super::wait_line(&w, now), "Draft: its agent isn't done.");
        let row = serde_json::json!({ "repo": "r", "ref": "refs/heads/agent/x", "sha": "a1a1a1a1", "waiting_on": "review", "why": "review requested",
            "waits": [{ "text": "Waits for a review; a reviewer's verdict moves it." }], "queue_waits": [{ "text": "The queue is paused by alex: main is red. An owner resumes it." }] });
        for said in [super::queue_by_issue(&serde_json::json!([row])), super::queue_by_state(&serde_json::json!([row]))] {
            assert_eq!(said.matches("The queue is paused by alex").count(), 1, "{said}");
            assert!(said.contains("Waits for a review; a reviewer's verdict moves it."), "{said}");
        }
        // A drop with its own sentence is said once; without one (a server before), its reason is.
        let mut row = serde_json::json!({ "repo": "r", "ref": "refs/heads/agent/y", "sha": "a1a1a1a1", "waiting_on": "agent", "why": "fix CI", "dropped": "its CI failed",
            "waits": [{ "kind": "dropped", "text": "Dropped: its CI failed. Push a fix or queue it again." }] });
        let said = super::queue_by_issue(&serde_json::json!([row]));
        assert!(said.matches("its CI failed").count() == 1 && !said.contains("dropped from"), "{said}");
        row["waits"] = serde_json::json!([]);
        assert!(super::queue_by_issue(&serde_json::json!([row])).contains("dropped from the merge queue: its CI failed"));
    }
    #[test]
    fn mf_queue_puts_branches_untouched_for_days_last_and_keeps_queued_and_passkey_current() {
        // mf-28z3: untouched branches go last in both views; a queued branch, a live passkey ask
        // and an unknown time stay current.
        let now = chrono::Utc::now();
        let at = |secs: i64| (now - chrono::Duration::seconds(secs)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let old = at(10 * 86400);
        let rows = serde_json::json!([
            { "repo": "r", "ref": "refs/heads/agent/old-review", "sha": "aaaa0000aaaa", "waiting_on": "review", "why": "review requested", "requested_at": "2026-01-01T00:00:00Z", "last_touched": old, "waits": [] },
            { "repo": "r", "ref": "refs/heads/agent/new-review", "sha": "bbbb0000bbbb", "waiting_on": "review", "why": "review requested", "requested_at": "2026-01-02T00:00:00Z", "last_touched": at(60), "waits": [] },
            { "repo": "r", "ref": "refs/heads/agent/old-merge", "sha": "dddd0000dddd", "waiting_on": "merge", "issue": "mf-1", "why": "ready to merge", "last_touched": old, "waits": [] },
            { "repo": "r", "ref": "refs/heads/agent/edge-merge", "sha": "cccc0000cccc", "waiting_on": "merge", "issue": "mf-1", "why": "ready to merge", "last_touched": at(3 * 86400), "waits": [] },
            { "repo": "r", "ref": "refs/heads/agent/unknown-merge", "sha": "eeee0000eeee", "waiting_on": "merge", "issue": "mf-1", "why": "ready to merge", "waits": [] },
            { "repo": "r", "ref": "refs/heads/agent/queued-old", "sha": "ffff0000ffff", "waiting_on": "queue", "issue": "mf-2", "why": "in the merge queue, place 1", "merge_queue": { "place": 1, "why": "testing" }, "last_touched": old, "waits": [] },
            { "repo": "r", "ref": "refs/heads/agent/passkey-old", "sha": "111100001111", "waiting_on": "merge", "issue": "mf-1", "why": "needs a passkey", "last_touched": old, "waits": [{ "kind": "passkey", "text": "Waits for a passkey." }] },
        ]);
        let state = queue_by_state(&rows);
        assert!(state.find("r/agent/new-review").unwrap() < state.find("r/agent/old-review").unwrap(), "current before untouched, even with an older request: {state}");
        let ready = state.split("Ready to merge:\n").nth(1).unwrap();
        let old_at = ready.find("r/agent/old-merge").unwrap();
        for current in ["r/agent/edge-merge", "r/agent/unknown-merge", "r/agent/passkey-old"] {
            assert!(ready.find(current).unwrap() < old_at, "current or unknown before untouched: {current}: {ready}");
        }
        assert!(state.contains("r/agent/queued-old") && state.contains("r/agent/passkey-old"), "queued and passkey branches are still listed: {state}");
        let issue = super::queue_by_issue(&rows);
        let issue_mf1 = issue.split("mf-1:").nth(1).unwrap();
        let old_at = issue_mf1.find("agent/old-merge").unwrap();
        assert!(issue_mf1.find("agent/edge-merge").unwrap() < old_at && issue_mf1.find("agent/unknown-merge").unwrap() < old_at && issue_mf1.find("agent/passkey-old").unwrap() < old_at, "untouched last under its issue: {issue_mf1}");
    }

}
