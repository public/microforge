//! The audit log: one JSON line per decision the server makes or records
//! (verdicts, merges, tags, packages, repos), and per token change.
//!
//! A repo's log is `audit.jsonl` in the commits of `refs/mf/audit`: each event
//! is one commit that adds one line, written by the server under its lock. No
//! push may touch `refs/mf/*`, so the log only grows. Each line carries `prev`,
//! the sha256 of the line before it (64 zeros for the first), so the file alone
//! shows a line removed or changed, and the commit chain shows a history
//! rewritten. A mirror clone (`git clone --mirror`) holds the ref, and
//! `mf audit verify --git-dir <clone>` checks it offline.
//!
//! Token changes are not a repo's: `mf token add` and `mf token revoke` run on
//! the server's machine and append to `MF_ROOT/audit.jsonl`, the same format
//! (`mf audit verify --file`).

use crate::config::Principal;
use crate::git;
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

pub const AUDIT_REF: &str = "refs/mf/audit";
pub const FILE: &str = "audit.jsonl";
const ZERO_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// Who acted, as a line records it.
pub fn who(p: &Principal) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("actor".into(), json!(p.actor()));
    m.insert("role".into(), json!(p.role.to_string()));
    if let Some(b) = p.on_behalf_of() {
        m.insert("on_behalf_of".into(), json!(b));
    }
    m
}

/// The next line after `last` (the log's last line, if any): `seq`, `at`,
/// `event`, who acted, the event's own fields, then `prev`.
fn next_line(last: Option<&str>, event: &str, who: Map<String, Value>, details: Value) -> Result<String> {
    next_line_at(last, event, who, details, None)
}

fn next_line_at(last: Option<&str>, event: &str, who: Map<String, Value>, details: Value, at: Option<&str>) -> Result<String> {
    let (seq, prev) = match last {
        None => (1, ZERO_HASH.to_string()),
        Some(l) => {
            let v: Value = serde_json::from_str(l).context("the audit log's last line is not JSON")?;
            (v["seq"].as_u64().context("the audit log's last line has no seq")? + 1, sha256_hex(l))
        }
    };
    let mut m = Map::new();
    m.insert("seq".into(), json!(seq));
    m.insert("at".into(), json!(at.map(str::to_string).unwrap_or_else(crate::base::now)));
    m.insert("event".into(), json!(event));
    m.extend(who);
    if let Value::Object(d) = details {
        for (k, v) in d {
            if !m.contains_key(&k) && k != "prev" {
                m.insert(k, v);
            }
        }
    }
    m.insert("prev".into(), json!(prev));
    Ok(serde_json::to_string(&Value::Object(m))?)
}

/// The repo's log as it stands: the file at `refs/mf/audit`, and that commit.
pub fn read(repo: &Path) -> Result<(String, Option<String>)> {
    match git::resolve(repo, AUDIT_REF)? {
        None => Ok((String::new(), None)),
        // A head whose file doesn't read is never an empty log (mf-zyms): an append on "" would
        // commit a one-line log with seq 1 over the whole history. read_blob is an error when git
        // fails; a head without the file, or with an empty one, is refused here too.
        Some(head) => match git::read_blob(repo, &format!("{head}:{FILE}"))? {
            Some(text) if !text.is_empty() => Ok((text, Some(head))),
            Some(_) => bail!("{AUDIT_REF} at {} holds an empty {FILE}: refusing to read it as a new log", &head[..12.min(head.len())]),
            None => bail!("{AUDIT_REF} at {} holds no {FILE}: refusing to read it as a new log", &head[..12.min(head.len())]),
        },
    }
}

/// Append one event to the repo's log. Safe without the forge's write lock: a writer that
/// appended first is chained onto (compare-and-swap on the audit ref).
pub fn append(repo: &Path, p: &Principal, event: &str, details: Value) -> Result<Value> {
    append_with(repo, event, who(p), details, None, git::CAS_TRIES)
}

/// Append one event with an explicit actor and time, used when finishing an interrupted archive
/// writes the line its pending row remembered (the original principal's role is not kept).
pub fn append_as(repo: &Path, actor: &str, at: &str, event: &str, details: Value) -> Result<Value> {
    append_as_with_tries(repo, actor, at, event, details, git::CAS_TRIES)
}

/// Bound retries for callers holding a shared lock; later passes can retry the operation.
pub(crate) fn append_as_with_tries(repo: &Path, actor: &str, at: &str, event: &str, details: Value, tries: usize) -> Result<Value> {
    let mut who = Map::new();
    who.insert("actor".into(), json!(actor));
    append_with(repo, event, who, details, Some(at), tries)
}

