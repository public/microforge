//! mf wakes agents instead of their polling `mf wait` (mf-7b2.4): on each branch's CI result,
//! review verdict and merge, mf tells the branch's owner (whoever pushed it last), wherever that
//! principal can be reached.
//!
//! A principal (an actor: an agent's name or a person) may be known to other providers by other
//! identities, linked with `mf identity add <actor> <provider> <subject>`. One provider delivers
//! today: `wicket`, whose subject is the agent's principal (`spiffe://…/z/<zone>/a/<agent>`). When
//! mf runs in a wicket box it sends that principal a wicket message through its gateway (the
//! `send_message` tool), which wakes a hibernated agent. Outside wicket, or for an owner with no
//! wicket identity, nothing is sent.
//!
//! Each message's body is a flat JSON object: `kind` (`ci`, `ci_finished`, `review`, `merged`,
//! `review_requested` or `behind_main`), `repo`, `branch`, `issue`, `work` (`<repo>#<issue>`),
//! `sha`, and per kind `status`, `summary` and `run` (ci), `status` and failing `jobs`
//! (ci_finished), `verdict` and `by` (review), `by` (merged). Only branches naming an issue
//! (`agent/<issue>-…`) are told; a review request (mf-wbi.3) also tells the branch's own reviewer session (mf-dlf.8), and
//! a branch head's CI result (mf-wbi.3) and a changes-requested verdict (mf-wbi.2) go to the
//! branch's owner (the latest review request's agent, else the issue's assignee, else its last
//! pusher) with the verdict's first lines and `mf review show <branch>`.
//!
//! An approved branch that main moves past and that now conflicts also tells its owner
//! (mf-wbi.2), once per main move, naming conflicting files: kind `behind_main`, with `sha`, `main`,
//! `behind`, `conflicts`, `needs` and `mf status <branch>`. A branch only behind main is rebased by
//! the queue, so it is not messaged here. mf.db remembers each (branch, head, main), so polls and
//! restarts do not repeat it, while a new main commit does. A queued or review-waiting branch hears
//! the same notice, with `queued` and `caused_by` (the merge), only when a merge makes it conflict
//! on new files (mf-agda), so it rebases before the queue reaches it.
//!
//! main has no owner: when a run on main fails, mf tells everyone whose change could have done it,
//! the owner and queuer of each branch merged since main was last green, and the repo's
//! `main_watchers` (`.mf/config.toml`): kind `main_failed`, with `repo`, `sha`, `run`, `status`,
//! `summary`, the failed `jobs` (each `job` and `summary`), `last_green`, the `range` (each main
//! commit's `sha`, `branch`, `owner` and `queued_by`) and, when the repo files main's failures,
//! their Beads `issues`. Once per red streak each (a new failing commit's own people each time);
//! `main_green` to all of them when it recovers.
//!
//! A review request (mf-a2w) tells the branch's own reviewer (mf-dlf.8): kind `review_requested`,
//! with `repo`, `branch`, `issue`, `sha`, the head's `ci` state and `requested_at`, to the session
//! that gave the branch's first verdict (mf-dlf.7). No standing reviewer is woken: the repo's
//! `reviewers` (`.mf/config.toml`) say whose verdict counts, and a request before any verdict
//! tells no one (the developer who spawned the reviewer hands it the branch).
//!
//! When a repo's queue drops several candidates in a row on one failure line (mf-7iv), its
//! `main_watchers` hear kind `queue_stuck`, with `repo`, the first `line`, `drops`, `runs` and
//! `candidates`, as a red main's watchers do. The owner hears the same through notify.toml.
//!
//! When GitHub's main stays behind mf's for over 15 minutes (mf-eh3u.5, `.mf/github.toml`
//! `push_main`), the `main_watchers` hear kind `github_main_behind` once, with `github`, `sha`,
//! `pushed`, `since` and the last push's `error`; and `github_main_caught_up` once it is pushed.
//!
//! A GitHub Actions run mf did not start that failed on main, or of a schedule, tells the
//! `main_watchers` once (mf-wtcx, `ci_github::import`): kind `github_import_failed`, with `repo`,
//! `branch`, `sha`, `run`, `status`, the failed `jobs`, `scheduled` and the run's `link`.
//!
//! mf's own trouble (a backup that failed, mf-5y9) has no repo to say who hears of it: `[wake]
//! owners` in mf.toml names the actors (`tell_owner`).
//!
//! Best effort, off the request path: a message that fails is logged.
//!
//! Notices nobody has to act on while asleep skip a recipient wicket reports as `hibernated`,
//! logging the skip: an approval that queued the branch or queued it when green, `merged` when
//! `.mf/notices.toml` on main sets `quiet_merged_hibernated`, `queue_failed_nearby`, and
//! `batch_failed`. A failed lookup is tried once more, then sends with its cause logged; every
//! quiet notice sent logs why (agent state or not listed), one line per receiver. `behind_main`,
//! `queue_dropped`, review changes and queued status still wake a hibernated agent.
//!
//! A message is not history, though: mf.db keeps only the current red streak, and the conclusion
//! that a change broke main is what `mf outcome` needs afterwards (mf-7ki). So the green run that
//! ends a red streak records in the repo's audit log (`main_broken_by`) which merge broke main and
//! what fixed it: a revert names its target, a fix-forward with one merge since the last green is
//! that merge's, and with several mf says it can't tell, naming the suspects (record_broken). That
//! record is kept even where mf can message nobody; only the messages need a gateway.

use crate::config::{Principal, Role, Root};
use std::time::Duration;

pub(crate) mod coordinator;

/// The provider whose identities mf can message.
pub const WICKET: &str = "wicket";

/// The gateway to send through: mf's own (it runs in a wicket box), or `[wake] gateway` in
/// mf.toml (tests, and an mf beside a gateway it reaches some other way).
fn gateway(root: &Root) -> Option<String> {
    gateway_for_root(root)
}

fn gateway_for_root(root: &crate::config::Root) -> Option<String> {
    let configured = crate::config::serve::optional_section(&root.config, "wake").ok().flatten().and_then(|v| v.get("gateway").and_then(|g| g.as_str()).map(str::to_string));
    configured.or_else(|| crate::ci_settings::gateway(root))
}

/// `[wake]` in mf.toml: where mf's own messages come from (a repo's, such as a red main's, are its
/// `.mf/config.toml`'s; mf's own trouble has no repo to name them).
fn wake_config(root: &crate::config::Root) -> toml::Value {
    crate::config::serve::optional_section(&root.config, "wake").ok().flatten().unwrap_or(toml::Value::Table(Default::default()))
}

/// The actors named in mf.toml's `[wake] owners`: people mf tells of its own trouble and of a
/// branch that needs their passkey (mf-wbi.4).
fn owner_names(root: &crate::config::Root) -> Vec<String> {
    wake_config(root).get("owners").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|o| o.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

/// Who mf tells of its own trouble: `[wake] owners`, actors whose wicket identity is linked (mf
/// identity add). With none mf only logs.
fn owners(root: &crate::config::Root) -> Vec<String> {
    let named = owner_names(root);
    if named.is_empty() {
        return vec![];
    }
    let Ok(c) = crate::store::open(&root.dir) else { return vec![] };
    let mut to: Vec<String> = named.iter().filter_map(|a| crate::store::identity(&c, a, WICKET).ok().flatten()).collect();
    to.sort();
    to.dedup();
    to
}

/// Tells the owner (`[wake] owners`) what went wrong inside mf itself: a backup that failed, a
/// restart that was no deploy. There is no repo, owner or branch to work them out from, so mf.toml
/// names them; best effort, off the caller's thread, like a red main's messages. Says whether it
/// had anyone to tell (no gateway, or no owner with a linked identity: nobody), so a caller that
/// remembers when it last told its owner knows when that was.
pub fn tell_owner(root: &crate::config::Root, kind: &str, body: serde_json::Value) -> bool {
    match owner_inboxes(root) {
        Ok((gateway, to)) => {
            send_each(&gateway, kind, to.into_iter().map(|t| (t, body.clone())).collect());
            true
        }
        Err(why) => {
            eprintln!("mf: nobody to tell {kind}: {why}");
            false
        }
    }
}

/// The gateway and the owners `tell_owner` sends to, or why it can tell nobody.
pub fn owner_inboxes(root: &crate::config::Root) -> Result<(String, Vec<String>), &'static str> {
    let gateway = gateway_for_root(root).ok_or("mf has no wicket gateway")?;
    let to = owners(root);
    if to.is_empty() {
        return Err("mf.toml has no [wake] owners with a linked identity");
    }
    Ok((gateway, to))
}

/// What `tell_person` could do.
#[derive(Debug, PartialEq, Eq)]
pub enum Told {
    Sent,
    /// mf has no wicket gateway (`[wake] gateway`): nobody can be told anything.
    NoGateway,
    /// The person has no linked wicket identity.
    NoInbox,
}

/// Tells one person (their linked wicket identity) something about their own tokens (mf-hz1.6),
/// as `tell_owner` tells `[wake] owners`. Best effort; says whether there was anyone to tell.
pub fn tell_person(root: &crate::config::Root, user: &str, kind: &str, body: serde_json::Value) -> Told {
    let Some(gateway) = gateway_for_root(root) else { return Told::NoGateway };
    let to = crate::store::open(&root.dir).ok().and_then(|c| crate::store::identity(&c, user, WICKET).ok().flatten());
    let Some(to) = to else {
        eprintln!("mf: nobody to tell {kind}: {user} has no linked wicket identity (mf identity add)");
        return Told::NoInbox;
    };
    send_each(&gateway, kind, vec![(to, body)]);
    Told::Sent
}

/// The automatic reviewer's result was inconclusive or superseded. Route like a review
/// response, including branches without a Beads issue.
pub(crate) fn automatic_review_notice(root: &Root, repo: &str, full_ref: &str, sha: &str, note: &str, comments: Option<&str>) {
    let Some(gateway) = gateway(root) else { return };
    let Ok(c) = crate::store::open(&root.dir) else { return };
    let issue = crate::base::issue_of(full_ref);
    let mut targets: Vec<_> = route_of(root, &c, repo, full_ref, issue.as_deref()).map(|(_, to)| to).into_iter().collect();
    // When attempts run out, also tell main watchers, but not twice to the requester's inbox.
    if comments.is_none() && let Ok(path) = crate::base::repo(root, repo) {
        for watcher in crate::repoconf::RepoConfig::load_or_default(&path).main_watchers {
            if let Ok(Some(to)) = crate::store::identity(&c, &watcher, WICKET)
                && !targets.iter().any(|t| split_target(t).0 == to)
            {
                targets.push(to);
            }
        }
    }
    let body = serde_json::json!({"kind":"auto_review", "repo":repo, "branch":full_ref.trim_start_matches("refs/heads/"),
        "issue":issue, "sha":sha, "note":note, "comments":comments});
    send_each(&gateway, "automatic review", targets.into_iter().map(|to| (to, body.clone())).collect());
}

pub fn event(root: &Root, kind: &str, repo: &str, full_ref: &str, sha: &str, fields: serde_json::Value) {
    event_with(root, kind, repo, full_ref, sha, fields, false);
}

/// A notice nobody has to act on if its recipient is asleep: a hibernated agent is skipped and the
/// skip logged; awake, unknown or a failed lookup gets the notice as before.
pub fn event_quiet(root: &Root, kind: &str, repo: &str, full_ref: &str, sha: &str, fields: serde_json::Value) {
    event_with(root, kind, repo, full_ref, sha, fields, true);
}

fn event_with(root: &Root, kind: &str, repo: &str, full_ref: &str, sha: &str, fields: serde_json::Value, quiet: bool) {
    let Some(issue) = crate::base::issue_of(full_ref) else { return };
    let Some(gateway) = gateway(root) else { return };
    let to = crate::store::open(&root.dir).ok().and_then(|c| {
        recorded_to(root, &c, repo, full_ref).or_else(|| {
            let owner = crate::store::branch_owner(&c, repo, full_ref).ok().flatten()?;
            crate::store::identity(&c, &owner, WICKET).ok().flatten()
        })
    });
    let Some(to) = to else { return };
    let mut body = serde_json::json!({
        "kind": kind, "repo": repo, "branch": full_ref.trim_start_matches("refs/heads/"), "issue": issue,
        "work": format!("{repo}#{issue}"), "sha": sha,
    });
    if let (Some(e), Some(f)) = (body.as_object_mut(), fields.as_object()) {
        for (k, v) in f {
            e.insert(k.clone(), v.clone());
        }
    }
    let what = format!("{kind} on {} for {to}", body["branch"].as_str().unwrap_or("?"));
    if quiet {
        send_each_quiet(&gateway, &what, vec![(to, body)]);
    } else {
        send_each(&gateway, &what, vec![(to, body)]);
    }
}

/// A merge landed (mf-dlf.2): tell the branch's owner (mf-wbi.1's owner rule: the agent in the
/// latest review request, else the issue's assignee in Beads, else the last pusher) through wicket,
/// with the branch, its commit and what to do next. Best effort, off the merge's thread.
pub fn merged(root: &Root, repo: &str, full_ref: &str, sha: &str, by: &str, previous_main: Option<&str>) {
    let Some(gateway) = gateway(root) else { return };
    let (root, repo, full_ref, sha, by, previous_main) = (root.clone(), repo.to_string(), full_ref.to_string(), sha.to_string(), by.to_string(), previous_main.map(str::to_string));
    std::thread::spawn(move || {
        let Some(issue) = crate::issues::merge_issue(&root, &repo, &full_ref, &sha, previous_main.as_deref()) else { return };
        let Ok(c) = crate::store::open(&root.dir) else { return };
        let Some((owner, to)) = route_of(&root, &c, &repo, &full_ref, Some(&issue)) else { return };
        let branch = full_ref.trim_start_matches("refs/heads/");
        let message = format!("merged: {branch} at {sha}; take your next bead");
        let body = serde_json::json!({
            "kind": "merged", "repo": repo, "branch": branch, "issue": issue,
            "work": format!("{repo}#{issue}"), "sha": sha, "by": by, "owner": owner,
            "message": message, "next": "take your next bead",
        });
        let quiet = crate::base::repo(&root, &repo).is_ok_and(|r| crate::repoconf::Notices::quiet_merged_hibernated(&r));
        if quiet {
            send_each_quiet(&gateway, &format!("merged on {branch}"), vec![(to, body)]);
        } else {
            send_each(&gateway, &format!("merged on {branch}"), vec![(to, body)]);
        }
    });
}

/// A message's recipient with a session: `<spiffe id>#<session>` (a spiffe id has no `#`).
const SESSION_SEP: char = '#';

/// `to` split into the recipient and its session, if it names one.
fn split_target(to: &str) -> (&str, Option<&str>) {
    match to.split_once(SESSION_SEP) {
        Some((t, s)) => (t, Some(s)),
        None => (to, None),
    }
}

/// The `send_message` arguments for `to` (which may carry a session) and `body`.
fn send_args(to: &str, body: &serde_json::Value) -> serde_json::Value {
    let (t, session) = split_target(to);
    match session {
        // `if_gone: agent`: a finished session's notice goes to its agent instead (wicket's slice D).
        Some(s) => serde_json::json!({ "to": t, "body": body, "session": s, "if_gone": "agent" }),
        None => serde_json::json!({ "to": t, "body": body }),
    }
}

/// One attempt of wicket's `principals` tool: each principal it lists, by id, with its state.
/// Err when the call or answer can't be read.
fn principal_states_once(gateway: &str) -> std::result::Result<std::collections::HashMap<String, String>, String> {
    let said = crate::ci_spawn::call(gateway, "principals", serde_json::json!({}), Duration::from_secs(5)).map_err(|e| format!("{e:#}"))?;
    let v: serde_json::Value = serde_json::from_str(&said).map_err(|e| format!("its answer isn't JSON: {e}"))?;
    let rows = v.get("principals").and_then(|p| p.as_array()).ok_or_else(|| "its answer has no principals list".to_string())?;
    Ok(rows
        .iter()
        .filter_map(|p| Some((p.get("id")?.as_str()?.to_string(), p.get("state")?.as_str()?.to_string())))
        .collect())
}

/// `principals_once`, with exactly one more try after a failed call or unreadable answer; a clear
/// answer (including an empty list) is never asked again. Every quiet-notice lookup goes through
/// here, so they all share the retry and the cause in their log line.
fn principal_states(gateway: &str) -> std::result::Result<std::collections::HashMap<String, String>, String> {
    match principal_states_once(gateway) {
        Ok(states) => Ok(states),
        Err(first) => principal_states_once(gateway).map_err(|second| format!("{first}; tried once more: {second}")),
    }
}

/// What wicket says about one recipient's agent, from a `principals` answer.
enum AgentLookup {
    Hibernated,
    State(String),
    NotListed,
    Failed(String),
}

fn agent_lookup(states: &std::result::Result<std::collections::HashMap<String, String>, String>, to: &str) -> AgentLookup {
    let states = match states {
        Ok(s) => s,
        Err(e) => return AgentLookup::Failed(e.clone()),
    };
    let (agent, _) = split_target(to);
    match states.get(agent) {
        Some(s) if s == "hibernated" => AgentLookup::Hibernated,
        Some(s) => AgentLookup::State(s.clone()),
        None => AgentLookup::NotListed,
    }
}

/// Logs a skipped notice as one line (and keeps it for the tests to check).
fn log_skipped(line: &str) {
    eprintln!("{line}");
    #[cfg(test)]
    tests::record_skipped(line);
}

/// Logs why a quiet notice went out to a recipient (and keeps it for the tests): one short line,
/// whether the lookup worked or failed.
fn log_sending(line: &str) {
    eprintln!("{line}");
    #[cfg(test)]
    tests::record_sending(line);
}

fn log_sending_for(kind: &str, branch: &str, to: &str, why: &str) {
    log_sending(&format!("mf: sending {kind} on {branch} for {to}: {why}"));
}

/// Drops recipients wicket reports as hibernated, logging one skip line each; the others stay,
/// each with one line saying why (agent state, not listed, or the failed lookup's cause). One
/// `principals` lookup (with its one retry) answers for every recipient; a failed lookup sends
/// everyone as before.
fn filter_hibernated(gateway: &str, to: Vec<(String, serde_json::Value)>) -> Vec<(String, serde_json::Value)> {
    if to.is_empty() {
        return to;
    }
    let states = principal_states(gateway);
    let mut keep = Vec::with_capacity(to.len());
    for (t, b) in to {
        let kind = b["kind"].as_str().unwrap_or("notice");
        let branch = b["branch"].as_str().unwrap_or("?");
        match agent_lookup(&states, &t) {
            AgentLookup::Hibernated => log_skipped(&format!("mf: skipped {kind} on {branch} for {t}: agent hibernated")),
            AgentLookup::State(s) => {
                log_sending_for(kind, branch, &t, &format!("agent state {s}"));
                keep.push((t, b));
            }
            AgentLookup::NotListed => {
                log_sending_for(kind, branch, &t, "agent not listed by wicket");
                keep.push((t, b));
            }
            AgentLookup::Failed(e) => {
                log_sending_for(kind, branch, &t, &format!("couldn't check wicket's principals ({e})"));
                keep.push((t, b));
            }
        }
    }
    keep
}

/// Whether notices go to the session that asked for them: `[wake] sessions = true`, once every
/// wicket node speaks protocol 51 and `send_message` takes `session` and `if_gone` (mf-dlf.7).
fn sessions_on(root: &Root) -> bool {
    wake_config(root).get("sessions").and_then(|v| v.as_bool()).unwrap_or(false)
}

/// Who to tell for a branch and the owner's name for the message (mf-dlf.7): the caller wicket
/// verified on the branch's last review request, else on its last push (their agent, and their
/// session when `[wake] sessions` is on), else `owner_of`'s rules with the owner's linked identity.
pub(crate) fn route_of(root: &Root, c: &rusqlite::Connection, repo: &str, full_ref: &str, issue: Option<&str>) -> Option<(String, String)> {
    if let Some(to) = recorded_to(root, c, repo, full_ref) {
        let owner = owner_of(root, c, repo, full_ref, issue).unwrap_or_else(|| split_target(&to).0.to_string());
        return Some((owner, to));
    }
    let owner = owner_of(root, c, repo, full_ref, issue)?;
    let to = crate::store::identity(c, &owner, WICKET).ok().flatten()?;
    Some((owner, to))
}

