//! A job's start attempts as mf shows them (mf-pg06.17: "why has this job not started?", which
//! only wicket's ledger said): each start of its box that mf-pxkb records in mf.db's
//! `start_attempts`, in `mf ci status`, the head of `mf ci log` and the run page, and a job a CI
//! drain holds, said as paused by whom and until when (mf-zo62).

use serde_json::{json, Value};
use std::path::Path;

/// A run's CI as the API says it, with each job's start attempts (mf-pg06.17: "why has this job
/// not started?", which only wicket's ledger said) and, while a drain holds a job that has no box,
/// who paused CI and until when (mf-zo62), not "queued for room".
pub fn with_starts(root: &Path, local: Option<&str>, repo: &str, ci: &mut Value) {
    let Some(run) = ci["run"].as_u64() else { return };
    let paused = crate::ci_drain::paused();
    for j in ci["jobs"].as_array_mut().into_iter().flatten() {
        let Some(job) = j["job"].as_str().map(str::to_string) else { continue };
        // On GitHub, the box that waits for it there is not the job's (mf-91te).
        if j["github"].is_object() && j["github"]["home"].is_null() {
            continue;
        }
        let attempts = attempts_json(root, repo, run, &job, local);
        if !attempts.is_empty() {
            j["attempts"] = json!(attempts);
        }
        let waiting = matches!(j["status"].as_str(), Some("queued" | "running")) && j["box_started"].is_null();
        let held = paused.as_ref().filter(|_| waiting && crate::ci_drain::holds_run(repo, run));
        if let Some(z) = held {
            j["paused"] = json!({ "by": z.by, "until": z.until.and_then(|u| chrono::DateTime::from_timestamp(u, 0)).map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)), "except": z.through.iter().map(|(r, s)| format!("{r}@{s}")).collect::<Vec<_>>(), "said": z.said });
        }
    }
}

/// A job's start attempts, oldest first, as the API shows them (mf-pg06.17): when, the node, what
/// it came to, how mf learned it, wicket's status, cause and fields, and `said`, in words.
pub fn attempts_json(root: &Path, repo: &str, run: u64, job: &str, local: Option<&str>) -> Vec<Value> {
    let attempts = match crate::store::open(root).and_then(|c| crate::store::start_attempts(&c, repo, run as i64, job)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("mf: reading run {run} {job}'s start attempts: {e:#}");
            return vec![];
        }
    };
    attempts
        .into_iter()
        .map(|a| {
            let fields: Value = a.fields.as_deref().and_then(|f| serde_json::from_str(f).ok()).unwrap_or(Value::Null);
            let at = chrono::DateTime::from_timestamp(a.at, 0).map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
            json!({ "seq": a.seq, "at": at, "node": a.node, "box_run": a.box_run, "came_to": a.came_to, "learned": a.learned, "fetched": a.fetched, "status": a.status, "cause": a.cause, "fields": fields, "said": attempt_said(&a, local) })
        })
        .collect()
}

/// One start attempt in words (mf-pg06.17).
pub fn attempt_said(a: &crate::store::StartAttempt, local: Option<&str>) -> String {
    let words = |raw: &str| crate::ci_line::words::refusal(raw, local);
    let how = match a.learned.as_str() {
        "state" => " (wicket's state, asked)",
        "message" => " (wicket's message)",
        _ => "",
    };
    let cause = a.cause.as_deref().map(words).or_else(|| a.status.clone()).unwrap_or_else(|| "no word why".into());
    match (a.came_to.as_str(), a.fetched) {
        ("no-room", _) => format!("no room: {cause}{how}"),
        ("not-started", _) => format!("not started: {cause}"),
        ("capped", _) => "never fetched its payload: mf stopped waiting for it to start".into(),
        (_, false) => format!("ended before it started: {cause}{how}"),
        (_, true) if a.learned == "status" => "started: ran to its own end".into(),
        (_, true) if a.learned == "deadline" => "started: ran to its timeout".into(),
        (_, true) => format!("started, then ended: {cause}{how}"),
    }
}


