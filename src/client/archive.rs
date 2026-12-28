//! `mf archive` client commands (mf-nrbh): archive a branch by hand, restore one, and the
//! `--in-main` and `--replaced` lists.

use super::{ApiError, Client, enc};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

fn branches_of(v: &Value) -> Vec<Value> {
    v["branches"].as_array().cloned().unwrap_or_default()
}

fn ago(at: &str, known: bool) -> String {
    let suffix = if known { "" } else { " (commit date)" };
    format!("{at}{suffix}")
}

impl Client {
    /// `mf archive <branch> -m <why>` on one repo.
    pub fn archive(&self, repo: &str, branch: &str, why: &str) -> Result<()> {
        let v = self.post(&format!("/api/repos/{}/archive", enc(repo)), json!({ "ref": branch, "why": why }))?;
        self.print(&v, |v| {
            let verb = if v["already_archived"].as_bool() == Some(true) { "finished cleanup for archived" } else { "archived" };
            let mut s = format!(
                "{verb} {} at {} -> {}: {}",
                v["ref"].as_str().unwrap_or(branch).trim_start_matches("refs/heads/"),
                &v["sha"].as_str().unwrap_or("")[..12.min(v["sha"].as_str().unwrap_or("").len())],
                v["archived"].as_str().unwrap_or("?"),
                v["why"].as_str().unwrap_or("")
            );
            for f in v["cleanup_failures"].as_array().into_iter().flatten() {
                s.push_str(&format!(
                    "\nwarning: cleanup unfinished: {} (mf goes on trying: a second `mf archive {branch}` or the next queue pass retries it)",
                    f.as_str().unwrap_or("?")
                ));
            }
            s
        });
        Ok(())
    }

    /// `mf archive --restore <branch>[@<sha12>]` on one repo.
    pub fn archive_restore(&self, repo: &str, spec: &str) -> Result<()> {
        let v = self.post(&format!("/api/repos/{}/archive/restore", enc(repo)), json!({ "ref": spec }))?;
        self.print(&v, |v| {
            format!(
                "restored {} at {} (removed {})\n{}",
                v["ref"].as_str().unwrap_or(spec).trim_start_matches("refs/heads/"),
                &v["sha"].as_str().unwrap_or("")[..12.min(v["sha"].as_str().unwrap_or("").len())],
                v["archived"].as_str().unwrap_or("?"),
                v["note"].as_str().unwrap_or("")
            )
        });
        Ok(())
    }

    fn repos_for_archive(&self, repo: Option<&str>) -> Result<Vec<String>> {
        if let Some(r) = repo {
            return Ok(vec![r.to_string()]);
        }
        let v = self.get_long("/api/repos")?;
        Ok(v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect())
    }