/// The recipient of the caller wicket verified on the branch's last review request, else its last
/// push: the agent, with its session when `[wake] sessions` is on.
fn recorded_to(root: &Root, c: &rusqlite::Connection, repo: &str, full_ref: &str) -> Option<String> {
    recorded_role_to(root, c, repo, full_ref, "requester").or_else(|| recorded_role_to(root, c, repo, full_ref, "pusher"))
}

/// The recipient of the caller recorded for the branch in `role`.
fn recorded_role_to(root: &Root, c: &rusqlite::Connection, repo: &str, full_ref: &str, role: &str) -> Option<String> {
    crate::store::branch_caller(c, repo, full_ref, role).ok().flatten().map(|(principal, session)| match session {
        Some(s) if sessions_on(root) => format!("{principal}{SESSION_SEP}{s}"),
        _ => principal,
    })
}

/// Who a branch's owner is for mf-wbi.1's notices and these (mf-wbi.2): the agent in the branch's
/// latest review request, else the issue's assignee in Beads, else whoever pushed it last. The
/// first of those that has a wicket identity wins: agents that share a token (mf's pi and Sonnet
/// devs all request review as `mf-dev`) are not live agents, so a notice to one would be dropped
/// while the bead's assignee, who is, never hears (2026-12-17). With none reachable, the first
/// named, so a report can still say who it is.
pub(crate) fn owner_of(root: &Root, c: &rusqlite::Connection, repo: &str, full_ref: &str, issue: Option<&str>) -> Option<String> {
    let from_review = crate::base::repo(root, repo)
        .ok()
        .and_then(|r| crate::review::of_branch(&r, full_ref).ok().flatten())
        .and_then(|(_, _, d)| d.verdicts.iter().rev().find(|v| v.verdict == "request").map(|v| v.actor.clone()));
    let reachable = |a: &String| crate::store::identity(c, a, WICKET).ok().flatten().is_some();
    if let Some(a) = from_review.as_ref().filter(|a| reachable(a)) {
        return Some(a.clone());
    }
    let assignee = issue.and_then(|id| {
        let v = crate::issues::try_issue(root, repo, id).ok().flatten()?;
        v["assignee"].as_str().filter(|a| !a.is_empty()).map(str::to_string)
    });
    if let Some(a) = assignee.as_ref().filter(|a| reachable(a)) {
        return Some(a.clone());
    }
    let pusher = crate::store::branch_owner(c, repo, full_ref).ok().flatten();
    if let Some(a) = pusher.as_ref().filter(|a| reachable(a)) {
        return Some(a.clone());
    }
    let first = from_review.or(assignee).or(pusher);
    if let Some(a) = &first {
        eprintln!("mf: {repo}: {full_ref}'s owner {a} has no wicket identity (mf identity add {a} wicket <spiffe id>): its notices go nowhere");
    }
    first
}

/// A message's first lines and characters, and whether anything was left out (mf-wbi.2): enough of
/// a verdict to act on without flooding a wicket message, and the command to read all of it.
fn first_lines(text: &str, max_lines: usize, max_chars: usize) -> (String, bool) {
    let mut out = String::new();
    let mut lines = 0usize;
    let mut chars = 0usize;
    for line in text.lines() {
        if lines >= max_lines {
            break;
        }
        let sep = usize::from(lines > 0);
        let n = line.chars().count();
        if chars + sep + n > max_chars {
            if chars + sep < max_chars {
                if sep == 1 {
                    out.push('\n');
                }
                out.extend(line.chars().take(max_chars - chars - sep));
            }
            return (out, true);
        }
        if sep == 1 {
            out.push('\n');
        }
        out.push_str(line);
        chars += sep + n;
        lines += 1;
    }
    let total_lines = text.lines().count();
    (out, total_lines > lines)
}

/// A changes-requested verdict (mf-wbi.2): tell the branch's owner (mf-wbi.1's owner rule) through
/// wicket, with the verdict's first lines and the command to read the rest. Best effort, off the
/// request's thread.
pub fn review_changes(root: &Root, repo: &str, full_ref: &str, sha: &str, by: &str, comments: &str) {
    let Some(gateway) = gateway(root) else { return };
    let (root, repo, full_ref, sha, by, comments) = (root.clone(), repo.to_string(), full_ref.to_string(), sha.to_string(), by.to_string(), comments.to_string());
    std::thread::spawn(move || {
        let Ok(c) = crate::store::open(&root.dir) else { return };
        let issue = crate::base::issue_of(&full_ref);
        let Some((owner, to)) = route_of(&root, &c, &repo, &full_ref, issue.as_deref()) else { return };
        let branch = full_ref.trim_start_matches("refs/heads/");
        let (text, truncated) = first_lines(&comments, 12, 2000);
        let read = format!("mf review show {branch}");
        let body = serde_json::json!({
            "kind": "review", "repo": repo, "branch": branch, "issue": issue,
            "work": issue.as_ref().map(|i| format!("{repo}#{i}")), "sha": sha,
            "verdict": "changes", "by": by, "comments": text, "truncated": truncated,
            "read": read, "owner": owner, "told": [{ "actor": owner, "as": "owner" }], "you": "owner",
        });
        send_each(&gateway, &format!("review changes on {branch}"), vec![(to, body)]);
    });
}

/// main moved (mf-wbi.2): an approved branch it now moves past with conflicts can no longer merge
/// as is. Tell each such branch's owner once per main move, naming conflicting files. A branch
/// only behind main is rebased by the queue, so it is not messaged here.
///
/// A queued branch, or one waiting for review (mf-agda, Alex 2026-12-21: wicket's wk-1hknd.2 and
/// wk-8q46x.3 were dropped for conflicts only at their turn), hears at once when a merge makes it
/// conflict, so it rebases while it is still back in the queue: the same `behind_main` notice, with
/// `queued` and `caused_by` (the merged branch and the commit main moved to). Only on the change to
/// conflicting: once per new set of files for its head, nothing while it stays conflicting on the
/// same files (whatever else merges), and nothing for one that already conflicted on them before
/// this merge. mf.db keeps the files last told, and forgets them once the branch merges cleanly.
///
/// Best effort, off the merge's thread; mf.db remembers what was told only after queuing the
/// message for send, so polls and restarts do not repeat it, and an owner not linked yet is retried.
pub fn main_moved(root: &Root, repo: &str, main: &str, previous_main: Option<&str>, merged_ref: Option<&str>) {
    let Some(gateway) = gateway(root) else { return };
    let (root, repo, main, previous_main, merged_ref) = (root.clone(), repo.to_string(), main.to_string(), previous_main.map(str::to_string), merged_ref.map(str::to_string));
    std::thread::spawn(move || main_moved_now(&root, &gateway, &repo, &main, previous_main.as_deref(), merged_ref.as_deref()));
}

/// What [`main_moved`]'s thread does. Two overlapping calls for the same main move must tell an
/// owner once (mf-msr9): the (repo, ref, head, main) mark is claimed in one statement before the
/// message is queued, so only the call that inserted it sends.
fn main_moved_now(root: &Root, gateway: &str, repo: &str, main: &str, previous_main: Option<&str>, merged_ref: Option<&str>) {
    let (repo, main) = (repo.to_string(), main.to_string());
    {
        let Ok(repo_dir) = crate::base::repo(root, &repo) else { return };
        let Ok(branches) = crate::git::branches_not_merged(&repo_dir, &main) else { return };
        if branches.is_empty() {
            return;
        }
        let Ok(c) = crate::store::open(&root.dir) else { return };
        let queued = crate::merge_queue::queued_refs(root, &repo);
        let stored = crate::review::by_commit(&repo_dir).ok().flatten();
        let now = chrono::Utc::now().timestamp();
        let merged_branch = merged_ref.map(|r| r.trim_start_matches("refs/heads/").to_string());
        let caused_by = serde_json::json!({ "branch": merged_branch, "sha": main });
        let mut out = vec![];
        let mut told: Vec<(String, String, Option<String>)> = vec![];
        for (full_ref, head) in branches {
            if full_ref == crate::base::MAIN {
                continue;
            }
            let reviews = crate::review::reviews_for_head(&repo_dir, &full_ref, &head, Some(&main))
                .ok()
                .flatten()
                .unwrap_or_else(|| match &stored {
                    Some(m) => m.get(&head).cloned().unwrap_or_default(),
                    None => crate::reviews::Reviews::verdicts(&crate::reviews::RepoReviews::new(&repo_dir), &head).unwrap_or_default(),
                });
            let is_queued = queued.contains(&full_ref);
            // Queued, or waiting for review: told on the change to conflicting (mf-agda).
            let on_change = is_queued || review_waiting(&reviews);
            if !on_change && !crate::base::approved(&reviews, &head) {
                continue;
            }
            let Ok(state) = crate::git::merge_state(&repo_dir, &main, &head) else { continue };
            if state.conflicts.is_empty() {
                if on_change && let Err(e) = crate::store::set_conflict_told(&c, &repo, &full_ref, &head, None, now) {
                    eprintln!("mf: {repo}: forgetting {full_ref}'s conflict: {e:#}");
                }
                continue;
            }
            let files = state.conflicts.join("\n");
            let tell = if on_change {
                conflict_is_new(&c, &repo, &repo_dir, &full_ref, &head, previous_main, &state.conflicts, now)
            } else {
                !crate::store::behind_main_told(&c, &repo, &full_ref, &head, &main).unwrap_or(true)
            };
            if !tell {
                continue;
            }
            let issue = crate::base::issue_of(&full_ref);
            let Some((owner, to)) = route_of(root, &c, &repo, &full_ref, issue.as_deref()) else { continue };
            #[cfg(test)]
            before_claim(&main);
            // An unlinked owner has no route yet and leaves the mark free; a linked one is claimed.
            let claimed = if on_change {
                crate::store::claim_conflict_told(&c, &repo, &full_ref, &head, &files, now)
            } else {
                crate::store::claim_behind_main(&c, &repo, &full_ref, &head, &main, now)
            };
            if !claimed.unwrap_or(false) {
                continue;
            }
            #[cfg(test)]
            CLAIMED.lock().unwrap().push((main.clone(), full_ref.clone()));
            let branch = full_ref.trim_start_matches("refs/heads/");
            let main12 = &main[..12.min(main.len())];
            let by = merged_branch.as_deref().map(|b| format!(" (the merge of {b})")).unwrap_or_default();
            let then = if is_queued { "rebase or merge main and push now, or the queue drops it at its turn" } else { "it can no longer merge as is" };
            let why = format!("main moved to {main12}{by}; {branch} conflicts with it in {}: {then}", state.conflicts.join(", "));
            let body = serde_json::json!({
                "kind": "behind_main", "repo": repo, "branch": branch, "issue": issue,
                "work": issue.as_ref().map(|i| format!("{repo}#{i}")), "sha": head, "head": head,
                "main": main, "previous_main": previous_main, "behind": state.behind,
                "conflicts": state.conflicts, "needs": "conflicts", "queued": is_queued, "caused_by": caused_by,
                "why": why, "read": format!("mf status {branch}"),
                "owner": owner, "told": [{ "actor": owner, "as": "owner" }], "you": "owner",
            });
            out.push((to, body));
            told.push((full_ref, head, on_change.then_some(files)));
        }
        if out.is_empty() {
            return;
        }
        send_each(gateway, "behind_main", out);
        for (full_ref, head, files) in told {
            let marked = match files {
                Some(f) => crate::store::set_conflict_told(&c, &repo, &full_ref, &head, Some(&f), now),
                None => crate::store::mark_behind_main_seen(&c, &repo, &full_ref, &head, &main, now),
            };
            if let Err(e) = marked {
                eprintln!("mf: {repo}: recording that {full_ref}'s owner was told of its conflict: {e:#}");
            }
        }
    }
}

#[cfg(test)]
type BeforeClaim = Box<dyn Fn(&str) + Send + Sync>;
#[cfg(test)]
static BEFORE_CLAIM: std::sync::Mutex<Option<std::sync::Arc<BeforeClaim>>> = std::sync::Mutex::new(None);
/// The (main, ref) of each told mark a call claimed (mf-msr9's test counts them).
#[cfg(test)]
static CLAIMED: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
/// Test hook: between a call's check and its claim of the told mark (mf-msr9).
#[cfg(test)]
fn before_claim(main: &str) {
    let h = BEFORE_CLAIM.lock().unwrap().clone();
    if let Some(h) = h {
        h(main);
    }
}

/// The files a branch changed since it left main: its merge base with main to its head.
fn branch_files(repo_dir: &std::path::Path, main: &str, head: &str) -> Vec<String> {
    let Ok(Some(base)) = crate::git::merge_base(repo_dir, main, head) else { return vec![] };
    crate::git::changed_paths(repo_dir, &base, head).unwrap_or_default()
}

/// The merge queue named the branch that failed (mf-gey1, Alex 2026-12-21): its candidate's own
/// run failed (alone, or once a search named it), it was dropped for conflicts, or its author
/// owned the batch's failure. Every other open branch whose changed files meet the failed branch's,
/// wherever it is (queued ahead or behind, in review, or not queued), hears it from the queue in a
/// few lines, never the log: kind `queue_failed_nearby`, with `failed_branch`, `how` (`tests` with
/// the `tests` that failed and the `run`, `conflicts` with the conflicting `files`, or `owned` with
/// the author's `reason`) and the `shared` files. No shared file, no notice; the failed branch's own
/// agent has its queue_dropped. The queue calls it only for a failure it has attributed, never for
/// a batch whose culprit is still searched for or for infrastructure (its callers' rule). Each drop
/// happens once, so so does this. Best effort, off the queue's thread.
pub fn queue_failed_nearby(root: &Root, repo: &str, failed_ref: &str, failed_head: &str, how: serde_json::Value) {
    let Some(gateway) = gateway(root) else { return };
    let (root, repo, failed_ref, failed_head) = (root.clone(), repo.to_string(), failed_ref.to_string(), failed_head.to_string());
    std::thread::spawn(move || {
        let Ok(repo_dir) = crate::base::repo(&root, &repo) else { return };
        let Ok(Some(main)) = crate::git::resolve(&repo_dir, crate::base::MAIN) else { return };
        let failed_files = branch_files(&repo_dir, &main, &failed_head);
        if failed_files.is_empty() {
            return;
        }
        let Ok(branches) = crate::git::branches_not_merged(&repo_dir, &main) else { return };
        let Ok(c) = crate::store::open(&root.dir) else { return };
        let failed_branch = failed_ref.trim_start_matches("refs/heads/").to_string();
        let mut out = vec![];
        for (full_ref, head) in branches {
            if full_ref == crate::base::MAIN || full_ref == failed_ref {
                continue;
            }
            let mine = branch_files(&repo_dir, &main, &head);
            let shared: Vec<String> = failed_files.iter().filter(|f| mine.contains(f)).cloned().collect();
            if shared.is_empty() {
                continue;
            }
            let issue = crate::base::issue_of(&full_ref);
            let Some((owner, to)) = route_of(&root, &c, &repo, &full_ref, issue.as_deref()) else { continue };
            let branch = full_ref.trim_start_matches("refs/heads/");
            let said = match how["how"].as_str() {
                Some("tests") => format!("its tests failed in the merge queue (run {})", how["run"]),
                Some("conflicts") => "the merge queue dropped it for conflicts with main".to_string(),
                _ => "its author owned a merge-queue failure".to_string(),
            };
            let why = format!("{failed_branch} failed: {said}; {branch} changes the same files: {}", shared.join(", "));
            let mut body = serde_json::json!({
                "kind": "queue_failed_nearby", "repo": repo, "branch": branch, "issue": issue,
                "work": issue.as_ref().map(|i| format!("{repo}#{i}")), "sha": head,
                "failed_branch": failed_branch, "failed_sha": failed_head, "shared": shared, "why": why,
                "owner": owner, "told": [{ "actor": owner, "as": "related" }], "you": "related",
            });
            if let (Some(b), Some(h)) = (body.as_object_mut(), how.as_object()) {
                b.extend(h.clone());
            }
            out.push((to, body));
        }
        if !out.is_empty() {
            send_each_quiet(&gateway, &format!("queue_failed_nearby for {failed_branch}"), out);
        }
    });
}

/// Whether a queued or review-waiting branch head's conflict with main on `conflicts` is new
/// (mf-agda): not the files it was last told of, and not what it already conflicted on before this
/// merge (with `previous_main`), which is recorded as told without a notice.
#[allow(clippy::too_many_arguments)]
fn conflict_is_new(c: &rusqlite::Connection, repo: &str, repo_dir: &std::path::Path, full_ref: &str, head: &str, previous_main: Option<&str>, conflicts: &[String], now: i64) -> bool {
    let files = conflicts.join("\n");
    if crate::store::conflict_told(c, repo, full_ref, head).ok().flatten().as_deref() == Some(files.as_str()) {
        return false;
    }
    let before = previous_main.and_then(|m| crate::git::merge_state(repo_dir, m, head).ok());
    if before.is_some_and(|b| b.conflicts == conflicts) {
        if let Err(e) = crate::store::set_conflict_told(c, repo, full_ref, head, Some(&files), now) {
            eprintln!("mf: {repo}: recording {full_ref}'s conflict: {e:#}");
        }
        return false;
    }
    true
}

/// Whether a branch waits for review (mf-agda): a review request on it that no verdict (changes or
/// approve) has answered since. An approved branch is told as before (mf-wbi.2).
fn review_waiting(reviews: &[crate::base::Review]) -> bool {
    let Some(asked) = reviews.iter().rposition(|r| r.verdict == "request") else { return false };
    !reviews[asked..].iter().any(|r| matches!(r.verdict.as_str(), "changes" | "approve"))
}

/// Tests quarantined after failing on main (mf-wqy.2): tell the commit's author/owner and the
/// repo's main_watchers, with the test, where, and the Beads issue filed for it (like main_failed).
pub fn tests_quarantined(root: &Root, repo: &str, sha: &str, run: u64, tests: &[(crate::ci::FailedTest, Option<String>)]) {
    let Some(gateway) = gateway(root) else { return };
    let (root, repo, sha) = (root.clone(), repo.to_string(), sha.to_string());
    let tests = tests.to_vec();
    std::thread::spawn(move || {
        let Ok(c) = crate::store::open(&root.dir) else { return };
        let Ok(repo_dir) = crate::base::repo(&root, &repo) else { return };
        let config = crate::repoconf::RepoConfig::load_or_default(&repo_dir);
        let sha12 = &sha[..12.min(sha.len())];
        let (branch, by, behalf) = match crate::store::queued_by(&c, &repo, sha12) {
            Ok(Some((r, by, behalf))) => (Some(r), Some(by), behalf),
            _ => (None, None, None),
        };
        let owner = branch.as_deref().and_then(|r| crate::store::branch_owner(&c, &repo, r).ok().flatten());
        let ident = |a: &str| crate::store::identity(&c, a, WICKET).ok().flatten();
        let mut actors: Vec<String> = [owner, by, behalf].into_iter().flatten().collect();
        actors.extend(config.main_watchers.iter().cloned());
        actors.sort();
        actors.dedup();
        let mut to: Vec<String> = actors.iter().filter_map(|a| ident(a)).collect();
        to.sort();
        to.dedup();
        if to.is_empty() {
            return;
        }
        let items: Vec<serde_json::Value> = tests
            .iter()
            .map(|(f, issue)| serde_json::json!({ "test": f.test, "classname": f.classname, "file": f.file, "line": f.line, "issue": issue }))
            .collect();
        let issues: Vec<&str> = tests.iter().filter_map(|(_, i)| i.as_deref()).collect();
        let names: Vec<String> = tests.iter().map(|(f, _)| crate::ci::test_label(f.classname.as_deref(), &f.test)).collect();
        let body = serde_json::json!({
            "kind": "test_quarantined", "repo": repo, "branch": "main", "sha": sha, "run": run,
            "tests": items, "issues": issues,
            "summary": format!("quarantined {} test(s) failing on main: {}", tests.len(), names.join(", ")),
        });
        send_all(&gateway, &repo, to, body, None, None);
    });
}

