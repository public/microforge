//! mf serve's restarts that were no deploy (mf-zow, from 2026-12-09: ten SIGBUS crashes were taken
//! for deploys for three days, and nobody looked).
//!
//! Two facts, both kept in mf.db, tell a crash from a deploy at start. mf records when its run
//! began (`serve-start`), so the next start knows one ended, how long it had lived and (in a wicket
//! box, from `WICKET_RUN`) which run it was. And a restart for a deploy is announced *before* it
//! happens: the deploy asks the running mf (`POST /api/serve/retiring`, deploy/deploy.sh and
//! deploy/wicket/deploy.sh do it just before they stop it), and mf keeps that too. A start with a
//! retirement announced after the previous start, and within `RETIRE_MAX` of now, is a deploy's and
//! is only logged; any other start after one tells mf's owner (`[wake] owners`, crate::wake), once,
//! naming the run that ended and how long it had served, so a crash loop reads like one.
//!
//! A retire that no restart follows is spent by the next start either way: a start that wasn't the
//! restart it named means that restart never happened. A deploy that runs an mf too old for the
//! route (or whose request failed) gets one false "restart without a deploy" for its first start.

use crate::config::{Principal, Root};
use crate::base::Error;
use serde_json::{Value, json};

/// When this run of mf serve began, and which wicket run it is: `{"at": <unix>, "run": "run_…"}`.
const START: &str = "serve-start";
/// A restart a deploy asked for, before it stopped this run: `{"at": <unix>, "by": <actor>,
/// "commit": <sha>}`.
const RETIRING: &str = "serve-retiring";
/// How long after a retirement a start still counts as the deploy's: a deploy restarts within
/// seconds, and its own health check gives up within minutes.
const RETIRE_MAX: i64 = 30 * 60;

/// mf serve's start: say whether the run before it ended for a deploy or not (telling the owner
/// when it didn't), then record this one. Called once, by the process that holds the data root.
pub fn on_start(root: &Root) {
    let now = chrono::Utc::now().timestamp();
    let Ok(c) = crate::store::open(&root.dir) else {
        eprintln!("mf serve: no mf.db to record this start in: a restart can't be told from a deploy");
        return;
    };
    let prev: Option<Value> = crate::store::meta_get(&c, START).ok().flatten().and_then(|s| serde_json::from_str(&s).ok());
    let retiring: Option<Value> = crate::store::meta_get(&c, RETIRING).ok().flatten().and_then(|s| serde_json::from_str(&s).ok());
    let retiring_at = retiring.as_ref().and_then(|r| r["at"].as_i64());
    if let Some(prev) = &prev {
        let started = prev["at"].as_i64().unwrap_or(0);
        let run = prev["run"].as_str().unwrap_or("unknown run");
        if was_deploy(started, retiring_at, now) {
            eprintln!(
                "mf serve: starting after the deploy {} announced at {}",
                retiring.as_ref().and_then(|r| r["by"].as_str()).unwrap_or("somebody"),
                chrono::DateTime::from_timestamp(retiring_at.unwrap_or(now), 0).map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string()).unwrap_or_default()
            );
        } else {
            let ran = (now - started).max(0);
            eprintln!("mf serve: this start follows {run}, which served {} and ended without a deploy", span(ran));
            let body = json!({
                "kind": "serve_restarted", "run": run, "started": iso(started), "at": iso(now),
                "ran_s": ran, "ran": span(ran),
                "said": format!("mf serve started at {} after {run}, which served {} and ended without a deploy: a crash, a kill or a stop, not a deploy. Wicket's run.exit_cause for {run} and mf's stderr say which.", iso(now), span(ran)),
            });
            crate::wake::tell_owner(root, "serve_restarted", body);
        }
    }
    let run = std::env::var("WICKET_RUN").ok();
    let _ = crate::store::meta_set(&c, START, Some(&json!({ "at": now, "run": run.clone().unwrap_or_else(|| format!("mf serve (pid {})", std::process::id())) }).to_string()));
    // A retirement this start didn't follow is spent: it named a restart that didn't happen (or
    // one long past), and must not excuse the next one.
    if retiring.is_some() {
        let _ = crate::store::meta_set(&c, RETIRING, None);
    }
}

