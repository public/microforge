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
//! - `refs/notes/ci` keeps only a commit's latest run; earlier runs come from mf.db's CI evidence
//!   tables (`ci_runs`, `ci_job_attempts`, filled as runs happen and from note history). Before
//!   those tables existed, only the latest run of each head is in the answer.
//! - a `main_failed` alert was only ever a message: mf.db's `main-red`/`main-green` meta holds the
//!   current red streak, not every past one. What broke main is decided when main is green again,
//!   by the revert that undid it or the fix that followed, and recorded from mf-7ki in the audit
//!   log (`main_broken_by`): only the merge that record names is charged, and a red streak still
//!   open has no culprit yet, so no merge in its range is.
//! - merge-queue rows are pruned to the newest 50 finished entries. Drops are audited from mf-em5
//!   on (`merge_queue_drop`); drops older than that audit line are not recoverable.

use crate::base::{CiNote, Error, Result, Review, MAIN};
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
    archives: Vec<Value>,
    broke_main: Vec<Value>,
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
pub fn of(root: &Path, repo: &Path, repo_name: &str, queue: Vec<crate::merge_queue::Entry>, target: Option<&str>, since: Option<&str>) -> Result<Value> {
    let since_at = since.map(parse_since).transpose()?;
    if target.is_none() && since_at.is_none() {
        return Err(Error::BadRequest("give a branch or bead, or --since <date> for every bead branch merged since then".into()));
    }
    let main = git::resolve(repo, MAIN)?;
    let crate::audit_map::Log { text: audit_text, warnings: audit_warnings, .. } = crate::audit_map::read(repo)?;
    let audit: Vec<Value> = audit_text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let queue: Vec<crate::merge_queue::Entry> = queue.into_iter().filter(|e| e.repo == repo_name).collect();
    let ci = ci_notes(repo)?;
    let all_reviews = crate::review::if_migrated(repo)?;
    let current = git::branches(repo)?;
    let mut evidence_warnings: Vec<String> = vec![];
    let table_branches = match crate::ci_evidence::history_branches(root, repo_name) {
        Ok(b) => b,
        Err(e) => {
            evidence_warnings.push(format!("CI run history in mf.db could not be read: {e:#}; only the latest runs in CI notes are shown"));
            vec![]
        }
    };
    let evidence_ok = evidence_warnings.is_empty();

    // Every branch any record names: a branch deleted after its push is still here, in its CI
    // note, review, queue row, saved run history or merge audit line.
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
    for r in &table_branches {
        if branch_ref(r) {
            branches.insert(r.clone());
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
        if e.state == "queued"
            && let Some(sha) = &e.sha {
                h.head(sha).at.get_or_insert(e.added.clone());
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
                    "human_only": l["human_only"], "approval": l["approval"], "archived": l["archived"],
                    "seq": l["seq"],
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
            // The green run that ended a red streak named this branch's merge as the one that broke
            // main (mf-7ki): the only merge in the window charged, and the fix it names.
            "main_broken_by" => {
                h.broke_main.push(json!({
                    "sha": l["sha"], "red": l["red"], "run": l["run"], "fix": l["fix"],
                    "how": l["how"], "range": l["range"], "suspects": l["suspects"],
                    "unattributed": l["unattributed"], "at": l["at"], "seq": l["seq"],
                }));
            }
            "archive" => {
                if let Some(m) = h.merges.iter_mut().rev().find(|m| m["sha"] == l["sha"]) {
                    m["archived"] = l["archived"].clone();
                }
            }
            "branch_archived" => {
                if let Some(sha) = l["sha"].as_str() {
                    let head = h.head(sha);
                    if head.at.is_none() {
                        head.at = l["at"].as_str().map(str::to_string);
                    }
                }
                h.archives.push(json!({
                    "sha": l["sha"], "archived": l["archived"], "why": l["why"],
                    "by": l["actor"], "on_behalf_of": l["on_behalf_of"], "role": l["role"],
                    "at": l["at"], "seq": l["seq"], "caller": l["caller"],
                }));
            }
            "branch_restored" => {
                h.archives.push(json!({
                    "restored": true, "sha": l["sha"], "archived": l["archived"],
                    "by": l["actor"], "on_behalf_of": l["on_behalf_of"], "role": l["role"],
                    "at": l["at"], "seq": l["seq"], "caller": l["caller"],
                }));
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
        let notes = git::notes_for(repo, crate::base::REVIEW_NOTES, &shas)?;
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
        h.reviews.sort_by_key(at_key);
        for head in h.heads.values_mut() {
            head.reviews.sort_by_key(at_key);
            sort_runs(&mut head.runs);
        }
        h.queue.sort_by_key(at_key);
        h.merges.sort_by(|a, b| at_key(a).cmp(&at_key(b)).then(a["seq"].as_u64().cmp(&b["seq"].as_u64())));
    }

    // A later main commit whose message reverts one of the branch's commits, or its merge.
    let main_log = match main.as_deref() {
        Some(m) => main_commits(repo, m)?,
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
                for c in commits_between(repo, prev, merge)? {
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
        None => hists.keys().filter(|b| crate::base::issue_of(b).is_some()).cloned().collect(),
        Some(t) => {
            let full = if t.starts_with("refs/heads/") { t.to_string() } else { format!("refs/heads/{t}") };
            if hists.contains_key(&full) || t.starts_with("agent/") || t.starts_with("refs/heads/") {
                if !hists.contains_key(&full) {
                    return Err(Error::NotFound(format!("no branch {t:?} in this repo's history")));
                }
                vec![full]
            } else if is_issue_id(t) {
                hists.keys().filter(|b| crate::base::issue_of(b).as_deref() == Some(t)).cloned().collect()
            } else {
                return Err(Error::NotFound(format!("no branch or bead {t:?}")));
            }
        }
    };
    let wanted: Vec<String> = match &since_at {
        Some(s) => wanted.into_iter().filter(|b| hists[b].merges.iter().any(|m| at_after(m["at"].as_str(), s))).collect(),
        None => wanted,
    };
    if evidence_ok {
        match crate::ci_evidence::history_for_branches(root, repo_name, &wanted) {
            Ok(history) => {
                for tr in history {
                    attach_history(&mut hists, tr);
                }
                for b in &wanted {
                    if let Some(h) = hists.get_mut(b) {
                        for head in h.heads.values_mut() {
                            sort_runs(&mut head.runs);
                        }
                    }
                }
            }
            Err(e) => evidence_warnings.push(format!("CI run history in mf.db could not be read: {e:#}; only the latest runs in CI notes are shown")),
        }
    }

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
            let live_sha = current.iter().find(|(r, _)| r == b).map(|(_, sha)| sha.as_str());
            let archived = crate::archive::archived_info(repo, b)
                .ok()
                .flatten()
                .filter(|a| live_sha != Some(a.current.sha.as_str()))
                .map(|a| crate::archive::info_json(&a, repo_name, b.trim_start_matches("refs/heads/")));
            json!({
                "ref": b, "issue": crate::base::issue_of(b),
                "heads": heads,
                "reviews": h.reviews,
                "queue": h.queue,
                "merges": h.merges,
                "archives": h.archives,
                "archived": archived,
                "main_broken_by": h.broke_main,
                "reverts": h.reverts,
            })
        })
        .collect();
    let mut out = json!({
        "repo": repo_name, "target": target, "since": since, "main": main,
        "branches": branches,
    });
    // A rewrite whose commit map can't be used (mf-eh3u.3): the old ids are shown as they are.
    if !audit_warnings.is_empty() {
        out["audit_warnings"] = json!(audit_warnings);
    }
    if !evidence_warnings.is_empty() {
        out["evidence_warnings"] = json!(evidence_warnings);
    }
    Ok(out)
}

fn ci_notes(repo: &Path) -> Result<Vec<CiNote>> {
    let shas = git::note_list(repo, crate::base::CI_NOTES)?;
    if shas.is_empty() {
        return Ok(vec![]);
    }
    let notes = git::notes_for(repo, crate::base::CI_NOTES, &shas)?;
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
        .map(note_job_json)
        .collect();
    let jobs: Vec<Value> = n.jobs.iter().map(note_job_json).collect();
    let warnings: Vec<Value> = n
        .jobs
        .iter()
        .filter(|j| j.status == "pass")
        .flat_map(|j| j.warnings.iter().map(move |w| json!({ "job": j.job, "kind": w.kind, "test": w.test, "file": w.file, "line": w.line, "retries": w.retries, "count": w.count })))
        .collect();
    json!({
        "run": n.run, "status": n.status, "started": n.started, "duration_s": n.duration_s,
        "waited_s": n.waited_s, "ran_s": n.ran_s,
        "summary": n.summary, "log": n.log, "failed_jobs": failed, "jobs": jobs, "cause": n.cause,
        "warning_count": n.warning_count(), "warnings": warnings, "source": "mf",
    })
}

fn note_job_json(j: &crate::base::JobResult) -> Value {
    json!({
        "job": j.job, "attempt": j.attempt, "status": j.status, "summary": j.summary,
        "run": j.run, "from_run": j.run, "exit_code": crate::ci_evidence::parse_exit(j.summary.as_deref()),
        "cause": j.cause, "queued_at": j.started, "started_at": j.box_started, "ended_at": null,
        "waited_s": j.waited_s, "ran_s": j.ran_s, "duration_s": j.duration_s,
        "node": j.node.as_deref().filter(|s| !s.is_empty()), "link": null,
    })
}

fn history_job_json(j: &crate::ci_evidence::HistoryJob) -> Value {
    json!({
        "job": j.job, "attempt": j.attempt, "status": j.status, "summary": j.summary,
        "run": j.from_run, "from_run": j.from_run,
        "exit_code": j.exit_code, "cause": j.cause,
        "queued_at": j.queued_at, "started_at": j.started_at, "ended_at": j.ended_at,
        "waited_s": j.waited_s, "ran_s": j.ran_s, "duration_s": j.duration_s,
        "node": j.place, "link": j.link,
    })
}

fn table_run_json(r: &crate::ci_evidence::HistoryRun) -> Value {
    let jobs: Vec<Value> = r.jobs.iter().map(history_job_json).collect();
    let failed: Vec<Value> = r.jobs.iter().filter(|j| !matches!(j.status.as_str(), "pass" | "skipped")).map(history_job_json).collect();
    let warnings: Vec<Value> = r.warnings.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
    let workflows: Option<Vec<String>> = r.workflows.as_deref().and_then(|s| serde_json::from_str(s).ok());
    let cause = r.cause.as_ref().map(|c| {
        let mut o = json!({ "cause": c });
        if let Some(k) = r.cause_kind.as_deref() {
            o["kind"] = json!(k);
        }
        if let Some(res) = r.cause_resource.as_deref() {
            o["resource"] = json!(res);
        }
        o
    });
    let mut o = json!({
        "run": r.run, "status": r.status, "queued_at": r.queued_at, "started": r.started_at, "ended_at": r.ended_at,
        "duration_s": r.duration_s, "waited_s": r.waited_s, "ran_s": r.ran_s,
        "summary": r.summary, "log": r.log, "failed_jobs": failed, "jobs": jobs, "cause": cause,
        "warning_count": warnings.len(), "warnings": warnings,
        "workflows": workflows, "trigger": r.trigger, "source": r.source, "link": r.link,
    });
    // Beside `started`, which is GitHub's: when mf first saw an imported run (mf-wtcx).
    if r.source == "github" {
        o["imported_at"] = json!(r.imported_at);
    }
    o
}

fn norm_time(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.is_empty())
}

fn same_started(a: Option<&str>, b: Option<&str>) -> bool {
    norm_time(a) == norm_time(b)
}

fn note_job_matches(item: &Value, j: &crate::ci_evidence::HistoryJob, note_run: Option<u64>) -> bool {
    let Some(name) = item["job"].as_str() else { return false };
    let attempt = item["attempt"].as_u64().unwrap_or(1) as u32;
    let want_run = item["run"].as_u64();
    let actual = j.from_run.or(Some(j.run));
    j.job == name
        && j.attempt == attempt
        && match want_run {
            Some(r) => actual == Some(r),
            None => j.from_run.is_none() || Some(j.run) == note_run,
        }
}

fn find_table_job<'a>(jobs: &'a [crate::ci_evidence::HistoryJob], item: &Value, note_run: Option<u64>) -> Option<(usize, &'a crate::ci_evidence::HistoryJob)> {
    jobs.iter().enumerate().find(|(_, j)| note_job_matches(item, j, note_run))
}

