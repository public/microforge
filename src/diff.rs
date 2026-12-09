//! A branch's changes as JSON, for the review page (mf-t50.6): `git diff base head`, file by file
//! and hunk by hunk, each line with its numbers on both sides, so the page can put a thread at the
//! lines it is on. Read from git a line at a time and cut at a limit, so a huge branch costs a
//! bounded read, never the whole diff in memory.

use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

/// How much of a diff is read: lines of it, and bytes.
pub struct Limits {
    pub lines: usize,
    pub bytes: usize,
}

/// Enough for any branch a person reviews line by line; a page of 20 000 lines still draws quickly.
pub const LIMITS: Limits = Limits { lines: 20_000, bytes: 4 << 20 };

/// git's empty tree: the base of a branch in a repo with no main yet.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// The diff from `base` to `head`: `{"files": [...], "truncated": bool, "lines": n}`. Each file is
/// `{path, old_path?, status: added|deleted|modified|renamed|copied, binary, added, removed, hunks,
/// cut?, omitted?}`; each hunk `{header, lines}`, and each line `[kind, old, new, text]`: kind
/// ` `, `+` or `-`, and its line numbers in the old and new file (null on the side it isn't on).
/// Past the limit, the file being read is `cut`, and the files after it are listed `omitted`
/// (named, with no hunks).
pub fn diff(repo: &Path, base: &str, head: &str, lim: &Limits) -> Result<Value> {
    let mut c = git(repo);
    c.args(["diff", "-M", "--no-color", "--no-ext-diff", "--no-textconv", "--src-prefix=a/", "--dst-prefix=b/", base, head]);
    let mut child = c.stdout(Stdio::piped()).stderr(Stdio::null()).spawn().context("running git diff")?;
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut files: Vec<File> = vec![];
    let (mut lines, mut bytes, mut truncated) = (0usize, 0usize, false);
    let mut buf = vec![];
    loop {
        buf.clear();
        if out.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        lines += 1;
        bytes += buf.len();
        if lines > lim.lines || bytes > lim.bytes {
            truncated = true;
            if let Some(f) = files.last_mut() {
                f.cut = true;
            }
            break;
        }
        let l = String::from_utf8_lossy(buf.strip_suffix(b"\n").unwrap_or(&buf)).into_owned();
        read_line(&mut files, l);
    }
    // Past the limit, git is stopped rather than read to the end.
    if truncated {
        let _ = child.kill();
    }
    let status = child.wait()?;
    if !truncated && !status.success() {
        anyhow::bail!("git diff {base} {head} failed");
    }
    let mut v: Vec<Value> = files.iter().map(File::json).collect();
    if truncated {
        // The files not reached, by name: what the page says it doesn't show.
        let seen: std::collections::HashSet<&str> = files.iter().map(|f| f.path.as_str()).collect();
        for (status, old, path) in name_status(repo, base, head)? {
            if !seen.contains(path.as_str()) {
                v.push(json!({ "path": path, "old_path": old, "status": status, "omitted": true, "hunks": [] }));
            }
        }
    }
    Ok(json!({ "files": v, "truncated": truncated, "lines": lines.min(lim.lines), "limit_lines": lim.lines, "limit_bytes": lim.bytes }))
}

fn git(repo: &Path) -> Command {
    let mut c = Command::new("git");
    // Paths as they are (UTF-8), quoted only where git must (a quote, a backslash, a control).
    c.arg("--git-dir").arg(repo).args(["-c", "core.quotePath=false"]);
    c
}

#[derive(Default)]
struct File {
    path: String,
    old_path: Option<String>,
    status: &'static str,
    binary: bool,
    added: u32,
    removed: u32,
    hunks: Vec<Hunk>,
    cut: bool,
    in_hunk: bool,
    // Where the next line of the current hunk is, on each side.
    old_at: u32,
    new_at: u32,
}

struct Hunk {
    header: String,
    lines: Vec<Value>,
}

