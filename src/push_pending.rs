//! What a push still owes mf.db, kept in a file until it is there (mf-zz6b). post-receive runs
//! after the refs have moved, so a push can't be refused when the database can't be written: the
//! hook writes one file per branch head before it touches mf.db, and removes it once CI is
//! queued and the side records are in. mf serve settles what is left ([`run_once`]). No file,
//! nothing queued: an ignored branch, an imported repo or an old head never gets a run from here.
//!
//! The files are `<root>/ci-pending/<repo>/<hash of the ref>-<sha>.json`, locked while their hook
//! runs. One left by a push that may not merge also stops the merge queue trusting a mark of that
//! head ([`distrusts`]): the hook may not have been able to clear an older one.

use crate::forge::Forge;
use crate::git::is_null;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DIR: &str = "ci-pending";
/// A run still not queued this long after its push is given up, and said.
const KEEP: chrono::Duration = chrono::Duration::days(7);
const EVERY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pending {
    pub repo: String,
    pub git_ref: String,
    /// The pushed head; all zeros for a deletion.
    pub sha: String,
    pub pushed_by: String,
    pub on_behalf_of: Option<String>,
    /// Pushed by a token that may merge: mf.db's merger mark is this push's to set, not to doubt.
    pub merging: bool,
    /// CI is still to be queued.
    pub queue: bool,
    /// The branch's owner and pusher's caller are still to be recorded.
    pub owner: bool,
    pub caller: Option<String>,
    pub caller_session: Option<String>,
    /// When the push was, as a CI note says when its run started.
    pub at: String,
}

fn path(root: &Path, repo: &str, git_ref: &str, sha: &str) -> PathBuf {
    root.join(DIR).join(repo).join(format!("{}-{sha}.json", hex::encode(Sha256::digest(git_ref.as_bytes()))))
}

/// A file its writer holds locked.
pub struct Held {
    path: PathBuf,
    file: File,
}

/// Whether `path` still names the file `file` is: not another writer's since.
fn same(file: &File, path: &Path) -> bool {
    matches!((file.metadata(), std::fs::metadata(path)), (Ok(a), Ok(b)) if a.ino() == b.ino() && a.dev() == b.dev())
}

/// Writes `p`, locked, over an earlier one of the same ref and head. No fsync: the database this
/// stands in for commits without one too (synchronous=NORMAL).
pub fn write(root: &Path, p: &Pending) -> Result<Held> {
    let path = path(root, &p.repo, &p.git_ref, &p.sha);
    let dir = path.parent().context("a path with no directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut file = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    let written = (|| -> Result<()> {
        file.lock()?;
        file.write_all(&serde_json::to_vec(p)?)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", path.display()));
    }
    Ok(Held { path, file })
}

impl Held {
    /// Nothing is owed any more.
    pub fn remove(self) {
        if same(&self.file, &self.path)
            && let Err(e) = std::fs::remove_file(&self.path)
        {
            eprintln!("mf: removing {}: {e}", self.path.display());
        }
    }
}