fn append_with(repo: &Path, event: &str, who: Map<String, Value>, details: Value, at: Option<&str>, tries: usize) -> Result<Value> {
    // Compare-and-swap (mf-chb.2): if another writer appended first, chain onto theirs.
    for _ in 0..tries {
        let (text, head) = read(repo)?;
        let line = next_line_at(text.lines().last(), event, who.clone(), details.clone(), at)?;
        let body = format!("{text}{line}\n");
        let blob = git::write_blob(repo, body.as_bytes())?;
        let tree = git::mktree_one(repo, FILE, &blob)?;
        let commit = git::commit_tree(repo, &tree, head.as_deref(), &format!("{event}\n\n{line}\n"))?;
        if git::update_ref(repo, AUDIT_REF, &commit, head.as_deref().unwrap_or(git::ZERO), &format!("mf audit {event}")).is_ok() {
            return Ok(serde_json::from_str(&line)?);
        }
        git::cas_backoff();
    }
    anyhow::bail!("{AUDIT_REF}: another writer kept moving it ({tries} tries)")
}

/// Append one event to a log file (the server's token log).
pub fn append_file(path: &Path, actor: &str, event: &str, details: Value) -> Result<()> {
    // The shell's mf token and mf serve both append: hold the log's lock across reading its last
    // line and writing the next, or two writers chain from the same line and fork it (mf-chb.1).
    let lock = path.with_extension("jsonl.lock");
    crate::store::with_file_lock(&lock, || append_file_locked(path, actor, event, details))
}

fn append_file_locked(path: &Path, actor: &str, event: &str, details: Value) -> Result<()> {
    use std::io::Write;
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut who = Map::new();
    who.insert("actor".into(), json!(actor));
    let line = next_line(text.lines().last(), event, who, details)?;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(format!("{line}\n").as_bytes())?;
    f.sync_all()?;
    Ok(())
}

/// What a check found: how many lines, and the sha256 of the last one (the
/// head). The chain protects every line but the last; to protect it too,
/// keep the head a check printed and pass it later as `expect`.
#[derive(Debug)]
pub struct Checked {
    pub lines: usize,
    pub head: String,
}

/// Check a log's lines: each is JSON, `seq` counts up from 1, and `prev` is
/// the sha256 of the line before. With `expect` (a head printed by an
/// earlier check, at least 12 hex digits), that line must still be in it.
pub fn verify_lines(text: &str, expect: Option<&str>) -> Result<Checked> {
    if let Some(e) = expect
        && (e.len() < 12 || !e.chars().all(|c| c.is_ascii_hexdigit())) {
            bail!("--expect takes a head an earlier check printed: at least 12 hex digits");
        }
    let mut prev = ZERO_HASH.to_string();
    let mut n = 0;
    let mut seen = expect.is_none();
    for (i, l) in text.lines().enumerate() {
        let v: Value = serde_json::from_str(l).with_context(|| format!("line {}: not JSON", i + 1))?;
        if v["seq"].as_u64() != Some(i as u64 + 1) {
            bail!("line {}: seq is {}, not {}", i + 1, v["seq"], i + 1);
        }
        if v["prev"].as_str() != Some(prev.as_str()) {
            bail!("line {} (seq {}): prev does not match the line before: a line was changed, removed or inserted", i + 1, i + 1);
        }
        prev = sha256_hex(l);
        seen = seen || expect.is_some_and(|e| prev.starts_with(&e.to_ascii_lowercase()));
        n += 1;
    }
    if !seen {
        bail!("no line hashes to {}: the log was rewritten since that check", expect.unwrap_or(""));
    }
    Ok(Checked { lines: n, head: if n == 0 { ZERO_HASH.to_string() } else { prev } })
}

