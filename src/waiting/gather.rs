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
        Repo { forge, name, usual, queued_at, spooled, local_node, asked, holds_threads, drop_times: Default::default(), reviews: Default::default() }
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
                github: live.github,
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
}
