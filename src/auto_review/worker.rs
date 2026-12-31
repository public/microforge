//! The one loop that starts reviewers, records their verdicts and stops them. Everything it
//! knows is in mf.db and git, so a restarted mf goes on from there; what it cannot tell for
//! certain costs an attempt, never gives a verdict.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::{apply, eligibility, feed, lookup, manifest::Manifest, scan, storage, task};
use crate::forge::Forge;

/// One gateway tool call: its answer's text.
pub(super) type Call = Box<dyn Fn(&str, Value) -> Result<String> + Send + Sync>;

const TICK: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// Between one refusal for room and the next try.
const ROOM_PAUSE: Duration = Duration::from_secs(60);
/// How long a child may show as done before its report is asked for again.
const REPORT_GRACE: i64 = if cfg!(test) { 0 } else { 120 };
const ATTEMPTS: i64 = 2;

pub(super) struct Worker {
    forge: Arc<Forge>,
    call: Call,
    port: u16,
    offered: Mutex<bool>,
    /// Repos waiting for room, until when.
    paused: Mutex<HashMap<String, Instant>>,
    /// When each attempt's child was first seen done with no report saved.
    silent: Mutex<HashMap<String, i64>>,
    recovered: Mutex<bool>,
}

/// The reviewer part of a running mf, kept for the server's lifetime.
pub(crate) struct Running {
    _pump: crate::ci_spawn::GatewayPump,
    _consumer: crate::ci_spawn::GatewayConsumer,
    stop: Arc<(Mutex<bool>, Condvar)>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let (stopped, wake) = &*self.stop;
        *stopped.lock().unwrap() = true;
        wake.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Switches the reviewer on for this mf's lifetime, if it runs jobs in boxes and some repo's
/// main asks for reviewers. Otherwise nothing is installed: a later count takes effect at the
/// next start. Call before anything reads the gateway.
pub(crate) fn start(forge: Arc<Forge>) -> Result<Option<Running>> {
    let crate::ci_settings::Sandbox::Spawn(spawn) = crate::ci_settings::Settings::load(&forge.root)?.sandbox else { return Ok(None) };
    if !wanted(&forge)? { return Ok(None); }
    let gateway = spawn.gateway.clone();
    let feed = crate::ci_spawn::Feed::shared(spawn.feed_port)?;
    let consumer = crate::ci_spawn::gateway_consumer(&gateway, super::gateway_sink(&forge.root.dir)?, Arc::new(said))?;
    feed.enable_reviewer(&forge.root);
    let pump = crate::ci_spawn::start_gateway_pump(&gateway)?;
    let port = feed.port;
    let reader = gateway.clone();
    let call: Call = Box::new(move |tool, args| crate::ci_spawn::call(&gateway, tool, args, Duration::from_secs(15))
        .map_err(|e| if tool == "spawn" { e } else { anyhow::anyhow!("gateway {tool} failed") }));
    let worker = Worker::new(forge, call, port);
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let signal = stop.clone();
    let thread = std::thread::Builder::new().name("reviewers".into()).spawn(move || {
        crate::serve_lock::as_leader(|| { crate::ci_spawn::drain_ended_messages(&reader, "automatic reviewers"); });
        let (stopped, wake) = &*signal;
        while !*stopped.lock().unwrap() {
            crate::serve_lock::as_leader(|| worker.tick(chrono::Utc::now().timestamp()));
            drop(wake.wait_timeout_while(stopped.lock().unwrap(), TICK, |stop| !*stop));
        }
    })?;
    eprintln!("mf serve: starting reviewers for review requests");
    Ok(Some(Running { _pump: pump, _consumer: consumer, stop, worker: Some(thread) }))
}

/// The messages that are nobody's CI: a reviewer's report is not for the log.
fn said(message: &str) {
    let v: Value = serde_json::from_str(message).unwrap_or(Value::Null);
    if v["kind"] == "run_finished" { return; }
    if v["kind"] == "report" { return; }
    eprintln!("mf ci: a gateway message that is not a box's end was read");
}

fn count_of(forge: &Forge, repo: &str) -> Result<usize> {
    let path = forge.repo(repo).map_err(|_| anyhow::anyhow!("reviewer repo unavailable"))?;
    Ok(crate::repoconf::RepoConfig::load(&path)?.auto_reviewer_count.unwrap_or(0) as usize)
}

fn repos(forge: &Forge) -> Result<Vec<String>> {
    forge.live_repos().map_err(|_| anyhow::anyhow!("listing repos for reviewers"))
}

/// Whether any repo's main asks for reviewers. One whose config cannot be read does not.
fn wanted(forge: &Forge) -> Result<bool> {
    Ok(repos(forge)?.iter().any(|r| count_of(forge, r).unwrap_or(0) > 0))
}

struct Attempt {
    name: String,
    repo: String,
    head: String,
    review_id: Option<u64>,
    principal: Option<String>,
    run: Option<String>,
    delegation: Option<String>,
    state: String,
    continued: bool,
    deadline: i64,
}

fn attempts(c: &Connection, filter: &str) -> Result<Vec<Attempt>> {
    let mut q = c.prepare(&format!(
        "SELECT spawn_name, repo, head, principal, run, delegation, state, continued, COALESCE(deadline, 0),
             (SELECT request_id FROM auto_review_heads h WHERE h.repo = a.repo AND h.git_ref = a.git_ref AND h.head = a.head)
         FROM auto_review_attempts a WHERE {filter} ORDER BY id"
    ))?;
    let rows = q.query_map([], |r| Ok(Attempt {
        name: r.get(0)?, repo: r.get(1)?, head: r.get(2)?, principal: r.get(3)?,
        run: r.get(4)?, delegation: r.get(5)?, state: r.get(6)?, continued: r.get(7)?, deadline: r.get(8)?,
        review_id: r.get::<_, Option<String>>(9)?.and_then(|id| id.split_once(':')?.0.parse().ok()),
    }))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The delegation list's entry for `name`: its state. None: not listed.
fn listed(raw: &str, name: &str) -> Option<String> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let found = v["delegations"].as_array()?.iter().find(|d| d["name"] == name)?;
    Some(found["state"].as_str().unwrap_or("").to_owned())
}

impl Worker {
    pub(super) fn new(forge: Arc<Forge>, call: Call, port: u16) -> Self {
        Worker { forge, call, port, offered: Mutex::new(false), paused: Mutex::default(), silent: Mutex::default(), recovered: Mutex::new(false) }
    }

