//! A branch's whole outcome, as history rather than as the gate's answer now (mf-em5).
//!
//! `mf status` says what the head's CI and newest review say this minute. Judging how a bead went
//! needs every head, every run, each review request and the verdict that followed, the queue's
//! drops, the merge, a red main that named it, and a later revert. All of that lives in git and
//! mf's database already: `refs/notes/ci`, `refs/mf/reviews/*` (or `refs/notes/review` before a
//! repo's reviews were migrated), `refs/mf/audit`, the merge queue rows, and main's own commits.
//! This reads them; it writes nothing, and it can still answer after the branch is gone.
//!
//! Three records are not complete history, and the answer does not pretend they are:
//! - `refs/notes/ci` keeps only a commit's latest run. A rerun of the same head replaces the
//!   earlier run's verdict (its log file remains, but nothing ties that run to the commit).
//! - a `main_failed` alert was only ever a message: mf.db's `main-red`/`main-green` meta holds the
//!   current red streak, not every past one. The answer therefore includes the current alert when
//!   it covers the merge, and says nothing about older ones.
//! - merge-queue rows are pruned to the newest 50 finished entries. Drops are audited from mf-em5
//!   on (`merge_queue_drop`); drops older than that audit line are not recoverable.

use crate::forge::{CiNote, Error, Forge, Result, Review, MAIN};
use crate::git;
use anyhow::Context;
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

#[derive(Default)]
struct Hist {
    heads: BTreeMap<String, Head>,
    reviews: Vec<Value>,
    queue: Vec<Value>,
    merges: Vec<Value>,
    main_failed: Vec<Value>,
    reverts: Vec<Value>,
}

#[derive(Default)]
struct Head {
    at: Option<String>,
    pushed_by: Option<String>,
    on_behalf_of: Option<String>,
    runs: Vec<Value>,
    reviews: Vec<Value>,
}

impl Hist {
    fn head(&mut self, sha: &str) -> &mut Head {
        self.heads.entry(sha.to_string()).or_default()
    }
}

