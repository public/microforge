//! Reviews as refs (mf-t50, Alex 2026-12-09): each review is its own ref, `refs/mf/reviews/<n>`,
//! one commit per event. A commit's first parent is the review's previous event, so
//! `git log --first-parent` is the review's history; its tree is the review as it stands after the
//! event (`review.json`), so the current state is one read. An event about a commit takes that
//! commit as a second parent, which keeps it reachable for as long as the review exists, even
//! after a force-push or the queue's squash.
//!
//! Reviews are numbered, not named after their branch: branch names come back after a merge, and a
//! ref named `agent/foo` would block a later `agent/foo/bar`. `review.json` names the branch; a
//! merge closes the branch's review, and its next event starts a new one. The branch -> review map
//! is read from the refs (`list`), so nothing outside git has to agree with them.
//!
//! Only the server writes these refs, under its write lock; the push hook refuses `refs/mf/*`.
//!
//! They sit alongside `refs/notes/review` for now: every verdict and review request is written to
//! both, and `migrate` copied the notes once (mf-t50.1). Since mf-t50.2 readers read the review
//! refs, falling back to the notes in a repo not yet migrated; the notes stop being written once
//! this has run for a while.

use crate::base::{MAIN, Review};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

pub const REVIEWS: &str = "refs/mf/reviews/";
/// Set when a repo's `refs/notes/review` has been copied into review refs (a commit saying how
/// many), and its presence means "never again". A new repo is made with it.
pub const MIGRATED: &str = "refs/mf/reviews-migrated";
const FILE: &str = "review.json";

/// A review as it stands: `review.json` in its ref's newest commit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Doc {
    /// The branch it is a review of (`refs/heads/...`); none for a review of a commit whose branch
    /// was never recorded (a few from 2026-11-27, before the audit log named it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// For a review of a commit with no known branch: that commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    pub opened: String,
    /// Closed by the branch's merge (the commit that landed), or "gone" for a migrated review whose
    /// branch no longer exists. A closed review takes no more events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<String>,
    /// Review requests and verdicts, in the order they were given: what `refs/notes/review` held,
    /// per commit (`sha`).
    #[serde(default)]
    pub verdicts: Vec<Review>,
    /// How many of its threads are still to act on (open or addressed), kept by `act` (mf-t50.6),
    /// so the queue counts every branch's threads from `list` alone, never reading thread files.
    /// Absent (0) on a review with none, or from before this was kept; its next thread event sets it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub threads_open: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn git(repo: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("--git-dir").arg(repo);
    c
}

