//! Thin wrappers over the `git` binary. All state lives in refs, so this is
//! the whole storage layer.

use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

pub const ZERO: &str = "0000000000000000000000000000000000000000";

/// Git's null object id in either object format (40 zeros for SHA-1, 64 for SHA-256): what a
/// hook is given for a ref that is being created or deleted.
pub fn is_null(oid: &str) -> bool {
    !oid.is_empty() && oid.bytes().all(|b| b == b'0')
}
/// The empty tree, to diff a first commit against.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

fn git(repo: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("--git-dir").arg(repo);
    // What is read, shown and signed is the object named, never one a replace ref stands in for it.
    c.env("GIT_NO_REPLACE_OBJECTS", "1");
    // The server writes notes and refs as itself, not as any user.
    c.env("GIT_AUTHOR_NAME", "microforge")
        .env("GIT_AUTHOR_EMAIL", "mf@localhost")
        .env("GIT_COMMITTER_NAME", "microforge")
        .env("GIT_COMMITTER_EMAIL", "mf@localhost");
    c
}

fn run(mut c: Command) -> Result<String> {
    let out = c.stderr(Stdio::piped()).output().context("running git")?;
    if !out.status.success() {
        bail!("git failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Run `cmd` with `input` on its stdin, feeding it from another thread while waiting reads its
/// stdout and stderr. Writing all of a large input before reading the answer deadlocks once both
/// pipes fill (git-gdo4), so callers whose input can grow with the answer use this instead.
///
/// A git that ends early with an error is the answer: its status is returned (with its stderr),
/// and the writer's broken pipe is ignored. If git succeeded but the write failed, that is an
/// error, not a short answer taken as whole.
pub(crate) fn output_with_input(mut cmd: Command, input: &[u8]) -> Result<std::process::Output> {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("running git")?;
    let mut stdin = child.stdin.take().expect("the child's stdin is piped");
    let (out, wrote) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        let out = child.wait_with_output();
        let wrote = writer.join();
        (out, wrote)
    });
    let out = out.context("reading git's output")?;
    if !out.status.success() {
        // Git's own error wins over the broken pipe its early end gave the writer.
        return Ok(out);
    }
    let wrote = wrote.map_err(|_| anyhow::anyhow!("the thread writing git's stdin panicked"))?;
    wrote.context("writing git's stdin")?;
    Ok(out)
}

pub fn init_bare(repo: &Path) -> Result<()> {
    let out = Command::new("git")
        .args(["init", "--bare", "--quiet", "-b", "main"])
        .arg(repo)
        .output()?;
    if !out.status.success() {
        bail!("git init failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Turn a branch name (`agent/x` or `refs/heads/agent/x`) into a full ref,
/// refusing anything git would not accept as a branch.
pub fn branch_ref(name: &str) -> Result<String> {
    let short = name.strip_prefix("refs/heads/").unwrap_or(name);
    if short.is_empty() || short.starts_with('-') {
        bail!("invalid branch name {name:?}");
    }
    let full = format!("refs/heads/{short}");
    if !ref_format_ok(&full) {
        bail!("invalid branch name {name:?}");
    }
    Ok(full)
}

/// Turn a tag name into `refs/tags/<name>`, refusing anything git would not
/// accept as a tag, or that could read as an option.
pub fn tag_ref(name: &str) -> Result<String> {
    if name.is_empty() || name.starts_with('-') || name.starts_with("refs/") {
        bail!("invalid tag name {name:?}");
    }
    let full = format!("refs/tags/{name}");
    if !ref_format_ok(&full) {
        bail!("invalid tag name {name:?}");
    }
    Ok(full)
}

/// Make an annotated tag `name` on `sha`, its tagger microforge. Fails if
/// the tag exists: tags never move.
pub fn tag_create(repo: &Path, name: &str, sha: &str, message: &str) -> Result<()> {
    crate::archived_repo::refuse_write_at(repo)?;
    let mut child = git(repo)
        .args(["tag", "-a", "-F", "-", "--", name, sha])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(message.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("git tag failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Every tag: (name, the commit it names, its message's first line; empty
/// for a lightweight tag), in version order.
pub fn tags(repo: &Path) -> Result<Vec<(String, String, String)>> {
    let out = crate::git_reads::for_each_ref(repo, &["--sort=version:refname", "--format=%(refname:strip=2)%09%(objectname)%09%(*objectname)%09%(contents:subject)", "refs/tags/"])?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.splitn(4, '\t').collect();
            let commit = if f.get(2).is_some_and(|s| !s.is_empty()) { f[2] } else { f.get(1)? };
            Some((f[0].to_string(), commit.to_string(), f.get(3).unwrap_or(&"").to_string()))
        })
        .collect())
}

/// The commit a full ref points at, or None if the ref does not exist. A git that failed for
/// another reason (a loaded node, an unreadable repo) is an error, not a missing ref: callers
/// must not drop a branch or restart a drop streak because one read came back empty (mf-7y6).
pub fn resolve(repo: &Path, full_ref: &str) -> Result<Option<String>> {
    // Through the repo's open readers (mf-mobl), not a rev-parse each: "missing" only when git
    // says so, and a reader that fails is an error.
    crate::git_reads::commit(repo, full_ref)
}

/// Whether `full_ref` is surely no ref. `resolve` also says None for one whose commit git calls
/// "missing", as a broken object reads: not for ending anything on (mf-elq1).
pub fn ref_absent(repo: &Path, full_ref: &str) -> Result<bool> {
    let st = git(repo).args(["rev-parse", "--verify", "--quiet", full_ref]).stdout(Stdio::null()).stderr(Stdio::null()).status()?;
    match st.code() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => bail!("git rev-parse {full_ref} failed"),
    }
}

/// The branches whose head isn't in `main`'s history, with their heads: one git process for them all.
pub fn branches_not_merged(repo: &Path, main: &str) -> Result<Vec<(String, String)>> {
    // Listed once while no ref moves (mf-mobl).
    let out = crate::git_reads::for_each_ref(repo, &["--format=%(refname) %(objectname)", &format!("--no-merged={main}"), "refs/heads/"])?;
    Ok(out.lines().filter_map(|l| l.split_once(' ').map(|(r, s)| (r.to_string(), s.to_string()))).collect())
}

/// Unmerged branches with their heads and commit dates (author, committer; unix seconds), for the
/// nightly idle-branch report (mf-dlf.6).
pub fn unmerged_branch_activity(repo: &Path, main: &str) -> Result<Vec<(String, String, i64, i64)>> {
    let out = crate::git_reads::for_each_ref(repo, &["--format=%(refname)%09%(objectname)%09%(authordate:unix)%09%(committerdate:unix)", &format!("--no-merged={main}"), "refs/heads/"])?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            if f.len() < 2 || f[0].is_empty() || f[1].is_empty() {
                return None;
            }
            let date = |i: usize| f.get(i).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
            Some((f[0].to_string(), f[1].to_string(), date(2), date(3)))
        })
        .collect())
}

/// Each branch's nearest other branch whose head is in its history, from one `rev-list` of the
/// repo's open branches (mf-nqs): the branch it is stacked on, as full ref -> full ref. Breadth
/// first from each head, so the one with the fewest commits between wins; heads on `main` are not
/// candidates (main's commits are left out of the walk).
pub fn stacked_heads(repo: &Path, main: &str, heads: &[(String, String)]) -> Result<std::collections::HashMap<String, String>> {
    let mut parents: std::collections::HashMap<String, Vec<String>> = Default::default();
    if !heads.is_empty() {
        let mut c = git(repo);
        c.args(["rev-list", "--parents"]).args(heads.iter().map(|(_, s)| s)).arg(format!("^{main}")).arg("--");
        for l in run(c)?.lines() {
            let mut f = l.split(' ');
            if let Some(sha) = f.next() {
                parents.insert(sha.to_string(), f.map(str::to_string).collect());
            }
        }
    }
    let at: std::collections::HashMap<&str, &str> = heads.iter().map(|(r, s)| (s.as_str(), r.as_str())).collect();
    let mut out = std::collections::HashMap::new();
    for (head_ref, head) in heads {
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::from([head.as_str()]);
        let mut q: std::collections::VecDeque<&str> = std::collections::VecDeque::from([head.as_str()]);
        while let Some(n) = q.pop_front() {
            // The first other head met is the nearest: breadth first, and main's side is not walked.
            if n != head.as_str() && at.contains_key(n) {
                out.insert(head_ref.clone(), at[n].to_string());
                break;
            }
            for p in parents.get(n).into_iter().flatten() {
                if seen.insert(p.as_str()) {
                    q.push_back(p.as_str());
                }
            }
        }
    }
    Ok(out)
}

pub fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let st = git(repo)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .status()?;
    match st.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!("git merge-base failed"),
    }
}

/// Move a ref, but only if it still has the value we checked (`ZERO` = must not exist). A null id
/// goes to git as the empty string, which means "must not exist" in a SHA-1 and a SHA-256 repo
/// alike (a SHA-256 repo refuses 40 zeros as an id).
pub fn update_ref(repo: &Path, full_ref: &str, new: &str, old: &str, msg: &str) -> Result<()> {
    crate::archived_repo::refuse_write_at(repo)?;
    let old = if is_null(old) { "" } else { old };
    let attempt = || {
        let mut c = git(repo);
        c.args(["update-ref", "-m", msg, full_ref, new, old]);
        run(c).map(|_| ())
    };
    match attempt() {
        // A lock a killed git left behind is cleared, once, and the update tried again (mf-my3c).
        Err(e) if clear_stale_lock(repo, &format!("{e:#}")).is_some() => attempt(),
        r => r,
    }
}