/// The branch's (or bead's) outcome, read from refs, mf.db and main.
pub fn of(forge: &Forge, repo_name: &str, target: Option<&str>, since: Option<&str>) -> Result<Value> {
    let repo = forge.repo(repo_name)?;
    let since_at = since.map(parse_since).transpose()?;
    if target.is_none() && since_at.is_none() {
        return Err(Error::BadRequest("give a branch or bead, or --since <date> for every bead branch merged since then".into()));
    }
    let main = git::resolve(&repo, MAIN)?;
    let (audit_text, _) = crate::audit::read(&repo)?;
    let audit: Vec<Value> = audit_text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let queue: Vec<crate::merge_queue::Entry> = crate::merge_queue::load(forge).unwrap_or_default().into_iter().filter(|e| e.repo == repo_name).collect();
    let ci = ci_notes(&repo)?;
    let all_reviews = crate::review::if_migrated(&repo)?;
    let current = git::branches(&repo)?;

    // Every branch any record names: a branch deleted after its push is still here, in its CI
    // note, review, queue row or merge audit line.
    let mut branches: BTreeSet<String> = BTreeSet::new();
    let branch_ref = |r: &str| r.starts_with("refs/heads/") && r != MAIN;
    for (r, _) in &current {
        if branch_ref(r) {
            branches.insert(r.clone());
        }
    }
    for n in &ci {
        if branch_ref(&n.git_ref) {
            branches.insert(n.git_ref.clone());
        }
    }
    for e in &queue {
        if branch_ref(&e.git_ref) {
            branches.insert(e.git_ref.clone());
        }
    }
    for l in &audit {
        if let Some(r) = l["ref"].as_str().filter(|r| branch_ref(r)) {
            branches.insert(r.to_string());
        }
    }
    if let Some(all) = &all_reviews {
        for (_, _, d) in all {
            if let Some(r) = d.branch.as_deref().filter(|r| branch_ref(r)) {
                branches.insert(r.to_string());
            }
        }
    }

    let mut hists: BTreeMap<String, Hist> = branches.into_iter().map(|b| (b, Hist::default())).collect();
    // The branches still there: their heads are heads, even before any record of them.
    for (r, sha) in &current {
        if let Some(h) = hists.get_mut(r) {
            h.head(sha);
        }
    }
    for n in &ci {
        let Some(h) = hists.get_mut(&n.git_ref) else { continue };
        let head = h.head(&n.sha);
        if head.at.is_none() {
            head.at = Some(n.started.clone());
        }
        head.pushed_by = n.pushed_by.clone();
        head.on_behalf_of = n.on_behalf_of.clone();
        head.runs.push(run_json(n));
    }
    for e in &queue {
        let Some(h) = hists.get_mut(&e.git_ref) else { continue };
        h.queue.push(json!({
            "id": e.id, "state": e.state, "why": e.why, "added": e.added,
            "candidate": e.sha, "base": e.base, "head": e.head,
            "by": e.by, "on_behalf_of": e.on_behalf_of,
        }));
        // A queued entry's `sha` is the branch's head until its candidate replaces it.
        if e.state == "queued" {
            if let Some(sha) = &e.sha {
                h.head(sha).at.get_or_insert(e.added.clone());
            }
        }
        if let Some(head) = &e.head {
            h.head(head).at.get_or_insert(e.added.clone());
        }
    }
    for l in &audit {
        let Some(branch) = l["ref"].as_str().filter(|r| branch_ref(r)) else { continue };
        let Some(h) = hists.get_mut(branch) else { continue };
        match l["event"].as_str().unwrap_or("") {
            "merge" => {
                if let Some(sha) = l["sha"].as_str() {
                    let at = l["at"].as_str().map(str::to_string);
                    let head = h.head(sha);
                    if head.at.is_none() {
                        head.at = at.clone();
                    }
                }
                h.merges.push(json!({
                    "sha": l["sha"], "at": l["at"], "previous_main": l["previous_main"],
                    "by": l["actor"], "on_behalf_of": l["on_behalf_of"], "role": l["role"],
                    "human_only": l["human_only"], "approval": l["approval"], "seq": l["seq"],
                }));
            }
            // A review event carries the branch and commit even when the branch is gone; it also
            // lets a review note before the migration find its branch below.
            "review" => {
                if let Some(sha) = l["sha"].as_str() {
                    let head = h.head(sha);
                    if head.at.is_none() {
                        head.at = l["at"].as_str().map(str::to_string);
                    }
                }
            }
            "merge_queue_drop" => {
                let why = l["why"].as_str().unwrap_or("");
                let cand = l["candidate"].as_str();
                // The newest 50 rows may still hold this drop: keep its row's `added`, and put the
                // audit's own time on it. A pruned row exists only here.
                let found = h.queue.iter_mut().rev().find(|q| {
                    q["state"] == "dropped" && q["why"].as_str() == Some(why) && cand.is_none_or(|c| q["candidate"].as_str() == Some(c))
                });
                match found {
                    Some(q) => {
                        q["dropped_at"] = l["at"].clone();
                        q["audited"] = json!(true);
                    }
                    None => h.queue.push(json!({
                        "state": "dropped", "why": why, "at": l["at"], "dropped_at": l["at"],
                        "candidate": l["candidate"], "head": l["sha"], "run": l["run"],
                        "jobs": l["jobs"], "log": l["log"], "audited": true,
                        "by": l["queued_by"], "on_behalf_of": l["on_behalf_of_queued"],
                    })),
                }
            }
            _ => {}
        }
    }

    // A reviewed commit is attached to the branch the review names; before the migration the note
    // only names the commit, so use whichever branch's history has that commit.
    let mut sha_branch: HashMap<String, String> = HashMap::new();
    for (b, h) in &hists {
        for sha in h.heads.keys() {
            sha_branch.entry(sha.clone()).or_insert_with(|| b.clone());
        }
    }
    let mut seen_reviews: HashSet<String> = HashSet::new();
    if let Some(all) = &all_reviews {
        for (_, _, d) in all {
            let Some(branch) = d.branch.as_deref().filter(|r| branch_ref(r)) else { continue };
            for r in &d.verdicts {
                add_review(&mut hists, branch, review_json(r), &mut seen_reviews);
            }
        }
    } else {
        let mut shas: BTreeSet<String> = ci.iter().map(|n| n.sha.clone()).collect();
        for l in &audit {
            if let Some(s) = l["sha"].as_str() {
                shas.insert(s.to_string());
            }
        }
        for e in &queue {
            for s in [e.sha.as_deref(), e.head.as_deref()].into_iter().flatten() {
                shas.insert(s.to_string());
            }
        }
        let shas: Vec<String> = shas.into_iter().collect();
        let notes = git::notes_for(&repo, crate::forge::REVIEW_NOTES, &shas)?;
        for (sha, body) in notes {
            let reviews: Vec<Review> = serde_json::from_str(&body).with_context(|| format!("review note on {sha}"))?;
            for r in reviews {
                if let Some(branch) = sha_branch.get(&r.sha) {
                    add_review(&mut hists, branch, review_json(&r), &mut seen_reviews);
                }
            }
        }
    }
    for h in hists.values_mut() {
        h.reviews.sort_by(|a, b| at_key(a).cmp(&at_key(b)));
        for head in h.heads.values_mut() {
            head.reviews.sort_by(|a, b| at_key(a).cmp(&at_key(b)));
            head.runs.sort_by(|a, b| at_key(a).cmp(&at_key(b)).then(a["run"].as_u64().cmp(&b["run"].as_u64())));
        }
        h.queue.sort_by(|a, b| at_key(a).cmp(&at_key(b)));
        h.merges.sort_by(|a, b| at_key(a).cmp(&at_key(b)).then(a["seq"].as_u64().cmp(&b["seq"].as_u64())));
    }

    // A main failure is only recorded as the current red streak. If this branch's merge is the red
    // commit or lies between main's last green and it, the alert named it.
    let main_failed = current_main_failure(forge, repo_name, &repo, main.as_deref())?;
    if let Some(alert) = &main_failed {
        for h in hists.values_mut() {
            let mut named = false;
            for m in &h.merges {
                let Some(merge) = m["sha"].as_str() else { continue };
                match merge_in_red(&repo, merge, alert, main.as_deref()) {
                    Ok(Some(how)) => {
                        let mut a = alert["alert"].clone();
                        a["named"] = json!(how);
                        a["merge"] = json!(merge);
                        h.main_failed.push(a);
                        named = true;
                    }
                    _ => {}
                }
            }
            if named {
                h.main_failed.sort_by(|a, b| at_key(a).cmp(&at_key(b)));
            }
        }
    }

    // A later main commit whose message reverts one of the branch's commits, or its merge.
    let main_log = match main.as_deref() {
        Some(m) => main_commits(&repo, m)?,
        None => vec![],
    };
    let position: HashMap<&str, usize> = main_log.iter().enumerate().map(|(i, c)| (c.sha.as_str(), i)).collect();
    for h in hists.values_mut() {
        let mut candidates: BTreeSet<String> = h.heads.keys().cloned().collect();
        let mut seen: HashSet<(String, String)> = HashSet::new();
        for m in &h.merges {
            let Some(merge) = m["sha"].as_str() else { continue };
            candidates.insert(merge.to_string());
            if let Some(prev) = m["previous_main"].as_str() {
                for c in commits_between(&repo, prev, merge)? {
                    candidates.insert(c);
                }
            }
            let Some(start) = position.get(merge).copied() else { continue };
            for c in &main_log[start + 1..] {
                for target in revert_targets(&c.message) {
                    if candidates.iter().any(|x| x.starts_with(&target)) {
                        let target = candidates.iter().find(|x| x.starts_with(&target)).cloned().unwrap_or(target);
                        if !seen.insert((c.sha.clone(), target.clone())) {
                            continue;
                        }
                        h.reverts.push(json!({
                            "sha": c.sha, "at": c.at, "subject": c.subject,
                            "reverts": target, "merge": merge,
                        }));
                    }
                }
            }
        }
        h.reverts.sort_by(|a, b| at_key(a).cmp(&at_key(b)).then(a["sha"].as_str().cmp(&b["sha"].as_str())));
    }

    // Which branches the ask is about.
    let wanted: Vec<String> = match target {
        None => hists.keys().filter(|b| crate::forge::issue_of(b).is_some()).cloned().collect(),
        Some(t) => {
            let full = if t.starts_with("refs/heads/") { t.to_string() } else { format!("refs/heads/{t}") };
            if hists.contains_key(&full) || t.starts_with("agent/") || t.starts_with("refs/heads/") {
                if !hists.contains_key(&full) {
                    return Err(Error::NotFound(format!("no branch {t:?} in this repo's history")));
                }
                vec![full]
            } else if is_issue_id(t) {
                hists.keys().filter(|b| crate::forge::issue_of(b).as_deref() == Some(t)).cloned().collect()
            } else {
                return Err(Error::NotFound(format!("no branch or bead {t:?}")));
            }
        }
    };
    let wanted: Vec<String> = match &since_at {
        Some(s) => wanted.into_iter().filter(|b| hists[b].merges.iter().any(|m| at_after(m["at"].as_str(), s))).collect(),
        None => wanted,
    };

    let branches: Vec<Value> = wanted
        .iter()
        .map(|b| {
            let h = &hists[b];
            let mut heads: Vec<Value> = h
                .heads
                .iter()
                .map(|(sha, head)| {
                    json!({
                        "sha": sha, "at": head.at, "pushed_by": head.pushed_by,
                        "on_behalf_of": head.on_behalf_of, "runs": head.runs, "reviews": head.reviews,
                    })
                })
                .collect();
            // In push order; a head with no record of when it was pushed goes last.
            heads.sort_by(|a, b| match (a["at"].as_str(), b["at"].as_str()) {
                (Some(x), Some(y)) => x.cmp(y).then(a["sha"].as_str().cmp(&b["sha"].as_str())),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => a["sha"].as_str().cmp(&b["sha"].as_str()),
            });
            json!({
                "ref": b, "issue": crate::forge::issue_of(b),
                "heads": heads,
                "reviews": h.reviews,
                "queue": h.queue,
                "merges": h.merges,
                "main_failed": h.main_failed,
                "reverts": h.reverts,
            })
        })
        .collect();
    Ok(json!({
        "repo": repo_name, "target": target, "since": since, "main": main,
        "branches": branches,
    }))
}

