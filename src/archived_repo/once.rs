//! `mf repo register-once` (mf-qv0n): makes one archived repository from a repository already in
//! the data root, on a server nobody has a shell on. A switch file shipped with the server asks for
//! it; `mf-start` runs this beside the serving mf at every start, and it does something at most once
//! per version of the file: after a failure, or a run that was killed, it waits for the file to
//! change. Once the archive is registered a start only checks it.
//!
//! The snapshot is a copy in a scratch directory on the data root's volume, and it is that copy's
//! refs that must be the agreed ones (their sha256 and number), so a source that changes while it
//! is copied registers nothing. The one ref allowed to have moved is the audit log's, which mf adds
//! to by itself, and only by further lines ([`agreed_list`]). Ref names are never printed or recorded: a failure after the copy
//! says its step only.
//!
//! mf's box dies when it runs out of memory, so before it copies and again before it registers the
//! step waits, up to [`WAIT`], for [`KEEP_FREE`] to be free.
//!
//! The result is kept in [`STATE`] and written, once per change, into a repository's audit log
//! (`register_once`), where `mf audit show` reads it from outside the server's machine.

use super::{Register, check, git_text, marker, reader, refs_of, register};
use crate::audit::AUDIT_REF;
use crate::config::{Principal, Role, Root};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// What must be free to go on: the step itself took about 430 MiB beside a loaded mf serve.
const KEEP_FREE: u64 = 700 << 20;
/// How long it waits for that, in all, and how often it looks.
const WAIT: Duration = Duration::from_secs(15 * 60);
const LOOK: Duration = Duration::from_secs(10);
/// Tries at the copy: a repack of the source while its files are hard linked can fail one.
const COPIES: usize = 3;

/// The run's scratch directory in the data root: the copy and its ref list.
const SCRATCH: &str = "register-once";
/// What the last run did, in the data root.
const STATE: &str = "register-once.json";

/// The switch file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Switch {
    /// The archive to make.
    name: String,
    /// The repository in the data root to make it from.
    source: String,
    owner: String,
    #[serde(default)]
    readers: Vec<String>,
    /// The agreed refs: the sha256 of their `<object> <ref>` lines in ref order, and how many.
    refs_sha256: String,
    refs: usize,
    /// The commit [`AUDIT_REF`] had in that list.
    audit: String,
    /// The repository whose audit log gets the result.
    report: String,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct State {
    /// sha256 of the switch file this is about.
    file: String,
    name: String,
    /// running, done or failed.
    result: String,
    step: String,
    /// The refs of the copy or the archive, once seen, and the commit of its audit log.
    refs_sha256: Option<String>,
    refs: Option<usize>,
    audit_commit: Option<String>,
    /// Whether the audit log has it.
    reported: bool,
}

impl State {
    /// Keeps what `list`, a repository's refs, comes to.
    fn saw(&mut self, list: &str) {
        self.refs = Some(list.lines().count());
        self.refs_sha256 = Some(hex::encode(Sha256::digest(list.as_bytes())));
        self.audit_commit = list.lines().find_map(|l| l.strip_suffix(AUDIT_REF)).map(|l| l.trim_end().to_string());
    }