/// How old a ref's lock file must be before mf takes it for one a killed git process left behind
/// (mf-my3c). git holds a ref lock (`<ref>.lock`, `packed-refs.lock`) only while it writes that one
/// ref, milliseconds; it never removes one its killed process left, so every later update of the ref
/// fails with "File exists".
pub const STALE_LOCK: std::time::Duration = std::time::Duration::from_secs(60);

#[cfg(test)]
thread_local! {
    /// A test's own threshold for this thread (mf-555m): a "fresh" lock must stay fresh however
    /// slow a loaded box makes the test, so such a test raises it instead of racing the real 60 s.
    pub(crate) static STALE_LOCK_FOR_TEST: std::cell::Cell<Option<std::time::Duration>> = const { std::cell::Cell::new(None) };
}

/// The threshold in force: STALE_LOCK, bar a test's own.
fn stale_lock() -> std::time::Duration {
    #[cfg(test)]
    if let Some(d) = STALE_LOCK_FOR_TEST.with(|d| d.get()) {
        return d;
    }
    STALE_LOCK
}

/// When git's error `err` says it couldn't take a lock file in `repo` because one exists, and that
/// file is older than STALE_LOCK, removes it and says so in the log. Returns the file removed.
/// (2026-12-21: an OOM loop killed a git writing wicket's refs/notes/ci; its lock stayed, every CI
/// note write for wicket failed, and every wicket run ended still saying "queued".)
pub fn clear_stale_lock(repo: &Path, err: &str) -> Option<std::path::PathBuf> {
    let path = stale_lock_path(repo, err)?;
    let age = || std::fs::metadata(&path).ok()?.modified().ok()?.elapsed().ok();
    let stale = stale_lock();
    if age()? < stale {
        return None;
    }
    // Once more just before: another caller may have cleared it and a live git taken it since.
    let age = age().filter(|a| *a >= stale)?;
    match std::fs::remove_file(&path) {
        Ok(()) => {
            eprintln!("mf git: removed {} ({}s old): a git process that held it is gone, and while it stayed every update of that ref failed (mf-my3c)", path.display(), age.as_secs());
            Some(path)
        }
        Err(e) => {
            eprintln!("mf git: {} is {}s old and blocks every update of its ref, but can't be removed: {e}", path.display(), age.as_secs());
            None
        }
    }
}

/// At `mf serve`'s start, before anything of this process runs git (mf-my3c): removes every git lock
/// file in the repos under `repos_dir` made before `before` (the moment the data root became this
/// server's): `*.lock` in a repo's own directory (packed-refs.lock, gc.log.lock, HEAD.lock,
/// config.lock) and anywhere under its `refs/` (notes, mf-tmp, mf/base, branches). Only one server
/// holds a data root and git runs as its child, so a lock older than this server is a dead
/// process's. Each removal is logged. Returns the files removed.
pub fn clear_stale_locks(repos_dir: &Path, before: std::time::SystemTime) -> Vec<std::path::PathBuf> {
    fn locks_under(dir: &Path, deep: bool, out: &mut Vec<std::path::PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let (p, ft) = (e.path(), e.file_type());
            if ft.as_ref().is_ok_and(|t| t.is_dir()) {
                if deep {
                    locks_under(&p, true, out);
                }
            } else if p.extension().is_some_and(|x| x == "lock") {
                out.push(p);
            }
        }
    }
    let mut removed = vec![];
    let Ok(rd) = std::fs::read_dir(repos_dir) else { return removed };
    for repo in rd.flatten().map(|e| e.path()).filter(|p| p.is_dir() && p.extension().is_some_and(|x| x == "git")) {
        let mut found = vec![];
        locks_under(&repo, false, &mut found);
        locks_under(&repo.join("refs"), true, &mut found);
        for lock in found {
            let Ok(t) = std::fs::metadata(&lock).and_then(|m| m.modified()) else { continue };
            // Older than the server by STALE_LOCK too: a git outside it (mf archive, a dead
            // server's orphaned child) holds a ref lock for milliseconds, never a minute.
            if t + STALE_LOCK >= before {
                continue;
            }
            // gc holds gc.log.lock while it runs: not while gc.pid names a live process.
            if lock.file_name().is_some_and(|n| n == "gc.log.lock") && gc_running(&repo) {
                continue;
            }
            let when = chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            match std::fs::remove_file(&lock) {
                Ok(()) => {
                    eprintln!("mf serve: removed {} (from {when}, before this server): a git process that held it is gone, and while it stayed every update of what it locks failed (mf-my3c)", lock.display());
                    removed.push(lock);
                }
                Err(e) => eprintln!("mf serve: {} (from {when}) is a dead git's lock, but can't be removed: {e}", lock.display()),
            }
        }
    }
    removed
}

/// Whether `repo`'s gc.pid names a process that is alive on this host.
fn gc_running(repo: &Path) -> bool {
    let Ok(s) = std::fs::read_to_string(repo.join("gc.pid")) else { return false };
    s.split_whitespace().next().and_then(|p| p.parse::<u32>().ok()).is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists())
}

/// The lock file git's error names ("Unable to create '<path>.lock': File exists."), when it is one
/// inside `repo`.
fn stale_lock_path(repo: &Path, err: &str) -> Option<std::path::PathBuf> {
    let rest = &err[err.find("Unable to create '")? + "Unable to create '".len()..];
    let path = std::path::PathBuf::from(&rest[..rest.find("': File exists")?]);
    let inside = |p: &Path| p.canonicalize().ok();
    let (dir, root) = (inside(path.parent()?)?, inside(repo)?);
    (path.extension().is_some_and(|x| x == "lock") && dir.starts_with(&root)).then_some(path)
}

/// Every full ref in `repo` and the object it points at, sorted by refname.
pub fn refs(repo: &Path) -> Result<Vec<(String, String)>> {
    let out = crate::git_reads::for_each_ref(repo, &["--format=%(refname)\t%(objectname)"])?;
    Ok(out
        .lines()
        .filter_map(|l| l.split_once('\t').map(|(r, s)| (r.to_string(), s.to_string())))
        .filter(|(r, _)| !r.starts_with(PRIVATE_NOTES_PREFIX))
        .collect())
}

/// Set a ref without checking its old value (the merge queue's private candidate refs).
pub fn set_ref(repo: &Path, full_ref: &str, new: &str, msg: &str) -> Result<()> {
    crate::archived_repo::refuse_write_at(repo)?;
    let mut c = git(repo);
    c.args(["update-ref", "-m", msg, full_ref, new]);
    run(c).map(|_| ())
}

/// Delete a ref without checking its old value.
pub fn delete_ref(repo: &Path, full_ref: &str, msg: &str) -> Result<()> {
    crate::archived_repo::refuse_write_at(repo)?;
    let mut c = git(repo);
    c.args(["update-ref", "-m", msg, "-d", full_ref]);
    run(c).map(|_| ())
}

/// Delete a ref only if it still has `old`.
pub fn delete_ref_if(repo: &Path, full_ref: &str, old: &str, msg: &str) -> Result<()> {
    crate::archived_repo::refuse_write_at(repo)?;
    let mut c = git(repo);
    c.args(["update-ref", "-m", msg, "-d", full_ref, old]);
    run(c).map(|_| ())
}

/// A commit's full message (subject and body), trimmed, for an automatic review request's notes.
pub fn commit_message(repo: &Path, sha: &str) -> Result<String> {
    crate::git_reads::message(repo, sha)
}

/// The note on `sha`, trimmed, or None: through the repo's open readers (mf-mobl). A failed read
/// is an error, no longer "no note" (mf-zyms).
pub fn note_show(repo: &Path, notes_ref: &str, sha: &str) -> Result<Option<String>> {
    #[cfg(test)]
    NOTE_SHOWS.with(|n| n.set(n.get() + 1));
    crate::git_reads::note(repo, notes_ref, sha)
}

/// Every commit with a note under `notes_ref`.
pub fn note_list(repo: &Path, notes_ref: &str) -> Result<Vec<String>> {
    let out = git(repo).args(["notes", "--ref", notes_ref, "list"]).stderr(Stdio::null()).output()?;
    if !out.status.success() {
        return Ok(vec![]); // no notes yet
    }
    Ok(String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.split_whitespace().nth(1)).map(str::to_string).collect())
}