/// Whether the start at `now` is the one a deploy announced: the retirement came after the
/// previous start (a newer run's), and no longer ago than `RETIRE_MAX`.
fn was_deploy(prev_started: i64, retired: Option<i64>, now: i64) -> bool {
    retired.is_some_and(|r| r >= prev_started && now - r <= RETIRE_MAX)
}

/// `POST /api/serve/retiring` `{"commit": "<sha>", "by": "deploy"}`: this run is about to be
/// restarted for a deploy, so the next one isn't reported as a crash (mf-zow). Any token that
/// writes may say it (a deploy's is no owner's); it records who and what for, and is no grant.
pub fn retiring(root: &Root, p: &Principal, body: &Value) -> Result<Value, Error> {
    if p.read_only {
        return Err(Error::Forbidden("a read-only token doesn't announce restarts".into()));
    }
    let commit = body.get("commit").and_then(Value::as_str).unwrap_or("").to_string();
    if !commit.is_empty() && !(commit.len() == 40 && commit.chars().all(|c| c.is_ascii_hexdigit())) {
        return Err(Error::BadRequest("commit: a full git sha, or left out".into()));
    }
    let by = p.actor();
    let now = chrono::Utc::now().timestamp();
    let c = crate::store::open(&root.dir)?;
    crate::store::meta_set(&c, RETIRING, Some(&json!({ "at": now, "by": by, "commit": commit }).to_string()))?;
    eprintln!("mf serve: {by} says a deploy restarts this run ({})", if commit.is_empty() { "an unnamed commit".to_string() } else { commit[..12].to_string() });
    Ok(json!({ "retiring": true, "at": iso(now), "by": by }))
}

fn iso(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0).map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string()).unwrap_or_default()
}