/// Whether the merge queue may not trust a merger mark of `git_ref` at `sha`: the newest push of
/// that head was one that may not merge, and it is not yet known to have cleared the mark. A file
/// that can't be read says nothing good either.
pub fn distrusts(root: &Path, repo: &str, git_ref: &str, sha: &str) -> bool {
    match std::fs::read(path(root, repo, git_ref, sha)) {
        Ok(b) => serde_json::from_slice::<Pending>(&b).map_or(true, |p| !p.merging),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// mf serve's pass, in the leader.
pub fn spawn(forge: std::sync::Arc<Forge>) {
    std::thread::spawn(move || {
        loop {
            crate::serve_lock::as_leader(|| run_once(&forge));
            std::thread::sleep(EVERY);
        }
    });
}

/// Settles every file no hook holds. One that fails (the database still locked, say) stays for
/// the next pass.
pub fn run_once(forge: &Forge) {
    let Ok(repos) = std::fs::read_dir(forge.root.dir.join(DIR)) else { return };
    for f in repos.flatten().filter_map(|r| std::fs::read_dir(r.path()).ok()).flatten().flatten() {
        let path = f.path();
        if let Err(e) = settle_file(forge, &path) {
            eprintln!("mf: {}: {e:#}; trying again", path.display());
        }
    }
}

fn settle_file(forge: &Forge, path: &Path) -> Result<()> {
    let Ok(file) = File::open(path) else { return Ok(()) };
    if file.try_lock().is_err() || !same(&file, path) {
        return Ok(());
    }
    let old = file.metadata()?.modified()?.elapsed().is_ok_and(|a| a > KEEP.to_std().unwrap_or_default());
    let json = path.extension().is_some_and(|x| x == "json");
    let pending = json.then(|| serde_json::from_slice::<Pending>(&std::fs::read(path)?).context("reading it")).transpose();
    match pending {
        Ok(Some(p)) => {
            settle(forge, &p)?;
        }
        // A half-written file of a hook that died, or one a power cut left empty.
        _ if !old => return Ok(()),
        _ => eprintln!("mf: dropping unreadable {}", path.display()),
    }
    // Not the file a push wrote here meanwhile.
    if !same(&file, path) {
        return Ok(());
    }
    std::fs::remove_file(path).with_context(|| "removing it")
}

/// Does what `p` still owes; Ok once nothing is.
fn settle(forge: &Forge, p: &Pending) -> Result<()> {
    let repo = match forge.repo(&p.repo) {
        Ok(r) => r,
        Err(crate::base::Error::NotFound(_)) => return Ok(()),
        Err(e) => return Err(anyhow::anyhow!("{e:?}")),
    };
    let head = crate::git::resolve(&repo, &p.git_ref)?;
    // Whether the branch is still where this push left it: else a later push has its own file,
    // and this one's run is superseded.
    let current = match &head {
        Some(h) => *h == p.sha,
        None => is_null(&p.sha),
    };
    let db = crate::store::open(&forge.root.dir)?;
    // Each debt is tried whatever became of the others: a side record that can't be written
    // keeps no run waiting. A mark is cleared, never set here: a merging push that could not set
    // it leaves it missing. A branch that has moved since keeps only its head's mark.
    let keep = head.as_deref().filter(|_| !current).unwrap_or("");
    let cleared = match p.merging {
        true => Ok(()),
        false => crate::store::clear_merger_heads_but(&db, &p.repo, &p.git_ref, keep),
    };
    if !current || is_null(&p.sha) {
        return cleared;
    }
    // Before the run is queued, so its notices reach the pusher.
    let owned = record_owner(&db, p);
    queue(forge, &db, &repo, p)?;
    cleared.and(owned)
}

fn record_owner(db: &rusqlite::Connection, p: &Pending) -> Result<()> {
    if p.owner {
        crate::store::set_branch_owner(db, &p.repo, &p.git_ref, &p.pushed_by)?;
        if let Some(c) = &p.caller {
            crate::store::set_branch_caller(db, &p.repo, &p.git_ref, "pusher", c, p.caller_session.as_deref(), false)?;
        }
    }
    Ok(())
}

/// Whether a run owed since `at` is given up: on a confirmed time only (clock.rs). In doubt it is
/// queued, which loses nothing.
fn given_up(root: &crate::config::Root, at: &str) -> bool {
    let Ok(at) = chrono::DateTime::parse_from_rfc3339(at) else { return false };
    let over = |now: chrono::DateTime<chrono::Utc>| now.signed_duration_since(at) > KEEP;
    over(chrono::Utc::now()) && crate::clock::confirm(root).is_ok_and(over)
}

/// Queues the run `p`'s push could not, if it is still wanted and nobody has since.
fn queue(forge: &Forge, db: &rusqlite::Connection, repo: &Path, p: &Pending) -> Result<()> {
    if !p.queue || crate::repoconf::RepoConfig::load_or_default(repo).ignores(p.git_ref.trim_start_matches("refs/heads/")) {
        return Ok(());
    }
    let short = &p.sha[..12.min(p.sha.len())];
    if given_up(&forge.root, &p.at) {
        eprintln!("mf: {}: no CI was queued for {} at {short} in {} days: giving up", p.repo, p.git_ref, KEEP.num_days());
        return Ok(());
    }
    // A run since the push (`mf ci run` by hand, say) is this head's run.
    if forge.ci_note(repo, &p.sha).map_err(|e| anyhow::anyhow!("{e:?}"))?.is_some_and(|n| n.sha == p.sha && n.git_ref == p.git_ref && n.started >= p.at) {
        return Ok(());
    }
    let job = crate::hooks::Job { repo: p.repo.clone(), git_ref: p.git_ref.clone(), sha: p.sha.clone(), pushed_by: p.pushed_by.clone(), on_behalf_of: p.on_behalf_of.clone(), scheduled: vec![], candidate: None };
    crate::archived_repo::refuse_write(&forge.root.dir, &p.repo).map_err(|e| anyhow::anyhow!("{e}"))?;
    if crate::store::spool_add_missing(db, &job)? {
        crate::base::mark_queue_dirty(&forge.root.dir, &p.repo);
        eprintln!("mf: {}: queued CI for {} at {short}, which its push could not", p.repo, p.git_ref);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_owed_run_is_given_up_only_on_a_confirmed_time() {
        let d = tempfile::tempdir().unwrap();
        let root = crate::config::Root::new(d.path());
        root.ensure().unwrap();
        let clock = |url: &str| std::fs::write(&root.config, format!("[clock]\nurl = \"{url}\"\n")).unwrap();
        let old = (chrono::Utc::now() - chrono::Duration::days(8)).to_rfc3339();
        // To a clock weeks ahead a push of a minute ago looks as old.
        clock(&crate::clock::tests::time_server(200, 27 * 86400, None));
        assert!(!given_up(&root, &old));
        clock("local");
        assert!(given_up(&root, &old));
        assert!(!given_up(&root, &crate::base::now()));
    }
}