fn ci_notes(repo: &Path) -> Result<Vec<CiNote>> {
    let shas = git::note_list(repo, crate::forge::CI_NOTES)?;
    if shas.is_empty() {
        return Ok(vec![]);
    }
    let notes = git::notes_for(repo, crate::forge::CI_NOTES, &shas)?;
    let mut out = vec![];
    for (sha, body) in notes {
        let note: CiNote = serde_json::from_str(&body).with_context(|| format!("CI note on {sha}"))?;
        out.push(note);
    }
    Ok(out)
}

fn run_json(n: &CiNote) -> Value {
    let failed: Vec<Value> = n
        .jobs
        .iter()
        .filter(|j| !matches!(j.status.as_str(), "pass" | "skipped"))
        .map(|j| json!({ "job": j.job, "status": j.status, "summary": j.summary, "run": j.run }))
        .collect();
    json!({
        "run": n.run, "status": n.status, "started": n.started, "duration_s": n.duration_s,
        "summary": n.summary, "log": n.log, "failed_jobs": failed,
    })
}

fn review_json(r: &Review) -> Value {
    json!({
        "verdict": r.verdict, "actor": r.actor, "role": r.role, "on_behalf_of": r.on_behalf_of,
        "sha": r.sha, "at": r.at, "comments": r.comments,
    })
}