/// A merge-queue notice (a drop, or a candidate tested again) goes to the agents that can act
/// (mf-wbi.1), through wicket, not to the token's user (pi devs share tokens, so a user identity is
/// not a live agent): (a) the agent that queued the branch, and (b) its owner: the agent in the
/// branch's latest review request, else the issue's assignee in Beads, else whoever pushed it last.
/// Each message says who all of them are and which one the receiver is, so nobody assumes another
/// has it. Best effort, off the queue's thread (the assignee is a call to Beads).
pub fn queue_notice(root: &Root, kind: &str, repo: &str, full_ref: &str, sha: &str, queued_by: &str, fields: serde_json::Value) {
    let Some(gateway) = gateway(root) else { return };
    let (root, kind, repo, full_ref, sha, queued_by) = (root.clone(), kind.to_string(), repo.to_string(), full_ref.to_string(), sha.to_string(), queued_by.to_string());
    std::thread::spawn(move || {
        let issue = crate::base::issue_of(&full_ref);
        let Ok(c) = crate::store::open(&root.dir) else { return };
        let owner = owner_of(&root, &c, &repo, &full_ref, issue.as_deref());
        // (actor, role), the owner and the queuer, each at its wicket identity once.
        let mut who: Vec<(String, &str)> = vec![(queued_by.clone(), "queuer")];
        if let Some(o) = &owner {
            who.push((o.clone(), "owner"));
        }
        // A drop also tells the branch's reviewer, the actor of its latest verdict (mf-4ep3): a
        // head that moved after their approval needs them to look again, and the queuer is not
        // always the reviewer. A changes drop names the reviewer who asked for changes (mf-bi3l),
        // even when another counting verdict came after it.
        if kind == "queue_dropped" {
            let reviewer = fields.get("reviewer").and_then(serde_json::Value::as_str).map(str::to_string).or_else(|| branch_reviewer(&root, &repo, &full_ref));
            if let Some(r) = reviewer {
                who.push((r, "reviewer"));
            }
        }
        let mut to: Vec<(String, Vec<&str>)> = vec![];
        for (actor, role) in &who {
            let Some(id) = crate::store::identity(&c, actor, WICKET).ok().flatten() else { continue };
            match to.iter_mut().find(|(t, _)| *t == id) {
                Some((_, roles)) => roles.push(role),
                None => to.push((id, vec![role])),
            }
        }
        let told: Vec<serde_json::Value> = who.iter().map(|(a, r)| serde_json::json!({ "actor": a, "as": r })).collect();
        let mut body = serde_json::json!({
            "kind": kind, "repo": repo, "branch": full_ref.trim_start_matches("refs/heads/"), "issue": issue,
            "work": issue.as_ref().map(|i| format!("{repo}#{i}")), "sha": sha,
            "queued_by": queued_by, "owner": owner, "told": told,
        });
        if let (Some(e), Some(f)) = (body.as_object_mut(), fields.as_object()) {
            for (k, v) in f {
                e.insert(k.clone(), v.clone());
            }
        }
        let what = format!("{kind} on {}", full_ref.trim_start_matches("refs/heads/"));
        send_each(&gateway, &what, to.into_iter().map(|(t, roles)| {
            let mut b = body.clone();
            b["you"] = serde_json::json!(roles.join(" and "));
            (t, b)
        }).collect());
    });
}

/// A branch's reviewer: the actor of the latest verdict (approve or changes) on its open review
/// whose verdict counts (one of the repo's `reviewers`, or an owner). None for a branch with only
/// others' verdicts: a developer's own approval doesn't make it the reviewer.
fn branch_reviewer(root: &Root, repo: &str, full_ref: &str) -> Option<String> {
    let dir = crate::base::repo(root, repo).ok()?;
    let (_, _, doc) = crate::review::of_branch(&dir, full_ref).ok()??;
    let reviewers = crate::repoconf::RepoConfig::load_or_default(&dir).reviewers;
    let verdicts: Vec<&crate::base::Review> = doc.verdicts.iter().filter(|v| matches!(v.verdict.as_str(), "approve" | "changes")).collect();
    verdicts.iter().rev().find(|v| reviewers.contains(&v.actor) || v.role == crate::config::Role::Owner).map(|v| v.actor.clone())
}

/// A review was asked for on a branch (mf-a2w): tell the branch's own reviewer, the session that
/// gave its first verdict (mf-dlf.7), and `[wake] owners`. The repo's `reviewers` (`.mf/config.toml`) are who may give
/// verdicts, not who is woken: no standing reviewer hears a request (mf-dlf.8).
pub fn review_requested(root: &Root, repo: &str, full_ref: &str, sha: &str, ci: Option<&str>, at: &str) {
    let Ok(repo_dir) = crate::base::repo(root, repo) else { return };
    let config = crate::repoconf::RepoConfig::load_or_default(&repo_dir);
    let Some(gateway) = gateway(root) else { return };
    let Ok(c) = crate::store::open(&root.dir) else { return };
    // No standing reviewer hears a request (mf-dlf.8): a branch is reviewed by the reviewer its
    // developer spawned, which is known only once it has given a verdict (mf-dlf.7). Later
    // requests on the branch go to that session alone; the first one is the developer's to hand over.
    let mut to: Vec<String> = vec![];
    if !config.reviewers.is_empty() {
        to.extend(recorded_role_to(root, &c, repo, full_ref, "reviewer"));
    }
    // And mf.toml's `[wake] owners` (mf-qiix, mf-8xx.7): the people who decide hear every request.
    to.extend(owners(root));
    to.sort();
    to.dedup();
    let body = serde_json::json!({
        "kind": "review_requested", "repo": repo, "branch": full_ref.trim_start_matches("refs/heads/"),
        "issue": crate::base::issue_of(full_ref), "sha": sha, "ci": ci, "requested_at": at,
    });
    send_all(&gateway, repo, to, body, None, None);
}

/// Where a person reads a branch's review: the configured web origin when mf has one, else the
/// page's own path (mf-wbi.4).
fn branch_link(root: &Root, repo: &str, full_ref: &str) -> String {
    let branch = full_ref.trim_start_matches("refs/heads/");
    let path = format!("/ui/review/{repo}/{branch}");
    match crate::passkeys::WebConfig::load(root).ok().flatten() {
        Some(w) => format!("{}{}", w.origin.trim_end_matches('/'), path),
        None => path,
    }
}

/// An approved green branch nobody queued (mf-wbi.4): tell the branch's own reviewer session, as
/// `review_requested` does (mf-dlf.8), so a reviewer can queue it. Returns
/// whether at least one message was queued for send (so the sweep only marks heads that were told).
pub fn review_merge_ready(root: &Root, repo: &str, full_ref: &str, sha: &str) -> bool {
    let Ok(repo_dir) = crate::base::repo(root, repo) else { return false };
    let config = crate::repoconf::RepoConfig::load_or_default(&repo_dir);
    if config.reviewers.is_empty() {
        return false;
    }
    let Some(gateway) = gateway(root) else { return false };
    let Ok(c) = crate::store::open(&root.dir) else { return false };
    // Only the branch's own reviewer session (its first verdict recorded it), never a standing one (mf-dlf.8).
    let Some(r) = recorded_role_to(root, &c, repo, full_ref, "reviewer") else { return false };
    // The queue's own rows say whether this head was just dropped: its owner and queuer already
    // have queue_dropped, so a merge_ready beside it is noise. A new head, or a drop that can't
    // be read, follows the normal rule and sends.
    if crate::merge_queue::latest_entry_dropped_on_head(root, repo, full_ref, sha) {
        return false;
    }
    let to = vec![r];
    let branch = full_ref.trim_start_matches("refs/heads/");
    let issue = crate::base::issue_of(full_ref);
    let text = format!("approved and green, not queued: {branch}");
    let read = format!("mf merge --queue {branch}");
    let body = serde_json::json!({
        "kind": "merge_ready", "repo": repo, "branch": branch, "issue": issue,
        "work": issue.as_ref().map(|i| format!("{repo}#{i}")), "sha": sha,
        "why": text, "text": text, "message": text, "read": read,
    });
    send_all(&gateway, repo, to, body, None, None);
    true
}

/// An approved green branch whose merge changes human-only paths (mf-wbi.4): instead of reviewers,
/// tell the repo's `main_watchers` and mf.toml's `[wake] owners`, with a link to the branch, so
/// whoever holds a passkey can approve. Returns whether at least one message was queued.
pub fn needs_passkey(root: &Root, repo: &str, full_ref: &str, sha: &str, human_only: &[String], approve_url: &str) -> bool {
    let Ok(repo_dir) = crate::base::repo(root, repo) else { return false };
    let config = crate::repoconf::RepoConfig::load_or_default(&repo_dir);
    let mut actors = config.main_watchers.clone();
    actors.extend(owner_names(root));
    actors.sort();
    actors.dedup();
    if actors.is_empty() {
        return false;
    }
    let Some(gateway) = gateway(root) else { return false };
    let Ok(c) = crate::store::open(&root.dir) else { return false };
    let mut to: Vec<String> = actors.iter().filter_map(|a| crate::store::identity(&c, a, WICKET).ok().flatten()).collect();
    to.sort();
    to.dedup();
    if to.is_empty() {
        return false;
    }
    let branch = full_ref.trim_start_matches("refs/heads/");
    let issue = crate::base::issue_of(full_ref);
    let link = branch_link(root, repo, full_ref);
    let text = format!("needs your passkey to merge: {branch} {link}");
    let body = serde_json::json!({
        "kind": "needs_passkey", "needs": "passkey", "repo": repo, "branch": branch, "issue": issue,
        "work": issue.as_ref().map(|i| format!("{repo}#{i}")), "sha": sha,
        "human_only": human_only, "why": text, "text": text, "message": text, "link": link,
        "read": format!("mf merge {branch}"),
        "approve": approve_url,
    });
    send_all(&gateway, repo, to, body, None, None);
    true
}

/// Who a branch's owner is for notices (mf-wbi.1, mf-wbi.3): the agent in the branch's latest
/// review request, else the issue's assignee in Beads, else whoever pushed it last.
fn notice_owner(root: &Root, c: &rusqlite::Connection, repo: &str, full_ref: &str) -> Option<String> {
    let issue = crate::base::issue_of(full_ref);
    let from_review = crate::base::repo(root, repo)
        .ok()
        .and_then(|r| crate::review::of_branch(&r, full_ref).ok().flatten())
        .and_then(|(_, _, d)| d.verdicts.iter().rev().find(|v| v.verdict == "request").map(|v| v.actor.clone()));
    from_review
        .or_else(|| {
            let id = issue.as_deref()?;
            let v = crate::issues::try_issue(root, repo, id).ok().flatten()?;
            v["assignee"].as_str().filter(|a| !a.is_empty()).map(str::to_string)
        })
        .or_else(|| crate::store::branch_owner(c, repo, full_ref).ok().flatten())
}

/// A failure's first lines and characters, and whether anything was left out: enough to act on
/// without flooding a wicket message, and the command to read the rest (mf-wbi.3).
fn clip_lines(text: &str, max_lines: usize, max_chars: usize) -> (String, bool) {
    let mut out = String::new();
    let mut lines = 0usize;
    let mut chars = 0usize;
    for line in text.lines() {
        if lines >= max_lines {
            break;
        }
        let sep = usize::from(lines > 0);
        let n = line.chars().count();
        if chars + sep + n > max_chars {
            if chars + sep < max_chars {
                if sep == 1 {
                    out.push('\n');
                }
                out.extend(line.chars().take(max_chars - chars - sep));
            }
            return (out, true);
        }
        if sep == 1 {
            out.push('\n');
        }
        out.push_str(line);
        chars += sep + n;
        lines += 1;
    }
    (out, text.lines().count() > lines)
}

/// A branch head's CI result (mf-wbi.3): tell its owner through wicket once per current head,
/// with the failing jobs and first lines of failure and the command to read the log. Nothing
/// for a superseded run or a head that has since moved.
pub fn ci_finished(root: &Root, repo: &str, full_ref: &str, note: &crate::base::CiNote) {
    if matches!(note.status.as_str(), "queued" | "running" | "pending" | "superseded") {
        return;
    }
    if crate::base::issue_of(full_ref).is_none() {
        return;
    }
    let Some(gateway) = gateway(root) else { return };
    let (root, repo, full_ref, note) = (root.clone(), repo.to_string(), full_ref.to_string(), note.clone());
    std::thread::spawn(move || {
        let Ok(repo_dir) = crate::base::repo(&root, &repo) else { return };
        if crate::git::resolve(&repo_dir, &full_ref).ok().flatten().as_deref() != Some(note.sha.as_str()) {
            return;
        }
        let Ok(c) = crate::store::open(&root.dir) else { return };
        if crate::store::ci_finished_told(&c, &repo, &full_ref, &note.sha).unwrap_or(true) {
            return;
        }
        let recorded = recorded_to(&root, &c, &repo, &full_ref);
        let Some(owner) = notice_owner(&root, &c, &repo, &full_ref).or_else(|| recorded.as_ref().map(|t| split_target(t).0.to_string())) else { return };
        let Some(to) = recorded.or_else(|| crate::store::identity(&c, &owner, WICKET).ok().flatten()) else { return };
        let branch = full_ref.trim_start_matches("refs/heads/");
        let issue = crate::base::issue_of(&full_ref);
        if note.status == "pass" {
            // A green result needn't wake a sleeping agent that has nothing left to do on this
            // head: the branch's review is already requested on it, or it is set to queue when
            // green. The result stays in mf status; the skipped notice is logged and marked told
            // so it is not sent later. Anything else (no such record, a lookup that fails or
            // doesn't list the agent, any state but hibernated) sends as before.
            let review_requested = crate::review::of_branch(&repo_dir, &full_ref)
                .ok()
                .flatten()
                .is_some_and(|(_, _, d)| {
                    let on_head: Vec<_> = d.verdicts.iter().filter(|r| r.sha == note.sha).cloned().collect();
                    review_waiting(&on_head)
                });
            let when_green = crate::merge_queue::when_green_for_root(&root, &repo, &full_ref)
                .ok()
                .flatten()
                .is_some_and(|w| w.sha == note.sha);
            // when_green_ci takes the record away and queues the branch as the run turns green, so
            // ci_finished can arrive after the record is gone. A queue entry on this same head
            // (still open, or already merged) counts too, as does the head already being in main.
            let settled = crate::merge_queue::queued_or_merged_on_head(&root, &repo, &full_ref, &note.sha)
                || crate::git::resolve(&repo_dir, crate::base::MAIN)
                    .ok()
                    .flatten()
                    .is_some_and(|m| crate::git::is_ancestor(&repo_dir, &note.sha, &m).unwrap_or(false));
            if review_requested || when_green || settled {
                let why = if review_requested {
                    "review requested"
                } else if when_green {
                    "queue when green"
                } else {
                    "already queued or merged on this head"
                };
                match agent_lookup(&principal_states(&gateway), &to) {
                    AgentLookup::Hibernated => {
                        let line = format!("mf: skipped ci_finished on {branch} for {to}: agent hibernated and {why} on {}", &note.sha[..12.min(note.sha.len())]);
                        log_skipped(&line);
                        let _ = crate::store::mark_ci_finished_seen(&c, &repo, &full_ref, &note.sha, chrono::Utc::now().timestamp());
                        return;
                    }
                    AgentLookup::State(s) => log_sending_for("ci_finished", branch, &to, &format!("agent state {s}")),
                    AgentLookup::NotListed => log_sending_for("ci_finished", branch, &to, "agent not listed by wicket"),
                    AgentLookup::Failed(e) => log_sending_for("ci_finished", branch, &to, &format!("couldn't check wicket's principals ({e})")),
                }
            }
        }
        let (summary, truncated) = clip_lines(note.summary.as_deref().unwrap_or(""), 12, 2000);
        let failed: Vec<serde_json::Value> = note
            .jobs
            .iter()
            .filter(|j| !matches!(j.status.as_str(), "pass" | "skipped"))
            .map(|j| {
                let (text, cut) = clip_lines(j.summary.as_deref().unwrap_or(""), 8, 1200);
                serde_json::json!({ "job": j.job, "status": j.status, "summary": text, "truncated": cut })
            })
            .collect();
        let log = format!("mf ci log {}", note.run);
        let body = serde_json::json!({
            "kind": "ci_finished", "repo": repo, "branch": branch, "issue": issue,
            "work": issue.as_ref().map(|i| format!("{repo}#{i}")), "sha": note.sha,
            "status": note.status, "summary": summary, "truncated": truncated,
            "run": note.run, "jobs": failed, "log": log, "read": log,
            "owner": owner, "told": [{ "actor": owner, "as": "owner" }], "you": "owner",
        });
        send_each(&gateway, &format!("ci_finished on {branch}"), vec![(to, body)]);
        let _ = crate::store::mark_ci_finished_seen(&c, &repo, &full_ref, &note.sha, chrono::Utc::now().timestamp());
    });
}

/// A branch head's job is still running and its marked log lines say something failed (mf-h97j):
/// tell the branch's owner now, with what failed so far and the job's progress. The watcher
/// debounces, so a burst is one notice. Nothing for main, a queue candidate (the branch's head is
/// another commit) or a head that has moved.
pub fn ci_running(root: &Root, repo: &str, full_ref: &str, note: &crate::base::CiNote, job: &str, live: &crate::base::LiveJob) {
    if crate::base::issue_of(full_ref).is_none() {
        return;
    }
    let Some(gateway) = gateway(root) else { return };
    let (root, repo, full_ref, sha, run, job, live) = (root.clone(), repo.to_string(), full_ref.to_string(), note.sha.clone(), note.run, job.to_string(), live.clone());
    std::thread::spawn(move || {
        let Ok(repo_dir) = crate::base::repo(&root, &repo) else { return };
        if crate::git::resolve(&repo_dir, &full_ref).ok().flatten().as_deref() != Some(sha.as_str()) {
            return;
        }
        let Ok(c) = crate::store::open(&root.dir) else { return };
        let recorded = recorded_to(&root, &c, &repo, &full_ref);
        let Some(owner) = notice_owner(&root, &c, &repo, &full_ref).or_else(|| recorded.as_ref().map(|t| split_target(t).0.to_string())) else { return };
        let Some(to) = recorded.or_else(|| crate::store::identity(&c, &owner, WICKET).ok().flatten()) else { return };
        let branch = full_ref.trim_start_matches("refs/heads/");
        let issue = crate::base::issue_of(&full_ref);
        let log = format!("mf ci log {run} --job {job}");
        let mut body = serde_json::json!({
            "kind": "ci_running", "repo": repo, "branch": branch, "issue": issue,
            "work": issue.as_ref().map(|i| format!("{repo}#{i}")), "sha": sha, "run": run, "job": job,
            "failed": live.failed, "errors": live.errors, "log": log, "read": log,
            "owner": owner, "told": [{ "actor": owner, "as": "owner" }], "you": "owner",
        });
        if let Some(n) = live.progress_n {
            body["progress"] = serde_json::json!({ "n": n, "total": live.progress_total });
        }
        send_each(&gateway, &format!("ci_running on {branch}"), vec![(to, body)]);
    });
}

/// A `--when-green` request lapsed (mf-6ub): its head's CI failed, or the head moved, so mf did not
/// queue the branch. Tell the requester, as it asked to be told; best effort, off this thread.
pub fn when_green_lapsed(root: &Root, w: &crate::merge_queue::WhenGreen, why: &str) {
    let Some(gateway) = gateway(root) else { return };
    let Ok(c) = crate::store::open(&root.dir) else { return };
    let Some(to) = crate::store::identity(&c, &w.by, WICKET).ok().flatten() else { return };
    let body = serde_json::json!({
        "kind": "when_green_lapsed", "repo": w.repo,
        "branch": w.git_ref.trim_start_matches("refs/heads/"),
        "issue": crate::base::issue_of(&w.git_ref), "sha": w.sha, "asked": w.at, "why": why,
    });
    send_each(&gateway, &format!("when_green_lapsed on {}", w.git_ref.trim_start_matches("refs/heads/")), vec![(to, body)]);
}

/// One repo's merge queue has dropped several candidates in a row on the same failure line
/// (mf-7iv): tell the repo's `main_watchers` (`.mf/config.toml`) at their linked identities, as a
/// red main does. The queue repeats one line across different candidates when the cause is mf's or
/// main's, not each candidate's own. Best effort, off the queue's thread.
pub fn queue_stuck(root: &Root, repo: &str, summary: &str, details: serde_json::Value) {
    tell_watchers(root, repo, "queue_stuck", summary, details);
}

/// A repo's `.mf/config.toml` has a bad `[merge_queue]` value (mf-olrp): the queue uses the
/// default for it, says so on the branch carrying it (CI's config check), and tells the repo's
/// `main_watchers` once per distinct problem. Best effort.
pub fn merge_queue_config_problem(root: &Root, repo: &str, problem: &str) {
    tell_watchers(root, repo, "merge_queue_config_problem", problem, serde_json::json!({ "problem": problem }));
}