/// Adds what the evidence table knows to a note job without replacing the note's own words: the
/// learned place/node and link win over a note's copy of wicket's first choice, and missing fields
/// are filled from the table.
fn enrich_note_job(item: &mut Value, tj: &crate::ci_evidence::HistoryJob) {
    item["node"] = json!(tj.place);
    item["link"] = json!(tj.link);
    let missing = |v: &Value, k: &str| v.get(k).is_none_or(Value::is_null);
    if missing(item, "from_run") {
        item["from_run"] = json!(tj.from_run);
    }
    for (k, val) in [
        ("queued_at", json!(tj.queued_at)),
        ("started_at", json!(tj.started_at)),
        ("ended_at", json!(tj.ended_at)),
        ("exit_code", json!(tj.exit_code)),
        ("cause", json!(tj.cause)),
        ("summary", json!(tj.summary)),
    ] {
        if missing(item, k) && !val.is_null() {
            item[k] = val;
        }
    }
}

/// Adds one history-table run to its head. For a run the note also has, the note wins (the gate's
/// answer and words); the table only adds missing fields, earlier job attempts, and the learned
/// node/link (place) of each attempt, and earlier runs are added as their own entries.
fn attach_history(hists: &mut BTreeMap<String, Hist>, tr: crate::ci_evidence::HistoryRun) {
    let Some(branch) = tr.git_ref.as_deref() else { return };
    let Some(h) = hists.get_mut(branch) else { return };
    let started = tr.started_at.clone();
    let head = h.head(&tr.commit);
    if head.at.is_none() {
        head.at = started;
    }
    let matched = tr.run.and_then(|run| {
        head.runs.iter().position(|r| r["source"] == tr.source && r["run"].as_u64() == Some(run) && same_started(r["started"].as_str(), tr.started_at.as_deref()))
    });
    if let Some(i) = matched {
        let note_run = &mut head.runs[i];
        let table_run = table_run_json(&tr);
        if let Some(jobs) = note_run.get_mut("jobs").and_then(Value::as_array_mut) {
            let mut from_note = std::mem::take(jobs);
            let mut merged = Vec::with_capacity(from_note.len().max(tr.jobs.len()));
            // Table order is job, attempt, id: earlier attempts come before later ones.
            for tj in &tr.jobs {
                if let Some(pos) = from_note.iter().position(|item| note_job_matches(item, tj, tr.run)) {
                    let mut item = from_note.remove(pos);
                    enrich_note_job(&mut item, tj);
                    merged.push(item);
                } else {
                    merged.push(history_job_json(tj));
                }
            }
            // A note job the table has no row for (a hole) still stays.
            merged.append(&mut from_note);
            *jobs = merged;
        }
        if let Some(failed) = note_run.get_mut("failed_jobs").and_then(Value::as_array_mut) {
            for item in failed.iter_mut() {
                if let Some((_, tj)) = find_table_job(&tr.jobs, item, tr.run) {
                    enrich_note_job(item, tj);
                }
            }
        }
        for key in ["run", "status", "started", "duration_s", "waited_s", "ran_s", "summary", "log", "cause", "queued_at", "ended_at", "trigger", "workflows", "source", "link"] {
            let missing = note_run.get(key).is_none_or(Value::is_null);
            if missing && let Some(v) = table_run.get(key).cloned() {
                note_run[key] = v;
            }
        }
    } else {
        head.runs.push(table_run_json(&tr));
    }
}

fn sort_runs(runs: &mut [Value]) {
    runs.sort_by(|a, b| match (a["started"].as_str().filter(|s| !s.is_empty()), b["started"].as_str().filter(|s| !s.is_empty())) {
        (Some(x), Some(y)) => x.cmp(y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }.then(a["run"].as_u64().cmp(&b["run"].as_u64())));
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
    crate::base::issue_of(&format!("refs/heads/agent/{s}-x")).as_deref() == Some(s)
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
pub(crate) fn revert_targets(message: &str) -> Vec<String> {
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
mod tests;
