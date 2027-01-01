//! The facts behind the sentences (mf-pg06.8), read while the queue's board and view are built in
//! the background: nothing here runs on a page request.

use super::*;
use crate::base::{CiNote, MAIN};
use crate::forge::Forge;
use serde_json::Value;
use std::collections::HashMap;

pub(crate) fn drain_of(z: crate::ci_drain::Paused) -> Drain {
    Drain { by: z.by, why: z.why, since: z.since, leased: z.until.is_some() }
}

/// Where the queued `full` stands, from its repo's batch block (`batch_block`): None when it is
/// simply in the run under test or waits for a later batch.
fn standing(batch: &Value, full: &str) -> Option<Standing> {
    let all = batch["batch"].as_array()?;
    let k = all.iter().position(|e| e["ref"] == full)?;
    let e = &all[k];
    let run = e["run"].as_u64();
    let why = e["why"].as_str().unwrap_or("");
    let said_run = || why.split("run ").skip(1).find_map(|t| t.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok());
    if why.starts_with("its run errored on infrastructure") {
        return Some(Standing::Infra(said_run(), false));
    }
    if why.starts_with("held: errored on infrastructure") {
        return Some(Standing::Infra(said_run(), true));
    }
    if why.starts_with("its reviews can't be read") {
        return Some(Standing::ReviewsUnreadable);
    }
    let searching = !batch["bisect"].is_null();
    let at_fault = batch["suspect"]["ref"] == full;
    if e["state"] == "failed" {
        return Some(if at_fault && !searching { Standing::AtFault(run) } else { Standing::Failed(run) });
    }
    // A pass covers everything below it.
    if let Some(p) = all.iter().skip(k).find(|o| o["state"] == "passed") {
        return Some(Standing::Passed(p["run"].as_u64()));
    }
    let testing = &batch["testing"];
    if searching && testing["place"].as_u64().is_some_and(|t| e["place"].as_u64().is_some_and(|p| p > t)) {
        let under = all.iter().find(|o| o["ref"] == testing["ref"]).and_then(|o| o["run"].as_u64());
        return Some(Standing::NotInRun(under));
    }
    (testing.is_null() && !batch["suspect"].is_null()).then_some(Standing::Rebuilt)
}

/// Whether the queued `full` is in the batch under test: at or ahead of the one testing it.
fn under_test(batch: &Value, full: &str) -> bool {
    let place = batch["batch"].as_array().and_then(|v| v.iter().find(|e| e["ref"] == full)).and_then(|e| e["place"].as_u64());
    batch["testing"]["place"].as_u64().is_some_and(|t| place.is_some_and(|p| p <= t))
}

/// (ref, commit, reason) of each drop in the audit log `log`, to when it was last made.
fn drop_times(log: &str) -> HashMap<(String, String, String), i64> {
    let drops = log.lines().filter(|l| l.contains("\"merge_queue_drop\"")).filter_map(|l| serde_json::from_str::<Value>(l).ok());
    drops
        .filter(|l| l["event"] == "merge_queue_drop")
        .filter_map(|l| {
            let s = |k: &str| l[k].as_str().map(str::to_string);
            Some(((s("ref")?, s("sha")?, s("why")?), unix(&s("at")?)?))
        })
        .collect()
}

/// What one repo's sentences are made from, read once per build.
pub struct Repo<'a> {
    forge: &'a Forge,
    name: &'a str,
    usual: HashMap<String, u64>,
    queued_at: HashMap<(String, String), String>,
    spooled: std::collections::HashSet<(String, String)>,
    local_node: Option<String>,
    /// The open passkey requests for this repo's merges: (ref, commit) to when it was asked.
    asked: HashMap<(String, String), i64>,
    /// Whether main's policy holds merges on open review threads.
    holds_threads: bool,
    /// When each drop the audit log holds was made, read for the first drop that needs it.
    drop_times: std::cell::OnceCell<HashMap<(String, String, String), i64>>,
    /// The repo's reviews, listed for the first held branch that needs them: once a build.
    reviews: std::cell::OnceCell<Vec<(u64, String, crate::review::Doc)>>,
    /// When each branch was last pushed, as mf recorded it.
    pushed: HashMap<String, i64>,
    /// When each branch was last put in the merge queue, whatever became of that entry.
    queued_entries: HashMap<String, i64>,
}