/// Tells the repo's `main_watchers`, at their linked identities, `kind` about main, with
/// `summary` and `details`' fields: `queue_stuck`, and `github_main_behind` / `github_main_caught_up`
/// (mf-eh3u.5). Best effort.
pub fn tell_watchers(root: &Root, repo: &str, kind: &str, summary: &str, details: serde_json::Value) {
    let Ok(repo_dir) = crate::base::repo(root, repo) else { return };
    let config = crate::repoconf::RepoConfig::load_or_default(&repo_dir);
    if config.main_watchers.is_empty() {
        return;
    }
    let Some(gateway) = gateway(root) else { return };
    let Ok(c) = crate::store::open(&root.dir) else { return };
    let mut to: Vec<String> = config.main_watchers.iter().filter_map(|a| crate::store::identity(&c, a, WICKET).ok().flatten()).collect();
    to.sort();
    to.dedup();
    let mut body = serde_json::json!({ "kind": kind, "repo": repo, "branch": "main", "summary": summary });
    if let (Some(b), Some(d)) = (body.as_object_mut(), details.as_object()) {
        for (k, v) in d {
            b.insert(k.clone(), v.clone());
        }
    }
    send_all(&gateway, repo, to, body, None, None);
}

/// A run on main concluded: tell who should know (module doc). Called for every concluded main run.
/// Red: everyone whose change could have done it (Alex, 2026-12-06: so they find an owner and fix it
/// together): the owner and queuer of every branch merged since main was last green, and the repo's
/// main_watchers, each once per red streak (a new failing commit's own queuer and owner each time),
/// with the failing jobs, the run, the range, and the Beads issues filed for it. Green again: all
/// of them, and the watchers.
pub fn main_finished(root: &Root, repo: &str, note: &crate::base::CiNote) {
    let red = match note.status.as_str() {
        "pass" => false,
        "fail" | "error" => true,
        _ => return,
    };
    let Ok(c) = crate::store::open(&root.dir) else { return };
    let (red_key, green_key, told_key) = (format!("main-red:{repo}"), format!("main-green:{repo}"), format!("main-told:{repo}"));
    // The failing run's number, kept with the red commit: a rerun may replace its note before main
    // is green, and the audit record of what broke main needs the run that failed (mf-7ki).
    let run_key = format!("main-red-run:{repo}");
    let red_sha = crate::store::meta_get(&c, &red_key).ok().flatten();
    let red_run = crate::store::meta_get(&c, &run_key).ok().flatten().and_then(|r| r.parse::<u64>().ok());
    let green_sha = crate::store::meta_get(&c, &green_key).ok().flatten();
    let was_red = red_sha.is_some();
    let told: Vec<String> = crate::store::meta_get(&c, &told_key).ok().flatten().map(|s| s.split(',').filter(|x| !x.is_empty()).map(str::to_string).collect()).unwrap_or_default();
    let Ok(repo_dir) = crate::base::repo(root, repo) else { return };
    let config = crate::repoconf::RepoConfig::load_or_default(&repo_dir);
    let ident = |a: &str| crate::store::identity(&c, a, WICKET).ok().flatten();
    let sha12 = |s: &str| s[..12.min(s.len())].to_string();
    if !red {
        // The streak ends here: work out who broke main while mf.db still says where it began,
        // and keep it in the audit log whatever mf can message (mf-7ki).
        if let Some(r) = red_sha.as_deref() {
            record_broken(&repo_dir, r, green_sha.as_deref(), &note.sha, red_run);
        }
        let _ = crate::store::meta_set(&c, &green_key, Some(&note.sha));
        let _ = crate::store::meta_set(&c, &red_key, None);
        let _ = crate::store::meta_set(&c, &run_key, None);
        let _ = crate::store::meta_set(&c, &told_key, None);
        if !was_red {
            return;
        }
        let Some(gateway) = gateway(root) else { return };
        let mut to = told;
        to.extend(config.main_watchers.iter().filter_map(|a| ident(a)));
        to.sort();
        to.dedup();
        let body = serde_json::json!({ "kind": "main_green", "repo": repo, "branch": "main", "sha": note.sha, "run": note.run, "status": note.status, "summary": note.summary });
        send_all(&gateway, repo, to, body, None, None);
        return;
    }
    // The red streak is kept even where mf can message nobody: it is the range a later green run
    // decides on (mf-7ki).
    let _ = crate::store::meta_set(&c, &red_key, Some(&note.sha));
    let _ = crate::store::meta_set(&c, &run_key, Some(&note.run.to_string()));
    let Some(gateway) = gateway(root) else { return };
    // The main commits since the last green one (or this one alone), each with its branch and owner.
    let last_green = crate::store::meta_get(&c, &green_key).ok().flatten();
    let range_arg = match &last_green {
        Some(g) => format!("{g}..{}", note.sha),
        None => format!("{}^!", note.sha),
    };
    let commits: Vec<String> = std::process::Command::new("git").arg("--git-dir").arg(&repo_dir).args(["rev-list", "--first-parent", "--reverse", "--max-count=50", &range_arg]).output().map(|o| String::from_utf8_lossy(&o.stdout).lines().map(str::to_string).collect()).unwrap_or_default();
    let mut range = vec![];
    let mut everyone: Vec<String> = config.main_watchers.clone();
    let mut this_ones: Vec<String> = vec![];
    for s in &commits {
        let (branch, by, behalf) = match crate::store::queued_by(&c, repo, &sha12(s)) {
            Ok(Some((r, by, behalf))) => (Some(r), Some(by), behalf),
            _ => (None, None, None),
        };
        let owner = branch.as_deref().and_then(|r| crate::store::branch_owner(&c, repo, r).ok().flatten());
        let people: Vec<String> = [owner.clone(), by.clone(), behalf.clone()].into_iter().flatten().collect();
        if s == &note.sha {
            this_ones.extend(people.iter().cloned());
        }
        everyone.extend(people);
        range.push(serde_json::json!({ "sha": s, "branch": branch.map(|r| r.trim_start_matches("refs/heads/").to_string()), "owner": owner, "queued_by": by }));
    }
    // Once per red streak each; the failing commit's own owner and queuer every time.
    let mut to: Vec<String> = everyone.iter().filter_map(|a| ident(a)).filter(|t| !told.contains(t)).collect();
    to.extend(this_ones.iter().filter_map(|a| ident(a)));
    to.sort();
    to.dedup();
    let watchers: Vec<String> = config.main_watchers.iter().filter_map(|a| ident(a)).collect();
    let authors: Vec<String> = everyone.iter().filter(|a| !config.main_watchers.contains(a)).filter_map(|a| ident(a)).collect();
    let mut now_told = told.clone();
    now_told.extend(to.iter().cloned());
    now_told.sort();
    now_told.dedup();
    let _ = crate::store::meta_set(&c, &told_key, Some(&now_told.join(",")));
    if to.is_empty() {
        return;
    }
    let failed: Vec<serde_json::Value> = note.jobs.iter().filter(|j| matches!(j.status.as_str(), "fail" | "error")).map(|j| serde_json::json!({ "job": j.job, "summary": j.summary })).collect();
    let body = serde_json::json!({
        "kind": "main_failed", "repo": repo, "branch": "main", "sha": note.sha, "run": note.run, "status": note.status,
        "summary": note.summary, "jobs": failed, "last_green": last_green, "range": range,
    });
    // The Beads issues filed for it, when the repo files main's failures (filed just after this).
    let issues_for: Option<Vec<String>> = config.file_main_failures.then(|| failed.iter().filter_map(|j| j["job"].as_str().map(|s| format!("ci:{s}"))).collect());
    let suspects = suspects_of(&range);
    let deadline = (chrono::Utc::now() + chrono::Duration::seconds(follow_up_s(root))).format("%H:%M UTC").to_string();
    let actions = Actions { author: config.red_main_author_actions.clone(), watcher: config.red_main_watcher_actions.clone(), suspects, deadline, authors, watchers: watchers.clone() };
    // The follow-up an hour on (main_followups), once per red streak: on its first red run.
    if !was_red {
        let all: Vec<String> = everyone.iter().filter_map(|a| ident(a)).chain(watchers).collect();
        let f = serde_json::json!({ "due": chrono::Utc::now().timestamp() + follow_up_s(root), "sha": note.sha, "run": note.run, "range": range, "to": all, "keys": issues_for.clone().unwrap_or_default() });
        let _ = crate::store::meta_set(&c, &format!("main-followup:{repo}"), Some(&f.to_string()));
    }
    send_all(&gateway, repo, to, body, issues_for.map(|keys| (root.dir.clone(), keys)), Some(actions));
}

/// The green run that ended a red streak: which merge broke main and what fixed it, in the repo's
/// audit log (mf-7ki).
///
/// A `main_failed` message and mf.db's red streak are the alert as it happens, not history; without
/// a durable decision the outcome would have to charge every merge since main was last green.
/// A revert landing names its target exactly, so a revert of a merge in the red range is that
/// merge's doing. Otherwise a fix landed: with one merge since the last green, that merge; with
/// several mf can't honestly tell which, so it records the suspects and charges none.
fn record_broken(repo: &std::path::Path, red: &str, last_green: Option<&str>, green: &str, run: Option<u64>) {
    let commits = first_parent_commits(repo, red, last_green);
    let merges = merges_in(repo, &commits);
    let range: Vec<serde_json::Value> = commits.iter().map(|(sha, _)| serde_json::json!({ "sha": sha, "ref": merges.get(sha) })).collect();
    // The merges as the range lists them, oldest first; only used when mf can't tell which broke it.
    let suspects: Vec<serde_json::Value> = commits.iter().filter_map(|(sha, _)| merges.get(sha).map(|r| serde_json::json!({ "sha": sha, "ref": r }))).collect();
    // A revert of a red-range commit: the merge that brought the reverted commit, and the revert's
    // own commit since the red one. Main is linear, so a branch's commits end at the merge that
    // brought them: the first merge at or after the reverted commit is the one to blame.
    let undo = first_parent_commits(repo, green, Some(red)).into_iter().find_map(|(sha, message)| {
        crate::outcome::revert_targets(&message).into_iter().find_map(|target| {
            let at = commits.iter().position(|(c, _)| c.starts_with(&target))?;
            let (merge, git_ref) = commits[at..].iter().find_map(|(c, _)| merges.get(c).map(|r| (c.clone(), r.clone())))?;
            Some((merge, git_ref, sha.clone()))
        })
    });
    let (how, culprit, fix) = match undo {
        Some((merge, git_ref, revert)) => ("revert", Some((merge, git_ref)), revert),
        None => match merges.len() {
            1 => {
                let (sha, git_ref) = merges.iter().next().map(|(s, r)| (s.clone(), r.clone())).unwrap_or_default();
                ("fix", Some((sha, git_ref)), green.to_string())
            }
            _ => ("fix", None, green.to_string()),
        },
    };
    let mut details = serde_json::json!({ "red": red, "run": run, "fix": fix, "how": how, "range": range });
    match culprit {
        Some((sha, git_ref)) => {
            details["sha"] = serde_json::json!(sha);
            details["ref"] = serde_json::json!(git_ref);
        }
        None => {
            details["unattributed"] = serde_json::json!(true);
            details["suspects"] = serde_json::json!(suspects);
        }
    }
    // mf decided it, from main's own history, not a person or an agent's token.
    let mf = Principal { user: "mf".into(), role: Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
    // The audit log chains by compare-and-swap, so this needs no forge write lock (merge_queue_drop
    // is recorded the same way from the queue's step).
    if let Err(e) = crate::audit::append(repo, &mf, "main_broken_by", details) {
        eprintln!("mf audit: {} main_broken_by: {e:#}", repo.display());
    }
}

/// A range of main's first-parent history, oldest first, with each commit's message.
fn first_parent_commits(repo: &std::path::Path, head: &str, exclude: Option<&str>) -> Vec<(String, String)> {
    let range = match exclude {
        Some(e) => format!("{e}..{head}"),
        None => format!("{head}^!"),
    };
    let out = std::process::Command::new("git").arg("--git-dir").arg(repo).args(["log", "--first-parent", "--reverse", "--format=%H%x1f%B%x1e", &range]).output();
    let Ok(out) = out else { return vec![] };
    if !out.status.success() {
        return vec![];
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut commits = vec![];
    for rec in text.split('\x1e') {
        let rec = rec.trim_start_matches('\n');
        let Some((sha, message)) = rec.split_once('\x1f') else { continue };
        if sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()) {
            commits.push((sha.to_string(), message.to_string()));
        }
    }
    commits
}

/// The main commits in `commits` that an audit line records as a branch's merge, as sha -> ref.
fn merges_in(repo: &std::path::Path, commits: &[(String, String)]) -> std::collections::BTreeMap<String, String> {
    let mut merges = std::collections::BTreeMap::new();
    let Ok(crate::audit_map::Log { text, .. }) = crate::audit_map::read_saying(repo, "wake") else { return merges };
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if v["event"] != "merge" {
            continue;
        }
        let (Some(sha), Some(git_ref)) = (v["sha"].as_str(), v["ref"].as_str()) else { continue };
        if commits.iter().any(|(c, _)| c == sha) {
            merges.insert(sha.to_string(), git_ref.to_string());
        }
    }
    merges
}

/// How long after main goes red mf follows up if its Beads issue is still unclaimed: an hour, or
/// mf.toml's `[wake] follow_up_s`.
fn follow_up_s(root: &Root) -> i64 {
    crate::config::serve::optional_section(&root.config, "wake").ok().flatten().and_then(|v| v.get("follow_up_s").and_then(|x| x.as_integer())).unwrap_or(3600)
}