fn add_review(hists: &mut BTreeMap<String, Hist>, branch: &str, r: Value, seen: &mut HashSet<String>) {
    let key = format!(
        "{}\u{0}{}\u{0}{}\u{0}{}",
        r["sha"].as_str().unwrap_or(""),
        r["verdict"].as_str().unwrap_or(""),
        r["actor"].as_str().unwrap_or(""),
        r["at"].as_str().unwrap_or("")
    );
    if !seen.insert(key) {
        return;
    }
    let Some(h) = hists.get_mut(branch) else { return };
    let Some(sha) = r["sha"].as_str() else { return };
    h.head(sha).reviews.push(r.clone());
    h.reviews.push(r);
}

fn at_key(v: &Value) -> String {
    v["dropped_at"].as_str().or(v["at"].as_str()).or(v["added"].as_str()).or(v["started"].as_str()).unwrap_or("").to_string()
}

fn parse_since(s: &str) -> Result<DateTime<Utc>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Ok(t.with_timezone(&Utc));
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Ok(d.and_hms_opt(0, 0, 0).context("a date's midnight")?.and_utc());
    }
    Err(Error::BadRequest(format!("--since {s:?}: an RFC 3339 time or YYYY-MM-DD date")))
}

fn at_after(at: Option<&str>, since: &DateTime<Utc>) -> bool {
    at.and_then(|s| DateTime::parse_from_rfc3339(s).ok()).is_some_and(|t| t.with_timezone(&Utc) >= *since)
}