impl<'a> Repo<'a> {
    pub fn read(forge: &'a Forge, name: &'a str, queued_at: HashMap<(String, String), String>, spooled: std::collections::HashSet<(String, String)>) -> Repo<'a> {
        let usual = crate::store::open(&forge.root.dir).and_then(|c| crate::store::job_times_usual(&c, name)).unwrap_or_else(|e| {
            eprintln!("mf queue: {name}: reading how long jobs usually run: {e:#}");
            Default::default()
        });
        let local_node = crate::server::local_node(forge);
        // merge_asks' own word for which requests are open, never a query of our own.
        let asks = crate::merge_asks::db(&forge.root).and_then(|c| Ok(crate::merge_asks::live(&c, None)?));
        let asked = asks.unwrap_or_else(|e| {
            eprintln!("mf queue: {name}: reading the open passkey requests: {e:#}");
            vec![]
        });
        let asked = asked.iter().filter_map(|a| a.merge().filter(|m| m.repo == name).map(|m| ((m.git_ref, m.sha), a.created))).collect();
        let holds_threads = forge.root.repo_path(name).is_ok_and(|r| crate::policy::unresolved_threads_hold(&r));
        let pushed = crate::store::open(&forge.root.dir).and_then(|c| crate::store::branch_pushers(&c, name)).unwrap_or_else(|e| {
            eprintln!("mf queue: {name}: reading branch pushers: {e:#}");
            Default::default()
        });
        let pushed = pushed.into_iter().filter_map(|(full, at)| unix(&at).map(|t| (full, t))).collect();
        let queued_entries = crate::merge_queue::latest_entry_times(&forge.root, name)
            .unwrap_or_else(|e| {
                eprintln!("mf queue: {name}: reading queue entry times: {e:#}");
                Default::default()
            })
            .into_iter()
            .filter_map(|(full, at)| unix(&at).map(|t| (full, t)))
            .collect();
        Repo { forge, name, usual, queued_at, spooled, local_node, asked, holds_threads, drop_times: Default::default(), reviews: Default::default(), pushed, queued_entries }
    }

    /// How long each job usually runs, by job name.
    pub fn usual(&self) -> &HashMap<String, u64> {
        &self.usual
    }

    /// Whether a live passkey request asks for this branch's commit.
    pub fn live_ask(&self, full: &str, sha: &str) -> bool {
        self.asked.contains_key(&(full.to_string(), sha.to_string()))
    }

    /// The repo's reviews, read once when first needed.
    fn all_reviews(&self) -> &[(u64, String, crate::review::Doc)] {
        self.reviews.get_or_init(|| {
            let Ok(repo) = self.forge.root.repo_path(self.name) else { return vec![] };
            crate::review::list(&repo).unwrap_or_else(|e| {
                eprintln!("mf queue: {}: listing reviews: {e:#}", self.name);
                vec![]
            })
        })
    }

    /// When a branch was last touched by a review request, a verdict, or a thread opened or
    /// answered, from its open review. Never mf's own acts (`mf-queue`, `microforge`).
    fn reviewed_at(&self, full: &str) -> Option<i64> {
        let repo = self.forge.root.repo_path(self.name).ok()?;
        let mut newest: Option<i64> = None;
        let mut bump = |at: Option<i64>| if let Some(t) = at { newest = Some(newest.map_or(t, |n| n.max(t))); };
        for (_, head, doc) in self.all_reviews().iter().filter(|(_, _, d)| d.closed.is_none() && d.branch.as_deref() == Some(full)) {
            for v in doc.verdicts.iter().filter(|v| !matches!(v.actor.as_str(), "mf-queue" | "microforge")) {
                bump(unix(&v.at));
            }
            match crate::review::threads(&repo, head) {
                Ok(threads) => {
                    for m in threads.iter().flat_map(|t| t.messages.iter()).filter(|m| !matches!(m.by.as_str(), "mf-queue" | "microforge")) {
                        bump(unix(&m.at));
                    }
                }
                Err(e) => eprintln!("mf queue: {}: reading {full}'s review threads: {e:#}", self.name),
            }
        }
        newest
    }

    /// The newest of a branch's own acts that touch it (mf-28z3): a push, review request or
    /// verdict, thread opened or answered, a CI run somebody asked for, or an entry in the merge
    /// queue (even once dropped); never mf's own acts. A branch in the queue, with a live passkey
    /// ask, or with no known act is current (None).
    pub fn last_touched(&self, full: &str, sha: &str, queued: bool, note: Option<&CiNote>) -> Option<i64> {
        if queued || self.live_ask(full, sha) {
            return None;
        }
        let mut newest: Option<i64> = None;
        let mut bump = |at: Option<i64>| if let Some(t) = at { newest = Some(newest.map_or(t, |n| n.max(t))); };
        bump(self.pushed.get(full).copied());
        bump(self.reviewed_at(full));
        bump(self.queued_entries.get(full).copied());
        // Its own CI run on this head, when a person or agent asked for it (not mf's candidate).
        if let Some(n) = note.filter(|n| n.sha == sha && n.git_ref == full && !matches!(n.pushed_by.as_deref(), Some("mf-queue" | "microforge"))) {
            bump(unix(&n.started));
        }
        newest
    }

    /// Commit `sha`'s run while it is queued or running.
    pub fn ci(&self, sha: &str, note: Option<&CiNote>, status: Option<&str>) -> Option<Ci> {
        if !matches!(status, Some("queued" | "running")) {
            return None;
        }
        let key = (self.name.to_string(), sha.to_string());
        let queued_at = self.queued_at.get(&key).and_then(|t| unix(t));
        let run = note.map(|n| n.run);
        let jobs = note.map(|n| n.jobs.iter().map(|j| {
            let live = job_live(self.name, n.run, &j.job);
            Job {
                job: j.job.clone(),
                status: j.status.clone(),
                box_started: j.box_started.clone().or_else(|| crate::ci::job_box_started(self.name, n.run, &j.job)).and_then(|t| unix(&t)),
                started: j.started.as_deref().and_then(unix),
                github: live.github || j.on_github().is_some(),
                there: j.on_github().and_then(|g| g.state.clone()),
                link: j.on_github().and_then(|g| g.link.clone()),
                node: live.node.map(|id| self.node_name(id)),
                ends_at: live.ends_at,
                usual_s: self.usual.get(&j.job).copied(),
                waiting: j.live.as_ref().and_then(|l| l.waiting.as_ref()).map(|w| (w.until, w.why.clone())),
            }
        }).collect()).unwrap_or_default();
        let line = run.and_then(|r| {
            let pending = crate::ci_line::pending(self.name, r).map(|(said, _)| said);
            match crate::ci_line::waiting_for(self.name, r) {
                Some((place, _, refused)) => Some(Line { place, refused: refused.map(|(said, _)| said), pending }),
                None => pending.map(|p| Line { pending: Some(p), ..Line::default() }),
            }
        });
        let spool = self.spooled.contains(&key).then(|| self.spool(sha, queued_at)).flatten();
        Some(Ci { run, jobs, spool, line })
    }

    fn node_name(&self, id: String) -> String {
        match &self.local_node {
            Some(n) if id == "local" => n.clone(),
            _ => id,
        }
    }

    fn spool(&self, sha: &str, queued_at: Option<i64>) -> Option<Spool> {
        let read = || -> anyhow::Result<Option<Spool>> {
            let c = crate::store::open(&self.forge.root.dir)?;
            let Some(p) = crate::store::spool_place(&c, self.name, sha)? else { return Ok(None) };
            let put_back = match p.not_before {
                Some(again) => {
                    let failures = crate::store::spool_held(&c, chrono::Utc::now().timestamp())?.iter().find(|h| h.repo == self.name && h.sha == sha).map_or(0, |h| h.failures);
                    (failures > 0).then_some((failures, again))
                }
                None => None,
            };
            Ok(Some(Spool { place: p.place, of: p.of, claimed: p.claimed, put_back, queued_at }))
        };
        read().unwrap_or_else(|e| {
            eprintln!("mf queue: {}: reading {sha}'s place in the spool: {e:#}", self.name);
            None
        })
    }

    /// What holds the whole queue, without a batch's linger: what every queued branch says too.
    pub fn held(&self) -> Option<Wait> {
        queue_wait(&self.queue())
    }

    fn queue(&self) -> Queue {
        let paused = crate::merge_queue::pause::paused(&self.forge.root, self.name).map(|p| {
            let at = unix(&p.at);
            (p.by, p.why, at)
        });
        let drain = crate::ci_drain::paused().map(drain_of);
        let turn = crate::ci_drain::turn(self.forge).ok().flatten().is_some();
        let hold = crate::merge_queue::hold::waits(self.forge, self.name).map(|(held, sha, at)| (held, self.forge.ci_of(self.name, &sha).ok().flatten().map(|n| n.run), (at > 0).then_some(at)));
        Queue { paused, drain, turn, hold, linger: None }
    }

    /// The queue's own sentence, and main's run when it is held up (a deploy waiting, say).
    pub fn top(&self, main: Option<&str>) -> Vec<Wait> {
        let mut q = self.queue();
        q.linger = crate::merge_queue::lingering_for(self.forge, self.name);
        let mut out: Vec<Wait> = queue_wait(&q).into_iter().collect();
        let Some(main) = main else { return out };
        let note = self.forge.ci_of(self.name, main).ok().flatten().filter(|n| n.sha == main && n.git_ref == MAIN);
        if let Some(ci) = self.ci(main, note.as_ref(), note.as_ref().map(|n| n.status.as_str())) {
            let now = chrono::Utc::now().timestamp();
            out.extend(main_waits(ci_waits(&ci, now), q.hold.is_some(), now).into_iter().map(|mut w| {
                w.text = format!("main: {}", w.text);
                w
            }));
        }
        out
    }

    /// Since when the oldest thread still open on `full`'s review has been open: its opening, or
    /// its last reopening. Read from the review's own files, for a branch whose threads hold it.
    fn threads_since(&self, full: &str) -> Option<i64> {
        let read = || -> anyhow::Result<Option<i64>> {
            let repo = self.forge.root.repo_path(self.name)?;
            let reviews = match self.reviews.get() {
                Some(all) => all,
                None => {
                    let all = crate::review::list(&repo)?;
                    self.reviews.get_or_init(|| all)
                }
            };
            let open = reviews.iter().rev().find(|(_, _, d)| d.closed.is_none() && d.branch.as_deref() == Some(full));
            let Some((_, head, _)) = open else { return Ok(None) };
            let threads = crate::review::threads(&repo, head)?;
            let since = threads.iter().filter(|t| matches!(t.state.as_str(), "open" | "addressed")).filter_map(|t| {
                let again = t.messages.iter().rev().find(|m| m.kind == "reopen").map(|m| &m.at);
                unix(again.unwrap_or(&t.opened_at))
            });
            Ok(since.min())
        };
        read().unwrap_or_else(|e| {
            eprintln!("mf queue: {}: reading when {full}'s threads were opened: {e:#}", self.name);
            None
        })
    }

    /// Whether `sha`'s merge changes protected files that nobody has signed for yet: what the
    /// board's row says only once a branch is approved.
    pub(crate) fn unsigned_protected(&self, full: &str, sha: &str) -> bool {
        let Ok(repo) = self.forge.root.repo_path(self.name) else { return false };
        let main = crate::git::resolve(&repo, MAIN).ok().flatten();
        let protected = crate::policy::human_only_changes(&repo, main.as_deref(), sha).is_ok_and(|p| !p.is_empty());
        protected && !self.forge.passkey_signed(self.name, &repo, full, sha)
    }

    /// Why nobody can sign for `sha`'s protected files, when nobody can.
    fn unsignable(&self, full: &str, sha: &str) -> Option<String> {
        let repo = self.forge.root.repo_path(self.name).ok()?;
        crate::merge_queue::unsignable(self.forge, &repo, self.name, full, sha)
    }

    /// When the queue dropped `full` at `sha` saying `why`: the audit log's own time.
    fn dropped_at(&self, full: &str, sha: &str, why: &str) -> Option<i64> {
        let times = self.drop_times.get_or_init(|| {
            let read = self.forge.root.repo_path(self.name).map_err(|e| e.to_string()).and_then(|r| crate::audit::read(&r).map_err(|e| format!("{e:#}")));
            let (log, _) = read.unwrap_or_else(|e| {
                eprintln!("mf queue: {}: reading when branches were dropped: {e}", self.name);
                Default::default()
            });
            drop_times(&log)
        });
        times.get(&(full.to_string(), sha.to_string(), why.to_string())).copied()
    }

    /// The queue's drop of this row's head, when it says one.
    fn dropped(&self, row: &Value) -> Option<Dropped> {
        let why = row["dropped"].as_str()?.to_string();
        let cand = row["dropped_candidate"].as_str();
        let note = cand.and_then(|c| self.forge.ci_of(self.name, c).ok().flatten().filter(|n| n.sha == c));
        // Only when that run is the reason: the queue's words name it.
        let note = note.filter(|n| why.starts_with("CI didn't pass") && why.contains(&format!("run {} (", n.run)));
        let text = |k: &str| row[k].as_str().unwrap_or("");
        let since = self.dropped_at(text("ref"), text("sha"), &why);
        // Without it (an unreadable log), a drop for CI is as old as its run's end.
        let since = since.or_else(|| note.as_ref().and_then(|n| unix(&n.started).map(|t| t + n.duration_s.unwrap_or(0) as i64)));
        let ci = note.map(|n| (n.run, n.jobs.iter().filter(|j| !matches!(j.status.as_str(), "pass" | "skipped")).map(|j| j.job.clone()).collect(), n.sha));
        Some(Dropped { why, ci, since })
    }

    /// One board row's waits: `row` as `queue_with` made it, `note` the run it shows (its
    /// candidate's when queued), `batch` its repo's batch block.
    pub fn row(&self, row: &Value, note: Option<&CiNote>, batch: &Value, held: &Option<Wait>) -> Vec<Wait> {
        let s = |k: &str| row[k].as_str();
        let full = s("ref").unwrap_or("");
        let status = s("ci");
        let ended = note.filter(|n| matches!(n.status.as_str(), "pass" | "fail" | "error")).and_then(|n| unix(&n.started).map(|t| t + n.duration_s.unwrap_or(0) as i64));
        let shown = s("candidate").or(s("sha")).unwrap_or("");
        // A spooled commit that was never built has no note: it is queued all the same.
        let spooled = self.spooled.contains(&(self.name.to_string(), shown.to_string()));
        let going = if spooled && !matches!(status, Some("queued" | "running")) { Some("queued") } else { status };
        let mut b = Branch { dropped: self.dropped(row), draft: row["draft"] == true, ci: self.ci(shown, note, going), ..Branch::default() };
        b.threads = row["threads_open"].as_u64().filter(|n| *n > 0 && self.holds_threads);
        b.threads_since = b.threads.and_then(|_| self.threads_since(full));
        if !row["merge_queue"].is_null() {
            let testing = batch["testing"]["ref"].as_str();
            let batch_run = batch["batch"].as_array().and_then(|v| v.iter().find(|e| e["ref"].as_str() == testing)).and_then(|e| e["run"].as_u64());
            let added = row["merge_queue"]["added"].as_str().and_then(unix);
            b.queued = Some(Queued { next: row["merge_queue"]["state"] != "rebased", ahead: testing.is_some(), under_test: under_test(batch, full), searching: !batch["bisect"].is_null(), batch_run, added, held: held.clone(), standing: standing(batch, full) });
        }
        let why = s("why").unwrap_or("");
        let when_green = row["when_green"]["asked"].as_str();
        let sha = s("sha").unwrap_or("");
        let passed = status == Some("pass");
        let asked = self.asked.get(&(full.to_string(), sha.to_string())).copied().filter(|_| passed);
        b.passkey = asked.map(Some);
        match s("waiting_on") {
            // One whose CI passed may be held for its passkey (mf-sxdi.1): say that, not the CI.
            _ if when_green.is_some() => {
                if asked.is_none() && passed && self.unsigned_protected(full, sha) {
                    b.passkey = Some(None);
                }
                b.when_green = Some((note.map(|n| n.run), when_green.and_then(unix), passed));
            }
            Some("review") => b.review = Some(s("review_since").and_then(unix)),
            Some("merge") if why == "needs a passkey" => b.passkey = Some(asked),
            Some("merge") => b.ready = Some(ended),
            Some("run") => b.agent = Some((Agent::NoCi, None)),
            Some("agent") => {
                let verdict_at = row["last_verdict"]["at"].as_str().and_then(unix);
                b.agent = Some(match why {
                    "fix CI" => (Agent::CiFailed(note.map(|n| n.run)), ended),
                    "changes requested" | "address requested changes" => (Agent::Changes, verdict_at),
                    "rebase onto main" if row["conflicts"].as_array().is_some_and(|c| !c.is_empty()) => (Agent::Conflicts, None),
                    other => (Agent::Other(other.to_string()), None),
                });
            }
            _ => {}
        }
        if b.passkey.is_some() {
            b.unsignable = self.unsignable(full, sha);
        }
        branch_waits(&b, chrono::Utc::now().timestamp())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_one_at_fault_with_no_search_running_is_said_to_be_dropped() {
        let batch = |suspect: &str, bisect: Value| json!({ "batch": [{ "ref": "a", "place": 1, "run": 7, "state": "failed" }], "suspect": { "ref": suspect }, "bisect": bisect, "testing": null });
        assert_eq!(standing(&batch("a", Value::Null), "a"), Some(Standing::AtFault(Some(7))));
        assert_eq!(standing(&batch("a", json!({})), "a"), Some(Standing::Failed(Some(7))));
        assert_eq!(standing(&batch("b", Value::Null), "a"), Some(Standing::Failed(Some(7))));
    }

    #[test]
    fn one_behind_the_run_under_test_is_not_in_it_only_while_the_batch_is_searched() {
        let batch = |bisect: Value| json!({ "batch": [{ "ref": "a", "place": 1, "run": 7 }, { "ref": "b", "place": 2 }], "bisect": bisect, "testing": { "ref": "a", "place": 1 } });
        assert_eq!(standing(&batch(json!({})), "b"), Some(Standing::NotInRun(Some(7))));
        assert_eq!(standing(&batch(Value::Null), "b"), None);
        assert!(under_test(&batch(Value::Null), "a") && !under_test(&batch(Value::Null), "b"));
    }

    #[test]
    fn open_threads_are_said_only_where_the_policy_holds_on_them_since_the_oldest_was_opened() {
        let f = crate::testfx::fx();
        f.commit("agent/t", Some("main"), "t");
        let open = || crate::review::Act::Open { anchor: None, body: "a point".into() };
        f.forge.review_thread(&f.owner, "r", "agent/t", open()).unwrap();
        let row = json!({ "ref": "refs/heads/agent/t", "sha": "a1", "waiting_on": "merge", "why": "green: ready to merge", "threads_open": 1 });
        let said = || Repo::read(&f.forge, "r", Default::default(), Default::default()).row(&row, None, &Value::Null, &None);
        assert!(said().iter().all(|w| w.kind != "threads"), "notes only, by default");
        f.commit_file("main", Some("main"), ".mf/policy.toml", "unresolved_threads_hold = true\n");
        let waits = said();
        let w = waits.iter().find(|w| w.kind == "threads").expect("the policy holds them");
        let since = unix(w.since.as_deref().expect("since its opening")).unwrap();
        assert!((chrono::Utc::now().timestamp() - since).abs() < 600, "{w:?}");
    }

    #[test]
    fn a_drops_run_is_said_only_where_it_is_the_reason_and_its_time_is_the_audit_logs() {
        let f = crate::testfx::fx();
        let cand = f.commit_file("agent/x", Some("main"), "x", "x");
        let note = |sha: &str| json!({ "status": "fail", "run": 4, "sha": sha, "ref": "refs/heads/agent/x", "started": "2026-12-26T10:00:00Z", "duration_s": 60, "log": "",
            "jobs": [{ "job": "ci/a", "runs_on": "host", "status": "pass" }, { "job": "ci/b", "runs_on": "host", "status": "skipped" }, { "job": "ci/c", "runs_on": "host", "status": "fail" }] });
        let write = |sha: &str| crate::git::note_write(&f.bare, crate::base::CI_NOTES, &cand, &note(sha).to_string()).unwrap();
        write(&cand);
        let repo = Repo::read(&f.forge, "r", Default::default(), Default::default());
        let dropped = |why: &str| repo.dropped(&json!({ "ref": "refs/heads/agent/x", "sha": cand, "dropped": why, "dropped_candidate": cand })).unwrap();
        let why = "CI didn't pass: run 4 (ci/c)";
        let d = dropped(why);
        assert_eq!(d.ci, Some((4, vec!["ci/c".to_string()], cand.clone())));
        assert_eq!(d.since, unix("2026-12-26T10:01:00Z"), "no audit line: the run's end");
        assert_eq!(dropped("conflicts with main: run 4 (ci/c)").ci, None, "not for CI");
        assert_eq!(dropped("CI didn't pass: run 5 (ci/c)").ci, None, "another run");
        write("0000000000000000000000000000000000000001");
        assert_eq!(dropped(why).ci, None, "a note of another commit");
        f.forge.audit(&f.bare, &f.owner, "merge_queue_drop", json!({ "ref": "refs/heads/agent/x", "sha": cand, "why": "conflicts with main: a" }));
        let repo = Repo::read(&f.forge, "r", Default::default(), Default::default());
        let since = repo.dropped(&json!({ "ref": "refs/heads/agent/x", "sha": cand, "dropped": "conflicts with main: a" })).unwrap().since;
        assert!(since.is_some_and(|t| t > chrono::Utc::now().timestamp() - 600), "{since:?}");
    }
    /// Sets a branch's recorded last push time, as the server writes it when a branch is pushed.
    fn set_push(f: &crate::testfx::Fx, full: &str, at: &str) {
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute(
            "INSERT OR REPLACE INTO branch_callers (repo, git_ref, role, principal, session, at) VALUES ('r', ?1, 'pusher', 'alex', NULL, ?2)",
            rusqlite::params![full, at],
        )
        .unwrap();
    }

    fn touched(f: &crate::testfx::Fx, full: &str, sha: &str, queued: bool, note: Option<&CiNote>) -> Option<i64> {
        let repo = Repo::read(&f.forge, "r", Default::default(), Default::default());
        repo.last_touched(full, sha, queued, note)
    }

    #[test]
    fn last_touched_counts_each_own_act_and_ignores_mfs() {
        // mf-28z3 review M8/M9: each source is counted, mf's own acts are not, and a branch
        // queued or with a live passkey ask stays current.
        let f = crate::testfx::fx();
        let old = "2026-12-20T00:00:00Z";
        let recent = "2026-12-25T00:00:00Z";
        let newer = "2026-12-26T00:00:00Z";
        let old_t = unix(old).unwrap();
        let recent_t = unix(recent).unwrap();
        let newer_t = unix(newer).unwrap();
        let push_only = f.commit("agent/push", Some("main"), "p1");
        let push_full = "refs/heads/agent/push";
        set_push(&f, push_full, old);
        assert_eq!(touched(&f, push_full, &push_only, false, None), Some(old_t), "a push touches it");

        // A review request or verdict by a person counts; one by microforge or mf-queue does not.
        crate::review::migrate(&f.bare).unwrap();
        let review = |verdict: &str, actor: &str, at: &str| crate::base::Review {
            verdict: verdict.into(),
            actor: actor.into(),
            role: crate::config::Role::Owner,
            on_behalf_of: None,
            sha: push_only.clone(),
            at: at.into(),
            comments: None,
            replaces: None,
            carried_from: None,
        };
        crate::review::record(&f.bare, push_full, &review("request", "microforge", recent)).unwrap();
        assert_eq!(touched(&f, push_full, &push_only, false, None), Some(old_t), "an auto review request by microforge is mf's own act");
        crate::review::record(&f.bare, push_full, &review("approve", "mf-queue", recent)).unwrap();
        assert_eq!(touched(&f, push_full, &push_only, false, None), Some(old_t), "an mf-queue verdict is mf's own act");
        crate::review::record(&f.bare, push_full, &review("approve", "alex", newer)).unwrap();
        assert_eq!(touched(&f, push_full, &push_only, false, None), Some(newer_t), "a person's verdict touches it");

        // A thread opened or answered by a person counts; mf-queue's does not.
        let thread_only = f.commit("agent/thread", Some("main"), "p2");
        let thread_full = "refs/heads/agent/thread";
        fn who<'a>(actor: &'a str) -> crate::review::Who<'a> { crate::review::Who { actor, user: "alex", on_behalf_of: None, owner: true } }
        crate::review::act(&f.bare, thread_full, &thread_only, &who("mf-queue"), crate::review::Act::Open { anchor: None, body: "mf".into() }).unwrap();
        assert_eq!(touched(&f, thread_full, &thread_only, false, None), None, "an mf-queue thread is mf's own act");
        let before = chrono::Utc::now().timestamp() - 2;
        let got = crate::review::act(&f.bare, thread_full, &thread_only, &who("alex"), crate::review::Act::Open { anchor: None, body: "mine".into() }).unwrap();
        let at = unix(&got.messages.last().unwrap().at).unwrap();
        assert!(at >= before);
        assert_eq!(touched(&f, thread_full, &thread_only, false, None), Some(at), "a person's thread touches it");

        // A CI run somebody asked for counts; mf's own candidate run does not.
        let ci_only = f.commit("agent/ci", Some("main"), "p3");
        let ci_full = "refs/heads/agent/ci";
        let note = |by: &str, at: &str| -> CiNote {
            serde_json::from_value(serde_json::json!({
                "status": "pass", "run": 3, "sha": ci_only, "ref": ci_full, "started": at, "log": "", "jobs": [], "pushed_by": by
            }))
            .unwrap()
        };
        assert_eq!(touched(&f, ci_full, &ci_only, false, Some(&note("mf-queue", recent))), None, "an mf-queue CI run is mf's own act");
        assert_eq!(touched(&f, ci_full, &ci_only, false, Some(&note("microforge", recent))), None, "a microforge CI run is mf's own act");
        assert_eq!(touched(&f, ci_full, &ci_only, false, Some(&note("alex", old))), Some(old_t), "a person's CI run touches it");

        // An entry in the merge queue touches it even after it was dropped; the push may be older.
        let queued = f.commit("agent/queued", Some("main"), "p4");
        let queued_full = "refs/heads/agent/queued";
        set_push(&f, queued_full, old);
        let c = crate::merge_queue::db_root(&f.forge.root).unwrap();
        c.execute(
            "INSERT INTO merge_queue (repo, git_ref, by, added, state, why, sha) VALUES ('r', ?1, 'alex', ?2, 'dropped', 'conflicts with main', ?3)",
            rusqlite::params![queued_full, recent, queued],
        )
        .unwrap();
        let q_repo = Repo::read(&f.forge, "r", Default::default(), Default::default());
        assert_eq!(q_repo.last_touched(queued_full, &queued, false, None), Some(recent_t), "a queue entry today touches a branch pushed days ago");
        assert_eq!(q_repo.last_touched(queued_full, &queued, true, None), None, "a branch still in the queue is current");

        // A live passkey ask keeps it current.
        let asked = f.commit("agent/asked", Some("main"), "p5");
        let asked_full = "refs/heads/agent/asked";
        set_push(&f, asked_full, old);
        let action = crate::policy::merge_action("r", asked_full, &asked, &[], &"a".repeat(64));
        let m = crate::merge_asks::Merge { git_ref: asked_full.into(), sha: asked.clone(), repo: "r".into(), digest: "a".repeat(64) };
        let mc = crate::merge_asks::db(&f.forge.root).unwrap();
        crate::merge_asks::ask(&mc, "alex", "alex", &action, &m, "ask-test", b"nonce").unwrap();
        let asked_repo = Repo::read(&f.forge, "r", Default::default(), Default::default());
        assert!(asked_repo.live_ask(asked_full, &asked));
        assert_eq!(asked_repo.last_touched(asked_full, &asked, false, None), None, "a live passkey ask is current");
    }

}