fn run(mut c: Command) -> Result<String> {
    let out = c.output().context("running git")?;
    if !out.status.success() {
        bail!("{:?}: {}", c.get_args().collect::<Vec<_>>(), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn with_stdin(mut c: Command, input: &[u8]) -> Result<String> {
    let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("running git")?;
    child.stdin.take().unwrap().write_all(input)?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("{:?}: {}", c.get_args().collect::<Vec<_>>(), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Every review in `repo`: (number, its ref's commit, the review), by number.
pub fn list(repo: &Path) -> Result<Vec<(u64, String, Doc)>> {
    // Listed once while no ref moves (mf-mobl).
    let out = crate::git_reads::for_each_ref(repo, &["--format=%(refname) %(objectname)", REVIEWS])?;
    let refs: Vec<(u64, String)> = out
        .lines()
        .filter_map(|l| {
            let (name, sha) = l.split_once(' ')?;
            Some((name.strip_prefix(REVIEWS)?.parse().ok()?, sha.to_string()))
        })
        .collect();
    if refs.is_empty() {
        return Ok(vec![]);
    }
    // Every review's file through the repo's open readers (mf-mobl): no git process.
    let mut v = vec![];
    for (n, sha) in refs {
        let text = crate::git_reads::blob(repo, &format!("{sha}:{FILE}"))?.with_context(|| format!("review {n}: no {FILE} in {sha}"))?;
        let doc: Doc = serde_json::from_str(&text).with_context(|| format!("review {n}'s {FILE}"))?;
        v.push((n, sha, doc));
    }
    v.sort_by_key(|(n, ..)| *n);
    Ok(v)
}

/// A thread: a point raised on the branch, on some lines of a file or on the whole branch, and
/// what everyone said and did about it since (mf-t50.3).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Thread {
    /// `r1`, `r2`, ... within its review.
    pub id: String,
    /// open | addressed | resolved | dismissed
    pub state: String,
    /// The person who opened it (an agent's person when an agent did): a record of whose agents
    /// opened it, beside the first `open` message's actor. The opener's agent, that person's own
    /// token or an owner may resolve, dismiss or reopen it.
    pub opened_by: String,
    pub opened_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<Anchor>,
    pub messages: Vec<Message>,
}

/// Where a thread points: lines `lines[0]..=lines[1]` (from 1) of `path` at `commit`, and those lines
/// as they were, so a reader needn't look them up; or the whole file (`lines` none), where it has no
/// lines a page can show, as an LFS pointer's text is not what a reviewer reads (mf-1l2.4).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Anchor {
    pub commit: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<[u32; 2]>,
    /// Those lines as they were; empty for a thread on the whole file. Always written, as before,
    /// so a reader of a line anchor finds it even when the lines are blank.
    #[serde(default)]
    pub snippet: String,
}

/// One thing said or done on a thread.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Message {
    /// open | reply | addressed | resolve | dismiss | reopen
    pub kind: String,
    pub by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<String>,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// For `addressed`: the commit that addresses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

/// The threads of the review whose ref is at `head`, by id.
pub fn threads(repo: &Path, head: &str) -> Result<Vec<Thread>> {
    if !has_path(repo, head, "threads") {
        return Ok(vec![]);
    }
    let mut c = git(repo);
    c.args(["ls-tree", "--name-only", &format!("{head}:threads")]);
    let mut v = vec![];
    for name in run(c)?.lines() {
        let body = crate::git::read_blob(repo, &format!("{head}:threads/{name}"))?.unwrap_or_default();
        v.push(serde_json::from_str::<Thread>(&body).with_context(|| format!("thread {name}"))?);
    }
    v.sort_by_key(|t| t.id.trim_start_matches('r').parse::<u64>().unwrap_or(0));
    Ok(v)
}

/// Where a thread's lines are at `head`, worked out from `git diff -M` since the commit it was
/// written on (mf-t50.4): moved with the code around them, or `outdated` once any of them changed
/// or their file went. Read-time only: what was stored never changes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Now {
    /// The file's path at `head` (it follows a rename); none once it's gone.
    pub path: Option<String>,
    /// The lines at `head`; none for a thread on the whole file (mf-1l2.4), or once they went.
    pub lines: Option<[u32; 2]>,
    pub outdated: bool,
}

/// `a`'s lines (or its whole file, when it has none) at `head`: see `Now`.
pub fn follow(repo: &Path, a: &Anchor, head: &str) -> Result<Now> {
    if a.commit == head {
        return Ok(Now { path: Some(a.path.clone()), lines: a.lines, outdated: false });
    }
    let mut c = git(repo);
    c.args(["diff", "-M", "--unified=0", "--no-color", "--no-ext-diff", &a.commit, head]);
    let diff = run(c)?;
    let (mut path, mut shift, mut touched, mut seen) = (Some(a.path.clone()), 0i64, false, false);
    let mut in_file = false;
    for l in diff.lines() {
        if let Some(rest) = l.strip_prefix("diff --git ") {
            if seen && in_file {
                break;
            }
            // `a/<old> b/<new>`: paths with spaces are quoted; anchors on those are read as-is.
            let old = rest.split(" b/").next().unwrap_or("").trim_start_matches("a/");
            in_file = old == a.path;
            if in_file {
                seen = true;
                path = Some(rest.rsplit(" b/").next().unwrap_or(&a.path).to_string());
            }
            continue;
        }
        if !in_file {
            continue;
        }
        if l.starts_with("deleted file mode") {
            return Ok(Now { path: None, lines: None, outdated: true });
        }
        // A thread on the whole file follows the file, not any lines in it (mf-1l2.4).
        let Some([from, to]) = a.lines else { continue };
        if let Some(h) = l.strip_prefix("@@ -") {
            // "@@ -s[,c] +t[,d] @@": c (default 1) old lines from s replaced by d new ones.
            let mut parts = h.split_whitespace();
            let old = parts.next().unwrap_or("");
            let new = parts.next().unwrap_or("").trim_start_matches('+');
            let num = |x: &str| -> (i64, i64) {
                let (s, c) = x.split_once(',').unwrap_or((x, "1"));
                (s.parse().unwrap_or(0), c.parse().unwrap_or(1))
            };
            let ((s, c), (_, d)) = (num(old), num(new));
            if c == 0 {
                // Lines added after line s: before the anchor if s < from, inside it if within.
                if s < from as i64 {
                    shift += d;
                } else if s < to as i64 {
                    touched = true;
                }
            } else if s + c - 1 < from as i64 {
                shift += d - c;
            } else if s <= to as i64 {
                touched = true;
            }
        }
    }
    if touched {
        return Ok(Now { path, lines: None, outdated: true });
    }
    match a.lines {
        // A thread on the whole file follows the file, not any lines in it.
        None => Ok(Now { path, lines: None, outdated: false }),
        Some([from, to]) => {
            let at = |n: u32| (n as i64 + shift).max(1) as u32;
            Ok(Now { path, lines: Some([at(from), at(to)]), outdated: false })
        }
    }
}

/// The review a branch's threads live on/// The review a branch's threads live on: its open review, else its newest (closed) one.
pub fn of_branch(repo: &Path, branch: &str) -> Result<Option<(u64, String, Doc)>> {
    let all = list(repo)?;
    let mine: Vec<_> = all.into_iter().filter(|(_, _, d)| d.branch.as_deref() == Some(branch)).collect();
    Ok(match mine.iter().rposition(|(_, _, d)| d.closed.is_none()) {
        Some(i) => Some(mine[i].clone()),
        None => mine.last().cloned(),
    })
}

/// What someone does on a branch's threads.
pub enum Act {
    /// Opens a thread, on lines of a file at `head`, on the whole file when those lines are none
    /// (an LFS pointer has no lines a page shows), or (no anchor) on the whole branch.
    Open { anchor: Option<(String, Option<[u32; 2]>)>, body: String },
    Reply { id: String, body: String },
    Addressed { id: String, commit: Option<String>, body: Option<String> },
    Resolve { id: String, body: Option<String> },
    Dismiss { id: String, body: String },
    Reopen { id: String, body: Option<String> },
}

/// Who acts: `user` is the person (an agent's person); `owner` whether their role is owner.
pub struct Who<'a> {
    pub actor: &'a str,
    pub user: &'a str,
    pub on_behalf_of: Option<&'a str>,
    pub owner: bool,
}

/// Does `act` on `branch` (at `head`), on its open review, opening one if it has none. Returns the
/// thread as it now is. The caller holds the forge's write lock. Errors say what was refused and
/// why, for the person to read.
pub fn act(repo: &Path, branch: &str, head: &str, who: &Who, act: Act) -> Result<Thread> {
    let all = list(repo)?;
    let open = all.iter().rev().find(|(_, _, d)| d.closed.is_none() && d.branch.as_deref() == Some(branch)).cloned();
    let at = crate::base::now();
    let (n, prev, doc) = match open {
        Some((n, sha, d)) => (n, Some(sha), d),
        None => (all.last().map_or(1, |(n, ..)| n + 1), None, Doc { branch: Some(branch.into()), commit: None, opened: at.clone(), closed: None, verdicts: vec![], threads_open: 0 }),
    };
    let mut ts = match &prev {
        Some(p) => threads(repo, p)?,
        None => vec![],
    };
    let msg = |kind: &str, body: Option<String>, commit: Option<String>| Message { kind: kind.into(), by: who.actor.into(), on_behalf_of: who.on_behalf_of.map(str::to_string), at: at.clone(), body, commit };
    let opener = |t: &Thread| -> (String, Option<String>) {
        t.messages
            .iter()
            .find(|m| m.kind == "open")
            .map(|m| (m.by.clone(), m.on_behalf_of.clone()))
            .unwrap_or_else(|| (t.opened_by.clone(), None))
    };
    let may_settle = |t: &Thread| {
        let (by, behalf) = opener(t);
        who.owner || (who.on_behalf_of.is_none() && t.opened_by == who.user) || (by == who.actor && behalf.as_deref() == who.on_behalf_of)
    };
    let (thread, code, kind) = match act {
        Act::Open { anchor, body } => {
            let id = format!("r{}", ts.iter().filter_map(|t| t.id.trim_start_matches('r').parse::<u64>().ok()).max().unwrap_or(0) + 1);
            let anchor = match anchor {
                None => None,
                Some((path, lines)) => {
                    let Some(text) = crate::git::read_blob(repo, &format!("{head}:{path}"))? else { bail!("{path} isn't in the branch's head commit {}", &head[..12]) };
                    let snippet = match lines {
                        None => String::new(),
                        Some([a, b]) => {
                            let lines: Vec<&str> = text.lines().collect();
                            if a == 0 || b < a || b as usize > lines.len() {
                                bail!("{path} has {} line(s): lines {a}-{b} aren't in it", lines.len());
                            }
                            lines[a as usize - 1..b as usize].join("\n")
                        }
                    };
                    Some(Anchor { commit: head.into(), path, lines, snippet })
                }
            };
            (Thread { id, state: "open".into(), opened_by: who.user.into(), opened_at: at.clone(), anchor, messages: vec![msg("open", Some(body), None)] }, Some(head.to_string()), "open")
        }
        Act::Reply { id, body } => {
            let mut t = take(&mut ts, &id)?;
            t.messages.push(msg("reply", Some(body), None));
            (t, None, "reply")
        }
        Act::Addressed { id, commit, body } => {
            let mut t = take(&mut ts, &id)?;
            if t.state != "open" {
                bail!("{id} is {}: only an open thread is addressed", t.state);
            }
            let commit = commit.unwrap_or_else(|| head.to_string());
            t.state = "addressed".into();
            t.messages.push(msg("addressed", body, Some(commit.clone())));
            (t, Some(commit), "addressed")
        }
        Act::Resolve { id, body } => {
            let mut t = take(&mut ts, &id)?;
            if !may_settle(&t) {
                bail!("{id} was opened by {}: only they or an owner resolve it (reply, or mark it addressed)", opener(&t).0);
            }
            if matches!(t.state.as_str(), "resolved" | "dismissed") {
                bail!("{id} is already {}", t.state);
            }
            t.state = "resolved".into();
            t.messages.push(msg("resolve", body, None));
            (t, None, "resolve")
        }
        Act::Dismiss { id, body } => {
            let mut t = take(&mut ts, &id)?;
            if !may_settle(&t) {
                bail!("{id} was opened by {}: only they or an owner dismiss it", opener(&t).0);
            }
            if matches!(t.state.as_str(), "resolved" | "dismissed") {
                bail!("{id} is already {}", t.state);
            }
            t.state = "dismissed".into();
            t.messages.push(msg("dismiss", Some(body), None));
            (t, None, "dismiss")
        }
        Act::Reopen { id, body } => {
            let mut t = take(&mut ts, &id)?;
            if !may_settle(&t) {
                bail!("{id} was opened by {}: only they or an owner reopen it", opener(&t).0);
            }
            if t.state == "open" {
                bail!("{id} is already open");
            }
            t.state = "open".into();
            t.messages.push(msg("reopen", body, None));
            (t, None, "reopen")
        }
    };
    // Counted from every thread as it now is, not stepped up and down: a review whose threads came
    // before the count was kept is right again after its next event.
    let doc = Doc { threads_open: ts.iter().chain([&thread]).filter(|t| matches!(t.state.as_str(), "open" | "addressed")).count() as u32, ..doc };
    let text = format!("{kind} {}\n\n{}", thread.id, serde_json::to_string(thread.messages.last().unwrap())?);
    let new = commit_with(repo, prev.as_deref(), code.as_deref(), &doc, Some(&thread), &text, who.actor, &at)?;
    crate::git::update_ref(repo, &format!("{REVIEWS}{n}"), &new, prev.as_deref().unwrap_or(""), "mf review: thread")?;
    Ok(thread)
}

fn take(ts: &mut Vec<Thread>, id: &str) -> Result<Thread> {
    match ts.iter().position(|t| t.id == id) {
        Some(i) => Ok(ts.remove(i)),
        None => bail!("no thread {id} on the branch's open review (mf review threads lists them)"),
    }
}

/// Every reviewed commit's requests and verdicts, in the order given (review by review, then each
/// review's own order), from the review refs; none until the repo's notes have been copied there.
pub fn by_commit(repo: &Path) -> Result<Option<std::collections::HashMap<String, Vec<Review>>>> {
    Ok(if_migrated(repo)?.map(|all| verdicts_of(&all)))
}

/// Every review (`list`), or none until the repo's notes have been copied into review refs.
pub fn if_migrated(repo: &Path) -> Result<Option<Vec<(u64, String, Doc)>>> {
    if crate::git::resolve(repo, MIGRATED)?.is_none() {
        return Ok(None);
    }
    Ok(Some(list(repo)?))
}

/// `by_commit` from reviews already read.
pub fn verdicts_of(all: &[(u64, String, Doc)]) -> std::collections::HashMap<String, Vec<Review>> {
    let mut m: std::collections::HashMap<String, Vec<Review>> = Default::default();
    // A review closed because its branch was archived no longer counts for the gate, the queue
    // or a new branch of the same name. Its verdict notes stay in git and in `mf outcome`.
    for (_, _, d) in all.iter().filter(|(_, _, d)| d.closed.as_deref() != Some("archived")) {
        for r in &d.verdicts {
            m.entry(r.sha.clone()).or_default().push(r.clone());
        }
    }
    m
}

/// Each branch's threads still to act on, from its open review (mf-t50.6): a merged branch's
/// closed review counts for nothing, so a branch name used again starts at none.
pub fn threads_open_of(all: &[(u64, String, Doc)]) -> std::collections::HashMap<String, u32> {
    all.iter().filter(|(_, _, d)| d.closed.is_none() && d.threads_open > 0).filter_map(|(_, _, d)| Some((d.branch.clone()?, d.threads_open))).collect()
}

/// One commit's requests and verdicts from the review refs, as `by_commit`.
pub fn for_commit(repo: &Path, sha: &str) -> Result<Option<Vec<Review>>> {
    Ok(by_commit(repo)?.map(|mut m| m.remove(sha).unwrap_or_default()))
}

/// `head`'s reviews with an owner's latest approve or changes verdict carried over from an
/// earlier commit of the same branch when its own diff against its merge base has the same
/// patch-id (mf-wbi.6). A fresh verdict on `head` from an actor wins; a changed branch patch does
/// not carry. Carrying a changes verdict too keeps it from turning into an approval on a rebase.
pub fn carried_verdicts(repo: &Path, head: &str, main: Option<&str>, mut current: Vec<Review>, branch_verdicts: &[Review]) -> Result<Vec<Review>> {
    let mut latest: std::collections::BTreeMap<&str, &Review> = std::collections::BTreeMap::new();
    for r in branch_verdicts.iter().filter(|r| matches!(r.verdict.as_str(), "approve" | "changes")) {
        latest.insert(r.actor.as_str(), r);
    }
    if latest.is_empty() {
        return Ok(current);
    }
    let on_head: std::collections::HashSet<&str> = current.iter().filter(|r| r.sha == head && matches!(r.verdict.as_str(), "approve" | "changes")).map(|r| r.actor.as_str()).collect();
    let candidates: Vec<&Review> = latest.into_values().filter(|r| r.sha != head && !on_head.contains(r.actor.as_str())).collect();
    if candidates.is_empty() {
        return Ok(current);
    }
    let Some(head_patch) = crate::git::carried_patch_id(repo, main, head) else { return Ok(current) };
    for r in candidates {
        let Some(old_patch) = crate::git::carried_patch_id(repo, main, &r.sha) else { continue };
        if old_patch == head_patch {
            let mut carried = r.clone();
            carried.carried_from = Some(r.sha.clone());
            carried.sha = head.to_string();
            current.push(carried);
        }
    }
    Ok(current)
}

/// The reviews for `branch` at `head` from the review refs, approving earlier commits of the branch
/// carried over when their own diff has the same patch-id (mf-wbi.6). None until the repo's notes
/// have been copied into review refs.
pub fn reviews_for_head(repo: &Path, branch: &str, head: &str, main: Option<&str>) -> Result<Option<Vec<Review>>> {
    let Some(all) = if_migrated(repo)? else { return Ok(None) };
    let current: Vec<Review> = all
        .iter()
        .filter(|(_, _, d)| d.closed.as_deref() != Some("archived"))
        .flat_map(|(_, _, d)| d.verdicts.iter())
        .filter(|r| r.sha == head)
        .cloned()
        .collect();
    let doc = all.iter().rev().find(|(_, _, d)| d.closed.is_none() && d.branch.as_deref() == Some(branch));
    Ok(Some(match doc {
        Some((_, _, d)) => carried_verdicts(repo, head, main, current, &d.verdicts)?,
        None => current,
    }))
}

/// A commit of the review `doc` after the event `msg`, on `prev`, with `code` (a commit the event
/// is about, if the repo has it) as its second parent; dated `at`, by `actor`.
fn commit(repo: &Path, prev: Option<&str>, code: Option<&str>, doc: &Doc, msg: &str, actor: &str, at: &str) -> Result<String> {
    commit_with(repo, prev, code, doc, None, msg, actor, at)
}

/// As `commit`, with `thread` written to `threads/<id>.json`; every other thread is carried over
/// from `prev` as it was (git shares the unchanged files between the two).
#[allow(clippy::too_many_arguments)]
fn commit_with(repo: &Path, prev: Option<&str>, code: Option<&str>, doc: &Doc, thread: Option<&Thread>, msg: &str, actor: &str, at: &str) -> Result<String> {
    let mut c = git(repo);
    c.args(["hash-object", "-w", "--stdin"]);
    let blob = with_stdin(c, serde_json::to_string_pretty(doc)?.as_bytes())?;
    let mut entries: Vec<String> = match prev {
        Some(p) if has_path(repo, p, "threads") => {
            let mut c = git(repo);
            c.args(["ls-tree", &format!("{p}:threads")]);
            run(c)?.lines().map(str::to_string).collect()
        }
        _ => vec![],
    };
    if let Some(t) = thread {
        let mut c = git(repo);
        c.args(["hash-object", "-w", "--stdin"]);
        let tb = with_stdin(c, serde_json::to_string_pretty(t)?.as_bytes())?;
        let name = format!("{}.json", t.id);
        entries.retain(|e| !e.ends_with(&format!("\t{name}")));
        entries.push(format!("100644 blob {tb}\t{name}"));
    }
    let mut root = format!("100644 blob {blob}\t{FILE}\n");
    if !entries.is_empty() {
        let mut c = git(repo);
        c.arg("mktree");
        let tt = with_stdin(c, (entries.join("\n") + "\n").as_bytes())?;
        root.push_str(&format!("040000 tree {tt}\tthreads\n"));
    }
    let mut c = git(repo);
    c.arg("mktree");
    let tree = with_stdin(c, root.as_bytes())?;
    let code = code.filter(|s| has_commit(repo, s));
    // A review's first parent is always its previous event: a new review starts from a root commit
    // of its own, so `--first-parent` never walks into the code's history.
    let prev = match (prev, code) {
        (None, Some(_)) => {
            let mut c = git(repo);
            c.arg("mktree");
            let empty = with_stdin(c, b"")?;
            Some(raw_commit(repo, &empty, &[], "review opened", actor, at)?)
        }
        (p, _) => p.map(str::to_string),
    };
    let parents: Vec<&str> = prev.iter().map(String::as_str).chain(code).collect();
    raw_commit(repo, &tree, &parents, msg, actor, at)
}

fn raw_commit(repo: &Path, tree: &str, parents: &[&str], msg: &str, actor: &str, at: &str) -> Result<String> {
    let mut c = git(repo);
    c.args(["commit-tree", tree, "-m", msg]);
    for p in parents {
        c.args(["-p", p]);
    }
    let email = format!("{actor}@microforge");
    c.env("GIT_AUTHOR_NAME", actor).env("GIT_AUTHOR_EMAIL", &email).env("GIT_AUTHOR_DATE", at);
    c.env("GIT_COMMITTER_NAME", "microforge").env("GIT_COMMITTER_EMAIL", "microforge@microforge").env("GIT_COMMITTER_DATE", at);
    run(c)
}

// Both through the repo's open readers (mf-mobl): no git process. A read that fails is "no".
fn has_path(repo: &Path, commit: &str, path: &str) -> bool {
    matches!(crate::git_reads::ask(repo, "info", &format!("{commit}:{path}")), Ok(crate::git_reads::Obj::Found { .. }))
}

fn has_commit(repo: &Path, sha: &str) -> bool {
    crate::git_reads::commit(repo, sha).is_ok_and(|c| c.is_some())
}

fn message(r: &Review) -> Result<String> {
    Ok(format!("{} {}\n\n{}", r.verdict, &r.sha[..12.min(r.sha.len())], serde_json::to_string(r)?))
}

/// Records a verdict or review request on `branch`'s open review, opening one if it has none.
/// A no-op until the repo's notes have been migrated (the migration copies them, this one with
/// them). The caller holds the forge's write lock, as for the note it writes beside it.
pub fn record(repo: &Path, branch: &str, r: &Review) -> Result<()> {
    if crate::git::resolve(repo, MIGRATED)?.is_none() {
        return Ok(());
    }
    let all = list(repo)?;
    let open = all.iter().rev().find(|(_, _, d)| d.closed.is_none() && d.branch.as_deref() == Some(branch));
    let (n, prev, mut doc) = match open {
        Some((n, sha, d)) => (*n, Some(sha.clone()), d.clone()),
        None => (all.last().map_or(1, |(n, ..)| n + 1), None, Doc { branch: Some(branch.into()), commit: None, opened: r.at.clone(), closed: None, verdicts: vec![], threads_open: 0 }),
    };
    doc.verdicts.push(r.clone());
    let new = commit(repo, prev.as_deref(), Some(&r.sha), &doc, &message(r)?, &r.actor, &r.at)?;
    crate::git::update_ref(repo, &format!("{REVIEWS}{n}"), &new, prev.as_deref().unwrap_or(""), "mf review")?;
    Ok(())
}

/// Repair one already-recorded automatic verdict on its original review ref. The caller checked
/// this exact document and supplies branch/CI/note snapshots; a concurrent change makes the
/// single-ref update fail rather than appending after a newer human verdict.
#[allow(dead_code)] // Used by the disabled automatic-review publication path.
pub(crate) fn record_guarded(repo: &Path, number: u64, previous: &str, doc: &Doc, r: &Review, guards: &[(&str, Option<&str>)]) -> Result<bool> {
    if doc.closed.is_some() { return Ok(false); }
    if doc.verdicts.contains(r) { return Ok(true); }
    let mut next = doc.clone();
    next.verdicts.push(r.clone());
    let new = commit(repo, Some(previous), Some(&r.sha), &next, &message(r)?, &r.actor, &r.at)?;
    crate::git::update_ref_guarded(repo, &format!("{REVIEWS}{number}"), previous, &new, guards)
}

/// Closes `branch`'s open review: it merged as `landed`. The branch's next review event opens a
/// new review. A no-op with no open review, or before the migration.
pub fn close(repo: &Path, branch: &str, landed: &str, actor: &str) -> Result<()> {
    if crate::git::resolve(repo, MIGRATED)?.is_none() {
        return Ok(());
    }
    let Some((n, prev, mut doc)) = list(repo)?.into_iter().rev().find(|(_, _, d)| d.closed.is_none() && d.branch.as_deref() == Some(branch)) else { return Ok(()) };
    doc.closed = Some(landed.into());
    let at = crate::base::now();
    let new = commit(repo, Some(&prev), Some(landed), &doc, &format!("merged {}\n\n{{\"merged\":\"{landed}\"}}", &landed[..12.min(landed.len())]), actor, &at)?;
    crate::git::update_ref(repo, &format!("{REVIEWS}{n}"), &new, &prev, "mf review: merged")?;
    Ok(())
}

/// Closes `branch`'s open review because the branch was archived: request and open threads no
/// longer count, and a new branch of that name starts a new review. Verdicts stay as notes.
pub fn close_archived(repo: &Path, branch: &str, actor: &str) -> Result<()> {
    close_archived_keeping(repo, branch, actor, None)
}

/// As `close_archived`, but when `live_head` is Some an open review that already has a verdict
/// on that new head belongs to the new branch and stays open.
pub fn close_archived_keeping(repo: &Path, branch: &str, actor: &str, live_head: Option<&str>) -> Result<()> {
    if crate::git::resolve(repo, MIGRATED)?.is_none() {
        return Ok(());
    }
    let Some((n, prev, mut doc)) = list(repo)?.into_iter().rev().find(|(_, _, d)| d.closed.is_none() && d.branch.as_deref() == Some(branch)) else { return Ok(()) };
    if let Some(live) = live_head
        && doc.verdicts.iter().any(|v| v.sha == live)
    {
        return Ok(());
    }
    doc.closed = Some("archived".into());
    let at = crate::base::now();
    let new = commit(repo, Some(&prev), None, &doc, "archived\n\n{\"archived\":true}", actor, &at)?;
    crate::git::update_ref(repo, &format!("{REVIEWS}{n}"), &new, &prev, "mf review: archived")?;
    Ok(())
}

/// The branch a reviewed commit was reviewed on, for the migration: its CI note's branch (a review
/// request needs green CI on the commit), or, where main's run has since replaced that note, the
/// audit log's review event for the commit.
fn branch_of(repo: &Path, sha: &str, audit: &std::collections::HashMap<String, String>) -> Option<String> {
    let ci = crate::git::note_show(repo, crate::base::CI_NOTES, sha).ok().flatten();
    let from_ci = ci.and_then(|n| serde_json::from_str::<serde_json::Value>(&n).ok()).and_then(|v| v["ref"].as_str().map(str::to_string)).filter(|r| r.starts_with("refs/heads/") && r != MAIN);
    from_ci.or_else(|| audit.get(sha).cloned())
}

/// Copies `repo`'s `refs/notes/review` into review refs, once: one review per branch (or per
/// commit, where no branch is known), its verdicts in the order they were given. Builds every
/// commit first, then creates every ref and the marker in one transaction, so a kill part-way
/// leaves nothing and a second run does nothing. The notes are left as they are.
pub fn migrate(repo: &Path) -> Result<usize> {
    if crate::git::resolve(repo, MIGRATED)?.is_some() {
        return Ok(0);
    }
    let mut c = git(repo);
    c.args(["notes", &format!("--ref={}", crate::base::REVIEW_NOTES), "list"]);
    let noted: Vec<String> = run(c).unwrap_or_default().lines().filter_map(|l| l.split_whitespace().nth(1).map(str::to_string)).collect();
    // The audit log's review events: commit -> branch.
    let mut audit = std::collections::HashMap::new();
    if let Ok(crate::audit_map::Log { text: log, .. }) = crate::audit_map::read_saying(repo, "review") {
        for l in log.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(l) else { continue };
            if v["event"] == "review"
                && let (Some(s), Some(r)) = (v["sha"].as_str(), v["ref"].as_str()) {
                    audit.entry(s.to_string()).or_insert_with(|| r.to_string());
                }
        }
    }
    // Group each commit's verdicts by branch, keeping each note's own order.
    let mut groups: Vec<(Option<String>, Option<String>, Vec<Review>)> = vec![];
    for sha in &noted {
        let Some(body) = crate::git::note_show(repo, crate::base::REVIEW_NOTES, sha)? else { continue };
        let rs: Vec<Review> = serde_json::from_str(&body).with_context(|| format!("review note on {sha}"))?;
        match branch_of(repo, sha, &audit) {
            Some(b) => match groups.iter_mut().find(|(gb, ..)| gb.as_deref() == Some(b.as_str())) {
                Some(g) => g.2.extend(rs),
                None => groups.push((Some(b), None, rs)),
            },
            None => groups.push((None, Some(sha.clone()), rs)),
        }
    }
    let main = crate::git::resolve(repo, MAIN)?;
    let mut tx = String::new();
    for (i, (branch, commit_of, mut rs)) in groups.into_iter().enumerate() {
        // In the order given: by time, a note's own order kept where times are equal.
        rs.sort_by(|a, b| a.at.cmp(&b.at));
        let tip = match &branch {
            Some(b) => crate::git::resolve(repo, b)?,
            None => None,
        };
        let merged = |s: &str| main.as_deref().is_some_and(|m| crate::git::is_ancestor(repo, s, m).unwrap_or(false));
        let closed = match (&branch, &tip) {
            (None, _) => Some(commit_of.clone().unwrap_or_default()),
            (Some(_), None) => Some("gone".to_string()),
            (Some(_), Some(t)) if merged(t) => Some(t.clone()),
            _ => None,
        };
        let mut doc = Doc { branch: branch.clone(), commit: commit_of.clone(), opened: rs.first().map(|r| r.at.clone()).unwrap_or_default(), closed: None, verdicts: vec![], threads_open: 0 };
        let mut prev: Option<String> = None;
        let last = rs.len();
        for (k, r) in rs.into_iter().enumerate() {
            doc.verdicts.push(r.clone());
            if k + 1 == last {
                doc.closed = closed.clone();
            }
            prev = Some(commit(repo, prev.as_deref(), Some(&r.sha), &doc, &message(&r)?, &r.actor, &r.at)?);
        }
        if let Some(p) = prev {
            tx.push_str(&format!("create {REVIEWS}{} {p}\n", i + 1));
        }
    }
    let n = tx.lines().count();
    // The marker is a commit of its own (an empty repo has nothing else to point at).
    let mut c = git(repo);
    c.arg("mktree");
    let empty = with_stdin(c, b"")?;
    let mark = raw_commit(repo, &empty, &[], &format!("review notes copied into {n} review ref(s)"), "microforge", &crate::base::now())?;
    tx.push_str(&format!("create {MIGRATED} {mark}\n"));
    crate::archived_repo::refuse_write_at(repo)?;
    let mut c = git(repo);
    c.args(["update-ref", "--stdin"]);
    with_stdin(c, tx.as_bytes())?;
    Ok(n)
}

#[cfg(test)]
mod tests;