/// A commit's run waiting in the spool before it has a number (mf-4xpc: six heads pushed during a
/// drain showed "no CI result yet" while `mf ci run` said "already queued"): its place in line and
/// why it waits, in words. None when the spool doesn't hold it.
pub fn spooled(root: &Path, repo: &str, sha: &str) -> Option<Value> {
    let place = match crate::store::open(root).and_then(|c| crate::store::spool_place(&c, repo, sha)) {
        Ok(p) => p?,
        Err(e) => {
            eprintln!("mf: {repo}@{}: reading its place in the spool: {e:#}", &sha[..12.min(sha.len())]);
            return None;
        }
    };
    let ordinal = |n: usize| match (n % 10, n % 100) {
        (1, x) if x != 11 => format!("{n}st"),
        (2, x) if x != 12 => format!("{n}nd"),
        (3, x) if x != 13 => format!("{n}rd"),
        _ => format!("{n}th"),
    };
    let paused = crate::ci_drain::paused();
    let turn = crate::ci_drain::live_turn();
    let why = if place.claimed {
        "taken by a CI worker: its run is being planned".to_string()
    } else if let Some(z) = paused.as_ref().filter(|_| crate::ci_drain::holds_spooled(repo, sha)) {
        z.said.clone()
    } else if paused.is_some() {
        "let through the drain: waiting for a free CI worker".to_string()
    } else if place.id > turn {
        "held by a drain in turn: commits queued before it run first, then the server restarts".to_string()
    } else if let Some(t) = place.not_before {
        let at = chrono::DateTime::from_timestamp(t, 0).map(|t| t.format("%H:%M:%S UTC").to_string()).unwrap_or_default();
        format!("put back after a restart cut it off: it may go again at {at}")
    } else {
        "waiting for a free CI worker".to_string()
    };
    let said = if place.claimed { why.clone() } else { format!("{} of {} in line: {why}", ordinal(place.place), place.of) };
    Some(json!({ "place": (!place.claimed).then_some(place.place), "of": place.of, "queued_at": place.added, "claimed": place.claimed, "paused": paused.is_some(), "said": said }))
}

#[cfg(test)]
mod tests {
    use crate::hooks::Job;

    #[test]
    fn a_head_waiting_in_the_spool_says_its_place_and_why_not_no_ci() {
        // mf-4xpc: `mf ci run` said "already queued" while status said "no CI result yet".
        let d = tempfile::tempdir().unwrap();
        let c = crate::store::open(d.path()).unwrap();
        for sha in ["a1", "b1"] {
            crate::store::spool_add(&c, &Job { repo: "r".into(), git_ref: format!("refs/heads/agent/{sha}"), sha: sha.into(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None }).unwrap();
        }
        let w = super::spooled(d.path(), "r", "b1").unwrap();
        assert_eq!((w["place"].as_u64(), w["of"].as_u64(), w["claimed"].as_bool()), (Some(2), Some(2), Some(false)), "{w}");
        let said = w["said"].as_str().unwrap();
        // Why depends on the process-wide drain other tests may hold; the place does not.
        assert!(said.starts_with("2nd of 2 in line: "), "{said}");
        assert!(super::spooled(d.path(), "r", "zz").is_none());
        let v = serde_json::json!({ "sha": "b1b1b1b1b1b1b1", "ci": null, "waiting": w });
        let line = crate::client::Client::ci_line(&v);
        assert!(line.starts_with("b1b1b1b1b1b1: queued, not started yet: 2nd of 2 in line: "), "{line}");
        // A rerun's head shows its run before's note, then its place in line (the e2e
        // a_rerun_waiting_for_a_worker_reads_as_queued_not_as_the_last_verdict reads that note).
        let rerun = serde_json::json!({ "sha": "b1b1b1b1b1b1b1", "ci": { "status": "queued", "run": 1, "summary": "waiting for a free CI worker (run 1 before it: fail)" }, "waiting": { "said": "1st of 1 in line: waiting for a free CI worker" } });
        let line = crate::client::Client::ci_line(&rerun);
        assert!(line.contains("(run 1, waiting for a free CI worker (run 1 before it: fail)); 1st of 1 in line: "), "{line}");
    }
}
