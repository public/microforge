//! Archived repositories (mf-lmtk): a verified copy of a repository's refs and objects, kept for
//! reading and never changed again.
//!
//! Two signs mark one, and either is enough to refuse: the row in mf.db (`archived_repos`), and the
//! file in the bare repository ([`FILE`]), which stays with it when mf.db is made anew or comes from
//! an older backup. Every backup has both, and deploy/restore.sh puts both back.
//! With both the marker's readers may read. A file without its row lets only its owner read.
//!
//! [`refuse_write`] is the one check for whatever writes to a repository or acts on it: the
//! server's door (`server::handle`), the push hooks, the CI spool, and every function of `git.rs`
//! that writes a ref, so a path that forgot to ask still can't move one. [`leave_out`] keeps
//! archives out of the lists that background work goes through. What can't be read is refused.
//!
//! [`register`] makes one, on the server's machine only. Nothing here unmarks one.

use crate::base::Error;
use crate::config::{Principal, Root};
use crate::git;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The marker's file in the bare repository.
pub const FILE: &str = "mf-archived.json";

/// What marks an archived repository: the same in mf.db's row and in the repository's file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marker {
    /// sha256 of its refs, as `<object> <ref>` lines in ref order.
    pub refs_sha256: String,
    /// The grant key (`person:<handle>`) of the person it belongs to, who reads it too.
    pub owner: String,
    /// The grant keys of the others who may read it.
    pub readers: Vec<String>,
}

pub fn setup(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch("CREATE TABLE IF NOT EXISTS archived_repos (repo TEXT PRIMARY KEY, marker TEXT NOT NULL, registered TEXT NOT NULL, registered_by TEXT NOT NULL)")
}

fn row(c: &Connection, repo: &str) -> Result<Option<Marker>> {
    let text: Option<String> = c.query_row("SELECT marker FROM archived_repos WHERE repo = ?1", [repo], |r| r.get(0)).optional()?;
    text.map(|t| serde_json::from_str(&t).context("its marker in mf.db doesn't parse")).transpose()
}