impl File {
    fn json(&self) -> Value {
        let mut v = json!({
            "path": self.path, "status": self.status, "binary": self.binary, "added": self.added, "removed": self.removed,
            "hunks": self.hunks.iter().map(|h| json!({ "header": h.header, "lines": h.lines })).collect::<Vec<_>>(),
        });
        if let Some(o) = &self.old_path {
            v["old_path"] = json!(o);
        }
        if self.cut {
            v["cut"] = json!(true);
        }
        v
    }
}

/// One line of `git diff`'s output, into `files`.
fn read_line(files: &mut Vec<File>, l: String) {
    if let Some(rest) = l.strip_prefix("diff --git ") {
        // The header's paths are only read for a change with no ---/+++ lines (a mode change):
        // `a/<p> b/<p>`, the same path twice. Renames and the rest say their paths below.
        let n = rest.len().saturating_sub(5) / 2;
        let path = match (rest.get(..2), rest.get(2..2 + n), rest.get(2 + n..5 + n), rest.get(5 + n..)) {
            (Some("a/"), Some(p), Some(" b/"), Some(q)) if p == q => p.to_string(),
            _ => String::new(),
        };
        files.push(File { path, status: "modified", ..Default::default() });
        return;
    }
    let Some(f) = files.last_mut() else { return };
    if f.in_hunk {
        let (kind, text) = match l.split_at_checked(1) {
            Some((k, t)) => (k, t.to_string()),
            None => (" ", String::new()),
        };
        let h = f.hunks.last_mut().unwrap();
        match kind {
            "+" => {
                h.lines.push(json!(["+", null, f.new_at, text]));
                f.new_at += 1;
                f.added += 1;
                return;
            }
            "-" => {
                h.lines.push(json!(["-", f.old_at, null, text]));
                f.old_at += 1;
                f.removed += 1;
                return;
            }
            " " => {
                h.lines.push(json!([" ", f.old_at, f.new_at, text]));
                f.old_at += 1;
                f.new_at += 1;
                return;
            }
            // "\ No newline at end of file": about the line before; nothing to place.
            "\\" => return,
            _ => {}
        }
    }
    if let Some(h) = l.strip_prefix("@@ -") {
        // "@@ -s[,c] +t[,d] @@ context"
        let mut parts = h.split_whitespace();
        let start = |x: Option<&str>| x.and_then(|x| x.trim_start_matches('+').split(',').next()?.parse::<u32>().ok()).unwrap_or(0);
        f.old_at = start(parts.next());
        f.new_at = start(parts.next());
        f.in_hunk = true;
        f.hunks.push(Hunk { header: l.clone(), lines: vec![] });
    } else if l.starts_with("new file mode") {
        f.status = "added";
    } else if l.starts_with("deleted file mode") {
        f.status = "deleted";
    } else if let Some(p) = l.strip_prefix("rename from ").or_else(|| l.strip_prefix("copy from ")) {
        f.old_path = Some(unquote(p));
    } else if let Some(p) = l.strip_prefix("rename to ").or_else(|| l.strip_prefix("copy to ")) {
        f.status = if l.starts_with("rename") { "renamed" } else { "copied" };
        f.path = unquote(p);
    } else if let Some(p) = l.strip_prefix("--- ") {
        if p != "/dev/null" {
            let old = strip_side(&unquote(p.trim_end_matches('\t')), "a/");
            if f.path.is_empty() || f.status == "deleted" {
                f.path = old.clone();
            }
            if f.status == "renamed" || f.status == "copied" {
                f.old_path = Some(old);
            }
        }
    } else if let Some(p) = l.strip_prefix("+++ ") {
        if p != "/dev/null" {
            f.path = strip_side(&unquote(p.trim_end_matches('\t')), "b/");
        }
    } else if l.starts_with("Binary files ") || l == "GIT binary patch" {
        f.binary = true;
        // "Binary files a/x and /dev/null differ": a binary's paths are only here.
        if f.path.is_empty() {
            let inner = l.trim_start_matches("Binary files ").trim_end_matches(" differ");
            if let Some((a, b)) = inner.split_once(" and ") {
                f.path = if b == "/dev/null" { strip_side(&unquote(a), "a/") } else { strip_side(&unquote(b), "b/") };
            }
        }
    }
}

