//! A branch's changes as JSON, for the review page (mf-t50.6): `git diff base head`, file by file
//! and hunk by hunk, each line with its numbers on both sides, so the page can put a thread at the
//! lines it is on. Read from git a line at a time and cut at a limit, so a huge branch costs a
//! bounded read, never the whole diff in memory.

use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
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
/// cut?, omitted?, lfs?}`; each hunk `{header, lines}`, and each line `[kind, old, new, text]`: kind
/// ` `, `+` or `-`, and its line numbers in the old and new file (null on the side it isn't on).
/// Past the limit, the file being read is `cut`, and the files after it are listed `omitted`
/// (named, with no hunks). A file whose old or new blob is an LFS pointer is an object instead
/// (mf-1l2.4): `lfs: {old, new}`, each `{oid, size}` or null, and no hunk of the pointer's text.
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
    mark_lfs(repo, base, head, &mut v)?;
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

/// Every changed file that is an LFS object on either side says so: `lfs: {old, new}`, each
/// `{oid, size}` (null on a side the file isn't on), and no hunk of the pointer's own text
/// (mf-1l2.4). The pointer's three lines are not the change to review; the object is. A file that
/// isn't a pointer is left exactly as it was.
fn mark_lfs(repo: &Path, base: &str, head: &str, files: &mut [Value]) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let blobs = changed_blobs(repo, base, head)?;
    let mut shas = HashSet::new();
    for p in files.iter().filter_map(|f| f["path"].as_str()) {
        if let Some((old, new)) = blobs.get(p) {
            shas.extend(old.iter().chain(new.iter()).cloned());
        }
    }
    let bodies = pointer_sized_blobs(repo, &shas)?;
    let pointer = |sha: &Option<String>| sha.as_ref().and_then(|s| bodies.get(s)).and_then(|b| crate::lfs::parse_pointer(b));
    for f in files.iter_mut() {
        let Some(path) = f["path"].as_str().map(str::to_string) else { continue };
        let Some((old, new)) = blobs.get(&path) else { continue };
        let (old, new) = (pointer(old), pointer(new));
        if old.is_none() && new.is_none() {
            continue;
        }
        let side = |p: &Option<crate::lfs::Pointer>| match p {
            Some(p) => json!({ "oid": p.oid, "size": p.size }),
            None => Value::Null,
        };
        f["lfs"] = json!({ "old": side(&old), "new": side(&new) });
        f["hunks"] = json!([]);
        f["added"] = json!(0);
        f["removed"] = json!(0);
    }
    Ok(())
}

/// Each changed file's old and new blob, by its new path (as `File.path` is, a rename's too). The
/// all-zero sha is a side the file isn't on. `--raw` is how a diff names the blobs themselves.
type ChangedBlobs = HashMap<String, (Option<String>, Option<String>)>;

fn changed_blobs(repo: &Path, base: &str, head: &str) -> Result<ChangedBlobs> {
    let out = git_input(repo, &["diff", "-M", "--raw", "--no-abbrev", "-z", base, head], "")?;
    let text = String::from_utf8_lossy(&out).into_owned();
    let mut it = text.split('\0').filter(|s| !s.is_empty());
    let mut m = HashMap::new();
    while let Some(header) = it.next() {
        let Some(fields) = header.strip_prefix(':') else { continue };
        let f: Vec<&str> = fields.splitn(5, ' ').collect();
        let (Some(old), Some(new), Some(status)) = (f.get(2), f.get(3), f.get(4)) else { continue };
        let sha = |s: &str| (!s.bytes().all(|b| b == b'0')).then(|| s.to_string());
        let (old, new) = (sha(old), sha(new));
        // A rename or copy names its old path and then its new one; the rest name one path.
        if matches!(status.as_bytes().first(), Some(b'R' | b'C')) {
            it.next();
        }
        if let Some(path) = it.next() {
            m.insert(path.to_string(), (old, new));
        }
    }
    Ok(m)
}