    fn save(&self, root: &Root) -> Result<()> {
        let tmp = root.dir.join(format!("{STATE}.tmp"));
        let mut f = std::fs::File::create(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
        std::io::Write::write_all(&mut f, serde_json::to_string(self)?.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, root.dir.join(STATE)).context("keeping the result")
    }
}

fn load(root: &Root) -> Result<Option<State>> {
    let path = root.dir.join(STATE);
    match std::fs::read_to_string(&path) {
        Ok(t) => Ok(Some(serde_json::from_str(&t).with_context(|| format!("{} doesn't parse", path.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn remove(dir: &Path) -> Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("removing {}", dir.display())),
        _ => Ok(()),
    }
}

/// Removes what a killed run left: the scratch directory, and the half-made copy `register` had
/// under a hidden name.
fn clean(root: &Root, last: Option<&State>) -> Result<()> {
    remove(&root.dir.join(SCRATCH))?;
    let Some(s) = last.filter(|s| s.result == "running") else { return Ok(()) };
    let prefix = format!(".archive-{}-", s.name);
    for e in std::fs::read_dir(root.repos_dir())?.flatten() {
        if e.file_name().to_str().is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".git")) {
            remove(&e.path())?;
        }
    }
    Ok(())
}

/// The bytes the box can still take: its limit less what it uses, with page cache the kernel can
/// drop counted as free, shared memory not. `sys` is the box's /sys/fs/cgroup and `proc` its /proc.
fn free_memory(sys: &Path, proc: &Path) -> Result<u64> {
    let number = |name: &str| -> Result<u64> {
        let path = sys.join("memory").join(name);
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        text.trim().parse().with_context(|| format!("{} isn't a number", path.display()))
    };
    let info = std::fs::read_to_string(proc.join("meminfo")).context("reading meminfo")?;
    let field = |name: &str| info.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':')?.split_whitespace().next()?.parse::<u64>().ok()).unwrap_or(0) * 1024;
    let droppable = field("Inactive(file)").saturating_sub(field("Shmem"));
    // No limit on the box (v1 says a huge number): what the machine has free.
    let (limit, used) = (number("memory.limit_in_bytes")?, number("memory.usage_in_bytes")?);
    let room = limit.saturating_sub(used).min(field("MemAvailable"));
    Ok(room + droppable)
}

/// How much must be free and how long to wait for it: tests set their own.
struct Room {
    keep: u64,
    until: Instant,
    look: Duration,
    sys: PathBuf,
    proc: PathBuf,
}

impl Room {
    fn new() -> Self {
        let keep = std::env::var("MF_TEST_REGISTER_KEEP_MIB").ok().and_then(|v| v.parse::<u64>().ok()).map_or(KEEP_FREE, |m| m << 20);
        Room { keep, until: Instant::now() + WAIT, look: LOOK, sys: "/sys/fs/cgroup".into(), proc: "/proc".into() }
    }

    fn wait(&self) -> Result<()> {
        if self.keep == 0 {
            return Ok(());
        }
        loop {
            let free = free_memory(&self.sys, &self.proc)?;
            if free >= self.keep {
                return Ok(());
            }
            if Instant::now() >= self.until {
                bail!("only {} MiB are free, {} are needed", free >> 20, self.keep >> 20);
            }
            std::thread::sleep(self.look);
        }
    }
}

/// Runs what the switch file `file` asks; with no such file, only cleans up.
pub fn run(root: &Root, file: &Path) -> Result<()> {
    let last = load(root)?;
    clean(root, last.as_ref())?;
    let text = match std::fs::read_to_string(file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
    };
    let switch: Switch = toml::from_str(&text).with_context(|| format!("{} doesn't parse", file.display()))?;
    root.repo_path(&switch.report)?;
    if switch.report == switch.name || switch.report == switch.source {
        bail!("report is a repository of its own, not the source or the archive: a line in its audit log would change its refs");
    }
    let sha = hex::encode(Sha256::digest(text.as_bytes()));
    let same = last.as_ref().filter(|s| s.file == sha);
    let mut state = same.cloned().unwrap_or_else(|| State { file: sha.clone(), name: switch.name.clone(), ..State::default() });
    if root.repo_path(&switch.name)?.is_dir() && marker(&root.dir, &switch.name)?.is_some() {
        recheck(root, &switch, &mut state);
    } else if same.is_none() {
        attempt(root, &switch, &mut state)?;
    } else if state.result == "running" {
        // Killed: at the step it had reached.
        (state.result, state.reported) = ("failed".into(), false);
    }
    state.save(root)?;
    if !state.reported {
        report(root, &switch.report, &state)?;
        state.reported = true;
        state.save(root)?;
    }
    println!("register-once: {} at step {}", state.result, state.step);
    if state.result != "done" {
        bail!("it isn't tried again until {} changes", file.display());
    }
    Ok(())
}

/// A start with the archive registered only checks it; the result is news when it is another.
fn recheck(root: &Root, s: &Switch, state: &mut State) {
    let result = match checked(root, s) {
        Ok(()) => "done",
        Err(e) => {
            eprintln!("mf register-once: {e:#}");
            "failed"
        }
    };
    if state.result != result || state.step != "check" {
        (state.result, state.step, state.reported) = (result.into(), "check".into(), false);
        match root.repo_path(&s.name).and_then(|p| list_of(&p)) {
            Ok(list) => state.saw(&list),
            Err(_) => (state.refs_sha256, state.refs, state.audit_commit) = (None, None, None),
        }
    }
}