fn strip_side(p: &str, side: &str) -> String {
    p.strip_prefix(side).unwrap_or(p).to_string()
}

/// A path as git quotes it (`"a/tab\there"`, C-style with octal bytes), or as it is if unquoted.
fn unquote(p: &str) -> String {
    let Some(inner) = p.strip_prefix('"').and_then(|p| p.strip_suffix('"')) else { return p.to_string() };
    let (mut out, b) = (Vec::new(), inner.as_bytes());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            i += 1;
            match b[i] {
                b'n' => out.push(b'\n'),
                b't' => out.push(b'\t'),
                b'r' => out.push(b'\r'),
                b'a' => out.push(7),
                b'b' => out.push(8),
                b'f' => out.push(12),
                b'v' => out.push(11),
                b'0'..=b'7' => {
                    let digits: Vec<u8> = b[i..(i + 3).min(b.len())].iter().copied().take_while(|c| (b'0'..=b'7').contains(c)).collect();
                    out.push(digits.iter().fold(0u32, |n, c| n * 8 + (c - b'0') as u32) as u8);
                    i += digits.len() - 1;
                }
                c => out.push(c),
            }
        } else {
            out.push(b[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Every changed file, as (status, old path if renamed or copied, path): for naming what a cut
/// diff leaves out. `-z`, so no path is quoted.
fn name_status(repo: &Path, base: &str, head: &str) -> Result<Vec<(&'static str, Option<String>, String)>> {
    let out = git(repo).args(["diff", "-M", "--name-status", "-z", base, head]).output()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut it = text.split('\0').filter(|s| !s.is_empty());
    let mut v = vec![];
    while let Some(st) = it.next() {
        let status = match st.as_bytes().first() {
            Some(b'A') => "added",
            Some(b'D') => "deleted",
            Some(b'R') => "renamed",
            Some(b'C') => "copied",
            _ => "modified",
        };
        if matches!(status, "renamed" | "copied") {
            let old = it.next().unwrap_or_default().to_string();
            v.push((status, Some(old), it.next().unwrap_or_default().to_string()));
        } else {
            v.push((status, None, it.next().unwrap_or_default().to_string()));
        }
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::testfx::fx;

    #[test]
    fn a_branchs_diff_against_main_is_its_files_hunks_and_line_numbers_cut_at_the_limit() {
        let f = fx();
        let w = f.d.path().join("w");
        let body: String = (1..=30).map(|n| format!("line {n}\n")).collect();
        std::fs::write(w.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        std::fs::write(w.join("old.txt"), &body).unwrap();
        std::fs::write(w.join("gone.txt"), "bye\n").unwrap();
        f.commit("main", None, "base2");
        // Main moves on after the branch parts from it: that isn't the branch's change.
        f.git(&["checkout", "-q", "-B", "agent/d", "main"]);
        f.commit("main", Some("main"), "on-main-only");
        f.git(&["checkout", "-q", "agent/d"]);
        std::fs::write(w.join("a.txt"), "one\nTWO\nthree\nfour\nfive").unwrap();
        std::fs::rename(w.join("old.txt"), w.join("new.txt")).unwrap();
        std::fs::write(w.join("new.txt"), body.replace("line 30\n", "line thirty\n")).unwrap();
        std::fs::remove_file(w.join("gone.txt")).unwrap();
        std::fs::write(w.join("bin.dat"), [0u8, 1, 2, 0, 255]).unwrap();
        std::fs::write(w.join("tab\there \"q\".txt"), "x\n").unwrap();
        let head = f.commit("agent/d", None, "z-last");
        let v = f.forge.diff("r", "agent/d").unwrap();
        assert_eq!((v["head"].as_str(), v["truncated"].as_bool()), (Some(head.as_str()), Some(false)), "{v}");
        let files = v["files"].as_array().unwrap();
        let file = |p: &str| files.iter().find(|x| x["path"] == p).unwrap_or_else(|| panic!("{p} in {v}")).clone();
        let paths: Vec<&str> = files.iter().map(|x| x["path"].as_str().unwrap()).collect();
        assert!(!paths.contains(&"on-main-only"), "from where the branch parts from main: {paths:?}");
        assert_eq!(paths.len(), 6, "{paths:?}");
        // A changed line and a last line with no newline: each line with its numbers on each side.
        let a = file("a.txt");
        assert_eq!((a["status"].as_str(), a["added"].as_u64(), a["removed"].as_u64()), (Some("modified"), Some(2), Some(1)));
        let lines = &a["hunks"][0]["lines"];
        assert_eq!(lines[0], serde_json::json!([" ", 1, 1, "one"]));
        assert_eq!(lines[1], serde_json::json!(["-", 2, null, "two"]));
        assert_eq!(lines[2], serde_json::json!(["+", null, 2, "TWO"]));
        assert_eq!(lines.as_array().unwrap().last().unwrap(), &serde_json::json!(["+", null, 5, "five"]), "\\ No newline isn't a line");
        let r = file("new.txt");
        assert_eq!((r["status"].as_str(), r["old_path"].as_str()), (Some("renamed"), Some("old.txt")));
        assert_eq!(r["hunks"][0]["lines"].as_array().unwrap().iter().find(|l| l[0] == "+").unwrap(), &serde_json::json!(["+", null, 30, "line thirty"]));
        assert_eq!(file("gone.txt")["status"], "deleted");
        assert_eq!(file("z-last")["status"], "added");
        assert_eq!((file("bin.dat")["binary"].as_bool(), file("bin.dat")["status"].as_str()), (Some(true), Some("added")));
        assert_eq!(file("tab\there \"q\".txt")["hunks"][0]["lines"][0], serde_json::json!(["+", null, 1, "x"]), "a quoted path is read as it is");

        // Past the limit: the file being read is cut, and the rest are named, not lost.
        let cut = f.forge.diff_within("r", "agent/d", &Limits { lines: 12, bytes: 1 << 20 }).unwrap();
        assert_eq!(cut["truncated"], true, "{cut}");
        let cf = cut["files"].as_array().unwrap();
        assert_eq!(cf.len(), 6, "every file is still named: {cut}");
        assert_eq!(cf.iter().filter(|x| x["cut"] == true).count(), 1, "{cut}");
        assert!(cf.iter().any(|x| x["omitted"] == true && x["hunks"].as_array().unwrap().is_empty()), "{cut}");
        let shown: usize = cf.iter().flat_map(|x| x["hunks"].as_array().unwrap()).map(|h| h["lines"].as_array().unwrap().len()).sum();
        assert!(shown < 12, "{shown} lines shown");
        let by_bytes = f.forge.diff_within("r", "agent/d", &Limits { lines: 1000, bytes: 200 }).unwrap();
        assert_eq!(by_bytes["truncated"], true, "bytes limit too: {by_bytes}");

        // A branch with nothing main lacks has no changes.
        f.commit("agent/same", Some("main"), "same");
        f.git(&["checkout", "-q", "main"]);
        let m = crate::git::resolve(&f.bare, "refs/heads/agent/same").unwrap().unwrap();
        crate::git::update_ref(&f.bare, crate::forge::MAIN, &m, &crate::git::resolve(&f.bare, crate::forge::MAIN).unwrap().unwrap(), "test").unwrap();
        assert_eq!(f.forge.diff("r", "agent/same").unwrap()["files"], serde_json::json!([]));
    }

    #[test]
    fn unquotes_what_git_quotes() {
        assert_eq!(unquote("plain/path.rs"), "plain/path.rs");
        assert_eq!(unquote(r#""a/tab\there \"q\" caf\303\251""#), "a/tab\there \"q\" café");
    }
}