/// The blobs among `shas` no larger than a pointer, by id: a pointer is tiny (`lfs::POINTER_MAX`),
/// so a bigger blob is never read whole to see whether it is one.
fn pointer_sized_blobs(repo: &Path, shas: &HashSet<String>) -> Result<HashMap<String, Vec<u8>>> {
    if shas.is_empty() {
        return Ok(HashMap::new());
    }
    let input: String = shas.iter().map(|s| format!("{s}\n")).collect();
    let checked = git_input(repo, &["cat-file", "--batch-check"], &input)?;
    let small: Vec<String> = String::from_utf8_lossy(&checked)
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let [sha, "blob", size] = f.as_slice() else { return None };
            size.parse::<u64>().ok().filter(|n| *n <= crate::lfs::POINTER_MAX).map(|_| sha.to_string())
        })
        .collect();
    if small.is_empty() {
        return Ok(HashMap::new());
    }
    let input: String = small.iter().map(|s| format!("{s}\n")).collect();
    let out = git_input(repo, &["cat-file", "--batch"], &input)?;
    let mut m = HashMap::new();
    let mut rest = &out[..];
    for sha in small {
        let Some(nl) = rest.iter().position(|b| *b == b'\n') else { break };
        let size: usize = String::from_utf8_lossy(&rest[..nl]).rsplit(' ').next().and_then(|s| s.parse().ok()).unwrap_or(0);
        rest = &rest[nl + 1..];
        if rest.len() < size {
            break;
        }
        m.insert(sha, rest[..size].to_vec());
        rest = &rest[(size + 1).min(rest.len())..];
    }
    Ok(m)
}