#[cfg(test)]
thread_local! {
    // How many times this thread has read a repo's notes (a test's, to see a read per repo, not per run).
    // How many single-note reads (`note_show`) this thread has made (mf-tbi2: recovery makes none per run).
    pub static NOTE_SHOWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub static NOTES_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The notes under `notes_ref` of those of `shas` that have one, read in two git processes
/// however many there are (a page of 265 branches read one at a time took seconds).
pub fn notes_for(repo: &Path, notes_ref: &str, shas: &[String]) -> Result<std::collections::HashMap<String, String>> {
    #[cfg(test)]
    NOTES_READS.with(|n| n.set(n.get() + 1));
    use std::io::{BufRead, Read, Write};
    let want: std::collections::HashSet<&str> = shas.iter().map(String::as_str).collect();
    let out = git(repo).args(["notes", "--ref", notes_ref, "list"]).stderr(Stdio::null()).output()?;
    if !out.status.success() {
        return Ok(Default::default()); // no notes yet
    }
    let pairs: Vec<(String, String)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(_, c)| want.contains(c))
        .map(|(b, c)| (b.to_string(), c.to_string()))
        .collect();
    let mut found = std::collections::HashMap::new();
    if pairs.is_empty() {
        return Ok(found);
    }
    let mut child = git(repo).args(["cat-file", "--batch"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut stdin = child.stdin.take().context("cat-file's stdin")?;
    let blobs: String = pairs.iter().map(|(b, _)| format!("{b}\n")).collect();
    let writer = std::thread::spawn(move || stdin.write_all(blobs.as_bytes()));
    let mut r = std::io::BufReader::new(child.stdout.take().context("cat-file's stdout")?);
    for (_, commit) in &pairs {
        let mut head = String::new();
        r.read_line(&mut head)?;
        let size: usize = match head.split_whitespace().collect::<Vec<_>>().as_slice() {
            [_, "blob", n] => n.parse().context("cat-file's size")?,
            _ => continue, // missing: no note after all
        };
        let mut body = vec![0u8; size + 1]; // and its newline
        r.read_exact(&mut body)?;
        body.pop();
        found.insert(commit.clone(), String::from_utf8_lossy(&body).trim().to_string());
    }
    let _ = writer.join();
    child.wait()?;
    Ok(found)
}

/// Set `sha`'s note to `body`, never losing another writer's note (mf-chb.2).
pub fn note_write(repo: &Path, notes_ref: &str, sha: &str, body: &str) -> Result<()> {
    note_update(repo, notes_ref, sha, |_| Some(body.to_string())).map(|_| ())
}

/// How many times a note or audit write is tried when another writer moved its ref first.
pub const CAS_TRIES: usize = 50;

/// After a clash: a short random pause, so racing writers don't retry in step.
pub fn cas_backoff() {
    std::thread::sleep(std::time::Duration::from_millis(5 + u64::from(rand::random::<u8>() % 45)));
}

/// mf's private refs under `refs/notes/mf-tmp/`: one note write's scratch ref (see `note_update`),
/// removed however the write ends. Never a ref anyone wants to see, and gone at any moment, so a
/// walk over all refs must leave it out or it can trip over the ref as it disappears (mf-8ggc).
pub const PRIVATE_NOTES_PREFIX: &str = "refs/notes/mf-tmp/";
pub const PRIVATE_NOTES_GLOB: &str = "refs/notes/mf-tmp/*";

/// Read-modify-write `sha`'s note by compare-and-swap (mf-chb.2): `f` gets the note as it is
/// at the notes ref's tip and returns the new body (None: leave it). The change is made on a
/// private ref pointing at that tip (git notes handles the fan-out), then the notes ref moves
/// only if it is still at that tip; otherwise `f` runs again on the newer note. Returns the
/// body written, or None if `f` left it.
pub fn note_update(repo: &Path, notes_ref: &str, sha: &str, mut f: impl FnMut(Option<String>) -> Option<String>) -> Result<Option<String>> {
    crate::archived_repo::refuse_write_at(repo)?;
    // A private ref for this write, removed on every way out, including a panic in `f` (a
    // ref must never outlive its write: 2026-12-11, a stray refs/notes/mf-tmp ref under load).
    let tmp = TempRef::new(repo, format!("refs/notes/mf-tmp/{}-{}", std::process::id(), hex::encode(rand::random::<[u8; 6]>())));
    let mut last = None;
    for _ in 0..CAS_TRIES {
        let old = resolve(repo, notes_ref)?;
        match &old {
            Some(o) => {
                run({
                    let mut c = git(repo);
                    c.args(["update-ref", &tmp.name, o]);
                    c
                })?;
            }
            None => {
                let _ = run({
                    let mut c = git(repo);
                    c.args(["update-ref", "-d", &tmp.name]);
                    c
                });
            }
        }
        let Some(body) = f(note_show(repo, &tmp.name, sha)?) else { return Ok(None) };
        note_add_on(repo, &tmp.name, sha, &body)?;
        let new = resolve(repo, &tmp.name)?.context("the notes commit just made")?;
        match update_ref(repo, notes_ref, &new, old.as_deref().unwrap_or(ZERO), "mf notes") {
            Ok(()) => return Ok(Some(body)),
            Err(e) => last = Some(e),
        }
        cas_backoff();
    }
    // What git said the last time: a lock no one releases reads as itself, not as a busy writer
    // (mf-my3c: "another writer kept moving it" hid a stale lock for hours).
    let last = last.map(|e| format!("{e:#}")).unwrap_or_default();
    bail!("{notes_ref}: not written after {CAS_TRIES} tries; the last: {last}")
}

/// A guarded note update either writes the note, leaves it unchanged, or notices that one of the
/// caller's snapshots changed. Only the notes ref is modified; the other refs are verified.
#[allow(dead_code)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GuardedNote { Written, Unchanged, GuardChanged }

/// Like `note_update`, but verify branch, CI and review snapshots in the same Git ref transaction
/// as the single notes-ref update. `f` must be repeatable and recognize an already recorded event;
/// persist the exact event before calling, so a crash before or after the update can be replayed.
#[allow(dead_code)] // The automatic-review application path is not enabled yet.
pub(crate) fn note_update_guarded(
    repo: &Path, notes_ref: &str, sha: &str, guards: &[(&str, Option<&str>)],
    mut f: impl FnMut(Option<String>) -> Option<String>,
) -> Result<GuardedNote> {
    crate::archived_repo::refuse_write_at(repo)?;
    note_guard_validate(notes_ref, sha, guards)?;
    let zero = "0".repeat(sha.len());
    let tmp = TempRef::new(repo, format!("refs/notes/mf-tmp/{}-{}", std::process::id(), hex::encode(rand::random::<[u8; 6]>())));
    for _ in 0..CAS_TRIES {
        if !note_guards_match(repo, guards)? { return Ok(GuardedNote::GuardChanged); }
        let old = resolve(repo, notes_ref)?;
        if let Some(old) = &old {
            run({ let mut c = git(repo); c.args(["update-ref", &tmp.name, old]); c })?;
        } else {
            run({ let mut c = git(repo); c.args(["update-ref", "-d", &tmp.name]); c })?;
        }
        let Some(body) = f(note_show(repo, &tmp.name, sha)?) else {
            if !note_guards_match(repo, guards)? { return Ok(GuardedNote::GuardChanged); }
            if resolve(repo, notes_ref)? != old { cas_backoff(); continue; }
            return Ok(GuardedNote::Unchanged);
        };
        note_add_on(repo, &tmp.name, sha, &body)?;
        let new = resolve(repo, &tmp.name)?.context("the notes commit just made")?;
        let mut input = format!("start\nupdate {notes_ref} {new} {}\n", old.as_deref().unwrap_or(&zero));
        for (name, expected) in guards { input.push_str(&format!("verify {name} {}\n", expected.unwrap_or(&zero))); }
        input.push_str("prepare\ncommit\n");
        let mut command = git(repo);
        command.args(["update-ref", "--stdin"]);
        let out = output_with_input(command, input.as_bytes())?;
        if out.status.success() { return Ok(GuardedNote::Written); }
        if !note_guards_match(repo, guards)? { return Ok(GuardedNote::GuardChanged); }
        cas_backoff();
    }
    bail!("guarded note update did not commit after {CAS_TRIES} attempts")
}

/// Compare-and-swap one ref while verifying other snapshots in the same Git transaction. A
/// competing ref move returns false; an unrelated Git error is returned to the caller.
#[allow(dead_code)] // Used by the disabled automatic-review publication path.
pub(crate) fn update_ref_guarded(repo: &Path, target: &str, old: &str, new: &str, guards: &[(&str, Option<&str>)]) -> Result<bool> {
    crate::archived_repo::refuse_write_at(repo)?;
    let valid_oid = |oid: &str| oid.len() == old.len() && matches!(oid.len(), 40 | 64)
        && oid.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
    if !target.starts_with("refs/") || !ref_format_ok(target) || !valid_oid(old) || !valid_oid(new) { bail!("invalid guarded ref update"); }
    let mut unique = std::collections::HashSet::new();
    for (name, expected) in guards {
        if !name.starts_with("refs/") || !ref_format_ok(name) || *name == target
            || !unique.insert(*name) || expected.is_some_and(|oid| !valid_oid(oid)) { bail!("invalid guarded ref snapshot"); }
    }
    if resolve(repo, target)?.as_deref() != Some(old) || !note_guards_match(repo, guards)? { return Ok(false); }
    let zero = "0".repeat(old.len());
    let mut input = format!("start\nupdate {target} {new} {old}\n");
    for (name, expected) in guards { input.push_str(&format!("verify {name} {}\n", expected.unwrap_or(&zero))); }
    input.push_str("prepare\ncommit\n");
    let mut command = git(repo);
    command.args(["update-ref", "--stdin"]);
    let out = output_with_input(command, input.as_bytes())?;
    if out.status.success() { return Ok(true); }
    if resolve(repo, target)?.as_deref() != Some(old) || !note_guards_match(repo, guards)? { return Ok(false); }
    bail!("guarded ref update failed")
}

fn note_guard_validate(notes_ref: &str, sha: &str, guards: &[(&str, Option<&str>)]) -> Result<()> {
    let valid_oid = |oid: &str| oid.len() == sha.len() && matches!(oid.len(), 40 | 64)
        && oid.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
    if !valid_oid(sha) || !notes_ref.starts_with("refs/notes/") || !ref_format_ok(notes_ref) { bail!("invalid note ref or object id"); }
    let mut unique = std::collections::HashSet::new();
    for (name, expected) in guards {
        if !name.starts_with("refs/") || !ref_format_ok(name) || *name == notes_ref
            || !unique.insert(*name) || expected.is_some_and(|oid| !valid_oid(oid)) {
            bail!("invalid or duplicate note guard");
        }
    }
    Ok(())
}

fn note_guards_match(repo: &Path, guards: &[(&str, Option<&str>)]) -> Result<bool> {
    for (name, expected) in guards {
        if resolve(repo, name)?.as_deref() != *expected { return Ok(false); }
    }
    Ok(true)
}

/// A notes writer's private ref, deleted however the write ends. A failed delete is retried:
/// `update-ref -d` can lose a lock race with another git process, and ignoring that left a ref
/// behind after a loaded test run (mf-5lm).
struct TempRef<'a> {
    repo: &'a Path,
    name: String,
}

impl<'a> TempRef<'a> {
    fn new(repo: &'a Path, name: String) -> Self {
        Self { repo, name }
    }
}

impl Drop for TempRef<'_> {
    fn drop(&mut self) {
        for attempt in 0..CAS_TRIES {
            let o = git(self.repo).args(["update-ref", "-d", &self.name]).output();
            if o.as_ref().is_ok_and(|o| o.status.success()) {
                return;
            }
            // Another git process holds the ref's lock: wait a moment and try again.
            if attempt + 1 < CAS_TRIES {
                cas_backoff();
            }
        }
        eprintln!("mf: could not remove the private notes ref {}", self.name);
    }
}