    pub(super) fn tick(&self, now: i64) {
        // Errors here carry repo and gateway text, never a task or a report.
        if let Err(e) = self.pass(now) {
            eprintln!("mf reviewer: {e:#}");
        }
    }

    fn pass(&self, now: i64) -> Result<()> {
        let c = crate::store::open(&self.forge.root.dir)?;
        storage::init(&c)?;
        for repo in storage::settle(&c, None)? {
            self.wait_for_room(&c, &repo)?;
        }
        let repos = repos(&self.forge)?;
        for repo in &repos {
            if let Err(e) = scan::reconcile(&self.forge, &c, repo).and_then(|_| scan::requests(&self.forge, &c, repo)) {
                eprintln!("mf reviewer: {repo}: {e:#}");
            }
        }
        self.recover(&c)?;
        for repo in storage::settle(&c, Some(now))? {
            self.wait_for_room(&c, &repo)?;
        }
        self.apply(&c)?;
        self.follow(&c, now)?;
        for repo in &repos {
            if let Err(e) = self.fill(&c, repo, now) {
                eprintln!("mf reviewer: {repo}: {e:#}");
            }
        }
        // Old messages nothing will read again.
        c.execute("DELETE FROM auto_review_inbox WHERE handled = 1 AND received < ?1", [now - 7 * 86400])?;
        Ok(())
    }

    fn wait_for_room(&self, c: &Connection, repo: &str) -> Result<()> {
        self.paused.lock().unwrap().insert(repo.to_owned(), Instant::now() + ROOM_PAUSE);
        c.execute("UPDATE auto_review_heads SET reason = 'waiting for room in wicket' WHERE repo = ?1 AND state = 'waiting'", [repo])?;
        Ok(())
    }