/// Check a repo's log, lines and history: every commit on `refs/mf/audit`
/// adds exactly one line to the file its parent had, and nothing else.
pub fn verify_repo(repo: &Path, expect: Option<&str>) -> Result<Checked> {
    let (text, head) = read(repo)?;
    let Some(head) = head else { return verify_lines("", expect) };
    let checked = verify_lines(&text, expect)?;
    let n = checked.lines;
    let commits = git::first_parent_chain(repo, &head)?;
    if commits.len() != n {
        bail!("{} commits on {AUDIT_REF} but {n} lines: the history was rewritten", commits.len());
    }
    let mut before = String::new();
    for (i, c) in commits.iter().enumerate() {
        if git::tree_entries(repo, c)? != [FILE.to_string()] {
            bail!("commit {} of {AUDIT_REF} holds more than {FILE}", &c[..12]);
        }
        let now = git::read_blob(repo, &format!("{c}:{FILE}"))?.with_context(|| format!("commit {} of {AUDIT_REF} holds no {FILE}", &c[..12]))?;
        let added = now.strip_prefix(&before).with_context(|| format!("commit {} rewrites earlier lines", &c[..12]))?;
        if added.lines().count() != 1 || !added.ends_with('\n') {
            bail!("commit {} adds {} lines, not one", &c[..12], added.lines().count());
        }
        if i + 1 == commits.len() && now != text {
            bail!("the head's file differs from its history");
        }
        before = now;
    }
    Ok(checked)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_or_dropped_line_breaks_the_chain() {
        let mut text = String::new();
        for i in 0..3 {
            let mut who = Map::new();
            who.insert("actor".into(), json!("alex"));
            let l = next_line(text.lines().last(), "merge", who, json!({ "n": i, "prev": "forged", "seq": 99 })).unwrap();
            text.push_str(&l);
            text.push('\n');
        }
        let c = verify_lines(&text, None).unwrap();
        assert_eq!(c.lines, 3);
        assert_eq!(c.head, sha256_hex(text.lines().last().unwrap()));
        assert!(verify_lines(&text, Some(&c.head[..12])).is_ok());
        // The last line is the chain's blind spot: an edit to it shows only
        // against a head kept from before.
        let last_edited = text.replacen("\"n\":2", "\"n\":9", 1);
        assert!(verify_lines(&last_edited, None).is_ok());
        assert!(verify_lines(&last_edited, Some(&c.head)).unwrap_err().to_string().contains("rewritten"));
        assert!(verify_lines(&text, Some("abc")).is_err(), "a short head is refused");
        let v: Value = serde_json::from_str(text.lines().nth(1).unwrap()).unwrap();
        assert_eq!((v["seq"].as_u64(), v["n"].as_u64()), (Some(2), Some(1)), "details never override seq or prev");

        let lines: Vec<&str> = text.lines().collect();
        let dropped = format!("{}\n{}\n", lines[0], lines[2]);
        assert!(verify_lines(&dropped, None).is_err());
        let changed = text.replacen("\"n\":1", "\"n\":7", 1);
        assert!(verify_lines(&changed, None).unwrap_err().to_string().contains("prev does not match"));
        assert_eq!(verify_lines("", None).unwrap().lines, 0);
    }

    fn owner() -> Principal {
        Principal { user: "alex".into(), role: crate::config::Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false }
    }

    #[test]
    fn a_killed_read_never_rewrites_the_log() {
        // mf-zyms: read() made a failed read of the head's file an empty log, so the next append
        // committed a one-line log with seq 1 over the history and verify failed from then on.
        let f = crate::testfx::fx();
        let repo = f.bare.clone();
        let before = verify_repo(&repo, None).unwrap().lines;
        for i in 0..3 {
            append(&repo, &owner(), "merge", json!({ "n": i })).unwrap();
        }
        let head = git::resolve(&repo, AUDIT_REF).unwrap().unwrap();
        {
            let _k = crate::git_reads::tests::kill_readers_on_contents(&repo);
            assert!(read(&repo).is_err(), "a killed read is an error, not an empty log");
            let e = append(&repo, &owner(), "merge", json!({ "n": 3 })).unwrap_err();
            assert!(format!("{e:#}").contains(FILE), "{e:#}");
            assert!(verify_repo(&repo, None).is_err());
        }
        assert_eq!(git::resolve(&repo, AUDIT_REF).unwrap().as_deref(), Some(head.as_str()), "nothing was written");
        let v = append(&repo, &owner(), "merge", json!({ "n": 3 })).unwrap();
        assert_eq!(v["seq"].as_u64(), Some(before as u64 + 4), "the log carries on: {v}");
        assert_eq!(verify_repo(&repo, None).unwrap().lines, before + 4);
    }

    #[test]
    fn a_head_without_its_file_or_with_an_empty_one_is_refused_not_restarted() {
        let f = crate::testfx::fx();
        let repo = f.bare.clone();
        append(&repo, &owner(), "merge", json!({})).unwrap();
        let old = git::resolve(&repo, AUDIT_REF).unwrap().unwrap();
        for (name, body) in [("other.txt", "x"), (FILE, "")] {
            let blob = git::write_blob(&repo, body.as_bytes()).unwrap();
            let tree = git::mktree_one(&repo, name, &blob).unwrap();
            let c = git::commit_tree(&repo, &tree, Some(&old), "broken").unwrap();
            let cur = git::resolve(&repo, AUDIT_REF).unwrap().unwrap();
            git::update_ref(&repo, AUDIT_REF, &c, &cur, "test").unwrap();
            let e = append(&repo, &owner(), "merge", json!({})).unwrap_err();
            assert!(format!("{e:#}").contains("refusing"), "{name}: {e:#}");
            assert_eq!(git::resolve(&repo, AUDIT_REF).unwrap().as_deref(), Some(c.as_str()), "{name}: nothing was written");
        }
    }
}