fn note_add_on(repo: &Path, notes_ref: &str, sha: &str, body: &str) -> Result<()> {
    let mut child = git(repo)
        .args(["notes", "--ref", notes_ref, "add", "-f", "-F", "-", sha])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(body.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("git notes failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Commits reachable from `head` but not from `exclude`, newest first. Between two commit ids the
/// answer never changes, so it is worked out once per process (mf-mobl: a review read asked it
/// each time).
pub fn rev_list(repo: &Path, head: &str, exclude: Option<&str>, max: usize) -> Result<Vec<String>> {
    type Key = (std::path::PathBuf, String, Option<String>, usize);
    static KNOWN: std::sync::Mutex<Option<std::collections::HashMap<Key, Vec<String>>>> = std::sync::Mutex::new(None);
    let is_id = |s: &str| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let fixed = is_id(head) && exclude.is_none_or(is_id);
    let key: Key = (repo.to_path_buf(), head.to_string(), exclude.map(str::to_string), max);
    if fixed && let Some(v) = KNOWN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().and_then(|m| m.get(&key)) {
        return Ok(v.clone());
    }
    let v = rev_list_now(repo, head, exclude, max)?;
    if fixed {
        let mut m = KNOWN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let m = m.get_or_insert_with(Default::default);
        if m.len() >= 1000 {
            m.clear();
        }
        m.insert(key, v.clone());
    }
    Ok(v)
}

/// Whether git takes `full` as a ref name (`git check-ref-format`): a name's answer never changes,
/// so each name found good is asked once per process (mf-mobl).
fn ref_format_ok(full: &str) -> bool {
    static GOOD: std::sync::Mutex<Option<std::collections::HashSet<String>>> = std::sync::Mutex::new(None);
    if GOOD.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().is_some_and(|s| s.contains(full)) {
        return true;
    }
    let ok = Command::new("git").args(["check-ref-format", full]).status().map(|s| s.success()).unwrap_or(false);
    if ok {
        let mut s = GOOD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let s = s.get_or_insert_with(Default::default);
        if s.len() >= 10_000 {
            s.clear();
        }
        s.insert(full.to_string());
    }
    ok
}

fn rev_list_now(repo: &Path, head: &str, exclude: Option<&str>, max: usize) -> Result<Vec<String>> {
    let mut c = git(repo);
    c.args(["rev-list", &format!("--max-count={max}"), head]);
    if let Some(x) = exclude {
        c.arg(format!("^{x}"));
    }
    c.arg("--");
    Ok(run(c)?.lines().map(str::to_string).collect())
}

/// Every branch with the commit it points at.
/// Every ref and its object id in one line each: what a cached view of a repo's git state was
/// made from, so a ref moving (a branch, main, a note, a review) is detected without reading them.
pub fn ref_fingerprint(repo: &Path) -> Result<String> {
    Ok(crate::git_reads::for_each_ref(repo, &["--format=%(refname) %(objectname)"])?.trim().to_string())
}

pub fn branches(repo: &Path) -> Result<Vec<(String, String)>> {
    let out = crate::git_reads::for_each_ref(repo, &["--format=%(refname) %(objectname)", "refs/heads/"])?;
    Ok(out
        .lines()
        .filter_map(|l| l.split_once(' ').map(|(r, s)| (r.to_string(), s.to_string())))
        .collect())
}

/// Fetch refspecs from `from` into `repo`, with only ordinary transports
/// allowed (never ext::, which runs commands). Runs no hooks.
/// The transport git would use for `from`: https, http, git, ssh (`ssh://` or scp-like
/// `host:path`) or file (a path or `file://`). None for anything else (ext::, fd::, …).
pub fn transport_of(from: &str) -> Option<&'static str> {
    for (prefix, t) in [("https://", "https"), ("http://", "http"), ("git://", "git"), ("ssh://", "ssh"), ("git+ssh://", "ssh"), ("file://", "file")] {
        if from.starts_with(prefix) {
            return Some(t);
        }
    }
    if from.contains("::") {
        return None;
    }
    // scp-like user@host:path (a colon before any slash).
    match (from.find(':'), from.find('/')) {
        (Some(c), s) if s.is_none_or(|s| c < s) => Some("ssh"),
        _ => Some("file"),
    }
}

/// Fetch refspecs from `from` into `repo` over one of `allowed` transports only (never ext::,
/// which runs commands). Runs no hooks.
pub fn fetch_refs(repo: &Path, from: &str, refspecs: &[String], allowed: &[String]) -> Result<()> {
    crate::archived_repo::refuse_write_at(repo)?;
    if from.starts_with('-') {
        bail!("invalid source {from:?}");
    }
    let mut c = git(repo);
    c.args(["-c", "protocol.allow=never"]);
    for p in allowed {
        c.args(["-c", &format!("protocol.{p}.allow=always")]);
    }
    // No auto gc from a fetch: it prunes by age on this machine's clock (clock.rs). A push's
    // and the maintenance pass repack.
    c.args(["fetch", "--quiet", "--no-write-fetch-head", "--no-auto-maintenance", from]).args(refspecs);
    run(c).map(|_| ())
}

/// Whether every commit on `branch` not on `upstream` has an equivalent change
/// there already (`git cherry`): its work landed, as a rebased copy perhaps.
pub fn patches_all_in(repo: &Path, upstream: &str, branch: &str) -> Result<bool> {
    let mut c = git(repo);
    c.args(["cherry", upstream, branch]);
    Ok(run(c)?.lines().all(|l| !l.starts_with('+')))
}

/// A blob's text by `<rev>:<path>`, or None if it isn't there.
/// The blob id of `path` in `commit`, or None when the commit or the path isn't there.
#[cfg(test)]
pub fn blob_id(repo: &Path, commit: &str, path: &str) -> Result<Option<String>> {
    let out = git(repo).args(["rev-parse", "--verify", "--quiet", &format!("{commit}:{path}")]).stderr(Stdio::null()).output()?;
    Ok(out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty()))
}

/// `path`'s tree entry in `commit` as `<mode> <type> <oid>` (so a symlink, an executable bit or a
/// submodule is part of it, not just the blob), or None when `commit` has no such path. A git that
/// fails (a commit that isn't there) is an error, never "no entry" (mf-o17n).
pub fn tree_entry(repo: &Path, commit: &str, path: &str) -> Result<Option<String>> {
    tree_entry_bytes(repo, commit, path.as_bytes())
}

/// Look up a literal Git path by its bytes; only the entry metadata is text.
pub(crate) fn tree_entry_bytes(repo: &Path, commit: &str, path: &[u8]) -> Result<Option<String>> {
    use std::os::unix::ffi::OsStrExt;
    // Literally (mf-o17n review): a name like ":foo" or ":(glob)x" is a pathspec with magic to
    // git, and found nothing or failed.
    let literal = [b":(literal)", path].concat();
    let out = git(repo).args(["ls-tree", "-z", "--full-tree", commit, "--"]).arg(std::ffi::OsStr::from_bytes(&literal)).stderr(Stdio::piped()).output().context("running git ls-tree")?;
    if !out.status.success() {
        bail!("git ls-tree {commit} -- {} failed: {}", path.escape_ascii(), String::from_utf8_lossy(&out.stderr).trim());
    }
    for line in out.stdout.split(|&b| b == 0) {
        if let Some(tab) = line.iter().position(|&b| b == b'\t')
            && &line[tab + 1..] == path
        {
            return Ok(Some(std::str::from_utf8(&line[..tab])?.to_string()));
        }
    }
    Ok(None)
}

/// The best common ancestor of two commits, or None (unrelated, or one isn't there).
pub fn merge_base(repo: &Path, a: &str, b: &str) -> Result<Option<String>> {
    let out = git(repo).args(["merge-base", a, b]).stderr(Stdio::null()).output()?;
    Ok(out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty()))
}

