//! Watching branches over SSE: `mf watch` (mf-83s).

use super::{ApiError, Client, SetAuth, agent, enc};
use anyhow::Result;
use serde_json::{Value, json};
use std::time::Duration;

impl Client {
    /// `mf watch` (mf-83s): one line per branch event over one long-lived Server-Sent Events
    /// connection; after a drop it reconnects with Last-Event-ID and gets what it missed.
    pub fn watch(&self, repo: &str, branch: Option<&str>, all: bool) -> Result<()> {
        use std::io::{BufRead, Write};
        let mut url = format!("{}/api/watch?repo={}", self.url.trim_end_matches('/'), enc(repo));
        if all {
            url.push_str("&all=1");
        }
        if let Some(b) = branch {
            url.push_str(&format!("&branch={}", enc(b)));
        }
        let mut last_id: Option<u64> = None;
        let mut backoff = Duration::from_millis(500);
        loop {
            let mut req = agent(&self.url).get(&url).set_auth(self.token.as_deref()).set("Accept", "text/event-stream").timeout(Duration::from_secs(90));
            if let Some(id) = last_id {
                req = req.set("Last-Event-ID", &id.to_string());
            }
            let resp = match req.call() {
                Ok(r) => {
                    backoff = Duration::from_millis(500);
                    r
                }
                Err(ureq::Error::Status(502..=504, _)) => {
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                    continue;
                }
                Err(ureq::Error::Status(status, r)) => return Err(ApiError { status, body: r.into_json().unwrap_or(Value::Null) }.into()),
                Err(_) => {
                    // The server or the connection went away: reconnect from the last event id.
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                    continue;
                }
            };
            let mut reader = std::io::BufReader::new(resp.into_reader());
            let (mut id, mut name, mut data) = (None::<u64>, String::new(), String::new());
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let l = line.trim_end_matches(['\r', '\n']);
                if l.is_empty() {
                    if !data.is_empty() {
                        if let Some(i) = id {
                            last_id = Some(i);
                        }
                        let mut v: Value = serde_json::from_str(&data).unwrap_or_else(|_| json!({ "data": data.clone() }));
                        if let Some(o) = v.as_object_mut() {
                            if !o.contains_key("event") {
                                o.insert("event".into(), json!(if name.is_empty() { "message" } else { &name }));
                            }
                            if let Some(i) = id {
                                o.insert("id".into(), json!(i));
                            }
                        }
                        if self.json {
                            println!("{}", serde_json::to_string(&v)?);
                        } else {
                            println!("{}", watch_line(&v));
                        }
                        let _ = std::io::stdout().flush();
                        if branch.is_some() && v["event"] == "archived" {
                            return Ok(());
                        }
                    }
                    id = None;
                    name.clear();
                    data.clear();
                    continue;
                }
                if let Some(v) = l.strip_prefix("id: ") {
                    id = v.trim().parse().ok();
                } else if let Some(v) = l.strip_prefix("data: ") {
                    data.push_str(v);
                } else if let Some(v) = l.strip_prefix("event: ") {
                    name = v.to_string();
                }
                // A line starting with ':' is a keep-alive comment.
            }
            // The stream ended: reconnect from the last event id we printed.
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// One `mf watch` event as one line: what happened, on which branch, and its detail.
fn watch_line(v: &Value) -> String {
    let branch = v["branch"].as_str().unwrap_or("?");
    let event = v["event"].as_str().unwrap_or("?");
    let sha = v["sha"].as_str().unwrap_or("");
    let short = &sha[..12.min(sha.len())];
    let detail = match event {
        "ci" => format!("CI {} at {}", v["status"].as_str().unwrap_or("?"), short),
        "review" => match v["what"].as_str() {
            Some("verdict") => format!("{} at {}", v["verdict"].as_str().unwrap_or("?"), short),
            Some("requested") => format!("requested at {}", v["at"].as_str().unwrap_or("?")),
            Some("threads") => format!("{} open review thread(s)", v["open"]),
            _ => v.get("what").and_then(Value::as_str).unwrap_or("review").to_string(),
        },
        "queued" => format!("in the merge queue, place {} ({})", v["place"], v["state"].as_str().unwrap_or("queued")),
        "queue_place" => format!("place {} -> {}", v["was"], v["place"]),
        "dropped" => format!("dropped: {}", v["why"].as_str().unwrap_or("?")),
        "archived" => match v["archived"]["why"].as_str() {
            Some(w) if !w.is_empty() => w.to_string(),
            _ => "archived".to_string(),
        },
        "merged" => format!("merged at {}", short),
        "needs_rebase" => {
            let conflicts: Vec<&str> = v["conflicts"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            if conflicts.is_empty() {
                "needs a rebase onto main".to_string()
            } else {
                format!("needs a rebase onto main: conflicts with {}", conflicts.join(", "))
            }
        }
        _ => serde_json::to_string(v).unwrap_or_default(),
    };
    format!("{event}: {branch} {detail}")
}

