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
use crate::forge::Forge;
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
    let mut c = git(repo);
    c.args(["for-each-ref", "--format=%(refname) %(objectname)", REVIEWS]);
    let refs: Vec<(u64, String)> = run(c)?
        .lines()
        .filter_map(|l| {
            let (name, sha) = l.split_once(' ')?;
            Some((name.strip_prefix(REVIEWS)?.parse().ok()?, sha.to_string()))
        })
        .collect();
    if refs.is_empty() {
        return Ok(vec![]);
    }
    // One process for every review's file, however many there are.
    let mut c = git(repo);
    c.args(["cat-file", "--batch"]);
    let input: String = refs.iter().map(|(_, s)| format!("{s}:{FILE}\n")).collect();
    let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("running git cat-file")?;
    child.stdin.take().unwrap().write_all(input.as_bytes())?;
    let out = child.wait_with_output()?;
    let mut rest: &[u8] = &out.stdout;
    let mut v = vec![];
    for (n, sha) in refs {
        let nl = rest.iter().position(|b| *b == b'\n').context("short cat-file output")?;
        let header = String::from_utf8_lossy(&rest[..nl]).to_string();
        rest = &rest[nl + 1..];
        let size: usize = header.rsplit(' ').next().and_then(|s| s.parse().ok()).with_context(|| format!("review {n}: {header}"))?;
        let doc: Doc = serde_json::from_slice(&rest[..size]).with_context(|| format!("review {n}'s {FILE}"))?;
        rest = &rest[size + 1..];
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
    /// The person who opened it (an agent's person when an agent did): who may resolve, dismiss
    /// or reopen it, besides an owner.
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
    let may_settle = |t: &Thread| who.owner || t.opened_by == who.user;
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
                bail!("{id} was opened by {}: only they or an owner resolve it (reply, or mark it addressed)", t.opened_by);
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
                bail!("{id} was opened by {}: only they or an owner dismiss it", t.opened_by);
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
                bail!("{id} was opened by {}: only they or an owner reopen it", t.opened_by);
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
    for (_, _, d) in all {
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

fn has_path(repo: &Path, commit: &str, path: &str) -> bool {
    git(repo).args(["cat-file", "-e", &format!("{commit}:{path}")]).output().is_ok_and(|o| o.status.success())
}

fn has_commit(repo: &Path, sha: &str) -> bool {
    git(repo).args(["cat-file", "-e", &format!("{sha}^{{commit}}")]).output().is_ok_and(|o| o.status.success())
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
    if let Ok((log, _)) = crate::audit::read(repo) {
        for l in log.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(l) else { continue };
            if v["event"] == "review" {
                if let (Some(s), Some(r)) = (v["sha"].as_str(), v["ref"].as_str()) {
                    audit.entry(s.to_string()).or_insert_with(|| r.to_string());
                }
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
    let mut c = git(repo);
    c.args(["update-ref", "--stdin"]);
    with_stdin(c, tx.as_bytes())?;
    Ok(n)
}

/// Migrates every repo's review notes, under the write lock (so no verdict lands between reading
/// the notes and creating the refs). Logged; a repo that fails is tried again on the next start.
pub fn migrate_all(forge: &Forge) {
    let _g = forge.write.lock().unwrap();
    for name in forge.repo_list().unwrap_or_default() {
        let Ok(repo) = forge.repo(&name) else { continue };
        match migrate(&repo) {
            Ok(0) => {}
            Ok(n) => {
                eprintln!("mf: {name}: review notes copied into {n} review ref(s) under {REVIEWS}");
                // The queue's copy reads the refs now: rebuild it (mf-g5o).
                crate::forge::mark_queue_dirty(&forge.root.dir, &name);
            }
            Err(e) => eprintln!("mf: {name}: copying review notes into review refs: {e:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testfx::{Fx, fx};

    /// A branch from main with green CI on its head, as a review request needs.
    fn green(f: &Fx, branch: &str, file: &str) -> String {
        let sha = f.commit(branch, Some("main"), file);
        f.note_on(&sha, &format!("refs/heads/{branch}"), "pass", 1, "2026-12-09T09:00:00Z");
        sha
    }

    /// The notes as they are, whatever the store holds.
    fn notes(f: &Fx, sha: &str) -> Vec<Review> {
        crate::git::note_show(&f.bare, crate::base::REVIEW_NOTES, sha).unwrap().map(|n| serde_json::from_str(&n).unwrap()).unwrap_or_default()
    }

    /// A repo as it was before review refs: no marker, reviews only as notes.
    fn old_repo(f: &Fx) {
        let mut c = git(&f.bare);
        c.args(["update-ref", "-d", MIGRATED]);
        run(c).unwrap();
    }

    #[test]
    fn the_migration_copies_each_branchs_verdicts_in_order_once_and_leaves_the_notes() {
        let f = fx();
        old_repo(&f);
        let a = green(&f, "agent/a", "a");
        let b = green(&f, "agent/b", "b");
        f.forge.request_review(&f.owner, "r", "agent/a", None, None).unwrap();
        f.forge.review(&f.owner, "r", "agent/a", "changes", Some("1. rename it".into())).unwrap();
        f.forge.request_review(&f.owner, "r", "agent/a", None, None).unwrap();
        f.forge.review(&f.owner, "r", "agent/a", "approve", None).unwrap();
        f.forge.review(&f.owner, "r", "agent/b", "approve", None).unwrap();
        assert!(list(&f.bare).unwrap().is_empty(), "nothing is recorded on review refs before the migration");
        let notes_before = crate::git::resolve(&f.bare, crate::base::REVIEW_NOTES).unwrap();

        assert_eq!(migrate(&f.bare).unwrap(), 2);
        let all = list(&f.bare).unwrap();
        let of = |b: &str| all.iter().find(|(_, _, d)| d.branch.as_deref() == Some(b)).unwrap().2.clone();
        assert_eq!(of("refs/heads/agent/a").verdicts, notes(&f, &a), "same verdicts, same order: verdict_since_request depends on it");
        assert_eq!(of("refs/heads/agent/b").verdicts, notes(&f, &b));
        assert!(of("refs/heads/agent/a").closed.is_none(), "an unmerged branch's review stays open");
        // History: one commit per verdict, each with the reviewed commit as its second parent.
        let head = &all.iter().find(|(_, _, d)| d.branch.as_deref() == Some("refs/heads/agent/a")).unwrap().1;
        let mut c = git(&f.bare);
        c.args(["rev-list", "--first-parent", "--count", head]);
        assert_eq!(run(c).unwrap(), "5", "the review's own root, then one commit per verdict");
        let mut c = git(&f.bare);
        c.args(["rev-parse", &format!("{head}^2")]);
        assert_eq!(run(c).unwrap(), a);

        // Once: a second run copies nothing and moves nothing; the notes are as they were.
        assert_eq!(migrate(&f.bare).unwrap(), 0);
        assert_eq!(list(&f.bare).unwrap(), all);
        assert_eq!(crate::git::resolve(&f.bare, crate::base::REVIEW_NOTES).unwrap(), notes_before);
    }

    #[test]
    fn after_the_migration_verdicts_go_to_both_and_a_merge_closes_the_branchs_review() {
        let f = fx();
        assert!(crate::git::resolve(&f.bare, MIGRATED).unwrap().is_some(), "a new repo starts on review refs");
        assert_eq!(migrate(&f.bare).unwrap(), 0);
        let a = green(&f, "agent/a", "a");
        f.forge.request_review(&f.owner, "r", "agent/a", None, None).unwrap();
        f.forge.review(&f.owner, "r", "agent/a", "approve", None).unwrap();
        let all = list(&f.bare).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].2.verdicts, notes(&f, &a), "written to both");
        f.forge.merge(&f.owner, "r", "agent/a").unwrap();
        assert_eq!(list(&f.bare).unwrap()[0].2.closed.as_deref(), Some(a.as_str()), "closed by its merge, naming what landed");
        // The name comes back for new work: its review is a new one.
        let a2 = f.commit("agent/a", Some("main"), "a2");
        f.note_on(&a2, "refs/heads/agent/a", "pass", 2, "2026-12-09T10:00:00Z");
        f.forge.request_review(&f.owner, "r", "agent/a", None, None).unwrap();
        let all = list(&f.bare).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!((all[1].0, all[1].2.verdicts.len(), all[1].2.closed.is_none()), (2, 1, true));
    }

    #[test]
    fn a_reviewed_commit_with_no_known_branch_is_its_own_closed_review() {
        // Four approvals of 2026-11-27 were given on main before anything named their branch.
        let f = fx();
        old_repo(&f);
        let sha = crate::git::resolve(&f.bare, MAIN).unwrap().unwrap();
        f.note_on(&sha, MAIN, "pass", 1, "2026-11-27T23:12:05Z");
        let r = Review { verdict: "approve".into(), actor: "alex".into(), role: crate::config::Role::Owner, on_behalf_of: None, sha: sha.clone(), at: "2026-11-27T23:12:05Z".into(), comments: Some("Reviewed.".into()), replaces: None };
        crate::git::note_write(&f.bare, crate::base::REVIEW_NOTES, &sha, &serde_json::to_string(&vec![r.clone()]).unwrap()).unwrap();
        assert_eq!(migrate(&f.bare).unwrap(), 1);
        let d = list(&f.bare).unwrap().remove(0).2;
        assert_eq!((d.branch, d.commit.as_deref(), d.closed.as_deref(), d.verdicts), (None, Some(sha.as_str()), Some(sha.as_str()), vec![r]));
    }

    fn agent(user: &str) -> crate::config::Principal {
        crate::config::Principal { user: user.into(), role: crate::config::Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false }
    }

    fn thread(f: &Fx, branch: &str, id: &str) -> Thread {
        let v = f.forge.review_threads("r", branch, false).unwrap();
        serde_json::from_value(v["threads"].as_array().unwrap().iter().find(|t| t["id"] == id).unwrap().clone()).unwrap()
    }

    #[test]
    fn a_thread_on_file_lines_keeps_them_and_goes_open_addressed_resolved_by_its_rules() {
        let f = fx();
        f.git(&["checkout", "-q", "-B", "agent/t", "main"]);
        std::fs::write(f.d.path().join("w/lib.rs"), "fn a() {}\nfn b() {}\nfn c() {}\n").unwrap();
        let head = f.commit("agent/t", None, "x");
        let (alex, dev1, dev2) = (f.owner.clone(), agent("dev1"), agent("dev2"));
        let open = |p: &crate::config::Principal, path: Option<(&str, u32, u32)>, body: &str| f.forge.review_thread(p, "r", "agent/t", Act::Open { anchor: path.map(|(a, b, c)| (a.to_string(), Some([b, c]))), body: body.into() });
        // On lines 2-3 of lib.rs at the head: the lines are kept with it.
        open(&dev2, Some(("lib.rs", 2, 3)), "1. b and c belong together").unwrap();
        let t = thread(&f, "agent/t", "r1");
        assert_eq!((t.state.as_str(), t.opened_by.as_str()), ("open", "dev2"));
        assert_eq!(t.anchor.as_ref().map(|a| (a.commit.as_str(), a.lines, a.snippet.as_str())), Some((head.as_str(), Some([2, 3]), "fn b() {}\nfn c() {}")));
        // Lines that aren't there, or a file that isn't, are refused, saying why.
        assert!(format!("{:?}", open(&dev2, Some(("lib.rs", 3, 9)), "x").unwrap_err()).contains("has 3 line(s)"));
        assert!(format!("{:?}", open(&dev2, Some(("nope.rs", 1, 1)), "x").unwrap_err()).contains("isn't in the branch's head"));
        // The author replies and says it's addressed; that isn't resolving it for the reviewer.
        f.forge.review_thread(&dev1, "r", "agent/t", Act::Reply { id: "r1".into(), body: "Merged them.".into() }).unwrap();
        f.forge.review_thread(&dev1, "r", "agent/t", Act::Addressed { id: "r1".into(), commit: None, body: None }).unwrap();
        assert_eq!(thread(&f, "agent/t", "r1").state, "addressed");
        let no = f.forge.review_thread(&dev1, "r", "agent/t", Act::Resolve { id: "r1".into(), body: None }).unwrap_err();
        assert!(format!("{no:?}").contains("only they or an owner resolve it"), "{no:?}");
        // Its opener resolves it; an owner may reopen it, and dismiss it saying why.
        f.forge.review_thread(&dev2, "r", "agent/t", Act::Resolve { id: "r1".into(), body: None }).unwrap();
        assert_eq!(thread(&f, "agent/t", "r1").state, "resolved");
        f.forge.review_thread(&alex, "r", "agent/t", Act::Reopen { id: "r1".into(), body: Some("Not quite.".into()) }).unwrap();
        f.forge.review_thread(&alex, "r", "agent/t", Act::Dismiss { id: "r1".into(), body: "Fine as it is.".into() }).unwrap();
        let t = thread(&f, "agent/t", "r1");
        assert_eq!(t.state, "dismissed");
        let kinds: Vec<&str> = t.messages.iter().map(|m| m.kind.as_str()).collect();
        assert_eq!(kinds, ["open", "reply", "addressed", "resolve", "reopen", "dismiss"]);
        // A thread on the whole branch; review show lists what is still to act on.
        open(&alex, None, "Needs a changelog fragment.").unwrap();
        let show = f.forge.review_show("r", "agent/t").unwrap();
        let ids: Vec<&str> = show["threads"].as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["r2"], "{show}");
        assert!(thread(&f, "agent/t", "r2").anchor.is_none());
        // Every event is a commit on the review's ref; the thread opened on lib.rs keeps its commit.
        let (_, at, _) = of_branch(&f.bare, "refs/heads/agent/t").unwrap().unwrap();
        let mut c = git(&f.bare);
        c.args(["rev-list", "--first-parent", "--count", &at]);
        assert_eq!(run(c).unwrap(), "8", "the review's root and its seven events (refusals write nothing)");
    }

    #[test]
    fn a_thread_on_a_file_with_no_lines_anchors_to_the_file_and_follows_it() {
        // mf-1l2.4: an LFS file's page has no lines to point at, so a thread on it is on the
        // file: it follows the file's name, and pointer lines changing in it don't make it
        // outdated.
        let f = fx();
        f.git(&["checkout", "-q", "-B", "agent/l", "main"]);
        let pointer = |size: u64| format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {size}\n", "a".repeat(64));
        f.commit_file("agent/l", None, "big.bin", &pointer(4_096));
        let t = f.forge.review_thread(&f.owner, "r", "agent/l", Act::Open { anchor: Some(("big.bin".into(), None)), body: "Is this the right object?".into() }).unwrap();
        assert_eq!(t["thread"]["anchor"]["path"], "big.bin", "{t}");
        assert!(t["thread"]["anchor"]["lines"].is_null(), "no lines: {t}");
        assert_eq!(t["thread"]["anchor"]["snippet"], "", "and no snippet: {t}");
        // Renamed, then its pointer changed: the thread is still on the file, not outdated.
        f.git(&["mv", "big.bin", "huge.bin"]);
        f.commit_file("agent/l", None, "huge.bin", &pointer(8_192));
        let v = f.forge.review_threads("r", "agent/l", false).unwrap();
        let now = &v["threads"][0]["now"];
        assert_eq!((now["path"].as_str(), now["lines"].is_null(), now["outdated"].as_bool()), (Some("huge.bin"), true, Some(false)), "{v}");
        // Gone, it is outdated.
        f.git(&["rm", "-q", "huge.bin"]);
        f.git(&["commit", "-q", "-m", "gone"]);
        f.publish("agent/l");
        let v = f.forge.review_threads("r", "agent/l", false).unwrap();
        assert_eq!((v["threads"][0]["now"]["path"].is_null(), v["threads"][0]["now"]["outdated"].as_bool()), (true, Some(true)), "{v}");
        // A file that isn't in the head is refused.
        let e = f.forge.review_thread(&f.owner, "r", "agent/l", Act::Open { anchor: Some(("nope.bin".into(), None)), body: "x".into() }).unwrap_err();
        assert!(format!("{e:?}").contains("isn't in the branch's head"), "{e:?}");
    }

    #[test]
    fn a_threads_lines_move_with_the_code_and_go_outdated_when_they_change() {
        let f = fx();
        f.git(&["checkout", "-q", "-B", "agent/a", "main"]);
        // A file of realistic size: rename detection needs half of it unchanged.
        let tail: String = (7..40).map(|n| format!("{n}\n")).collect();
        let file = |body: &str, name: &str| {
            std::fs::write(f.d.path().join("w").join(name), format!("{body}{tail}")).unwrap();
        };
        file("1\n2\n3\n4\n5\n6\n", "f.txt");
        let c0 = f.commit("agent/a", None, "x0");
        let a = Anchor { commit: c0.clone(), path: "f.txt".into(), lines: Some([3, 4]), snippet: "3\n4".into() };
        let now = |head: &str| follow(&f.bare, &a, head).unwrap();
        assert_eq!(now(&c0), Now { path: Some("f.txt".into()), lines: Some([3, 4]), outdated: false });
        // Two lines added above, and one above made two: it moves down three; changes after it
        // change nothing.
        file("0a\n0b\n1a\n1b\n2\n3\n4\n5\n6 changed\n", "f.txt");
        let c1 = f.commit("agent/a", None, "x1");
        assert_eq!(now(&c1), Now { path: Some("f.txt".into()), lines: Some([6, 7]), outdated: false });
        // Renamed, same content: it follows the file.
        f.git(&["mv", "f.txt", "g.txt"]);
        let c2 = f.commit("agent/a", None, "x2");
        assert_eq!(now(&c2).path.as_deref(), Some("g.txt"));
        assert_eq!(now(&c2).lines, Some([6, 7]));
        // One of its lines changed: outdated, wherever it is.
        file("0a\n0b\n1a\n1b\n2\n3!\n4\n5\n6 changed\n", "g.txt");
        let c3 = f.commit("agent/a", None, "x3");
        assert!(now(&c3).outdated);
        // A line added between its lines is a change to them too; the file gone is outdated.
        let b = Anchor { commit: c0.clone(), path: "f.txt".into(), lines: Some([2, 5]), snippet: String::new() };
        let c4 = {
            f.git(&["checkout", "-q", "-B", "agent/b", &c0]);
            file("1\n2\n3\nnew\n4\n5\n6\n", "f.txt");
            f.commit("agent/b", None, "y")
        };
        assert!(follow(&f.bare, &b, &c4).unwrap().outdated);
        f.git(&["rm", "-q", "f.txt"]);
        let c5 = f.commit("agent/b", None, "y2");
        assert_eq!(follow(&f.bare, &b, &c5).unwrap(), Now { path: None, lines: None, outdated: true });
    }

    #[test]
    fn where_the_policy_says_so_unresolved_threads_hold_a_merge() {
        let f = fx();
        green(&f, "agent/h", "h");
        f.forge.review_thread(&f.owner, "r", "agent/h", Act::Open { anchor: None, body: "1. needs a test\nmore".into() }).unwrap();
        // Off by default: threads are notes, as verdicts are.
        let held = |f: &Fx| f.forge.merge(&f.owner, "r", "agent/h");
        f.git(&["checkout", "-q", "main"]);
        std::fs::create_dir_all(f.d.path().join("w/.mf")).unwrap();
        std::fs::write(f.d.path().join("w/.mf/policy.toml"), "unresolved_threads_hold = true\n").unwrap();
        f.commit("main", None, "policy");
        // The branch is now behind main; put it on main again, keeping its review.
        f.git(&["checkout", "-q", "agent/h"]);
        f.git(&["rebase", "-q", "main"]);
        let o = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["fetch", "-q", "-f"]).arg(f.d.path().join("w")).arg("agent/h:refs/heads/agent/h").output().unwrap();
        assert!(o.status.success());
        let head = f.git(&["rev-parse", "HEAD"]);
        f.note_on(&head, "refs/heads/agent/h", "pass", 3, "2026-12-09T12:00:00Z");
        let e = format!("{:?}", held(&f).unwrap_err());
        assert!(e.contains("thread r1 is open: 1. needs a test") && e.contains("holds merges on unresolved threads"), "{e}");
        // Addressed isn't enough; resolved (or dismissed) is.
        f.forge.review_thread(&f.owner, "r", "agent/h", Act::Addressed { id: "r1".into(), commit: None, body: None }).unwrap();
        assert!(format!("{:?}", held(&f).unwrap_err()).contains("thread r1 is addressed"));
        f.forge.review_thread(&f.owner, "r", "agent/h", Act::Resolve { id: "r1".into(), body: None }).unwrap();
        held(&f).unwrap();
    }

    #[test]
    fn without_the_policy_open_threads_hold_nothing() {
        let f = fx();
        green(&f, "agent/n", "n");
        f.forge.review_thread(&f.owner, "r", "agent/n", Act::Open { anchor: None, body: "a note".into() }).unwrap();
        f.forge.merge(&f.owner, "r", "agent/n").unwrap();
    }

    #[test]
    fn a_merged_branchs_threads_stay_with_its_closed_review_and_new_work_starts_a_new_one() {
        let f = fx();
        green(&f, "agent/m", "m");
        f.forge.review_thread(&f.owner, "r", "agent/m", Act::Open { anchor: None, body: "Later: split this.".into() }).unwrap();
        f.forge.merge(&f.owner, "r", "agent/m").unwrap();
        // Still readable after the merge, from the closed review.
        let v = f.forge.review_threads("r", "agent/m", false).unwrap();
        assert!(v["closed"].is_string() && v["threads"][0]["id"] == "r1", "{v}");
        // The name's next work is a new review: its threads start again at r1, and the old one
        // can't be acted on through it.
        f.commit("agent/m", Some("main"), "m2");
        let e = f.forge.review_thread(&f.owner, "r", "agent/m", Act::Reply { id: "r1".into(), body: "x".into() }).unwrap_err();
        assert!(format!("{e:?}").contains("no thread r1"), "{e:?}");
        f.forge.review_thread(&f.owner, "r", "agent/m", Act::Open { anchor: None, body: "New point.".into() }).unwrap();
        let v = f.forge.review_threads("r", "agent/m", false).unwrap();
        assert_eq!((v["review"].as_u64(), v["threads"].as_array().unwrap().len()), (Some(2), 1), "{v}");
    }

    #[test]
    fn a_branch_found_only_in_the_audit_log_is_still_its_reviews_branch() {
        // Main's run replaces a merged commit's CI note, so the note no longer names the branch.
        let f = fx();
        old_repo(&f);
        let a = green(&f, "agent/a", "a");
        f.forge.request_review(&f.owner, "r", "agent/a", None, None).unwrap();
        f.note_on(&a, MAIN, "pass", 9, "2026-12-09T11:00:00Z");
        assert_eq!(migrate(&f.bare).unwrap(), 1);
        assert_eq!(list(&f.bare).unwrap()[0].2.branch.as_deref(), Some("refs/heads/agent/a"));
    }

    #[test]
    fn a_reviews_open_thread_count_follows_every_act_and_the_queue_reads_it() {
        let f = fx();
        green(&f, "agent/c", "c");
        let (alex, dev) = (f.owner.clone(), agent("dev"));
        let act = |p: &crate::config::Principal, a: Act| f.forge.review_thread(p, "r", "agent/c", a).unwrap();
        let count = || of_branch(&f.bare, "refs/heads/agent/c").unwrap().map_or(0, |(_, _, d)| d.threads_open);
        let queued = || f.forge.queue(Some("r")).unwrap().as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/c").unwrap()["threads_open"].clone();
        let open = |body: &str| act(&alex, Act::Open { anchor: None, body: body.into() });
        assert_eq!(queued(), 0, "a branch with no review has none");
        open("one");
        open("two");
        assert_eq!((count(), queued()), (2, serde_json::json!(2)));
        // Addressed still waits on its reviewer; resolved and dismissed don't; reopened does again.
        act(&dev, Act::Addressed { id: "r1".into(), commit: None, body: None });
        assert_eq!(count(), 2, "addressed is still to act on");
        act(&alex, Act::Resolve { id: "r1".into(), body: None });
        assert_eq!(count(), 1);
        act(&alex, Act::Dismiss { id: "r2".into(), body: "fine".into() });
        assert_eq!(count(), 0);
        act(&alex, Act::Reopen { id: "r1".into(), body: None });
        act(&dev, Act::Reply { id: "r1".into(), body: "again".into() });
        assert_eq!(count(), 1);
        // A request and a verdict write review.json too: they keep the count.
        f.forge.request_review(&f.owner, "r", "agent/c", None, None).unwrap();
        assert_eq!(f.forge.review_show("r", "agent/c").unwrap()["requested"], true, "asked for, not yet answered");
        f.forge.review(&f.owner, "r", "agent/c", "approve", None).unwrap();
        assert_eq!(f.forge.review_show("r", "agent/c").unwrap()["requested"], false, "answered");
        assert_eq!((count(), queued()), (1, serde_json::json!(1)));
        // A review from before the count was kept reads as none, and is right after its next act.
        let (n, at, mut doc) = of_branch(&f.bare, "refs/heads/agent/c").unwrap().unwrap();
        doc.threads_open = 0;
        let old = commit(&f.bare, Some(&at), None, &doc, "as before mf-t50.6", "alex", &crate::base::now()).unwrap();
        crate::git::update_ref(&f.bare, &format!("{REVIEWS}{n}"), &old, &at, "test").unwrap();
        let mut c = git(&f.bare);
        c.args(["cat-file", "blob", &format!("{old}:{FILE}")]);
        assert!(!run(c).unwrap().contains("threads_open"), "a review with none doesn't write it");
        assert_eq!(count(), 0);
        open("three");
        assert_eq!(count(), 2, "counted from every thread, not stepped from what was stored");
        // Merged, its review closes: the queue counts no threads for the name used again.
        act(&alex, Act::Resolve { id: "r1".into(), body: None });
        act(&alex, Act::Resolve { id: "r3".into(), body: None });
        f.forge.merge(&f.owner, "r", "agent/c").unwrap();
        let (_, _, d) = list(&f.bare).unwrap().pop().unwrap();
        assert!(d.closed.is_some());
        // A closed review counts for nothing, even with threads left open: the name used again
        // for new work starts at none.
        let mut closed = d.clone();
        closed.threads_open = 5;
        assert!(threads_open_of(&[(9, String::new(), closed)]).is_empty());
        green(&f, "agent/c", "c2");
        assert_eq!(queued(), 0);
    }
}

/// Runs the migration on a copy of a real repo (MF_REVIEW_MIGRATE_REPO, a `git clone --mirror`),
/// twice, and checks every migrated verdict list against its notes. Not part of the suite: run by
/// hand before a deploy, `cargo test --bin mf migrates_a_real_repo -- --ignored --nocapture`.
#[cfg(test)]
mod real {
    use super::*;

    #[test]
    #[ignore]
    fn migrates_a_real_repo() {
        let Ok(dir) = std::env::var("MF_REVIEW_MIGRATE_REPO") else { return };
        let repo = Path::new(&dir);
        let t0 = std::time::Instant::now();
        let n = migrate(repo).unwrap();
        println!("{dir}: {n} review(s) in {:?}", t0.elapsed());
        assert_eq!(migrate(repo).unwrap(), 0, "once");
        let all = list(repo).unwrap();
        let mut c = git(repo);
        c.args(["notes", &format!("--ref={}", crate::base::REVIEW_NOTES), "list"]);
        let mut checked = 0;
        for l in run(c).unwrap().lines() {
            let sha = l.split_whitespace().nth(1).unwrap();
            let want: Vec<Review> = serde_json::from_str(&crate::git::note_show(repo, crate::base::REVIEW_NOTES, sha).unwrap().unwrap()).unwrap();
            let got: Vec<Review> = all.iter().flat_map(|(_, _, d)| d.verdicts.iter().filter(|r| r.sha == sha).cloned()).collect();
            assert_eq!(got, want, "{sha}");
            checked += 1;
        }
        let open = all.iter().filter(|(_, _, d)| d.closed.is_none()).count();
        let orphan = all.iter().filter(|(_, _, d)| d.branch.is_none()).count();
        println!("{dir}: {checked} reviewed commit(s) match their notes; {} reviews, {open} open, {orphan} with no branch", all.len());
        // What the queue page pays: every review at once, against the notes' batched read.
        let t = std::time::Instant::now();
        let m = by_commit(repo).unwrap().unwrap();
        let refs_took = t.elapsed();
        let shas: Vec<String> = m.keys().cloned().collect();
        let t = std::time::Instant::now();
        let n = crate::git::notes_for(repo, crate::base::REVIEW_NOTES, &shas).unwrap();
        println!("{dir}: all reviews from review refs {refs_took:?}, from notes {:?} ({} commits)", t.elapsed(), n.len());
    }
}