    /// Record frozen verdicts, and finish the recording of earlier ones.
    #[allow(clippy::type_complexity)] // one row of the query below
    fn apply(&self, c: &Connection) -> Result<()> {
        let rows: Vec<(String, String, String, String, String, String, String, String, Option<String>)> = {
            let mut q = c.prepare(
                "SELECT a.spawn_name, a.repo, a.git_ref, a.head, d.verdict, d.report, d.state, h.state, p.review_json
                 FROM auto_review_decisions d JOIN auto_review_attempts a ON a.id = d.attempt_id
                 JOIN auto_review_heads h ON h.repo = a.repo AND h.git_ref = a.git_ref AND h.head = a.head
                 LEFT JOIN auto_review_publications p ON p.attempt_id = a.id
                 WHERE d.state IN ('frozen', 'recorded', 'effects_pending')")?;
            let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for (name, repo, git_ref, head, verdict, report, state, head_state, saved) in rows {
            if state == "frozen" && !matches!(head_state.as_str(), "waiting" | "publishing") {
                self.dropped(c, &name, &repo, &git_ref, &head, &report)?;
                continue;
            }
            if let Err(e) = self.apply_one(c, &name, &repo, &git_ref, &head, &verdict, &report, saved) {
                eprintln!("mf reviewer: {repo} {git_ref}: recording the verdict: {e:#} (tried again)");
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_one(&self, c: &Connection, name: &str, repo: &str, git_ref: &str, head: &str, verdict: &str, report: &str, saved: Option<String>) -> Result<()> {
        let review = match saved {
            Some(raw) => serde_json::from_str(&raw)?,
            None => {
                let Some(actor) = self.reviewer_name(repo)? else {
                    return self.note_repo(c, repo, Some("a verdict waits: main's .mf/config.toml names no reviewers"));
                };
                crate::base::Review {
                    verdict: verdict.into(), actor, role: crate::config::Role::Agent, on_behalf_of: None, sha: head.into(),
                    at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    comments: Some(report.into()), replaces: None, carried_from: None,
                }
            }
        };
        let principal = crate::config::Principal {
            user: review.actor.clone(), role: crate::config::Role::Agent, agent: None, repos: Some(vec![repo.to_owned()]),
            read_repos: None, expires: None, read_only: false, push: None, no_merge: false,
        };
        let noted = apply::note(&self.forge, c, name, &review)?;
        let documented = apply::document(&self.forge, c, name)?;
        let effected = apply::effects(&self.forge, c, name, &principal)?;
        if noted == Some(storage::PublicationOutcome::Superseded)
            || documented == Some(storage::DocumentOutcome::Superseded)
            || effected == Some(apply::EffectOutcome::Superseded)
        {
            self.dropped(c, name, repo, git_ref, head, report)?;
        }
        Ok(())
    }

    fn reviewer_name(&self, repo: &str) -> Result<Option<String>> {
        let path = self.forge.repo(repo).map_err(|_| anyhow::anyhow!("reviewer repo unavailable"))?;
        Ok(crate::repoconf::RepoConfig::load(&path)?.reviewers.into_iter().next())
    }

    /// A verdict that may no longer be recorded. Where the head still stands (somebody else
    /// answered it first), its author is told what the reviewer said.
    fn dropped(&self, c: &Connection, name: &str, repo: &str, git_ref: &str, head: &str, report: &str) -> Result<()> {
        c.execute("UPDATE auto_review_decisions SET state = 'superseded' WHERE attempt_id =
            (SELECT id FROM auto_review_attempts WHERE spawn_name = ?1)", [name])?;
        let path = self.forge.repo(repo).map_err(|_| anyhow::anyhow!("reviewer repo unavailable"))?;
        if crate::git::resolve(&path, git_ref)?.as_deref() == Some(head) {
            let comments: String = report.chars().take(4000).collect();
            crate::wake::automatic_review_notice(&self.forge.root, repo, git_ref, head,
                "the automatic reviewer's verdict was not recorded: the head already has one, or its review is closed", Some(&comments));
        }
        Ok(())
    }

    /// Restart: adopt only an exact live child AND delegation for the durable reservation.
    /// Unbound reservations cannot acquire an identity from the new parent after restart.
    fn recover(&self, c: &Connection) -> Result<()> {
        if *self.recovered.lock().unwrap() { return Ok(()); }
        let attempts = attempts(c, "state IN ('active', 'spawning')")?;
        if !attempts.is_empty() {
            let children: Value = serde_json::from_str(&(self.call)("children", json!({}))?)
                .map_err(|_| anyhow::anyhow!("unreadable reviewer child list"))?;
            let children = children["children"].as_array().context("unreadable reviewer child list")?;
            let ledger = (self.call)("delegations", json!({}))?;
            if serde_json::from_str::<Value>(&ledger).ok().and_then(|v| v["delegations"].as_array().map(|_| ())).is_none() {
                anyhow::bail!("unreadable reviewer delegation list");
            }
            for a in attempts {
                let exact = lookup::delegation(&ledger, &a.name).ok().flatten().is_some_and(|id|
                    a.principal.as_deref() == Some(id.principal.as_str()) && a.run.as_deref() == Some(id.run.as_str())
                        && a.delegation.as_deref() == Some(id.delegation.as_str())
                        && children.iter().filter(|child| child["name"] == a.name).count() == 1
                        && children.iter().any(|child| child["name"] == a.name && child["kind"] == "agent" && child["run"] == id.run
                            && child["meta"]["repo"] == a.repo && child["meta"]["head"] == a.head && child["meta"]["attempt"] == a.name
                            && a.review_id.is_some() && child["meta"]["review_id"].as_u64() == a.review_id));
                if !exact {
                    c.execute("UPDATE auto_review_attempts SET state = 'no_verdict', reason = 'child identity unclear after restart'
                        WHERE spawn_name = ?1 AND state IN ('active', 'spawning')", [&a.name])?;
                    eprintln!("mf reviewer: could not match {} after restart", a.name);
                } else {
                    self.offer()?;
                }
            }
        }
        *self.recovered.lock().unwrap() = true;
        Ok(())
    }

    fn offer(&self) -> Result<()> {
        let mut offered = self.offered.lock().unwrap();
        if !*offered {
            (self.call)("expose", json!({ "port": self.port, "to": "children" })).context("offering the feed's port to reviewers")?;
            *offered = true;
        }
        Ok(())
    }

    /// The children: find the unnamed ones, ask a silent one once, stop the finished ones.
    fn follow(&self, c: &Connection, now: i64) -> Result<()> {
        let live = attempts(c, "state IN ('spawning', 'active', 'stopping')
            OR (state IN ('decided', 'no_verdict', 'cancelled') AND spawn_name NOT IN (SELECT spawn_name FROM auto_review_stopped))")?;
        if live.is_empty() { return Ok(()); }
        let ledger = (self.call)("delegations", json!({})).context("asking wicket for its delegations")?;
        for a in live {
            let child = listed(&ledger, &a.name);
            if a.run.is_none() && matches!(a.state.as_str(), "spawning" | "stopping")
                && let Some(id) = lookup::delegation(&ledger, &a.name)?
            {
                storage::bind(c, &a.name, &id.principal, &id.run, &id.delegation)?;
                continue; // the next pass goes on with it
            }
            match a.state.as_str() {
                "active" => {
                    let same = lookup::delegation(&ledger, &a.name)?.is_some_and(|id|
                        a.principal.as_deref() == Some(id.principal.as_str()) && a.run.as_deref() == Some(id.run.as_str())
                            && a.delegation.as_deref() == Some(id.delegation.as_str()));
                    if same { self.ask_if_silent(c, &a, child.as_deref(), now)?; }
                }
                "spawning" => {}
                _ => self.stop(c, &a, child.as_deref(), now)?,
            }
        }
        Ok(())
    }

    /// A child done with its turn whose report never came: asked once for it, else no verdict.
    fn ask_if_silent(&self, c: &Connection, a: &Attempt, state: Option<&str>, now: i64) -> Result<()> {
        if !matches!(state, Some("reported" | "ended")) {
            self.silent.lock().unwrap().remove(&a.name);
            return Ok(());
        }
        if now - *self.silent.lock().unwrap().entry(a.name.clone()).or_insert(now) < REPORT_GRACE { return Ok(()); }
        if state == Some("reported") && !a.continued {
            // Marked first: a crash here costs the question, never sends it twice.
            c.execute("UPDATE auto_review_attempts SET continued = 1 WHERE spawn_name = ?1", [&a.name])?;
            self.silent.lock().unwrap().remove(&a.name);
            let brief = format!("mf did not get your report. Give it again, ending with the VERDICT line for {}.", a.head);
            (self.call)("continue_child", json!({ "child": a.delegation, "brief": brief }))?;
        } else {
            c.execute("UPDATE auto_review_attempts SET state = 'no_verdict', reason = 'no report came from it'
                WHERE spawn_name = ?1 AND state = 'active'", [&a.name])?;
        }
        Ok(())
    }

    fn stop(&self, c: &Connection, a: &Attempt, state: Option<&str>, now: i64) -> Result<()> {
        if state != Some("ended") {
            let child = a.run.as_deref().unwrap_or(&a.name);
            if let Err(e) = (self.call)("stop_child", json!({ "child": child, "grace_seconds": 0 })) {
                // Not listed and refused: there is no such child (or never was).
                let gone = now > a.deadline.saturating_add(60);
                if !gone {
                    // An unnamed child may still turn up; its deadline ends the looking.
                    if a.run.is_some() { eprintln!("mf reviewer: stopping {}: {e:#} (tried again)", a.name); }
                    return Ok(());
                }
            }
        }
        if a.state == "stopping" {
            match a.run.as_deref() {
                Some(run) => storage::confirm_stopped(c, &a.name, run)?,
                // Never found: it keeps its place until its deadline.
                None => return Ok(()),
            };
        }
        c.execute("INSERT OR IGNORE INTO auto_review_stopped (spawn_name) VALUES (?1)", [&a.name])?;
        Ok(())
    }

    fn note_repo(&self, c: &Connection, repo: &str, reason: Option<&str>) -> Result<()> {
        let old: Option<String> = c.query_row("SELECT reason FROM auto_review_repo_notes WHERE repo = ?1", [repo], |r| r.get(0)).optional()?;
        if old.as_deref() == reason { return Ok(()); }
        match reason {
            Some(r) => {
                eprintln!("mf reviewer: {repo}: {r}");
                c.execute("INSERT INTO auto_review_repo_notes (repo, reason) VALUES (?1, ?2)
                    ON CONFLICT (repo) DO UPDATE SET reason = ?2", params![repo, r])?
            }
            None => c.execute("DELETE FROM auto_review_repo_notes WHERE repo = ?1", [repo])?,
        };
        Ok(())
    }

    /// Start a reviewer for each waiting head there is a place for, oldest first; give up on a
    /// head whose attempts are spent.
    fn fill(&self, c: &Connection, repo: &str, now: i64) -> Result<()> {
        let waiting: Vec<(String, String, i64)> = {
            let mut q = c.prepare(&format!("SELECT git_ref, head,
                    (SELECT COUNT(*) FROM auto_review_attempts a WHERE a.repo = h.repo AND a.git_ref = h.git_ref AND a.head = h.head)
                FROM auto_review_heads h WHERE repo = ?1 AND state = 'waiting' AND NOT EXISTS
                    (SELECT 1 FROM auto_review_attempts a WHERE a.repo = h.repo AND a.git_ref = h.git_ref AND a.head = h.head
                     AND {})
                ORDER BY since, git_ref", storage::HOLDS_HEAD))?;
            let rows = q.query_map([repo], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for (git_ref, head, spent) in waiting {
            if spent >= ATTEMPTS {
                self.give_up(c, repo, &git_ref, &head)?;
            } else if !self.paused.lock().unwrap().get(repo).is_some_and(|until| Instant::now() < *until) {
                // One head that can't be started for does not keep the others waiting.
                if let Err(e) = self.spawn(c, repo, &git_ref, &head, now) {
                    eprintln!("mf reviewer: {repo} {git_ref}: {e:#}");
                }
            }
        }
        Ok(())
    }

    fn give_up(&self, c: &Connection, repo: &str, git_ref: &str, head: &str) -> Result<()> {
        if c.execute("UPDATE auto_review_heads SET state = 'failed', reason = 'two reviewers were started for it and neither verdict was recorded'
            WHERE repo = ?1 AND git_ref = ?2 AND head = ?3 AND state = 'waiting'", params![repo, git_ref, head])? != 1
        {
            return Ok(());
        }
        let note = "two automatic reviewers were started for this head and neither verdict was recorded; ask for a review another way";
        crate::wake::automatic_review_notice(&self.forge.root, repo, git_ref, head, note, None);
        Ok(())
    }

    fn spawn(&self, c: &Connection, repo: &str, git_ref: &str, head: &str, now: i64) -> Result<()> {
        let path = self.forge.repo(repo).map_err(|_| anyhow::anyhow!("reviewer repo unavailable"))?;
        let Some(main) = crate::git::resolve(&path, crate::base::MAIN)? else { return Ok(()) };
        let config = crate::repoconf::RepoConfig::load_at(&path, &main)?;
        let count = config.auto_reviewer_count.unwrap_or(0) as usize;
        if count == 0 { return Ok(()); }
        if config.reviewers.is_empty() {
            return self.note_repo(c, repo, Some("none started: main's .mf/config.toml names no reviewers"));
        }
        let manifest = match Manifest::load_at(&path, &main) {
            Ok(Some(m)) => m,
            Ok(None) => return self.note_repo(c, repo, Some("none started: main has no .mf/reviewer.yaml")),
            Err(_) => return self.note_repo(c, repo, Some("none started: cannot read a valid .mf/reviewer.yaml from main")),
        };
        self.note_repo(c, repo, None)?;
        // Again, as main and CI are now.
        let ci = self.forge.ci_note(&path, head).map_err(|_| anyhow::anyhow!("reviewer CI note unavailable"))?;
        let Some(ci) = ci.filter(|n| n.sha == head && n.status == "pass") else { return Ok(()) };
        let excluded = if eligibility::kept_home(&path, git_ref, &main, head).is_some() {
            Some("branch kept home")
        } else if eligibility::page_change(&path, &main, head, &config.auto_reviewer_page_globs)?.is_some() {
            Some("branch changes a visible page")
        } else { None };
        if let Some(reason) = excluded {
            c.execute("UPDATE auto_review_heads SET state = 'skipped', reason = ?4
                WHERE repo = ?1 AND git_ref = ?2 AND head = ?3 AND state = 'waiting'", params![repo, git_ref, head, reason])?;
            return Ok(());
        }
        self.offer()?;
        let claimed: i64 = c.query_row("SELECT COUNT(*) FROM auto_review_attempts WHERE repo = ?1 AND state IN ('active','spawning','stopping')",
            [repo], |r| r.get(0))?;
        if claimed >= count as i64 {
            // A place is what it waits for now, whatever wicket said before.
            c.execute("UPDATE auto_review_heads SET reason = NULL WHERE repo = ?1 AND git_ref = ?2 AND head = ?3 AND state = 'waiting'",
                params![repo, git_ref, head])?;
            return Ok(());
        }
        let bead = crate::issues::reviewer_context(&self.forge.root, repo, git_ref);
        let name = format!("mf-rev-{}", hex::encode(rand::random::<[u8; 8]>()));
        let (review_id, doc) = {
            let _guard = self.forge.write.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if crate::git::resolve(&path, crate::base::MAIN)?.as_deref() != Some(main.as_str())
                || crate::git::resolve(&path, git_ref)?.as_deref() != Some(head)
                || !self.forge.ci_note(&path, head).map_err(|_| anyhow::anyhow!("reviewer CI note unavailable"))?
                    .is_some_and(|n| n.sha == head && n.status == "pass" && n.run == ci.run)
            { return Ok(()); }
            let Some((number, _, doc)) = crate::review::of_branch(&path, git_ref)? else { return Ok(()) };
            let request_id: String = c.query_row("SELECT request_id FROM auto_review_heads WHERE repo = ?1 AND git_ref = ?2 AND head = ?3",
                params![repo, git_ref, head], |r| r.get(0))?;
            let draft = doc.verdicts.iter().rev().find(|r| r.sha == head && matches!(r.verdict.as_str(), "draft" | "undraft" | "request"))
                .is_some_and(|r| r.verdict == "draft");
            if draft || doc.closed.is_some() || doc.verdicts.iter().any(|r| r.sha == head && matches!(r.verdict.as_str(), "approve" | "changes"))
                || !doc.verdicts.iter().rev().find(|r| r.sha == head && r.verdict == "request")
                    .is_some_and(|r| r.actor != "microforge" && format!("{number}:{}", r.at) == request_id)
            { return Ok(()); }
            let timeout = manifest.timeout.as_secs() as i64 + i64::from(manifest.timeout.subsec_nanos() != 0);
            if !storage::reserve_with_limit(c, repo, git_ref, head, &name, now.max(chrono::Utc::now().timestamp()).saturating_add(timeout), count)? {
                return Ok(());
            }
            c.execute("UPDATE auto_review_heads SET reason = NULL WHERE repo = ?1 AND git_ref = ?2 AND head = ?3 AND state = 'waiting'",
                params![repo, git_ref, head])?;
            (number, doc)
        };
        let secret = feed::issue(c, &name)?;
        let last_verdict = doc.verdicts.iter().rfind(|r| r.sha != head && matches!(r.verdict.as_str(), "approve" | "changes"))
            .and_then(|r| r.comments.as_deref());
        let developer_note = doc.verdicts.iter().rfind(|r| r.sha == head && r.verdict == "request").and_then(|r| r.comments.as_deref());
        let facts = task::Facts {
            repo, branch: git_ref.trim_start_matches("refs/heads/"), head, main: &main, ci_run: ci.run,
            last_verdict, developer_note, bead: bead.as_deref(),
        };
        let mut args = json!({
            "name": name, "kind": "agent", "task": task::build(&facts, self.port, &secret)?,
            "zone": manifest.zone, "agent": manifest.agent,
            "survive_parent": { "grace": "1h" }, "meta": { "repo": repo, "head": head, "attempt": name, "review_id": review_id },
        });
        if let Some(image) = manifest.image { args["image"] = json!(image); }
        if let Err(e) = (self.call)("spawn", args) {
            // The error may quote the task back, so it is not printed.
            if crate::ci_spawn::no_room(&format!("{e:#}")) {
                storage::no_room_refused(c, &name)?;
                self.wait_for_room(c, repo)?;
            } else {
                eprintln!("mf reviewer: {repo} {git_ref}: the spawn's answer was not clear; looking for {name}");
            }
        }
        // Its identity comes from wicket's ledger, on this pass or a later one.
        if let Ok(ledger) = (self.call)("delegations", json!({}))
            && let Some(id) = lookup::delegation(&ledger, &name)?
        {
            storage::bind(c, &name, &id.principal, &id.run, &id.delegation)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_refusal_preserves_since_and_two_inconclusive_turns_never_approve() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "auto_reviewer_count = 1\nreviewers = ['reviewer']\n");
        f.commit_file("main", Some("main"), ".mf/reviewer.yaml", "zone: {limits: {timeout: 5m}}\nagent: {harness: acp}\n");
        let head = f.commit("agent/x", Some("main"), "x.txt");
        let git_ref = "refs/heads/agent/x";
        f.forge.request_review(&f.owner, "r", "agent/x", None, None).unwrap();
        let note = serde_json::from_value(json!({"status":"pass","run":1,"sha":head,"ref":git_ref,
            "started":"2026-12-01T00:00:00Z","log":"test","jobs":[]})).unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = calls.clone();
        let call = Box::new(move |tool: &str, args: Value| -> Result<String> {
            let mut names = seen.lock().unwrap();
            match tool {
                "spawn" => {
                    names.push(args["name"].as_str().unwrap().to_owned());
                    if names.len() == 1 { anyhow::bail!("no room on this node for the box: memory"); }
                    Ok("started".into())
                }
                "delegations" => Ok(json!({"delegations":names.iter().enumerate().skip(1).map(|(i, name)|
                    json!({"name":name,"principal":format!("principal-{i}"),"run":format!("run_{i}"),"delegation":format!("d-{i}"),"state":"working"})).collect::<Vec<_>>()}).to_string()),
                "expose" | "stop_child" => Ok(String::new()),
                _ => anyhow::bail!("unexpected gateway tool: {tool}"),
            }
        });
        let worker = Worker::new(f.forge.clone(), call, 1234);
        let now = chrono::Utc::now().timestamp();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        worker.pass(now).unwrap();
        assert_eq!(calls.lock().unwrap().len(), 1);
        worker.pass(now).unwrap();
        assert_eq!(calls.lock().unwrap().len(), 1, "the room pause prevents a tight loop");
        assert!(attempts(&c, "1").unwrap().is_empty(), "the reservation is not an attempt");
        let since: i64 = c.query_row("SELECT since FROM auto_review_heads", [], |r| r.get(0)).unwrap();
        worker.paused.lock().unwrap().clear();
        worker.pass(now).unwrap();
        for i in 1..=2 {
            let bad = json!({"message_id":format!("m-failed-{i}"), "kind":"report", "sent_at":chrono::Utc::now().to_rfc3339(),
                "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":format!("principal-{i}"), "run":format!("run_{i}")},
                "body":{"delegation":format!("d-{i}"), "status":"turn_failed", "report":format!("VERDICT: APPROVE {head}")}});
            storage::record_message(&c, &bad.to_string(), now).unwrap();
            worker.pass(now).unwrap();
        }
        worker.pass(now).unwrap();
        let (state, original): (String, i64) = c.query_row("SELECT state,since FROM auto_review_heads", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((&*state, original), ("failed", since));
        assert_eq!(calls.lock().unwrap().len(), 3, "no room plus two attempts, never a third attempt");
        assert!(f.forge.reviews(&f.bare, &head).unwrap().iter().all(|r| r.verdict != "approve"));
    }

    type Calls = Arc<Mutex<Vec<(String, Value)>>>;

    fn requested() -> (crate::testfx::Fx, String) {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "auto_reviewer_count = 1\nreviewers = ['reviewer']\n");
        f.commit_file("main", Some("main"), ".mf/reviewer.yaml", "zone: {limits: {timeout: 5m}}\nagent: {harness: acp}\n");
        let head = f.commit("agent/x", Some("main"), "x.txt");
        f.forge.request_review(&f.owner, "r", "agent/x", None, None).unwrap();
        let note = serde_json::from_value(json!({"status":"pass","run":1,"sha":head,"ref":"refs/heads/agent/x",
            "started":"2026-12-01T00:00:00Z","log":"test","jobs":[]})).unwrap();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        (f, head)
    }

    /// A gateway whose children are the spawns it was asked for, all working.
    fn gateway(f: &crate::testfx::Fx, calls: &Calls) -> Worker {
        let calls = calls.clone();
        let call = Box::new(move |tool: &str, args: Value| -> Result<String> {
            let mut calls = calls.lock().unwrap();
            calls.push((tool.to_owned(), args));
            let spawns = calls.iter().filter(|c| c.0 == "spawn").map(|c| c.1.clone()).collect::<Vec<_>>();
            Ok(match tool {
                "delegations" => json!({"delegations":spawns.iter().enumerate().map(|(i, s)|
                    json!({"name":s["name"],"principal":format!("principal-{i}"),"run":format!("run_{i}"),"delegation":format!("d-{i}"),"state":"working"})).collect::<Vec<_>>()}).to_string(),
                // Its meta names another head than the one it was started for.
                "children" => json!({"children":spawns.iter().enumerate().map(|(i, s)|
                    json!({"name":s["name"],"kind":"agent","run":format!("run_{i}"),"meta":{"repo":"r","head":"other"}})).collect::<Vec<_>>()}).to_string(),
                "spawn" | "expose" | "stop_child" => String::new(),
                _ => anyhow::bail!("unexpected gateway tool: {tool}"),
            })
        });
        Worker::new(f.forge.clone(), call, 1234)
    }

    fn count(calls: &Calls, tool: &str) -> usize {
        calls.lock().unwrap().iter().filter(|c| c.0 == tool).count()
    }

    fn head_state(f: &crate::testfx::Fx) -> String {
        crate::store::open(&f.forge.root.dir).unwrap().query_row("SELECT state FROM auto_review_heads", [], |r| r.get(0)).unwrap()
    }

    fn draft_and_ask_again(f: &crate::testfx::Fx, worker: &Worker, now: i64) {
        f.forge.review_draft(&f.owner, "r", "agent/x", true).unwrap();
        worker.pass(now).unwrap();
        f.forge.request_review(&f.owner, "r", "agent/x", None, None).unwrap();
        worker.pass(now).unwrap();
        worker.pass(now).unwrap();
    }

    #[test]
    fn a_head_asked_for_again_after_a_draft_gets_a_second_reviewer_and_no_third() {
        let (f, _) = requested();
        let calls = Calls::default();
        let worker = gateway(&f, &calls);
        let now = chrono::Utc::now().timestamp();
        worker.pass(now).unwrap();
        assert_eq!(count(&calls, "spawn"), 1);
        draft_and_ask_again(&f, &worker, now);
        assert_eq!(count(&calls, "spawn"), 2);
        draft_and_ask_again(&f, &worker, now);
        assert_eq!((count(&calls, "spawn"), &*head_state(&f)), (2, "failed"));
    }

    #[test]
    fn a_report_overtaken_by_a_draft_does_not_keep_the_head_from_a_second_reviewer() {
        let (f, head) = requested();
        let calls = Calls::default();
        let worker = gateway(&f, &calls);
        let now = chrono::Utc::now().timestamp();
        worker.pass(now).unwrap();
        worker.pass(now).unwrap();
        let report = json!({"message_id":"m", "kind":"report", "sent_at":chrono::Utc::now().to_rfc3339(),
            "from":{"verified_by":"wicket", "relation":"your child", "kind":"agent", "id":"principal-0", "run":"run_0"},
            "body":{"delegation":"d-0", "status":"turn_ended", "report":format!("VERDICT: APPROVE {head}")}});
        storage::record_message(&crate::store::open(&f.forge.root.dir).unwrap(), &report.to_string(), now).unwrap();
        draft_and_ask_again(&f, &worker, now);
        assert_eq!(count(&calls, "spawn"), 2);
        assert!(f.forge.reviews(&f.bare, &head).unwrap().iter().all(|r| r.verdict != "approve"));
    }

    #[test]
    fn a_child_that_does_not_match_after_restart_is_stopped_and_replaced() {
        let (f, _) = requested();
        let calls = Calls::default();
        let now = chrono::Utc::now().timestamp();
        let worker = gateway(&f, &calls);
        worker.pass(now).unwrap();
        worker.pass(now).unwrap();
        let restarted = gateway(&f, &calls);
        restarted.pass(now).unwrap();
        restarted.pass(now).unwrap();
        assert_eq!((count(&calls, "stop_child"), count(&calls, "spawn")), (1, 2));
    }
}