    /// `mf archive --in-main` and `--in-main --yes` (all readable repos when `repo` is None).
    pub fn archive_in_main(&self, repo: Option<&str>, yes: bool) -> Result<()> {
        let repos = self.repos_for_archive(repo)?;
        let mut listed_rows: Vec<Value> = vec![];
        let mut unchecked_rows: Vec<Value> = vec![];
        let mut archived: Vec<Value> = vec![];
        let mut skipped: Vec<Value> = vec![];
        let mut failures = vec![];
        for r in &repos {
            let list = match self.get_long(&format!("/api/repos/{}/archive/in-main", enc(r))) {
                Ok(v) => v,
                Err(e) => {
                    if !yes {
                        return Err(e).with_context(|| format!("listing {r}'s branches already in main"));
                    }
                    skipped.push(json!({ "repo": r, "why": format!("{e:#}") }));
                    continue;
                }
            };
            let rows = branches_of(&list);
            listed_rows.extend(rows.clone());
            if let Some(un) = list["unchecked"].as_array() {
                unchecked_rows.extend(un.iter().cloned().map(|mut u| {
                    if let Some(o) = u.as_object_mut() {
                        o.insert("repo".into(), json!(r));
                        o.insert("unchecked".into(), json!(true));
                    }
                    u
                }));
            }
            if !yes {
                continue;
            }
            if rows.is_empty() {
                continue;
            }
            let refs: Vec<Value> = rows.iter().filter_map(|x| Some(json!({ "ref": x["ref"].as_str()?, "sha": x["sha"].as_str()? }))).collect();
            match self.post_long(&format!("/api/repos/{}/archive/in-main", enc(r)), json!({ "branches": refs })) {
                Ok(v) => {
                    archived.extend(v["archived"].as_array().cloned().unwrap_or_default());
                    skipped.extend(v["skipped"].as_array().cloned().unwrap_or_default().into_iter().map(|mut s| { s["repo"] = json!(r); s }));
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if matches!(e.downcast_ref::<ApiError>(), Some(a) if a.status == 403) {
                        skipped.push(json!({ "repo": r, "why": msg }));
                    } else {
                        failures.push(format!("{r}: {msg}"));
                    }
                }
            }
        }
        if self.json {
            let out = if yes {
                json!({ "archived": archived, "skipped": skipped, "listed": listed_rows, "unchecked": unchecked_rows })
            } else {
                let mut rows = listed_rows.clone();
                rows.extend(unchecked_rows.clone());
                json!(rows)
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else if !yes {
            if listed_rows.is_empty() && unchecked_rows.is_empty() {
                println!("no branches whose content is already in main");
            } else {
                let mut last = "";
                for x in &listed_rows {
                    let r = x["repo"].as_str().unwrap_or("?");
                    if r != last {
                        println!("{r}:");
                        last = r;
                    }
                    let sha = x["sha"].as_str().unwrap_or("");
                    let main_sha = x["main_commit"].as_str().unwrap_or("?");
                    let main_short = &main_sha[..12.min(main_sha.len())];
                    if x["found_by"].as_str() == Some("patch-id") {
                        println!(
                            "  {} {}  last pushed {}  landed as {}; main has changed since ({})",
                            x["branch"].as_str().unwrap_or("?"),
                            &sha[..12.min(sha.len())],
                            ago(x["last_pushed"].as_str().unwrap_or("?"), x["pushed_time_known"].as_bool().unwrap_or(false)),
                            main_short,
                            x["main_subject"].as_str().unwrap_or("")
                        );
                    } else {
                        println!(
                            "  {} {}  last pushed {}  by {}  (main {} {})",
                            x["branch"].as_str().unwrap_or("?"),
                            &sha[..12.min(sha.len())],
                            ago(x["last_pushed"].as_str().unwrap_or("?"), x["pushed_time_known"].as_bool().unwrap_or(false)),
                            x["found_by"].as_str().unwrap_or("?"),
                            main_short,
                            x["main_subject"].as_str().unwrap_or("")
                        );
                    }
                }
                for x in &unchecked_rows {
                    let r = x["repo"].as_str().unwrap_or("?");
                    if r != last {
                        println!("{r}:");
                        last = r;
                    }
                    let sha = x["sha"].as_str().unwrap_or("");
                    println!("  {} {}  {}", x["branch"].as_str().unwrap_or("?"), &sha[..12.min(sha.len())], x["why"].as_str().unwrap_or("could not be checked"));
                }
            }
        } else {
            for a in &archived {
                println!(
                    "{}: archived {} at {} -> {}: {}",
                    a["repo"].as_str().unwrap_or("?"),
                    a["ref"].as_str().unwrap_or("?").trim_start_matches("refs/heads/"),
                    &a["sha"].as_str().unwrap_or("")[..12.min(a["sha"].as_str().unwrap_or("").len())],
                    a["archived"].as_str().unwrap_or("?"),
                    a["why"].as_str().unwrap_or("")
                );
                for f in a["cleanup_failures"].as_array().into_iter().flatten() {
                    println!("  warning: cleanup unfinished: {} (mf goes on trying: the next queue pass or another archive retries it)", f.as_str().unwrap_or("?"));
                }
            }
            for s in &skipped {
                if let Some(r) = s["ref"].as_str() {
                    println!("{}: skipped {}: {}", s["repo"].as_str().unwrap_or("?"), r, s["why"].as_str().unwrap_or(""));
                } else {
                    println!("{}: skipped: {}", s["repo"].as_str().unwrap_or("?"), s["why"].as_str().unwrap_or(""));
                }
            }
            if archived.is_empty() && skipped.is_empty() {
                println!("no branches whose content is already in main");
            }
        }
        if !failures.is_empty() {
            bail!("{}", failures.join("; "));
        }
        Ok(())
    }

    /// `mf archive --replaced`: list branches whose issue landed under another branch name.
    pub fn archive_replaced(&self, repo: Option<&str>) -> Result<()> {
        let repos = self.repos_for_archive(repo)?;
        let mut rows: Vec<Value> = vec![];
        for r in &repos {
            let v = self.get_long(&format!("/api/repos/{}/archive/replaced", enc(r)))?;
            rows.extend(branches_of(&v));
        }
        if self.json {
            println!("{}", serde_json::to_string_pretty(&rows)?);
        } else if rows.is_empty() {
            println!("no branches whose issue landed under another branch name");
        } else {
            let mut last = "";
            for x in &rows {
                let r = x["repo"].as_str().unwrap_or("?");
                if r != last {
                    println!("{r}:");
                    last = r;
                }
                let sha = x["sha"].as_str().unwrap_or("");
                let others: Vec<String> = x["landed_elsewhere"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|m| format!("{} ({})", m["branch"].as_str().unwrap_or("?"), &m["sha"].as_str().unwrap_or("")[..12.min(m["sha"].as_str().unwrap_or("").len())]))
                    .collect();
                println!(
                    "  {} {} ({})  last pushed {}  issue {} landed in {}",
                    x["branch"].as_str().unwrap_or("?"),
                    &sha[..12.min(sha.len())],
                    x["issue"].as_str().unwrap_or("?"),
                    ago(x["last_pushed"].as_str().unwrap_or("?"), x["pushed_time_known"].as_bool().unwrap_or(false)),
                    x["issue"].as_str().unwrap_or("?"),
                    others.join(", ")
                );
            }
        }
        Ok(())
    }
}