fn is_issue_id(s: &str) -> bool {
    crate::forge::issue_of(&format!("refs/heads/agent/{s}-x")).as_deref() == Some(s)
}

/// The current red main, if mf.db says one, with its run's failing jobs and the Beads issues filed
/// for them.
fn current_main_failure(forge: &Forge, repo_name: &str, repo: &Path, main: Option<&str>) -> Result<Option<Value>> {
    let Ok(c) = crate::store::open(&forge.root.dir) else { return Ok(None) };
    let Some(red) = crate::store::meta_get(&c, &format!("main-red:{repo_name}"))? else { return Ok(None) };
    let green = crate::store::meta_get(&c, &format!("main-green:{repo_name}"))?;
    let note = forge.ci_note(repo, &red)?;
    let mut failed = vec![];
    if let Some(n) = &note {
        for j in n.jobs.iter().filter(|j| matches!(j.status.as_str(), "fail" | "error")) {
            let key = format!("ci:{}", j.job);
            let filed = crate::store::main_failure(&c, repo_name, &key).ok().flatten();
            failed.push(json!({
                "job": j.job, "status": j.status, "summary": j.summary,
                "issue": filed.as_ref().map(|(id, _)| id), "issue_state": filed.as_ref().map(|(_, st)| st),
            }));
        }
    }
    Ok(Some(json!({
        "red": red, "green": green, "main": main,
        "alert": {
            "kind": "main_failed", "sha": red, "run": note.as_ref().map(|n| n.run),
            "status": note.as_ref().map(|n| n.status.clone()), "at": note.as_ref().map(|n| n.started.clone()),
            "summary": note.as_ref().and_then(|n| n.summary.clone()),
            "jobs": failed, "last_green": green,
        },
    })))
}

/// How a merge lies in the current red streak: `merge` when the red commit is the merge itself,
/// `range` when it is later on main but after main was last green.
fn merge_in_red(repo: &Path, merge: &str, alert: &Value, main: Option<&str>) -> Result<Option<&'static str>> {
    let Some(red) = alert["red"].as_str() else { return Ok(None) };
    let Some(main_head) = main else { return Ok(None) };
    if merge == red {
        return Ok(Some("merge"));
    }
    // With no last green, wake's range was just the red commit itself: no older merge is named.
    let Some(green) = alert["green"].as_str() else { return Ok(None) };
    if !git::is_ancestor(repo, merge, red)? || !git::is_ancestor(repo, red, main_head)? {
        return Ok(None);
    }
    // Already inside an earlier green streak: this merge was on main when main last passed.
    if git::is_ancestor(repo, merge, green)? || green == merge {
        return Ok(None);
    }
    Ok(Some("range"))
}

struct MainCommit {
    sha: String,
    at: Option<String>,
    subject: String,
    message: String,
}

fn main_commits(repo: &Path, head: &str) -> Result<Vec<MainCommit>> {
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["log", "--first-parent", "--reverse", "--format=%H%x1f%ct%x1f%s%x1f%b%x1e", head])
        .output()
        .context("running git log")?;
    if !out.status.success() {
        return Ok(vec![]);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut commits = vec![];
    for rec in text.split('\x1e') {
        let rec = rec.trim_start_matches('\n');
        if rec.is_empty() {
            continue;
        }
        let mut f = rec.splitn(4, '\x1f');
        let (Some(sha), Some(ts), Some(subject), Some(message)) = (f.next(), f.next(), f.next(), f.next()) else { continue };
        let at = ts.parse::<i64>().ok().and_then(|t| DateTime::<Utc>::from_timestamp(t, 0)).map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        commits.push(MainCommit { sha: sha.to_string(), at, subject: subject.to_string(), message: message.to_string() });
    }
    Ok(commits)
}