/// Every best common ancestor of two commits (`git merge-base --all`): none for unrelated
/// histories, several for a criss-cross. Unlike `merge_base`, a git that fails (a commit that
/// isn't there, a killed git) is an error, never "no merge base" (mf-o17n).
pub fn merge_bases(repo: &Path, a: &str, b: &str) -> Result<Vec<String>> {
    let out = git(repo).args(["merge-base", "--all", a, b, "--"]).stderr(Stdio::piped()).output().context("running git merge-base")?;
    match out.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&out.stdout).split_whitespace().map(str::to_string).collect()),
        // No common ancestor: git says nothing and exits 1.
        Some(1) if out.stdout.is_empty() && out.stderr.is_empty() => Ok(vec![]),
        _ => bail!("git merge-base --all {a} {b} failed: {}", String::from_utf8_lossy(&out.stderr).trim()),
    }
}

/// The most branch diff bytes patch-id reads: a bigger diff does not carry an approval across a
/// rebase, rather than buffering or hashing an unbounded patch on every queue read (mf-wbi.6
/// review).
const PATCH_ID_MAX_BYTES: u64 = 16 * 1024 * 1024;
const PATCH_ID_CACHE_MAX: usize = 256;
type PatchKey = (std::path::PathBuf, String, String);

#[derive(Debug, PartialEq, Eq)]
enum PatchId {
    Empty,
    Hash(String),
    TooLarge,
}