/// A length of time as `3d 4h`, `2h 5m`, `7m`, `12s`.
fn span(secs: i64) -> String {
    let (d, h, m) = (secs / 86400, (secs % 86400) / 3600, (secs % 3600) / 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{}s", secs.max(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_is_a_deploys_only_when_a_retirement_after_the_last_start_says_so() {
        let now = 1_800_000_000;
        assert!(!was_deploy(now - 3600, None, now), "no deploy said anything");
        assert!(was_deploy(now - 3600, Some(now - 30), now), "the deploy said so 30 s ago, this run began an hour ago");
        assert!(!was_deploy(now - 60, Some(now - 120), now), "the retirement predates this very run: spent already");
        assert!(!was_deploy(now - 7200, Some(now - 3600), now), "an hour after the retirement: it wasn't this start's");
        assert!(!was_deploy(now - 7200, Some(now - RETIRE_MAX - 1), now), "older than RETIRE_MAX");
    }

    #[test]
    fn spans_read_as_a_person_writes_them() {
        assert_eq!(span(3 * 86400 + 4 * 3600 + 120), "3d 4h");
        assert_eq!(span(2 * 3600 + 5 * 60), "2h 5m");
        assert_eq!(span(7 * 60), "7m");
        assert_eq!(span(12), "12s");
    }

    /// A forge's root with an owner mf can tell: `[wake] owners`, linked to a wicket principal.
    fn owned_root(d: &std::path::Path) -> (Root, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        let root = Root::new(d.join("root"));
        root.ensure().unwrap();
        let (url, got) = crate::testfx::fake_gateway();
        std::fs::write(&root.config, format!("[wake]\ngateway = \"{url}\"\nowners = [\"alex\"]\n")).unwrap();
        let c = crate::store::open(&root.dir).unwrap();
        crate::store::identity_set(&c, "alex", crate::wake::WICKET, "spiffe://t/z/mf/a/alex").unwrap();
        (root, got)
    }

    #[test]
    fn a_restart_with_no_deploy_behind_it_tells_the_owner_once_and_names_the_run_that_ended() {
        let d = tempfile::tempdir().unwrap();
        let (root, got) = owned_root(d.path());
        // The first start of a root: nothing ended before it.
        on_start(&root);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(got.lock().unwrap().is_empty(), "a first start tells nobody");
        // Three days later, no deploy announced in between: a crash.
        let c = crate::store::open(&root.dir).unwrap();
        let began = chrono::Utc::now().timestamp() - 3 * 86400 - 4 * 3600;
        crate::store::meta_set(&c, START, Some(&json!({ "at": began, "run": "run_01crashed" }).to_string())).unwrap();
        drop(c);
        on_start(&root);
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "the restart is told: {sent:?}");
        assert_eq!(sent[0]["to"], "spiffe://t/z/mf/a/alex");
        let body = &sent[0]["body"];
        assert_eq!((body["kind"].as_str(), body["run"].as_str(), body["ran"].as_str()), (Some("serve_restarted"), Some("run_01crashed"), Some("3d 4h")), "{body}");
        // Once: the next start is a restart of a run that began just now, and tells again only
        // because that is a restart too (not twice for one).
        assert_eq!(got.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_deploys_announced_restart_is_not_told_and_spends_the_announcement() {
        let d = tempfile::tempdir().unwrap();
        let (root, got) = owned_root(d.path());
        let owner = Principal { user: "alex".into(), role: crate::config::Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        on_start(&root);
        let c = crate::store::open(&root.dir).unwrap();
        crate::store::meta_set(&c, START, Some(&json!({ "at": chrono::Utc::now().timestamp() - 3600, "run": "run_01deployed" }).to_string())).unwrap();
        drop(c);
        // The deploy announces itself, then stops mf; the new run starts.
        let said = retiring(&root, &owner, &json!({ "commit": "a".repeat(40), "by": "deploy" })).unwrap();
        assert_eq!(said["retiring"], true);
        on_start(&root);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(got.lock().unwrap().is_empty(), "a deploy's restart is no crash: {:?}", got.lock().unwrap());
        // And it's spent: a crash after it is told.
        let c = crate::store::open(&root.dir).unwrap();
        assert!(crate::store::meta_get(&c, RETIRING).unwrap().is_none());
        crate::store::meta_set(&c, START, Some(&json!({ "at": chrono::Utc::now().timestamp() - 60, "run": "run_01crashed" }).to_string())).unwrap();
        drop(c);
        on_start(&root);
        assert_eq!(crate::testfx::messages(&got, 1).len(), 1, "the crash after the deploy is told");
    }

    #[test]
    fn a_retirement_no_restart_followed_does_not_excuse_a_later_crash() {
        let d = tempfile::tempdir().unwrap();
        let (root, got) = owned_root(d.path());
        on_start(&root);
        let c = crate::store::open(&root.dir).unwrap();
        crate::store::meta_set(&c, START, Some(&json!({ "at": chrono::Utc::now().timestamp() - 7200, "run": "run_01crashed" }).to_string())).unwrap();
        // A deploy said it would restart mf, then died itself an hour and a half before this start.
        let stale = json!({ "at": chrono::Utc::now().timestamp() - 5400, "by": "alex", "commit": "" }).to_string();
        crate::store::meta_set(&c, RETIRING, Some(&stale)).unwrap();
        drop(c);
        on_start(&root);
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "an old announcement is no deploy: {sent:?}");
        assert_eq!(sent[0]["body"]["kind"], "serve_restarted");
    }

    #[test]
    fn a_read_only_token_announces_no_restart() {
        let d = tempfile::tempdir().unwrap();
        let (root, _got) = owned_root(d.path());
        let reader = Principal { user: "alex".into(), role: crate::config::Role::Reader, agent: None, repos: None, read_repos: None, expires: None, read_only: true, push: None, no_merge: false };
        assert!(retiring(&root, &reader, &json!({})).is_err());
        let owner = Principal { user: "alex".into(), role: crate::config::Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        assert!(retiring(&root, &owner, &json!({ "commit": "nope" })).is_err(), "a commit is a full sha");
    }
}