/// The registered archive is the one the file asks for, and every archive is as registered.
fn checked(root: &Root, s: &Switch) -> Result<()> {
    let m = marker(&root.dir, &s.name)?.context("it has no mark")?;
    let path = root.repo_path(&s.name)?;
    if !agreed(&path, &list_of(&path)?, s)? {
        bail!("the archive registered under that name has other refs");
    }
    let c = crate::store::open(&root.dir)?;
    let mut readers = s.readers.iter().map(|x| reader(&c, x)).collect::<Result<Vec<_>>>()?;
    readers.sort();
    readers.dedup();
    if m.owner != reader(&c, &s.owner)? || m.readers != readers {
        bail!("the archive registered under that name has another owner or other readers");
    }
    let bad = check(root)?.into_values().filter(Result::is_err).count();
    if bad > 0 {
        bail!("{bad} archived repositories are not as registered (mf repo check-archives)");
    }
    Ok(())
}

pub(super) fn list_of(repo: &Path) -> Result<String> {
    git_text(repo, &["for-each-ref", "--format=%(objectname) %(refname)"])
}

/// Whether `list`, the refs of `repo`, is the agreed one.
fn agreed(repo: &Path, list: &str, s: &Switch) -> Result<bool> {
    let list = agreed_list(repo, list, &s.audit)?;
    Ok(list.lines().count() == s.refs && hex::encode(Sha256::digest(list.as_bytes())) == s.refs_sha256)
}

/// `list` with the agreed commit `audit` in the place of [`AUDIT_REF`]'s. mf adds lines to that log
/// by itself (upkeep, a CI drain), so it may have moved on: then the agreed commit must be in its
/// history, and the log there the start, byte for byte, of a log whose chain holds.
pub(super) fn agreed_list(repo: &Path, list: &str, audit: &str) -> Result<String> {
    let end = format!(" {AUDIT_REF}");
    let now = list.lines().find_map(|l| l.strip_suffix(&end)).context("it has no audit log")?;
    if now != audit {
        if !crate::git::is_ancestor(repo, audit, now)? {
            bail!("its audit log doesn't follow the agreed commit");
        }
        // git_text refuses what isn't UTF-8, so the strings compare as the bytes do.
        let log = |c: &str| git_text(repo, &["cat-file", "blob", &format!("{c}:{}", crate::audit::FILE)]);
        let (old, new) = (log(audit)?, log(now)?);
        if !new.starts_with(&old) {
            bail!("the agreed lines of its audit log were changed");
        }
        crate::audit::verify_lines(&new, None)?;
    }
    Ok(list.replace(&format!("{now}{end}\n"), &format!("{audit}{end}\n")))
}

/// The one try: each step is saved before it starts, so a killed run says where it was. A "started"
/// line goes into the audit log first: a run that can't say what it does does nothing.
fn attempt(root: &Root, s: &Switch, state: &mut State) -> Result<()> {
    report(root, &s.report, &State { result: "started".into(), step: "start".into(), ..state.clone() })?;
    let scratch = root.dir.join(SCRATCH);
    let tried = steps(root, s, state, &scratch);
    let cleaned = remove(&scratch);
    state.result = match tried.and(cleaned) {
        Ok(()) => "done".into(),
        Err(e) => {
            // What git and register say may name refs: only the steps before the copy say why.
            if matches!(state.step.as_str(), "source" | "owner" | "memory") {
                eprintln!("mf register-once: {e:#}");
            }
            "failed".into()
        }
    };
    Ok(())
}

/// Saves that the run is at `step`, before it starts it.
fn at(root: &Root, state: &mut State, step: &str) -> Result<()> {
    (state.result, state.step, state.reported) = ("running".into(), step.into(), false);
    state.save(root)
}