/// The suspect commits, as a message names them: `<sha12> (<branch>, <owner>)`, newest last.
fn suspects_of(range: &[serde_json::Value]) -> String {
    range
        .iter()
        .map(|c| format!("{} ({}, {})", &c["sha"].as_str().unwrap_or("")[..12.min(c["sha"].as_str().unwrap_or("").len())], c["branch"].as_str().unwrap_or("not from the queue"), c["owner"].as_str().unwrap_or("owner unknown")))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What a red main asks of each recipient (Alex, 2026-12-06), mf's own wording unless the repo's
/// .mf/config.toml says otherwise.
struct Actions {
    author: Option<String>,
    watcher: Option<String>,
    suspects: String,
    deadline: String,
    authors: Vec<String>,
    watchers: Vec<String>,
}

const AUTHOR_ACTIONS: &str = "If one of these commits is yours: claim {issue}, then fix it or revert your commit on a branch and queue it at the front with `mf merge --queue --first <branch>` as soon as its preflight passes; no review first, tell the reviewer after. With no root cause by {deadline}, revert your commit that way (its queue run is the rerun). If it isn't yours: comment on {issue} saying why.";
const WATCHER_ACTIONS: &str = "If no one has claimed {issue} by {deadline}, queue a revert of the suspect commit with `mf merge --queue --first <branch>`; suspects: {suspects}. Read any fix after it lands.";

impl Actions {
    fn for_whom(&self, to: &str, issue: &str) -> Option<String> {
        let fill = |t: &str| t.replace("{issue}", issue).replace("{deadline}", &self.deadline).replace("{suspects}", &self.suspects);
        // A watcher who also wrote a suspect commit gets both.
        let mut said = vec![];
        if self.authors.iter().any(|a| a == to) {
            said.push(fill(self.author.as_deref().unwrap_or(AUTHOR_ACTIONS)));
        }
        if self.watchers.iter().any(|w| w == to) {
            said.push(fill(self.watcher.as_deref().unwrap_or(WATCHER_ACTIONS)));
        }
        (!said.is_empty()).then(|| said.join(" "))
    }
}

/// Follow-ups due (called by the scheduler every few seconds): main still red an hour after it went
/// red, and its Beads issue unclaimed (or none filed): everyone told, named the suspects, again.
pub fn main_followups(root: &Root) {
    let Some(gateway) = gateway(root) else { return };
    let Ok(c) = crate::store::open(&root.dir) else { return };
    let now = chrono::Utc::now().timestamp();
    for (key, value) in crate::store::meta_like(&c, "main-followup:").unwrap_or_default() {
        let Ok(f) = serde_json::from_str::<serde_json::Value>(&value) else { continue };
        if f["due"].as_i64().unwrap_or(0) > now {
            continue;
        }
        let _ = crate::store::meta_set(&c, &key, None);
        let repo = key.trim_start_matches("main-followup:").to_string();
        if crate::store::meta_get(&c, &format!("main-red:{repo}")).ok().flatten().is_none() {
            continue; // green again
        }
        let issues: Vec<String> = f["keys"].as_array().into_iter().flatten().filter_map(|k| k.as_str()).filter_map(|k| crate::store::main_failure(&c, &repo, k).ok().flatten()).map(|(id, _)| id).collect();
        if !issues.is_empty() && issues.iter().all(|id| crate::issues::claimed(root, &repo, id) == Some(true)) {
            continue; // someone owns it
        }
        let range: Vec<serde_json::Value> = f["range"].as_array().cloned().unwrap_or_default();
        let suspects = suspects_of(&range);
        let issue = if issues.is_empty() { "the red main".to_string() } else { issues.join(", ") };
        let actions = format!("{issue} is still unclaimed since main went red. Suspects: {suspects}. Authors: if it's yours, revert it now with `mf merge --queue --first <branch>`. Watchers: queue a revert of the suspect commit the same way.");
        let to: Vec<String> = f["to"].as_array().into_iter().flatten().filter_map(|t| t.as_str().map(str::to_string)).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        let body = serde_json::json!({ "kind": "main_still_red", "repo": repo, "branch": "main", "sha": f["sha"], "run": f["run"], "range": range, "issues": issues, "actions": actions });
        send_all(&gateway, &repo, to, body, None, None);
    }
}

/// Sends `body` to each of `to` off this thread; with `issues`, it first waits (up to a minute) for
/// those main failure keys' Beads issues and adds them as `issues`.
fn send_all(gateway: &str, repo: &str, to: Vec<String>, mut body: serde_json::Value, issues: Option<(std::path::PathBuf, Vec<String>)>, actions: Option<Actions>) {
    if to.is_empty() {
        return;
    }
    let (gateway, repo) = (gateway.to_string(), repo.to_string());
    std::thread::spawn(move || {
        if let Some((root, keys)) = issues {
            let t0 = std::time::Instant::now();
            let mut found = vec![];
            while t0.elapsed() < Duration::from_secs(if cfg!(test) { 2 } else { 60 }) {
                found = crate::store::open(&root).ok().map(|c| keys.iter().filter_map(|k| crate::store::main_failure(&c, &repo, k).ok().flatten().filter(|(_, st)| st == "fail").map(|(id, _)| serde_json::json!({ "job": k.trim_start_matches("ci:"), "issue": id }))).collect::<Vec<_>>()).unwrap_or_default();
                if found.len() == keys.len() {
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            body["issues"] = serde_json::Value::Array(found);
        }
        let issue = body["issues"].as_array().filter(|a| !a.is_empty()).map(|a| a.iter().filter_map(|i| i["issue"].as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_else(|| "the red main".to_string());
        let what = format!("{} on {repo}'s {}", body["kind"].as_str().unwrap_or("?"), body["branch"].as_str().unwrap_or("main"));
        let mut each = vec![];
        for t in to {
            let mut b = body.clone();
            if let Some(said) = actions.as_ref().and_then(|a| a.for_whom(&t, &issue)) {
                b["actions"] = said.into();
            }
            each.push((t, b));
        }
        send_each(&gateway, &what, each);
    });
}

/// Sends each recipient its own body off this thread, logging what it told and where it went.
/// `what` names the message for the log, without a recipient.
fn send_each(gateway: &str, what: &str, to: Vec<(String, serde_json::Value)>) {
    if to.is_empty() {
        return;
    }
    let (gateway, what) = (gateway.to_string(), what.to_string());
    std::thread::spawn(move || send_each_now(&gateway, &what, to));
}

/// `send_each`, skipping recipients wicket reports as hibernated (`filter_hibernated`).
fn send_each_quiet(gateway: &str, what: &str, to: Vec<(String, serde_json::Value)>) {
    if to.is_empty() {
        return;
    }
    let (gateway, what) = (gateway.to_string(), what.to_string());
    std::thread::spawn(move || {
        let to = filter_hibernated(&gateway, to);
        send_each_now(&gateway, &what, to);
    });
}

fn send_each_now(gateway: &str, what: &str, to: Vec<(String, serde_json::Value)>) {
    for (t, b) in to {
        match crate::ci_spawn::call(gateway, "send_message", send_args(&t, &b), Duration::from_secs(30)) {
            Ok(said) => eprintln!("mf: told {what} for {t}: {}", said.lines().take(2).collect::<Vec<_>>().join(" ")),
            Err(e) => eprintln!("mf: telling {what} for {t}: {e:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base::CiNote;
    use crate::testfx::{fake_gateway, fx, Fx};

    static SKIPPED_LOG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    static SENT_LOG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    pub(super) fn record_skipped(line: &str) {
        SKIPPED_LOG.lock().unwrap_or_else(|e| e.into_inner()).push(line.to_string());
    }

    pub(super) fn record_sending(line: &str) {
        SENT_LOG.lock().unwrap_or_else(|e| e.into_inner()).push(line.to_string());
    }

    /// A main run's note, as a CI worker writes it: `fail` on the red commits, `pass` on a green.
    fn main_run(f: &Fx, sha: &str, status: &str, run: u64, at: &str) -> CiNote {
        let n: CiNote = serde_json::from_value(serde_json::json!({
            "status": status, "run": run, "sha": sha, "ref": crate::base::MAIN, "started": at, "log": format!("mf ci log {run}"),
            "jobs": [{ "job": "gate/e2e", "runs_on": "rust", "status": status, "summary": if status == "pass" { "" } else { "main broke: exit 1" } }],
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
        n
    }

    /// `branch`'s commit on `from`, whose CI passed, merged into main: its main commit.
    fn land(f: &Fx, branch: &str, from: &str, file: &str, run: u64, at: &str) -> String {
        let sha = f.commit(branch, Some(from), file);
        f.note_on(&sha, &format!("refs/heads/{branch}"), "pass", run, at);
        f.forge.merge(&f.owner, "r", branch).unwrap();
        sha
    }

    /// A branch off `base` whose one commit reverts `target`, put in the repo: its commit.
    fn revert(f: &Fx, branch: &str, base: &str, target: &str) -> String {
        f.git(&["checkout", "-q", "-B", branch, base]);
        f.git(&["revert", "--no-edit", target]);
        let sha = f.git(&["rev-parse", "HEAD"]);
        let w = f.d.path().join("w");
        let o = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["fetch", "-q", "-f"]).arg(&w).arg(format!("{branch}:refs/heads/{branch}")).output().unwrap();
        assert!(o.status.success(), "git fetch: {}", String::from_utf8_lossy(&o.stderr));
        sha
    }

    fn green_base(f: &Fx) -> String {
        let base = f.git(&["rev-parse", "main"]);
        let n = main_run(f, &base, "pass", 1, "2026-12-09T09:00:00Z");
        main_finished(&f.forge.root, "r", &n);
        base
    }

    fn broken_by(f: &Fx, branch: &str) -> Vec<serde_json::Value> {
        let o = f.forge.outcome("r", Some(branch), None).unwrap();
        let b = o["branches"].as_array().unwrap().iter().find(|b| b["ref"] == format!("refs/heads/{branch}")).unwrap_or_else(|| panic!("no {branch} in {o}"));
        b["main_broken_by"].as_array().cloned().unwrap_or_default()
    }

    #[test]
    fn a_green_main_after_a_revert_charges_the_reverted_merge_and_no_other() {
        let f = fx();
        green_base(&f);
        let a = land(&f, "agent/mf-7ki-a", "main", "a", 2, "2026-12-09T10:00:00Z");
        main_finished(&f.forge.root, "r", &main_run(&f, &a, "fail", 10, "2026-12-09T10:05:00Z"));
        // A second merge lands while main is red, so the window has more than the culprit in it.
        let b = land(&f, "agent/mf-7ki-b", &a, "b", 3, "2026-12-09T11:00:00Z");
        main_finished(&f.forge.root, "r", &main_run(&f, &b, "fail", 11, "2026-12-09T11:05:00Z"));
        let r = revert(&f, "agent/mf-7ki-revert", &b, &a);
        f.note_on(&r, "refs/heads/agent/mf-7ki-revert", "pass", 4, "2026-12-09T12:00:00Z");
        f.forge.merge(&f.owner, "r", "agent/mf-7ki-revert").unwrap();
        main_finished(&f.forge.root, "r", &main_run(&f, &r, "pass", 12, "2026-12-09T12:05:00Z"));

        // The revert named a, and only a is charged: b was in the window but the audit says why.
        let x = broken_by(&f, "agent/mf-7ki-a");
        assert_eq!(x.len(), 1, "{x:?}");
        assert_eq!((x[0]["sha"].as_str(), x[0]["how"].as_str(), x[0]["fix"].as_str()), (Some(a.as_str()), Some("revert"), Some(r.as_str())), "{x:?}");
        assert_eq!((x[0]["red"].as_str(), x[0]["run"].as_u64()), (Some(b.as_str()), Some(11)), "{x:?}");
        assert_eq!(x[0]["range"].as_array().unwrap().len(), 2, "both merges are in the recorded range: {x:?}");
        assert!(broken_by(&f, "agent/mf-7ki-b").is_empty(), "the other merge in the window isn't charged");
        let log = f.forge.audit_show("r").unwrap();
        assert!(log.to_string().contains("main_broken_by"), "{log}");
    }

    #[test]
    fn a_green_main_after_a_fix_charges_the_only_merge_since_the_last_green() {
        let f = fx();
        green_base(&f);
        let a = land(&f, "agent/mf-7ki-c", "main", "c", 2, "2026-12-09T10:00:00Z");
        main_finished(&f.forge.root, "r", &main_run(&f, &a, "fail", 10, "2026-12-09T10:05:00Z"));
        let fix = land(&f, "agent/mf-7ki-fix", &a, "fixed", 3, "2026-12-09T11:00:00Z");
        main_finished(&f.forge.root, "r", &main_run(&f, &fix, "pass", 11, "2026-12-09T11:05:00Z"));

        let x = broken_by(&f, "agent/mf-7ki-c");
        assert_eq!(x.len(), 1, "{x:?}");
        assert_eq!((x[0]["sha"].as_str(), x[0]["how"].as_str(), x[0]["fix"].as_str()), (Some(a.as_str()), Some("fix"), Some(fix.as_str())), "{x:?}");
        assert_eq!(x[0]["unattributed"], serde_json::Value::Null, "{x:?}");
    }

    #[test]
    fn a_flaky_rerun_that_turns_main_green_still_records_the_run_that_failed() {
        let f = fx();
        green_base(&f);
        let a = land(&f, "agent/mf-7ki-g", "main", "g", 2, "2026-12-09T10:00:00Z");
        main_finished(&f.forge.root, "r", &main_run(&f, &a, "fail", 10, "2026-12-09T10:05:00Z"));
        // A rerun of the same commit passes and turns main green: the note now says run 11, but
        // the run that failed, and that the audit must name, was 10.
        main_finished(&f.forge.root, "r", &main_run(&f, &a, "pass", 11, "2026-12-09T11:05:00Z"));

        let x = broken_by(&f, "agent/mf-7ki-g");
        assert_eq!(x.len(), 1, "{x:?}");
        assert_eq!((x[0]["sha"].as_str(), x[0]["how"].as_str(), x[0]["run"].as_u64()), (Some(a.as_str()), Some("fix"), Some(10)), "{x:?}");
    }

    #[test]
    fn a_fix_with_several_merges_in_the_window_charges_none_and_names_the_suspects() {
        let f = fx();
        green_base(&f);
        let a = land(&f, "agent/mf-7ki-d", "main", "d", 2, "2026-12-09T10:00:00Z");
        main_finished(&f.forge.root, "r", &main_run(&f, &a, "fail", 10, "2026-12-09T10:05:00Z"));
        let b = land(&f, "agent/mf-7ki-e", &a, "e", 3, "2026-12-09T11:00:00Z");
        main_finished(&f.forge.root, "r", &main_run(&f, &b, "fail", 11, "2026-12-09T11:05:00Z"));
        let fix = land(&f, "agent/mf-7ki-f", &b, "f", 4, "2026-12-09T12:00:00Z");
        main_finished(&f.forge.root, "r", &main_run(&f, &fix, "pass", 12, "2026-12-09T12:05:00Z"));

        // mf can't know which of the two broke main: it says so, names both, and charges neither.
        assert!(broken_by(&f, "agent/mf-7ki-d").is_empty(), "a suspect isn't the culprit");
        assert!(broken_by(&f, "agent/mf-7ki-e").is_empty(), "a suspect isn't the culprit");
        let log = f.forge.audit_show("r").unwrap();
        let line = log["lines"].as_array().unwrap().iter().find(|l| l["event"] == "main_broken_by").unwrap_or_else(|| panic!("no attribution in {log}"));
        assert_eq!(line["unattributed"], true, "{line}");
        assert_eq!((line["how"].as_str(), line["fix"].as_str()), (Some("fix"), Some(fix.as_str())), "{line}");
        let suspects: Vec<&str> = line["suspects"].as_array().unwrap().iter().map(|s| s["sha"].as_str().unwrap()).collect();
        assert_eq!(suspects, [a.as_str(), b.as_str()], "{line}");
        assert_eq!(line["range"].as_array().unwrap().len(), 2, "{line}");
    }

    #[test]
    fn a_review_request_wakes_no_standing_reviewer() {
        // mf-dlf.8: `reviewers` (`.mf/config.toml`) says whose verdict counts, not whom to wake: a
        // branch is reviewed by the reviewer its developer spawned. An explicit request tells no
        // linked reviewer, whatever the head's CI.
        let f = crate::testfx::fx();
        let (url, got) = fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\", \"rev2\", \"unlinked\"]\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "rev1", WICKET, "spiffe://t/z/wicket-review/a/rev1").unwrap();
        crate::store::identity_set(&c, "rev2", WICKET, "spiffe://t/z/wicket-review/a/rev2").unwrap();
        let sha = f.commit("agent/mf-7-rq", Some("main"), "work");
        f.note_on(&sha, "refs/heads/agent/mf-7-rq", "fail", 3, "2026-12-09T20:00:00Z");
        f.forge.request_review(&f.owner, "r", "agent/mf-7-rq", None, None).unwrap();
        // Still recorded as requested (the work list and the sweep read it), only nobody is woken.
        assert_eq!(f.forge.review_show("r", "agent/mf-7-rq").unwrap()["requested"], true);
        std::thread::sleep(Duration::from_millis(500));
        assert!(got.lock().unwrap().is_empty(), "no standing reviewer is told: {:?}", got.lock().unwrap());
    }

    #[test]
    fn a_review_request_tells_the_wake_owners_even_with_no_reviewer_session() {
        // mf-qiix, mf-8xx.7: Alex decides on review requests, so `[wake] owners` hear each one.
        let f = crate::testfx::fx();
        let (url, got) = fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\nowners = [\"alex\"]\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "alex", WICKET, "spiffe://t/z/mf/a/alex").unwrap();
        f.commit("agent/mf-7-rq", Some("main"), "work");
        f.forge.request_review(&f.owner, "r", "agent/mf-7-rq", None, None).unwrap();
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0]["to"], "spiffe://t/z/mf/a/alex");
        assert_eq!((sent[0]["body"]["kind"].as_str(), sent[0]["body"]["branch"].as_str()), (Some("review_requested"), Some("agent/mf-7-rq")));
    }

    #[test]
    fn the_deployed_mf_toml_names_alex_and_a_failed_backup_reaches_him() {
        // mf-qiix: deploy/wicket/program/mf.toml had no [wake] owners, so a failed backup or a
        // crash restart told nobody. Loads the file as shipped (only the gateway swapped for a
        // stand-in), links alex, and sends a backup_failed notice the way backup.rs does.
        let text = include_str!("../deploy/wicket/program/mf.toml");
        let mut doc: toml::Value = toml::from_str(text).unwrap();
        let wake = doc.get_mut("wake").and_then(|w| w.as_table_mut()).expect("mf.toml has a [wake] table");
        assert_eq!(wake.get("owners").and_then(|o| o.as_array()).map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>()), Some(vec!["alex"]), "Alex is the only owner");
        let (url, got) = fake_gateway();
        wake.insert("gateway".into(), toml::Value::String(url));
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        std::fs::write(&root.config, toml::to_string(&doc).unwrap()).unwrap();
        // Unlinked, there is nobody to tell.
        assert!(!tell_owner(&root, "backup_failed", serde_json::json!({ "kind": "backup_failed" })));
        let c = crate::store::open(&root.dir).unwrap();
        crate::store::identity_set(&c, "alex", WICKET, "spiffe://t/z/mf/a/alex").unwrap();
        assert!(tell_owner(&root, "backup_failed", serde_json::json!({ "kind": "backup_failed", "error": "No space left on device" })));
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0]["to"], "spiffe://t/z/mf/a/alex");
        assert_eq!(sent[0]["body"]["kind"], "backup_failed");
    }

    #[test]
    fn quarantined_tests_tell_the_repos_watchers_where_they_failed_and_their_issue() {
        // mf-wqy.2: a test newly quarantined on main tells the watchers (and commit's people) with
        // the test, file:line and the Beads issue filed for it.
        let f = fx();
        let (url, got) = fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "watch1", WICKET, "spiffe://t/z/wicket-watch/a/watch1").unwrap();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "main_watchers = [\"watch1\"]\n");
        let sha = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
        let tests = vec![(crate::ci::FailedTest { test: "tests::slow".into(), classname: None, file: Some("src/lib.rs".into()), line: Some(8) }, Some("is-9".into()))];
        tests_quarantined(&f.forge.root, "r", &sha, 5, &tests);
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        let (to, b) = (sent[0]["to"].as_str().unwrap_or(""), &sent[0]["body"]);
        assert_eq!(to, "spiffe://t/z/wicket-watch/a/watch1");
        assert_eq!((b["kind"].as_str(), b["repo"].as_str(), b["sha"].as_str(), b["run"].as_u64()), (Some("test_quarantined"), Some("r"), Some(sha.as_str()), Some(5)), "{b}");
        assert_eq!((b["tests"][0]["test"].as_str(), b["tests"][0]["file"].as_str(), b["tests"][0]["line"].as_u64(), b["tests"][0]["issue"].as_str()), (Some("tests::slow"), Some("src/lib.rs"), Some(8), Some("is-9")), "{b}");
        assert_eq!(b["issues"][0], "is-9", "{b}");
    }

    #[test]
    fn a_changes_verdict_messages_the_branchs_owner_with_its_text_and_how_to_read_it() {
        // mf-wbi.2: a changes verdict goes to the branch's owner (latest review request, not the
        // last pusher), with its first lines and the command to read the whole review.
        let f = fx();
        let (url, got) = fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        crate::store::identity_set(&c, "someone-else", WICKET, "spiffe://t/z/x/a/someone-else").unwrap();
        let requester = Principal { user: "alex".into(), role: Role::Agent, agent: Some("dev1".into()), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        let branch = "feature/changes";
        let sha = f.commit(branch, Some("main"), "work");
        crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), "someone-else").unwrap();
        f.forge.request_review(&requester, "r", branch, None, None).unwrap();
        let text = (1..=15).map(|i| format!("{i}. line {i}")).collect::<Vec<_>>().join("\n");
        f.forge.review(&f.owner, "r", branch, "changes", Some(text)).unwrap();
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        let m = &sent[0];
        assert_eq!(m["to"], "spiffe://t/z/wicket-dev/a/dev1", "the requester is the owner, not the last pusher: {m:?}");
        let b = &m["body"];
        assert_eq!((b["kind"].as_str(), b["verdict"].as_str(), b["by"].as_str()), (Some("review"), Some("changes"), Some("alex")), "{b}");
        assert_eq!((b["branch"].as_str(), b["sha"].as_str(), b["owner"].as_str(), b["you"].as_str()), (Some(branch), Some(sha.as_str()), Some("dev1"), Some("owner")), "{b}");
        assert_eq!((b["read"].as_str(), b["truncated"].as_bool()), (Some("mf review show feature/changes"), Some(true)), "{b}");
        let comments = b["comments"].as_str().unwrap();
        assert!(comments.starts_with("1. line 1\n2. line 2") && !comments.contains("15. line 15"), "the first lines, not all of it: {b}");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(got.lock().unwrap().len(), 1, "nobody else was told: {:?}", got.lock().unwrap());
    }

    fn caller(agent: &str, session: Option<&str>) -> crate::caller::Caller {
        crate::caller::Caller { principal: format!("spiffe://t/t/default/z/z/a/{agent}"), session: session.map(str::to_string), run: None }
    }

    #[test]
    fn a_push_and_a_review_request_record_the_verified_caller_and_none_without_one() {
        // mf-dlf.7 (a): the caller wicket verified is kept per branch, by role.
        let f = fx();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let branch = "agent/mf-5-rec";
        f.commit(branch, Some("main"), "work");
        let full = format!("refs/heads/{branch}");
        f.forge.request_review(&f.owner, "r", branch, None, None).unwrap();
        assert_eq!(crate::store::branch_caller(&c, "r", &full, "requester").unwrap(), None, "no verified caller: nothing recorded");
        {
            let _g = crate::caller::serving(Some(caller("dev1", Some("s1"))));
            f.forge.request_review(&f.owner, "r", branch, Some("again".into()), None).unwrap();
        }
        assert_eq!(crate::store::branch_caller(&c, "r", &full, "requester").unwrap(), Some(("spiffe://t/t/default/z/z/a/dev1".into(), Some("s1".into()))));
        crate::hook_commands::record_pusher_caller(&f.forge.root.dir, "r", &full, Some("spiffe://t/t/default/z/z/a/dev2".into()), Some("s9".into()));
        assert_eq!(crate::store::branch_caller(&c, "r", &full, "pusher").unwrap(), Some(("spiffe://t/t/default/z/z/a/dev2".into(), Some("s9".into()))));
        crate::hook_commands::record_pusher_caller(&f.forge.root.dir, "r", &full, None, None);
        crate::hook_commands::record_pusher_caller(&f.forge.root.dir, "r", &full, Some(String::new()), None);
        assert_eq!(crate::store::branch_caller(&c, "r", &full, "pusher").unwrap().unwrap().0, "spiffe://t/t/default/z/z/a/dev2", "an absent caller leaves the last one");
    }

    #[test]
    fn the_requesters_session_is_told_before_the_pushers_and_both_before_the_old_rules() {
        // mf-dlf.7 (c), through a merge notice: requester session, then pusher session, then the
        // requester/assignee/pusher rules and their linked identity.
        let f = fx();
        let (url, got) = fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\nsessions = true\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        let route = |branch: &str| {
            let full = format!("refs/heads/{branch}");
            route_of(&f.forge.root, &c, "r", &full, Some("mf-5")).map(|(_, to)| to)
        };
        let branch = "agent/mf-5-order";
        f.commit(branch, Some("main"), "work");
        let full = format!("refs/heads/{branch}");
        crate::store::set_branch_owner(&c, "r", &full, "dev1").unwrap();
        assert_eq!(route(branch).as_deref(), Some("spiffe://t/z/wicket-dev/a/dev1"), "the old rules, as before");
        crate::store::set_branch_caller(&c, "r", &full, "pusher", "spiffe://t/t/default/z/z/a/pusher", Some("ps"), false).unwrap();
        assert_eq!(route(branch).as_deref(), Some("spiffe://t/t/default/z/z/a/pusher#ps"), "the pusher's session beats the rules");
        crate::store::set_branch_caller(&c, "r", &full, "requester", "spiffe://t/t/default/z/z/a/req", Some("rs"), false).unwrap();
        assert_eq!(route(branch).as_deref(), Some("spiffe://t/t/default/z/z/a/req#rs"), "the requester's beats the pusher's");
        // The wire: the session and the fallback to the agent.
        assert_eq!(send_args("spiffe://x#rs", &serde_json::json!({})), serde_json::json!({ "to": "spiffe://x", "body": {}, "session": "rs", "if_gone": "agent" }));
        assert_eq!(send_args("spiffe://x", &serde_json::json!({})), serde_json::json!({ "to": "spiffe://x", "body": {} }));
        // With sessions off (wicket not at protocol 51), the agent only.
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        assert_eq!(route(branch).as_deref(), Some("spiffe://t/t/default/z/z/a/req"));
        let _ = got;
    }

    #[test]
    fn two_sessions_sharing_one_token_hear_only_their_own_branchs_notices() {
        // mf-dlf.7 (d): two sessions of one agent request review on two branches with one mf token;
        // each branch's changes verdict goes to the session that asked for it, nobody else's.
        let f = fx();
        let (url, got) = fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\nsessions = true\n")).unwrap();
        for (branch, session) in [("agent/mf-6-a", "sess-a"), ("agent/mf-7-b", "sess-b")] {
            f.commit(branch, Some("main"), branch);
            let _g = crate::caller::serving(Some(caller("dev1", Some(session))));
            f.forge.request_review(&f.owner, "r", branch, None, None).unwrap();
        }
        f.forge.review(&f.owner, "r", "agent/mf-6-a", "changes", Some("fix a".into())).unwrap();
        let sent = crate::testfx::messages(&got, 1);
        std::thread::sleep(Duration::from_millis(300));
        let sent2 = got.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent2.len(), 1, "one notice, to one session: {sent2:?}");
        assert_eq!((sent[0]["to"].as_str(), sent[0]["session"].as_str(), sent[0]["if_gone"].as_str()), (Some("spiffe://t/t/default/z/z/a/dev1"), Some("sess-a"), Some("agent")), "{:?}", sent[0]);
        f.forge.review(&f.owner, "r", "agent/mf-7-b", "changes", Some("fix b".into())).unwrap();
        let sent = crate::testfx::messages(&got, 2);
        assert_eq!(sent[1]["session"].as_str(), Some("sess-b"), "{sent:?}");
        assert_eq!(sent[1]["body"]["branch"].as_str(), Some("agent/mf-7-b"));
    }

    #[test]
    fn a_re_request_after_changes_goes_only_to_the_reviewer_session_that_gave_the_first_verdict() {
        // mf-dlf.7 (e): a configured reviewer's first verdict records its (agent, session); the next
        // request on the branch is told to that session in place of its agent's default one, and
        // still to the other reviewers. A verdict from anyone else records nothing and a later
        // reviewer's doesn't move it.
        let f = fx();
        let (url, got) = fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\nsessions = true\n")).unwrap();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\", \"rev2\"]\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "rev1", WICKET, "spiffe://t/z/wicket-review/a/rev1").unwrap();
        crate::store::identity_set(&c, "rev2", WICKET, "spiffe://t/z/wicket-review/a/rev2").unwrap();
        let as_agent = |a: &str| Principal { user: "alex".into(), role: Role::Agent, agent: Some(a.into()), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        // A reviewer's caller is its linked identity, as wicket's identity names it.
        let rev_caller = |a: &str, s: &str| crate::caller::Caller { principal: format!("spiffe://t/z/wicket-review/a/{a}"), session: Some(s.into()), run: None };
        let branch = "agent/mf-8-rr";
        let full = format!("refs/heads/{branch}");
        f.commit(branch, Some("main"), "work");
        f.forge.request_review(&f.owner, "r", branch, None, None).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(got.lock().unwrap().is_empty(), "the first request wakes no standing reviewer (mf-dlf.8): {:?}", got.lock().unwrap());
        // The branch's own author, or any other token, is no reviewer: its verdict records nothing.
        {
            let _g = crate::caller::serving(Some(caller("author", Some("as"))));
            f.forge.review(&as_agent("author"), "r", branch, "changes", Some("my own note".into())).unwrap();
        }
        assert_eq!(crate::store::branch_caller(&c, "r", &full, "reviewer").unwrap(), None, "a non-reviewer's verdict captures nothing");
        {
            let _g = crate::caller::serving(Some(rev_caller("rev2", "rv-1")));
            f.forge.review(&as_agent("rev2"), "r", branch, "changes", Some("fix it".into())).unwrap();
        }
        {
            let _g = crate::caller::serving(Some(rev_caller("rev1", "rv-9")));
            f.forge.review(&as_agent("rev1"), "r", branch, "changes", Some("and this".into())).unwrap();
        }
        assert_eq!(crate::store::branch_caller(&c, "r", &full, "reviewer").unwrap(), Some(("spiffe://t/z/wicket-review/a/rev2".into(), Some("rv-1".into()))), "the first reviewer verdict's session stays");
        std::thread::sleep(Duration::from_millis(500));
        let before = got.lock().unwrap().len();
        f.commit(branch, Some(branch), "more");
        f.forge.request_review(&f.owner, "r", branch, None, None).unwrap();
        crate::testfx::messages(&got, before + 1);
        std::thread::sleep(Duration::from_millis(500));
        let all = got.lock().unwrap().clone();
        let mut new: Vec<(String, Option<String>)> = all[before..].iter().filter(|m| m["body"]["kind"] == "review_requested").map(|m| (m["to"].as_str().unwrap().to_string(), m["session"].as_str().map(str::to_string))).collect();
        new.sort();
        assert_eq!(new, vec![("spiffe://t/z/wicket-review/a/rev2".to_string(), Some("rv-1".to_string()))], "only the branch's own reviewer session hears it, no standing reviewer: {all:?}");
    }

    #[test]
    fn a_requester_with_no_wicket_identity_passes_the_notice_to_the_next_owner_who_has_one() {
        // 2026-12-17: mf's devs share the mf-dev token, so the review requester (the first owner
        // candidate) is mf-dev, which is no live agent. Its changes verdict went nowhere while the
        // branch's real owner, reachable further down the rule, never heard.
        let f = fx();
        let (url, got) = fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "mfpi1", WICKET, "spiffe://t/z/mf-dev-pi/a/mfpi1").unwrap();
        let shared = Principal { user: "mf-dev".into(), role: Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        let branch = "feature/shared-token";
        f.commit(branch, Some("main"), "work");
        crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), "mfpi1").unwrap();
        f.forge.request_review(&shared, "r", branch, None, None).unwrap();
        f.forge.review(&f.owner, "r", branch, "changes", Some("1. fix it".into())).unwrap();
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "the notice reaches someone: {sent:?}");
        assert_eq!(sent[0]["to"], "spiffe://t/z/mf-dev-pi/a/mfpi1", "{:?}", sent[0]);
        assert_eq!(sent[0]["body"]["owner"], "mfpi1", "{:?}", sent[0]);
    }

    #[test]
    fn an_approved_branch_conflicting_with_main_tells_its_owner_once_per_main_move_naming_conflicts() {
        // mf-wbi.2: main moves past an approved branch and it conflicts: its owner hears once per
        // main move, naming conflicting files, and not again on every poll for the same head and
        // main.
        let f = fx();
        let (url, got) = fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        let branch = "feature/behind";
        crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), "dev1").unwrap();
        let head = f.commit_file(branch, Some("main"), "clash", "mine");
        f.forge.review(&f.owner, "r", branch, "approve", None).unwrap();
        let main_head = || crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
        let old_main = main_head();
        // Main moves with a conflicting file: the branch can no longer merge as is.
        let a = f.commit_file("agent/mf-30-clash", Some("main"), "clash", "theirs");
        f.note_on(&a, "refs/heads/agent/mf-30-clash", "pass", 1, "2026-12-09T10:00:00Z");
        f.forge.merge(&f.owner, "r", "agent/mf-30-clash").unwrap();
        let main1 = main_head();
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        let m = &sent[0];
        assert_eq!(m["to"], "spiffe://t/z/wicket-dev/a/dev1", "{m:?}");
        let b = &m["body"];
        assert_eq!(
            (b["kind"].as_str(), b["branch"].as_str(), b["sha"].as_str(), b["main"].as_str(), b["needs"].as_str()),
            (Some("behind_main"), Some(branch), Some(head.as_str()), Some(main1.as_str()), Some("conflicts")),
            "{b}"
        );
        assert_eq!((b["conflicts"].clone(), b["behind"].as_u64()), (serde_json::json!(["clash"]), Some(1)), "{b}");
        assert!(b["why"].as_str().unwrap().contains("clash"), "{b}");
        assert_eq!(b["read"].as_str(), Some("mf status feature/behind"), "{b}");
        // Neither repeated calls (polls) nor buying a queue read tell again for this head and main.
        crate::wake::main_moved(&f.forge.root, "r", &main1, Some(&old_main), None);
        crate::wake::main_moved(&f.forge.root, "r", &main1, Some(&old_main), None);
        let _ = f.forge.queue(Some("r"));
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(got.lock().unwrap().len(), 1, "once per main move, not every poll: {:?}", got.lock().unwrap());
        // Main moves again, still conflicting: the same head hears again for the new main, naming it.
        let bsha = f.commit_file("agent/mf-31-later", Some(&main1), "later", "more");
        f.note_on(&bsha, "refs/heads/agent/mf-31-later", "pass", 2, "2026-12-09T10:05:00Z");
        f.forge.merge(&f.owner, "r", "agent/mf-31-later").unwrap();
        let main2 = main_head();
        let sent = crate::testfx::messages(&got, 2);
        assert_eq!(sent.len(), 2, "{sent:?}");
        let b = &sent[1]["body"];
        assert_eq!(
            (b["kind"].as_str(), b["sha"].as_str(), b["main"].as_str(), b["needs"].as_str()),
            (Some("behind_main"), Some(head.as_str()), Some(main2.as_str()), Some("conflicts")),
            "{b}"
        );
        assert_eq!(b["conflicts"], serde_json::json!(["clash"]), "{b}");
        assert!(b["why"].as_str().unwrap().contains("clash"), "{b}");
    }

    #[test]
    fn an_approved_branch_only_behind_main_sends_nothing() {
        // mf-wbi.2: a branch only behind main is the queue's to rebase: it is not messaged here.
        let f = fx();
        let (url, got) = fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        crate::store::set_branch_owner(&c, "r", "refs/heads/feature/behind", "dev1").unwrap();
        f.commit_file("feature/behind", Some("main"), "behind.txt", "branch");
        f.forge.review(&f.owner, "r", "feature/behind", "approve", None).unwrap();
        let old_main = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
        let a = f.commit_file("agent/mf-30-clash", Some("main"), "clash", "theirs");
        f.note_on(&a, "refs/heads/agent/mf-30-clash", "pass", 1, "2026-12-09T10:00:00Z");
        f.forge.merge(&f.owner, "r", "agent/mf-30-clash").unwrap();
        let main1 = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
        crate::wake::main_moved(&f.forge.root, "r", &main1, Some(&old_main), None);
        let _ = f.forge.queue(Some("r"));
        std::thread::sleep(Duration::from_millis(500));
        assert!(got.lock().unwrap().is_empty(), "nobody was told: {:?}", got.lock().unwrap());
    }

    /// A fixture whose branches are owned by dev1 (linked to wicket), with a fake gateway.
    fn conflict_fixture() -> (crate::testfx::Fx, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>, rusqlite::Connection) {
        let f = fx();
        let (url, got) = fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        (f, got, c)
    }

    /// Merges `branch` (one commit writing `file` from main) onto main; main's new head.
    fn merge_one(f: &crate::testfx::Fx, branch: &str, file: &str, body: &str, run: u64) -> String {
        let main = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
        let sha = f.commit_file(branch, Some(&main), file, body);
        f.note_on(&sha, &format!("refs/heads/{branch}"), "pass", run, "2026-12-21T10:00:00Z");
        f.forge.merge(&f.owner, "r", branch).unwrap();
        crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap()
    }

    #[test]
    fn a_merge_that_makes_a_queued_branch_conflict_tells_its_agent_once_naming_the_files_and_the_merge() {
        // mf-agda (Alex 2026-12-21): wicket's wk-1hknd.2 and wk-8q46x.3 were dropped for conflicts
        // only at their turn. A merge that makes a queued branch conflict tells its agent at once,
        // naming the files and the merge; a queued branch that stays clean hears nothing, and
        // neither does a repeat check or a later merge while it conflicts on the same files.
        let (f, got, c) = conflict_fixture();
        for b in ["agent/mf-40-queued", "agent/mf-41-clean"] {
            crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{b}"), "dev1").unwrap();
        }
        let head = f.commit_file("agent/mf-40-queued", Some("main"), "clash", "mine");
        f.commit_file("agent/mf-41-clean", Some("main"), "clean.txt", "mine");
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/mf-40-queued".to_string(), "agent/mf-41-clean".to_string()], true).unwrap();
        let old_main = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
        let main1 = merge_one(&f, "agent/mf-30-clash", "clash", "theirs", 1);
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "only the conflicting branch hears: {sent:?}");
        assert_eq!(sent[0]["to"], "spiffe://t/z/wicket-dev/a/dev1", "{:?}", sent[0]);
        let b = &sent[0]["body"];
        assert_eq!(
            (b["kind"].as_str(), b["branch"].as_str(), b["sha"].as_str(), b["queued"].as_bool(), b["needs"].as_str()),
            (Some("behind_main"), Some("agent/mf-40-queued"), Some(head.as_str()), Some(true), Some("conflicts")),
            "{b}"
        );
        assert_eq!(b["conflicts"], serde_json::json!(["clash"]), "{b}");
        assert_eq!(b["caused_by"], serde_json::json!({ "branch": "agent/mf-30-clash", "sha": main1 }), "the merge that caused it: {b}");
        let why = b["why"].as_str().unwrap();
        assert!(why.contains("clash") && why.contains("agent/mf-30-clash"), "{why}");
        // A repeat check for the same main, and a later merge elsewhere while it still conflicts
        // on the same file, say nothing.
        crate::wake::main_moved(&f.forge.root, "r", &main1, Some(&old_main), Some("refs/heads/agent/mf-30-clash"));
        merge_one(&f, "agent/mf-31-other", "other.txt", "x", 2);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(got.lock().unwrap().len(), 1, "once per new conflict: {:?}", got.lock().unwrap());
    }

    #[test]
    fn a_review_waiting_branch_hears_of_a_new_conflict_but_not_one_it_already_had() {
        // mf-agda: a branch waiting for review hears when a merge makes it conflict. One that
        // already conflicted on the same files before the merge hears nothing (no change), and a
        // branch that went clean and conflicts again hears again.
        let (f, got, c) = conflict_fixture();
        let waiting = "agent/mf-42-waiting";
        crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{waiting}"), "dev1").unwrap();
        f.commit_file(waiting, Some("main"), "clash", "mine");
        f.forge.request_review(&f.owner, "r", waiting, None, None).unwrap();
        let main1 = merge_one(&f, "agent/mf-30-clash", "clash", "theirs", 1);
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        let b = &sent[0]["body"];
        assert_eq!(b["caused_by"]["sha"].as_str(), Some(main1.as_str()), "{b}");
        assert_eq!((b["branch"].as_str(), b["queued"].as_bool(), b["caused_by"]["branch"].as_str()), (Some(waiting), Some(false), Some("agent/mf-30-clash")), "{b}");
        // A second branch asks for review already conflicting with main; an unrelated merge then
        // changes nothing for it.
        let late = "agent/mf-43-late";
        crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{late}"), "dev1").unwrap();
        f.commit_file(late, Some("main"), "clash", "also mine");
        f.forge.request_review(&f.owner, "r", late, None, None).unwrap();
        merge_one(&f, "agent/mf-31-other", "other.txt", "x", 2);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(got.lock().unwrap().len(), 1, "no new conflict for either: {:?}", got.lock().unwrap());
        // The waiting branch merges main in and resolves (clean), then a merge makes it conflict
        // on another file: that is new, and it hears.
        f.git(&["checkout", "-q", waiting]);
        let main2 = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
        f.git(&["merge", "-q", "-X", "theirs", "-m", "merge main", &main2]);
        f.publish(waiting);
        merge_one(&f, "agent/mf-32-noop", "noop.txt", "x", 3);
        std::thread::sleep(Duration::from_millis(300));
        f.git(&["checkout", "-q", waiting]);
        f.commit_file(waiting, None, "second", "mine");
        f.forge.request_review(&f.owner, "r", waiting, None, None).unwrap();
        merge_one(&f, "agent/mf-33-second", "second", "theirs", 4);
        let sent = crate::testfx::messages(&got, 2);
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert_eq!((sent[1]["body"]["branch"].as_str(), sent[1]["body"]["conflicts"].clone()), (Some(waiting), serde_json::json!(["second"])), "{:?}", sent[1]);
    }

    #[test]
    fn an_owner_not_linked_yet_is_told_after_linking_for_the_same_main_move() {
        // mf-wbi.2: a missing wicket identity must not burn the (repo, ref, head, main) mark;
        // only a queued message does, so the same main move is retried once the owner is linked.
        let f = fx();
        let (url, got) = fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let branch = "feature/late";
        crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), "dev1").unwrap();
        let head = f.commit_file(branch, Some("main"), "clash", "mine");
        f.forge.review(&f.owner, "r", branch, "approve", None).unwrap();
        let old_main = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
        let a = f.commit_file("agent/mf-30-clash", Some("main"), "clash", "theirs");
        f.note_on(&a, "refs/heads/agent/mf-30-clash", "pass", 1, "2026-12-09T10:00:00Z");
        f.forge.merge(&f.owner, "r", "agent/mf-30-clash").unwrap();
        let main1 = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
        crate::store::identity_set(&c, "dev1", WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        crate::wake::main_moved(&f.forge.root, "r", &main1, Some(&old_main), None);
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "retried for the same main once linked: {sent:?}");
        assert_eq!((sent[0]["to"].as_str(), sent[0]["body"]["sha"].as_str(), sent[0]["body"]["main"].as_str()), (Some("spiffe://t/z/wicket-dev/a/dev1"), Some(head.as_str()), Some(main1.as_str())), "{sent:?}");
        assert_eq!(sent[0]["body"]["conflicts"], serde_json::json!(["clash"]), "{sent:?}");
    }

    #[test]
    fn an_unlinked_owner_keeps_the_mark_free_and_two_overlapping_calls_tell_an_approved_branchs_owner_once() {
        two_overlapping_calls_tell_once(true);
    }

    #[test]
    fn two_overlapping_calls_tell_the_owner_of_a_branch_in_review_once_per_conflict() {
        two_overlapping_calls_tell_once(false);
    }

    fn two_overlapping_calls_tell_once(approved: bool) {
        // The hook and the claim log are process-wide: one of these at a time (their fixtures
        // share commit ids).
        static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        CLAIMED.lock().unwrap().clear();
        // mf-msr9: two main_moved calls for one main move (the merge's own thread and a later call)
        // both saw a linked owner with no mark and both sent. The mark is claimed atomically; the
        // hook holds both calls between their check and their claim, no sleeps.
        let f = fx();
        let (url, got) = fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let branch = "feature/late";
        crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), "dev1").unwrap();
        f.commit_file(branch, Some("main"), "clash", "mine");
        if approved {
            f.forge.review(&f.owner, "r", branch, "approve", None).unwrap();
        } else {
            f.forge.request_review(&f.owner, "r", branch, None, None).unwrap();
        }
        let old_main = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
        let a = f.commit_file("agent/mf-30-clash", Some("main"), "clash", "theirs");
        f.note_on(&a, "refs/heads/agent/mf-30-clash", "pass", 1, "2026-12-09T10:00:00Z");
        // Merged straight in git, so no thread of the merge races this test.
        let o = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", crate::base::MAIN, &a]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let main1 = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
        let gw = crate::wake::gateway(&f.forge.root).unwrap();
        // Unlinked: nothing is told and the mark stays free.
        main_moved_now(&f.forge.root, &gw, "r", &main1, Some(&old_main), None);
        assert!(got.lock().unwrap().is_empty(), "{:?}", got.lock().unwrap());
        crate::store::identity_set(&c, "dev1", WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        // Both calls meet between their check and their claim; a few seconds at most, so a
        // regression fails the test rather than hanging it.
        let arrived = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let a2 = arrived.clone();
        let mine = main1.clone();
        *BEFORE_CLAIM.lock().unwrap() = Some(std::sync::Arc::new(Box::new(move |m: &str| {
            if m != mine {
                return;
            }
            a2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let until = std::time::Instant::now() + Duration::from_secs(5);
            while a2.load(std::sync::atomic::Ordering::SeqCst) < 2 && std::time::Instant::now() < until {
                std::thread::yield_now();
            }
        })));
        std::thread::scope(|sc| {
            for _ in 0..2 {
                sc.spawn(|| main_moved_now(&f.forge.root, &gw, "r", &main1, Some(&old_main), None));
            }
        });
        *BEFORE_CLAIM.lock().unwrap() = None;
        assert_eq!(arrived.load(std::sync::atomic::Ordering::SeqCst), 2, "both calls reached the claim");
        let claims = CLAIMED.lock().unwrap().iter().filter(|(m, _)| *m == main1).count();
        assert_eq!(claims, 1, "one of two overlapping calls claims the mark: {:?}", CLAIMED.lock().unwrap());
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "told once: {sent:?}");
        // A third call finds the mark.
        main_moved_now(&f.forge.root, &gw, "r", &main1, Some(&old_main), None);
        assert_eq!(CLAIMED.lock().unwrap().iter().filter(|(m, _)| *m == main1).count(), 1);
    }

    #[test]
    fn a_failing_branch_run_tells_its_owner_with_the_failing_job_and_log_command_once_per_head() {
        // mf-wbi.3: a branch head's CI result reaches its owner once, with the failing job, the
        // first lines of failure, and the command to read the log; a moved head hears nothing.
        let f = fx();
        let (url, got) = fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        let branch = "agent/mf-8-fail";
        let sha = f.commit(branch, Some("main"), "work");
        crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), "dev1").unwrap();
        f.note_on(&sha, &format!("refs/heads/{branch}"), "fail", 5, "2026-12-17T10:00:00Z");
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        crate::wake::ci_finished(&f.forge.root, "r", &format!("refs/heads/{branch}"), &note);
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        let m = &sent[0];
        assert_eq!(m["to"], "spiffe://t/z/wicket-dev/a/dev1", "{m:?}");
        let b = &m["body"];
        assert_eq!(
            (b["kind"].as_str(), b["repo"].as_str(), b["branch"].as_str(), b["issue"].as_str(), b["sha"].as_str(), b["status"].as_str()),
            (Some("ci_finished"), Some("r"), Some(branch), Some("mf-8"), Some(sha.as_str()), Some("fail")),
            "{b}"
        );
        assert_eq!(b["jobs"][0]["job"], "ci/test", "{b}");
        assert!(b["jobs"][0]["summary"].as_str().unwrap().contains("step 3"), "{b}");
        assert_eq!((b["log"].as_str(), b["read"].as_str()), (Some("mf ci log 5"), Some("mf ci log 5")), "{b}");
        assert_eq!((b["owner"].as_str(), b["you"].as_str()), (Some("dev1"), Some("owner")), "{b}");
        // Once per head: a second call for the same head says nothing.
        crate::wake::ci_finished(&f.forge.root, "r", &format!("refs/heads/{branch}"), &note);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(got.lock().unwrap().len(), 1, "once per head: {:?}", got.lock().unwrap());
        // A head that has since moved is not told about its old run.
        let moved = "agent/mf-8-moved";
        let old = f.commit(moved, Some("main"), "old");
        let old_note: CiNote = serde_json::from_value(serde_json::json!({
            "status": "pass", "run": 6, "sha": old, "ref": format!("refs/heads/{moved}"),
            "started": "2026-12-17T10:00:00Z", "log": "mf ci log 6",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "" }],
        }))
        .unwrap();
        f.commit_file(moved, None, "newer.txt", "moved on");
        crate::wake::ci_finished(&f.forge.root, "r", &format!("refs/heads/{moved}"), &old_note);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(got.lock().unwrap().len(), 1, "a moved head is not told: {:?}", got.lock().unwrap());
    }

    #[test]
    fn a_green_head_asks_the_reviewers_itself_once_and_draft_opts_out() {
        // mf-wbi.3: a green head with no verdict is review requested itself, with the commit
        // message as notes; a draft opts out; -m on an existing request only adds notes, no
        // second message.
        let f = fx();
        let (url, got) = fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "rev1", WICKET, "spiffe://t/z/wicket-review/a/rev1").unwrap();
        let branch = "agent/mf-9-green";
        f.commit_file(branch, Some("main"), "work.txt", "x");
        f.git(&["commit", "--amend", "-q", "-m", "add the feature", "-m", "tested: unit"]);
        let sha = f.publish(branch);
        assert!(f.forge.auto_request_review("r", &format!("refs/heads/{branch}"), &sha).unwrap());
        std::thread::sleep(Duration::from_millis(400));
        assert!(got.lock().unwrap().is_empty(), "no standing reviewer is woken (mf-dlf.8): {:?}", got.lock().unwrap());
        // It shows as requested, with the head commit's message as its notes.
        let row = f.forge.queue(Some("r")).unwrap().as_array().unwrap().iter().find(|r| r["ref"] == format!("refs/heads/{branch}")).cloned().unwrap();
        assert_eq!((row["requested"].as_bool(), row["note"].as_str()), (Some(true), Some("add the feature\n\ntested: unit")), "{row}");
        assert_eq!(f.forge.review_show("r", branch).unwrap()["requested"], true);
        // Once per head: a rerun or sweep doesn't request again or message again.
        assert!(!f.forge.auto_request_review("r", &format!("refs/heads/{branch}"), &sha).unwrap());
        std::thread::sleep(Duration::from_millis(400));
        assert!(got.lock().unwrap().is_empty(), "once per head: {:?}", got.lock().unwrap());
        // -m on an already requested head only updates its notes, with no second message.
        let v = f.forge.request_review(&f.owner, "r", branch, Some("tested: full suite".into()), None).unwrap();
        assert_eq!(v["already"], true, "{v}");
        let row = f.forge.queue(Some("r")).unwrap().as_array().unwrap().iter().find(|r| r["ref"] == format!("refs/heads/{branch}")).cloned().unwrap();
        assert_eq!(row["note"], "tested: full suite", "{row}");
        std::thread::sleep(Duration::from_millis(400));
        assert!(got.lock().unwrap().is_empty(), "-m adds notes without a message: {:?}", got.lock().unwrap());
        // A draft green head asks nobody; a new head (draft cleared) does; an explicit request
        // ends a draft too.
        let draft = "agent/mf-10-draft";
        let draft_sha = f.commit_file(draft, Some("main"), "wip.txt", "wip");
        let v = f.forge.review_draft(&f.owner, "r", draft, true).unwrap();
        assert_eq!((v["draft"].as_bool(), v["sha"].as_str()), (Some(true), Some(draft_sha.as_str())), "{v}");
        assert!(!f.forge.auto_request_review("r", &format!("refs/heads/{draft}"), &draft_sha).unwrap());
        std::thread::sleep(Duration::from_millis(400));
        assert!(got.lock().unwrap().is_empty(), "a draft green head tells nobody: {:?}", got.lock().unwrap());
        // Pushing a new head starts undrafted; its green CI requests review.
        let next = f.commit_file(draft, None, "next.txt", "next");
        assert!(f.forge.auto_request_review("r", &format!("refs/heads/{draft}"), &next).unwrap());
        // An explicit request on a draft head ends the draft.
        let draft2 = "agent/mf-10-draft2";
        f.commit_file(draft2, Some("main"), "wip2.txt", "wip");
        f.forge.review_draft(&f.owner, "r", draft2, true).unwrap();
        let v = f.forge.request_review(&f.owner, "r", draft2, None, None).unwrap();
        assert_eq!(v["already"], false, "{v}");
        std::thread::sleep(Duration::from_millis(400));
        assert!(got.lock().unwrap().is_empty(), "{:?}", got.lock().unwrap());
        assert_eq!(f.forge.review_show("r", draft2).unwrap()["requested"], true);
    }


    type Asked = std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>;
    type Got = std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>;

    /// A branch owned by dev1 (linked to wicket), one commit off main, with a fake gateway whose
    /// `principals` answers `reply`.
    fn green_case(branch: &str, reply: crate::testfx::PrincipalsReply) -> (Fx, String, Got, Asked, String) {
        let f = fx();
        let (url, got, asked) = crate::testfx::fake_gateway_principals(reply);
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        let sha = f.commit(branch, Some("main"), "work");
        crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), "dev1").unwrap();
        (f, sha, got, asked, url)
    }

    fn dev1_principal() -> Principal {
        Principal { user: "alex".into(), role: Role::Agent, agent: Some("dev1".into()), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false }
    }

    fn principals_list(id: &str, state: &str) -> crate::testfx::PrincipalsReply {
        crate::testfx::PrincipalsReply::Answer(serde_json::json!({
            "you": "spiffe://t/z/mf/a/mf",
            "principals": [{ "id": id, "kind": "agent", "agent": "dev1", "state": state, "may_send_to": true, "may_hear_from": true }],
        }))
    }

    fn wait_until(what: &str, f: impl Fn() -> bool) {
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(std::time::Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn skipped_lines(branch: &str) -> Vec<String> {
        SKIPPED_LOG.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|l| l.contains(branch)).cloned().collect()
    }

    fn sent_lines(what: &str) -> Vec<String> {
        SENT_LOG.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|l| l.contains(what)).cloned().collect()
    }

    /// The `ci_finished` notices sent at the fake gateway, ignoring any review notices.
    fn ci_finished_messages(got: &Got) -> Vec<serde_json::Value> {
        got.lock().unwrap().iter().filter(|m| m["body"]["kind"].as_str() == Some("ci_finished")).cloned().collect()
    }

    /// Waits (up to 30 s) for `n` `ci_finished` notices, then gives them.
    fn wait_ci_finished(got: &Got, n: usize) -> Vec<serde_json::Value> {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let sent = ci_finished_messages(got);
            if sent.len() >= n || std::time::Instant::now() >= deadline {
                return sent;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn pass_note(f: &Fx, branch: &str, sha: &str, run: u64) -> CiNote {
        let full = format!("refs/heads/{branch}");
        f.note_on(sha, &full, "pass", run, "2026-12-24T10:00:00Z");
        f.forge.ci_note(&f.bare, sha).unwrap().unwrap()
    }

    #[test]
    fn a_green_run_with_review_requested_does_not_wake_a_hibernated_agent() {
        let branch = "agent/mf-iro0-green-review-sleep";
        let (f, sha, got, asked, _url) = green_case(branch, principals_list("spiffe://t/z/wicket-dev/a/dev1", "hibernated"));
        f.forge.request_review(&dev1_principal(), "r", branch, None, None).unwrap();
        let full = format!("refs/heads/{branch}");
        let note = pass_note(&f, branch, &sha, 41);
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        wait_until("the skipped notice is logged", || !skipped_lines(branch).is_empty());
        std::thread::sleep(Duration::from_millis(300));
        assert!(ci_finished_messages(&got).is_empty(), "nothing is sent: {:?}", got.lock().unwrap());
        assert_eq!(asked.lock().unwrap().len(), 1, "one principals lookup");
        let lines = skipped_lines(branch);
        assert_eq!(lines.len(), 1, "one log line: {lines:?}");
        assert!(lines[0].contains("hibernated") && lines[0].contains("review requested"), "{}", lines[0]);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::ci_finished_told(&c, "r", &full, &sha).unwrap(), "marked told so it is not sent late");
        // A later call for the same head must not send it late.
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        std::thread::sleep(Duration::from_millis(300));
        assert!(ci_finished_messages(&got).is_empty(), "not sent late: {:?}", got.lock().unwrap());
    }

    #[test]
    fn a_green_run_with_review_requested_reaches_a_running_agent() {
        let branch = "agent/mf-iro0-green-review-awake";
        let (f, sha, got, asked, _url) = green_case(branch, principals_list("spiffe://t/z/wicket-dev/a/dev1", "running"));
        f.forge.request_review(&dev1_principal(), "r", branch, None, None).unwrap();
        let full = format!("refs/heads/{branch}");
        let note = pass_note(&f, branch, &sha, 42);
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        let sent = wait_ci_finished(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!((sent[0]["to"].as_str(), sent[0]["body"]["kind"].as_str(), sent[0]["body"]["status"].as_str()), (Some("spiffe://t/z/wicket-dev/a/dev1"), Some("ci_finished"), Some("pass")), "{sent:?}");
        assert_eq!(asked.lock().unwrap().len(), 1, "one principals lookup");
        assert!(skipped_lines(branch).is_empty(), "nothing skipped");
        wait_until("the reason it sent is logged", || !sent_lines(branch).is_empty());
        assert!(sent_lines(branch)[0].contains("sending ci_finished") && sent_lines(branch)[0].contains("state running"), "{:?}", sent_lines(branch));
    }

    #[test]
    fn a_green_run_with_queue_when_green_does_not_wake_a_hibernated_agent() {
        let branch = "agent/mf-iro0-green-wg-sleep";
        let (f, sha, got, asked, _url) = green_case(branch, principals_list("spiffe://t/z/wicket-dev/a/dev1", "hibernated"));
        let full = format!("refs/heads/{branch}");
        f.note_on(&sha, &full, "running", 43, "2026-12-24T09:00:00Z");
        let (added, pending) = crate::merge_queue::add_when_green(&f.forge, &f.owner, "r", &[branch.to_string()]).unwrap();
        assert!(added.is_empty() && pending.len() == 1, "the when-green request is recorded: {added:?} {pending:?}");
        let note = pass_note(&f, branch, &sha, 43);
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        wait_until("the skipped notice is logged", || !skipped_lines(branch).is_empty());
        std::thread::sleep(Duration::from_millis(300));
        assert!(ci_finished_messages(&got).is_empty(), "nothing is sent: {:?}", got.lock().unwrap());
        assert_eq!(asked.lock().unwrap().len(), 1, "one principals lookup");
        let lines = skipped_lines(branch);
        assert_eq!(lines.len(), 1, "one log line: {lines:?}");
        assert!(lines[0].contains("queue when green"), "{}", lines[0]);
    }

    #[test]
    fn a_green_run_with_neither_review_nor_when_green_reaches_a_hibernated_agent() {
        let branch = "agent/mf-iro0-green-plain";
        let (f, sha, got, asked, _url) = green_case(branch, principals_list("spiffe://t/z/wicket-dev/a/dev1", "hibernated"));
        let full = format!("refs/heads/{branch}");
        let note = pass_note(&f, branch, &sha, 44);
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        let sent = wait_ci_finished(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!((sent[0]["to"].as_str(), sent[0]["body"]["status"].as_str()), (Some("spiffe://t/z/wicket-dev/a/dev1"), Some("pass")), "{sent:?}");
        assert!(asked.lock().unwrap().is_empty(), "no lookup when neither record exists");
    }

    #[test]
    fn a_review_request_on_an_older_head_does_not_suppress_a_green_run() {
        let branch = "agent/mf-iro0-green-old-review";
        let (f, old, got, _, _url) = green_case(branch, principals_list("spiffe://t/z/wicket-dev/a/dev1", "hibernated"));
        f.forge.request_review(&dev1_principal(), "r", branch, None, None).unwrap();
        let sha = f.commit(branch, None, "newer");
        assert_ne!(old, sha);
        let full = format!("refs/heads/{branch}");
        let note = pass_note(&f, branch, &sha, 45);
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        let sent = wait_ci_finished(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!((sent[0]["body"]["sha"].as_str(), sent[0]["body"]["status"].as_str()), (Some(sha.as_str()), Some("pass")), "{sent:?}");
    }

    #[test]
    fn a_failed_run_with_review_requested_still_wakes_a_hibernated_agent() {
        let branch = "agent/mf-iro0-fail-review";
        let (f, sha, got, asked, _url) = green_case(branch, principals_list("spiffe://t/z/wicket-dev/a/dev1", "hibernated"));
        f.forge.request_review(&dev1_principal(), "r", branch, None, None).unwrap();
        let full = format!("refs/heads/{branch}");
        f.note_on(&sha, &full, "fail", 46, "2026-12-24T10:00:00Z");
        let note = f.forge.ci_note(&f.bare, &sha).unwrap().unwrap();
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        let sent = wait_ci_finished(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!((sent[0]["body"]["status"].as_str(), sent[0]["body"]["sha"].as_str()), (Some("fail"), Some(sha.as_str())), "{sent:?}");
        assert!(asked.lock().unwrap().is_empty(), "no lookup for a failed run");
    }

    #[test]
    fn a_failed_principals_call_sends_the_green_run_as_before() {
        let branch = "agent/mf-iro0-green-principals-fail";
        let (f, sha, got, asked, _url) = green_case(branch, crate::testfx::PrincipalsReply::Fail);
        f.forge.request_review(&dev1_principal(), "r", branch, None, None).unwrap();
        let full = format!("refs/heads/{branch}");
        let note = pass_note(&f, branch, &sha, 47);
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        let sent = wait_ci_finished(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(asked.lock().unwrap().len(), 2, "one retry after a failed principals call");
        wait_until("the failed lookup is logged", || !sent_lines(branch).is_empty());
        assert!(sent_lines(branch)[0].contains("ci_finished") && sent_lines(branch)[0].contains("principals refused"), "{:?}", sent_lines(branch));
    }

    #[test]
    fn principals_not_listing_the_agent_sends_the_green_run_as_before() {
        let branch = "agent/mf-iro0-green-not-listed";
        let other = serde_json::json!({ "principals": [{ "id": "spiffe://t/z/other/a/someone", "state": "hibernated" }] });
        let (f, sha, got, asked, _url) = green_case(branch, crate::testfx::PrincipalsReply::Answer(other));
        f.forge.request_review(&dev1_principal(), "r", branch, None, None).unwrap();
        let full = format!("refs/heads/{branch}");
        let note = pass_note(&f, branch, &sha, 48);
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        let sent = wait_ci_finished(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(asked.lock().unwrap().len(), 1, "one principals lookup was tried");
        wait_until("the reason it sent is logged", || !sent_lines(branch).is_empty());
        assert!(sent_lines(branch)[0].contains("not listed"), "{:?}", sent_lines(branch));
    }

    #[test]
    fn an_unknown_principals_state_sends_the_green_run_as_before() {
        let branch = "agent/mf-iro0-green-unknown-state";
        let (f, sha, got, asked, _url) = green_case(branch, principals_list("spiffe://t/z/wicket-dev/a/dev1", "dozing"));
        f.forge.request_review(&dev1_principal(), "r", branch, None, None).unwrap();
        let full = format!("refs/heads/{branch}");
        let note = pass_note(&f, branch, &sha, 49);
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        let sent = wait_ci_finished(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(asked.lock().unwrap().len(), 1, "one principals lookup was tried");
        wait_until("the reason it sent is logged", || !sent_lines(branch).is_empty());
        assert!(sent_lines(branch)[0].contains("state dozing"), "{:?}", sent_lines(branch));
    }

    #[test]
    fn a_session_recipient_is_looked_up_by_its_agent_not_its_session() {
        let branch = "agent/mf-iro0-green-session";
        let (f, sha, got, asked, _url) = green_case(branch, principals_list("spiffe://t/z/wicket-dev/a/dev1", "hibernated"));
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{_url}\"\nsessions = true\n")).unwrap();
        let full = format!("refs/heads/{branch}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::set_branch_caller(&c, "r", &full, "pusher", "spiffe://t/z/wicket-dev/a/dev1", Some("ps"), false).unwrap();
        f.forge.request_review(&dev1_principal(), "r", branch, None, None).unwrap();
        let note = pass_note(&f, branch, &sha, 50);
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        wait_until("the skipped notice is logged", || !skipped_lines(branch).is_empty());
        std::thread::sleep(Duration::from_millis(300));
        assert!(ci_finished_messages(&got).is_empty(), "nothing is sent to the session or agent: {:?}", got.lock().unwrap());
        assert_eq!(asked.lock().unwrap().len(), 1, "one principals lookup");
        assert!(skipped_lines(branch)[0].contains("spiffe://t/z/wicket-dev/a/dev1#ps"), "{}", skipped_lines(branch)[0]);
    }

    #[test]
    fn a_when_green_record_on_an_older_head_does_not_suppress_a_green_run() {
        let branch = "agent/mf-iro0-green-old-wg";
        let (f, old, got, asked, _url) = green_case(branch, principals_list("spiffe://t/z/wicket-dev/a/dev1", "hibernated"));
        let full = format!("refs/heads/{branch}");
        f.note_on(&old, &full, "running", 51, "2026-12-24T09:00:00Z");
        let (added, pending) = crate::merge_queue::add_when_green(&f.forge, &f.owner, "r", &[branch.to_string()]).unwrap();
        assert!(added.is_empty() && pending.len() == 1, "the when-green request is for the old head: {added:?} {pending:?}");
        let sha = f.commit(branch, None, "newer");
        assert_ne!(old, sha);
        let note = pass_note(&f, branch, &sha, 52);
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        let sent = wait_ci_finished(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!((sent[0]["body"]["sha"].as_str(), sent[0]["body"]["status"].as_str()), (Some(sha.as_str()), Some("pass")), "{sent:?}");
        assert!(asked.lock().unwrap().is_empty(), "no lookup when the record is for another head");
    }

    #[test]
    fn a_green_run_whose_when_green_record_was_taken_into_the_queue_still_does_not_wake_a_hibernated_agent() {
        let branch = "agent/mf-iro0-green-wg-taken";
        let (f, sha, got, asked, _url) = green_case(branch, principals_list("spiffe://t/z/wicket-dev/a/dev1", "hibernated"));
        let full = format!("refs/heads/{branch}");
        f.note_on(&sha, &full, "running", 53, "2026-12-24T09:00:00Z");
        let (added, pending) = crate::merge_queue::add_when_green(&f.forge, &f.owner, "r", &[branch.to_string()]).unwrap();
        assert!(added.is_empty() && pending.len() == 1, "the when-green request is recorded: {added:?} {pending:?}");
        let note = pass_note(&f, branch, &sha, 53);
        // The real order: when_green_ci takes the record and queues the branch before ci_finished
        // gets to look.
        let queued = crate::merge_queue::when_green_ci(&f.forge, "r", &full, &sha, "pass").unwrap().expect("queued on green");
        assert_eq!((queued.git_ref.as_str(), queued.state.as_str(), queued.approved.as_deref()), (full.as_str(), "queued", Some(sha.as_str())), "{queued:?}");
        assert!(crate::merge_queue::when_green_for(&f.forge, "r", &full).unwrap().is_none(), "the record is gone");
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        wait_until("the skipped notice is logged", || !skipped_lines(branch).is_empty());
        std::thread::sleep(Duration::from_millis(300));
        assert!(ci_finished_messages(&got).is_empty(), "nothing is sent: {:?}", got.lock().unwrap());
        assert_eq!(asked.lock().unwrap().len(), 1, "one principals lookup");
        let lines = skipped_lines(branch);
        assert_eq!(lines.len(), 1, "one log line: {lines:?}");
        assert!(lines[0].contains("already queued or merged on this head"), "{}", lines[0]);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::ci_finished_told(&c, "r", &full, &sha).unwrap(), "marked told so it is not sent late");
    }

    #[test]
    fn a_green_run_already_merged_on_its_head_does_not_wake_a_hibernated_agent() {
        let branch = "agent/mf-iro0-green-merged";
        let (f, sha, got, asked, _url) = green_case(branch, principals_list("spiffe://t/z/wicket-dev/a/dev1", "hibernated"));
        let full = format!("refs/heads/{branch}");
        let note = pass_note(&f, branch, &sha, 54);
        // The head is already in main (merged) while the branch still resolves to it.
        let o = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", crate::base::MAIN, &sha]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        wait_until("the skipped notice is logged", || !skipped_lines(branch).is_empty());
        std::thread::sleep(Duration::from_millis(300));
        assert!(ci_finished_messages(&got).is_empty(), "nothing is sent: {:?}", got.lock().unwrap());
        assert_eq!(asked.lock().unwrap().len(), 1, "one principals lookup");
        let lines = skipped_lines(branch);
        assert_eq!(lines.len(), 1, "one log line: {lines:?}");
        assert!(lines[0].contains("already queued or merged on this head"), "{}", lines[0]);
    }

    #[test]
    fn a_green_run_after_changes_on_the_same_head_reaches_a_hibernated_agent() {
        let branch = "agent/mf-iro0-green-changes-sleep";
        let (f, sha, got, asked, _url) = green_case(branch, principals_list("spiffe://t/z/wicket-dev/a/dev1", "hibernated"));
        f.forge.request_review(&dev1_principal(), "r", branch, None, None).unwrap();
        f.forge.review(&f.owner, "r", branch, "changes", Some("fix it".into())).unwrap();
        let full = format!("refs/heads/{branch}");
        let note = pass_note(&f, branch, &sha, 55);
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        let sent = wait_ci_finished(&got, 1);
        assert_eq!(sent.len(), 1, "the green run reaches the hibernated owner after changes: {sent:?}");
        assert_eq!((sent[0]["to"].as_str(), sent[0]["body"]["kind"].as_str(), sent[0]["body"]["status"].as_str(), sent[0]["body"]["sha"].as_str()), (Some("spiffe://t/z/wicket-dev/a/dev1"), Some("ci_finished"), Some("pass"), Some(sha.as_str())), "{sent:?}");
        assert!(asked.lock().unwrap().is_empty(), "no principals lookup when no open request or queue record");
        assert!(skipped_lines(branch).is_empty(), "nothing skipped: {:?}", skipped_lines(branch));
    }

    #[test]
    fn a_green_run_after_approval_on_the_same_head_without_a_queue_record_reaches_a_hibernated_agent() {
        let branch = "agent/mf-iro0-green-approved-sleep";
        let (f, sha, got, asked, _url) = green_case(branch, principals_list("spiffe://t/z/wicket-dev/a/dev1", "hibernated"));
        f.forge.request_review(&dev1_principal(), "r", branch, None, None).unwrap();
        f.forge.review_with_queue(&f.owner, "r", branch, "approve", None, true).unwrap();
        let full = format!("refs/heads/{branch}");
        assert!(crate::merge_queue::when_green_for(&f.forge, "r", &full).unwrap().is_none(), "no queue-when-green record");
        assert!(crate::merge_queue::queued_refs(&f.forge.root, "r").is_empty(), "no queue entry");
        let note = pass_note(&f, branch, &sha, 56);
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        let sent = wait_ci_finished(&got, 1);
        assert_eq!(sent.len(), 1, "the green run reaches the hibernated owner after approval without a queue record: {sent:?}");
        assert_eq!((sent[0]["to"].as_str(), sent[0]["body"]["kind"].as_str(), sent[0]["body"]["status"].as_str(), sent[0]["body"]["sha"].as_str()), (Some("spiffe://t/z/wicket-dev/a/dev1"), Some("ci_finished"), Some("pass"), Some(sha.as_str())), "{sent:?}");
        assert!(asked.lock().unwrap().is_empty(), "no principals lookup when no open request or queue record");
        assert!(skipped_lines(branch).is_empty(), "nothing skipped: {:?}", skipped_lines(branch));
    }

    #[test]
    fn a_green_run_after_changes_and_a_new_request_on_the_same_head_is_skipped_for_a_hibernated_agent() {
        let branch = "agent/mf-iro0-green-rerequest-sleep";
        let (f, sha, got, asked, _url) = green_case(branch, principals_list("spiffe://t/z/wicket-dev/a/dev1", "hibernated"));
        f.forge.request_review(&dev1_principal(), "r", branch, None, None).unwrap();
        f.forge.review(&f.owner, "r", branch, "changes", Some("fix it".into())).unwrap();
        f.forge.request_review(&dev1_principal(), "r", branch, None, None).unwrap();
        let full = format!("refs/heads/{branch}");
        let note = pass_note(&f, branch, &sha, 57);
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        wait_until("the skipped notice is logged", || !skipped_lines(branch).is_empty());
        std::thread::sleep(Duration::from_millis(300));
        assert!(ci_finished_messages(&got).is_empty(), "nothing is sent: {:?}", ci_finished_messages(&got));
        assert_eq!(asked.lock().unwrap().len(), 1, "one principals lookup");
        let lines = skipped_lines(branch);
        assert_eq!(lines.len(), 1, "one log line: {lines:?}");
        assert!(lines[0].contains("hibernated") && lines[0].contains("review requested"), "{}", lines[0]);
    }

    fn principals_answers(pairs: &[(&str, &str)]) -> crate::testfx::PrincipalsReply {
        crate::testfx::PrincipalsReply::Answer(serde_json::json!({
            "principals": pairs.iter().map(|(id, state)| serde_json::json!({ "id": id, "state": state })).collect::<Vec<_>>(),
        }))
    }

    fn notice_messages(got: &Got, kind: &str) -> Vec<serde_json::Value> {
        got.lock().unwrap().iter().filter(|m| m["body"]["kind"].as_str() == Some(kind)).cloned().collect()
    }

    fn merged_case(branch: &str, notices: Option<&str>, reply: crate::testfx::PrincipalsReply) -> (Fx, Got, Asked) {
        let f = fx();
        let (url, got, asked) = crate::testfx::fake_gateway_principals(reply);
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        if let Some(body) = notices {
            f.commit_file("main", Some("main"), crate::repoconf::NOTICES_PATH, body);
        }
        let sha = f.commit(branch, Some("main"), "work");
        crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), "dev1").unwrap();
        f.note_on(&sha, &format!("refs/heads/{branch}"), "pass", 1, "2999-01-01T00:00:00Z");
        f.forge.merge(&f.owner, "r", branch).unwrap();
        (f, got, asked)
    }

    #[test]
    fn a_merged_notice_sends_as_today_when_notices_says_nothing_or_false() {
        for (i, notices) in [None, Some("quiet_merged_hibernated = false\n")].into_iter().enumerate() {
            let branch = format!("agent/mf-hqyz-merged-off-{i}");
            let (_f, got, asked) = merged_case(&branch, notices, principals_list("spiffe://t/z/wicket-dev/a/dev1", "hibernated"));
            let sent = crate::testfx::messages(&got, 1);
            assert_eq!(sent.len(), 1, "{sent:?}");
            assert_eq!((sent[0]["to"].as_str(), sent[0]["body"]["kind"].as_str(), sent[0]["body"]["branch"].as_str()), (Some("spiffe://t/z/wicket-dev/a/dev1"), Some("merged"), Some(branch.as_str())), "{sent:?}");
            assert!(asked.lock().unwrap().is_empty(), "no lookup unless the setting is on");
            assert!(skipped_lines(&branch).is_empty(), "{:?}", skipped_lines(&branch));
        }
    }

    #[test]
    fn a_merged_notice_skips_a_hibernated_owner_only_with_the_setting_on() {
        let branch = "agent/mf-hqyz-merged-sleep";
        let (_f, got, asked) = merged_case(branch, Some("quiet_merged_hibernated = true\n"), principals_list("spiffe://t/z/wicket-dev/a/dev1", "hibernated"));
        wait_until("the merged skip is logged", || !skipped_lines(branch).is_empty());
        std::thread::sleep(Duration::from_millis(300));
        assert!(notice_messages(&got, "merged").is_empty(), "nothing sent: {:?}", got.lock().unwrap());
        assert_eq!(asked.lock().unwrap().len(), 1, "one principals lookup");
        let lines = skipped_lines(branch);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("skipped merged") && lines[0].contains("spiffe://t/z/wicket-dev/a/dev1") && lines[0].contains("hibernated"), "{}", lines[0]);

        let branch = "agent/mf-hqyz-merged-awake";
        let (_f, got, asked) = merged_case(branch, Some("quiet_merged_hibernated = true\n"), principals_list("spiffe://t/z/wicket-dev/a/dev1", "running"));
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!((sent[0]["body"]["kind"].as_str(), sent[0]["body"]["branch"].as_str()), (Some("merged"), Some(branch)), "{sent:?}");
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert!(skipped_lines(branch).is_empty());
        wait_until("the reason it sent is logged", || !sent_lines(branch).is_empty());
        assert!(sent_lines(branch)[0].contains("sending merged on") && sent_lines(branch)[0].contains("state running"), "{:?}", sent_lines(branch));
    }

    #[test]
    fn a_merged_lookup_failure_sends_the_notice_and_logs_its_cause() {
        let branch = "agent/mf-hqyz-merged-lookup-fail";
        let (_f, got, asked) = merged_case(branch, Some("quiet_merged_hibernated = true\n"), crate::testfx::PrincipalsReply::Fail);
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0]["body"]["kind"], "merged", "{sent:?}");
        assert_eq!(asked.lock().unwrap().len(), 2, "one retry after a failed lookup");
        wait_until("the lookup failure is logged", || !sent_lines(branch).is_empty());
        let lines = sent_lines(branch);
        assert!(lines[0].contains("sending merged on") && lines[0].contains("principals refused"), "{}", lines[0]);
        assert!(skipped_lines(branch).is_empty());
    }

    fn approval_case(branch: &str, reply: crate::testfx::PrincipalsReply, pass: bool) -> (Fx, String, Got, Asked) {
        let f = fx();
        let (url, got, asked) = crate::testfx::fake_gateway_principals(reply);
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        crate::store::identity_set(&c, "rev1", WICKET, "spiffe://t/z/wicket-review/a/rev1").unwrap();
        let sha = f.commit(branch, Some("main"), "work");
        crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), "dev1").unwrap();
        if pass {
            f.note_on(&sha, &format!("refs/heads/{branch}"), "pass", 1, "2999-01-01T00:00:00Z");
        }
        (f, sha, got, asked)
    }

    #[test]
    fn an_approval_that_queues_or_queues_when_green_skips_a_hibernated_owner() {
        // Immediate queueing (its own CI already passed) and a when-green request both count.
        let sleep = "spiffe://t/z/wicket-dev/a/dev1";
        for (branch, pass) in [("agent/mf-hqyz-approve-queued", true), ("agent/mf-hqyz-approve-when-green", false)] {
            let (f, _sha, got, asked) = approval_case(branch, principals_list(sleep, "hibernated"), pass);
            f.forge.review_with_queue(&f.owner, "r", branch, "approve", None, false).unwrap();
            wait_until("the approval skip is logged", || !skipped_lines(branch).is_empty());
            std::thread::sleep(Duration::from_millis(300));
            assert!(notice_messages(&got, "review").is_empty(), "{branch}: nothing sent: {:?}", got.lock().unwrap());
            assert_eq!(asked.lock().unwrap().len(), 1, "{branch}: one principals lookup");
            let lines = skipped_lines(branch);
            assert_eq!(lines.len(), 1, "{branch}: {lines:?}");
            assert!(lines[0].contains("skipped review") && lines[0].contains("hibernated"), "{}", lines[0]);
        }
    }

    #[test]
    fn an_approval_without_queueing_still_tells_a_hibernated_owner() {
        for (i, (verdict, no_queue)) in [("approve", true), ("changes", false)].into_iter().enumerate() {
            let branch = format!("agent/mf-hqyz-review-not-queued-{i}");
            let (f, _sha, got, asked) = approval_case(&branch, principals_list("spiffe://t/z/wicket-dev/a/dev1", "hibernated"), true);
            let comments = (verdict == "changes").then(|| "fix it".to_string());
            f.forge.review_with_queue(&f.owner, "r", &branch, verdict, comments, no_queue).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let sent = got.lock().unwrap().iter().filter(|m| m["body"]["kind"] == "review").count();
                if sent >= 1 {
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "no review notice for {branch}: {:?}", got.lock().unwrap());
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(asked.lock().unwrap().is_empty(), "{branch}: no lookup for an unqueued approval");
            assert!(skipped_lines(&branch).is_empty(), "{branch}: {:?}", skipped_lines(&branch));
        }
    }

    #[test]
    fn an_approval_that_queues_sends_and_logs_when_the_lookup_fails() {
        let branch = "agent/mf-hqyz-approve-lookup-fail";
        let (f, _sha, got, asked) = approval_case(branch, crate::testfx::PrincipalsReply::Fail, false);
        f.forge.review_with_queue(&f.owner, "r", branch, "approve", None, false).unwrap();
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!((sent[0]["body"]["kind"].as_str(), sent[0]["body"]["branch"].as_str()), (Some("review"), Some(branch)), "{sent:?}");
        assert_eq!(asked.lock().unwrap().len(), 2, "one retry after a failed lookup");
        wait_until("the lookup failure is logged", || !sent_lines(branch).is_empty());
        assert!(sent_lines(branch)[0].contains("principals refused"), "{:?}", sent_lines(branch));
        assert!(skipped_lines(branch).is_empty());
    }

    fn nearby_case(suffix: &str, reply: crate::testfx::PrincipalsReply) -> (Fx, Got, Asked, String) {
        let f = fx();
        let (url, got, asked) = crate::testfx::fake_gateway_principals(reply);
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let failed = format!("agent/mf-hqyz-nearby-{suffix}-fail");
        let failed_head = f.commit_file(&failed, Some("main"), "shared.rs", "failed");
        for (what, id) in [("sleep", "spiffe://t/z/wicket-dev/a/sleep"), ("awake", "spiffe://t/z/wicket-dev/a/awake")] {
            let branch = format!("agent/mf-hqyz-nearby-{suffix}-{what}");
            f.commit_file(&branch, Some("main"), "shared.rs", what);
            crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), what).unwrap();
            crate::store::identity_set(&c, what, WICKET, id).unwrap();
        }
        (f, got, asked, format!("agent/mf-hqyz-nearby-{suffix}-fail\0{failed_head}"))
    }

    #[test]
    fn queue_failed_nearby_skips_only_the_hibernated_receiver_in_one_lookup() {
        let suffix = "one";
        let sleep = "spiffe://t/z/wicket-dev/a/sleep";
        let awake = "spiffe://t/z/wicket-dev/a/awake";
        let (f, got, asked, info) = nearby_case(suffix, principals_answers(&[(sleep, "hibernated"), (awake, "running")]));
        let (failed, failed_head) = info.split_once('\0').unwrap();
        let failed = failed.to_string();
        let failed_head = failed_head.to_string();
        crate::wake::queue_failed_nearby(&f.forge.root, "r", &format!("refs/heads/{failed}"), &failed_head, serde_json::json!({ "how": "conflicts", "files": ["shared.rs"] }));
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!((sent[0]["to"].as_str(), sent[0]["body"]["kind"].as_str(), sent[0]["body"]["branch"].as_str()), (Some(awake), Some("queue_failed_nearby"), Some("agent/mf-hqyz-nearby-one-awake")), "{sent:?}");
        assert_eq!(asked.lock().unwrap().len(), 1, "one principals lookup for all recipients");
        let sleep_branch = "agent/mf-hqyz-nearby-one-sleep";
        wait_until("the nearby skip is logged", || !skipped_lines(sleep_branch).is_empty());
        std::thread::sleep(Duration::from_millis(200));
        let lines = skipped_lines(sleep_branch);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("skipped queue_failed_nearby") && lines[0].contains("hibernated"), "{}", lines[0]);
    }

    #[test]
    fn queue_failed_nearby_sends_to_everyone_and_logs_when_the_lookup_fails() {
        let (f, got, asked, info) = nearby_case("fail", crate::testfx::PrincipalsReply::Fail);
        let (failed, failed_head) = info.split_once('\0').unwrap();
        let failed = failed.to_string();
        let failed_head = failed_head.to_string();
        crate::wake::queue_failed_nearby(&f.forge.root, "r", &format!("refs/heads/{failed}"), &failed_head, serde_json::json!({ "how": "conflicts", "files": ["shared.rs"] }));
        let sent = crate::testfx::messages(&got, 2);
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert_eq!(asked.lock().unwrap().len(), 2, "one retry after a failed lookup");
        wait_until("the nearby lookup failure is logged", || sent_lines("mf-hqyz-nearby-fail").len() >= 2);
        let lines = sent_lines("mf-hqyz-nearby-fail");
        assert_eq!(lines.len(), 2, "one line per receiver: {lines:?}");
        assert!(lines.iter().all(|l| l.contains("sending queue_failed_nearby") && l.contains("principals refused")), "{lines:?}");
    }

    #[test]
    fn a_failed_principals_call_is_tried_once_more_and_a_hibernated_answer_skips() {
        let branch = "agent/mf-hqyz-merged-retry-sleep";
        let answer = serde_json::json!({ "principals": [{ "id": "spiffe://t/z/wicket-dev/a/dev1", "state": "hibernated" }] });
        let (_f, got, asked) = merged_case(branch, Some("quiet_merged_hibernated = true\n"), crate::testfx::PrincipalsReply::FailOnce(answer));
        wait_until("the merged skip after one retry is logged", || !skipped_lines(branch).is_empty());
        std::thread::sleep(Duration::from_millis(300));
        assert!(notice_messages(&got, "merged").is_empty(), "the second answer skipped it: {:?}", got.lock().unwrap());
        assert_eq!(asked.lock().unwrap().len(), 2, "first call failed, second answered");
        assert_eq!(skipped_lines(branch).len(), 1, "{:?}", skipped_lines(branch));
        assert!(sent_lines(branch).is_empty(), "nothing sent: {:?}", sent_lines(branch));
    }

    #[test]
    fn ci_finished_retries_a_failed_principals_call_once_and_skips_after_a_hibernated_answer() {
        let branch = "agent/mf-iro0-green-retry-sleep";
        let answer = serde_json::json!({ "principals": [{ "id": "spiffe://t/z/wicket-dev/a/dev1", "state": "hibernated" }] });
        let (f, sha, got, asked, _url) = green_case(branch, crate::testfx::PrincipalsReply::FailOnce(answer));
        f.forge.request_review(&dev1_principal(), "r", branch, None, None).unwrap();
        let full = format!("refs/heads/{branch}");
        let note = pass_note(&f, branch, &sha, 58);
        crate::wake::ci_finished(&f.forge.root, "r", &full, &note);
        wait_until("the skipped notice after one retry is logged", || !skipped_lines(branch).is_empty());
        std::thread::sleep(Duration::from_millis(300));
        assert!(ci_finished_messages(&got).is_empty(), "nothing sent: {:?}", got.lock().unwrap());
        assert_eq!(asked.lock().unwrap().len(), 2, "one retry after the failure");
        assert!(skipped_lines(branch)[0].contains("hibernated"), "{:?}", skipped_lines(branch));
        assert!(sent_lines(branch).is_empty(), "{:?}", sent_lines(branch));
    }
}