/// Stream `git diff` into `git patch-id --verbatim`, stopping after `max_bytes` without buffering
/// the whole diff. `--verbatim` keeps whitespace changes distinct (a Makefile/YAML indentation
/// change is a different patch); patch-id still ignores hunk line numbers, and hashes context
/// lines too, so a rebase over a neighbouring change in the same hunk loses the carry (the safe
/// direction).
fn patch_id_outcome(repo: &Path, from: &str, to: &str, max_bytes: u64) -> Result<PatchId> {
    let mut diff = Command::new("git")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .arg("--git-dir")
        .arg(repo)
        .args(["diff", "--binary", "--no-renames", from, to, "--"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running git diff for patch-id")?;
    let mut hasher = Command::new("git")
        .args(["patch-id", "--verbatim"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running git patch-id")?;
    let mut out = diff.stdout.take().context("git diff's stdout")?;
    let mut inp = hasher.stdin.take().context("git patch-id's stdin")?;
    let copied = std::io::copy(&mut (&mut out).take(max_bytes.saturating_add(1)), &mut inp).context("streaming the diff into git patch-id")?;
    drop(inp);
    if copied > max_bytes {
        let _ = diff.kill();
        let _ = hasher.kill();
        let _ = diff.wait();
        let _ = hasher.wait();
        return Ok(PatchId::TooLarge);
    }
    drop(out);
    let diff_out = diff.wait_with_output().context("waiting for git diff")?;
    if !diff_out.status.success() {
        bail!("git diff {from} {to} for patch-id: {}", String::from_utf8_lossy(&diff_out.stderr).trim());
    }
    let out = hasher.wait_with_output().context("waiting for git patch-id")?;
    if !out.status.success() {
        bail!("git patch-id: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(match String::from_utf8_lossy(&out.stdout).split_whitespace().next() {
        Some(h) => PatchId::Hash(h.to_string()),
        None => PatchId::Empty,
    })
}

#[derive(Default)]
struct PatchCache {
    values: std::collections::HashMap<PatchKey, Option<String>>,
    failed: std::collections::HashSet<PatchKey>,
}

fn patch_cache() -> &'static std::sync::Mutex<PatchCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<PatchCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(PatchCache::default()))
}

/// The patch-id of `from..to`: a change's content independent of hunk line numbers but not
/// whitespace or context, so a branch rebased onto a newer main has the same patch-id only when
/// its own diff is byte-identical (mf-wbi.6). Memoised by repo/base/head (a small bounded map)
/// because every queue read, status and status sweep asks about the same branches; an over-cap
/// diff does not carry and is remembered as no patch-id.
pub fn patch_id(repo: &Path, from: &str, to: &str) -> Result<Option<String>> {
    let key = (repo.to_path_buf(), from.to_string(), to.to_string());
    if let Some(hit) = patch_cache().lock().unwrap().values.get(&key) {
        return Ok(hit.clone());
    }
    let out = match patch_id_outcome(repo, from, to, PATCH_ID_MAX_BYTES)? {
        PatchId::Hash(h) => Some(h),
        PatchId::Empty => None,
        PatchId::TooLarge => {
            eprintln!("mf: {from}..{to}: branch diff exceeds {PATCH_ID_MAX_BYTES} bytes; approvals do not carry across it");
            None
        }
    };
    let mut cache = patch_cache().lock().unwrap();
    if cache.values.len() >= PATCH_ID_CACHE_MAX
        && !cache.values.contains_key(&key)
        && let Some(old) = cache.values.keys().next().cloned()
    {
        cache.values.remove(&old);
    }
    cache.values.insert(key, out.clone());
    Ok(out)
}

/// The patch-id of `sha`'s own diff against its merge base with `main` (or the empty tree before
/// main exists). Its own diff stays the same across a rebase over commits that do not change it.
pub fn branch_patch_id(repo: &Path, main: Option<&str>, sha: &str) -> Result<Option<String>> {
    let base = match main {
        Some(m) => merge_base(repo, m, sha)?,
        None => None,
    };
    patch_id(repo, base.as_deref().unwrap_or(EMPTY_TREE), sha)
}

/// `branch_patch_id` for approval carry-over: a git failure (an object gone, diff/patch-id error,
/// or a git without `--verbatim`) means no carry, never an error for the caller. The failure is
/// logged once for that repo and head, and remembered so repeated reads do not retry it.
pub fn carried_patch_id(repo: &Path, main: Option<&str>, sha: &str) -> Option<String> {
    let key = (repo.to_path_buf(), String::new(), sha.to_string());
    if patch_cache().lock().unwrap().failed.contains(&key) {
        return None;
    }
    match branch_patch_id(repo, main, sha) {
        Ok(p) => p,
        Err(e) => {
            let mut cache = patch_cache().lock().unwrap();
            if cache.failed.len() >= PATCH_ID_CACHE_MAX {
                cache.failed.clear();
            }
            if cache.failed.insert(key) {
                eprintln!("mf: patch-id for {sha} against main failed: {e:#}; approvals do not carry across it");
            }
            None
        }
    }
}

pub fn read_blob(repo: &Path, spec: &str) -> Result<Option<String>> {
    crate::git_reads::blob(repo, spec)
}

pub fn write_blob(repo: &Path, data: &[u8]) -> Result<String> {
    let mut child = git(repo)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(data)?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("git hash-object failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A tree holding one file.
pub fn mktree_one(repo: &Path, name: &str, blob: &str) -> Result<String> {
    let mut child = git(repo).arg("mktree").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    child.stdin.take().unwrap().write_all(format!("100644 blob {blob}\t{name}\n").as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("git mktree failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A commit of `tree` on `parent` (none: a root commit), by microforge.
pub fn commit_tree(repo: &Path, tree: &str, parent: Option<&str>, msg: &str) -> Result<String> {
    let mut c = git(repo);
    c.args(["commit-tree", tree, "-m", msg]);
    if let Some(p) = parent {
        c.args(["-p", p]);
    }
    run(c)
}

/// `head` and its first-parent ancestors, oldest first.
pub fn first_parent_chain(repo: &Path, head: &str) -> Result<Vec<String>> {
    let mut c = git(repo);
    c.args(["rev-list", "--first-parent", "--reverse", head, "--"]);
    Ok(run(c)?.lines().map(str::to_string).collect())
}

/// The paths that differ between two commits (renames as a delete and an add, so both sides count).
pub fn changed_paths(repo: &Path, from: &str, to: &str) -> Result<Vec<String>> {
    Ok(changed_path_bytes(repo, from, to)?.iter().map(|p| String::from_utf8_lossy(p).into_owned()).collect())
}

/// `changed_paths` as git wrote them: the exact bytes, not trimmed, not made UTF-8 (mf-o17n
/// review: a name that isn't UTF-8 read as U+FFFD, and a first name's leading spaces were lost).
pub fn changed_path_bytes(repo: &Path, from: &str, to: &str) -> Result<Vec<Vec<u8>>> {
    let out = git(repo).args(["diff", "--name-only", "--no-renames", "--ignore-submodules=none", "-z", from, to, "--"]).stderr(Stdio::piped()).output().context("running git diff")?;
    if !out.status.success() {
        bail!("git failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()).map(<[u8]>::to_vec).collect())
}

pub(crate) struct RegularPathChange {
    pub path: Vec<u8>,
    pub entry: String,
    pub deleted: bool,
}

/// Literal adds/deletes of regular files, with complete modes and object ids. Used to check for
/// exact moves across the protected-path boundary, without inspecting every unprotected blob.
pub(crate) fn regular_path_changes(repo: &Path, from: &str, to: &str) -> Result<Vec<RegularPathChange>> {
    let out = git(repo).args(["diff-tree", "-r", "--no-commit-id", "--raw", "--no-abbrev", "--no-renames", "--ignore-submodules=none", "-z", from, to, "--"]).output().context("running git diff-tree")?;
    if !out.status.success() {
        bail!("git diff-tree failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let mut fields = out.stdout.split(|b| *b == 0).peekable();
    let mut changes = vec![];
    while let Some(header) = fields.next() {
        if header.is_empty() && fields.peek().is_none() {
            break;
        }
        let path = fields.next().filter(|p| !p.is_empty()).context("git diff-tree did not give a path for an entry")?;
        let header = std::str::from_utf8(header)?.strip_prefix(':').context("git diff-tree did not give a raw entry")?;
        let parts: Vec<_> = header.split(' ').collect();
        let [old_mode, new_mode, old_oid, new_oid, status] = parts.as_slice() else { bail!("git diff-tree gave an invalid raw entry") };
        let (mode, oid, deleted) = match *status {
            "D" => (*old_mode, *old_oid, true),
            "A" => (*new_mode, *new_oid, false),
            _ => continue,
        };
        if matches!(mode, "100644" | "100755") {
            changes.push(RegularPathChange { path: path.to_vec(), entry: format!("{mode} blob {oid}"), deleted });
        }
    }
    Ok(changes)
}

#[cfg(test)]
thread_local! {
    static FAIL_DIFF_WITH: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Test hook: make the next `diff_of_paths_bytes` on this thread fail with `msg` (None clears it),
/// returning the previous setting.
#[cfg(test)]
pub(crate) fn fail_diff_with_for_test(msg: Option<&str>) -> Option<String> {
    FAIL_DIFF_WITH.with(|f| f.replace(msg.map(str::to_string)))
}

/// The exact bytes of the diff from `from` to `to` limited to `paths` (taken literally), minus
/// any `summarized` leaf paths. Excluding these explicitly also works when a positive path is
/// their ancestor. `--text --no-textconv` and an empty attributes file keep attributes from
/// hiding or rewriting a protected change; the caller decides whether the bytes are showable.
pub fn diff_of_paths_bytes(repo: &Path, from: &str, to: &str, paths: &[String], summarized: &[&str]) -> Result<Vec<u8>> {
    #[cfg(test)]
    if let Some(why) = FAIL_DIFF_WITH.with(|f| f.borrow_mut().take()) {
        bail!("{why}");
    }
    let mut c = git(repo);
    c.env("GIT_ATTR_NOSYSTEM", "1");
    c.arg("-c").arg("core.attributesFile=/dev/null");
    c.args(["diff", "--no-renames", "--no-color", "--no-ext-diff", "--no-textconv", "--text", "--ignore-submodules=none", from, to, "--"]);
    for p in paths {
        c.arg(format!(":(literal){p}"));
    }
    for p in summarized {
        c.arg(format!(":(exclude,literal){p}"));
    }
    let out = c.stderr(Stdio::piped()).output().context("running git diff")?;
    if !out.status.success() {
        bail!("git failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

/// A commit's subject and author name.
pub fn subject_and_author(repo: &Path, sha: &str) -> Result<(String, String)> {
    let mut c = git(repo);
    c.args(["log", "-1", "--format=%an%n%s", sha]);
    let out = run(c)?;
    let (author, subject) = out.split_once('\n').unwrap_or((&out, ""));
    Ok((subject.to_string(), author.to_string()))
}

/// The names in a commit's top tree.
pub fn tree_entries(repo: &Path, commit: &str) -> Result<Vec<String>> {
    let mut c = git(repo);
    c.args(["ls-tree", "--name-only", commit]);
    Ok(run(c)?.lines().map(str::to_string).collect())
}

pub fn tag_count(repo: &Path) -> Result<usize> {
    Ok(crate::git_reads::for_each_ref(repo, &["--format=x", "refs/tags/"])?.lines().count())
}

/// How `branch` stands against `main`, writing nothing a ref names (mf-grr.2): how many of
/// main's commits it lacks, and the files that conflict were it merged now (`git merge-tree
/// --write-tree`, run against a scratch object directory, so it leaves nothing in the repo).
#[derive(Debug, Clone, PartialEq)]
pub struct MergeState {
    pub behind: u64,
    pub conflicts: Vec<String>,
}

pub fn merge_state(repo: &Path, main: &str, branch: &str) -> Result<MergeState> {
    let behind = count_between(repo, branch, main)?;
    if behind == 0 {
        return Ok(MergeState { behind, conflicts: vec![] });
    }
    // Only the conflicts are wanted, so the ~32 objects a check writes go to a directory of their
    // own, thrown away after, with the repo's objects as alternates: none lands in the repo
    // (mf-hop5; a day of checks left tens of thousands of loose objects).
    let scratch = tempfile::tempdir().context("a scratch object directory for merge-tree")?;
    let mut c = git(repo);
    c.env("GIT_OBJECT_DIRECTORY", scratch.path()).env("GIT_ALTERNATE_OBJECT_DIRECTORIES", repo.join("objects"));
    c.args(["merge-tree", "--write-tree", "--name-only", "--no-messages", main, branch]);
    let out = c.stderr(Stdio::piped()).output().context("running git merge-tree")?;
    // 0: merges cleanly; 1: conflicts, listed after the tree id; anything else: an error.
    match out.status.code() {
        Some(0) => Ok(MergeState { behind, conflicts: vec![] }),
        Some(1) => {
            let s = String::from_utf8_lossy(&out.stdout);
            let mut files: Vec<String> = s.lines().skip(1).filter(|l| !l.is_empty()).map(str::to_string).collect();
            files.dedup();
            Ok(MergeState { behind, conflicts: files })
        }
        _ => bail!("git merge-tree failed: {}", String::from_utf8_lossy(&out.stderr).trim()),
    }
}

/// How many commits `head` has that `base` lacks, and how many of those are merges of `main` (a
/// merge with a parent on main): the rest are the author's own, which a reviewer reads (mf-nqs).
/// Commits main brought in are its history, not the branch's, and aren't counted. None when
/// `base` isn't in `head`'s history (a force-push since), so there is no "since".
pub fn since_split(repo: &Path, main: Option<&str>, base: &str, head: &str) -> Result<Option<(u64, u64)>> {
    if !is_ancestor(repo, base, head)? {
        return Ok(None);
    }
    // One process for the commits and their parents, rather than a count and a walk of merges.
    let mut c = git(repo);
    c.args(["rev-list", "--parents", head, &format!("^{base}")]);
    if let Some(m) = main {
        c.arg(format!("^{m}"));
    }
    c.arg("--");
    let out = run(c)?;
    let (mut commits, mut merges) = (0u64, 0u64);
    for l in out.lines() {
        let mut f = l.split(' ');
        f.next(); // the commit itself
        let parents: Vec<&str> = f.collect();
        commits += 1;
        if parents.len() < 2 {
            continue;
        }
        // A parent on main means the merge brought main in: the reviewer can skip that commit.
        for p in &parents {
            if let Some(m) = main
                && is_ancestor(repo, p, m)? {
                    merges += 1;
                    break;
                }
        }
    }
    Ok(Some((commits, merges)))
}

/// How many commits are reachable from `head` but not from `base`.
pub fn count_between(repo: &Path, base: &str, head: &str) -> Result<u64> {
    let mut c = git(repo);
    c.args(["rev-list", "--count", head, &format!("^{base}"), "--"]);
    run(c)?.parse().context("git rev-list --count")
}

#[cfg(test)]
mod guarded_note_tests {
    use super::*;

    #[test]
    fn a_persisted_event_is_replayed_without_a_second_note_entry() {
        for format in ["sha1", "sha256"] {
            let f = crate::testfx::fx_of(format);
            let head = f.commit("agent/x", Some("main"), "a.txt");
            let guards = [("refs/heads/agent/x", Some(head.as_str())), ("refs/notes/ci", None)];
            let append_once = |current: Option<String>| {
                let current = current.unwrap_or_default();
                (!current.lines().any(|line| line == "saved event")).then(|| format!("{current}\nsaved event"))
            };
            assert_eq!(note_update_guarded(&f.bare, "refs/notes/review", &head, &guards, append_once).unwrap(), GuardedNote::Written);
            note_update(&f.bare, "refs/notes/review", &head, |v| Some(format!("{}\nlater event", v.unwrap()))).unwrap();
            assert_eq!(note_update_guarded(&f.bare, "refs/notes/review", &head, &guards, append_once).unwrap(), GuardedNote::Unchanged);
            let note = note_show(&f.bare, "refs/notes/review", &head).unwrap().unwrap();
            assert_eq!(note.lines().filter(|line| *line == "saved event").count(), 1);
            assert!(note.contains("later event"));
        }
    }

    #[test]
    fn a_head_move_during_note_construction_rejects_the_write() {
        let f = crate::testfx::fx();
        let head = f.commit("agent/x", Some("main"), "a.txt");
        let guards = [("refs/heads/agent/x", Some(head.as_str()))];
        let outcome = note_update_guarded(&f.bare, "refs/notes/review", &head, &guards, |_| {
            f.commit("agent/x", Some("agent/x"), "next.txt");
            Some("saved event".into())
        }).unwrap();
        assert_eq!(outcome, GuardedNote::GuardChanged);
        assert!(note_show(&f.bare, "refs/notes/review", &head).unwrap().is_none());
    }
}

#[cfg(test)]
mod merge_state_tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) -> String {
        let o = Command::new("git").current_dir(dir).args(args)
            .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t")
            .output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    #[test]
    fn ready_behind_and_conflicts() {
        let d = tempfile::tempdir().unwrap();
        let w = d.path();
        sh(w, &["init", "-q", "-b", "main"]);
        let commit = |f: &str, body: &str, msg: &str| {
            std::fs::write(w.join(f), body).unwrap();
            sh(w, &["add", f]);
            sh(w, &["commit", "-q", "-m", msg]);
            sh(w, &["rev-parse", "HEAD"])
        };
        commit("a", "1\n", "base");
        sh(w, &["switch", "-q", "-c", "clean"]);
        let clean = commit("b", "x\n", "clean");
        sh(w, &["switch", "-q", "main"]);
        sh(w, &["switch", "-q", "-c", "clash"]);
        let clash = commit("a", "branch\n", "clash");
        sh(w, &["switch", "-q", "main"]);
        let git_dir = w.join(".git");
        assert_eq!(merge_state(&git_dir, "main", &clean).unwrap(), MergeState { behind: 0, conflicts: vec![] });
        commit("a", "main\n", "main moves");
        assert_eq!(merge_state(&git_dir, "main", &clean).unwrap(), MergeState { behind: 1, conflicts: vec![] });
        assert_eq!(merge_state(&git_dir, "main", &clash).unwrap(), MergeState { behind: 1, conflicts: vec!["a".into()] });
        // mf-hop5: the checks leave no new loose object in the repo (each wrote ~32 before).
        let loose = || {
            let mut n = 0;
            for e in std::fs::read_dir(git_dir.join("objects")).unwrap().flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.len() == 2 {
                    n += std::fs::read_dir(e.path()).unwrap().count();
                }
            }
            n
        };
        let before = loose();
        for _ in 0..3 {
            merge_state(&git_dir, "main", &clean).unwrap();
            merge_state(&git_dir, "main", &clash).unwrap();
        }
        assert_eq!(loose(), before, "a conflict check writes nothing into the repo's objects");
        // The scratch directory is gone with it.
        assert_eq!(merge_state(&git_dir, "main", &clash).unwrap().conflicts, vec!["a".to_string()], "and the answer is the same");
    }
}

#[cfg(test)]
mod transport_tests {
    use super::transport_of;

    #[test]
    fn sources_are_told_by_their_transport() {
        assert_eq!(transport_of("https://github.com/a/b.git"), Some("https"));
        assert_eq!(transport_of("http://x/y"), Some("http"));
        assert_eq!(transport_of("ssh://git@x/y"), Some("ssh"));
        assert_eq!(transport_of("git@github.com:a/b.git"), Some("ssh"));
        assert_eq!(transport_of("/srv/repos/a.git"), Some("file"));
        assert_eq!(transport_of("./a"), Some("file"));
        assert_eq!(transport_of("file:///srv/a"), Some("file"));
        assert_eq!(transport_of("ext::sh -c x"), None);
        assert_eq!(transport_of("fd::3"), None);
    }
}

#[cfg(test)]
mod resolve_tests {
    use super::resolve;
    use std::path::Path;

    #[test]
    fn a_missing_ref_is_none_but_a_git_failure_is_an_error() {
        // mf-7y6: a loaded box's failed git read once looked like a missing ref (or a moved main),
        // dropping a branch as gone and clearing its drop streak. A real missing ref is still None;
        // a repo git cannot read is an error.
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("bare");
        let o = std::process::Command::new("git").args(["init", "-q", "--bare"]).arg(&repo).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(resolve(&repo, "refs/heads/not-there").unwrap(), None, "a missing ref is None");
        let unreadable = d.path().join("not-a-repo");
        let err = resolve(Path::new(&unreadable), "refs/heads/main").expect_err("a repo git cannot read is not a missing ref");
        assert!(format!("{err:#}").contains("reading refs/heads/main^{commit}"), "{err:#}");
    }
}

#[cfg(test)]
mod tree_entry_tests {
    #[test]
    fn file_executable_symlink_submodule_and_directory_are_all_different_entries() {
        // mf-o17n review: the passkey digest hashes tree entries, so each kind of entry with the
        // same object reads differently; a missing path is None, and a git failure an error.
        let f = crate::testfx::fx();
        let first = f.commit_file("main", Some("main"), "same", "x\n");
        let b = super::blob_id(&f.bare, &first, "same").unwrap().unwrap();
        for (mode, path, oid) in [("100755", "exec", b.as_str()), ("120000", "link", b.as_str()), ("160000", "sub", first.as_str()), ("100644", "d/f", b.as_str())] {
            f.commit_entry("main", None, mode, path, oid);
        }
        let head = f.git(&["rev-parse", "main"]);
        let e = |p: &str| super::tree_entry(&f.bare, &head, p).unwrap();
        assert_eq!(e("same").as_deref(), Some(format!("100644 blob {b}").as_str()));
        assert_eq!(e("exec").as_deref(), Some(format!("100755 blob {b}").as_str()));
        assert_eq!(e("link").as_deref(), Some(format!("120000 blob {b}").as_str()));
        assert_eq!(e("sub").as_deref(), Some(format!("160000 commit {first}").as_str()));
        assert!(e("d").unwrap().starts_with("040000 tree "), "{:?}", e("d"));
        assert_eq!(e("d/f").as_deref(), Some(format!("100644 blob {b}").as_str()));
        assert_eq!(e("gone"), None, "a missing path is none");
        assert_eq!(e("d/gone"), None);
        assert!(super::tree_entry(&f.bare, "0123456789abcdef0123456789abcdef01234567", "same").is_err(), "a commit git can't read is an error");
    }
}

#[cfg(test)]
pub(crate) mod literal_path_tests {
    /// Names git reads as pathspec magic or globs, and ones with a backslash, a tab or leading
    /// spaces: each must be looked up as it is (mf-o17n review).
    pub(crate) const NAMES: [&str; 10] = [":foo", ":(literal)x", ":(glob)x", ":!foo", "*", "[", "?", "back\\slash", "tab\there", "  lead"];

    #[test]
    fn a_name_git_could_read_as_a_pathspec_finds_exactly_its_own_entry() {
        let f = crate::testfx::fx();
        let mut want = vec![];
        for (i, n) in NAMES.iter().enumerate() {
            let c = f.commit_file("main", Some("main"), n, &format!("{i}\n"));
            want.push(super::blob_id(&f.bare, &c, n).unwrap().unwrap());
        }
        let head = f.git(&["rev-parse", "main"]);
        for (n, b) in NAMES.iter().zip(&want) {
            assert_eq!(super::tree_entry(&f.bare, &head, n).unwrap(), Some(format!("100644 blob {b}")), "{n:?}");
        }
        assert_eq!(super::tree_entry(&f.bare, &head, "foo").unwrap(), None, "no glob or magic: foo isn't there");
        assert_eq!(super::tree_entry(&f.bare, &head, "x").unwrap(), None);
    }

    #[test]
    fn changed_paths_keep_their_exact_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let f = crate::testfx::fx();
        let base = f.commit_file("main", Some("main"), "README", "x\n");
        let w = f.d.path().join("w");
        std::fs::write(w.join("  lead"), "a\n").unwrap();
        std::fs::write(w.join(std::ffi::OsStr::from_bytes(b"bad\xff")), "b\n").unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "names"]);
        let head = f.publish("main");
        assert_eq!(super::changed_path_bytes(&f.bare, &base, &head).unwrap(), vec![b"  lead".to_vec(), b"bad\xff".to_vec()], "untrimmed, not made UTF-8");
    }
}

#[cfg(test)]
mod patch_id_tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) -> String {
        let o = Command::new("git").current_dir(dir).args(args)
            .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t")
            .output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    #[test]
    fn patch_ids_keep_indentation_changes_and_cap_large_diffs() {
        // mf-wbi.6 review: --stable stripped whitespace, so an indentation-only push kept the old
        // approval; --verbatim keeps it distinct. An over-cap diff is TooLarge, not buffered.
        let d = tempfile::tempdir().unwrap();
        let w = d.path();
        sh(w, &["init", "-q", "-b", "main"]);
        std::fs::write(w.join("x"), "a\nb\n").unwrap();
        sh(w, &["add", "x"]);
        sh(w, &["commit", "-q", "-m", "base"]);
        let base = sh(w, &["rev-parse", "HEAD"]);
        std::fs::write(w.join("x"), "  a\nb\n").unwrap();
        sh(w, &["commit", "-q", "-am", "two spaces"]);
        let two = sh(w, &["rev-parse", "HEAD"]);
        sh(w, &["reset", "-q", "--hard", &base]);
        std::fs::write(w.join("x"), "    a\nb\n").unwrap();
        sh(w, &["commit", "-q", "-am", "four spaces"]);
        let four = sh(w, &["rev-parse", "HEAD"]);
        let repo = w.join(".git");
        let a = patch_id(&repo, &base, &two).unwrap().unwrap();
        let b = patch_id(&repo, &base, &four).unwrap().unwrap();
        assert_ne!(a, b, "an indentation-only change is a different patch");
        assert_eq!(a, patch_id(&repo, &base, &two).unwrap().unwrap(), "same pair is memoised");
        // A 300-byte diff with a 100-byte cap is stopped and reported TooLarge, not read whole.
        sh(w, &["reset", "-q", "--hard", &base]);
        std::fs::write(w.join("x"), format!("{}\n", "z".repeat(300))).unwrap();
        sh(w, &["commit", "-q", "-am", "big"]);
        let big = sh(w, &["rev-parse", "HEAD"]);
        assert_eq!(patch_id_outcome(&repo, &base, &big, 100).unwrap(), PatchId::TooLarge);
        assert_eq!(patch_id_outcome(&repo, &base, &base, 100).unwrap(), PatchId::Empty);
    }
}

#[cfg(test)]
mod cas_tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) -> String {
        let o = Command::new("git").current_dir(dir).args(args)
            .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t")
            .output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// Writers racing on one notes ref, each a separate git process as two servers' would be:
    /// no note is lost, and no line appended to a shared note (mf-chb.2).
    #[test]
    fn racing_note_writers_lose_nothing() {
        let d = tempfile::tempdir().unwrap();
        let w = d.path();
        sh(w, &["init", "-q", "-b", "main"]);
        let mut shas = vec![];
        for i in 0..8 {
            sh(w, &["commit", "-q", "--allow-empty", "-m", &format!("c{i}")]);
            shas.push(sh(w, &["rev-parse", "HEAD"]));
        }
        let repo = w.join(".git");
        let shared = shas[0].clone();
        std::thread::scope(|s| {
            for (i, sha) in shas.iter().enumerate() {
                let (repo, shared) = (&repo, &shared);
                s.spawn(move || {
                    for j in 0..5 {
                        note_write(repo, "refs/notes/t", sha, &format!("own {i}")).unwrap();
                        note_update(repo, "refs/notes/t2", shared, |cur| Some(format!("{}{i}.{j}\n", cur.map(|c| c + "\n").unwrap_or_default()))).unwrap();
                    }
                });
            }
        });
        for (i, sha) in shas.iter().enumerate() {
            assert_eq!(note_show(&repo, "refs/notes/t", sha).unwrap().as_deref(), Some(format!("own {i}").as_str()), "note of commit {i}");
        }
        let all = note_show(&repo, "refs/notes/t2", &shared).unwrap().unwrap();
        assert_eq!(all.lines().filter(|l| !l.is_empty()).count(), 40, "{all}");
        // No private ref is left behind (git notes keeps its refs under refs/notes/).
        assert_eq!(sh(w, &["for-each-ref", "refs/notes/mf-tmp/"]), "");
    }

    #[test]
    fn a_note_update_that_panics_still_removes_its_private_ref() {
        // mf-5lm: the cleanup used to come after the closure, so a panic on the way out left the
        // private ref for good. The guard removes it on every path.
        let d = tempfile::tempdir().unwrap();
        let w = d.path();
        sh(w, &["init", "-q", "-b", "main"]);
        sh(w, &["commit", "-q", "--allow-empty", "-m", "c"]);
        let sha = sh(w, &["rev-parse", "HEAD"]);
        let repo = w.join(".git");
        note_write(&repo, "refs/notes/t", &sha, "base").unwrap();
        let panicked = std::panic::catch_unwind(|| {
            let _ = note_update(&repo, "refs/notes/t", &sha, |_| panic!("as a caller might"));
        });
        assert!(panicked.is_err(), "the closure panicked");
        assert_eq!(sh(w, &["for-each-ref", "refs/notes/mf-tmp/"]), "", "the panic left no private ref");
        assert_eq!(note_show(&repo, "refs/notes/t", &sha).unwrap().as_deref(), Some("base"), "and changed no note");
    }
}

#[cfg(test)]
mod stale_lock_tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) -> String {
        let o = Command::new("git").current_dir(dir).args(args)
            .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t")
            .output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn aged(path: &Path, secs: u64) {
        std::fs::write(path, "").unwrap();
        let t = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        std::fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
    }

    #[test]
    fn a_note_write_clears_a_lock_a_killed_git_left_but_never_a_fresh_one() {
        // mf-my3c (2026-12-21): an OOM loop killed a git writing wicket's refs/notes/ci and left
        // refs/notes/ci.lock. git never removes it, so every CI note write for wicket failed (50
        // tries, "another writer kept moving it") and every wicket run ended still "queued".
        let d = tempfile::tempdir().unwrap();
        let w = d.path();
        sh(w, &["init", "-q", "-b", "main"]);
        sh(w, &["commit", "-q", "--allow-empty", "-m", "c"]);
        let c = sh(w, &["rev-parse", "HEAD"]);
        let repo = w.join(".git");
        note_write(&repo, crate::base::CI_NOTES, &c, "first").unwrap();
        let lock = repo.join("refs/notes/ci.lock");

        // A lock a git holds now (fresh) is a writer at work: never removed, and the failure says
        // what git said, the lock, not a busy writer.
        STALE_LOCK_FOR_TEST.with(|d| d.set(Some(std::time::Duration::from_secs(86400))));
        aged(&lock, 0);
        let err = format!("{:#}", note_write(&repo, crate::base::CI_NOTES, &c, "fresh").unwrap_err());
        assert!(err.contains("ci.lock") && err.contains("File exists"), "the failure names the lock: {err}");
        assert!(lock.exists(), "a fresh lock stays");
        assert_eq!(note_show(&repo, crate::base::CI_NOTES, &c).unwrap().as_deref(), Some("first"));

        // One older than STALE_LOCK is a killed git's: removed, and the write goes through.
        STALE_LOCK_FOR_TEST.with(|d| d.set(None));
        aged(&lock, STALE_LOCK.as_secs() + 5);
        note_write(&repo, crate::base::CI_NOTES, &c, "after").unwrap();
        assert!(!lock.exists(), "the stale lock is gone");
        assert_eq!(note_show(&repo, crate::base::CI_NOTES, &c).unwrap().as_deref(), Some("after"));

        // Only a lock file inside the repo, named by git's error, is ever touched.
        let outside = d.path().join("elsewhere.lock");
        aged(&outside, STALE_LOCK.as_secs() + 5);
        let said = format!("fatal: Unable to create '{}': File exists.", outside.display());
        assert_eq!(clear_stale_lock(&repo, &said), None);
        assert!(outside.exists());
    }

    #[test]
    fn a_starting_server_removes_the_locks_dead_gits_left_and_no_newer_one() {
        // mf-my3c: wicket.git held refs/notes/ci.lock, two refs/notes/mf-tmp/*.lock, a
        // refs/mf/base/*.lock and gc.log.lock from the OOM loop, all older than the server.
        let d = tempfile::tempdir().unwrap();
        let repos = d.path().join("repos");
        let w = repos.join("w.git");
        sh(d.path(), &["init", "-q", "--bare", w.to_str().unwrap()]);
        let old = STALE_LOCK.as_secs() * 10;
        let stale = ["refs/notes/ci.lock", "refs/notes/mf-tmp/2-d1e7260944a3.lock", "refs/mf/base/9fa0.lock", "gc.log.lock", "packed-refs.lock"];
        for l in stale {
            std::fs::create_dir_all(w.join(l).parent().unwrap()).unwrap();
            aged(&w.join(l), old);
        }
        // Not a lock, and not where git keeps ref locks: left alone.
        aged(&w.join("objects/info.lock"), old);
        aged(&w.join("description"), old);
        let since = std::time::SystemTime::now() - std::time::Duration::from_secs(5);
        // Newer than the server's start, or older by less than STALE_LOCK: someone's at work.
        aged(&w.join("refs/heads/agent.lock"), 0);
        aged(&w.join("refs/heads/live.lock"), 10);
        // gc.log.lock while gc.pid names a live process (this one) stays.
        let g = repos.join("g.git");
        sh(d.path(), &["init", "-q", "--bare", g.to_str().unwrap()]);
        aged(&g.join("gc.log.lock"), old);
        std::fs::write(g.join("gc.pid"), format!("{} host", std::process::id())).unwrap();
        let mut removed = clear_stale_locks(&repos, since);
        removed.sort();
        let mut want: Vec<std::path::PathBuf> = stale.iter().map(|l| w.join(l)).collect();
        want.sort();
        assert_eq!(removed, want);
        assert!(stale.iter().all(|l| !w.join(l).exists()));
        assert!(w.join("refs/heads/agent.lock").exists() && w.join("objects/info.lock").exists() && w.join("description").exists());
        assert!(w.join("refs/heads/live.lock").exists(), "a lock 5 s older than the server, under STALE_LOCK, stays");
        assert!(g.join("gc.log.lock").exists(), "a running gc's lock stays");
    }
}