/// The repository's marker, or None for an ordinary one. An error (a sign that can't be read)
/// never means ordinary.
pub fn marker(root: &Path, repo: &str) -> Result<Option<Marker>> {
    let read = || -> Result<Option<Marker>> {
        let path = root.join("repos").join(format!("{repo}.git")).join(FILE);
        let file: Option<Marker> = match std::fs::read_to_string(&path) {
            Ok(t) => Some(serde_json::from_str(&t).with_context(|| format!("{} doesn't parse", path.display()))?),
            // Not a directory, or no such one: no repository of that name either.
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => None,
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let row = row(&crate::store::open(root)?, repo)?;
        Ok(match (row, file) {
            (Some(r), Some(f)) if r != f => Some(Marker { readers: vec![], ..f }),
            (Some(r), _) => Some(r),
            (None, Some(f)) => Some(Marker { readers: vec![], ..f }),
            (None, None) => None,
        })
    };
    read().with_context(|| format!("whether {repo:?} is an archived repository can't be read, so it is refused"))
}

/// Refuses a write to `repo`, or work on it, when it is archived or that can't be read.
pub fn refuse_write(root: &Path, repo: &str) -> Result<(), Error> {
    match marker(root, repo).map_err(Error::Internal)? {
        None => Ok(()),
        Some(_) => Err(Error::Forbidden(format!("{repo:?} is an archived repository: it is read only, for everyone"))),
    }
}

/// The data root and name of `<data root>/repos/<name>.git`.
fn place(path: &Path) -> Option<(&Path, &str)> {
    let name = path.file_name()?.to_str()?.strip_suffix(".git").filter(|n| !n.is_empty() && !n.starts_with('.'))?;
    let repos = path.parent().filter(|d| d.file_name().is_some_and(|n| n == "repos"))?;
    Some((repos.parent()?, name))
}

/// [`refuse_write`] for a bare repository by its path. One that isn't `<data root>/repos/<name>.git`
/// (a scratch clone, a copy still being made) is no repository of the forge's. The path as given
/// says which data root, since `repos` may be a symlink out of it. The repository may be a symlink to
/// another one beside it, so that one's name is asked too.
pub fn refuse_write_at(repo: &Path) -> Result<()> {
    let real = repo.canonicalize().with_context(|| format!("finding {}", repo.display()))?;
    let given = std::path::absolute(repo)?;
    let Some((root, name)) = place(&given).or_else(|| place(&real)) else { return Ok(()) };
    let beside = real.parent() == Some(root.join("repos").canonicalize()?.as_path());
    let leads_to = real.file_name().and_then(|n| n.to_str()?.strip_suffix(".git")).filter(|n| beside && *n != name);
    for name in std::iter::once(name).chain(leads_to) {
        refuse_write(root, name).map_err(|e| match e {
            Error::Internal(e) => e,
            e => anyhow::anyhow!("{e}"),
        })?;
    }
    Ok(())
}

/// `repos` without the archived ones: what schedules, CI recovery, the queue, mirrors and upkeep
/// go through. One whose marker can't be read is left out too, and said.
pub fn leave_out(root: &Path, mut repos: Vec<String>) -> Vec<String> {
    repos.retain(|r| match marker(root, r) {
        Ok(m) => m.is_none(),
        Err(e) => {
            eprintln!("mf: leaving {r} alone: {e:#}");
            false
        }
    });
    repos
}

/// The bare repositories under the data root, in name order, without the archived ones.
pub fn live_paths(root: &Root) -> Result<Vec<PathBuf>> {
    let dir = root.repos_dir();
    let rd = std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?;
    let mut names: Vec<String> = rd.flatten().filter_map(|e| e.file_name().to_str()?.strip_suffix(".git").filter(|n| !n.starts_with('.')).map(str::to_string)).collect();
    names.sort();
    Ok(leave_out(&root.dir, names).into_iter().map(|n| dir.join(format!("{n}.git"))).collect())
}

/// What the caller may do on `repo` when it is archived: read, if the marker names it and its token
/// reaches the repository; else nothing. False: not archived, so the caller's grants decide.
pub fn resolve(root: &Root, p: &mut Principal, repo: &str) -> Result<bool, String> {
    let Some(m) = marker(&root.dir, repo).map_err(|e| format!("{e:#}"))? else { return Ok(false) };
    let who = crate::grants::key_of(p);
    let named = m.owner == who || m.readers.contains(&who);
    if !named || p.runner_profile().is_some() || !p.may_read(repo) {
        return Err(format!("{who} may not read the archived repository {repo:?}"));
    }
    Ok(true)
}

/// The archived repository `agent` reads, if any: a token in its name reads it too.
pub fn read_by_agent(c: &Connection, agent: &str) -> Result<Option<String>> {
    let mut st = c.prepare("SELECT repo, marker FROM archived_repos ORDER BY repo")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (repo, text) in rows {
        let m: Marker = serde_json::from_str(&text).with_context(|| format!("the marker of {repo} in mf.db doesn't parse"))?;
        if m.readers.iter().any(|r| r == agent) {
            return Ok(Some(repo));
        }
    }
    Ok(None)
}

/// Refs an archive may not hold: mf's scratch refs, which no backup keeps, so an archive with one
/// could not be restored as it was.
const NOT_KEPT: &[&str] = &[git::PRIVATE_NOTES_PREFIX];

type RefMap = BTreeMap<String, String>;

/// A ref list as `git for-each-ref --format='%(objectname) %(refname)'` prints it.
fn parse_refs(text: &str) -> Result<RefMap> {
    let mut refs = RefMap::new();
    for (i, line) in text.lines().enumerate() {
        let Some((oid, name)) = line.split_once(' ').filter(|(oid, name)| oid.len() == 40 && oid.bytes().all(|b| b.is_ascii_hexdigit()) && name.starts_with("refs/") && !name.contains(char::is_whitespace)) else {
            bail!("line {} of the ref list is not \"<object id> <full ref>\": {line:?}", i + 1);
        };
        if refs.insert(name.to_string(), oid.to_ascii_lowercase()).is_some() {
            bail!("the ref list names {name} twice");
        }
    }
    Ok(refs)
}

fn git_text(repo: &Path, args: &[&str]) -> Result<String> {
    let out = std::process::Command::new("git").arg("--git-dir").arg(repo).args(args).output().context("starting git")?;
    if !out.status.success() {
        bail!("git {} in {}: {}", args[0], repo.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    String::from_utf8(out.stdout).context("git's answer is not UTF-8")
}

fn refs_of(repo: &Path) -> Result<RefMap> {
    parse_refs(&git_text(repo, &["for-each-ref", "--format=%(objectname) %(refname)"])?)
}

fn digest(refs: &RefMap) -> String {
    let mut h = Sha256::new();
    for (name, oid) in refs {
        h.update(format!("{oid} {name}\n"));
    }
    hex::encode(h.finalize())
}

/// Refuses `got` unless it is exactly `want`, naming the first few differences.
fn same_refs(want: &RefMap, got: &RefMap, what: &str) -> Result<()> {
    if want == got {
        return Ok(());
    }
    let mut said = vec![];
    for (name, oid) in want {
        match got.get(name) {
            None => said.push(format!("{name} is missing")),
            Some(g) if g != oid => said.push(format!("{name} is {g}, not {oid}")),
            Some(_) => {}
        }
    }
    said.extend(got.keys().filter(|n| !want.contains_key(*n)).map(|n| format!("{n} is not in the list")));
    let more = said.len().saturating_sub(5);
    said.truncate(5);
    bail!("{what} differs from the ref list: {}{}", said.join("; "), if more > 0 { format!("; and {more} more") } else { String::new() })
}

/// `person:<handle>` of one of mf's people, or `agent:<name>`, as the grant key it means.
fn reader(c: &Connection, given: &str) -> Result<String> {
    if let Some(h) = given.strip_prefix(crate::grants::PERSON) {
        return match crate::people::get(c, h)? {
            Some(p) if p.state == "active" => Ok(crate::grants::key(None, &p.handle)),
            _ => bail!("{h} is not one of mf's people (mf person list)"),
        };
    }
    match given.strip_prefix("agent:") {
        Some(a) if !a.is_empty() && !a.starts_with("runner.") && a.chars().all(|x| x.is_ascii_alphanumeric() || "-_.".contains(x)) => Ok(a.to_string()),
        _ => bail!("{given:?}: say person:<handle> or agent:<name>"),
    }
}

/// What `mf repo register-archive` is asked.
pub struct Register<'a> {
    pub name: &'a str,
    /// The offline snapshot: a bare repository on this machine.
    pub from: &'a Path,
    /// The agreed ref list.
    pub refs: &'a Path,
    pub owner: &'a str,
    pub readers: &'a [String],
}

/// The snapshot's directory and its refs, once they are exactly the agreed ones and could be
/// restored from a backup as they are.
fn snapshot(r: &Register) -> Result<(PathBuf, RefMap)> {
    let want = parse_refs(&std::fs::read_to_string(r.refs).with_context(|| format!("reading {}", r.refs.display()))?)?;
    if let Some(name) = want.keys().find(|n| NOT_KEPT.iter().any(|p| n.starts_with(p))) {
        bail!("the ref list has {name}: mf's scratch refs are in no backup, so an archive can't hold them");
    }
    if !want.contains_key(crate::base::MAIN) {
        bail!("the ref list has no {}", crate::base::MAIN);
    }
    let from = r.from.canonicalize().with_context(|| format!("finding {}", r.from.display()))?;
    // A restored repository's HEAD is main, whatever it was.
    let head = git_text(&from, &["symbolic-ref", "HEAD"])?;
    if head.trim() != crate::base::MAIN {
        bail!("the snapshot's HEAD is {}, not {}", head.trim(), crate::base::MAIN);
    }
    same_refs(&want, &refs_of(&from)?, "the snapshot")?;
    Ok((from, want))
}

/// Fills `copy`, a new directory, with the snapshot's refs and every object they reach, checked.
fn fill(copy: &Path, from: &Path, want: &RefMap) -> Result<()> {
    git::init_bare(copy)?;
    git::fetch_refs(copy, from.to_str().context("the snapshot's path is not UTF-8")?, &["+refs/*:refs/*".into()], &["file".into()])?;
    same_refs(want, &refs_of(copy)?, "the copy")?;
    git_text(copy, &["fsck", "--full", "--no-dangling", "--no-progress"]).context("checking the copy")?;
    let pointers = crate::lfs::pointers(copy)?;
    if let Some(oid) = pointers.keys().next() {
        bail!("it refers to {} Git LFS object(s), {oid} among them, which an archive doesn't hold", pointers.len());
    }
    crate::hooks::install(copy)
}

/// Copies the snapshot into a new archived repository. The copy is made and checked out of sight
/// and marked before it gets its name, so no moment shows it unmarked or partly there.
pub fn register(root: &Root, r: &Register) -> Result<Marker> {
    let path = root.repo_path(r.name)?;
    let c = crate::store::open(&root.dir)?;
    let mut readers = r.readers.iter().map(|x| reader(&c, x)).collect::<Result<Vec<_>>>()?;
    readers.sort();
    readers.dedup();
    let owner = reader(&c, r.owner)?;
    if !owner.starts_with(crate::grants::PERSON) {
        bail!("--owner is a person (person:<handle>)");
    }
    if path.symlink_metadata().is_ok() {
        bail!("a repository named {:?} exists already", r.name);
    }
    let (from, want) = snapshot(r)?;
    std::fs::create_dir_all(root.repos_dir())?;
    let tmp = tempfile::Builder::new().prefix(&format!(".archive-{}-", r.name)).suffix(".git").tempdir_in(root.repos_dir())?;
    fill(tmp.path(), &from, &want)?;
    let marker = Marker { refs_sha256: digest(&want), owner, readers };
    let text = serde_json::to_string(&marker)?;
    std::fs::write(tmp.path().join(FILE), &text)?;
    // The row first: one for a repository that then isn't there refuses nothing but its name, and
    // registering again replaces it.
    c.execute(
        "INSERT INTO archived_repos (repo, marker, registered, registered_by) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(repo) DO UPDATE SET marker = excluded.marker, registered = excluded.registered, registered_by = excluded.registered_by",
        params![r.name, text, crate::base::now(), crate::config::shell_actor()],
    )?;
    // Kept from here on: the temporary directory is the repository, under its own name.
    let copy = tmp.keep();
    std::fs::rename(&copy, &path).with_context(|| format!("moving the copy {} to {}", copy.display(), path.display()))?;
    // In the server's log: the repository's own is one of the refs that never change again.
    let said = serde_json::json!({ "repo": r.name, "refs": want.len(), "refs_sha256": marker.refs_sha256, "owner": marker.owner, "readers": marker.readers });
    crate::audit::append_file(&root.audit_path(), &crate::config::shell_actor(), "repo_register_archive", said).context("the archive is registered, but not in the audit log")?;
    Ok(marker)
}

/// Whether every archived repository under the data root is as it was registered: both marks there and
/// the same, and exactly the refs they name. In name order, each with its marker and how many refs it
/// has, or what is wrong. Changes nothing; whether the objects are whole is git fsck's to say.
pub fn check(root: &Root) -> Result<BTreeMap<String, Result<(Marker, usize)>>> {
    // Read only: `store::open` would make an mf.db that is missing, and this is to say so.
    let db = root.dir.join(crate::store::FILE);
    let c = Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).with_context(|| format!("opening {}", db.display()))?;
    c.busy_timeout(std::time::Duration::from_secs(10))?;
    // An mf.db from before archived repositories has no table for them.
    let known: bool = c.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'archived_repos')", [], |r| r.get(0))?;
    let mut names = std::collections::BTreeSet::new();
    if known {
        let mut st = c.prepare("SELECT repo FROM archived_repos")?;
        names = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<std::collections::BTreeSet<String>>>()?;
    }
    let dir = root.repos_dir();
    for e in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let e = e?;
        if let Some(n) = e.file_name().to_str().and_then(|n| n.strip_suffix(".git")).filter(|n| !n.starts_with('.'))
            && e.path().join(FILE).symlink_metadata().is_ok()
        {
            names.insert(n.to_string());
        }
    }
    let one = |repo: &str| -> Result<(Marker, usize)> {
        let path = dir.join(format!("{repo}.git"));
        if !path.is_dir() {
            bail!("mf.db has its mark, but the repository is not there");
        }
        let text = std::fs::read_to_string(path.join(FILE)).with_context(|| format!("its mark in the repository, {FILE}, can't be read"))?;
        let file: Marker = serde_json::from_str(&text).with_context(|| format!("its {FILE} doesn't parse"))?;
        let row = if known { row(&c, repo)? } else { None };
        let row = row.context("its mark in mf.db is missing")?;
        if row != file {
            bail!("its marks in mf.db and {FILE} differ");
        }
        let refs = refs_of(&path)?;
        let now = digest(&refs);
        if now != row.refs_sha256 {
            bail!("its {} ref(s) are not those registered: their sha256 is {now}, not {}", refs.len(), row.refs_sha256);
        }
        Ok((row, refs.len()))
    };
    Ok(names.into_iter().map(|n| (n.clone(), one(&n))).collect())
}

pub mod once;
pub mod reset;
#[cfg(test)]
mod tests;