fn steps(root: &Root, s: &Switch, state: &mut State, scratch: &Path) -> Result<()> {
    let room = Room::new();
    at(root, state, "source")?;
    let source = root.repo_path(&s.source)?;
    if !source.is_dir() {
        bail!("no repository {:?} to copy", s.source);
    }
    at(root, state, "owner")?;
    let c = crate::store::open(&root.dir)?;
    for who in std::iter::once(&s.owner).chain(&s.readers) {
        reader(&c, who)?;
    }
    at(root, state, "memory")?;
    room.wait()?;
    at(root, state, "copy")?;
    std::fs::create_dir(scratch)?;
    let (copy, list) = (scratch.join("copy.git"), scratch.join("refs"));
    let refs = copied(&source, &copy)?;
    state.saw(&refs);
    at(root, state, "refs")?;
    if !agreed(&copy, &refs, s)? {
        bail!("the copy's refs are not the agreed ones");
    }
    std::fs::write(&list, refs)?;
    at(root, state, "memory")?;
    room.wait()?;
    at(root, state, "register")?;
    register(root, &Register { name: &s.name, from: &copy, refs: &list, owner: &s.owner, readers: &s.readers })?;
    at(root, state, "check")?;
    checked(root, s)
}

/// [`snapshot`], tried [`COPIES`] times.
fn copied(source: &Path, copy: &Path) -> Result<String> {
    for _ in 1..COPIES {
        if let Ok(refs) = snapshot(source, copy) {
            return Ok(refs);
        }
        remove(copy)?;
    }
    snapshot(source, copy)
}

/// A bare copy of `source` with HEAD at main and without mf's scratch refs, and its ref list.
fn snapshot(source: &Path, copy: &Path) -> Result<String> {
    let out = std::process::Command::new("git").args(["clone", "--quiet", "--mirror", "--"]).arg(source).arg(copy).output().context("starting git")?;
    if !out.status.success() {
        bail!("git clone: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    for name in refs_of(copy)?.keys().filter(|n| super::NOT_KEPT.iter().any(|p| n.starts_with(p))) {
        git_text(copy, &["update-ref", "-d", name])?;
    }
    git_text(copy, &["symbolic-ref", "HEAD", crate::base::MAIN])?;
    list_of(copy)
}

fn report(root: &Root, repo: &str, state: &State) -> Result<()> {
    let said = serde_json::json!({ "result": state.result, "step": state.step, "refs_sha256": state.refs_sha256, "refs": state.refs, "audit_commit": state.audit_commit });
    report_line(root, repo, "register_once", said)
}

/// Adds mf's own `event` line to `repo`'s audit log.
pub(super) fn report_line(root: &Root, repo: &str, event: &str, said: serde_json::Value) -> Result<()> {
    let path: PathBuf = root.repo_path(repo)?;
    super::refuse_write_at(&path)?;
    let mf = Principal { user: "mf".into(), role: Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
    crate::audit::append(&path, &mf, event, said).with_context(|| format!("writing the result into {repo}'s audit log"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A box of 2 GiB using 1.9, 300 MiB of it page cache the kernel can drop, 100 of that shared.
    #[test]
    fn free_memory_counts_droppable_page_cache_and_not_shared_memory_and_waiting_ends() {
        let d = tempfile::tempdir().unwrap();
        let (sys, proc) = (d.path().join("sys"), d.path().join("proc"));
        std::fs::create_dir_all(sys.join("memory")).unwrap();
        std::fs::create_dir_all(&proc).unwrap();
        std::fs::write(sys.join("memory/memory.limit_in_bytes"), format!("{}\n", 2048u64 << 20)).unwrap();
        std::fs::write(sys.join("memory/memory.usage_in_bytes"), format!("{}\n", 1900u64 << 20)).unwrap();
        std::fs::write(proc.join("meminfo"), "MemAvailable:     151552 kB\nInactive(file):   307200 kB\nShmem:            102400 kB\n").unwrap();
        assert_eq!(free_memory(&sys, &proc).unwrap() >> 20, 148 + 200);
        let mut room = Room { keep: 349 << 20, until: Instant::now(), look: Duration::ZERO, sys, proc };
        assert!(room.wait().unwrap_err().to_string().contains("348 MiB"));
        room.keep = 348 << 20;
        room.wait().unwrap();
    }
}