/// `git` in `repo` with `input` on its stdin, and its stdout: for `cat-file`'s batch answers.
/// Its input grows with the answer (a line per changed blob), so it is written from a thread
/// while git's output is read, never all before it.
fn git_input(repo: &Path, args: &[&str], input: &str) -> Result<Vec<u8>> {
    let mut cmd = git(repo);
    cmd.args(args);
    let out = crate::git::output_with_input(cmd, input.as_bytes()).with_context(|| format!("git {}", args.join(" ")))?;
    if !out.status.success() {
        anyhow::bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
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
        crate::git::update_ref(&f.bare, crate::base::MAIN, &m, &crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap(), "test").unwrap();
        assert_eq!(f.forge.diff("r", "agent/same").unwrap()["files"], serde_json::json!([]));
    }

    #[test]
    fn an_lfs_pointer_is_an_object_with_its_sizes_and_oids_not_its_lines() {
        // mf-1l2.4: a changed LFS file is the object, not the pointer's three lines; a normal
        // file beside it keeps its hunks, status and counts as any other.
        use sha2::{Digest, Sha256};
        let f = fx();
        let oid = |body: &str| hex::encode(Sha256::digest(body.as_bytes()));
        let pointer = |body: &str, size: u64| format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {size}\n", oid(body));
        f.commit_file("main", None, "big.bin", &pointer("the old object", 4_096));
        f.commit_file("main", None, "plain.txt", "one\ntwo\n");
        // The branch: the pointer changes size, another is added, and a normal file changes.
        f.commit_file("agent/lfs", Some("main"), "big.bin", &pointer("another object", 5 << 20));
        f.commit_file("agent/lfs", None, "new.bin", &pointer("a new object", 12_000));
        f.commit_file("agent/lfs", None, "plain.txt", "one\nTWO\n");
        let v = f.forge.diff("r", "agent/lfs").unwrap();
        let files = v["files"].as_array().unwrap();
        let file = |p: &str| files.iter().find(|x| x["path"] == p).unwrap_or_else(|| panic!("{p} in {v}")).clone();

        let changed = file("big.bin");
        assert_eq!(changed["status"], "modified");
        assert_eq!(changed["lfs"], serde_json::json!({
            "old": { "oid": oid("the old object"), "size": 4_096 },
            "new": { "oid": oid("another object"), "size": 5 << 20 },
        }), "{changed}");
        assert_eq!(changed["hunks"], serde_json::json!([]), "no pointer text: {changed}");
        assert_eq!((changed["added"].as_u64(), changed["removed"].as_u64()), (Some(0), Some(0)), "the pointer's lines are not additions: {changed}");

        let added = file("new.bin");
        assert_eq!(added["status"], "added");
        assert_eq!(added["lfs"], serde_json::json!({
            "old": null,
            "new": { "oid": oid("a new object"), "size": 12_000 },
        }), "{added}");
        assert_eq!(added["hunks"], serde_json::json!([]), "{added}");

        // A normal file is unchanged in shape: its hunks and counts, and no lfs key at all.
        let plain = file("plain.txt");
        assert!(plain.get("lfs").is_none(), "{plain}");
        assert_eq!(plain["hunks"][0]["lines"][1], serde_json::json!(["-", 2, null, "two"]), "{plain}");
        assert_eq!((plain["added"].as_u64(), plain["removed"].as_u64()), (Some(1), Some(1)), "{plain}");
    }

    #[test]
    fn unquotes_what_git_quotes() {
        assert_eq!(unquote("plain/path.rs"), "plain/path.rs");
        assert_eq!(unquote(r#""a/tab\there \"q\" caf\303\251""#), "a/tab\there \"q\" café");
    }

    #[test]
    fn diff_of_five_thousand_changed_files_finishes_and_gives_all_of_them() {
        let f = fx();
        let old: Vec<(String, Vec<u8>)> = (0..5000).map(|i| (format!("f{i:04}"), format!("old {i}\n").into_bytes())).collect();
        let new: Vec<(String, Vec<u8>)> = (0..5000).map(|i| (format!("f{i:04}"), format!("new {i}\n").into_bytes())).collect();
        let base = crate::testfx::fast_import_commit(&f.bare, "refs/heads/agent/bulk-base", None, &old);
        let head = crate::testfx::fast_import_commit(&f.bare, "refs/heads/agent/bulk", Some(&base), &new);
        let (tx, rx) = std::sync::mpsc::channel();
        let repo = f.bare.clone();
        let started = std::time::Instant::now();
        let h = std::thread::spawn(move || {
            let lim = Limits { lines: 100_000, bytes: 64 << 20 };
            let _ = tx.send(super::diff(&repo, &base, &head, &lim));
        });
        // Old stdin/stdout order deadlocks here: fail with a bound instead of hanging the suite.
        let v = rx.recv_timeout(std::time::Duration::from_secs(30)).unwrap_or_else(|_| panic!("the 5,000-file diff did not finish in 30s (git stdin/stdout deadlock?)"));
        h.join().unwrap();
        let elapsed = started.elapsed();
        let v = v.unwrap();
        println!("diff of 5,000 changed files took {:.2}s", elapsed.as_secs_f64());
        assert_eq!(v["truncated"], false, "fixture fits in the test's limits: {v}");
        let files = v["files"].as_array().unwrap();
        assert_eq!(files.len(), 5000, "all 5,000 changed files are listed");
        let by_path: HashMap<&str, &Value> = files.iter().map(|f| (f["path"].as_str().unwrap(), f)).collect();
        assert_eq!(by_path.len(), 5000);
        for i in 0..5000 {
            let p = format!("f{i:04}");
            let f = by_path.get(p.as_str()).unwrap_or_else(|| panic!("{p} is in the diff"));
            assert_eq!(f["status"], "modified", "{p}: {f}");
            assert_eq!((f["added"].as_u64(), f["removed"].as_u64()), (Some(1), Some(1)), "{p}: {f}");
        }
    }

    #[test]
    fn a_git_that_ends_early_with_an_error_is_heard_not_a_broken_pipe() {
        let f = fx();
        // mktree fails at the first line and exits; the rest is more than a pipe holds, so the
        // writer gets a broken pipe, but git's stderr must be the error the caller sees.
        let input = format!("not a tree entry\n{}", "x\n".repeat(100_000));
        let e = format!("{:#}", super::git_input(&f.bare, &["mktree"], &input).unwrap_err());
        assert!(e.contains("git mktree: fatal: input format error"), "the caller hears git's error: {e}");
        assert!(!e.to_lowercase().contains("broken pipe"), "not the writer's broken pipe: {e}");
    }

    #[test]
    fn a_failed_stdin_write_when_git_succeeds_is_an_error_not_a_short_answer() {
        let f = fx();
        // rev-parse succeeds without reading stdin; the large write fails with a broken pipe,
        // which is an error, not an empty (short) answer taken as the whole output.
        let input = "x".repeat(1 << 20);
        let e = format!("{:#}", super::git_input(&f.bare, &["rev-parse", "--git-dir"], &input).unwrap_err());
        assert!(e.contains("writing git's stdin"), "the write failure is reported: {e}");
    }
}
