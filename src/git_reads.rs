//! Long-lived git readers (mf-mobl): a repo's objects and refs are read through a few
//! `git cat-file --batch-command` processes kept open, not a git process per read. mf ran at its
//! CPU limit, mostly git children: one status started 6 git processes, a review 9, the queue
//! page 7. Native, 100 lookups took 270 ms with a process each and 4 ms through one open process.
//!
//! - A small pool per repo ([`POOL`] kept idle); a burst past it starts more, closed after.
//! - Every answer has a deadline ([`ANSWER_WITHIN`]): a late, dead or garbled reader is killed
//!   and its ask fails as an error. Only git's own "<name> missing" means not there (mf-zyms: a
//!   failed read is never "not there").
//! - An ask is one short line and its answer is read in full before the next, by a thread of the
//!   reader's own, so neither side blocks on a full pipe (mf-gdo4).
//! - A reader sees refs and objects written after it started (a push, a note) at once, and reads
//!   on after a gc or repack; a maintenance pass closes the repo's readers all the same
//!   ([`forget`]).

use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Readers kept open per repo between asks.
pub const POOL: usize = 2;
/// The longest a reader may take to answer one ask.
/// Test builds wait long (mf-f8wm: 2 s failed fixtures on a loaded CI box, run 8731); only the stall
/// test shortens it, for its own thread, with `STALL_DEADLINE`.
pub const ANSWER_WITHIN: Duration = if cfg!(test) { Duration::from_secs(60) } else { Duration::from_secs(10) };

#[cfg(test)]
thread_local! {
    /// A shorter deadline for this thread's asks (the stall test's).
    static STALL_DEADLINE: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
}

/// The deadline of the asks on this thread: `ANSWER_WITHIN`, bar a test's own.
fn answer_within() -> Duration {
    #[cfg(test)]
    if let Some(d) = STALL_DEADLINE.with(|d| d.get()) {
        return d;
    }
    ANSWER_WITHIN
}

/// An object as a reader found it.
#[derive(Debug, Clone, PartialEq)]
pub enum Obj {
    /// git says there is no such object (or the name names none).
    Missing,
    Found { oid: String, kind: String, data: Option<Vec<u8>> },
}

/// One open `git cat-file --batch-command`.
struct Reader {
    child: Child,
    stdin: ChildStdin,
    /// What it writes, in the chunks it wrote them; closed when it exits.
    out: Receiver<Vec<u8>>,
    buf: Vec<u8>,
    /// The repo's packs when it opened (`pack_stamp`): a reader keeps the packs it mapped, so
    /// one opened before a repack would hold deleted packs' disk until it closed.
    packs: u64,
    /// The git it runs. The pool is the whole process's while a test's other git is one
    /// thread's, so a reader is only handed to a caller who would have opened the same (mf-6mqm).
    program: String,
}

/// A stamp of `repo`'s packs: objects/pack's time and inode and the names in it (a few stat
/// calls, no git). A repack or gc by anyone (receive-pack's gc --auto, maintenance) changes it.
fn pack_stamp(repo: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    use std::os::unix::fs::MetadataExt;
    let dir = repo.join("objects/pack");
    let mut h = std::collections::hash_map::DefaultHasher::new();
    if let Ok(m) = std::fs::metadata(&dir) {
        (m.mtime(), m.mtime_nsec(), m.ino()).hash(&mut h);
    }
    let mut names: Vec<_> = std::fs::read_dir(&dir).map(|d| d.flatten().map(|e| e.file_name()).collect()).unwrap_or_default();
    names.sort();
    names.hash(&mut h);
    h.finish()
}