fn commits_between(repo: &Path, base: &str, head: &str) -> Result<Vec<String>> {
    let out = std::process::Command::new("git").arg("--git-dir").arg(repo).args(["rev-list", head, &format!("^{base}"), "--"]).output().context("running git rev-list")?;
    if !out.status.success() {
        return Ok(vec![]);
    }
    Ok(String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect())
}

/// The commits a message says it reverts: git's own `This reverts commit <sha>.` line.
fn revert_targets(message: &str) -> Vec<String> {
    message
        .lines()
        .filter_map(|l| {
            let t = l.trim().strip_prefix("This reverts commit ")?;
            let hex: String = t.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
            (hex.len() >= 7).then_some(hex)
        })
        .collect()
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Role;
    use crate::forge::Review;
    use crate::testfx::{fx, Fx};

    fn review(f: &Fx, branch: &str, sha: &str, verdict: &str, actor: &str, at: &str, comments: Option<&str>) {
        let r = Review {
            verdict: verdict.into(),
            actor: actor.into(),
            role: Role::Owner,
            on_behalf_of: None,
            sha: sha.into(),
            at: at.into(),
            comments: comments.map(str::to_string),
        };
        crate::review::record(&f.bare, branch, &r).unwrap();
    }

    fn delete_branch(f: &Fx, branch: &str) {
        f.git(&["--git-dir", f.bare.to_str().unwrap(), "update-ref", "-d", &format!("refs/heads/{branch}")]);
    }

    fn branch<'a>(o: &'a Value, r: &str) -> &'a Value {
        o["branches"].as_array().unwrap().iter().find(|b| b["ref"] == r).unwrap_or_else(|| panic!("no {r} in {o}"))
    }

    #[test]
    fn a_branchs_outcome_keeps_both_heads_both_runs_reviews_and_the_merge_after_deletion() {
        let f = fx();
        let b = "refs/heads/agent/mf-em5-a";
        let h1 = f.commit("agent/mf-em5-a", Some("main"), "one");
        f.note_on(&h1, b, "fail", 10, "2026-12-09T10:00:00Z");
        review(&f, b, &h1, "request", "alex", "2026-12-09T10:05:00Z", None);
        review(&f, b, &h1, "changes", "alex", "2026-12-09T10:10:00Z", Some("1. one: handle it"));
        let h2 = f.commit("agent/mf-em5-a", None, "two");
        f.note_on(&h2, b, "pass", 11, "2026-12-09T11:00:00Z");
        review(&f, b, &h2, "request", "alex", "2026-12-09T11:05:00Z", None);
        review(&f, b, &h2, "approve", "alex", "2026-12-09T11:10:00Z", None);
        f.forge.merge(&f.owner, "r", "agent/mf-em5-a").unwrap();
        delete_branch(&f, "agent/mf-em5-a");

        let o = f.forge.outcome("r", Some("agent/mf-em5-a"), None).unwrap();
        let x = branch(&o, b);
        let heads = x["heads"].as_array().unwrap();
        assert_eq!(heads.iter().map(|h| h["sha"].as_str().unwrap()).collect::<Vec<_>>(), [h1.as_str(), h2.as_str()], "both heads, in order: {o}");
        assert_eq!(heads[0]["at"], "2026-12-09T10:00:00Z");
        assert_eq!(heads[1]["at"], "2026-12-09T11:00:00Z");
        assert_eq!(heads[0]["runs"][0]["run"], 10);
        assert_eq!(heads[0]["runs"][0]["status"], "fail");
        assert_eq!(heads[0]["runs"][0]["failed_jobs"][0]["job"], "ci/test");
        assert!(heads[0]["runs"][0]["failed_jobs"][0]["summary"].as_str().unwrap().contains("step 3"), "{o}");
        assert_eq!(heads[1]["runs"][0]["run"], 11);
        assert_eq!(heads[1]["runs"][0]["status"], "pass");
        let verdicts: Vec<&str> = x["reviews"].as_array().unwrap().iter().map(|r| r["verdict"].as_str().unwrap()).collect();
        assert_eq!(verdicts, ["request", "changes", "request", "approve"], "{o}");
        assert_eq!(x["reviews"][1]["comments"], "1. one: handle it");
        assert_eq!(x["merges"].as_array().unwrap().len(), 1);
        assert_eq!((x["merges"][0]["sha"].as_str(), x["merges"][0]["by"].as_str()), (Some(h2.as_str()), Some("alex")), "{o}");
        assert!(!x["merges"][0]["at"].as_str().unwrap_or("").is_empty());

        // The bead finds the same branch after its ref is gone.
        let by_bead = f.forge.outcome("r", Some("mf-em5"), None).unwrap();
        assert_eq!(by_bead["branches"].as_array().unwrap().len(), 1, "{by_bead}");
        assert_eq!(by_bead["branches"][0]["ref"], b);
    }

    #[test]
    fn since_lists_every_bead_branch_merged_since_then_and_a_bead_only_its_own() {
        let f = fx();
        let a = f.commit("agent/mf-em5-a", Some("main"), "a");
        f.note_on(&a, "refs/heads/agent/mf-em5-a", "pass", 1, "2026-12-09T10:00:00Z");
        f.forge.merge(&f.owner, "r", "agent/mf-em5-a").unwrap();
        let b = f.commit("agent/mf-em6-b", Some(&a), "b");
        f.note_on(&b, "refs/heads/agent/mf-em6-b", "pass", 2, "2026-12-09T11:00:00Z");
        f.forge.merge(&f.owner, "r", "agent/mf-em6-b").unwrap();
        delete_branch(&f, "agent/mf-em5-a");
        delete_branch(&f, "agent/mf-em6-b");

        let now = chrono::Utc::now();
        let yesterday = (now - chrono::Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let tomorrow = (now + chrono::Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let all = f.forge.outcome("r", None, Some(&yesterday)).unwrap();
        let refs: Vec<&str> = all["branches"].as_array().unwrap().iter().map(|b| b["ref"].as_str().unwrap()).collect();
        assert_eq!(refs, ["refs/heads/agent/mf-em5-a", "refs/heads/agent/mf-em6-b"], "{all}");
        assert_eq!(f.forge.outcome("r", None, Some(&tomorrow)).unwrap()["branches"].as_array().unwrap().len(), 0);
        let one = f.forge.outcome("r", Some("mf-em6"), None).unwrap();
        assert_eq!(one["branches"].as_array().unwrap().len(), 1, "{one}");
        assert_eq!(one["branches"][0]["ref"], "refs/heads/agent/mf-em6-b");
    }

    #[test]
    fn a_queue_drop_is_still_there_after_the_newest_fifty_rows_forget_it() {
        let f = fx();
        let head = f.commit("agent/mf-em5-q", Some("main"), "q");
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/mf-em5-q".to_string()]).unwrap();
        crate::merge_queue::step(&f.forge).unwrap();
        let e = crate::merge_queue::load(&f.forge).unwrap().into_iter().find(|e| e.git_ref == "refs/heads/agent/mf-em5-q").unwrap();
        let cand = e.sha.unwrap();
        assert_eq!(cand, head, "one commit on main is its own candidate");
        f.note_on(&cand, "refs/heads/agent/mf-em5-q", "fail", 77, "2999-01-01T00:00:00Z");
        crate::merge_queue::step(&f.forge).unwrap();
        assert_eq!(crate::merge_queue::load(&f.forge).unwrap().into_iter().find(|e| e.git_ref == "refs/heads/agent/mf-em5-q").unwrap().state, "dropped");

        // The queue keeps only the newest 50 finished rows: after pruning, the audit line is all
        // that is left, and it must still say why.
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("DELETE FROM merge_queue", []).unwrap();
        let o = f.forge.outcome("r", Some("agent/mf-em5-q"), None).unwrap();
        let q = branch(&o, "refs/heads/agent/mf-em5-q")["queue"].as_array().unwrap();
        let d = q.iter().find(|q| q["state"] == "dropped").unwrap_or_else(|| panic!("no drop in {o}"));
        assert_eq!(d["candidate"], cand);
        assert!(d["why"].as_str().unwrap().contains("run 77"), "{d}");
        assert_eq!(d["audited"], true);
        assert!(!d["dropped_at"].as_str().unwrap_or("").is_empty());
        let log = f.forge.audit_show("r").unwrap();
        assert!(log.to_string().contains("merge_queue_drop"), "{log}");
    }

    #[test]
    fn reviews_only_in_notes_are_read_before_a_repo_is_migrated() {
        let f = fx();
        let h = f.commit("agent/mf-em5-n", Some("main"), "n");
        f.note_on(&h, "refs/heads/agent/mf-em5-n", "pass", 3, "2026-12-09T10:00:00Z");
        f.git(&["--git-dir", f.bare.to_str().unwrap(), "update-ref", "-d", crate::review::MIGRATED]);
        let rs = vec![
            Review { verdict: "request".into(), actor: "alex".into(), role: Role::Owner, on_behalf_of: None, sha: h.clone(), at: "2026-12-09T10:05:00Z".into(), comments: None },
            Review { verdict: "approve".into(), actor: "alex".into(), role: Role::Owner, on_behalf_of: None, sha: h.clone(), at: "2026-12-09T10:10:00Z".into(), comments: None },
        ];
        crate::git::note_write(&f.bare, crate::forge::REVIEW_NOTES, &h, &serde_json::to_string(&rs).unwrap()).unwrap();
        let o = f.forge.outcome("r", Some("agent/mf-em5-n"), None).unwrap();
        let verdicts: Vec<&str> = branch(&o, "refs/heads/agent/mf-em5-n")["reviews"].as_array().unwrap().iter().map(|r| r["verdict"].as_str().unwrap()).collect();
        assert_eq!(verdicts, ["request", "approve"], "{o}");
    }

    #[test]
    fn a_later_main_commit_that_says_it_reverts_the_merge_is_in_the_outcome_and_main_failed_names_it() {
        let f = fx();
        let base = f.git(&["rev-parse", "main"]);
        let h = f.commit("agent/mf-em5-r", Some("main"), "r");
        f.note_on(&h, "refs/heads/agent/mf-em5-r", "pass", 4, "2026-12-09T10:00:00Z");
        f.forge.merge(&f.owner, "r", "agent/mf-em5-r").unwrap();
        delete_branch(&f, "agent/mf-em5-r");

        // A later main commit reverts the merge; its own run failed, so main is red since before it.
        f.git(&["checkout", "-q", "main"]);
        f.git(&["reset", "-q", "--hard", &h]);
        let w = f.d.path().join("w");
        std::fs::write(w.join("revert"), "revert").unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "Revert the change", "-m", &format!("This reverts commit {h}.")]);
        let red = f.git(&["rev-parse", "HEAD"]);
        f.git(&["--git-dir", f.bare.to_str().unwrap(), "fetch", "-q", "-f", w.to_str().unwrap(), "main:refs/heads/main"]);
        f.note_on(&red, crate::forge::MAIN, "fail", 20, "2026-12-09T11:00:00Z");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::meta_set(&c, "main-red:r", Some(&red)).unwrap();
        crate::store::meta_set(&c, "main-green:r", Some(&base)).unwrap();
        drop(c);

        let o = f.forge.outcome("r", Some("agent/mf-em5-r"), None).unwrap();
        let x = branch(&o, "refs/heads/agent/mf-em5-r");
        let rv = x["reverts"].as_array().unwrap();
        assert_eq!(rv.len(), 1, "{o}");
        assert_eq!((rv[0]["sha"].as_str(), rv[0]["reverts"].as_str()), (Some(red.as_str()), Some(h.as_str())), "{o}");
        assert_eq!(x["main_failed"].as_array().unwrap().len(), 1, "{o}");
        assert_eq!(x["main_failed"][0]["sha"], red);
        assert_eq!(x["main_failed"][0]["named"], "range");
        assert_eq!(x["main_failed"][0]["jobs"][0]["job"], "ci/test");
    }

    #[test]
    fn an_unknown_branch_or_bead_says_so_and_a_bare_since_is_refused() {
        let f = fx();
        assert!(matches!(f.forge.outcome("r", None, None), Err(Error::BadRequest(_))));
        assert!(matches!(f.forge.outcome("r", Some("agent/nope"), None), Err(Error::NotFound(_))));
        assert!(matches!(f.forge.outcome("r", Some("not a bead!"), None), Err(Error::NotFound(_))));
    }
}