impl Reader {
    fn open(program: &str, repo: &Path, packs: u64) -> Result<Reader> {
        let mut child = Command::new(program)
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .arg("--git-dir")
            .arg(repo)
            .args(["cat-file", "--batch-command"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("starting git cat-file --batch-command in {}", repo.display()))?;
        let stdin = child.stdin.take().expect("piped");
        let mut stdout = child.stdout.take().expect("piped");
        let (tx, out) = channel();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut b = vec![0u8; 64 << 10];
            while let Ok(n) = stdout.read(&mut b) {
                if n == 0 || tx.send(b[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Ok(Reader { child, stdin, out, buf: vec![], packs, program: program.to_string() })
    }

    /// More of what it wrote, until `until`.
    fn fill(&mut self, until: Instant) -> Result<()> {
        match self.out.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(chunk) => {
                self.buf.extend_from_slice(&chunk);
                Ok(())
            }
            Err(RecvTimeoutError::Timeout) => bail!("git cat-file didn't answer within {}s", answer_within().as_secs()),
            Err(RecvTimeoutError::Disconnected) => bail!("git cat-file ended"),
        }
    }

    fn line(&mut self, until: Instant) -> Result<String> {
        loop {
            if let Some(i) = self.buf.iter().position(|b| *b == b'\n') {
                let l: Vec<u8> = self.buf.drain(..=i).collect();
                return String::from_utf8(l[..i].to_vec()).context("git cat-file's answer isn't text");
            }
            self.fill(until)?;
        }
    }

    fn bytes(&mut self, n: usize, until: Instant) -> Result<Vec<u8>> {
        while self.buf.len() < n {
            self.fill(until)?;
        }
        Ok(self.buf.drain(..n).collect())
    }

    /// One ask, `info` or `contents`, answered in full.
    fn ask(&mut self, what: &str, name: &str) -> Result<Obj> {
        let until = Instant::now() + answer_within();
        self.stdin.write_all(format!("{what} {name}\n").as_bytes()).context("asking git cat-file")?;
        self.stdin.flush().context("asking git cat-file")?;
        let head = self.line(until)?;
        if head.strip_suffix(" missing") == Some(name) {
            return Ok(Obj::Missing);
        }
        let mut f = head.split(' ');
        let (Some(oid), Some(kind), Some(size), None) = (f.next(), f.next(), f.next(), f.next()) else {
            bail!("git cat-file answered {what} {name} with {head:?}");
        };
        let size: usize = size.parse().map_err(|_| anyhow!("git cat-file answered {what} {name} with {head:?}"))?;
        if oid.len() < 40 || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("git cat-file answered {what} {name} with {head:?}");
        }
        let data = if what == "contents" {
            let mut d = self.bytes(size + 1, until)?;
            if d.pop() != Some(b'\n') {
                bail!("git cat-file's {name} didn't end where it said");
            }
            Some(d)
        } else {
            None
        };
        Ok(Obj::Found { oid: oid.to_string(), kind: kind.to_string(), data })
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The idle readers of each repo.
static IDLE: Mutex<Option<HashMap<PathBuf, Vec<Reader>>>> = Mutex::new(None);

/// The git a reader runs (a test's may stall or die).
#[cfg(not(test))]
fn program(_repo: &Path) -> String {
    "git".into()
}
#[cfg(test)]
fn program(repo: &Path) -> String {
    tests::program_for(repo)
}

/// Asks `repo`'s readers for `name` (`info`: its id and kind; `contents`: its bytes too).
/// A reader that fails is closed and the ask is an error, but for one that was already gone
/// before it answered a byte (killed while idle): the ask goes once more, to a new reader.
pub fn ask(repo: &Path, what: &str, name: &str) -> Result<Obj> {
    if name.contains('\n') || name.is_empty() {
        bail!("not an object name: {name:?}");
    }
    let packs = pack_stamp(repo);
    let program = program(repo);
    let mut pooled = take(repo, packs, &program);
    loop {
        let from_pool = pooled.is_some();
        let mut r = match pooled.take() {
            Some(r) => r,
            None => Reader::open(&program, repo, packs)?,
        };
        match r.ask(what, name) {
            Ok(o) => {
                give_back(repo, r, packs);
                return Ok(o);
            }
            // An idle reader already gone before it answered a byte (killed while it waited): it
            // died idle, not on this ask, which goes once more to a new reader.
            Err(_) if from_pool && r.buf.is_empty() && r.child.try_wait().ok().flatten().is_some() => continue,
            Err(e) => return Err(e.context(format!("reading {name} in {}", repo.display()))),
        }
    }
}

/// An idle reader of `repo` running `program`, opened on its packs as they are now (`packs`). The
/// repo's readers opened before its packs changed are closed (mf-mobl: they kept a repack's
/// deleted packs), and so are those running another program.
fn take(repo: &Path, packs: u64, program: &str) -> Option<Reader> {
    let stale;
    let r = {
        let mut idle = IDLE.lock().unwrap_or_else(PoisonError::into_inner);
        let v = idle.get_or_insert_with(HashMap::new).get_mut(repo)?;
        stale = if v.iter().any(|r| r.packs != packs || r.program != program) { std::mem::take(v) } else { vec![] };
        v.pop()
    };
    drop(stale);
    r
}

fn give_back(repo: &Path, r: Reader, packs: u64) {
    if r.packs != packs {
        return;
    }
    let mut idle = IDLE.lock().unwrap_or_else(PoisonError::into_inner);
    let v = idle.get_or_insert_with(HashMap::new).entry(repo.to_path_buf()).or_default();
    if v.len() < POOL {
        v.push(r);
    }
    // Past the pool, dropped (outside the lock would be kinder, but a kill is quick).
}

/// Closes `repo`'s idle readers (after a gc or repack, or when the repo goes).
pub fn forget(repo: &Path) {
    let gone = IDLE.lock().unwrap_or_else(PoisonError::into_inner).as_mut().and_then(|m| m.remove(repo));
    drop(gone);
}

/// The commit `name` names, or None.
pub fn commit(repo: &Path, name: &str) -> Result<Option<String>> {
    match ask(repo, "info", &format!("{name}^{{commit}}"))? {
        Obj::Missing => Ok(None),
        Obj::Found { oid, kind, .. } if kind == "commit" => Ok(Some(oid)),
        Obj::Found { kind, .. } => bail!("{name}^{{commit}} is a {kind}"),
    }
}

/// The blob `spec` (`rev:path`) as text, or None when there is none (or it isn't a blob).
pub fn blob(repo: &Path, spec: &str) -> Result<Option<String>> {
    match ask(repo, "contents", spec)? {
        Obj::Found { kind, data: Some(d), .. } if kind == "blob" => Ok(Some(String::from_utf8_lossy(&d).into_owned())),
        _ => Ok(None),
    }
}

/// The note under `notes_ref` on `sha`, trimmed, or None: through each fanout git may have used
/// (`sha`, `ab/rest`, `ab/cd/rest`).
pub fn note(repo: &Path, notes_ref: &str, sha: &str) -> Result<Option<String>> {
    if sha.len() < 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        // A name, not an id: what it names first.
        return match commit(repo, sha)? {
            Some(id) => note(repo, notes_ref, &id),
            None => Ok(None),
        };
    }
    let paths = [sha.to_string(), format!("{}/{}", &sha[..2], &sha[2..]), format!("{}/{}/{}", &sha[..2], &sha[2..4], &sha[4..])];
    for p in paths {
        if let Obj::Found { kind, data: Some(d), .. } = ask(repo, "contents", &format!("{notes_ref}:{p}"))?
            && kind == "blob"
        {
            return Ok(Some(String::from_utf8_lossy(&d).trim().to_string()));
        }
    }
    Ok(None)
}

/// A commit's whole message, trimmed.
pub fn message(repo: &Path, sha: &str) -> Result<String> {
    match ask(repo, "contents", sha)? {
        Obj::Found { kind, data: Some(d), .. } if kind == "commit" => {
            let text = String::from_utf8_lossy(&d);
            Ok(text.split_once("\n\n").map_or("", |(_, m)| m).trim().to_string())
        }
        Obj::Missing => bail!("no commit {sha}"),
        Obj::Found { kind, .. } => bail!("{sha} is a {kind}, not a commit"),
    }
}

/// What `git for-each-ref <args>` said for a repo, while its refs' stamp held.
struct Listing {
    stamp: u64,
    /// Whether `stamp` was already settled (STAMP_SETTLED old) when the listing was made: only
    /// then is it kept.
    settled: bool,
    out: Arc<String>,
    /// The repo's change generation (mf-i3lj) when it was listed.
    generation: String,
    /// A listing that changed with no change mark: its generation then, and when (see `listing`).
    suspect: Option<(String, Instant)>,
}

/// A listing's key: the repo and for-each-ref's arguments.
type ListingKey = (PathBuf, Vec<String>);

static LISTINGS: Mutex<Option<HashMap<ListingKey, Listing>>> = Mutex::new(None);

/// How recently a ref may have changed for its stamp to be trusted: a ref written twice within it
/// could leave the same stamp, so a listing then is worked out again.
const STAMP_SETTLED: Duration = Duration::from_secs(1);
/// How long a ref change may go without its repo's change mark before it is called a missed one.
const MARK_WITHIN: Duration = Duration::from_secs(30);
/// Listings kept across every repo before they are all dropped.
const MAX_LISTINGS: usize = 1000;

/// A stamp of `repo`'s refs, and when they last changed: packed-refs (size, time, inode) and the
/// time of every directory under refs/, where git renames each loose ref it writes into place. No
/// git process: a few stat calls.
fn refs_stamp(repo: &Path) -> Result<(u64, std::time::SystemTime)> {
    use std::hash::{Hash, Hasher};
    use std::os::unix::fs::MetadataExt;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut newest = std::time::UNIX_EPOCH;
    let mut note = |p: &Path, m: &std::fs::Metadata, h: &mut std::collections::hash_map::DefaultHasher| {
        p.hash(h);
        (m.mtime(), m.mtime_nsec(), m.ino(), m.len()).hash(h);
        if let Ok(t) = m.modified() {
            newest = newest.max(t);
        }
    };
    match std::fs::metadata(repo.join("packed-refs")) {
        Ok(m) => note(&repo.join("packed-refs"), &m, &mut h),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0u8.hash(&mut h),
        Err(e) => return Err(e).with_context(|| format!("reading {}'s packed-refs", repo.display())),
    }
    // A directory under refs/ that goes while it is walked (git removes an emptied one, such as a
    // temporary notes ref's: CI run 8614) is skipped: its parent's time moved, so the stamp is
    // new and too young to trust anyway. Only refs/ itself must be there.
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let root = repo.join("refs");
    let mut dirs = vec![root.clone()];
    while let Some(d) = dirs.pop() {
        let (m, entries) = match std::fs::metadata(&d).and_then(|m| Ok((m, std::fs::read_dir(&d)?))) {
            Ok(x) => x,
            Err(e) if gone(&e) && d != root => continue,
            Err(e) => return Err(e).with_context(|| format!("reading {}", d.display())),
        };
        note(&d, &m, &mut h);
        for e in entries {
            let e = match e {
                Ok(e) => e,
                Err(e) if gone(&e) => continue,
                Err(e) => return Err(e).with_context(|| format!("reading {}", d.display())),
            };
            match e.file_type() {
                Ok(t) if t.is_dir() => dirs.push(e.path()),
                Ok(_) => {}
                Err(err) if gone(&err) => {}
                Err(err) => return Err(err).with_context(|| format!("reading {}", e.path().display())),
            }
        }
    }
    Ok((h.finish(), newest))
}

/// A repo's name under mf's data root, for its change generation.
fn repo_name(repo: &Path) -> String {
    repo.file_name().and_then(|n| n.to_str()).map(|n| n.strip_suffix(".git").unwrap_or(n).to_string()).unwrap_or_default()
}

/// `git for-each-ref <args>`'s output for `repo` (mf-mobl): worked out again only when its refs
/// changed (their stamp), so a status, a review or the queue page lists refs with no git process
/// while nothing moves.
///
/// A change mf made bumps the repo's change generation too (mf-i3lj), which wakes its waiters. A
/// listing that changed while the generation didn't, and still hasn't MARK_WITHIN later, is a
/// write that skipped the mark: the serving leader logs it, since such waiters miss it.
pub fn for_each_ref(repo: &Path, args: &[&str]) -> Result<Arc<String>> {
    let key = (repo.to_path_buf(), args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
    let name = repo_name(repo);
    let (stamp, newest) = refs_stamp(repo)?;
    let settled = newest.elapsed().is_ok_and(|e| e >= STAMP_SETTLED);
    {
        let mut all = LISTINGS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(l) = all.get_or_insert_with(HashMap::new).get_mut(&key) {
            if let Some((g, at)) = l.suspect.clone()
                && at.elapsed() >= MARK_WITHIN
            {
                l.suspect = None;
                if crate::serve_lock::is_leader() && crate::changes::generation(&name) == g {
                    eprintln!("mf: {name}'s refs changed {}s ago with no change mark: a write that doesn't call mark_queue_dirty, so its waiters missed it (mf-mobl)", at.elapsed().as_secs());
                }
            }
            // Trusted only if its stamp had settled before git listed (mf-mobl review): a write in
            // the same time tick as one just before the listing leaves the stamp as it was, and a
            // listing made then would be kept, wrong, for good. Once settled, any later write sets
            // a time past it, so the stamp moves.
            if l.stamp == stamp && l.settled {
                return Ok(l.out.clone());
            }
        }
    }
    let generation = crate::changes::generation(&name);
    let out = std::process::Command::new("git").arg("--git-dir").arg(repo).arg("for-each-ref").args(args).stderr(Stdio::piped()).output().context("listing refs")?;
    if !out.status.success() {
        bail!("git for-each-ref {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    let out = Arc::new(String::from_utf8_lossy(&out.stdout).into_owned());
    let mut all = LISTINGS.lock().unwrap_or_else(PoisonError::into_inner);
    let all = all.get_or_insert_with(HashMap::new);
    let suspect = match all.get(&key) {
        Some(old) if old.out != out && old.generation == generation => old.suspect.clone().or(Some((generation.clone(), Instant::now()))),
        Some(old) if old.out == out => old.suspect.clone(),
        _ => None,
    };
    // A key may name a commit (`--no-merged=<main>`), so keys come and go: kept bounded.
    if all.len() >= MAX_LISTINGS && !all.contains_key(&key) {
        all.clear();
    }
    all.insert(key, Listing { stamp, settled, out: out.clone(), generation, suspect });
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        static FAKE: RefCell<HashMap<PathBuf, String>> = RefCell::new(HashMap::new());
    }

    /// A test's repo may run another program as its reader.
    pub(crate) fn program_for(repo: &Path) -> String {
        FAKE.with(|f| f.borrow().get(repo).cloned()).unwrap_or_else(|| "git".into())
    }

    /// While it lives, `repo`'s readers answer `info` asks through git but are killed (`kill -9`)
    /// on any `contents` ask, as mf-my3c's out-of-memory loop killed git processes on 21 Dec: a
    /// ref still resolves, its file or note can't be read (mf-zyms). On this thread only.
    pub(crate) struct KilledOnContents {
        repo: PathBuf,
        _dir: tempfile::TempDir,
    }

    pub(crate) fn kill_readers_on_contents(repo: &Path) -> KilledOnContents {
        kill_readers_on_contents_of(repo, "")
    }

    /// As [`kill_readers_on_contents`], for `contents` asks whose name contains `part` only.
    pub(crate) fn kill_readers_on_contents_of(repo: &Path, part: &str) -> KilledOnContents {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let prog = dir.path().join("git");
        // Called as `prog --git-dir <repo> cat-file --batch-command`.
        // Others are answered as git's own reader would: `contents` as --batch, `info` as
        // --batch-check.
        let script = format!(
            "#!/bin/sh\nwhile read cmd name; do\n  case \"$cmd $name\" in \"contents \"*'{part}'*) kill -9 $$;; esac\n  if [ \"$cmd\" = contents ]; then echo \"$name\" | git --git-dir \"$2\" cat-file --batch; else echo \"$name\" | git --git-dir \"$2\" cat-file --batch-check; fi\ndone\n"
        );
        std::fs::write(&prog, script).unwrap();
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();
        FAKE.with(|f| f.borrow_mut().insert(repo.to_path_buf(), prog.display().to_string()));
        forget(repo);
        KilledOnContents { repo: repo.to_path_buf(), _dir: dir }
    }

    impl Drop for KilledOnContents {
        fn drop(&mut self) {
            FAKE.with(|f| f.borrow_mut().remove(&self.repo));
            forget(&self.repo);
        }
    }

    /// As [`kill_readers_on_contents_of`], but blocks contents asks whose name contains `part`
    /// until `release` exists, touching `entered` first. On this thread only.
    pub(crate) struct StalledOnContents {
        repo: PathBuf,
        _dir: tempfile::TempDir,
    }

    pub(crate) fn stall_readers_on_contents_of(repo: &Path, part: &str, entered: &Path, release: &Path) -> StalledOnContents {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let prog = dir.path().join("git");
        // Called as `prog --git-dir <repo> cat-file --batch-command`.
        let script = format!(
            "#!/bin/sh\nwhile read cmd name; do\n  case \"$cmd $name\" in \"contents \"*'{part}'*)\n    : > '{entered}'\n    while [ ! -e '{release}' ]; do sleep 0.01; done;;\n  esac\n  if [ \"$cmd\" = contents ]; then echo \"$name\" | git --git-dir \"$2\" cat-file --batch; else echo \"$name\" | git --git-dir \"$2\" cat-file --batch-check; fi\ndone\n",
            part = part,
            entered = entered.display(),
            release = release.display()
        );
        std::fs::write(&prog, script).unwrap();
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();
        FAKE.with(|f| f.borrow_mut().insert(repo.to_path_buf(), prog.display().to_string()));
        forget(repo);
        StalledOnContents { repo: repo.to_path_buf(), _dir: dir }
    }

    impl Drop for StalledOnContents {
        fn drop(&mut self) {
            FAKE.with(|f| f.borrow_mut().remove(&self.repo));
            forget(&self.repo);
        }
    }

    #[test]
    fn a_tests_git_is_not_answered_by_a_reader_another_thread_pooled() {
        // mf-6mqm: the ci-evidence thread read a test's repo after the stall was set up, and left
        // a reader running plain git in the pool; the test's own thread took it and never stalled.
        let (_d, repo, head) = repo();
        let _k = kill_readers_on_contents(&repo);
        let spec = format!("{head}:f");
        std::thread::scope(|s| {
            s.spawn(|| assert!(blob(&repo, &spec).unwrap().is_some(), "another thread reads through git"));
        });
        assert!(blob(&repo, &spec).is_err(), "this thread's read runs this thread's git");
    }

    #[test]
    fn a_read_whose_git_is_killed_is_an_error_never_missing() {
        // mf-zyms: read_blob and note_show answered None for any unsuccessful git, a kill too.
        let (_d, repo, head) = repo();
        {
            let _k = kill_readers_on_contents(&repo);
            assert_eq!(crate::git::resolve(&repo, "refs/heads/main").unwrap().as_deref(), Some(head.as_str()), "info still answers");
            let e = crate::git::read_blob(&repo, "refs/heads/main:f").unwrap_err();
            assert!(format!("{e:#}").contains("ended"), "{e:#}");
            assert!(crate::git::read_blob(&repo, "refs/heads/main:nope").is_err(), "a killed read is never \"not there\"");
            assert!(crate::git::note_show(&repo, "refs/notes/ci", &head).is_err());
            assert!(crate::git::note_show(&repo, "refs/notes/none", &head).is_err());
        }
        // With git alive again: what is there, and what isn't.
        assert_eq!(crate::git::read_blob(&repo, "refs/heads/main:f").unwrap().as_deref(), Some("one\n"));
        assert_eq!(crate::git::read_blob(&repo, "refs/heads/main:nope").unwrap(), None);
        assert!(crate::git::note_show(&repo, "refs/notes/ci", &head).unwrap().is_some());
        assert_eq!(crate::git::note_show(&repo, "refs/notes/none", &head).unwrap(), None);
    }

    fn sh(dir: &Path, args: &[&str]) -> String {
        let o = Command::new("git").current_dir(dir).args(args).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// A work tree with a commit on main and a CI note on it; its .git as the repo.
    fn repo() -> (tempfile::TempDir, PathBuf, String) {
        let d = tempfile::tempdir().unwrap();
        sh(d.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(d.path().join("f"), "one\n").unwrap();
        sh(d.path(), &["add", "f"]);
        sh(d.path(), &["commit", "-q", "-m", "first\n\nits body"]);
        let head = sh(d.path(), &["rev-parse", "HEAD"]);
        sh(d.path(), &["notes", "--ref", "refs/notes/ci", "add", "-m", "{\"status\":\"pass\"}", &head]);
        let git = d.path().join(".git");
        (d, git, head)
    }

    fn readers_of(repo: &Path) -> Vec<u32> {
        IDLE.lock().unwrap().as_ref().and_then(|m| m.get(repo)).map(|v| v.iter().map(|r| r.child.id()).collect()).unwrap_or_default()
    }

    #[test]
    fn reads_go_through_open_readers_and_say_missing_only_when_git_does() {
        let (d, repo, head) = repo();
        assert_eq!(commit(&repo, "refs/heads/main").unwrap().as_deref(), Some(head.as_str()));
        assert_eq!(commit(&repo, "refs/heads/nope").unwrap(), None);
        assert_eq!(blob(&repo, "refs/heads/main:f").unwrap().as_deref(), Some("one\n"));
        assert_eq!(blob(&repo, "refs/heads/main:nope").unwrap(), None);
        assert_eq!(note(&repo, "refs/notes/ci", &head).unwrap().as_deref(), Some("{\"status\":\"pass\"}"));
        assert_eq!(note(&repo, "refs/notes/none", &head).unwrap(), None);
        assert_eq!(message(&repo, &head).unwrap(), "first\n\nits body");
        // One reader served them all.
        let pids = readers_of(&repo);
        assert_eq!(pids.len(), 1, "{pids:?}");
        // What is written after it started is seen at once: a new branch, a new commit, a note.
        sh(d.path(), &["commit", "-q", "--allow-empty", "-m", "second"]);
        let second = sh(d.path(), &["rev-parse", "HEAD"]);
        sh(d.path(), &["branch", "pushed"]);
        sh(d.path(), &["notes", "--ref", "refs/notes/ci", "add", "-m", "two", &second]);
        assert_eq!(commit(&repo, "refs/heads/pushed").unwrap().as_deref(), Some(second.as_str()));
        assert_eq!(note(&repo, "refs/notes/ci", &second).unwrap().as_deref(), Some("two"));
        assert_eq!(readers_of(&repo), pids, "the same reader all along");
        // And after a gc that packs and prunes everything: by a new reader, on the new packs.
        sh(d.path(), &["gc", "-q", "--prune=now"]);
        assert_eq!(blob(&repo, "refs/heads/main:f").unwrap().as_deref(), Some("one\n"));
        assert_ne!(readers_of(&repo), pids, "reopened after the gc");
        forget(&repo);
        assert!(readers_of(&repo).is_empty());
    }

    #[test]
    fn a_notes_fanout_is_read_too() {
        let (d, repo, _) = repo();
        // Enough notes that git fans them out (ab/cdef...): 300 blobs, a note on each.
        for i in 0..300 {
            std::fs::write(d.path().join(format!("b{i}")), format!("blob {i}\n")).unwrap();
        }
        let names: Vec<String> = (0..300).map(|i| format!("b{i}")).collect();
        let mut args = vec!["hash-object", "-w"];
        args.extend(names.iter().map(String::as_str));
        let blobs = sh(d.path(), &args);
        let script = "while read b; do git notes --ref refs/notes/many add -m \"n$b\" \"$b\" || exit 1; done";
        let mut c = Command::new("sh").current_dir(d.path()).args(["-c", script]).stdin(Stdio::piped()).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").spawn().unwrap();
        c.stdin.take().unwrap().write_all(format!("{blobs}\n").as_bytes()).unwrap();
        assert!(c.wait().unwrap().success());
        let last = blobs.lines().last().unwrap().to_string();
        let tree = sh(d.path(), &["ls-tree", "--name-only", "refs/notes/many"]);
        assert!(tree.lines().all(|l| l.len() == 2), "fanned out: {}", &tree[..40.min(tree.len())]);
        assert_eq!(note(&repo, "refs/notes/many", &last).unwrap(), Some(format!("n{last}")));
    }

    #[test]
    fn a_reader_killed_while_idle_is_replaced_and_a_late_or_dying_one_is_an_error() {
        let (_d, repo, head) = repo();
        assert!(commit(&repo, "refs/heads/main").unwrap().is_some());
        let pid = readers_of(&repo)[0];
        Command::new("kill").arg("-9").arg(pid.to_string()).status().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(commit(&repo, "refs/heads/main").unwrap().as_deref(), Some(head.as_str()), "a new reader answered");
        assert_ne!(readers_of(&repo), vec![pid]);

        // A reader that stalls: the ask fails at the deadline, not "missing", and it is closed.
        let slow = tempfile::tempdir().unwrap();
        let stall = slow.path().join("git");
        std::fs::write(&stall, "#!/bin/sh\nread x\nsleep 30\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stall, std::fs::Permissions::from_mode(0o755)).unwrap();
        FAKE.with(|f| f.borrow_mut().insert(repo.clone(), stall.display().to_string()));
        forget(&repo);
        // The one test with a short deadline (mf-f8wm): this thread's asks only.
        let short = Duration::from_secs(2);
        STALL_DEADLINE.with(|d| d.set(Some(short)));
        let t = Instant::now();
        let e = commit(&repo, "refs/heads/main").unwrap_err();
        STALL_DEADLINE.with(|d| d.set(None));
        assert!(format!("{e:#}").contains("didn't answer within"), "{e:#}");
        assert!(t.elapsed() >= short && t.elapsed() < short + Duration::from_secs(2), "{:?}", t.elapsed());
        assert!(readers_of(&repo).is_empty(), "the late reader was closed");

        // One that dies mid-answer (says a size, sends less): an error.
        std::fs::write(&stall, "#!/bin/sh\nread x\necho 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa blob 100'\necho short\n").unwrap();
        let e = blob(&repo, "x:f").unwrap_err();
        assert!(format!("{e:#}").contains("ended"), "{e:#}");
        // And one that answers nonsense.
        std::fs::write(&stall, "#!/bin/sh\nread x\necho 'what is this'\nsleep 5\n").unwrap();
        let e = commit(&repo, "refs/heads/main").unwrap_err();
        assert!(format!("{e:#}").contains("answered"), "{e:#}");
        FAKE.with(|f| f.borrow_mut().remove(&repo));
        forget(&repo);
    }

    #[test]
    fn a_ref_directory_removed_while_the_refs_are_stamped_is_no_error() {
        // CI run 8614: git removed refs/notes/mf-tmp while a listing stamped the refs, and the
        // read failed ("reading .../refs/notes/mf-tmp: No such file or directory").
        let (_d, repo, _head) = repo();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let churn = {
            let (repo, stop) = (repo.clone(), stop.clone());
            std::thread::spawn(move || {
                let dir = repo.join("refs/notes/mf-tmp/a/b");
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = std::fs::remove_dir_all(repo.join("refs/notes/mf-tmp"));
                }
            })
        };
        for _ in 0..3000 {
            refs_stamp(&repo).unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        churn.join().unwrap();
    }

    #[test]
    fn a_listing_made_before_its_stamp_settled_is_not_kept() {
        // mf-mobl review: a write in the same time tick as one just before a listing leaves the
        // refs' stamp as it was; a listing made then was kept, wrong, once the stamp settled.
        let (d, repo, head) = repo();
        let tree = sh(d.path(), &["rev-parse", "HEAD^{tree}"]);
        let next = sh(d.path(), &["commit-tree", &tree, "-p", &head, "-m", "next"]);
        let heads = repo.join("refs/heads");
        sh(d.path(), &["branch", "b1"]);
        let tick = std::fs::metadata(&heads).unwrap().modified().unwrap();
        let args = ["--format=%(refname) %(objectname)", "refs/heads/b1"];
        assert_eq!(for_each_ref(&repo, &args).unwrap().trim(), format!("refs/heads/b1 {head}"), "listed straight after a write");
        // b1 moves in the same tick: refs/heads's time put back to what it was.
        sh(d.path(), &["update-ref", "refs/heads/b1", &next]);
        std::fs::File::open(&heads).unwrap().set_modified(tick).unwrap();
        std::thread::sleep(STAMP_SETTLED);
        assert_eq!(for_each_ref(&repo, &args).unwrap().trim(), format!("refs/heads/b1 {next}"), "the move is listed");
    }

    #[test]
    fn readers_opened_before_a_repack_are_closed_so_its_deleted_packs_are_freed() {
        // mf-mobl review: a reader keeps the packs it mapped, so after a gc or repack (by git
        // itself, not only mf's maintenance pass) the deleted packs' disk wasn't freed until mf
        // restarted. A repo's readers are reopened once its packs change.
        let (d, repo, head) = repo();
        sh(d.path(), &["gc", "-q"]);
        assert_eq!(commit(&repo, "refs/heads/main").unwrap().as_deref(), Some(head.as_str()));
        let before = readers_of(&repo);
        assert_eq!(before.len(), 1, "{before:?}");
        std::fs::write(d.path().join("g"), "two\n").unwrap();
        sh(d.path(), &["add", "g"]);
        sh(d.path(), &["commit", "-q", "-m", "second"]);
        sh(d.path(), &["repack", "-a", "-d", "-q"]);
        let now = sh(d.path(), &["rev-parse", "HEAD"]);
        assert_eq!(commit(&repo, "refs/heads/main").unwrap().as_deref(), Some(now.as_str()));
        let after = readers_of(&repo);
        assert_eq!(after.len(), 1, "{after:?}");
        assert_ne!(after, before, "a new reader, opened on the new packs");
        // The old one is gone, not just out of the pool.
        assert!(!Path::new(&format!("/proc/{}", before[0])).exists(), "the old reader {} still runs", before[0]);
        // Asked again with nothing changed: the same reader.
        commit(&repo, "refs/heads/main").unwrap();
        assert_eq!(readers_of(&repo), after);
    }

    fn listing_of(repo: &Path, args: &[&str]) -> Option<(Arc<String>, bool)> {
        let key = (repo.to_path_buf(), args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        LISTINGS.lock().unwrap().as_ref()?.get(&key).map(|l| (l.out.clone(), l.suspect.is_some()))
    }

    #[test]
    fn a_ref_listing_is_kept_while_no_ref_moves_and_redone_when_one_does() {
        let (d, repo, head) = repo();
        let args = ["--format=%(refname) %(objectname)", "refs/heads/"];
        std::thread::sleep(STAMP_SETTLED);
        let first = for_each_ref(&repo, &args).unwrap();
        assert_eq!(first.trim(), format!("refs/heads/main {head}"));
        let again = for_each_ref(&repo, &args).unwrap();
        assert!(Arc::ptr_eq(&first, &again), "the same listing, no git");
        // A ref written by any git (a push's, a test's) is seen at once: its directory's stamp moved.
        sh(d.path(), &["branch", "b2"]);
        let moved = for_each_ref(&repo, &args).unwrap();
        assert!(moved.contains("refs/heads/b2"), "{moved}");
        // So is one only in packed-refs, after pack-refs moved them all there, and a deletion.
        std::thread::sleep(STAMP_SETTLED);
        sh(d.path(), &["pack-refs", "--all"]);
        sh(d.path(), &["update-ref", "-d", "refs/heads/b2"]);
        let gone = for_each_ref(&repo, &args).unwrap();
        assert!(!gone.contains("refs/heads/b2"), "{gone}");
        // It changed with no change mark (this repo's writes are a test's, not mf's): suspect, which
        // the serving leader would report after MARK_WITHIN. One mf marks is not.
        assert_eq!(listing_of(&repo, &args).map(|(_, s)| s), Some(true));
        let name = repo_name(&repo);
        std::thread::sleep(STAMP_SETTLED);
        let tags = ["--format=%(refname)", "refs/tags/"];
        for_each_ref(&repo, &tags).unwrap();
        sh(d.path(), &["tag", "t1"]);
        crate::changes::bump(&name);
        assert!(for_each_ref(&repo, &tags).unwrap().contains("refs/tags/t1"));
        assert_eq!(listing_of(&repo, &tags).map(|(_, s)| s), Some(false), "marked: not suspect");
    }
}
